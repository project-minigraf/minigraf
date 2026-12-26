//! Covering reads of committed facts (spec §7).
//!
//! Every index entry holds a whole fact, so a read touches only index leaves,
//! the DICT pages that translate its ids, and a value page for a long string.

use crate::error::{ErrorCode, bail_coded};
use crate::graph::types::{EntityId, Fact};
#[cfg(test)]
use crate::storage::Scan;
#[cfg(test)]
use crate::storage::btree::prefix_scan;
use crate::storage::btree::{LeafCursor, MutexStorageBackend};
use crate::storage::cache::PageCache;
use crate::storage::dict::{DictReader, SharedDictCache};
use crate::storage::keys::{self, Index, KeyFact, ValueRef};
use crate::storage::meta::MetaPage;
use crate::storage::node::Entry;
use crate::storage::{CommittedReader, KeySource, LogSource, StorageBackend, TxBound, TxOrder};
use anyhow::Result;
use std::sync::{Arc, Mutex, OnceLock};

// Admit only complete walks that skipped at least eight dead versions.
const MIN_DEAD: usize = 8;
// Leave space for the generation header, mutex and in-progress fill.
const LIMIT: usize = 1024 * 1024 - 512;

// Raw EAVT bytes include inline strings and sets. Long payloads stay on disk.
// Charge four slots for each growable Vec element (including the initial
// four-slot allocation), plus the boxed bytes and allocation overhead.
const PER_KEY: usize = 256;
const PER_RECORD: usize = 80;

#[derive(Default)]
pub(crate) struct Fill {
    dead: usize,
    bytes: usize,
}

#[derive(Default)]
struct Live {
    keys: Vec<Box<[u8]>>,
    bytes: usize,
}

impl Live {
    fn push(&mut self, k: impl AsRef<[u8]> + Into<Box<[u8]>>, budget: usize) {
        if self.bytes > budget {
            return;
        }
        self.bytes += PER_RECORD + k.as_ref().len();
        if self.bytes <= budget {
            self.keys.push(k.into());
        } else {
            self.keys = Vec::new();
        }
    }

    // Checkpoint entries are sorted by triple, then newest transaction first.
    fn updated(&self, mut changes: &[Entry], budget: usize) -> Result<Self> {
        let mut next = Self::default();
        let mut old = self.keys.iter().peekable();
        while let Some((key, _)) = changes.first() {
            let n = keys::triple_len(Index::Eavt, key)?;
            let (triple, rest) = key.split_at(n);
            while let Some(k) = old.next_if(|k| k.as_ref() < triple) {
                next.push(&k[..], budget);
            }
            while old.next_if(|k| k.starts_with(triple)).is_some() {}

            let mut r = keys::Reader::new(rest);
            r.tx_desc()?;
            let newest = key.split_at(n + r.position()).0;
            let end = changes.partition_point(|(k, _)| k.starts_with(triple));
            let (versions, tail) = changes.split_at(end);
            let kept = versions.partition_point(|(k, _)| k.starts_with(newest));
            let winners = versions.split_at(kept).0;
            if !winners.iter().any(|(k, _)| k.last() == Some(&0)) {
                for (k, _) in winners {
                    next.push(&k[..], budget);
                }
            }
            changes = tail;
        }
        for k in old {
            next.push(&k[..], budget);
        }
        Ok(next)
    }

    fn read(
        &self,
        prefix: &[u8],
        resume: Option<&[u8]>,
        max: usize,
        out: &mut Vec<KeyFact>,
    ) -> Result<Option<Vec<u8>>> {
        let start = self.keys.partition_point(|k| match resume {
            Some(after) => &**k < after || k.starts_with(after),
            None => &**k < prefix,
        });
        let (_, rest) = self.keys.split_at(start);
        let mut boundary: Option<Vec<u8>> = None;
        for k in rest.iter().take_while(|k| k.starts_with(prefix)) {
            if let Some(last) = &boundary
                && !k.starts_with(last)
            {
                return Ok(boundary);
            }
            crate::incoming::enumerated();
            out.push(KeyFact::decode(Index::Eavt, k)?);
            if out.len() == max {
                boundary = Some(k.split_at(keys::triple_len(Index::Eavt, k)?).0.to_vec());
            }
        }
        Ok(None)
    }
}

#[derive(Default)]
pub(super) struct Remembered {
    entries: Vec<(Box<[u8]>, Arc<Live>)>,
    bytes: usize,
}

impl Remembered {
    pub(super) fn advance(&self, entries: &[Entry]) -> Result<Self> {
        let mut next = Self::default();
        for (prefix, live) in &self.entries {
            let start = entries.partition_point(|(k, _)| k.as_slice() < prefix.as_ref());
            let rest = entries.split_at(start).1;
            let end = rest.partition_point(|(k, _)| k.starts_with(prefix));
            let live = if end == 0 {
                live.clone()
            } else {
                Arc::new(live.updated(rest.split_at(end).0, LIMIT - next.bytes)?)
            };
            // An over-budget update stopped collecting records. Never admit its prefix.
            if next.bytes + PER_KEY + prefix.len() + live.bytes <= LIMIT {
                next.insert(prefix, live);
            }
        }
        Ok(next)
    }

    fn find(&self, key: &[u8]) -> std::result::Result<usize, usize> {
        self.entries.binary_search_by(|(k, _)| k.as_ref().cmp(key))
    }

    fn get(&self, key: &[u8]) -> Option<Arc<Live>> {
        self.entries
            .get(self.find(key).ok()?)
            .map(|(_, live)| live.clone())
    }

