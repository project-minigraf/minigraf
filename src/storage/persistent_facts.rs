//! Persistent fact storage: bridges [`FactStorage`] and a page-based
//! [`StorageBackend`] in format v8.
//!
//! Layout (spec §4): pages 0 and 1 are alternating meta pages, the only commit
//! point. Every other page carries the common header (type, CRC, page id,
//! generation) and is verified on every read. A checkpoint writes only pages the
//! active meta does not reference, syncs, then writes the other meta slot and
//! syncs again, so a crash at any point leaves the previous checkpoint intact.
use crate::error::{ErrorCode, bail_coded, err_coded};
use crate::graph::FactStorage;
use crate::graph::types::Fact;
#[cfg(any(not(target_arch = "wasm32"), feature = "browser"))]
use crate::storage::btree::MutexStorageBackend;
use crate::storage::btree::{build_btree, cow_insert};
use crate::storage::cache::PageCache;
use crate::storage::dict::{DictReader, Encoded, Encoder};
use crate::storage::meta::{MetaPage, SlotState, slot_page};
use crate::storage::page::PageAllocator;
use crate::storage::reader::{OnDiskReader, Remembered};
#[cfg(any(not(target_arch = "wasm32"), feature = "browser"))]
use crate::storage::verify;
use crate::storage::{LegacyHeaderV7, PAGE_SIZE, StorageBackend, freelist, page};
use anyhow::Result;

// Page access for the browser layer, in its own file so that native builds,
// and the native coverage report, never see it.
#[cfg(all(target_arch = "wasm32", feature = "browser"))]
mod browser_access;
// Large transactions (#550): file databases only.
#[cfg(not(target_arch = "wasm32"))]
mod large_tx;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use large_tx::{ChunkError, LargeTx};
use std::sync::{Arc, Mutex};

/// Persistent fact storage with page-based persistence.
///
/// Committed facts live on disk and are read on demand through the on-disk
/// indexes and the page cache; facts written since the last checkpoint live in
/// memory (and in the WAL) until `save()` commits them.
pub struct PersistentFactStorage<B: StorageBackend + 'static> {
    backend: Arc<Mutex<B>>,
    page_cache: Arc<PageCache>,
    storage: FactStorage,
    remembered: Arc<Mutex<Remembered>>,
    dirty: bool,
    /// A commit (`save` or `rebuild_indexes`) failed after it may have
    /// written. Every later commit is refused with STG-046 (#390): after a
    /// failed fsync the kernel may have dropped the written pages, and a
    /// retry could report success over them, or overwrite pages of a meta
    /// that did reach the disk. Reopening reads the file afresh.
    failed: bool,
    /// The active (last committed) meta page.
    meta: MetaPage,
    /// Ids the last `save()` put on the free list, for the browser layer to
    /// drop (#440). The rest of the list was released by an earlier commit.
    #[cfg(all(target_arch = "wasm32", feature = "browser"))]
    released: Vec<u64>,
}

/// Page cache size for the integrity walk: enough to keep a value page hot
/// while its values are checked, without displacing the readers' cache.
#[cfg(any(not(target_arch = "wasm32"), feature = "browser"))]
const VERIFY_CACHE_PAGES: usize = 64;

/// The meta slot an image ([`PersistentFactStorage::write_image`]) does not
/// put its meta page in.
#[cfg(any(test, all(target_arch = "wasm32", feature = "browser")))]
#[derive(Clone, Copy)]
pub(crate) enum OtherSlot {
    /// The file's own page if it is a valid meta of an older generation
    /// (an export: page 0 then usually starts with the magic), else zeros.
    KeepOlder,
    /// Zeros: the image's only valid meta is the one it is written with (an
    /// import's staging file, whose meta page is its publication point).
    Zero,
}

/// How open treats a file with exactly one valid meta slot (spec §4.1.1).
#[derive(Clone, Copy)]
enum Recovery {
    /// The base generation of the WAL beside the file, if any: native rules.
    Wal(Option<u64>),
    /// No WAL can exist: open at the valid slot (#441).
    #[cfg_attr(
        not(any(test, all(target_arch = "wasm32", feature = "browser"))),
        allow(dead_code)
    )]
    WalLess,
}

impl Recovery {
    fn wal_base(self) -> Option<u64> {
        match self {
            Recovery::Wal(b) => b,
            Recovery::WalLess => None,
        }
    }
}

/// What open found in the meta slots.
enum Opened {
    Meta(MetaPage),
    LegacyV7(LegacyHeaderV7),
    Fresh,
}

/// Share one stable sort across legacy-open paths and backend types. Facts
/// from the same transaction retain their original order.
#[inline(never)]
fn sort_facts_by_tx(facts: &mut [Fact]) {
    facts.sort_by_key(|f| f.tx_count);
}

#[cfg(not(target_arch = "wasm32"))]
impl PersistentFactStorage<crate::storage::backend::FileBackend> {
    /// Call before creating or deleting the WAL by its path.
    pub(crate) fn check_path(&self) -> Result<()> {
        self.lock()?.check_path()
    }
}