    fn insert(&mut self, key: &[u8], live: Arc<Live>) {
        let bytes = PER_KEY + key.len() + live.bytes;
        if bytes > LIMIT {
            return;
        }
        let Err(at) = self.find(key) else {
            return;
        };
        // Evict whole entries from the sorted suffix, without moving the survivors.
        while self.bytes + bytes > LIMIT {
            let Some((prefix, old)) = self.entries.pop() else {
                return;
            };
            self.bytes -= PER_KEY + prefix.len() + old.bytes;
        }
        self.entries
            .insert(at.min(self.entries.len()), (key.into(), live));
        self.bytes += bytes;
        if self.entries.capacity() > 4 * self.entries.len() {
            self.entries.shrink_to_fit();
        }
    }
}

/// [`CommittedReader`] over one committed meta's trees.
pub struct OnDiskReader {
    work: Option<Arc<crate::query::work::Work>>,
    backend: MutexStorageBackend,
    cache: Arc<PageCache>,
    eavt_root: u64,
    aevt_root: u64,
    avet_root: u64,
    vaet_root: u64,
    dict_root: u64,
    next_eid: u64,
    next_iid: u32,
    last_tx: u64,
    shared: Arc<SharedDictCache>,
    pub(super) remembered: Arc<Mutex<Remembered>>,
    /// How the generation's `tx_id`s run, read on first use (#551).
    tx_order: OnceLock<TxOrder>,
}

impl OnDiskReader {
    pub fn new(
        backend: Arc<Mutex<dyn StorageBackend>>,
        cache: Arc<PageCache>,
        meta: &MetaPage,
    ) -> Self {
        OnDiskReader {
            work: None,
            backend: MutexStorageBackend(backend),
            cache,
            eavt_root: meta.eavt_root,
            aevt_root: meta.aevt_root,
            avet_root: meta.avet_root,
            vaet_root: meta.vaet_root,
            dict_root: meta.dict_root,
            next_eid: meta.next_eid,
            next_iid: meta.next_iid,
            last_tx: meta.last_checkpointed_tx_count,
            shared: Arc::new(SharedDictCache::default()),
            remembered: Arc::default(),
            tx_order: OnceLock::new(),
        }
    }

    /// Facts of every `index` entry starting with `prefix`.
    #[cfg(test)]
    fn scan(
        &self,
        index: Index,
        root: u64,
        prefix: &[u8],
        dict: &mut DictReader<'_>,
    ) -> Result<Vec<Fact>> {
        if root == 0 {
            return Ok(Vec::new());
        }
        prefix_scan(root, prefix, &self.backend, &self.cache)?
            .iter()
            .map(|(k, _)| dict.fact(&KeyFact::decode(index, k)?))
            .collect()
    }

    /// Visit the DICT's transactions `(tx_count, tx_id)` in `tx_count` order,
    /// from `from` on (all when `None`), until `visit` returns false.
    fn dict_txs(
        &self,
        from: Option<u64>,
        visit: &mut dyn FnMut(u64, u64) -> Result<bool>,
    ) -> Result<()> {
        if self.dict_root == 0 {
            return Ok(());
        }
        let prefix = [keys::DICT_TX];
        let mut cursor =
            LeafCursor::new(self.dict_root, Some(&prefix), &self.backend, &self.cache)?;
        if let Some(m) = from {
            cursor.seek(&keys::dict_tx_key(m))?;
        }
        while let Some((k, v)) = cursor.next_ref()? {
            let Some(rest) = k.strip_prefix(&prefix) else {
                break;
            };
            let tx_count = keys::Reader::new(rest).uint()?;
            if !visit(tx_count, keys::read_uint_bytes(v)?)? {
                break;
            }
        }
        Ok(())
    }

    /// Facts of `index` entries starting with `prefix` that survive net-assert
    /// at `as_of`, decided on the key bytes (#379, spec §5.3). Only kept
    /// entries are decoded and translated through the dictionary.
    #[cfg(test)]
    fn live_scan(
        &self,
        index: Index,
        root: u64,
        prefix: &[u8],
        as_of: Option<u64>,
        dict: &mut DictReader<'_>,
    ) -> Result<Vec<Fact>> {
        let mut out = Vec::new();
        let bound = TxBound::of(as_of);
        self.live_walk(
            index,
            root,
            prefix,
            None,
            &bound,
            usize::MAX,
            &mut 0,
            &mut |k| {
                out.push(dict.fact(&KeyFact::decode(index, &k)?)?);
                Ok(())
            },
        )?;
        Ok(out)
    }

    fn root(&self, index: Index) -> u64 {
        match index {
            Index::Eavt => self.eavt_root,
            Index::Aevt => self.aevt_root,
            Index::Avet => self.avet_root,
            Index::Vaet => self.vaet_root,
        }
    }

    /// Visit the keys of `index` entries starting with `prefix` that survive
    /// net-assert among the versions `bound` keeps, in key order, starting
    /// after the triple `resume`.
    ///
    /// The history of one triple is contiguous and newest first, so its first
    /// transaction `bound` keeps decides it (#435): a transaction that
    /// holds a retraction hides the triple, otherwise its assertions are kept
    /// (one, unless written before API-011 existed). Everything older in the
    /// triple is hidden. Entries of transactions `bound` does not keep are
    /// passed over. Entries that are passed over are skipped one by one, and
    /// after [`SEEK_AFTER`] of them in one triple the cursor seeks past the run,
    /// so a long history costs O(log) page visits while a short one costs no
    /// seek.
    ///
    /// Stops at the first triple boundary once `max` keys were visited and
    /// returns the last whole triple, to resume after; `None` when the range
    /// is done.
    #[allow(clippy::too_many_arguments)]
    fn live_walk(
        &self,
        index: Index,
        root: u64,
        prefix: &[u8],
        resume: Option<&[u8]>,
        bound: &TxBound,
        max: usize,
        examined: &mut usize,
        visit: &mut dyn FnMut(Vec<u8>) -> Result<()>,
    ) -> Result<Option<Vec<u8>>> {
        if root == 0 {
            return Ok(None);
        }
        let mut cursor = LeafCursor::new(root, Some(prefix), &self.backend, &self.cache)?;
        if let Some(after) = resume {
            // Past every entry of the triple: `tx↓` starts below 0xFF, and the
            // next triple differs from this one within its length.
            let mut target = after.to_vec();
            target.push(0xFF);
            cursor.seek(&target)?;
        }
        let mut triple: Vec<u8> = Vec::new();
        let mut group = TxGroup::default();
        let mut visited = 0usize;
        // Entries of the current triple are hidden from here on.
        let mut dead = false;
        let mut skipped = 0usize;
        loop {
            if let Some(work) = self.work.as_deref() {
                if !cursor
                    .peek_ref()?
                    .is_some_and(|(k, _)| k.starts_with(prefix))
                {
                    group.flush(visit)?;
                    return Ok(None);
                }
                work.charge()?;
                crate::query::engine::work_event(Some(work), "examined_committed");
            }
            let step = match cursor.next_ref()? {
                Some((k, _)) if k.starts_with(prefix) => {
                    crate::incoming::enumerated();
                    *examined += 1;
                    if dead && k.starts_with(&triple) {
                        Step::Pass(Seek::Triple)
                    } else {
                        let n = keys::triple_len(index, k)?;
                        let (key_triple, rest) = k.split_at(n);
                        let mut r = keys::Reader::new(rest);
                        let tx = r.tx_desc()?;
                        let new_triple = key_triple != triple.as_slice();
                        if new_triple {
                            visited += group.flush(visit)?;
                            if visited >= max && !triple.is_empty() {
                                return Ok(Some(triple));
                            }
                            triple.clear();
                            triple.extend_from_slice(key_triple);
                            dead = false;
                            skipped = 0;
                        }
                        if !bound.keeps_key(tx) {
                            Step::Pass(match bound.kept_below(tx) {
                                Some(older) => Seek::Tx(older),
                                None => Seek::Triple,
                            })
                        } else {
                            let retraction = k.last() == Some(&0);
                            Step::Entry {
                                tx,
                                key: (!retraction).then(|| k.clone()),
                            }
                        }
                    }
                }
                _ => {
                    group.flush(visit)?;
                    return Ok(None);
                }
            };
            match step {
                Step::Pass(past) => {
                    skipped = skipped.saturating_add(1);
                    if skipped >= SEEK_AFTER {
                        skipped = 0;
                        let mut target = triple.clone();
                        match past {
                            Seek::Triple => target.push(0xFF),
                            Seek::Tx(older) => keys::put_tx_desc(&mut target, older),
                        }
                        cursor.seek(&target)?;
                    }
                }
                Step::Entry { tx, key } => {
                    if group.tx.is_some_and(|decided| decided != tx) {
                        // The triple's newest transaction decided it; this
                        // older entry and the rest of the triple are hidden.
                        visited += group.flush(visit)?;
                        dead = true;
                        skipped = 1;
                        continue;
                    }
                    group.tx = Some(tx);
                    match key {
                        Some(key) => {
                            group.assertions.push(key);
                            crate::query::engine::temporary(
                                self.work.as_deref(),
                                "temporary_live_group",
                                group.assertions.len(),
                            );
                        }
                        None => group.retracted = true,
                    }
                }
            }
        }
    }
}

/// Entries of one triple passed over before the walk seeks past them.
const SEEK_AFTER: usize = 8;

/// What the walk does with one entry.
enum Step {
    /// Pass over it; a seek past the run goes to `Seek`.
    Pass(Seek),
    /// An entry of a transaction the bound keeps; `key` is kept for
    /// assertions only.
    Entry { tx: u64, key: Option<Vec<u8>> },
}

/// Where a seek past passed-over entries of one triple goes.
enum Seek {
    /// Past the whole triple.
    Triple,
    /// To the triple's entries of this transaction and older.
    Tx(u64),
}

/// The entries of one triple with one `tx_count`.
#[derive(Default)]
struct TxGroup {
    tx: Option<u64>,
    retracted: bool,
    /// Key of each assertion (distinct windows, since keys are unique).
    assertions: Vec<Vec<u8>>,
}

impl TxGroup {
    /// Visit the group's assertions unless it holds a retraction, and reset
    /// it. Returns the number visited.
    fn flush(&mut self, visit: &mut dyn FnMut(Vec<u8>) -> Result<()>) -> Result<usize> {
        self.tx = None;
        if std::mem::take(&mut self.retracted) {
            self.assertions.clear();
            return Ok(0);
        }
        let n = self.assertions.len();
        for key in self.assertions.drain(..) {
            visit(key)?;
        }
        Ok(n)
    }
}

impl KeySource for OnDiskReader {
    fn next_ids(&self) -> (u64, u32) {
        (self.next_eid, self.next_iid)
    }

    fn eid_of(&self, entity: &EntityId) -> Result<Option<u64>> {
        self.dict().eid_of(entity)
    }

    fn iid_of(&self, ident: &str) -> Result<Option<u32>> {
        self.dict().iid_of(ident)
    }

    fn uuid_of(&self, eid: u64) -> Result<EntityId> {
        self.dict().uuid_of(eid)
    }

    fn uuids_of(
        &self,
        eids: &[u64],
        visit: &mut dyn FnMut(u64, EntityId) -> Result<()>,
    ) -> Result<()> {
        self.dict().uuids_of(eids, visit)
    }