impl<B: StorageBackend + 'static> PersistentFactStorage<B> {
    /// Open storage on `backend` with no WAL beside it (in-memory and browser
    /// databases). See [`PersistentFactStorage::open`].
    pub fn new(backend: B, page_cache_capacity: usize) -> Result<Self> {
        Self::open(backend, page_cache_capacity, None)
    }

    /// Open storage on `backend`, creating an empty database if it has no pages.
    ///
    /// `wal_base_generation` is the base generation recorded in the WAL beside
    /// the file, or `None` if there is no WAL. It decides meta selection when
    /// only one meta slot is valid (spec §4.1.1).
    ///
    /// `page_cache_capacity` controls the LRU page cache size (in pages).
    /// A value of 256 means at most 256 x 4KB = 1MB of cached pages.
    pub fn open(
        backend: B,
        page_cache_capacity: usize,
        wal_base_generation: Option<u64>,
    ) -> Result<Self> {
        Self::open_with(
            backend,
            page_cache_capacity,
            Recovery::Wal(wal_base_generation),
        )
    }

    /// Open storage on a backend that never has a WAL beside it and whose
    /// commits are its only record, such as a browser OPFS file (#441). With
    /// exactly one valid meta slot it opens at that slot, whatever the other
    /// slot or later-generation pages hold: a commit interrupted before its
    /// meta page was complete leaves that state, and nothing else could
    /// recover it. Every other outcome is [`open`](Self::open)'s with no WAL;
    /// in particular a native open of the same bytes still refuses with
    /// STG-033 where this opens.
    #[cfg(any(test, all(target_arch = "wasm32", feature = "browser")))]
    pub(crate) fn open_wal_less(backend: B, page_cache_capacity: usize) -> Result<Self> {
        Self::open_with(backend, page_cache_capacity, Recovery::WalLess)
    }

    fn open_with(backend: B, page_cache_capacity: usize, recovery: Recovery) -> Result<Self> {
        let mut pfs = Self::unopened(backend, page_cache_capacity);
        let meta = match pfs.select_meta(recovery, false)? {
            Opened::Fresh => pfs.init_empty()?,
            Opened::Meta(m) => {
                m.check_features()?;
                m.check_layout()?;
                m
            }
            Opened::LegacyV7(h) => pfs.migrate_v7(&h)?,
        };
        let reader = pfs.activate(meta);
        pfs.storage.set_committed(reader, meta.generation);
        pfs.storage
            .restore_tx_counter_from(meta.last_checkpointed_tx_count);
        Ok(pfs)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Open storage on `backend` without writing to it (#429).
    ///
    /// Meta selection is the same as [`open`](Self::open), but nothing is
    /// repaired or created: an empty file (or a torn initial meta) is an empty
    /// database, a torn page 0 after migration is read through the backup meta
    /// without restoring page 0, and a format v7 file is read into memory as
    /// uncheckpointed facts instead of being migrated. The caller must never
    /// call [`save`](Self::save).
    pub fn open_read_only(
        backend: B,
        page_cache_capacity: usize,
        wal_base_generation: Option<u64>,
    ) -> Result<Self> {
        let mut pfs = Self::unopened(backend, page_cache_capacity);
        let meta = match pfs.select_meta(Recovery::Wal(wal_base_generation), true)? {
            Opened::Fresh => MetaPage::empty(1),
            Opened::Meta(m) => {
                m.check_features()?;
                m.check_layout()?;
                m
            }
            Opened::LegacyV7(h) => pfs.load_v7_in_memory(&h)?,
        };
        let reader = pfs.activate(meta);
        pfs.storage.set_committed(reader, meta.generation);
        pfs.storage
            .restore_tx_counter_from(meta.last_checkpointed_tx_count);
        Ok(pfs)
    }

    fn unopened(backend: B, page_cache_capacity: usize) -> Self {
        PersistentFactStorage {
            backend: Arc::new(Mutex::new(backend)),
            page_cache: Arc::new(PageCache::new(page_cache_capacity)),
            storage: FactStorage::new(),
            remembered: Arc::default(),
            dirty: false,
            failed: false,
            meta: MetaPage::empty(1),
            #[cfg(all(target_arch = "wasm32", feature = "browser"))]
            released: Vec::new(),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Read a format v7 file's facts into memory as uncheckpointed facts, on an
    /// empty committed state, for a read-only open. Returns the meta to
    /// activate: empty, with the v7 header's tx counter so WAL replay skips
    /// the entries the file already holds.
    fn load_v7_in_memory(&mut self, header: &LegacyHeaderV7) -> Result<MetaPage> {
        let mut facts = {
            let backend = self.lock()?;
            crate::storage::packed_pages::read_all_v7(
                &*backend,
                1,
                header.fact_page_count_or_derived(),
                header.fact_page_count == 0,
            )?
        };
        // As in `migrate_v7`: never rewind past the header's counter.
        let max_fact_tx = facts.iter().map(|f| f.tx_count).max().unwrap_or(0);
        let max_tx = max_fact_tx.max(header.last_checkpointed_tx_count);
        // Pending facts are kept in tx order (the fact log relies on it).
        sort_facts_by_tx(&mut facts);
        let _ = self.storage.load_facts(facts)?;
        Ok(MetaPage {
            last_checkpointed_tx_count: max_tx,
            ..MetaPage::empty(1)
        })
    }

    /// The LRU page cache capacity this storage was constructed with (for testing).
    #[allow(dead_code)]
    pub(crate) fn page_cache_capacity(&self) -> usize {
        self.page_cache.capacity()
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, B>> {
        self.backend
            .lock()
            .map_err(|_| err_coded!(ErrorCode::Stg016))
    }

    /// Choose the meta page to open at (spec §4.1.1). Never modifies the file,
    /// except to restore page 0 from the migration backup meta (§9 step 5),
    /// which `read_only` skips.
    fn select_meta(&self, recovery: Recovery, read_only: bool) -> Result<Opened> {
        let wal_base = recovery.wal_base();
        let single_valid = |backend: &B, m: MetaPage| match recovery {
            Recovery::Wal(_) => check_single_valid(backend, m, wal_base),
            Recovery::WalLess => Ok(()),
        };
        let mut backend = self.lock()?;
        let page_count = backend.page_count()?;
        if page_count == 0 {
            // A file shorter than one page is new only if it holds a torn
            // first write of `init_empty`; anything else is not ours to
            // re-initialise (#506).
            if let Some(tail) = backend.partial_page()?
                && !is_initial_meta_prefix(&tail)
            {
                bail_coded!(ErrorCode::Stg045, tail.len());
            }
            check_wal_not_later(1, wal_base)?;
            return Ok(Opened::Fresh);
        }
        let page0 = backend.read_page(0)?;
        let slot_a = MetaPage::decode(&page0);
        let slot_b = if page_count > 1 {
            MetaPage::decode(&backend.read_page(1)?)
        } else {
            SlotState::Empty
        };
        match (slot_a, slot_b) {
            (SlotState::Valid(a), SlotState::Valid(b)) => {
                let m = if a.generation >= b.generation { a } else { b };
                check_wal_not_later(m.generation, wal_base)?;
                check_fits(&*backend, &m)?;
                Ok(Opened::Meta(m))
            }
            (SlotState::Valid(m), SlotState::Empty) | (SlotState::Empty, SlotState::Valid(m)) => {
                // The other slot was never written, so no later generation
                // was committed to this file.
                check_wal_not_later(m.generation, wal_base)?;
                m.check_features()?;
                check_fits(&*backend, &m)?;
                single_valid(&backend, m)?;
                Ok(Opened::Meta(m))
            }
            (SlotState::Valid(m), _) | (_, SlotState::Valid(m)) => {
                // Refuse an unreadable file before probing its pages.
                m.check_features()?;
                check_fits(&*backend, &m)?;
                single_valid(&backend, m)?;
                Ok(Opened::Meta(m))
            }
            _ => {
                if let Some(h) = LegacyHeaderV7::detect(&page0)? {
                    // Migration opens at generation 1; a v2.x WAL reads as 1.
                    check_wal_not_later(1, wal_base)?;
                    return Ok(Opened::LegacyV7(h));
                }
                // A torn page-0 write while committing a migration: the backup
                // meta in the last page carries generation 1 (spec §9 step 5).
                let last = backend.read_page(page_count.saturating_sub(1))?;
                if let SlotState::Valid(m) = MetaPage::decode(&last)
                    && m.generation == 1
                    && m.page_count == page_count
                {
                    check_wal_not_later(1, wal_base)?;
                    m.check_features()?;
                    if !read_only {
                        backend.write_page(0, &m.encode())?;
                        backend.sync()?;
                    }
                    return Ok(Opened::Meta(m));
                }
                if page_count <= 2 && is_torn_initial_meta(&*backend, &page0)? {
                    check_wal_not_later(1, wal_base)?;
                    return Ok(Opened::Fresh);
                }
                if page0.get(0..4) != Some(&crate::storage::MAGIC_NUMBER[..]) {
                    // Not a Minigraf file at all (or page 0 overwritten).
                    bail_coded!(ErrorCode::Stg002)
                }
                bail_coded!(ErrorCode::Stg032)
            }
        }
    }

    /// Write an empty generation-1 meta to page 0 and a blank page 1, and sync.
    fn init_empty(&self) -> Result<MetaPage> {
        let meta = MetaPage::empty(1);
        let mut backend = self.lock()?;
        backend.write_page(0, &meta.encode())?;
        backend.write_page(1, &vec![0u8; PAGE_SIZE])?;
        backend.sync()?;
        Ok(meta)
    }

    /// Make `meta` the active state (cache bound) and return its committed
    /// reader. The caller hands the reader to `FactStorage`: `set_committed`
    /// after open and migration, `publish` after a checkpoint.
    fn activate(&mut self, meta: MetaPage) -> Arc<dyn crate::storage::CommittedReader> {
        self.meta = meta;
        self.page_cache.set_generation_bound(meta.generation);
        let reader = OnDiskReader::new(self.backend.clone(), self.page_cache.clone(), &meta);
        self.remembered = reader.remembered.clone();
        Arc::new(reader)
    }

    /// Migrate a format v7 file to v8 (spec §9).
    ///
    /// Nothing is written over the v7 pages; those from 2 up become the new free
    /// list. A backup of the generation-1 meta is the last
    /// page, so a torn page-0 commit write can be repaired on the next open. A
    /// crash before the page-0 write leaves the v7 header intact, and the next
    /// open migrates again.
    fn migrate_v7(&mut self, header: &LegacyHeaderV7) -> Result<MetaPage> {
        let mut backend = self.lock()?;
        let num_fact_pages = header.fact_page_count_or_derived();
        let derived = header.fact_page_count == 0;
        let mut facts =
            crate::storage::packed_pages::read_all_v7(&*backend, 1, num_fact_pages, derived)?;

        // Empty transactions allocate a tx_count without producing facts, so the
        // highest fact tx_count can undercount; never rewind past the header's
        // counter (#371, #287).
        let max_fact_tx = facts.iter().map(|f| f.tx_count).max().unwrap_or(0);
        let max_tx = max_fact_tx.max(header.last_checkpointed_tx_count);

        // Ids are assigned in transaction order (spec §9 step 2).
        sort_facts_by_tx(&mut facts);
        let mut file_pages = backend.page_count()?;
        if file_pages < 2 {
            // Meta slot B must exist. Any page that is not a meta will do.
            let page0 = backend.read_page(0)?;
            backend.write_page(1, &page0)?;
            file_pages = 2;
        }
        // Pages past the v7 ones, such as an interrupted migration's, are reused.
        let old_page_count = header.page_count.clamp(2, file_pages);
        let mut alloc = PageAllocator::new(Vec::new(), old_page_count, 1);
        let encoded = encode(
            &facts,
            &MetaPage::empty(1),
            &mut alloc,
            &mut *backend,
            &self.page_cache,
        )?;
        let fact_count =
            u64::try_from(encoded.index[0].len()).map_err(|_| err_coded!(ErrorCode::Stg024))?;
        let (next_eid, next_iid) = (encoded.next_eid, encoded.next_iid);
        let [eavt_root, aevt_root, avet_root, vaet_root, dict_root] = {
            let mut roots = [0u64; 5];
            let Encoded { index, dict, .. } = encoded;
            for (root, entries) in roots.iter_mut().zip(index.into_iter().chain([dict])) {
                *root = build_btree(entries, &mut *backend, &self.page_cache, &mut alloc)?;
            }
            roots
        };

        // Free list: old pages 2.. (page 1 is meta slot B) plus the backup page,
        // which is appended right after the chain's own pages.
        let mut free: Vec<u64> = (2..old_page_count).collect();
        // The backup must be the last page of the file, or an abandoned
        // migration's could be found there instead (#1055).
        free.extend(alloc.skip_to(file_pages));
        let chain_len = u64::try_from(
            free.len()
                .saturating_add(1)
                .div_ceil(freelist::IDS_PER_PAGE),
        )
        .map_err(|_| err_coded!(ErrorCode::Int048, "free-list length"))?;
        let backup_id = alloc
            .next_append()
            .checked_add(chain_len)
            .ok_or_else(|| err_coded!(ErrorCode::Int048, "page id overflow"))?;
        free.push(backup_id);
        let (freelist_head, _) =
            freelist::write_chain(&free, &mut alloc, &mut *backend, &self.page_cache)?;
        if alloc.alloc_append()? != backup_id {
            bail_coded!(ErrorCode::Int049, "migration backup page id mismatch");
        }

        let meta = MetaPage {
            generation: 1,
            page_count: alloc.next_append(),
            fact_count,
            last_checkpointed_tx_count: max_tx,
            eavt_root,
            aevt_root,
            avet_root,
            vaet_root,
            dict_root,
            next_eid,
            next_iid,
            freelist_head,
            freelist_count: u64::try_from(free.len())
                .map_err(|_| err_coded!(ErrorCode::Int048, "free-list length"))?,
            ..MetaPage::default()
        };
        let encoded = meta.encode();
        backend.write_page(backup_id, &encoded)?;
        check_written(&*backend, &meta)?;
        backend.sync()?;
        backend.write_page(0, &encoded)?;
        backend.sync()?;
        Ok(meta)
    }

    /// Consume this storage and return the underlying backend.
    ///
    /// Useful in tests to inspect or reuse the backend after saving.
    /// Any dirty (unsaved) changes are saved before the backend is returned.
    ///
    /// Returns an error if the backend Arc has multiple references.
    #[allow(dead_code)]
    pub fn into_backend(mut self) -> Result<B> {
        // Save pending changes before giving up ownership
        if self.dirty {
            let _ = self.save();
        }
        let backend_arc = self.backend.clone();
        // Suppress the Drop impl so we don't double-save.
        self.dirty = false;
        drop(self);
        match Arc::try_unwrap(backend_arc) {
            Ok(mutex) => Ok(mutex
                .into_inner()
                .map_err(|_| err_coded!(ErrorCode::Stg016))?),
            Err(_) => Err(err_coded!(ErrorCode::Int047)),
        }
    }

    /// Commit pending facts as the next generation, copy-on-write (spec §8.3).
    ///
    /// New long values are appended to fresh value pages. Each of the five trees
    /// gets a copy-on-write batch insert: only touched leaves and their paths to
    /// the root are rewritten, at pages the active meta does not reference (its
    /// free list, read lazily, then appended). The replaced pages and the free-list
    /// pages read are pushed onto the free list in front of its unread tail. After
    /// a sync, the new meta goes to the other slot and is synced: the only commit
    /// point. A failure at any step leaves the active meta and all it references
    /// untouched. The pages written depend on the change, not on the graph size.
    ///
    /// Pages an open snapshot may still read (freed by an earlier checkpoint
    /// after the generation it pins) are not reused; they stay on the free list.
    ///
    /// After a failure that may have written (anything past the checks
    /// below), this and every later commit fail with STG-046.
    pub fn save(&mut self) -> Result<()> {
        self.refuse_if_failed()?;
        if !self.dirty {
            return Ok(());
        }
        let pending_facts = self.storage.get_pending_facts();
        let m = self.meta;
        let next_gen = m.next_generation()?;
        // Cleared only when the commit completes.
        self.failed = true;

        let mut backend = self.lock()?;
        let mut alloc =
            PageAllocator::from_chain(m.freelist_head, m.freelist_count, m.page_count, next_gen)
                .with_quarantine(self.storage.pages_in_force());
        let encoded = encode(
            &pending_facts,
            &m,
            &mut alloc,
            &mut *backend,
            &self.page_cache,
        )?;
        let remembered = self
            .remembered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .advance(&encoded.index[0])?;
        let added =
            u64::try_from(encoded.index[0].len()).map_err(|_| err_coded!(ErrorCode::Stg024))?;
        let (next_eid, next_iid) = (encoded.next_eid, encoded.next_iid);
        let Encoded { index, dict, .. } = encoded;
        let mut freed: Vec<u64> = Vec::new();
        let mut roots = m.tree_roots();
        for (root, entries) in roots.iter_mut().zip(index.into_iter().chain([dict])) {
            *root = cow_insert(
                *root,
                entries,
                &mut *backend,
                &self.page_cache,
                &mut alloc,
                &mut freed,
            )?;
        }
        let [eavt_root, aevt_root, avet_root, vaet_root, dict_root] = roots;
        let quarantine = freed.clone();
        let (freelist_head, freelist_count, listed) =
            alloc.finish_free_list(freed, &mut *backend, &self.page_cache)?;

        backend.sync()?;

        let new_meta = MetaPage {
            generation: next_gen,
            page_count: alloc.next_append(),
            fact_count: m
                .fact_count
                .checked_add(added)
                .ok_or_else(|| err_coded!(ErrorCode::Int048, "fact_count overflow"))?,
            last_checkpointed_tx_count: self.storage.current_tx_count(),
            eavt_root,
            aevt_root,
            avet_root,
            vaet_root,
            dict_root,
            next_eid,
            next_iid,
            freelist_head,
            freelist_count,
            ..m
        };
        check_written(&*backend, &new_meta)?;
        backend.write_page(slot_page(next_gen), &new_meta.encode())?;
        backend.sync()?;
        drop(backend);

        self.dirty = false;
        self.failed = false;
        let reader = self.activate(new_meta);
        *self.remembered.lock().unwrap_or_else(|e| e.into_inner()) = remembered;
        // `listed` includes quarantined ids; the browser layer withholds
        // those in force from release (`pins::split_released`).
        #[cfg(all(target_arch = "wasm32", feature = "browser"))]
        {
            self.released = listed;
        }
        #[cfg(not(all(target_arch = "wasm32", feature = "browser")))]
        drop(listed);
        // All pending facts are now in `reader`.
        self.storage
            .publish(reader, new_meta.generation, pending_facts.len(), quarantine);
        Ok(())
    }

    #[cfg(any(not(target_arch = "wasm32"), feature = "browser"))]
    /// Check the committed file (#373); also an image a browser database
    /// imports (#441). Never modifies it, and holds the
    /// backend lock only for each page read, so queries keep running.
    pub(crate) fn verify(&self) -> Result<verify::Findings> {
        let backend = MutexStorageBackend(self.backend.clone());
        let cache = PageCache::new(VERIFY_CACHE_PAGES);
        cache.set_generation_bound(self.meta.generation);
        Ok(verify::verify(&backend, &cache, self.meta))
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Rebuild EAVT, AEVT, AVET and VAET from an intact index and commit them,
    /// with the pending facts, as the next generation (#373).
    ///
    /// The source is chosen by [`verify::choose_source`]; with none, or with a
    /// damaged DICT, this fails with STG-041 and writes nothing. Like
    /// [`save`](Self::save), it writes only pages the active meta does not
    /// reference: ids from its free list that no walked page uses, then new
    /// pages at the end. The free list is derived again from the pages the new
    /// meta reaches, so a leaked or wrong free list is repaired too. Memory is
    /// O(facts): every index key is held for the bulk build. As in `save`, pages
    /// an open snapshot may still read are not reused.
    pub(crate) fn rebuild_indexes(&mut self) -> Result<()> {
        use crate::storage::btree::LeafCursor;
        use crate::storage::keys::{Index, KeyFact};
        use std::collections::BTreeSet;

        self.refuse_if_failed()?;

        let m = self.meta;
        let next_gen = m.next_generation()?;
        let pending_facts = self.storage.get_pending_facts();
        // Locked through a clone of the handle, so `self.failed` can be set
        // while the guard is held.
        let backend_handle = Arc::clone(&self.backend);
        let mut backend = backend_handle
            .lock()
            .map_err(|_| err_coded!(ErrorCode::Stg016))?;
        let cache = PageCache::new(VERIFY_CACHE_PAGES);
        cache.set_generation_bound(m.generation);

        // Choose the source and the ids that are safe to overwrite: free, not
        // walked, and not readable through an open snapshot.
        let in_force = self.storage.pages_in_force();
        let (source, pool, keep) = {
            let mut w = verify::Walker::new(&*backend, &cache, m);
            let scans: Vec<verify::IndexScan> = [Index::Eavt, Index::Aevt, Index::Avet]
                .into_iter()
                .map(|i| w.scan_index(i))
                .collect();
            let vaet = w.scan_index(Index::Vaet);
            let dict = w.scan_dict();
            if !dict.clean {
                bail_coded!(ErrorCode::Stg041, "the dictionary (DICT) is damaged");
            }
            let source = verify::choose_source(&scans).ok_or_else(|| {
                err_coded!(
                    ErrorCode::Stg041,
                    "no intact index agrees with another and more than one is intact, or none is"
                )
            })?;
            let mut keep: BTreeSet<u64> = dict.value_pages.clone();
            for s in scans.iter().chain([&vaet]) {
                keep.extend(s.nodes.iter().copied());
            }
            keep.extend(dict.nodes.iter().copied());
            let pool: BTreeSet<u64> = w
                .read_free_list()
                .map(|(ids, _)| {
                    ids.into_iter()
                        .filter(|id| !keep.contains(id) && !in_force.contains(id))
                        .collect()
                })
                .unwrap_or_default();
            (source, pool, keep)
        };

        // Nothing is written before this point (STG-041 leaves the file and
        // this handle as they were). Cleared only when the commit completes.
        self.failed = true;
        let mut alloc = PageAllocator::new(pool.into_iter().collect(), m.page_count, next_gen);
        let encoded = encode(
            &pending_facts,
            &m,
            &mut alloc,
            &mut *backend,
            &self.page_cache,
        )?;
        let (next_eid, next_iid) = (encoded.next_eid, encoded.next_iid);
        let Encoded {
            index: mut lists,
            dict,
            ..
        } = encoded;

        let source_root = match source {
            Index::Eavt => m.eavt_root,
            Index::Aevt => m.aevt_root,
            Index::Avet => m.avet_root,
            Index::Vaet => m.vaet_root,
        };
        if source_root != 0 {
            let mut cursor = LeafCursor::new(source_root, None, &*backend, &cache)?;
            while let Some((k, _)) = cursor.next_ref()? {
                let kf = KeyFact::decode(source, k)?;
                for (list, idx) in lists.iter_mut().zip(Index::ALL) {
                    if let Some(key) = kf.key(idx) {
                        list.push((key, Vec::new()));
                    }
                }
            }
        }
        for list in &mut lists {
            list.sort_unstable();
            list.dedup();
        }
        let fact_count =
            u64::try_from(lists[0].len()).map_err(|_| err_coded!(ErrorCode::Stg024))?;

        let mut roots = [0u64; 5];
        for (root, entries) in roots.iter_mut().zip(lists) {
            *root = build_btree(entries, &mut *backend, &self.page_cache, &mut alloc)?;
        }
        let mut replaced = Vec::new();
        roots[4] = cow_insert(
            m.dict_root,
            dict,
            &mut *backend,
            &self.page_cache,
            &mut alloc,
            &mut replaced,
        )?;
        let [eavt_root, aevt_root, avet_root, vaet_root, dict_root] = roots;
        let mut new_meta = MetaPage {
            generation: next_gen,
            page_count: alloc.next_append(),
            fact_count,
            last_checkpointed_tx_count: self.storage.current_tx_count(),
            eavt_root,
            aevt_root,
            avet_root,
            vaet_root,
            dict_root,
            next_eid,
            next_iid,
            freelist_head: 0,
            freelist_count: 0,
            ..m
        };

        // Every page from 2 up that the new meta does not reach is free. The
        // walk also checks what was just written.
        let reached = {
            let check = PageCache::new(VERIFY_CACHE_PAGES);
            check.set_generation_bound(next_gen);
            let mut w = verify::Walker::new(&*backend, &check, new_meta);
            let mut reached: BTreeSet<u64> = BTreeSet::new();
            for idx in Index::ALL {
                let s = w.scan_index(idx);
                if !s.clean {
                    bail_coded!(ErrorCode::Int049, "rebuilt index fails its own check");
                }
                reached.extend(s.nodes);
            }
            let d = w.scan_dict();
            if !d.clean {
                bail_coded!(
                    ErrorCode::Int049,
                    "dictionary fails its check after rebuild"
                );
            }
            reached.extend(d.nodes);
            reached.extend(d.value_pages);
            reached
        };
        let free: Vec<u64> = (2..alloc.next_append())
            .filter(|p| !reached.contains(p))
            .collect();
        // Pages the active generation used that the new one does not: a
        // snapshot on it may still read them.
        let quarantine: Vec<u64> = keep.difference(&reached).copied().collect();
        let mut chain_alloc = PageAllocator::new(Vec::new(), alloc.next_append(), next_gen);
        let (freelist_head, _) =
            freelist::write_chain(&free, &mut chain_alloc, &mut *backend, &self.page_cache)?;
        new_meta.freelist_head = freelist_head;
        new_meta.freelist_count = u64::try_from(free.len())
            .map_err(|_| err_coded!(ErrorCode::Int048, "free-list length"))?;
        new_meta.page_count = chain_alloc.next_append();

        backend.sync()?;
        check_written(&*backend, &new_meta)?;
        backend.write_page(slot_page(next_gen), &new_meta.encode())?;
        backend.sync()?;
        drop(backend);

        self.dirty = false;
        self.failed = false;
        let reader = self.activate(new_meta);
        self.storage
            .publish(reader, new_meta.generation, pending_facts.len(), quarantine);
        Ok(())
    }

    /// The committed state as a file of its own, one page at a time in
    /// page order (#441): every page the active meta counts, its meta page
    /// stamped `generation` (at least the active one) in that generation's
    /// slot, the other slot as `other` says, and zeros in every free page.
    /// Such a file holds nothing a later, interrupted commit wrote, so a
    /// native open with no WAL never finds evidence of one (STG-033) in it.
    /// A larger `generation` makes the image newer than any meta it replaces.
    #[cfg(any(test, all(target_arch = "wasm32", feature = "browser")))]
    pub(crate) fn write_image(
        &self,
        generation: u64,
        other: OtherSlot,
        mut emit: impl FnMut(u64, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let m = self.meta;
        if generation < m.generation {
            bail_coded!(
                ErrorCode::Int048,
                format!("image generation {generation} below {}", m.generation)
            );
        }
        let meta = MetaPage { generation, ..m };
        let free: std::collections::HashSet<u64> = if m.freelist_head == 0 {
            std::collections::HashSet::new()
        } else {
            let backend = self.lock()?;
            let probe = PageCache::new(0);
            probe.set_generation_bound(m.generation);
            let (ids, _) = freelist::read_chain(m.freelist_head, &*backend, &probe, m.page_count)?;
            ids.into_iter().collect()
        };
        let zeros = vec![0u8; PAGE_SIZE];
        for id in 0..m.page_count {
            if id == slot_page(generation) {
                emit(id, &meta.encode())?;
            } else if id < 2 {
                // Initial creation can stop after page 0, before the blank
                // second slot. Only an absent slot is synthesized; a failed
                // read of a slot that exists must still propagate.
                let backend = self.lock()?;
                let page = if id < backend.page_count()? {
                    backend.read_page(id)?
                } else {
                    zeros.clone()
                };
                let keep = matches!(other, OtherSlot::KeepOlder)
                    && matches!(MetaPage::decode(&page), SlotState::Valid(o) if o.generation < generation);
                emit(id, if keep { &page } else { &zeros })?;
            } else if free.contains(&id) {
                emit(id, &zeros)?;
            } else {
                let page = self.lock()?.read_page(id)?;
                emit(id, &page)?;
            }
        }
        Ok(())
    }

    fn refuse_if_failed(&self) -> Result<()> {
        if self.failed {
            bail_coded!(ErrorCode::Stg046);
        }
        Ok(())
    }

    /// Whether a commit failed after it may have written (STG-046).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn failed(&self) -> bool {
        self.failed
    }

    /// Get a reference to the underlying fact storage
    pub fn storage(&self) -> &FactStorage {
        &self.storage
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// The `last_checkpointed_tx_count` recorded in the active meta page.
    ///
    /// Used by WAL replay to skip entries already present in the main file.
    pub fn last_checkpointed_tx_count(&self) -> u64 {
        self.meta.last_checkpointed_tx_count
    }

    #[cfg(any(not(target_arch = "wasm32"), feature = "browser"))]
    /// The active meta page's generation. A WAL created now records it as its
    /// base generation.
    pub fn generation(&self) -> u64 {
        self.meta.generation
    }

    /// The active meta page (for tests).
    #[cfg(test)]
    pub(crate) fn meta(&self) -> MetaPage {
        self.meta
    }

    #[cfg(any(not(target_arch = "wasm32"), feature = "browser", test))]
    /// Mark storage as dirty (needs saving)
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Force the dirty flag to true regardless of current state.
    ///
    /// Used by checkpoint to ensure save() always writes even if no new
    /// facts have been added since the last save.
    pub fn force_dirty(&mut self) {
        self.mark_dirty();
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Check if storage has unsaved changes
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Forget unsaved changes, so dropping this storage commits nothing. Used
    /// by an abandoned log writer, whose file is deleted next (#431), and on
    /// close under `wal_checkpoint_threshold(usize::MAX)`, whose WAL keeps
    /// the pending facts (#476).
    #[cfg(any(not(target_arch = "wasm32"), feature = "browser"))]
    pub(crate) fn discard(&mut self) {
        self.dirty = false;
    }
}

impl<B: StorageBackend + 'static> Drop for PersistentFactStorage<B> {
    fn drop(&mut self) {
        // Auto-save on drop, unless an earlier commit failed: the WAL still
        // holds everything, and the next open replays it.
        if self.dirty && !self.failed {
            let _ = self.save();
        }
    }
}

/// The chosen meta's `page_count` must not pass the end of the file, which
/// holds `file_pages` pages (#497). Every commit writes its pages before its
/// meta, so a shorter file lost its tail after the commit (an interrupted copy).
/// The other slot is not tried: a valid newer meta means its commit happened,
/// and opening at the older one would silently drop it. Pages 0 and 1 are the
/// meta slots, and a missing slot B reads as empty: a new file torn after its
/// generation-1 meta but before page 1 counts as two pages. A sparse store
/// (the browser buffer) has no length to check.
fn check_fits(backend: &dyn StorageBackend, m: &MetaPage) -> Result<()> {
    if !backend.holds_every_page() {
        return Ok(());
    }
    let file_pages = backend.page_count()?;
    if m.page_count > file_pages.max(2) {
        bail_coded!(ErrorCode::Stg044, m.page_count, file_pages);
    }
    Ok(())
}

/// Before a meta is written: every page it counts reached the backend, so
/// [`check_fits`] holds for it on the next open (#497).
fn check_written(backend: &dyn StorageBackend, m: &MetaPage) -> Result<()> {
    if !backend.holds_every_page() {
        return Ok(());
    }
    let have = backend.page_count()?.max(2);
    if have < m.page_count {
        bail_coded!(
            ErrorCode::Int049,
            format!(
                "meta counts {} pages but only {have} were written",
                m.page_count
            )
        );
    }
    Ok(())
}

/// Fail with STG-047 if the WAL was created at a generation later than `g`,
/// the newest this file holds (#535). A WAL is created at the generation
/// active at the time and deleted after the next checkpoint commits, so its
/// base is never newer than the file it belongs to: the file is an older copy,
/// such as a restored backup. A base at or below `g` is fine (a crash between
/// a checkpoint's commit and its WAL delete leaves an older base, #457).
fn check_wal_not_later(g: u64, wal_base: Option<u64>) -> Result<()> {
    match wal_base {
        Some(b) if b > g => bail_coded!(ErrorCode::Stg047, b, g),
        _ => Ok(()),
    }
}

/// Exactly one meta slot is valid, at generation `g`. Fail with STG-033 if a
/// later commit `g + 1` completed and its meta was lost (spec §4.1.1 table).
fn check_single_valid(
    backend: &dyn StorageBackend,
    m: MetaPage,
    wal_base: Option<u64>,
) -> Result<()> {
    let g = m.generation;
    match wal_base {
        // The WAL has existed since generation `b <= g` and is deleted only after
        // a durable commit, so it holds every fact that is not in `g`.
        Some(b) if b <= g => Ok(()),
        Some(b) => bail_coded!(ErrorCode::Stg033, g, format!("WAL base generation {b}")),
        None => {
            // Without a WAL, look where `g + 1` could have written: `M_g`'s free
            // list and the pages past `M_g.page_count`.
            let next = m.next_generation()?;
            let probe = PageCache::new(0);
            probe.set_generation_bound(g);
            let (free, _) = if m.freelist_head != 0 {
                freelist::read_chain(m.freelist_head, backend, &probe, m.page_count)?
            } else {
                (Vec::new(), Vec::new())
            };
            let end = backend.page_count()?;
            for id in free.into_iter().chain(m.page_count..end) {
                let Ok(p) = backend.read_page(id) else {
                    continue;
                };
                if page::verify(&p, id, u64::MAX).is_ok() && page::page_generation(&p)? == next {
                    bail_coded!(
                        ErrorCode::Stg033,
                        g,
                        format!("page {id} was written by generation {next}")
                    );
                }
            }
            Ok(())
        }
    }
}

/// True if `page0` is a torn write of the empty generation-1 meta onto a new
/// file: a prefix of its bytes, then zeros, with page 1 (if present) all zero.
/// Such a file never committed anything, so it is safe to initialise again.
fn is_torn_initial_meta(backend: &dyn StorageBackend, page0: &[u8]) -> Result<bool> {
    if !is_initial_meta_prefix(page0) {
        return Ok(false);
    }
    if backend.page_count()? > 1 && backend.read_page(1)?.iter().any(|&b| b != 0) {
        return Ok(false);
    }
    Ok(true)
}

/// True if `bytes` are a prefix of the empty generation-1 meta, then zeros:
/// what a torn write of `init_empty`'s page 0 can leave.
fn is_initial_meta_prefix(bytes: &[u8]) -> bool {
    let expected = MetaPage::empty(1).encode();
    let written = bytes
        .iter()
        .rposition(|&b| b != 0)
        .map_or(0, |i| i.saturating_add(1));
    bytes.get(..written) == expected.get(..written)
}

/// Encode `facts` for a checkpoint on top of `m`'s dictionary: assign ids,
/// write new long values to fresh value pages, and build every tree's entries.
fn encode(
    facts: &[Fact],
    m: &MetaPage,
    alloc: &mut PageAllocator,
    backend: &mut dyn StorageBackend,
    cache: &PageCache,
) -> Result<Encoded> {
    let mut encoder = Encoder::new(m.next_eid, m.next_iid);
    {
        let mut dict = DictReader::new(m.dict_root, &*backend, cache);
        for f in facts {
            encoder.stage(f, &mut dict)?;
        }
    }
    encoder.finish(alloc, backend, cache)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::graph::types::Value;
    use crate::query::datalog::types::AsOf;
    use crate::storage::TxBound;
    use crate::storage::backend::FaultInjectingBackend;
    use crate::storage::backend::MemoryBackend;
    use crate::storage::btree::collect_leaf_pages;
    use crate::storage::keys::Index;
    use crate::storage::reader::all_entries_as_facts;
    use std::collections::BTreeSet;
    use uuid::Uuid;

    fn entity(i: u128) -> Uuid {
        Uuid::from_u128(i + 1)
    }

    fn code(e: anyhow::Error) -> &'static str {
        crate::error::MinigrafError::from(e).code()
    }

    /// Page ids the meta references: tree nodes, value pages (through DICT's
    /// long-value entries), free-list chain pages.
    fn reachable(meta: &MetaPage, backend: &dyn StorageBackend) -> BTreeSet<u64> {
        let cache = PageCache::new(0);
        let mut nodes = Vec::new();
        for root in meta.tree_roots() {
            if root != 0 {
                collect_leaf_pages(root, backend, &cache, Some(&mut nodes)).unwrap();
            }
        }
        let mut set: BTreeSet<u64> = nodes.into_iter().collect();
        if meta.dict_root != 0 {
            let prefix = [crate::storage::keys::DICT_LONG_VALUE];
            for (k, _) in
                crate::storage::btree::prefix_scan(meta.dict_root, &prefix, backend, &cache)
                    .unwrap()
            {
                set.insert(crate::storage::keys::dict_long_value_ref(&k).unwrap().page);
            }
        }
        if meta.freelist_head != 0 {
            let (_, chain) =
                freelist::read_chain(meta.freelist_head, backend, &cache, meta.page_count).unwrap();
            set.extend(chain);
        }
        set
    }

    /// Spec §11 invariant: reachable pages and free ids are disjoint and together
    /// cover `2..page_count` exactly; every reachable page verifies.
    fn assert_space_accounted(meta: &MetaPage, backend: &dyn StorageBackend) {
        let reach = reachable(meta, backend);
        let free: Vec<u64> = if meta.freelist_head == 0 {
            Vec::new()
        } else {
            freelist::read_chain(
                meta.freelist_head,
                backend,
                &PageCache::new(0),
                meta.page_count,
            )
            .unwrap()
            .0
        };
        assert_eq!(free.len() as u64, meta.freelist_count, "freelist_count");
        let free_set: BTreeSet<u64> = free.iter().copied().collect();
        assert_eq!(free_set.len(), free.len(), "duplicate free id");
        assert!(
            reach.is_disjoint(&free_set),
            "a free page is still referenced"
        );
        let all: BTreeSet<u64> = (2..meta.page_count).collect();
        let union: BTreeSet<u64> = reach.union(&free_set).copied().collect();
        assert!(union == all, "pages leaked or out of range");
        for &id in &reach {
            page::verify(&backend.read_page(id).unwrap(), id, meta.generation)
                .expect("reachable page verifies");
        }
    }

    /// The four indexes hold the same facts (VAET: the ref facts), each in its
    /// own key order, and EAVT holds `fact_count` entries.
    fn assert_indexes_exact(meta: &MetaPage, backend: &dyn StorageBackend) {
        let cache = PageCache::new(0);
        let facts = |index, root| {
            type IndexedFact = (Uuid, String, Vec<u8>, u64, i64, i64, bool);
            let mut v: Vec<IndexedFact> =
                all_entries_as_facts(index, root, meta.dict_root, backend, &cache)
                    .unwrap()
                    .into_iter()
                    .map(|f| {
                        (
                            f.entity,
                            f.attribute,
                            crate::storage::index::encode_value(&f.value),
                            f.tx_count,
                            f.valid_from,
                            f.valid_to,
                            f.asserted,
                        )
                    })
                    .collect();
            v.sort();
            v
        };
        let e = facts(Index::Eavt, meta.eavt_root);
        assert_eq!(e.len() as u64, meta.fact_count, "fact_count");
        assert!(
            facts(Index::Aevt, meta.aevt_root) == e,
            "AEVT differs from EAVT"
        );
        assert!(
            facts(Index::Avet, meta.avet_root) == e,
            "AVET differs from EAVT"
        );
        let refs: Vec<_> = e
            .iter()
            .filter(|f| f.2.first() == Some(&0x06))
            .cloned()
            .collect();
        assert!(
            facts(Index::Vaet, meta.vaet_root) == refs,
            "VAET differs from EAVT refs"
        );
    }

    /// One transact of `n` facts: new and reused entities, strings and refs.
    fn transact_mixed<B: StorageBackend + 'static>(
        pfs: &mut PersistentFactStorage<B>,
        next_entity: &mut u128,
        n: usize,
        seed: u64,
    ) {
        let mut batch = Vec::new();
        for i in 0..n {
            let k = seed.wrapping_mul(31).wrapping_add(i as u64);
            let e = if *next_entity == 0 || k.is_multiple_of(3) {
                *next_entity += 1;
                entity(*next_entity)
            } else {
                entity(u128::from(k) % *next_entity + 1)
            };
            let value = if k.is_multiple_of(4) {
                Value::Ref(entity(u128::from(k / 4) % *next_entity + 1))
            } else {
                Value::String(format!("v{k}"))
            };
            batch.push((e, format!(":a{}", k % 5), value));
        }
        pfs.storage().transact(batch, None).unwrap();
        pfs.mark_dirty();
    }

    fn put_batch<B: StorageBackend + 'static>(
        pfs: &mut PersistentFactStorage<B>,
        ids: std::ops::Range<u128>,
    ) {
        let batch = ids
            .map(|i| (entity(i), ":test/n".to_string(), Value::Integer(i as i64)))
            .collect();
        pfs.storage().transact(batch, None).unwrap();
        pfs.mark_dirty();
    }

    fn count_n<B: StorageBackend + 'static>(pfs: &PersistentFactStorage<B>) -> usize {
        pfs.storage()
            .get_facts_by_attribute(&":test/n".to_string())
            .unwrap()
            .len()
    }

    /// Records the id of every page written.
    #[derive(Clone)]
    struct RecordingBackend {
        inner: MemoryBackend,
        written: Arc<Mutex<Vec<u64>>>,
    }

    impl StorageBackend for RecordingBackend {
        fn write_page(&mut self, page_id: u64, data: &[u8]) -> Result<()> {
            self.written.lock().unwrap().push(page_id);
            self.inner.write_page(page_id, data)
        }
        fn read_page(&self, page_id: u64) -> Result<Vec<u8>> {
            self.inner.read_page(page_id)
        }
        fn sync(&mut self) -> Result<()> {
            Ok(())
        }
        fn page_count(&self) -> Result<u64> {
            self.inner.page_count()
        }
        fn close(&mut self) -> Result<()> {
            Ok(())
        }
        fn backend_name(&self) -> &'static str {
            "recording"
        }
    }

    // ── save ────────────────────────────────────────────────────────────────

    /// Many saves: indexes stay exact, space is fully accounted for, and no
    /// save writes a page the previous meta references (spec §8.1).
    #[test]
    fn saves_never_write_committed_pages_and_account_for_all_space() {
        let rec = RecordingBackend {
            inner: MemoryBackend::new(),
            written: Arc::new(Mutex::new(Vec::new())),
        };
        let log = rec.written.clone();
        let mem = rec.inner.clone();
        let mut pfs = PersistentFactStorage::new(rec, 64).unwrap();
        let mut next_entity = 0;
        for round in 0..25u64 {
            let before = pfs.meta();
            let committed = reachable(&before, &mem);
            log.lock().unwrap().clear();
            let n = 1 + ((round * 37) % 60) as usize;
            transact_mixed(&mut pfs, &mut next_entity, n, round);
            pfs.save().unwrap();
            let after = pfs.meta();
            assert_eq!(after.generation, before.generation + 1);
            for &id in log.lock().unwrap().iter() {
                assert!(!committed.contains(&id), "save overwrote a committed page");
                assert_ne!(id, slot_page(before.generation), "active meta overwritten");
            }
            assert_space_accounted(&after, &mem);
            assert_indexes_exact(&after, &mem);
        }
        // Freed tree pages are reused: the file does not grow by a full copy
        // of the trees per save.
        let m = pfs.meta();
        assert!(m.freelist_count > 0, "old tree pages are on the free list");
    }

    // ── pins and quarantine (#543) ──────────────────────────────────────────

    /// Pages a reader of `meta` reads: `reachable` without the free-list chain.
    fn read_pages(meta: &MetaPage, backend: &dyn StorageBackend) -> BTreeSet<u64> {
        let mut set = reachable(meta, backend);
        let (_, chain) = freelist::read_chain(
            meta.freelist_head,
            backend,
            &PageCache::new(0),
            meta.page_count,
        )
        .unwrap();
        for id in chain {
            set.remove(&id);
        }
        set
    }

    fn committed_set(snap: &crate::graph::storage::Snapshot) -> Vec<FactKey> {
        as_set(
            snap.committed
                .as_ref()
                .expect("a committed reader")
                .all_facts()
                .unwrap(),
        )
    }

    /// Pin a generation, then run `commit` (a save or a rebuild) repeatedly:
    /// no commit writes a page the pinned generation reads, the pinned reader
    /// still returns its facts, and space stays accounted for. Once the pin is
    /// dropped, the next commits reuse the pages it held.
    fn check_pin_holds_pages(commit: impl Fn(&mut PersistentFactStorage<RecordingBackend>)) {
        let rec = RecordingBackend {
            inner: MemoryBackend::new(),
            written: Arc::new(Mutex::new(Vec::new())),
        };
        let log = rec.written.clone();
        let mem = rec.inner.clone();
        let mut pfs = PersistentFactStorage::new(rec, 64).unwrap();
        let mut next_entity = 0;
        for round in 0..4u64 {
            transact_mixed(&mut pfs, &mut next_entity, 40, round);
            pfs.save().unwrap();
        }
        let snap = pfs.storage().snapshot().unwrap();
        let pinned = read_pages(&pfs.meta(), &mem);
        let expect = committed_set(&snap);
        let mut released: BTreeSet<u64> = BTreeSet::new();
        for round in 4..14u64 {
            log.lock().unwrap().clear();
            transact_mixed(&mut pfs, &mut next_entity, 30, round);
            commit(&mut pfs);
            for id in log.lock().unwrap().iter() {
                assert!(!pinned.contains(id), "a commit wrote a page the pin reads");
            }
            assert!(committed_set(&snap) == expect, "pinned reader changed");
            let m = pfs.meta();
            assert_space_accounted(&m, &mem);
            assert!(pfs.verify().unwrap().problems.is_empty(), "verify clean");
            released.extend(pinned.difference(&read_pages(&m, &mem)));
        }
        assert!(!released.is_empty(), "commits freed pinned pages");

        drop(snap);
        assert!(
            pfs.storage().pages_in_force().is_empty(),
            "quarantine dropped"
        );
        // Every id the pin held is free and may be handed out again: commit
        // until the file grows, which takes the ids before any append.
        log.lock().unwrap().clear();
        let mut round = 14u64;
        let start = pfs.meta().page_count;
        while pfs.meta().page_count == start {
            transact_mixed(&mut pfs, &mut next_entity, 30, round);
            commit(&mut pfs);
            assert_space_accounted(&pfs.meta(), &mem);
            round += 1;
        }
        let written: BTreeSet<u64> = log.lock().unwrap().iter().copied().collect();
        assert!(
            !written.is_disjoint(&released),
            "pages held by the pin are reused once it is dropped"
        );
        assert!(pfs.verify().unwrap().problems.is_empty());
    }

    #[test]
    fn pinned_generation_pages_survive_saves() {
        check_pin_holds_pages(|pfs| pfs.save().unwrap());
    }

    #[test]
    fn pinned_generation_pages_survive_rebuilds() {
        check_pin_holds_pages(|pfs| pfs.rebuild_indexes().unwrap());
    }

    #[test]
    fn pinned_generation_pages_survive_saves_and_rebuilds() {
        let flip = std::cell::Cell::new(false);
        check_pin_holds_pages(|pfs| {
            flip.set(!flip.get());
            if flip.get() {
                pfs.save().unwrap()
            } else {
                pfs.rebuild_indexes().unwrap()
            }
        });
    }

    #[test]
    fn generations_alternate_between_the_two_meta_pages() {
        let mem = MemoryBackend::new();
        let mut pfs = PersistentFactStorage::new(mem.clone(), 16).unwrap();
        assert_eq!(pfs.generation(), 1);
        for g in 2..6u64 {
            put_batch(&mut pfs, u128::from(g) * 10..u128::from(g) * 10 + 3);
            pfs.save().unwrap();
            let page = mem.read_page(slot_page(g)).unwrap();
            match MetaPage::decode(&page) {
                SlotState::Valid(m) => assert_eq!(m.generation, g),
                _ => panic!("slot for the new generation must be valid"),
            }
            let other = mem.read_page(slot_page(g - 1)).unwrap();
            match MetaPage::decode(&other) {
                SlotState::Valid(m) => assert_eq!(m.generation, g - 1),
                _ => panic!("the previous generation stays valid"),
            }
        }
    }

    #[test]
    fn new_file_gets_an_empty_generation_1_meta() {
        let mem = MemoryBackend::new();
        let pfs = PersistentFactStorage::new(mem.clone(), 16).unwrap();
        assert_eq!(pfs.storage().fact_count(), 0);
        assert_eq!(pfs.last_checkpointed_tx_count(), 0);
        drop(pfs);
        assert_eq!(mem.page_count().unwrap(), 2);
        match MetaPage::decode(&mem.read_page(0).unwrap()) {
            SlotState::Valid(m) => assert!(m == MetaPage::empty(1), "empty gen-1 meta"),
            _ => panic!("page 0 must hold the initial meta"),
        }
        assert!(matches!(
            MetaPage::decode(&mem.read_page(1).unwrap()),
            SlotState::Empty
        ));
        // Reopening an untouched new file is fine (g == 1, slot B empty, no WAL).
        let pfs = PersistentFactStorage::new(mem, 16).unwrap();
        assert_eq!(pfs.generation(), 1);
    }

    #[test]
    fn torn_initial_meta_is_initialised_again() {
        for n in [1usize, 16, 40, 2000] {
            let mut mem = MemoryBackend::new();
            let mut page = vec![0u8; PAGE_SIZE];
            page[..n].copy_from_slice(&MetaPage::empty(1).encode()[..n]);
            mem.write_page(0, &page).unwrap();
            let pfs = PersistentFactStorage::new(mem.clone(), 16).expect("re-init");
            assert_eq!(pfs.generation(), 1);
            drop(pfs);
            // Also with a blank page 1 (torn before page 1 was written).
            let mut mem = MemoryBackend::new();
            mem.write_page(0, &page).unwrap();
            mem.write_page(1, &[0u8; PAGE_SIZE]).unwrap();
            let pfs = PersistentFactStorage::new(mem, 16).expect("re-init with page 1");
            assert_eq!(pfs.generation(), 1);
        }
        // Foreign bytes are never overwritten.
        let mut mem = MemoryBackend::new();
        mem.write_page(0, &vec![0xAA; PAGE_SIZE]).unwrap();
        assert_eq!(
            code(PersistentFactStorage::new(mem.clone(), 16).err().unwrap()),
            "STG-002"
        );
        assert!(mem.read_page(0).unwrap().iter().all(|&b| b == 0xAA));
    }

    #[test]
    fn file_backed_reopen_sees_every_save() {
        use crate::storage::backend::FileBackend;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.graph");
        let mut next_entity = 0;
        let last = {
            let mut pfs =
                PersistentFactStorage::new(FileBackend::open(&path).unwrap(), 16).unwrap();
            for round in 0..5 {
                transact_mixed(&mut pfs, &mut next_entity, 40, round);
                pfs.save().unwrap();
            }
            pfs.meta()
        };
        let pfs = PersistentFactStorage::new(FileBackend::open(&path).unwrap(), 16).unwrap();
        assert!(pfs.meta() == last, "reopen picks the last committed meta");
        assert_eq!(pfs.storage().fact_count(), 200);
        let backend = pfs.lock().unwrap();
        assert_space_accounted(&last, &*backend);
    }

    #[test]
    fn test_page_cache_capacity_reflects_constructed_value() {
        let zero_cap = PersistentFactStorage::new(MemoryBackend::new(), 0).unwrap();
        assert_eq!(zero_cap.page_cache_capacity(), 0);
        let nonzero_cap = PersistentFactStorage::new(MemoryBackend::new(), 64).unwrap();
        assert_eq!(nonzero_cap.page_cache_capacity(), 64);
    }

    #[test]
    fn same_tx_multi_value_visible_through_entity_and_attribute_lookups_before_save() {
        let pfs = PersistentFactStorage::new(MemoryBackend::new(), 256).unwrap();
        let e = Uuid::from_u128(42);
        pfs.storage()
            .transact(
                vec![
                    (e, ":kind".to_string(), Value::Keyword(":k/a".to_string())),
                    (e, ":kind".to_string(), Value::Keyword(":k/b".to_string())),
                ],
                None,
            )
            .unwrap();
        assert_eq!(pfs.storage().get_facts_by_entity(&e).unwrap().len(), 2);
        assert_eq!(
            pfs.storage()
                .get_facts_by_attribute(&":kind".to_string())
                .unwrap()
                .len(),
            2
        );
    }

    /// A committed live read of an entity or attribute the DICT does not
    /// hold reads nothing.
    #[test]
    fn live_facts_of_unknown_ids_are_empty() {
        use crate::storage::Scan;
        let mut pfs = PersistentFactStorage::new(MemoryBackend::new(), 256).unwrap();
        pfs.storage()
            .transact(
                vec![(entity(1), ":name".to_string(), Value::Integer(1))],
                None,
            )
            .unwrap();
        pfs.mark_dirty();
        pfs.save().unwrap();
        let snap = pfs.storage().snapshot().unwrap();
        let reader = snap.committed.as_ref().expect("a committed generation");
        let (known, unknown) = (entity(1), entity(2));
        for scan in [
            Scan::Entity(&unknown),
            Scan::EntityAttribute(&unknown, ":name"),
            Scan::EntityAttribute(&known, ":age"),
            Scan::Attribute(":age"),
        ] {
            assert!(reader.live_facts(scan, None).unwrap().is_empty());
        }
        assert_eq!(
            reader.live_facts(Scan::Entity(&known), None).unwrap().len(),
            1
        );
    }

    #[test]
    fn save_and_reopen_preserve_facts_tx_id_and_tx_count() {
        let mut pfs = PersistentFactStorage::new(MemoryBackend::new(), 256).unwrap();
        let alice = entity(1);
        let bob = entity(2);
        pfs.storage()
            .transact(
                vec![
                    (
                        alice,
                        ":name".to_string(),
                        Value::String("Alice".to_string()),
                    ),
                    (alice, ":friend".to_string(), Value::Ref(bob)),
                ],
                None,
            )
            .unwrap();
        pfs.storage().transact(vec![], None).unwrap(); // empty tx still counts
        let tx_id = pfs.storage().get_all_facts().unwrap()[0].tx_id;
        pfs.mark_dirty();
        pfs.save().unwrap();
        assert_eq!(pfs.last_checkpointed_tx_count(), 2);

        let pfs2 = PersistentFactStorage::new(pfs.into_backend().unwrap(), 256).unwrap();
        assert_eq!(pfs2.last_checkpointed_tx_count(), 2);
        assert_eq!(pfs2.storage().get_all_facts().unwrap()[0].tx_id, tx_id);
        let facts = pfs2.storage().get_facts_by_entity(&alice).unwrap();
        assert_eq!(facts.len(), 2, "EAVT resolves both facts after reopen");
        assert!(facts.iter().any(|f| matches!(f.value, Value::Ref(_))));
    }

    #[test]
    fn stream_all_returns_committed_facts_in_insertion_order() {
        let mut pfs = PersistentFactStorage::new(MemoryBackend::new(), 16).unwrap();
        for b in 0..4u128 {
            put_batch(&mut pfs, b * 50..(b + 1) * 50);
            pfs.save().unwrap();
        }
        let all = pfs.storage().get_all_facts().unwrap();
        let ns: Vec<i64> = all
            .iter()
            .map(|f| match f.value {
                Value::Integer(n) => n,
                _ => -1,
            })
            .collect();
        assert_eq!(ns, (0..200).collect::<Vec<i64>>());
    }

    #[test]
    fn save_with_poisoned_backend_mutex_returns_stg_016() {
        let mut pfs = PersistentFactStorage::new(MemoryBackend::new(), 16).unwrap();
        put_batch(&mut pfs, 0..1);
        let backend = pfs.backend.clone();
        let handle = std::thread::spawn(move || {
            let _guard = backend.lock().unwrap();
            panic!("deliberate poison for STG-016 regression test");
        });
        let _ = handle.join();
        let err = pfs.save().expect_err("poisoned mutex must fail");
        assert_eq!(code(err), "STG-016");
        pfs.dirty = false;
    }

    // ── meta selection (spec §4.1.1) ────────────────────────────────────────

    /// A store with generations 1..=3 committed (gen 3 in page 0, gen 2 in page 1).
    fn three_generations() -> MemoryBackend {
        let mem = MemoryBackend::new();
        let mut pfs = PersistentFactStorage::new(mem.clone(), 16).unwrap();
        put_batch(&mut pfs, 0..20);
        pfs.save().unwrap();
        put_batch(&mut pfs, 20..40);
        pfs.save().unwrap();
        assert_eq!(pfs.generation(), 3);
        mem
    }

    fn damage(mem: &mut MemoryBackend, page_id: u64) {
        let mut p = mem.read_page(page_id).unwrap();
        p[30] ^= 0xFF;
        mem.write_page(page_id, &p).unwrap();
    }

    fn open_mem(
        mem: &MemoryBackend,
        wal: Option<u64>,
    ) -> Result<PersistentFactStorage<MemoryBackend>> {
        PersistentFactStorage::open(mem.clone(), 16, wal)
    }

    fn snapshot(mem: &MemoryBackend) -> Vec<Vec<u8>> {
        (0..mem.page_count().unwrap())
            .map(|i| mem.read_page(i).unwrap_or_default())
            .collect()
    }

    #[test]
    fn both_valid_opens_the_higher_generation() {
        let mem = three_generations();
        let pfs = open_mem(&mem, None).unwrap();
        assert_eq!(pfs.generation(), 3);
        assert_eq!(count_n(&pfs), 40);
    }

    #[test]
    fn torn_newest_with_wal_base_g_opens_at_g() {
        let mut mem = three_generations();
        damage(&mut mem, slot_page(3));
        let pfs = open_mem(&mem, Some(2)).unwrap();
        assert_eq!(pfs.generation(), 2);
        assert_eq!(count_n(&pfs), 20, "gen 2 holds the first batch only");
        // A WAL older than g holds every later fact too.
        assert_eq!(open_mem(&mem, Some(1)).unwrap().generation(), 2);
    }

    #[test]
    fn wal_from_a_later_generation_is_stg_047() {
        // Both slots valid (gens 2 and 3): a WAL created at gen 4 belongs to
        // a later state of the file, such as the one this copy was taken from.
        let mem = three_generations();
        let before = snapshot(&mem);
        assert_eq!(code(open_mem(&mem, Some(4)).err().unwrap()), "STG-047");
        let ro = PersistentFactStorage::open_read_only(mem.clone(), 16, Some(4));
        assert_eq!(code(ro.err().unwrap()), "STG-047");
        assert!(
            snapshot(&mem) == before,
            "a failed open must not modify the file"
        );
        // A WAL at or below the chosen generation replays as before (#457).
        for b in 1..=3 {
            assert_eq!(open_mem(&mem, Some(b)).unwrap().generation(), 3);
        }
    }

    #[test]
    fn wal_later_than_a_single_generation_file_is_stg_047() {
        // Gen 1 only: page 1 was never written as a meta page.
        let mem = MemoryBackend::new();
        assert_eq!(open_mem(&mem, None).unwrap().generation(), 1);
        assert_eq!(open_mem(&mem, Some(1)).unwrap().generation(), 1);
        assert_eq!(code(open_mem(&mem, Some(2)).err().unwrap()), "STG-047");
    }

    #[test]
    fn wal_later_than_a_new_or_v7_file_is_stg_047() {
        // An empty file next to a WAL from generation 2.
        let mem = MemoryBackend::new();
        assert_eq!(code(open_mem(&mem, Some(2)).err().unwrap()), "STG-047");
        assert_eq!(mem.page_count().unwrap(), 0, "nothing initialised");
        assert_eq!(open_mem(&mem, Some(1)).unwrap().generation(), 1);
        // A v7 file migrates to generation 1; a v2.x WAL reads as base 1.
        let v7 = v7_file(&sample_facts(3), 3);
        let before = snapshot(&v7);
        assert_eq!(code(open_mem(&v7, Some(2)).err().unwrap()), "STG-047");
        assert!(snapshot(&v7) == before, "not migrated");
        assert_eq!(open_mem(&v7, Some(1)).unwrap().generation(), 1);
    }

    #[test]
    fn wal_newer_than_the_valid_meta_is_stg_033() {
        let mut mem = three_generations();
        damage(&mut mem, slot_page(3));
        let before = snapshot(&mem);
        assert_eq!(code(open_mem(&mem, Some(3)).err().unwrap()), "STG-033");
        assert!(
            snapshot(&mem) == before,
            "a failed open must not modify the file"
        );
    }

    #[test]
    fn no_wal_with_next_generation_pages_is_stg_033() {
        // Pages of gen 3 exist past gen 2's page_count.
        let mut mem = three_generations();
        damage(&mut mem, slot_page(3));
        assert_eq!(code(open_mem(&mem, None).err().unwrap()), "STG-033");

        // A gen-4 page on gen 3's free list, and nothing past its page_count:
        // keep only gen 3's extent of the file and drop gen 4's meta.
        let mem = three_generations();
        let m3 = match MetaPage::decode(&mem.read_page(slot_page(3)).unwrap()) {
            SlotState::Valid(m) => m,
            _ => panic!("gen 3 valid"),
        };
        let cache = PageCache::new(0);
        let (free, _) =
            freelist::read_chain(m3.freelist_head, &mem, &cache, m3.page_count).unwrap();
        let target = *free.first().expect("gen 3 has free pages");
        let mut trimmed = MemoryBackend::new();
        for id in 0..m3.page_count {
            trimmed.write_page(id, &mem.read_page(id).unwrap()).unwrap();
        }
        // Slot of gen 4 (page 1) is damaged: it held gen 2, now rotted.
        damage(&mut trimmed, slot_page(4));
        // No evidence yet: opens at gen 3.
        assert_eq!(open_mem(&trimmed, None).unwrap().generation(), 3);
        let alloc = PageAllocator::new(Vec::new(), 0, 4);
        alloc
            .write(
                &mut trimmed,
                &cache,
                target,
                page::new_page(page::PAGE_TYPE_LEAF, 0),
            )
            .unwrap();
        assert_eq!(code(open_mem(&trimmed, None).err().unwrap()), "STG-033");
    }

    #[test]
    fn no_wal_and_no_evidence_opens_at_g() {
        // The older slot rots; the newest is intact and is the only valid one.
        let mut mem = three_generations();
        damage(&mut mem, slot_page(2));
        let pfs = open_mem(&mem, None).unwrap();
        assert_eq!(pfs.generation(), 3);
        assert_eq!(count_n(&pfs), 40);
        drop(pfs);
        // A page the backend cannot read past `page_count` (a hole in a sparse
        // store) is no evidence either.
        let end = mem.page_count().unwrap();
        mem.write_page(end + 1, &[0u8; PAGE_SIZE]).unwrap();
        assert_eq!(open_mem(&mem, None).unwrap().generation(), 3);
    }

    /// Dropping a store with unsaved changes saves them.
    #[test]
    fn drop_saves_a_dirty_store() {
        let mem = MemoryBackend::new();
        let mut pfs = PersistentFactStorage::new(mem.clone(), 16).unwrap();
        put_batch(&mut pfs, 0..5);
        drop(pfs);
        let pfs = open_mem(&mem, None).unwrap();
        assert_eq!(pfs.generation(), 2);
        assert_eq!(count_n(&pfs), 5);
    }

    #[test]
    fn unknown_feature_bit_is_refused_without_modifying_the_file() {
        let mut mem = three_generations();
        let mut m = match MetaPage::decode(&mem.read_page(slot_page(3)).unwrap()) {
            SlotState::Valid(m) => m,
            _ => panic!("gen 3 valid"),
        };
        m.required_features = 1 << 9;
        mem.write_page(slot_page(3), &m.encode()).unwrap();
        let before = snapshot(&mem);
        assert_eq!(code(open_mem(&mem, None).err().unwrap()), "STG-034");
        assert!(snapshot(&mem) == before, "file unchanged");
    }

    #[test]
    fn pre_release_v8_single_header_is_stg_032() {
        let mut mem = MemoryBackend::new();
        let mut h = LegacyHeaderV7::new();
        h.version = 8;
        h.page_count = 3;
        let mut page = h.to_bytes();
        page.resize(PAGE_SIZE, 0);
        mem.write_page(0, &page).unwrap();
        mem.write_page(1, &vec![0u8; PAGE_SIZE]).unwrap();
        mem.write_page(2, &vec![0u8; PAGE_SIZE]).unwrap();
        assert_eq!(code(open_mem(&mem, None).err().unwrap()), "STG-032");
    }

    /// The backup meta in the last page restores page 0 only if it is the
    /// generation-1 meta of a file this long (spec §9 step 5).
    #[test]
    fn backup_meta_of_another_generation_or_length_is_not_used() {
        let base = three_generations();
        let last = base.page_count().unwrap() - 1;
        let m3 = match MetaPage::decode(&base.read_page(slot_page(3)).unwrap()) {
            SlotState::Valid(m) => m,
            _ => panic!("gen 3 valid"),
        };
        let gen_2 = MetaPage {
            generation: 2,
            ..m3
        };
        let short = MetaPage::empty(1);
        for backup in [gen_2, short] {
            let mut mem = deep_copy(&base);
            damage(&mut mem, 0);
            damage(&mut mem, 1);
            mem.write_page(last, &backup.encode()).unwrap();
            let before = snapshot(&mem);
            assert_eq!(code(open_mem(&mem, None).err().unwrap()), "STG-032");
            assert!(snapshot(&mem) == before, "file unchanged");
        }
    }

    /// A torn first meta write is a new file only while page 1 is blank.
    #[test]
    fn torn_initial_meta_with_data_in_page_1_is_stg_032() {
        let mut mem = MemoryBackend::new();
        let mut page0 = MetaPage::empty(1).encode();
        let written = page0.iter().rposition(|&b| b != 0).unwrap();
        page0[written..].fill(0);
        mem.write_page(0, &page0).unwrap();
        let mut page1 = vec![0u8; PAGE_SIZE];
        page1[7] = 1;
        mem.write_page(1, &page1).unwrap();
        let before = snapshot(&mem);
        assert_eq!(code(open_mem(&mem, None).err().unwrap()), "STG-032");
        assert!(snapshot(&mem) == before, "file unchanged");
    }

    #[test]
    fn save_with_nothing_pending_writes_nothing() {
        let mem = three_generations();
        let mut pfs = open_mem(&mem, None).unwrap();
        let before = snapshot(&mem);
        pfs.save().unwrap();
        assert_eq!(pfs.generation(), 3);
        assert!(snapshot(&mem) == before, "file unchanged");
    }

    #[test]
    fn into_backend_saves_pending_changes() {
        let mut pfs = PersistentFactStorage::new(MemoryBackend::new(), 16).unwrap();
        put_batch(&mut pfs, 0..5);
        let mem = pfs.into_backend().unwrap();
        let pfs = open_mem(&mem, None).unwrap();
        assert_eq!(pfs.generation(), 2);
        assert_eq!(count_n(&pfs), 5);
    }

    #[test]
    fn rebuild_with_nothing_checkpointed_commits_the_pending_facts() {
        let mem = MemoryBackend::new();
        let mut pfs = PersistentFactStorage::new(mem.clone(), 16).unwrap();
        put_batch(&mut pfs, 0..5);
        pfs.rebuild_indexes().unwrap();
        drop(pfs);
        let pfs = open_mem(&mem, None).unwrap();
        assert_eq!(pfs.generation(), 2);
        assert_eq!(count_n(&pfs), 5);
    }

    /// A file from a v3.0.0 development build before covering keys has valid
    /// meta pages but trees without a dictionary: refused, never misread.
    #[test]
    fn pre_release_v8_meta_without_dictionary_is_stg_032() {
        let mut mem = three_generations();
        let mut m = match MetaPage::decode(&mem.read_page(slot_page(3)).unwrap()) {
            SlotState::Valid(m) => m,
            _ => panic!("gen 3 valid"),
        };
        m.dict_root = 0;
        m.next_eid = 0;
        mem.write_page(slot_page(3), &m.encode()).unwrap();
        let before = snapshot(&mem);
        assert_eq!(code(open_mem(&mem, None).err().unwrap()), "STG-032");
        assert!(snapshot(&mem) == before, "file unchanged");
    }

    /// Set the newest meta's `page_count` and re-encode it with a valid CRC.
    fn forge_page_count(mem: &mut MemoryBackend, page_count: u64) {
        let mut m = match MetaPage::decode(&mem.read_page(slot_page(3)).unwrap()) {
            SlotState::Valid(m) => m,
            _ => panic!("gen 3 valid"),
        };
        m.page_count = page_count;
        mem.write_page(slot_page(3), &m.encode()).unwrap();
    }

    /// A valid meta whose `page_count` is past the end of the file is refused
    /// with STG-044, whether or not the other slot is valid (#497). Opening at
    /// the other slot would drop a committed checkpoint.
    #[test]
    fn page_count_past_end_of_file_is_stg_044() {
        for other_valid in [true, false] {
            for page_count in [1u64 << 50, u64::MAX] {
                let mut mem = three_generations();
                let pages = mem.page_count().unwrap();
                if !other_valid {
                    damage(&mut mem, slot_page(2));
                }
                forge_page_count(&mut mem, page_count);
                let before = snapshot(&mem);
                assert_eq!(code(open_mem(&mem, None).err().unwrap()), "STG-044");
                assert_eq!(
                    code(open_mem(&mem, Some(3)).err().unwrap()),
                    "STG-044",
                    "a WAL does not make it fit"
                );
                assert!(snapshot(&mem) == before, "file unchanged");
                assert_eq!(mem.page_count().unwrap(), pages, "file not grown");
            }
        }
        // One past the end is refused; exactly the end opens.
        let mut mem = three_generations();
        let pages = mem.page_count().unwrap();
        forge_page_count(&mut mem, pages + 1);
        assert_eq!(code(open_mem(&mem, None).err().unwrap()), "STG-044");
        forge_page_count(&mut mem, pages);
        assert_eq!(open_mem(&mem, None).unwrap().generation(), 3);
    }

    /// A file cut short after its last commit (an interrupted copy) is refused
    /// with STG-044 at open, before a WAL can take writes it could never
    /// checkpoint (#497).
    #[test]
    fn truncated_file_is_stg_044() {
        let mem = three_generations();
        let pages = mem.page_count().unwrap();
        assert!(pages > 3, "gen 3 has data pages");
        for keep in [pages - 1, pages - 3, 3] {
            let mut cut = MemoryBackend::new();
            for id in 0..keep {
                cut.write_page(id, &mem.read_page(id).unwrap()).unwrap();
            }
            let before = snapshot(&cut);
            assert_eq!(code(open_mem(&cut, None).err().unwrap()), "STG-044");
            assert_eq!(code(open_mem(&cut, Some(3)).err().unwrap()), "STG-044");
            assert!(snapshot(&cut) == before, "file unchanged");
        }
    }

    /// `verify` at a meta counting pages past the end of the file reports
    /// STG-044 and stops at the end of the file rather than scanning to the
    /// meta's count (#497).
    #[test]
    fn verify_reports_page_count_past_end_of_file() {
        let mem = three_generations();
        let mut m = open_mem(&mem, None).unwrap().meta();
        let cache = PageCache::new(16);
        cache.set_generation_bound(m.generation);
        assert!(verify::verify(&mem, &cache, m).problems.is_empty());
        m.page_count = u64::MAX;
        let codes: Vec<&str> = verify::verify(&mem, &cache, m)
            .problems
            .into_iter()
            .map(code)
            .collect();
        assert_eq!(codes, ["STG-044"]);
    }

    /// Drops every write at or past `limit`: a backend that loses appended pages.
    #[derive(Clone)]
    struct ShortBackend {
        inner: MemoryBackend,
        limit: Arc<Mutex<u64>>,
    }

    impl StorageBackend for ShortBackend {
        fn write_page(&mut self, page_id: u64, data: &[u8]) -> Result<()> {
            if page_id >= *self.limit.lock().unwrap() {
                return Ok(());
            }
            self.inner.write_page(page_id, data)
        }
        fn read_page(&self, page_id: u64) -> Result<Vec<u8>> {
            self.inner.read_page(page_id)
        }
        fn sync(&mut self) -> Result<()> {
            Ok(())
        }
        fn page_count(&self) -> Result<u64> {
            self.inner.page_count()
        }
        fn close(&mut self) -> Result<()> {
            Ok(())
        }
        fn backend_name(&self) -> &'static str {
            "short"
        }
    }

    /// A checkpoint whose pages did not all reach the backend never writes a
    /// meta counting them (#497): the file keeps opening at the previous one.
    #[test]
    fn checkpoint_refuses_a_meta_past_the_end_of_the_file() {
        let short = ShortBackend {
            inner: MemoryBackend::new(),
            limit: Arc::new(Mutex::new(u64::MAX)),
        };
        let mut pfs = PersistentFactStorage::new(short.clone(), 16).unwrap();
        put_batch(&mut pfs, 0..20);
        pfs.save().unwrap();
        assert_eq!(pfs.generation(), 2);
        *short.limit.lock().unwrap() = short.inner.page_count().unwrap();
        put_batch(&mut pfs, 20..40);
        assert_eq!(code(pfs.save().unwrap_err()), "INT-049");
        pfs.dirty = false;
        let reopened = open_mem(&short.inner, None).unwrap();
        assert_eq!(reopened.generation(), 2);
        assert_eq!(count_n(&reopened), 20);
    }

    // ── v7 migration (spec §9) ──────────────────────────────────────────────

    /// A v7 file: header in page 0 and v7 (0x02, 12-byte header) fact pages from 1.
    fn v7_file(facts: &[Fact], last_tx: u64) -> MemoryBackend {
        let mut mem = MemoryBackend::new();
        let pages = crate::storage::packed_pages::pack_facts_v7(facts);
        for (i, p) in pages.iter().enumerate() {
            mem.write_page(i as u64 + 1, p).unwrap();
        }
        let mut h = LegacyHeaderV7::new();
        h.page_count = pages.len() as u64 + 1;
        h.fact_page_count = pages.len() as u64;
        h.node_count = facts.len() as u64;
        h.last_checkpointed_tx_count = last_tx;
        h.header_checksum = h.checksum();
        let mut page = h.to_bytes();
        page.resize(PAGE_SIZE, 0);
        mem.write_page(0, &page).unwrap();
        mem
    }

    /// Rebuild the portable v7 input with the same legacy writer as migration tests.
    #[test]
    #[ignore]
    fn regenerate_portability_v7_fixture() -> Result<()> {
        use crate::query::datalog::{executor::DatalogExecutor, parser::parse_datalog_command};
        let storage = FactStorage::new();
        let executor = DatalogExecutor::new(storage.clone());
        for command in include_str!("../../tests/fixtures/portability/commands.txt").lines() {
            executor.execute(parse_datalog_command(command)?)?;
        }
        let mem = v7_file(&storage.get_all_facts()?, storage.current_tx_count());
        let mut bytes = Vec::new();
        for id in 0..mem.page_count()? {
            bytes.extend(mem.read_page(id)?);
        }
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into()?), 7);
        std::fs::write("tests/fixtures/portability/native_v7.graph", bytes)?;
        Ok(())
    }

    fn sample_facts(n: u128) -> Vec<Fact> {
        let pfs = PersistentFactStorage::new(MemoryBackend::new(), 0).unwrap();
        for i in 0..n {
            pfs.storage()
                .transact(
                    vec![(entity(i), ":test/n".to_string(), Value::Integer(i as i64))],
                    None,
                )
                .unwrap();
        }
        pfs.storage().get_all_facts().unwrap()
    }

    #[test]
    fn v7_file_migrates_to_generation_1_with_backup_meta() {
        let facts = sample_facts(300);
        // Two trailing empty transactions: the counter must not rewind (#371).
        let mem = v7_file(&facts, 302);
        let old_pages = mem.page_count().unwrap();
        let pfs = open_mem(&mem, None).unwrap();
        let m = pfs.meta();
        assert_eq!(m.generation, 1);
        assert_eq!(count_n(&pfs), 300);
        assert_eq!(pfs.last_checkpointed_tx_count(), 302);
        assert!(pfs.storage().current_tx_count() >= 302);
        assert_space_accounted(&m, &mem);
        assert_indexes_exact(&m, &mem);
        // Old pages 2.. and the backup page are free; the backup is the last page
        // and holds the same meta.
        let backup_id = m.page_count - 1;
        assert!(MetaPage::decode(&mem.read_page(backup_id).unwrap()).is_valid_generation(1));
        let (free, _) =
            freelist::read_chain(m.freelist_head, &mem, &PageCache::new(0), m.page_count).unwrap();
        assert!(free.contains(&backup_id));
        assert!((2..old_pages).all(|id| free.contains(&id)));
        drop(pfs);
        // Reopening does not migrate again.
        assert_eq!(
            open_mem(&mem, None).unwrap().meta().page_count,
            m.page_count
        );
    }

    /// Overwrite every page on `m`'s free list with zeros.
    fn zero_free_pages(m: &MetaPage, mem: &mut MemoryBackend) {
        let (free, _) =
            freelist::read_chain(m.freelist_head, &*mem, &PageCache::new(0), m.page_count).unwrap();
        for id in free {
            mem.write_page(id, &[0u8; PAGE_SIZE]).unwrap();
        }
    }

    /// The browser drops the bytes of free pages and exports them as zeros
    /// (#440). That is only sound if nothing reads a free page before writing
    /// it: a file whose free pages are zeros must open, verify clean and keep
    /// committing. Covers the migrated generation-1 file (one valid meta slot,
    /// so open probes the free pages) and a file after many saves.
    #[test]
    fn zeroed_free_pages_are_never_read() {
        let mut mem = v7_file(&sample_facts(300), 300);
        let pfs = open_mem(&mem, None).unwrap();
        let migrated = pfs.meta();
        drop(pfs);
        zero_free_pages(&migrated, &mut mem);
        let mut pfs = open_mem(&mem, None).unwrap();
        assert_eq!(pfs.meta().generation, 1, "reopens at the migration commit");
        assert_eq!(count_n(&pfs), 300);
        assert!(pfs.verify().unwrap().problems.is_empty(), "migrated file");

        let mut next_entity = 1000;
        for round in 0..20u64 {
            transact_mixed(&mut pfs, &mut next_entity, 10, round);
            pfs.save().unwrap();
            zero_free_pages(&pfs.meta(), &mut mem);
        }
        let expected = pfs.storage().get_all_facts().unwrap().len();
        drop(pfs);
        let pfs = open_mem(&mem, None).unwrap();
        assert_eq!(pfs.storage().get_all_facts().unwrap().len(), expected);
        assert!(pfs.verify().unwrap().problems.is_empty(), "after saves");
        assert_space_accounted(&pfs.meta(), &mem);
        assert_indexes_exact(&pfs.meta(), &mem);
    }

    #[test]
    fn crash_at_every_point_of_migration_keeps_every_fact() {
        let facts = sample_facts(120);
        let mut points = 0;
        for torn in [None, Some(0usize), Some(20), Some(2048)] {
            for k in 0u64.. {
                let mem = v7_file(&facts, 120);
                let (backend, config) = FaultInjectingBackend::with_config(mem.clone());
                {
                    let mut cfg = config.lock().unwrap();
                    cfg.fail_write_after = Some(k);
                    cfg.torn_write_bytes = torn;
                }
                let done = PersistentFactStorage::open(backend, 16, None).is_ok();
                let pfs = open_mem(&mem, None).expect("reopen after an interrupted migration");
                assert_eq!(count_n(&pfs), 120, "every v7 fact survives");
                assert_eq!(pfs.generation(), 1);
                assert_space_accounted(&pfs.meta(), &mem);
                if done {
                    break;
                }
                points += 1;
            }
        }
        assert!(points > 20, "expected many crash points");
    }

    /// A v7 file whose first checkpoint never committed: `v7_file`, with the
    /// header saying only how many pages there are.
    fn uncommitted_v7_file(facts: &[Fact], page_count: u64) -> MemoryBackend {
        let mut mem = v7_file(facts, 0);
        set_uncommitted_v7_header(&mut mem, page_count);
        mem
    }

    fn set_uncommitted_v7_header(mem: &mut MemoryBackend, page_count: u64) {
        let mut h = LegacyHeaderV7::new();
        h.page_count = page_count;
        h.header_checksum = h.checksum();
        let mut page = h.to_bytes();
        page.resize(PAGE_SIZE, 0);
        mem.write_page(0, &page).unwrap();
    }

    /// #1055: a header with a checkpointed transaction but no root or count, as
    /// v2.x leaves it if its index rebuild of a torn v1.x file is interrupted.
    /// Replay skips that transaction, so its facts must come from the pages.
    #[test]
    fn a_rootless_v7_file_with_a_tx_count_keeps_its_facts() {
        let mut mem = v7_file(&sample_facts(300), 0);
        let mut h = LegacyHeaderV7::new();
        h.page_count = mem.page_count().unwrap();
        h.last_checkpointed_tx_count = 300;
        h.header_checksum = h.checksum();
        let mut page = h.to_bytes();
        page.resize(PAGE_SIZE, 0);
        mem.write_page(0, &page).unwrap();

        let pfs = PersistentFactStorage::open_read_only(no_writes(&mem), 16, None).unwrap();
        assert_eq!(count_n(&pfs), 300, "read-only");
        assert_eq!(count_n(&open_mem(&mem, None).unwrap()), 300, "migrated");
    }

    /// #1055: v3.0.0-alpha took such a file's pages as committed. What its
    /// interrupted migration left, backup meta included, must not come back
    /// when this migration is interrupted too.
    #[test]
    fn an_abandoned_larger_migration_is_never_recovered() {
        let facts = sample_facts(120);
        let mut abandoned = v7_file(&facts, 120);
        let v7_page_0 = abandoned.read_page(0).unwrap();
        let v7_pages = abandoned.page_count().unwrap();
        drop(open_mem(&abandoned, None).unwrap());
        abandoned.write_page(0, &v7_page_0).unwrap();
        set_uncommitted_v7_header(&mut abandoned, v7_pages);
        let last = abandoned.page_count().unwrap() - 1;
        assert!(MetaPage::decode(&abandoned.read_page(last).unwrap()).is_valid_generation(1));

        for torn in [None, Some(20)] {
            for k in 0u64.. {
                let mut mem = MemoryBackend::new();
                for id in 0..=last {
                    mem.write_page(id, &abandoned.read_page(id).unwrap())
                        .unwrap();
                }
                let (backend, config) = FaultInjectingBackend::with_config(mem.clone());
                {
                    let mut cfg = config.lock().unwrap();
                    cfg.fail_write_after = Some(k);
                    cfg.torn_write_bytes = torn;
                }
                let done = PersistentFactStorage::open(backend, 16, None).is_ok();
                let pfs = open_mem(&mem, None).unwrap();
                assert_eq!(count_n(&pfs), 0, "write {k}");
                assert_eq!(pfs.last_checkpointed_tx_count(), 0, "write {k}");
                assert_space_accounted(&pfs.meta(), &mem);
                if done {
                    break;
                }
            }
        }
    }

    /// #1055: a new v7 file is one page long. Meta slot B must exist after the
    /// migration, also in a backend that does not fill gaps.
    #[test]
    fn a_one_page_v7_file_migrates_without_a_gap() {
        let mut page = LegacyHeaderV7::new().to_bytes();
        page.resize(PAGE_SIZE, 0);
        for torn in [None, Some(20)] {
            for k in 0u64.. {
                let mut mem = MemoryBackend::new();
                mem.write_page(0, &page).unwrap();
                let (backend, config) = FaultInjectingBackend::with_config(mem.clone());
                {
                    let mut cfg = config.lock().unwrap();
                    cfg.fail_write_after = Some(k);
                    cfg.torn_write_bytes = torn;
                }
                let done = PersistentFactStorage::open(backend, 16, None).is_ok();
                let m = open_mem(&mem, None).unwrap().meta();
                for id in 0..m.page_count {
                    assert!(mem.read_page(id).is_ok(), "write {k}, page {id}");
                }
                let pfs = open_mem(&mem, None).unwrap();
                assert_eq!(pfs.meta().page_count, m.page_count, "reopened as v8");
                assert!(pfs.verify().unwrap().problems.is_empty(), "write {k}");
                if done {
                    break;
                }
            }
        }
    }

    /// A migration that failed, as on a full disk, leaves its pages to the next.
    #[test]
    fn a_retried_migration_reuses_the_pages_of_the_failed_one() {
        let mut facts = sample_facts(300);
        for i in 0..100 {
            let mut long = facts[i].clone();
            long.attribute = ":test/long".to_string();
            long.value = Value::String(format!("{i:0>200}"));
            facts.push(long);
        }
        let whole = v7_file(&facts, 300);
        let mut mem = v7_file(&facts, 300);
        let v7_page_0 = mem.read_page(0).unwrap();
        let migrated = open_mem(&whole, None).unwrap().meta().page_count;

        drop(open_mem(&mem, None).unwrap());
        mem.write_page(0, &v7_page_0).unwrap();
        let pfs = open_mem(&mem, None).unwrap();
        assert_eq!(count_n(&pfs), 300);
        assert_eq!(
            pfs.meta().page_count,
            migrated + 2,
            "only the free list and the backup are appended again"
        );
        assert_space_accounted(&pfs.meta(), &mem);
    }

    /// #1055: pages are allocated after the ones there are, whatever number
    /// the v7 header claims.
    #[test]
    fn migration_ignores_a_page_count_past_the_end_of_the_file() {
        let mem = uncommitted_v7_file(&sample_facts(3), 1 << 20);
        let pfs = open_mem(&mem, None).unwrap();
        assert_eq!(count_n(&pfs), 0);
        assert!(mem.page_count().unwrap() < 20);
        assert_space_accounted(&pfs.meta(), &mem);
    }

    /// A backend over `mem` whose every write and sync fails.
    fn no_writes(mem: &MemoryBackend) -> FaultInjectingBackend<MemoryBackend> {
        let (backend, config) = FaultInjectingBackend::with_config(mem.clone());
        let mut cfg = config.lock().unwrap();
        cfg.fail_write_after = Some(0);
        cfg.fail_sync_after = Some(0);
        drop(cfg);
        backend
    }

    /// Read-only open (#429) of a v7 file, at every point of an interrupted
    /// migration (including a torn page 0 that only the backup meta can
    /// repair): every fact is there, and nothing is written.
    #[test]
    fn read_only_open_at_every_point_of_migration_writes_nothing() {
        let facts = sample_facts(120);
        for torn in [None, Some(0usize), Some(20), Some(2048)] {
            for k in 0u64.. {
                let mem = v7_file(&facts, 120);
                let (backend, config) = FaultInjectingBackend::with_config(mem.clone());
                {
                    let mut cfg = config.lock().unwrap();
                    cfg.fail_write_after = Some(k);
                    cfg.torn_write_bytes = torn;
                }
                let done = PersistentFactStorage::open(backend, 16, None).is_ok();
                let before = snapshot(&mem);
                let pfs = PersistentFactStorage::open_read_only(no_writes(&mem), 16, None)
                    .expect("read-only open after an interrupted migration");
                assert_eq!(count_n(&pfs), 120, "every v7 fact is visible");
                assert!(pfs.storage().current_tx_count() >= 120);
                drop(pfs);
                assert!(snapshot(&mem) == before, "read-only open wrote");
                if done {
                    break;
                }
            }
        }
    }

    /// A v7 fact page with a damaged type byte fails the open with STG-014,
    /// read-write and read-only, and the v7 file is left untouched (#496).
    /// Before, the page was skipped and the migration freed it, losing its facts.
    #[test]
    fn v7_fact_page_with_damaged_type_fails_open_and_writes_nothing() {
        let clean = v7_file(&sample_facts(300), 300);
        let fact_pages = clean.page_count().unwrap() - 1;
        assert!(fact_pages > 1, "fixture spans pages");
        for page_id in [1, fact_pages] {
            let mut mem = clean.clone();
            let mut page = mem.read_page(page_id).unwrap();
            page[0] = 0xA5;
            mem.write_page(page_id, &page).unwrap();
            let before = snapshot(&mem);
            let err = open_mem(&mem, None)
                .err()
                .expect("read-write open must fail");
            assert_eq!(code(err), "STG-014");
            assert!(snapshot(&mem) == before, "read-write open wrote");
            let err = PersistentFactStorage::open_read_only(no_writes(&mem), 16, None)
                .err()
                .expect("read-only open must fail");
            assert_eq!(code(err), "STG-014");
            assert!(snapshot(&mem) == before, "read-only open wrote");
        }
    }

    #[test]
    fn read_only_open_of_an_empty_backend_writes_nothing() {
        let mem = MemoryBackend::new();
        let pfs = PersistentFactStorage::open_read_only(no_writes(&mem), 16, None).unwrap();
        assert_eq!(count_n(&pfs), 0);
        assert_eq!(mem.page_count().unwrap(), 0);
    }

    // ── crash atomicity (spec §11) ──────────────────────────────────────────

    /// Kill `save()` at every page write (cleanly or with a torn page) and every
    /// sync, on a file already written by several checkpoints. Reopen with the
    /// WAL's base generation: the old generation (old facts, WAL replays the
    /// rest) or the new one (all facts), never anything else, and the space
    /// invariant holds either way.
    #[test]
    fn crash_at_every_point_in_save_loses_no_checkpointed_fact() {
        const PER_BATCH: u128 = 150;
        const OLD_BATCHES: u128 = 3;
        let build = || {
            let mem = MemoryBackend::new();
            let mut pfs = PersistentFactStorage::new(mem.clone(), 16).unwrap();
            for b in 0..OLD_BATCHES {
                put_batch(&mut pfs, b * PER_BATCH..(b + 1) * PER_BATCH);
                pfs.save().unwrap();
            }
            let g = pfs.generation();
            (mem, g)
        };
        let old_total = (OLD_BATCHES * PER_BATCH) as usize;
        let new_total = old_total + PER_BATCH as usize;

        let mut points = 0;
        let mut kinds: Vec<(Option<u64>, Option<u64>, Option<usize>)> = Vec::new();
        for torn in [None, Some(0usize), Some(512), Some(4095)] {
            kinds.push((Some(0), None, torn));
        }
        kinds.push((None, Some(0), None));
        for (write_kind, sync_kind, torn) in kinds {
            for k in 0u64.. {
                let (mem, g) = build();
                let (backend, config) = FaultInjectingBackend::with_config(mem.clone());
                let mut pfs = PersistentFactStorage::new(backend, 16).unwrap();
                put_batch(
                    &mut pfs,
                    OLD_BATCHES * PER_BATCH..(OLD_BATCHES + 1) * PER_BATCH,
                );
                {
                    let mut cfg = config.lock().unwrap();
                    cfg.fail_write_after = write_kind.map(|_| k);
                    cfg.fail_sync_after = sync_kind.map(|_| k);
                    cfg.torn_write_bytes = torn;
                }
                let saved = pfs.save().is_ok();
                pfs.dirty = false; // simulated kill: no auto-save on drop
                drop(pfs);

                // The WAL holding the in-flight batch was created at base g.
                let pfs = open_mem(&mem, Some(g)).expect("reopen after crash");
                let count = count_n(&pfs);
                if pfs.generation() == g + 1 {
                    assert_eq!(count, new_total, "new generation sees all facts");
                } else {
                    assert_eq!(pfs.generation(), g, "otherwise the old generation");
                    assert_eq!(count, old_total, "old generation sees the old facts");
                    assert!(!saved, "a reported success must be durable");
                }
                for i in 0..count as u128 {
                    let facts = pfs.storage().get_facts_by_entity(&entity(i)).unwrap();
                    assert_eq!(facts.len(), 1, "entity lookup lost a checkpointed fact");
                }
                assert_space_accounted(&pfs.meta(), &mem);
                if saved {
                    assert_eq!(count, new_total, "completed save keeps all facts");
                    break;
                }
                points += 1;
            }
        }
        assert!(points > 50, "expected many crash points");
    }

    /// A crash in a save while a snapshot pins an old generation (#543): the
    /// save writes no page the pinned reader reads, and the ids its
    /// quarantine kept are on the free list, so a reopen (which has no pins)
    /// loses no fact and no page, and its checkpoints reuse those ids.
    #[test]
    fn crash_in_save_with_a_pinned_generation_keeps_every_fact_and_page() {
        const PER_BATCH: u128 = 60;
        const BATCHES: u128 = 6;
        let old_total = (BATCHES * PER_BATCH) as usize;
        let new_total = old_total + PER_BATCH as usize;
        let mut points = 0;
        for torn in [None, Some(512usize)] {
            for k in 0u64.. {
                let mem = MemoryBackend::new();
                let (backend, config) = FaultInjectingBackend::with_config(mem.clone());
                let mut pfs = PersistentFactStorage::new(backend, 16).unwrap();
                for b in 0..BATCHES {
                    put_batch(&mut pfs, b * PER_BATCH..(b + 1) * PER_BATCH);
                    pfs.save().unwrap();
                }
                let snap = pfs.storage().snapshot().unwrap();
                let expect = committed_set(&snap);
                for b in 0..2u64 {
                    let mut e = 0;
                    transact_mixed(&mut pfs, &mut e, 40, b);
                    pfs.save().unwrap();
                }
                let quarantined: BTreeSet<u64> =
                    pfs.storage().pages_in_force().into_iter().collect();
                assert!(!quarantined.is_empty(), "saves freed pinned pages");
                let g = pfs.generation();
                let before = count_n(&pfs);
                assert_eq!(before, old_total);
                put_batch(&mut pfs, BATCHES * PER_BATCH..(BATCHES + 1) * PER_BATCH);
                {
                    let mut cfg = config.lock().unwrap();
                    cfg.fail_write_after = Some(k);
                    cfg.torn_write_bytes = torn;
                }
                let saved = pfs.save().is_ok();
                assert!(committed_set(&snap) == expect, "pinned reader changed");
                pfs.dirty = false; // simulated kill: no auto-save on drop
                drop(pfs);
                drop(snap);

                let pfs = open_mem(&mem, Some(g)).expect("reopen after crash");
                let count = count_n(&pfs);
                if pfs.generation() == g + 1 {
                    assert_eq!(count, new_total, "new generation sees all facts");
                } else {
                    assert_eq!(pfs.generation(), g, "otherwise the old generation");
                    assert_eq!(count, old_total, "old generation sees the old facts");
                    assert!(!saved, "a reported success must be durable");
                }
                assert!(pfs.verify().unwrap().problems.is_empty(), "verify clean");
                assert_space_accounted(&pfs.meta(), &mem);
                assert!(pfs.storage().pages_in_force().is_empty(), "no pins");
                let live = read_pages(&pfs.meta(), &mem);
                assert!(
                    quarantined.is_disjoint(&live),
                    "quarantined ids are free after reopen"
                );
                if !saved {
                    points += 1;
                    continue;
                }
                // Checkpoints after the reopen hand the quarantined ids out
                // before they append.
                drop(pfs);
                let rec = RecordingBackend {
                    inner: mem.clone(),
                    written: Arc::new(Mutex::new(Vec::new())),
                };
                let log = rec.written.clone();
                let mut pfs = PersistentFactStorage::open(rec, 16, None).unwrap();
                let start = pfs.meta().page_count;
                let mut e = 0;
                let mut round = 10u64;
                while pfs.meta().page_count == start {
                    transact_mixed(&mut pfs, &mut e, 40, round);
                    pfs.save().unwrap();
                    round += 1;
                }
                let written: BTreeSet<u64> = log.lock().unwrap().iter().copied().collect();
                assert!(
                    !written.is_disjoint(&quarantined),
                    "quarantined ids are reused after reopen"
                );
                assert!(pfs.verify().unwrap().problems.is_empty());
                break;
            }
        }
        assert!(points > 100, "expected many crash points");
    }

    // ── covering reads (spec §7, §11) ───────────────────────────────────────

    /// A fact's identity for set comparison (values via their canonical bytes).
    type FactKey = (Uuid, String, Vec<u8>, u64, u64, i64, i64, bool);

    fn fact_key(f: &Fact) -> FactKey {
        (
            f.entity,
            f.attribute.clone(),
            crate::storage::index::encode_value(&f.value),
            f.tx_id,
            f.tx_count,
            f.valid_from,
            f.valid_to,
            f.asserted,
        )
    }

    fn as_set(facts: Vec<Fact>) -> Vec<FactKey> {
        let mut v: Vec<FactKey> = facts.iter().map(fact_key).collect();
        v.sort();
        v
    }

    /// Mixed facts: short and long strings (some repeated), keywords, refs,
    /// numbers, multi-valued attributes and retractions.
    type FactBatch = Vec<(Uuid, String, Value)>;

    fn mixed_batch(round: u64, n: u64) -> (FactBatch, FactBatch) {
        let mut asserts = Vec::new();
        let mut retracts = Vec::new();
        for i in 0..n {
            let k = round * 1000 + i;
            let e = entity(u128::from(k % 37));
            let a = format!(":attr/{}", k % 7);
            let v = match k % 8 {
                0 => Value::String(format!("short {k}")),
                1 => Value::String(format!("{}{}", "long value ".repeat(10), k % 5)),
                2 => Value::Keyword(format!(":kw/{}", k % 4)),
                3 => Value::Ref(entity(u128::from(k % 41))),
                4 => Value::Integer(i64::try_from(k).unwrap() - 500),
                5 => Value::Float(k as f64 / 7.0),
                6 => Value::Boolean(k.is_multiple_of(2)),
                _ => Value::String("x".repeat(65 + (k % 3) as usize)),
            };
            if k.is_multiple_of(11) {
                retracts.push((e, a, v));
            } else {
                asserts.push((e, a, v));
            }
        }
        (asserts, retracts)
    }

    fn assert_reads_match(pfs: &PersistentFactStorage<MemoryBackend>, model: &FactStorage) {
        let s = pfs.storage();
        assert!(
            as_set(s.get_all_facts().unwrap()) == as_set(model.get_all_facts().unwrap()),
            "all facts"
        );
        for i in 0..42u128 {
            let e = entity(i);
            assert!(
                as_set(s.get_facts_by_entity(&e).unwrap())
                    == as_set(model.get_facts_by_entity(&e).unwrap()),
                "by entity"
            );
            for a in 0..7 {
                let a = format!(":attr/{a}");
                assert!(
                    as_set(s.get_facts_by_entity_attribute_indexed(&e, &a).unwrap())
                        == as_set(model.get_facts_by_entity_attribute_indexed(&e, &a).unwrap()),
                    "by entity and attribute"
                );
            }
        }
        for a in 0..8 {
            let a = format!(":attr/{a}");
            assert!(
                as_set(s.get_facts_by_attribute(&a).unwrap())
                    == as_set(model.get_facts_by_attribute(&a).unwrap()),
                "by attribute"
            );
        }
    }

    /// Committed reads return exactly what was written, across checkpoints
    /// (new ids, reused ids, dedup) and a reopen.
    #[test]
    fn committed_reads_match_the_model_across_checkpoints() {
        let mem = MemoryBackend::new();
        let mut pfs = PersistentFactStorage::new(mem.clone(), 32).unwrap();
        let model = FactStorage::new();
        for round in 0..8u64 {
            let (asserts, retracts) = mixed_batch(round, 120);
            pfs.storage().transact(asserts, None).unwrap();
            pfs.storage().retract(retracts).unwrap();
            for f in pfs.storage().get_pending_facts() {
                model.load_fact(f).unwrap();
            }
            pfs.mark_dirty();
            pfs.save().unwrap();
            assert_reads_match(&pfs, &model);
            assert_space_accounted(&pfs.meta(), &mem);
            assert_indexes_exact(&pfs.meta(), &mem);
        }
        drop(pfs);
        let pfs = PersistentFactStorage::new(mem, 32).unwrap();
        assert_reads_match(&pfs, &model);
    }

    /// Records the id of every page read.
    #[derive(Clone)]
    struct ReadLog {
        inner: MemoryBackend,
        read: Arc<Mutex<Vec<u64>>>,
    }

    impl StorageBackend for ReadLog {
        fn write_page(&mut self, page_id: u64, data: &[u8]) -> Result<()> {
            self.inner.write_page(page_id, data)
        }
        fn read_page(&self, page_id: u64) -> Result<Vec<u8>> {
            self.read.lock().unwrap().push(page_id);
            self.inner.read_page(page_id)
        }
        fn sync(&mut self) -> Result<()> {
            Ok(())
        }
        fn page_count(&self) -> Result<u64> {
            self.inner.page_count()
        }
        fn close(&mut self) -> Result<()> {
            Ok(())
        }
        fn backend_name(&self) -> &'static str {
            "read-log"
        }
    }

    /// Reading facts without long values touches only index and DICT pages.
    #[test]
    fn reads_without_long_values_touch_no_value_page() {
        let log = ReadLog {
            inner: MemoryBackend::new(),
            read: Arc::new(Mutex::new(Vec::new())),
        };
        let reads = log.read.clone();
        let mem = log.inner.clone();
        let mut pfs = PersistentFactStorage::new(log, 0).unwrap();
        let long = "L".repeat(500);
        pfs.storage()
            .transact(
                vec![
                    (entity(1), ":name".into(), Value::String("Ann".into())),
                    (entity(1), ":tag".into(), Value::Keyword(":t/x".into())),
                    (entity(2), ":bio".into(), Value::String(long.clone())),
                ],
                None,
            )
            .unwrap();
        pfs.mark_dirty();
        pfs.save().unwrap();
        let page_type = |id: u64| mem.read_page(id).unwrap()[0];

        reads.lock().unwrap().clear();
        assert_eq!(
            pfs.storage().get_facts_by_entity(&entity(1)).unwrap().len(),
            2
        );
        let touched = std::mem::take(&mut *reads.lock().unwrap());
        assert!(!touched.is_empty());
        assert!(
            touched
                .iter()
                .all(|&id| page_type(id) != page::PAGE_TYPE_VALUE),
            "no value page read for short values"
        );

        let bio = pfs.storage().get_facts_by_entity(&entity(2)).unwrap();
        assert!(bio[0].value == Value::String(long.clone()));
        let touched = std::mem::take(&mut *reads.lock().unwrap());
        assert!(
            touched
                .iter()
                .any(|&id| page_type(id) == page::PAGE_TYPE_VALUE),
            "a long value is read from its value page"
        );
    }

    // ── live reads on index keys (#379) ─────────────────────────────────────

    /// The scans a live read can take over the random-history domain.
    fn live_scans(entities: &[Uuid], attrs: &[String]) -> Vec<crate::storage::Scan<'static>> {
        use crate::storage::Scan;
        let entities: &'static [Uuid] = Box::leak(entities.to_vec().into_boxed_slice());
        let attrs: &'static [String] = Box::leak(attrs.to_vec().into_boxed_slice());
        let mut scans = vec![Scan::All];
        for e in entities {
            scans.push(Scan::Entity(e));
            for a in attrs {
                scans.push(Scan::EntityAttribute(e, a));
            }
        }
        for a in attrs {
            scans.push(Scan::Attribute(a));
        }
        scans
    }

    /// Live reads from `pfs` agree with net-assert over the model's records, for
    /// every scan and `as_of`. With nothing pending, the committed live read is
    /// exactly the net-asserted set, not just equivalent after net-assert.
    fn assert_live_reads_match(
        pfs: &PersistentFactStorage<MemoryBackend>,
        model: &FactStorage,
        scans: &[crate::storage::Scan<'_>],
        as_ofs: &[Option<u64>],
    ) {
        use crate::graph::storage::net_asserted_facts;
        let exact = pfs.storage().get_pending_facts().is_empty();
        for &scan in scans {
            for &as_of in as_ofs {
                let expected = as_set(net_asserted_facts(
                    model.get_live_facts(scan, as_of).unwrap(),
                ));
                let got = pfs.storage().get_live_facts(scan, as_of).unwrap();
                if exact {
                    assert!(
                        as_set(got.clone()) == expected,
                        "committed live read is exact"
                    );
                }
                assert!(
                    as_set(net_asserted_facts(got)) == expected,
                    "live read equals net-assert over every record"
                );
            }
        }
    }

    /// One fact per transaction `(tx_count, tx_id)` of `txs`, entities from
    /// `first`, loaded into `pfs` as `LogWriter` loads them.
    fn load_txs(pfs: &PersistentFactStorage<MemoryBackend>, first: u128, txs: &[(u64, u64)]) {
        for (i, &(tx_count, tx_id)) in txs.iter().enumerate() {
            let fact = Fact {
                entity: entity(first + i as u128),
                attribute: ":t/n".to_string(),
                value: Value::Integer(i as i64),
                tx_id,
                tx_count,
                valid_from: 0,
                valid_to: crate::graph::types::VALID_TIME_FOREVER,
                asserted: true,
            };
            assert!(pfs.storage().load_fact(fact).unwrap(), "loaded");
        }
    }

    /// A database whose committed transactions are `committed` and whose
    /// pending ones are `pending`.
    fn with_txs(
        committed: &[(u64, u64)],
        pending: &[(u64, u64)],
    ) -> PersistentFactStorage<MemoryBackend> {
        let mut pfs = PersistentFactStorage::new(MemoryBackend::new(), 32).unwrap();
        load_txs(&pfs, 0, committed);
        pfs.mark_dirty();
        pfs.save().unwrap();
        load_txs(&pfs, 1000, pending);
        pfs
    }

    /// The DICT's transaction reads (#551): `tx_order`, `last_tx_at` with
    /// gaps in `tx_count`, before the first and after the last transaction,
    /// and `tx_runs` on alternating `tx_id`s, each against every committed
    /// fact with the executor's `tx_id <= t` filter.
    #[test]
    fn dict_transaction_reads_match_a_scan() {
        let rising = [(1, 100), (2, 200), (4, 400), (7, 400), (9, 900)];
        let alternating = [(1, 100), (2, 300), (3, 150), (4, 400), (6, 200)];
        for (txs, monotonic) in [
            (&rising[..], true),
            (&alternating[..], false),
            (&[][..], true),
        ] {
            let pfs = with_txs(txs, &[]);
            let snap = pfs.storage().snapshot().unwrap();
            // An empty save writes a generation too: its DICT has no
            // transactions.
            let reader = snap.committed.as_ref().expect("a committed generation");
            let src = reader.key_source().expect("keys");
            let order = src.tx_order().unwrap();
            assert_eq!(order.monotonic, monotonic, "tx_order");
            assert_eq!(order.last, txs.last().copied(), "newest transaction");
            assert_eq!(src.tx_order().unwrap(), order, "cached");
            let all = reader.all_facts().unwrap();
            for t in [
                0,
                99,
                100,
                101,
                150,
                200,
                250,
                300,
                399,
                400,
                401,
                900,
                901,
                u64::MAX,
            ] {
                let kept: BTreeSet<u64> = all
                    .iter()
                    .filter(|f| f.tx_id <= t)
                    .map(|f| f.tx_count)
                    .collect();
                if monotonic {
                    assert_eq!(
                        src.last_tx_at(t).unwrap(),
                        kept.last().copied().unwrap_or(0),
                        "last_tx_at"
                    );
                }
                let mut runs = Vec::new();
                src.tx_runs(t, &mut runs).unwrap();
                assert!(runs.windows(2).all(|w| w[0].1 < w[1].0), "sorted, disjoint");
                assert!(runs.iter().all(|r| r.0 <= r.1), "inclusive");
                let bound = TxBound::Timestamp {
                    t,
                    committed: runs.into(),
                };
                for f in &all {
                    assert_eq!(bound.keeps_key(f.tx_count), f.tx_id <= t, "tx_runs");
                }
                for tx in 0..12 {
                    let below = (0..tx).rev().find(|&c| kept.contains(&c));
                    if let Some(b) = bound.kept_below(tx) {
                        assert!(below <= Some(b), "the newest kept below or later");
                        assert!(b < tx, "below the passed-over transaction");
                        assert!((b + 1..tx).all(|c| !kept.contains(&c)), "skips none kept");
                    } else {
                        assert!(below.is_none(), "nothing kept below");
                    }
                }
            }
        }
    }

    /// `Snapshot::tx_bound` keeps the versions the executor's `tx_id <= t`
    /// filter keeps (#551), over committed and pending facts, and is a
    /// counter bound exactly when `tx_id` rises with `tx_count` over both.
    #[test]
    fn tx_bound_keeps_what_the_executor_filter_keeps() {
        type TxBoundCase<'a> = (&'a [(u64, u64)], &'a [(u64, u64)], bool);
        let cases: [TxBoundCase<'_>; 6] = [
            (&[(1, 100), (2, 200), (4, 400)], &[(5, 500), (6, 600)], true),
            (&[(1, 100), (2, 200)], &[], true),
            (&[], &[(1, 100), (2, 200), (2, 200)], true),
            // `tx_id`s fall and rise (a `LogWriter` copy).
            (&[(1, 300), (2, 100), (3, 200)], &[(4, 350)], false),
            // Pending below committed.
            (&[(1, 100), (2, 200)], &[(3, 150)], false),
            // Two `tx_id`s in one pending `tx_count` (a read-only v7 open).
            (&[(1, 100)], &[(2, 200), (2, 210), (3, 300)], false),
        ];
        for (committed, pending, monotonic) in cases {
            let pfs = with_txs(committed, pending);
            let snap = pfs.storage().snapshot().unwrap();
            let stored = match &snap.committed {
                Some(r) => r.all_facts().unwrap(),
                None => Vec::new(),
            };
            let pending = snap.pending_range(0, usize::MAX).unwrap();
            let all = snap.all_facts().unwrap();
            for t in [
                -5, 0, 99, 100, 150, 199, 200, 205, 210, 250, 300, 350, 400, 500, 600, 700,
            ] {
                let want: BTreeSet<(Uuid, u64)> =
                    crate::graph::storage::filter_facts_as_of(all.clone(), &AsOf::Timestamp(t))
                        .into_iter()
                        .map(|f| (f.entity, f.tx_count))
                        .collect();
                let bound = snap.tx_bound(t).unwrap();
                assert_eq!(
                    matches!(bound, TxBound::Upto(_)),
                    monotonic || t < 0,
                    "a counter exactly when monotonic"
                );
                let got: BTreeSet<(Uuid, u64)> = stored
                    .iter()
                    .filter(|f| bound.keeps_key(f.tx_count))
                    .chain(pending.iter().filter(|f| bound.keeps_fact(f)))
                    .map(|f| (f.entity, f.tx_count))
                    .collect();
                assert!(got == want, "same versions as the executor");
            }
        }
    }

    /// `live_keys` under a `TxBound::Timestamp` (#551) equals net-assert
    /// over the committed records whose `tx_count` is in its ranges, for
    /// several range sets over transactions `1..=now`.
    fn assert_live_keys_in_ranges(pfs: &PersistentFactStorage<MemoryBackend>, now: u64) {
        use crate::storage::keys::Index;
        let snap = pfs.storage().snapshot().unwrap();
        let reader = snap.committed.as_ref().expect("a committed generation");
        let src = reader.key_source().expect("keys");
        let all = reader.all_facts().unwrap();
        let sets: [Vec<(u64, u64)>; 5] = [
            vec![],
            vec![(1, now)],
            vec![(1, now / 3), (now / 2, now / 2 + 1)],
            (1..=now).step_by(2).map(|c| (c, c)).collect(),
            vec![(now / 4 + 1, now - 1)],
        ];
        let key = |f: &Fact| {
            (
                f.entity,
                f.attribute.clone(),
                f.tx_count,
                f.valid_from,
                f.valid_to,
            )
        };
        for set in sets {
            let bound = TxBound::Timestamp {
                t: 0,
                committed: set.into(),
            };
            let want: BTreeSet<_> = crate::graph::storage::net_asserted_facts(
                all.iter()
                    .filter(|f| bound.keeps_key(f.tx_count))
                    .cloned()
                    .collect(),
            )
            .iter()
            .map(key)
            .collect();
            let mut out = Vec::new();
            src.live_keys(Index::Eavt, &[], None, &bound, usize::MAX, &mut out)
                .unwrap();
            let got: BTreeSet<_> = out
                .iter()
                .map(|kf| {
                    (
                        src.uuid_of(kf.e).unwrap(),
                        src.ident_of(kf.a).unwrap(),
                        kf.tx_count,
                        kf.vf,
                        kf.vt,
                    )
                })
                .collect();
            assert!(
                got == want,
                "live keys in ranges equal net-assert over them"
            );
        }
    }

    /// The committed live read of `scan` taken by `live_keys` in calls of at
    /// most `max` keys, resumed after each, equals one `live_facts` read: the
    /// same records in the same order, for every `max`.
    fn assert_live_keys_resume(
        pfs: &PersistentFactStorage<MemoryBackend>,
        scans: &[crate::storage::Scan<'_>],
        as_ofs: &[Option<u64>],
    ) {
        use crate::storage::Scan;
        use crate::storage::keys::{self, Index};
        let snap = pfs.storage().snapshot().unwrap();
        let reader = snap.committed.as_ref().expect("a committed generation");
        let src = reader.key_source().expect("keys");
        for &scan in scans {
            let (index, prefix) = match scan {
                Scan::All => (Index::Eavt, Vec::new()),
                Scan::Entity(e) => match src.eid_of(e).unwrap() {
                    Some(e) => (Index::Eavt, keys::entity_prefix(e)),
                    None => continue,
                },
                Scan::EntityAttribute(e, a) => {
                    match (src.eid_of(e).unwrap(), src.iid_of(a).unwrap()) {
                        (Some(e), Some(a)) => (Index::Eavt, keys::entity_attribute_prefix(e, a)),
                        _ => continue,
                    }
                }
                Scan::Attribute(a) => match src.iid_of(a).unwrap() {
                    Some(a) => (Index::Aevt, keys::attribute_prefix(a)),
                    None => continue,
                },
            };
            for &as_of in as_ofs {
                let whole: Vec<_> = reader
                    .live_facts(scan, as_of)
                    .unwrap()
                    .into_iter()
                    .map(|f| (f.entity, f.attribute, f.tx_count, f.valid_from, f.valid_to))
                    .collect();
                for max in [1, 2, 7, 1024] {
                    let mut got = Vec::new();
                    let mut resume = None;
                    let mut calls = 0;
                    loop {
                        let mut out = Vec::new();
                        resume = src
                            .live_keys(
                                index,
                                &prefix,
                                resume.as_deref(),
                                &crate::storage::TxBound::of(as_of),
                                max,
                                &mut out,
                            )
                            .unwrap();
                        calls += 1;
                        for kf in out {
                            got.push((
                                src.uuid_of(kf.e).unwrap(),
                                src.ident_of(kf.a).unwrap(),
                                kf.tx_count,
                                kf.vf,
                                kf.vt,
                            ));
                        }
                        if resume.is_none() {
                            break;
                        }
                    }
                    assert!(got == whole, "resumed live_keys equal one live read");
                    if max == 1 && whole.len() > 2 {
                        assert!(calls > 1, "a small max splits the read");
                    }
                }
            }
        }
    }

    /// Random histories: assertions in several valid-time windows, retractions,
    /// re-assertions, several values per attribute, long values, many
    /// transactions per checkpoint. Live reads match net-assert over every
    /// record at every checkpoint, with pending facts on top, and after reopen.
    #[test]
    fn live_reads_match_net_assert_on_random_histories() {
        use crate::graph::types::TransactOptions;
        let mut seed = 0x379u64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let entities: Vec<Uuid> = (0..5).map(entity).collect();
        let attrs: Vec<String> = (0..3).map(|a| format!(":h/{a}")).collect();
        let scans = live_scans(&entities, &attrs);
        let mem = MemoryBackend::new();
        let mut pfs = PersistentFactStorage::new(mem.clone(), 32).unwrap();
        let model = FactStorage::new();
        let step = |pfs: &mut PersistentFactStorage<MemoryBackend>,
                    next: &mut dyn FnMut(u64) -> u64| {
            let mut tuples = Vec::new();
            for _ in 0..=next(3) {
                let v = match next(5) {
                    0 => Value::String(format!("{}{}", "long history value ".repeat(5), next(2))),
                    1 => Value::Keyword(format!(":k/{}", next(2))),
                    n => Value::Integer(n as i64),
                };
                tuples.push((
                    entities[next(5) as usize],
                    attrs[next(3) as usize].clone(),
                    v,
                ));
            }
            if next(3) == 0 {
                pfs.storage().retract(tuples).unwrap();
            } else {
                let opts = match next(4) {
                    0 => None,
                    1 => Some(TransactOptions::new(Some(10), Some(20))),
                    2 => Some(TransactOptions::new(Some(20), None)),
                    _ => Some(TransactOptions::new(Some(5), Some(15))),
                };
                pfs.storage().transact(tuples, opts).unwrap();
            }
            pfs.mark_dirty();
        };
        for _round in 0..6 {
            for _ in 0..12 {
                step(&mut pfs, &mut next);
            }
            for f in pfs.storage().get_pending_facts() {
                model.load_fact(f).unwrap();
            }
            pfs.save().unwrap();
            let now = pfs.storage().current_tx_count();
            let as_ofs = [
                None,
                Some(0),
                Some(now / 3),
                Some(now / 2),
                Some(now - 1),
                Some(now),
            ];
            assert_live_reads_match(&pfs, &model, &scans, &as_ofs);
            assert_live_keys_resume(&pfs, &scans, &as_ofs);
            assert_live_keys_in_ranges(&pfs, now);
        }
        // Pending facts on top of committed ones.
        for _ in 0..12 {
            step(&mut pfs, &mut next);
        }
        for f in pfs.storage().get_pending_facts() {
            model.load_fact(f).unwrap();
        }
        let now = pfs.storage().current_tx_count();
        let as_ofs = [None, Some(now / 2), Some(now - 3), Some(now)];
        assert_live_reads_match(&pfs, &model, &scans, &as_ofs);
        pfs.save().unwrap();
        drop(pfs);
        let pfs = PersistentFactStorage::new(mem, 32).unwrap();
        assert_live_reads_match(&pfs, &model, &scans, &[None, Some(now / 2)]);
    }

    /// One window per triple on disk (#435): a later window replaces an
    /// earlier one, a retraction in the newest transaction hides that
    /// transaction's assertion, and records written before API-011 with two
    /// windows in one transaction keep both. Committed live reads equal the
    /// in-memory net-assert at every `as_of`, before and after reopen.
    #[test]
    fn live_reads_keep_one_transaction_per_triple() {
        use crate::graph::types::{Fact, VALID_TIME_FOREVER};
        let (e1, e2, e3) = (entity(1), entity(2), entity(3));
        let rec = |e: Uuid, tx: u64, vf: i64, vt: i64, asserted: bool| {
            let mut f = Fact::with_valid_time(
                e,
                ":d".to_string(),
                Value::Integer(7),
                1_000 + tx,
                tx,
                vf,
                vt,
            );
            f.asserted = asserted;
            f
        };
        let history = [
            // e1: open window, then the same window closed.
            rec(e1, 1, 100, VALID_TIME_FOREVER, true),
            rec(e1, 2, 100, 300, true),
            // e2: assertion, then assert + retract in one transaction.
            rec(e2, 1, 100, VALID_TIME_FOREVER, true),
            rec(e2, 3, 100, VALID_TIME_FOREVER, true),
            rec(e2, 3, 0, VALID_TIME_FOREVER, false),
            // e3: two windows in one transaction (pre-API-011 data).
            rec(e3, 2, 100, 200, true),
            rec(e3, 4, 100, 200, true),
            rec(e3, 4, 500, 600, true),
        ];
        let mem = MemoryBackend::new();
        let mut pfs = PersistentFactStorage::new(mem.clone(), 32).unwrap();
        let model = FactStorage::new();
        for f in history {
            pfs.storage().load_fact(f.clone()).unwrap();
            model.load_fact(f).unwrap();
        }
        pfs.storage().restore_tx_counter().unwrap();
        pfs.mark_dirty();
        pfs.save().unwrap();

        let attrs = vec![":d".to_string()];
        let scans = live_scans(&[e1, e2, e3], &attrs);
        let as_ofs = [None, Some(1), Some(2), Some(3), Some(4)];
        assert_live_reads_match(&pfs, &model, &scans, &as_ofs);

        let live = pfs
            .storage()
            .get_live_facts(crate::storage::Scan::All, None)
            .unwrap();
        let windows = |e: Uuid| {
            let mut w: Vec<(i64, i64)> = live
                .iter()
                .filter(|f| f.entity == e)
                .map(|f| (f.valid_from, f.valid_to))
                .collect();
            w.sort_unstable();
            w
        };
        assert_eq!(windows(e1), vec![(100, 300)], "closed window replaces open");
        assert!(windows(e2).is_empty(), "same-transaction retraction hides");
        assert_eq!(
            windows(e3),
            vec![(100, 200), (500, 600)],
            "legacy pair kept"
        );

        drop(pfs);
        let pfs = PersistentFactStorage::new(mem, 32).unwrap();
        assert_live_reads_match(&pfs, &model, &scans, &as_ofs);
    }

    /// A point read on a triple with a long history reads a few pages, not the
    /// history: the retraction behind the current assertion skips the rest with
    /// one seek, and `as_of` enters the triple with one seek.
    #[test]
    fn live_point_read_skips_superseded_history() {
        use crate::storage::Scan;
        let log = ReadLog {
            inner: MemoryBackend::new(),
            read: Arc::new(Mutex::new(Vec::new())),
        };
        let reads = log.read.clone();
        let mut pfs = PersistentFactStorage::new(log, 0).unwrap();
        let e = entity(1);
        let fact = || vec![(e, ":status".to_string(), Value::Integer(7))];
        for _ in 0..2000 {
            pfs.storage().transact(fact(), None).unwrap();
            pfs.storage().retract(fact()).unwrap();
        }
        pfs.storage().transact(fact(), None).unwrap();
        let middle = 2000;
        pfs.mark_dirty();
        pfs.save().unwrap();
        let s = pfs.storage();

        reads.lock().unwrap().clear();
        assert_eq!(s.get_facts_by_entity(&e).unwrap().len(), 4001);
        let history = std::mem::take(&mut *reads.lock().unwrap()).len();

        let live = s.get_live_facts(Scan::Entity(&e), None).unwrap();
        assert_eq!(live.len(), 1, "only the current assertion");
        let live_reads = std::mem::take(&mut *reads.lock().unwrap()).len();

        let at = s.get_live_facts(Scan::Entity(&e), Some(middle)).unwrap();
        assert!(at.is_empty(), "retracted at an even transaction");
        let at = s
            .get_live_facts(Scan::Entity(&e), Some(middle - 1))
            .unwrap();
        assert_eq!(at.len(), 1, "asserted at an odd transaction");
        assert_eq!(at[0].tx_count, middle - 1);
        let as_of_reads = std::mem::take(&mut *reads.lock().unwrap()).len();

        assert!(history > 20, "the history spans many leaves");
        assert!(
            live_reads * 3 < history,
            "live read: {live_reads} pages, history: {history}"
        );
        assert!(
            as_of_reads * 3 < history * 2,
            "two as-of reads: {as_of_reads} pages, history: {history}"
        );
    }

    fn value_page_count(mem: &MemoryBackend) -> usize {
        (2..mem.page_count().unwrap())
            .filter(|&id| mem.read_page(id).unwrap()[0] == page::PAGE_TYPE_VALUE)
            .count()
    }

    /// Re-asserting or retracting a committed long value writes no value page.
    #[test]
    fn long_values_are_stored_once_across_checkpoints() {
        let mem = MemoryBackend::new();
        let mut pfs = PersistentFactStorage::new(mem.clone(), 16).unwrap();
        let long = Value::String("y".repeat(300));
        pfs.storage()
            .transact(vec![(entity(1), ":doc".into(), long.clone())], None)
            .unwrap();
        pfs.mark_dirty();
        pfs.save().unwrap();
        assert_eq!(value_page_count(&mem), 1);
        pfs.storage()
            .retract(vec![(entity(1), ":doc".into(), long.clone())])
            .unwrap();
        pfs.storage()
            .transact(vec![(entity(2), ":doc".into(), long)], None)
            .unwrap();
        pfs.mark_dirty();
        pfs.save().unwrap();
        assert_eq!(value_page_count(&mem), 1, "dedup: no new value page");
        assert_eq!(pfs.storage().get_all_facts().unwrap().len(), 3);
        assert_space_accounted(&pfs.meta(), &mem);
    }

    /// A v7 file with every value type, long strings, refs and retractions
    /// migrates to exactly the same facts.
    #[test]
    fn v7_file_with_mixed_values_migrates_exactly() {
        let model = FactStorage::new();
        for round in 0..3 {
            let (asserts, retracts) = mixed_batch(round, 90);
            model.transact(asserts, None).unwrap();
            model.retract(retracts).unwrap();
        }
        let facts = model.get_all_facts().unwrap();
        let mem = v7_file(&facts, model.current_tx_count());
        let pfs = open_mem(&mem, None).unwrap();
        assert!(
            as_set(pfs.storage().get_all_facts().unwrap()) == as_set(facts),
            "migrated facts equal the v7 facts"
        );
        assert_indexes_exact(&pfs.meta(), &mem);
        assert_space_accounted(&pfs.meta(), &mem);
    }

    // ── checkpoint cost (spec §11, #434) ────────────────────────────────────

    /// Depth of the tree at `root` (a lone leaf is depth 1).
    fn depth(root: u64, backend: &dyn StorageBackend) -> u64 {
        let cache = PageCache::new(0);
        let mut d = 1;
        let mut id = root;
        loop {
            let p = cache.get_or_load(id, backend).unwrap();
            if p[0] != page::PAGE_TYPE_INTERNAL {
                return d;
            }
            id = crate::storage::node::Internal::new(&p[..])
                .unwrap()
                .child(0)
                .unwrap();
            d += 1;
        }
    }

    /// Entity `i` of the cost tests: spaced so that new UUIDs can fall between.
    fn spaced(i: u64) -> Uuid {
        Uuid::from_u128(u128::from(i) << 20)
    }

    /// Pages written by a checkpoint that adds `k` facts to a graph of `n`, and
    /// the summed depth of the five trees. New facts get new entities; with
    /// `sequential` their UUIDs and values follow the existing ones, otherwise
    /// they are random.
    fn checkpoint_writes(n: u64, k: u64, sequential: bool) -> (usize, u64) {
        let rec = RecordingBackend {
            inner: MemoryBackend::new(),
            written: Arc::new(Mutex::new(Vec::new())),
        };
        let log = rec.written.clone();
        let mem = rec.inner.clone();
        let mut pfs = PersistentFactStorage::new(rec, 256).unwrap();
        for chunk in (0..n).collect::<Vec<u64>>().chunks(5000) {
            let batch = chunk
                .iter()
                .map(|&i| (spaced(i), ":n".to_string(), Value::Integer(i as i64 * 1000)))
                .collect();
            pfs.storage().transact(batch, None).unwrap();
        }
        pfs.mark_dirty();
        pfs.save().unwrap();
        let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
        let batch = (0..k)
            .map(|i| {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                if sequential {
                    (
                        spaced(n + i),
                        ":n".to_string(),
                        Value::Integer((n + i) as i64 * 1000),
                    )
                } else {
                    // Between existing UUIDs and values, so every tree but the
                    // ones keyed by new ids takes random-position inserts.
                    let r = rng % n;
                    (
                        Uuid::from_u128(u128::from(r) << 20 | 1),
                        ":n".to_string(),
                        Value::Integer(r as i64 * 1000 + 1),
                    )
                }
            })
            .collect();
        pfs.storage().transact(batch, None).unwrap();
        pfs.mark_dirty();
        log.lock().unwrap().clear();
        pfs.save().unwrap();
        let written = log.lock().unwrap().len();
        let m = pfs.meta();
        let depths = m
            .tree_roots()
            .iter()
            .filter(|&&r| r != 0)
            .map(|&r| depth(r, &mem))
            .sum();
        assert_space_accounted(&m, &mem);
        (written, depths)
    }

    /// #434 acceptance: a checkpoint's cost depends on the change, not on the
    /// graph. With keys at the right edge, 10x more facts costs at most the
    /// extra tree depth; with random keys, at most one path per new entry per
    /// tree.
    #[test]
    fn checkpoint_cost_does_not_grow_with_the_graph() {
        for k in [1u64, 100] {
            let (small, d_small) = checkpoint_writes(10_000, k, true);
            let (large, d_large) = checkpoint_writes(100_000, k, true);
            assert!(
                large <= small + (d_large - d_small) as usize + 2,
                "k={k}: {small} pages at 10k, {large} at 100k"
            );
            let (random, d) = checkpoint_writes(100_000, k, false);
            // Five trees, one path each per new entry, plus a value-free
            // allowance for free-list pages and the meta.
            assert!(
                random <= (k * d) as usize + 8,
                "k={k}: {random} pages for random keys (depth sum {d})"
            );
        }
        let (one, _) = checkpoint_writes(100_000, 1, true);
        assert!(one <= 20, "one fact at 100k writes {one} pages");
    }

    // ── corruption surfacing (spec §11) ─────────────────────────────────────

    /// A file with several checkpoints, long values and a free list.
    fn corruptible() -> MemoryBackend {
        let mem = MemoryBackend::new();
        let mut pfs = PersistentFactStorage::new(mem.clone(), 0).unwrap();
        for round in 0..4u64 {
            let (asserts, retracts) = mixed_batch(round, 200);
            pfs.storage().transact(asserts, None).unwrap();
            pfs.storage().retract(retracts).unwrap();
            pfs.mark_dirty();
            pfs.save().unwrap();
        }
        assert!(pfs.meta().freelist_head != 0, "fixture has a free list");
        mem
    }

    /// An independent copy of `mem` (`clone` shares the pages).
    fn deep_copy(mem: &MemoryBackend) -> MemoryBackend {
        let mut copy = MemoryBackend::new();
        for id in 0..mem.page_count().unwrap() {
            if let Ok(p) = mem.read_page(id) {
                copy.write_page(id, &p).unwrap();
            }
        }
        copy
    }

    /// Flip a body byte of `id`, leaving its CRC stale.
    fn flip(mem: &mut MemoryBackend, id: u64) {
        let mut p = mem.read_page(id).unwrap();
        p[2000] ^= 0x5A;
        mem.write_page(id, &p).unwrap();
    }

    fn leaves_of(root: u64, mem: &MemoryBackend) -> Vec<u64> {
        let cache = PageCache::new(0);
        let mut nodes = Vec::new();
        collect_leaf_pages(root, mem, &cache, Some(&mut nodes)).unwrap();
        nodes
            .into_iter()
            .filter(|&id| mem.read_page(id).unwrap()[0] == page::PAGE_TYPE_LEAF)
            .collect()
    }

    /// Every committed read that reaches a damaged page fails with STG-029; it
    /// never returns the page's data or silently fewer facts.
    #[test]
    fn damaged_pages_surface_as_stg_029_on_read() {
        let mem = corruptible();
        let m = open_mem(&mem, None).unwrap().meta();
        let value_page = (2..m.page_count)
            .find(|&id| mem.read_page(id).unwrap()[0] == page::PAGE_TYPE_VALUE)
            .expect("fixture has a value page");
        let eavt_leaf = *leaves_of(m.eavt_root, &mem).last().unwrap();
        let dict_leaf = leaves_of(m.dict_root, &mem)[0];
        let internal = m.eavt_root;
        assert_eq!(
            mem.read_page(internal).unwrap()[0],
            page::PAGE_TYPE_INTERNAL
        );
        for (what, id) in [
            ("EAVT leaf", eavt_leaf),
            ("EAVT internal node", internal),
            ("DICT leaf", dict_leaf),
            ("value page", value_page),
        ] {
            let mut damaged = deep_copy(&mem);
            flip(&mut damaged, id);
            let pfs = PersistentFactStorage::open(damaged, 0, None).expect("open reads only metas");
            let err = pfs
                .storage()
                .get_all_facts()
                .err()
                .unwrap_or_else(|| panic!("{what}: read must fail"));
            assert_eq!(code(err), "STG-029", "{what}");
        }
        // An AEVT leaf: attribute scans that reach it fail; other reads still work.
        let aevt_leaf = leaves_of(m.aevt_root, &mem)[0];
        let mut damaged = deep_copy(&mem);
        flip(&mut damaged, aevt_leaf);
        let pfs = PersistentFactStorage::open(damaged, 0, None).unwrap();
        let failures = (0..8)
            .filter(|a| {
                pfs.storage()
                    .get_facts_by_attribute(&format!(":attr/{a}"))
                    .is_err()
            })
            .count();
        assert!(
            failures > 0,
            "the attribute stored in the damaged leaf fails"
        );
        assert!(pfs.storage().get_all_facts().is_ok(), "EAVT is intact");
    }

    /// A damaged free-list page fails the next checkpoint that pops from it. The
    /// file is not changed in any way that matters: it still opens at its last
    /// generation and every fact reads back.
    #[test]
    fn damaged_free_list_page_fails_the_checkpoint_not_the_file() {
        let mem = corruptible();
        let before = open_mem(&mem, None).unwrap();
        let m = before.meta();
        let all = as_set(before.storage().get_all_facts().unwrap());
        drop(before);
        let mut damaged = deep_copy(&mem);
        flip(&mut damaged, m.freelist_head);
        let mut pfs = PersistentFactStorage::open(damaged.clone(), 0, None).unwrap();
        assert!(
            as_set(pfs.storage().get_all_facts().unwrap()) == all,
            "reads do not touch the free list"
        );
        let (asserts, _) = mixed_batch(9, 50);
        pfs.storage().transact(asserts, None).unwrap();
        pfs.mark_dirty();
        let err = pfs.save().unwrap_err();
        assert_eq!(code(err), "STG-029");
        pfs.dirty = false;
        drop(pfs);
        let reopened = PersistentFactStorage::open(damaged, 0, None).unwrap();
        assert_eq!(
            reopened.generation(),
            m.generation,
            "the last checkpoint stands"
        );
        assert!(as_set(reopened.storage().get_all_facts().unwrap()) == all);
    }

    // ── verify and rebuild_indexes (#373) ───────────────────────────────────

    /// Rewrite leaf `id` in place with `f` applied to its entries, resealed so
    /// that its CRC passes: logical damage that page checks cannot see.
    fn rewrite_leaf(
        mem: &MemoryBackend,
        id: u64,
        f: impl FnOnce(&mut Vec<crate::storage::node::Entry>),
    ) {
        let mut mem = mem.clone(); // shares the pages
        let old = mem.read_page(id).unwrap();
        let generation = page::page_generation(&old).unwrap();
        let mut entries = crate::storage::node::decode_leaf(&old).unwrap();
        f(&mut entries);
        let mut p = crate::storage::node::encode_leaf(&entries).unwrap();
        page::seal(&mut p, id, generation).unwrap();
        mem.write_page(id, &p).unwrap();
    }

    /// Rewrite free-list chain page `id` with `f` applied to its ids.
    fn rewrite_free_page(mem: &mut MemoryBackend, id: u64, f: impl FnOnce(&mut Vec<u64>)) {
        let old = mem.read_page(id).unwrap();
        let generation = page::page_generation(&old).unwrap();
        let next = u64::from_le_bytes(old[24..32].try_into().unwrap());
        let count = usize::from(page::page_count_field(&old).unwrap());
        let mut ids: Vec<u64> = (0..count)
            .map(|j| u64::from_le_bytes(old[32 + 8 * j..40 + 8 * j].try_into().unwrap()))
            .collect();
        f(&mut ids);
        let mut p = page::new_page(page::PAGE_TYPE_FREELIST, ids.len() as u16);
        p[24..32].copy_from_slice(&next.to_le_bytes());
        for (j, id) in ids.iter().enumerate() {
            p[32 + 8 * j..40 + 8 * j].copy_from_slice(&id.to_le_bytes());
        }
        page::seal(&mut p, id, generation).unwrap();
        mem.write_page(id, &p).unwrap();
    }

    fn verify_codes(mem: &MemoryBackend) -> Vec<&'static str> {
        let pfs = open_mem(mem, None).unwrap();
        pfs.verify()
            .unwrap()
            .problems
            .into_iter()
            .map(code)
            .collect()
    }

    /// Ids in the free list of `m` (all chain pages).
    fn free_ids(m: &MetaPage, mem: &MemoryBackend) -> Vec<u64> {
        freelist::read_chain(m.freelist_head, mem, &PageCache::new(0), m.page_count)
            .unwrap()
            .0
    }

    #[test]
    fn intact_files_verify_clean() {
        let mem = MemoryBackend::new();
        let pfs = PersistentFactStorage::new(mem.clone(), 16).unwrap();
        let f = pfs.verify().unwrap();
        assert!(f.problems.is_empty(), "an empty file is intact");
        assert_eq!(f.facts, 0);
        drop(pfs);

        let mem = corruptible();
        let pfs = open_mem(&mem, None).unwrap();
        let m = pfs.meta();
        let f = pfs.verify().unwrap();
        assert!(f.problems.is_empty(), "an intact file has no problems");
        assert_eq!(f.facts, m.fact_count);
        let in_use = (2..m.page_count).count() - free_ids(&m, &mem).len();
        assert_eq!(f.pages as usize, in_use, "every page in use is checked");
    }

    /// Each kind of damage is found with its code, and `rebuild_indexes`
    /// repairs it: verify is clean, every fact reads back, the indexes agree
    /// and every page is accounted for.
    #[test]
    fn each_index_damage_is_found_and_repaired() {
        type Damage = fn(&mut MemoryBackend, &MetaPage);
        let cases: [(&str, Damage, &str); 9] = [
            (
                "a page in two trees",
                |mem, m| {
                    let shared = leaves_of(m.aevt_root, mem)[0];
                    let meta = MetaPage {
                        vaet_root: shared,
                        ..*m
                    };
                    mem.write_page(slot_page(m.generation), &meta.encode())
                        .unwrap();
                },
                "STG-039",
            ),
            (
                "AVET leaf missing an entry",
                |mem, m| {
                    rewrite_leaf(mem, leaves_of(m.avet_root, mem)[0], |e| {
                        e.remove(0);
                    })
                },
                "STG-038",
            ),
            (
                "EAVT leaf missing an entry",
                |mem, m| {
                    rewrite_leaf(mem, leaves_of(m.eavt_root, mem)[1], |e| {
                        e.remove(3);
                    })
                },
                "STG-038",
            ),
            (
                "AEVT leaf missing an entry",
                |mem, m| {
                    rewrite_leaf(mem, leaves_of(m.aevt_root, mem)[0], |e| {
                        e.pop();
                    })
                },
                "STG-038",
            ),
            (
                "VAET leaf missing an entry",
                |mem, m| {
                    rewrite_leaf(mem, leaves_of(m.vaet_root, mem)[0], |e| {
                        e.remove(0);
                    })
                },
                "STG-038",
            ),
            (
                "AVET keys out of order",
                |mem, m| rewrite_leaf(mem, leaves_of(m.avet_root, mem)[0], |e| e.swap(0, 1)),
                "STG-039",
            ),
            (
                "AEVT leaf rotted",
                |mem, m| flip(mem, leaves_of(m.aevt_root, mem)[0]),
                "STG-029",
            ),
            (
                "free page still in use",
                |mem, m| {
                    let node = leaves_of(m.dict_root, mem)[0];
                    rewrite_free_page(mem, m.freelist_head, |ids| ids[0] = node);
                },
                "STG-035",
            ),
            (
                "leaked page",
                |mem, m| {
                    rewrite_free_page(mem, m.freelist_head, |ids| {
                        ids.pop();
                    })
                },
                "STG-035",
            ),
        ];
        let mem = corruptible();
        let (all, m) = {
            let pfs = open_mem(&mem, None).unwrap();
            (as_set(pfs.storage().get_all_facts().unwrap()), pfs.meta())
        };
        for (what, damage, expected) in cases {
            let mut damaged = deep_copy(&mem);
            damage(&mut damaged, &m);
            let found = verify_codes(&damaged);
            assert!(
                found.contains(&expected),
                "{what}: expected {expected}, got {found:?}"
            );

            let mut pfs = open_mem(&damaged, None).unwrap();
            pfs.rebuild_indexes()
                .unwrap_or_else(|e| panic!("{what}: rebuild failed: {e}"));
            assert_eq!(pfs.generation(), m.generation + 1, "{what}");
            drop(pfs);
            assert!(
                verify_codes(&damaged).is_empty(),
                "{what}: clean after rebuild"
            );
            let pfs = open_mem(&damaged, None).unwrap();
            assert!(
                as_set(pfs.storage().get_all_facts().unwrap()) == all,
                "{what}: every fact reads back"
            );
            assert_space_accounted(&pfs.meta(), &damaged);
            assert_indexes_exact(&pfs.meta(), &damaged);
        }
    }

    /// The source is an intact index that agrees with another one.
    #[test]
    fn rebuild_source_is_an_index_that_agrees_with_another() {
        let mem = corruptible();
        let pfs = open_mem(&mem, None).unwrap();
        let m = pfs.meta();
        let all = as_set(pfs.storage().get_all_facts().unwrap());
        drop(pfs);
        // EAVT and AEVT lose different entries; AVET agrees with neither, so
        // there is no majority and two indexes are intact: refused.
        let damaged = deep_copy(&mem);
        rewrite_leaf(&damaged, leaves_of(m.eavt_root, &damaged)[0], |e| {
            e.remove(0);
        });
        rewrite_leaf(&damaged, leaves_of(m.aevt_root, &damaged)[0], |e| {
            e.remove(1);
        });
        rewrite_leaf(&damaged, leaves_of(m.avet_root, &damaged)[0], |e| {
            e.remove(2);
        });
        let before = snapshot(&damaged);
        let mut pfs = open_mem(&damaged, None).unwrap();
        let err = pfs.rebuild_indexes().unwrap_err();
        assert_eq!(code(err), "STG-041");
        drop(pfs);
        assert!(
            snapshot(&damaged) == before,
            "a refused rebuild writes nothing"
        );

        // EAVT and AEVT unreadable: AVET is the only intact index.
        let mut damaged = deep_copy(&mem);
        let id = leaves_of(m.eavt_root, &damaged)[0];
        flip(&mut damaged, id);
        let id = leaves_of(m.aevt_root, &damaged)[0];
        flip(&mut damaged, id);
        let mut pfs = open_mem(&damaged, None).unwrap();
        pfs.rebuild_indexes().unwrap();
        assert!(as_set(pfs.storage().get_all_facts().unwrap()) == all);
        drop(pfs);
        assert!(verify_codes(&damaged).is_empty());
    }

    /// DICT holds the only copy of UUIDs and idents: a damaged DICT is
    /// reported and a rebuild refuses without writing.
    #[test]
    fn dictionary_damage_is_reported_and_not_rebuilt() {
        let mem = corruptible();
        let m = open_mem(&mem, None).unwrap().meta();
        let tx_leaf = leaves_of(m.dict_root, &mem)
            .into_iter()
            .find(|&id| {
                crate::storage::node::decode_leaf(&mem.read_page(id).unwrap())
                    .unwrap()
                    .iter()
                    .any(|(k, _)| k[0] == crate::storage::keys::DICT_TX)
            })
            .unwrap();
        let damaged = deep_copy(&mem);
        rewrite_leaf(&damaged, tx_leaf, |e| {
            let i = e
                .iter()
                .position(|(k, _)| k[0] == crate::storage::keys::DICT_TX)
                .unwrap();
            e.remove(i);
        });
        assert!(verify_codes(&damaged).contains(&"STG-036"));

        // An entity id whose UUID maps back to another id.
        let eid_leaf = leaves_of(m.dict_root, &mem)
            .into_iter()
            .find(|&id| {
                crate::storage::node::decode_leaf(&mem.read_page(id).unwrap())
                    .unwrap()
                    .iter()
                    .any(|(k, _)| k[0] == crate::storage::keys::DICT_EID_TO_UUID)
            })
            .unwrap();
        let damaged = deep_copy(&mem);
        rewrite_leaf(&damaged, eid_leaf, |e| {
            let i = e
                .iter()
                .position(|(k, _)| k[0] == crate::storage::keys::DICT_EID_TO_UUID)
                .unwrap();
            e[i].1 = Uuid::from_u128(0xdead).as_bytes().to_vec();
        });
        assert!(verify_codes(&damaged).contains(&"STG-040"));

        let mut damaged = deep_copy(&mem);
        flip(&mut damaged, tx_leaf);
        assert!(verify_codes(&damaged).contains(&"STG-029"));
        let before = snapshot(&damaged);
        let mut pfs = open_mem(&damaged, None).unwrap();
        assert_eq!(code(pfs.rebuild_indexes().unwrap_err()), "STG-041");
        assert!(
            !pfs.failed(),
            "a refusal before any write keeps the handle usable"
        );
        drop(pfs);
        assert!(
            snapshot(&damaged) == before,
            "a refused rebuild writes nothing"
        );
    }

    /// Pending facts are committed by the rebuild, with new ids and long values.
    #[test]
    fn rebuild_commits_pending_facts() {
        let mem = corruptible();
        let m = open_mem(&mem, None).unwrap().meta();
        rewrite_leaf(&mem, leaves_of(m.avet_root, &mem)[0], |e| {
            e.remove(0);
        });
        let mut pfs = open_mem(&mem, None).unwrap();
        let (asserts, retracts) = mixed_batch(7, 120);
        let new_long = (
            entity(9_000),
            ":attr/new".to_string(),
            Value::String("brand new long value ".repeat(5)),
        );
        pfs.storage()
            .transact(asserts.into_iter().chain([new_long]).collect(), None)
            .unwrap();
        pfs.storage().retract(retracts).unwrap();
        pfs.mark_dirty();
        let expected = as_set(pfs.storage().get_all_facts().unwrap());
        pfs.rebuild_indexes().unwrap();
        assert!(!pfs.is_dirty());
        assert!(pfs.storage().get_pending_facts().is_empty());
        assert!(as_set(pfs.storage().get_all_facts().unwrap()) == expected);
        assert_eq!(
            pfs.last_checkpointed_tx_count(),
            pfs.storage().current_tx_count()
        );
        drop(pfs);
        let pfs = open_mem(&mem, None).unwrap();
        assert!(as_set(pfs.storage().get_all_facts().unwrap()) == expected);
        assert!(pfs.verify().unwrap().problems.is_empty());
        assert_space_accounted(&pfs.meta(), &mem);
        assert_indexes_exact(&pfs.meta(), &mem);
    }

    /// A crash at any write or sync of a rebuild reopens at the old generation
    /// (unchanged) or the new one (repaired), and never loses a fact.
    #[test]
    fn crash_at_every_point_of_rebuild_keeps_every_fact() {
        let base = corruptible();
        let (all, m) = {
            let pfs = open_mem(&base, None).unwrap();
            (as_set(pfs.storage().get_all_facts().unwrap()), pfs.meta())
        };
        let mut points = 0;
        for (write_kind, sync_kind, torn) in [
            (true, false, None),
            (true, false, Some(512usize)),
            (false, true, None),
        ] {
            for k in 0u64.. {
                let mem = deep_copy(&base);
                let leaf = leaves_of(m.avet_root, &mem)[0];
                rewrite_leaf(&mem, leaf, |e| {
                    e.remove(0);
                });
                let (backend, config) = FaultInjectingBackend::with_config(mem.clone());
                let mut pfs = PersistentFactStorage::new(backend, 16).unwrap();
                {
                    let mut cfg = config.lock().unwrap();
                    cfg.fail_write_after = write_kind.then_some(k);
                    cfg.fail_sync_after = sync_kind.then_some(k);
                    cfg.torn_write_bytes = torn;
                }
                let rebuilt = pfs.rebuild_indexes().is_ok();
                pfs.dirty = false;
                drop(pfs);

                let pfs = open_mem(&mem, None).expect("reopen after crash");
                assert!(
                    as_set(pfs.storage().get_all_facts().unwrap()) == all,
                    "no fact lost"
                );
                let problems = pfs.verify().unwrap().problems;
                if pfs.generation() == m.generation + 1 {
                    assert!(problems.is_empty(), "the rebuilt generation is intact");
                } else {
                    assert_eq!(pfs.generation(), m.generation);
                    assert!(!rebuilt, "a reported success must be durable");
                    let codes: Vec<_> = problems.into_iter().map(code).collect();
                    assert!(
                        codes == ["STG-038"],
                        "the old generation keeps exactly its old damage"
                    );
                }
                if rebuilt {
                    break;
                }
                points += 1;
            }
        }
        assert!(points > 20, "expected many crash points");
    }

    // ── size (spec §10.1, §11, #433) ────────────────────────────────────────

    /// Check the exact byte bound and report the history fact count for
    /// `entities` entities in the #433 storage-size test:
    /// 10 attributes each, 20 % of attributes multi-valued, 10 % retracted and
    /// re-asserted, written over 10 checkpoints.
    fn assert_size_per_fact(entities: u64) -> u64 {
        let mem = MemoryBackend::new();
        let mut pfs = PersistentFactStorage::new(mem.clone(), 256).unwrap();
        let mut facts = 0u64;
        let per_round = entities / 10;
        for round in 0..10 {
            let mut asserts = Vec::new();
            for e in round * per_round..(round + 1) * per_round {
                let ent = entity(u128::from(e));
                for a in 0..10u64 {
                    let attr = format!(":person/a{a}");
                    let v = match a {
                        0 => Value::String(format!("Name {e}")),
                        1 => Value::Keyword(format!(":status/s{}", e % 4)),
                        2 => Value::Ref(entity(u128::from((e * 7919) % entities))),
                        3 => Value::Float(e as f64 / 3.0),
                        _ => Value::Integer((e * 10 + a) as i64),
                    };
                    asserts.push((ent, attr.clone(), v));
                    if (e + a) % 5 == 0 {
                        // Multi-valued: a second value.
                        asserts.push((ent, attr, Value::Integer(-((e * 100 + a) as i64) - 1)));
                    }
                }
            }
            facts += asserts.len() as u64;
            let churn: Vec<_> = asserts.iter().step_by(10).cloned().collect();
            pfs.storage().transact(asserts, None).unwrap();
            pfs.storage().retract(churn.clone()).unwrap();
            pfs.storage().transact(churn.clone(), None).unwrap();
            facts += 2 * churn.len() as u64;
            pfs.mark_dirty();
            pfs.save().unwrap();
        }
        assert_eq!(pfs.meta().fact_count, facts);
        let bytes = mem.page_count().unwrap() * PAGE_SIZE as u64;
        assert!(bytes <= 200 * facts, "storage exceeds 200 bytes per fact");
        eprintln!(
            "STORAGE_CHECK facts={facts} bytes={bytes} max_bytes={}",
            200 * facts
        );
        facts
    }

    /// Spec §11: at most 200 bytes per fact, history included (G6: 300 B at 1B).
    #[test]
    fn size_per_fact_in_433_shape() {
        let facts = assert_size_per_fact(10_000);
        assert!(facts > 100_000);
    }

    /// The same at 1M facts. Slow in a debug build: run by the scheduled job.
    #[test]
    #[ignore]
    fn size_per_fact_in_433_shape_1m() {
        let facts = assert_size_per_fact(80_000);
        assert!(facts > 1_000_000);
    }

    // ── WAL-less recovery (#441, spec D1) ──────────────────────────────────

    /// Every `:test/n` value, sorted: the full answer to one query.
    fn values<B: StorageBackend + 'static>(pfs: &PersistentFactStorage<B>) -> Vec<i64> {
        let mut v: Vec<i64> = pfs
            .storage()
            .get_facts_by_attribute(&":test/n".to_string())
            .unwrap()
            .into_iter()
            .filter_map(|f| match f.value {
                Value::Integer(i) => Some(i),
                _ => None,
            })
            .collect();
        v.sort_unstable();
        v
    }

    fn open_wl(mem: &MemoryBackend) -> Result<PersistentFactStorage<MemoryBackend>> {
        PersistentFactStorage::open_wal_less(mem.clone(), 16)
    }

    /// `pfs`'s [`write_image`](PersistentFactStorage::write_image) as a new
    /// store.
    fn image_of<B: StorageBackend + 'static>(pfs: &PersistentFactStorage<B>) -> MemoryBackend {
        let mut img = MemoryBackend::new();
        pfs.write_image(pfs.generation(), OtherSlot::KeepOlder, |id, page| {
            img.write_page(id, page)
        })
        .unwrap();
        img
    }

    /// The image of a store opens under the native rule (no WAL) with the
    /// same answers, and verifies clean (spec AC7).
    fn assert_image_opens_natively<B: StorageBackend + 'static>(pfs: &PersistentFactStorage<B>) {
        let img = image_of(pfs);
        let native = open_mem(&img, None).expect("image opens natively without a WAL");
        assert_eq!(values(&native), values(pfs), "image answers");
        assert!(
            native.verify().unwrap().problems.is_empty(),
            "image verifies"
        );
    }

    /// A store at the state `batches` saves leave, with `per` facts each.
    fn saved(batches: u128, per: u128) -> MemoryBackend {
        let mem = MemoryBackend::new();
        let mut pfs = open_wl(&mem).unwrap();
        for b in 0..batches {
            put_batch(&mut pfs, b * per..(b + 1) * per);
            pfs.save().unwrap();
        }
        mem
    }

    /// Spec AC5(a): a crash at every write and sync of a commit, torn writes
    /// of every page (meta pages among them) and a failed final sync, on the
    /// first commit of a new database and on a later one. The reopen is
    /// never refused, answers exactly the previous committed state or the
    /// new one, holds the new one after a reported success, accounts for
    /// every page, takes further commits, and exports an image that opens
    /// natively with no WAL.
    #[test]
    fn wal_less_crash_at_every_point_of_a_commit_opens_old_or_new() {
        const PER: u128 = 150;
        let mut kinds: Vec<(bool, Option<usize>)> = Vec::new();
        for torn in [None, Some(0usize), Some(16), Some(512), Some(4095)] {
            kinds.push((true, torn));
        }
        kinds.push((false, None));
        let mut points = 0;
        for old_batches in [0u128, 3] {
            let old: Vec<i64> = (0..(old_batches * PER) as i64).collect();
            let new: Vec<i64> = (0..((old_batches + 1) * PER) as i64).collect();
            for &(write, torn) in &kinds {
                for k in 0u64.. {
                    let mem = saved(old_batches, PER);
                    let (backend, config) = FaultInjectingBackend::with_config(mem.clone());
                    let mut pfs = PersistentFactStorage::open_wal_less(backend, 16).unwrap();
                    put_batch(&mut pfs, old_batches * PER..(old_batches + 1) * PER);
                    {
                        let mut cfg = config.lock().unwrap();
                        cfg.fail_write_after = write.then_some(k);
                        cfg.fail_sync_after = (!write).then_some(k);
                        cfg.torn_write_bytes = torn;
                    }
                    let ok = pfs.save().is_ok();
                    pfs.dirty = false; // a kill: nothing more is written
                    drop(pfs);

                    let mut reopened = open_wl(&mem).expect("a WAL-less reopen is never refused");
                    let got = values(&reopened);
                    assert!(got == old || got == new, "old or new state, never a mix");
                    if ok {
                        assert!(got == new, "a reported success is kept");
                    }
                    assert_space_accounted(&reopened.meta(), &mem);
                    assert_image_opens_natively(&reopened);

                    // The reopened database takes the next commit, over
                    // whatever the interrupted one left.
                    let next = got.len() as u128;
                    put_batch(&mut reopened, 10_000 + next..10_000 + next + 10);
                    reopened.save().expect("commit after recovery");
                    drop(reopened);
                    let again = open_wl(&mem).expect("reopen after that commit");
                    assert_eq!(values(&again).len(), got.len() + 10, "the later commit");
                    assert_space_accounted(&again.meta(), &mem);

                    if ok {
                        break;
                    }
                    points += 1;
                }
            }
        }
        assert!(points > 50, "expected many crash points");
    }

    /// Spec AC5(a): interrupting the creation of a new database (the first
    /// meta writes) reopens as an empty database.
    #[test]
    fn wal_less_crash_while_creating_opens_empty() {
        for torn in [None, Some(0usize), Some(16), Some(512)] {
            for k in 0u64..3 {
                let mem = MemoryBackend::new();
                let (backend, config) = FaultInjectingBackend::with_config(mem.clone());
                {
                    let mut cfg = config.lock().unwrap();
                    cfg.fail_write_after = Some(k);
                    cfg.torn_write_bytes = torn;
                }
                let created = PersistentFactStorage::open_wal_less(backend, 16);
                drop(created);
                let pfs = open_wl(&mem).expect("reopen after a torn creation");
                assert!(values(&pfs).is_empty(), "nothing committed");
                assert_image_opens_natively(&pfs);
            }
        }
        for k in 0..2 {
            let mem = MemoryBackend::new();
            let (backend, config) = FaultInjectingBackend::with_config(mem.clone());
            config.lock().unwrap().fail_sync_after = Some(k);
            drop(PersistentFactStorage::open_wal_less(backend, 16));
            let pfs = open_wl(&mem).expect("reopen after failed initial flush");
            assert!(values(&pfs).is_empty());
            assert_image_opens_natively(&pfs);
        }
    }

    #[test]
    fn initial_creation_exports_open_with_minigraf_and_verify() -> Result<()> {
        let meta = MetaPage::empty(1).encode();
        for prefix in [0, 16, 24, 40, 512, PAGE_SIZE, 2 * PAGE_SIZE] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("initial.graph");
            let mut original = vec![0; 2 * PAGE_SIZE];
            original[..PAGE_SIZE].copy_from_slice(&meta);
            std::fs::write(&path, &original[..prefix])?;
            let pfs = PersistentFactStorage::open_wal_less(
                crate::storage::backend::FileBackend::open(&path)?,
                16,
            )?;
            let mut bytes = Vec::new();
            pfs.write_image(pfs.generation(), OtherSlot::KeepOlder, |_, page| {
                bytes.extend_from_slice(page);
                Ok(())
            })?;
            let export = dir.path().join("export.graph");
            std::fs::write(&export, bytes)?;
            let native = crate::Minigraf::open(&export)?;
            assert!(
                native.verify()?.is_ok(),
                "initial-interruption export verifies natively"
            );
        }
        Ok(())
    }

    /// How many page writes one save of `PER` new facts makes on `mem`.
    fn writes_of_a_save(mem: &MemoryBackend, ids: std::ops::Range<u128>) -> u64 {
        for k in 0u64.. {
            let copy = deep_copy(mem);
            let (backend, config) = FaultInjectingBackend::with_config(copy);
            let mut pfs = PersistentFactStorage::open_wal_less(backend, 16).unwrap();
            put_batch(&mut pfs, ids.clone());
            config.lock().unwrap().fail_write_after = Some(k);
            let ok = pfs.save().is_ok();
            pfs.dirty = false;
            if ok {
                return k;
            }
        }
        unreachable!()
    }

    /// Run a save of `ids` on `mem` whose `k`-th write fails after writing
    /// its first `torn` bytes.
    fn interrupted_save(mem: &MemoryBackend, ids: std::ops::Range<u128>, k: u64, torn: usize) {
        let (backend, config) = FaultInjectingBackend::with_config(mem.clone());
        let mut pfs = PersistentFactStorage::open_wal_less(backend, 16).unwrap();
        put_batch(&mut pfs, ids);
        {
            let mut cfg = config.lock().unwrap();
            cfg.fail_write_after = Some(k);
            cfg.torn_write_bytes = Some(torn);
        }
        assert!(pfs.save().is_err(), "the save is interrupted");
        pfs.dirty = false;
    }

    /// Spec AC5(a) fixed cases. The commit point is the bytes, not the
    /// write's result: a torn meta write that still decodes as the new meta
    /// (the meaningful bytes and CRC are at the page's start) is the new
    /// state; a tear that leaves it invalid is the previous one, where a
    /// native open refuses (STG-033). And a commit that completed without
    /// being acknowledged is the previous committed state for the next one.
    #[test]
    fn wal_less_fixed_cases() {
        const PER: u128 = 100;
        let a: Vec<i64> = (0..PER as i64).collect();
        let b: Vec<i64> = (0..2 * PER as i64).collect();
        let base = saved(1, PER);
        let n = writes_of_a_save(&base, PER..2 * PER);
        let meta_write = n - 1;

        // A torn meta write whose first 512 bytes hold the whole new meta.
        let mem = deep_copy(&base);
        interrupted_save(&mem, PER..2 * PER, meta_write, 512);
        let pfs = open_wl(&mem).unwrap();
        assert_eq!(values(&pfs), b, "torn but valid meta: the new state");
        assert_eq!(open_mem(&mem, None).unwrap().generation(), pfs.generation());

        // A tear that leaves the new meta invalid.
        let mem = deep_copy(&base);
        interrupted_save(&mem, PER..2 * PER, meta_write, 16);
        let before = snapshot(&mem);
        assert_eq!(
            code(open_mem(&mem, None).err().unwrap()),
            "STG-033",
            "a native open refuses these bytes"
        );
        assert!(snapshot(&mem) == before, "the refused open wrote nothing");
        let pfs = open_wl(&mem).unwrap();
        assert_eq!(values(&pfs), a, "invalid meta: the previous state");
        assert_image_opens_natively(&pfs);

        // B completes (never acknowledged); C fails before its meta, or
        // tears it: B's state, not A's.
        let c = 2 * PER..3 * PER;
        let n_c = writes_of_a_save(&saved(2, PER), c.clone());
        for (k, torn) in [(0, 0), (n_c / 2, 0), (n_c - 1, 0), (n_c - 1, 16)] {
            let mem = saved(2, PER);
            interrupted_save(&mem, c.clone(), k, torn);
            let pfs = open_wl(&mem).unwrap();
            assert_eq!(values(&pfs), b, "B's state survives C's failure");
        }
    }

    /// Spec AC6: apart from the rule above, a WAL-less open has the native
    /// outcome for the same bytes, and a refused open modifies nothing.
    #[test]
    fn wal_less_open_outcomes_match_native() {
        let same = |mem: &MemoryBackend| {
            let before = snapshot(mem);
            let native = open_mem(mem, None).map(|p| (p.generation(), values(&p)));
            let wal_less = open_wl(mem).map(|p| (p.generation(), values(&p)));
            match (native, wal_less) {
                (Ok(n), Ok(w)) => assert!(n == w, "same state"),
                (Err(n), Err(w)) => {
                    assert_eq!(code(n), code(w), "same refusal");
                    assert!(snapshot(mem) == before, "a refused open writes nothing");
                }
                _ => panic!("one open refused and the other did not"),
            }
        };
        // Two valid slots: the higher generation.
        let mem = three_generations();
        same(&mem);
        assert_eq!(open_wl(&mem).unwrap().generation(), 3);
        // Both slots damaged: STG-032.
        let mut mem = three_generations();
        damage(&mut mem, 0);
        damage(&mut mem, 1);
        same(&mem);
        assert_eq!(code(open_wl(&mem).err().unwrap()), "STG-032");
        // Not a Minigraf file: STG-002.
        let mut mem = MemoryBackend::new();
        for id in 0..3 {
            mem.write_page(id, &vec![0xAA; PAGE_SIZE]).unwrap();
        }
        same(&mem);
        assert_eq!(code(open_wl(&mem).err().unwrap()), "STG-002");
        // An unsupported feature bit: STG-034.
        let mut mem = three_generations();
        let mut m = match MetaPage::decode(&mem.read_page(slot_page(3)).unwrap()) {
            SlotState::Valid(m) => m,
            _ => panic!("gen 3 valid"),
        };
        m.required_features = 1 << 40;
        mem.write_page(slot_page(3), &m.encode()).unwrap();
        same(&mem);
        assert_eq!(code(open_wl(&mem).err().unwrap()), "STG-034");
        // A meta page_count past the end of the file: STG-044.
        let mut mem = three_generations();
        forge_page_count(&mut mem, 1 << 40);
        same(&mem);
        assert_eq!(code(open_wl(&mem).err().unwrap()), "STG-044");
        // A torn initial meta: initialised again.
        let mut mem = MemoryBackend::new();
        let mut page = vec![0u8; PAGE_SIZE];
        page[..40].copy_from_slice(&MetaPage::empty(1).encode()[..40]);
        mem.write_page(0, &page).unwrap();
        assert_eq!(open_wl(&mem).unwrap().generation(), 1);
        // A damaged page: the open succeeds, the read fails, in both.
        let mut mem = corruptible();
        let m = open_mem(&mem, None).unwrap().meta();
        let leaf = *leaves_of(m.eavt_root, &mem).first().expect("a leaf");
        flip(&mut mem, leaf);
        same(&mem);
        let pfs = open_wl(&mem).unwrap();
        let read = pfs
            .storage()
            .get_facts_by_attribute(&":test/n".to_string())
            .and_then(|_| pfs.verify().map(|f| f.problems));
        assert!(
            read.map(|p| !p.is_empty()).unwrap_or(true),
            "the damage is found"
        );
    }

    /// Spec AC6: a short file that is not a new Minigraf database is STG-045
    /// in both modes, and is left as it was.
    #[test]
    fn wal_less_short_foreign_file_is_stg_045_and_unmodified() {
        use crate::storage::backend::FileBackend;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("short.graph");
        std::fs::write(&path, [0x55u8; 100]).unwrap();
        let native = PersistentFactStorage::open(FileBackend::open(&path).unwrap(), 16, None);
        assert_eq!(code(native.err().unwrap()), "STG-045");
        let wal_less = PersistentFactStorage::open_wal_less(FileBackend::open(&path).unwrap(), 16);
        assert_eq!(code(wal_less.err().unwrap()), "STG-045");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            vec![0x55u8; 100],
            "unmodified"
        );
    }

    /// Spec AC7 natively: the image of a WAL-less database reopened after an
    /// interrupted commit, written as a file, opens with `Minigraf::open`
    /// (no WAL beside it) and verifies clean.
    #[test]
    fn wal_less_image_after_recovery_opens_with_minigraf_open() {
        const PER: u128 = 100;
        let base = saved(1, PER);
        let n = writes_of_a_save(&base, PER..2 * PER);
        let mem = deep_copy(&base);
        interrupted_save(&mem, PER..2 * PER, n - 1, 16);
        let pfs = open_wl(&mem).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("export.graph");
        let mut bytes = Vec::new();
        pfs.write_image(pfs.generation(), OtherSlot::KeepOlder, |_, page| {
            bytes.extend_from_slice(page);
            Ok(())
        })
        .unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let db = crate::Minigraf::open(&path).expect("opens natively");
        assert!(db.verify().unwrap().is_ok(), "verifies clean");
        let rows = match db
            .execute("(query [:find (count ?e) :where [?e :test/n _]])")
            .unwrap()
        {
            crate::QueryResult::QueryResults { results, .. } => results,
            _ => panic!("a query result"),
        };
        assert_eq!(rows.len(), 1);
        assert!(
            matches!(rows[0].first(), Some(Value::Integer(100))),
            "the previous committed state"
        );
    }

    /// An image stamped with a later generation (as an OPFS import stages
    /// one) is the same database: it opens, answers and verifies the same.
    #[test]
    fn image_with_a_later_generation_is_the_same_database() {
        let mem = saved(3, 50);
        let pfs = open_wl(&mem).unwrap();
        for later in [
            pfs.generation(),
            pfs.generation() + 1,
            pfs.generation() + 10,
        ] {
            let mut img = MemoryBackend::new();
            pfs.write_image(later, OtherSlot::Zero, |id, page| img.write_page(id, page))
                .unwrap();
            let opened = open_mem(&img, None).expect("opens");
            assert_eq!(opened.generation(), later);
            assert_eq!(values(&opened), values(&pfs));
            assert!(opened.verify().unwrap().problems.is_empty());
        }
        assert!(
            pfs.write_image(pfs.generation() - 1, OtherSlot::Zero, |_, _| Ok(()))
                .is_err()
        );
    }
}