    fn ident_of(&self, iid: u32) -> Result<String> {
        self.dict().name_of(iid)
    }

    fn long_value(&self, vref: ValueRef) -> Result<String> {
        self.dict().long_value(vref)
    }

    fn long_value_ref(&self, s: &str) -> Result<Option<ValueRef>> {
        self.dict().find_long_value(s)
    }

    fn long_bytes(&self, vref: ValueRef) -> Result<Vec<u8>> {
        self.dict().long_bytes(vref)
    }

    fn long_bytes_ref(&self, bytes: &[u8]) -> Result<Option<ValueRef>> {
        self.dict().find_long_bytes(bytes)
    }

    fn tx_id_of(&self, tx_count: u64) -> Result<u64> {
        self.dict().tx_id_of(tx_count)
    }

    fn tx_order(&self) -> Result<TxOrder> {
        if let Some(order) = self.tx_order.get() {
            return Ok(*order);
        }
        let mut order = TxOrder {
            monotonic: true,
            last: None,
        };
        self.dict_txs(None, &mut |tx_count, tx_id| {
            if order.last.is_some_and(|(_, last)| tx_id < last) {
                order.monotonic = false;
            }
            order.last = Some((tx_count, tx_id));
            Ok(true)
        })?;
        Ok(*self.tx_order.get_or_init(|| order))
    }

    fn last_tx_at(&self, t: u64) -> Result<u64> {
        // The first transaction at or after `m`, if its `tx_id` is at most
        // `t`: true up to the newest transaction with `tx_id <= t`, false
        // after it, since `tx_id`s rise with `tx_count` here.
        let at_or_before = |m: u64| -> Result<bool> {
            let mut kept = false;
            self.dict_txs(Some(m), &mut |_, tx_id| {
                kept = tx_id <= t;
                Ok(false)
            })?;
            Ok(kept)
        };
        // The least `m` in `1..=newest + 1` whose first transaction at or
        // after it is not kept; that transaction is `m - 1`.
        let newest = self.tx_order()?.last.map_or(0, |(tx_count, _)| tx_count);
        let (mut lo, mut hi) = (1u64, newest.saturating_add(1));
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if at_or_before(mid)? {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo - 1)
    }

    fn tx_runs(&self, t: u64, out: &mut Vec<(u64, u64)>) -> Result<()> {
        let mut open: Option<(u64, u64)> = None;
        self.dict_txs(None, &mut |tx_count, tx_id| {
            match (tx_id <= t, open.as_mut()) {
                (true, Some(run)) => run.1 = tx_count,
                (true, None) => open = Some((tx_count, tx_count)),
                (false, _) => out.extend(open.take()),
            }
            Ok(true)
        })?;
        out.extend(open);
        Ok(())
    }

    fn any_key(&self, index: Index, prefix: &[u8]) -> Result<bool> {
        let root = self.root(index);
        if root == 0 {
            return Ok(false);
        }
        let mut cursor = LeafCursor::new(root, Some(prefix), &self.backend, &self.cache)?;
        let present = cursor
            .peek_ref()?
            .is_some_and(|(k, _)| k.starts_with(prefix));
        if present {
            crate::query::work::charge(self.work.as_deref())?;
            crate::query::engine::work_event(self.work.as_deref(), "examined_order_probe");
        }
        Ok(present)
    }

    fn live_point(
        &self,
        prefix: &[u8],
        resume: Option<&[u8]>,
        max: usize,
        out: &mut Vec<KeyFact>,
        fill: &mut Fill,
    ) -> Result<Option<Vec<u8>>> {
        let mut r = keys::Reader::new(prefix);
        r.uint()?;
        r.uint()?;
        let key = prefix.split_at(r.position()).0;
        let hit = self
            .remembered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key);
        if let Some(live) = hit {
            return live.read(prefix, resume, max, out);
        }
        if prefix != key || fill.bytes > LIMIT {
            return self.live_keys(Index::Eavt, prefix, resume, &TxBound::All, max, out);
        }

        let start = out.len();
        let mut examined = 0;
        let next = self.live_walk(
            Index::Eavt,
            self.eavt_root,
            prefix,
            resume,
            &TxBound::All,
            max,
            &mut examined,
            &mut |k| {
                out.push(KeyFact::decode(Index::Eavt, &k)?);
                fill.bytes += PER_RECORD + k.len();
                Ok(())
            },
        )?;
        let batch = out.split_at(start).1;
        // A resume boundary includes one lookahead entry from the next batch.
        fill.dead += examined - batch.len() - usize::from(next.is_some());
        if next.is_none() && fill.dead >= MIN_DEAD && fill.bytes <= LIMIT {
            let mut live = Live::default();
            if resume.is_none() {
                for fact in batch {
                    let Some(k) = fact.key(Index::Eavt) else {
                        return Ok(next);
                    };
                    live.push(k, LIMIT);
                }
            } else {
                // Earlier batches have already been released. Only eligible keys
                // pay for a second walk, and only after a complete lookup.
                self.live_walk(
                    Index::Eavt,
                    self.eavt_root,
                    prefix,
                    None,
                    &TxBound::All,
                    usize::MAX,
                    &mut 0,
                    &mut |k| {
                        live.push(k, LIMIT);
                        Ok(())
                    },
                )?;
            }
            self.remembered
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, Arc::new(live));
        }
        Ok(next)
    }

    fn live_keys(
        &self,
        index: Index,
        prefix: &[u8],
        resume: Option<&[u8]>,
        bound: &TxBound,
        max: usize,
        out: &mut Vec<KeyFact>,
    ) -> Result<Option<Vec<u8>>> {
        let root = self.root(index);
        self.live_walk(index, root, prefix, resume, bound, max, &mut 0, &mut |k| {
            out.push(KeyFact::decode(index, &k)?);
            crate::query::engine::temporary(self.work.as_deref(), "temporary_live_keys", out.len());
            Ok(())
        })
    }
}

impl LogSource for OnDiskReader {
    fn last_tx(&self) -> u64 {
        self.last_tx
    }

    fn dict(&self) -> DictReader<'_> {
        DictReader::new(self.dict_root, &self.backend, &self.cache)
            .with_shared(&self.shared)
            .with_work(self.work.as_deref())
    }

    fn walk(
        &self,
        index: Index,
        prefix: &[u8],
        after: Option<&[u8]>,
        visit: &mut dyn FnMut(&[u8]) -> Result<bool>,
    ) -> Result<()> {
        let root = match index {
            Index::Eavt => self.eavt_root,
            Index::Aevt => self.aevt_root,
            Index::Avet | Index::Vaet => {
                bail_coded!(ErrorCode::Int049, "fact log walks EAVT or AEVT only")
            }
        };
        if root == 0 {
            return Ok(());
        }
        let mut cursor = LeafCursor::new(root, Some(prefix), &self.backend, &self.cache)?;
        if let Some(after) = after {
            // Keys are unique, so the first key after `after` is the first one
            // at or above `after ‖ 0x00`.
            let mut target = after.to_vec();
            target.push(0);
            cursor.seek(&target)?;
        }
        while let Some((k, _)) = cursor.next_ref()? {
            if !k.starts_with(prefix) || !visit(k)? {
                break;
            }
        }
        Ok(())
    }

    fn decode(&self, index: Index, keys: &[Vec<u8>]) -> Result<Vec<Fact>> {
        let mut dict = self.dict();
        let mut facts = Vec::with_capacity(keys.len());
        for k in keys {
            facts.push(dict.fact(&KeyFact::decode(index, k)?)?);
        }
        Ok(facts)
    }
}

impl CommittedReader for OnDiskReader {
    fn with_work(&self, work: Arc<crate::query::work::Work>) -> Result<Arc<dyn CommittedReader>> {
        Ok(Arc::new(Self {
            work: Some(work),
            backend: MutexStorageBackend(self.backend.0.clone()),
            cache: self.cache.clone(),
            eavt_root: self.eavt_root,
            aevt_root: self.aevt_root,
            avet_root: self.avet_root,
            vaet_root: self.vaet_root,
            dict_root: self.dict_root,
            next_eid: self.next_eid,
            next_iid: self.next_iid,
            last_tx: self.last_tx,
            shared: self.shared.clone(),
            remembered: Arc::default(),
            tx_order: self.tx_order.clone(),
        }))
    }

    fn incoming_ref_records(
        &self,
        target: EntityId,
        max: usize,
        visit: &mut dyn FnMut(EntityId, String, u64, bool),
    ) -> Result<bool> {
        if self.vaet_root == 0 {
            return Ok(true);
        }
        let mut dict = self.dict();
        let Some(eid) = dict.eid_of(&target)? else {
            return Ok(true);
        };
        let prefix = keys::entity_prefix(eid);
        let mut cursor =
            LeafCursor::new(self.vaet_root, Some(&prefix), &self.backend, &self.cache)?;
        let mut examined = 0;
        loop {
            // Only the target prefix is checked before charging. In particular,
            // do not decode the next version to settle the preceding group.
            match cursor.peek_ref()? {
                None => return Ok(true),
                Some((key, _)) if !key.starts_with(&prefix) => {
                    crate::incoming::prefix_end();
                    return Ok(true);
                }
                Some(_) => {}
            }
            if examined == max {
                return Ok(false);
            }
            examined += 1;
            if let Some((key, _)) = cursor.next_ref()? {
                crate::incoming::enumerated();
                let fact = KeyFact::decode(Index::Vaet, key)?;
                visit(
                    dict.uuid_of(fact.e)?,
                    dict.name_of(fact.a)?,
                    fact.tx_count,
                    fact.asserted,
                );
            }
        }
    }

    fn log_source(&self) -> Option<&dyn LogSource> {
        Some(self)
    }

    fn key_source(&self) -> Option<&dyn KeySource> {
        Some(self)
    }

    #[cfg(test)]
    fn live_facts(&self, scan: Scan<'_>, as_of: Option<u64>) -> Result<Vec<Fact>> {
        let mut dict = self.dict();
        let (index, root, prefix) = match scan {
            Scan::All => (Index::Eavt, self.eavt_root, Vec::new()),
            Scan::Entity(entity) => {
                let Some(e) = dict.eid_of(entity)? else {
                    return Ok(Vec::new());
                };
                dict.seed_entity(e, *entity);
                (Index::Eavt, self.eavt_root, keys::entity_prefix(e))
            }
            Scan::EntityAttribute(entity, attribute) => {
                let (Some(e), Some(a)) = (dict.eid_of(entity)?, dict.iid_of(attribute)?) else {
                    return Ok(Vec::new());
                };
                dict.seed_entity(e, *entity);
                dict.seed_ident(a, attribute);
                (
                    Index::Eavt,
                    self.eavt_root,
                    keys::entity_attribute_prefix(e, a),
                )
            }
            Scan::Attribute(attribute) => {
                let Some(a) = dict.iid_of(attribute)? else {
                    return Ok(Vec::new());
                };
                dict.seed_ident(a, attribute);
                (Index::Aevt, self.aevt_root, keys::attribute_prefix(a))
            }
        };
        self.live_scan(index, root, &prefix, as_of, &mut dict)
    }

    #[cfg(test)]
    fn all_facts(&self) -> Result<Vec<Fact>> {
        if self.eavt_root == 0 {
            return Ok(Vec::new());
        }
        let mut dict = self.dict();
        let mut cursor = LeafCursor::new(self.eavt_root, None, &self.backend, &self.cache)?;
        let mut facts = Vec::new();
        while let Some((k, _)) = cursor.next_ref()? {
            facts.push(dict.fact(&KeyFact::decode(Index::Eavt, k)?)?);
        }
        Ok(facts)
    }

    #[cfg(test)]
    fn facts_for_entity(&self, entity: &EntityId) -> Result<Vec<Fact>> {
        let mut dict = self.dict();
        let Some(e) = dict.eid_of(entity)? else {
            return Ok(Vec::new());
        };
        dict.seed_entity(e, *entity);
        self.scan(
            Index::Eavt,
            self.eavt_root,
            &keys::entity_prefix(e),
            &mut dict,
        )
    }

    #[cfg(test)]
    fn facts_for_entity_attribute(&self, entity: &EntityId, attribute: &str) -> Result<Vec<Fact>> {
        let mut dict = self.dict();
        let (Some(e), Some(a)) = (dict.eid_of(entity)?, dict.iid_of(attribute)?) else {
            return Ok(Vec::new());
        };
        dict.seed_entity(e, *entity);
        dict.seed_ident(a, attribute);
        let prefix = keys::entity_attribute_prefix(e, a);
        self.scan(Index::Eavt, self.eavt_root, &prefix, &mut dict)
    }

    #[cfg(test)]
    fn facts_for_attribute(&self, attribute: &str) -> Result<Vec<Fact>> {
        let mut dict = self.dict();
        let Some(a) = dict.iid_of(attribute)? else {
            return Ok(Vec::new());
        };
        dict.seed_ident(a, attribute);
        self.scan(
            Index::Aevt,
            self.aevt_root,
            &keys::attribute_prefix(a),
            &mut dict,
        )
    }
}

/// Every fact in `root`'s tree of kind `index`, in key order (tests, verify).
#[cfg(all(test, not(target_arch = "wasm32")))]
pub fn all_entries_as_facts(
    index: Index,
    root: u64,
    dict_root: u64,
    backend: &dyn StorageBackend,
    cache: &PageCache,
) -> Result<Vec<Fact>> {
    let mut dict = DictReader::new(dict_root, backend, cache);
    if root == 0 {
        return Ok(Vec::new());
    }
    prefix_scan(root, &[], backend, cache)?
        .iter()
        .map(|(k, _)| dict.fact(&KeyFact::decode(index, k)?))
        .collect()
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod point_tests {
    use super::*;
    use crate::storage::backend::FileBackend;
    use crate::storage::btree::build_btree;
    use crate::storage::fault::{self, Fault, Site};
    use crate::storage::keys::KeyValue;
    use crate::storage::page::PageAllocator;

    fn point_reader(live: i64) -> (tempfile::TempDir, OnDiskReader, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        let mut backend = FileBackend::open(dir.path().join("point.graph")).unwrap();
        let cache = Arc::new(PageCache::new(0));
        let mut alloc = PageAllocator::new(Vec::new(), 2, 1);
        let mut meta = MetaPage::empty(1);
        let entries = (-8..live)
            .map(|v| {
                let fact = KeyFact {
                    e: 1,
                    a: 1,
                    v: KeyValue::Int(v),
                    tx_count: 1,
                    vf: 0,
                    vt: i64::MAX,
                    asserted: v >= 0,
                };
                (fact.key(Index::Eavt).unwrap(), Vec::new())
            })
            .collect();
        meta.eavt_root = build_btree(entries, &mut backend, &cache, &mut alloc).unwrap();
        let reader = OnDiskReader::new(Arc::new(Mutex::new(backend)), cache, &meta);
        (dir, reader, keys::entity_attribute_prefix(1, 1))
    }

    #[test]
    fn oversized_final_batch_finishes_without_a_second_walk() {
        let (_dir, reader, prefix) = point_reader(12_000);
        let mut fill = Fill::default();
        let mut out = Vec::new();
        let resume = reader
            .live_point(&prefix, None, 1, &mut out, &mut fill)
            .unwrap();
        assert_eq!(
            resume,
            Some(keys::entity_attribute_value_prefix(1, 1, &KeyValue::Int(0)))
        );
        crate::incoming::enumeration();
        let end = reader
            .live_point(&prefix, resume.as_deref(), usize::MAX, &mut out, &mut fill)
            .unwrap();
        assert_eq!(end, None);
        assert_eq!(crate::incoming::enumeration().0, 11_999);
        assert!(
            out.into_iter()
                .map(|f| f.v)
                .eq((0..12_000).map(KeyValue::Int))
        );
        assert!(reader.remembered.lock().unwrap().get(&prefix).is_none());
    }

    #[test]
    fn failed_second_walk_does_not_publish_a_partial_point() {
        let (_dir, reader, prefix) = point_reader(2);
        let mut fill = Fill::default();
        let mut out = Vec::new();
        let resume = reader
            .live_point(&prefix, None, 1, &mut out, &mut fill)
            .unwrap();
        let after = resume.as_deref();
        assert_eq!(out.len(), 1);
        // Count the reads up to the refill without assuming a particular tree layout.
        fault::arm(Fault::ReadEio, u64::MAX);
        reader
            .live_keys(
                Index::Eavt,
                &prefix,
                after,
                &TxBound::All,
                1,
                &mut Vec::new(),
            )
            .unwrap();
        let reads = fault::count();
        assert_eq!(fault::disarm(), None);
        fault::arm(Fault::ReadEio, reads);
        let result = reader.live_point(&prefix, after, 1, &mut out, &mut fill);
        assert_eq!(fault::disarm(), Some(Site::PageRead));
        assert_eq!(
            crate::MinigrafError::from(result.unwrap_err()).code(),
            "INT-000"
        );
        assert!(reader.remembered.lock().unwrap().get(&prefix).is_none());
        assert_eq!(assert_complete_point(&reader, &prefix), 10);
    }

    fn assert_complete_point(reader: &OnDiskReader, prefix: &[u8]) -> usize {
        let mut out = Vec::new();
        crate::incoming::enumeration();
        reader
            .live_point(prefix, None, 2, &mut out, &mut Fill::default())
            .unwrap();
        assert_eq!(
            out.into_iter().map(|f| f.v).collect::<Vec<_>>(),
            [KeyValue::Int(0), KeyValue::Int(1)]
        );
        crate::incoming::enumeration().0
    }

    #[test]
    fn poisoned_cache_still_warms_and_serves_the_complete_point() {
        let (_dir, reader, prefix) = point_reader(2);
        let cache = reader.remembered.clone();
        let handle = std::thread::spawn(move || {
            let _guard = cache.lock().unwrap();
            panic!("poison the cache lock");
        });
        assert!(handle.join().is_err());
        assert_eq!(assert_complete_point(&reader, &prefix), 10);
        assert_eq!(assert_complete_point(&reader, &prefix), 2);
    }

    #[test]
    fn live_scan_propagates_a_failed_page_read() {
        let (_dir, reader, _) = point_reader(2);
        fault::arm(Fault::ReadEio, 0);
        let result = reader.live_facts(crate::storage::Scan::All, None).err();
        assert_eq!(fault::disarm(), Some(Site::PageRead));
        assert_eq!(
            crate::MinigrafError::from(result.unwrap()).code(),
            "INT-000"
        );
    }
}

#[cfg(test)]
mod order_probe_tests {
    use super::*;
    use crate::storage::btree::{build_btree, tests::CountingBackend};
    use crate::storage::keys::{KeyValue, ValueKind};
    use crate::storage::page::PageAllocator;

    #[test]
    fn a_fitting_entry_can_displace_multiple_keys_but_an_oversized_one_cannot() {
        let mut cache = Remembered::default();
        let entry = |size| {
            let mut live = Live::default();
            live.push(vec![0u8; size], LIMIT);
            Arc::new(live)
        };
        for i in 0..8 {
            cache.insert(&[i], entry(LIMIT / 9));
        }
        assert_eq!(cache.entries.len(), 8);
        let used = cache.bytes;
        cache.insert(&[0], entry(LIMIT / 9));
        assert_eq!(cache.bytes, used, "two fills of one key share one charge");
        assert!((0..8).all(|i| cache.get(&[i]).is_some()));

        let size = LIMIT - PER_KEY - 1 - PER_RECORD;
        cache.insert(&[8], entry(size));
        assert_eq!(cache.bytes, LIMIT);
        assert_eq!(cache.entries.len(), 1);
        assert!(
            cache.entries.capacity() <= 4,
            "one entry is charged for four slots"
        );
        cache.insert(&[9], entry(LIMIT));
        assert_eq!(cache.get(&[8]).unwrap().keys[0].len(), size);
        assert!(cache.get(&[9]).is_none());
        assert_eq!(cache.bytes, LIMIT);
    }

    #[test]
    fn checkpoint_growth_cannot_publish_a_truncated_entry() {
        let mut cache = Remembered::default();
        let first = keys::entity_attribute_prefix(1, 1);
        let second = keys::entity_attribute_prefix(2, 1);
        let size = LIMIT - 2 * PER_KEY - first.len() - second.len() - PER_RECORD;
        let mut live = Live::default();
        live.push(vec![0u8; size], LIMIT);
        cache.insert(&first, Arc::new(live));
        cache.insert(&second, Arc::default());
        assert_eq!(cache.bytes, LIMIT);
        let changes: Vec<_> = (0..8)
            .map(|i| {
                let fact = KeyFact {
                    e: 2,
                    a: 1,
                    v: KeyValue::Int(i),
                    tx_count: 2,
                    vf: 0,
                    vt: i64::MAX,
                    asserted: true,
                };
                (fact.key(Index::Eavt).unwrap(), Vec::new())
            })
            .collect();
        let next = cache.advance(&changes).unwrap();
        assert_eq!(next.get(&first).unwrap().keys[0].len(), size);
        assert!(next.get(&second).is_none());
        assert_eq!(next.bytes, LIMIT - PER_KEY - second.len());
    }

    #[test]
    fn checkpoint_merge_keeps_all_winning_windows_unless_retracted() {
        let entry = |tx_count, vf, asserted| {
            let fact = KeyFact {
                e: 1,
                a: 1,
                v: KeyValue::Int(1),
                tx_count,
                vf,
                vt: vf + 1,
                asserted,
            };
            (fact.key(Index::Eavt).unwrap(), Vec::new())
        };
        let mut changes = vec![entry(2, 1, true), entry(2, 2, true), entry(1, 0, true)];
        changes.sort();
        let live = Live::default().updated(&changes, LIMIT).unwrap();
        let mut out = Vec::new();
        assert_eq!(live.read(&[], None, 1, &mut out).unwrap(), None);
        assert_eq!(out.iter().map(|f| f.vf).collect::<Vec<_>>(), [1, 2]);
        changes.push(entry(2, 3, false));
        changes.sort();
        assert!(live.updated(&changes, LIMIT).unwrap().keys.is_empty());
    }

    #[test]
    fn raw_kind_probe_sees_retractions_without_walking_them() {
        let mut backend = CountingBackend::new();
        let cache = Arc::new(PageCache::new(0));
        let entries = (1..=8192u64)
            .map(|e| {
                let fact = KeyFact {
                    e,
                    a: 7,
                    v: KeyValue::Float(e as f64),
                    tx_count: 1,
                    vf: 0,
                    vt: i64::MAX,
                    asserted: false,
                };
                (fact.key(Index::Avet).unwrap(), Vec::new())
            })
            .collect();
        let mut alloc = PageAllocator::new(Vec::new(), 2, 1);
        let mut meta = MetaPage::empty(1);
        meta.avet_root = build_btree(entries, &mut backend, &cache, &mut alloc).unwrap();
        let backend = Arc::new(Mutex::new(backend));
        let reader = OnDiskReader::new(backend.clone(), cache, &meta);
        for (kind, expected) in [(ValueKind::Float, true), (ValueKind::Integer, false)] {
            backend.lock().unwrap().reset();
            let actual = reader
                .any_key(Index::Avet, &keys::attribute_kind_prefix(7, kind))
                .unwrap();
            assert_eq!(actual, expected, "raw history, not live rows");
            assert!(
                backend.lock().unwrap().reads() <= 8,
                "one tree descent, no history walk"
            );
        }
        backend.lock().unwrap().reset();
        assert!(!reader.any_key(Index::Eavt, &[]).unwrap());
        assert_eq!(
            backend.lock().unwrap().reads(),
            0,
            "an absent tree reads no pages"
        );
    }
}

#[cfg(test)]
mod uuid_batch_tests {
    use super::*;
    use crate::storage::btree::tests::CountingBackend;
    use crate::storage::page::PageAllocator;

    #[test]
    fn on_disk_uuid_override_shares_paths() {
        let mut backend = CountingBackend::new();
        let cache = Arc::new(PageCache::new(0));
        let entries = (1..=2048u64)
            .map(|e| {
                (
                    keys::dict_eid_key(e),
                    EntityId::from_u128(u128::from(e)).as_bytes().to_vec(),
                )
            })
            .collect();
        let mut alloc = PageAllocator::new(Vec::new(), 2, 1);
        let mut meta = MetaPage::empty(1);
        meta.dict_root =
            crate::storage::btree::build_btree(entries, &mut backend, &cache, &mut alloc).unwrap();
        meta.next_eid = 2049;
        let backend = Arc::new(Mutex::new(backend));
        let reader = OnDiskReader::new(backend.clone(), cache, &meta);
        let cases = [
            ((1..=2048).collect::<Vec<u64>>(), true),
            ((1..=63).collect(), false),
            ((1..=64).collect(), true),
            ((1..=256).map(|i| i * 7).collect(), false),
            ((1..=63).chain([129]).collect(), true),
            ((1..=63).chain([130]).collect(), false),
        ];
        for (requested, dense) in cases {
            backend.lock().unwrap().reset();
            let expected: Vec<_> = requested
                .iter()
                .map(|&e| reader.uuid_of(e).unwrap())
                .collect();
            let scalar_reads = backend.lock().unwrap().reads();
            backend.lock().unwrap().reset();
            let mut actual = Vec::new();
            reader
                .uuids_of(&requested, &mut |_, u| {
                    actual.push(u);
                    Ok(())
                })
                .unwrap();
            assert!(actual == expected, "same UUIDs in requested order");
            let batch_reads = backend.lock().unwrap().reads();
            assert!(
                batch_reads <= scalar_reads,
                "sparse batches retain scalar read cost"
            );
            if dense {
                assert!(
                    batch_reads < scalar_reads / 4,
                    "dense batches share leaf reads"
                );
            }
        }
    }
}

#[cfg(test)]
mod incoming_tests {
    use super::*;
    use crate::storage::backend::memory::MemoryBackend;
    use crate::storage::btree::build_btree;
    use crate::storage::page::PageAllocator;

    #[test]
    fn incoming_refs_read_errors_remain_errors() {
        let target = EntityId::from_u128(9);
        let mut backend = MemoryBackend::new();
        let cache = Arc::new(PageCache::new(0));
        let mut alloc = PageAllocator::new(Vec::new(), 2, 1);
        let mut meta = MetaPage::empty(1);
        meta.dict_root = build_btree(
            vec![(keys::dict_uuid_key(&target), keys::uint_bytes(1))],
            &mut backend,
            &cache,
            &mut alloc,
        )
        .unwrap();
        // The target prefix exists, but the rest of this fact is malformed.
        meta.vaet_root = build_btree(
            vec![(keys::entity_prefix(1), Vec::new())],
            &mut backend,
            &cache,
            &mut alloc,
        )
        .unwrap();
        let backend = Arc::new(Mutex::new(backend));
        let reader = OnDiskReader::new(backend.clone(), cache.clone(), &meta);
        let mut visits = 0;
        assert!(
            !reader
                .incoming_ref_records(target, 0, &mut |_, _, _, _| visits += 1)
                .unwrap()
        );
        let err = reader
            .incoming_ref_records(target, 1, &mut |_, _, _, _| visits += 1)
            .unwrap_err();
        assert_eq!(crate::MinigrafError::from(err).code(), "INT-049");
        assert_eq!(visits, 0);
        // An unavailable VAET page is an error even with an otherwise readable DICT.
        meta.vaet_root = alloc.next_append() + 100;
        let reader = OnDiskReader::new(backend, cache, &meta);
        assert!(
            reader
                .incoming_ref_records(target, 10, &mut |_, _, _, _| visits += 1)
                .is_err()
        );
        assert_eq!(visits, 0);
    }
}
