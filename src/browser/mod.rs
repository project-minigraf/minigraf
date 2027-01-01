//! Browser WASM support: the `BrowserDb` façade, in memory, backed by
//! IndexedDB, or backed by an OPFS file in a dedicated worker (#441).
//!
//! This module is only compiled for `wasm32-unknown-unknown` with the `browser`
//! feature enabled. It is **not** compatible with Node.js, Deno, Bun, or any
//! server-side runtime. For server-side Node.js, use `@minigraf/node` (Phase 8.3).

/// The storage under a `BrowserDb`: page buffer or OPFS file.
mod backend;
/// Bind values read from JavaScript for prepared queries and transactions.
mod binds;
/// Synchronous in-memory page buffer with dirty-page tracking.
pub mod buffer;
/// IndexedDB atomicity, settlement and ordered flush regressions (#894).
#[cfg(test)]
mod flush_tests;
#[cfg(test)]
mod golden_tests;
/// Incoming-reference lookup parity and JS boundary tests (#925).
#[cfg(test)]
mod incoming_tests;
/// Async IndexedDB backend for browser WASM persistence.
pub mod indexeddb;
/// OPFS file backend for `BrowserDb.openOpfs` (#441).
mod opfs;
/// Tests of OPFS mode, run in a dedicated worker (#441).
#[cfg(all(target_arch = "wasm32", feature = "browser", test))]
mod opfs_tests;
/// Tests of `BrowserWriteTransaction` (#824).
#[cfg(all(target_arch = "wasm32", feature = "browser", test))]
mod tx_tests;
/// User-defined functions from JavaScript (#180).
mod udfs;
/// Read and commit versions (#1031).
#[cfg(all(target_arch = "wasm32", feature = "browser", test))]
mod version_tests;

use crate::browser::backend::BrowserBackend;
use crate::browser::buffer::BrowserBufferBackend;
use crate::browser::indexeddb::IndexedDbBackend;
use crate::browser::opfs::{OpfsBackend, OpfsFile};
use crate::error::{ErrorCode, err_coded};
use crate::graph::FactStorage;
use crate::query::datalog::executor::{DatalogExecutor, QueryResult};
use crate::query::datalog::functions::Functions;
use crate::query::datalog::parser::parse_datalog_command;
use crate::query::datalog::prepared::{BindValue, PreparedQuery};
use crate::query::datalog::rules::RuleRegistry;
use crate::query::datalog::types::DatalogCommand;
use crate::storage::StorageBackend;
use crate::storage::persistent_facts::{OtherSlot, PersistentFactStorage};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, RwLock};
use wasm_bindgen::prelude::*;

/// OPFS mode's page cache: the storage default, 256 pages (1 MiB).
const OPFS_PAGE_CACHE: usize = 256;

/// One open database, shared by its `BrowserDb` and every dependent
/// (cursor, prepared query, transaction). Its lifecycle flags live outside
/// the `RefCell`, so a call made while a query holds `inner.borrow()` (from a
/// user function) can still read them. It derefs to that `RefCell`.
struct Db {
    inner: RefCell<BrowserDbInner>,
    /// After `close()`: every call but disposal is `API-018` (#441).
    closed: Cell<bool>,
    /// An OPFS import's body is running: calls are "busy" (`API-027`).
    importing: Cell<bool>,
    /// Queries of this database running now (a user function's `close()`
    /// is then refused).
    running: Cell<u32>,
    /// Bumped when an OPFS import publishes a new database: cursors and
    /// prepared queries from before are `API-018`.
    epoch: Cell<u64>,
    /// Bumped when a memory or IndexedDB import replaces the history: earlier
    /// prepared queries and cursors' versions are `API-018`. Open cursors stay
    /// readable, so this does not move `epoch`.
    history: Cell<u64>,
    /// OPFS mode's file and where it lives; `None` in the other modes.
    opfs: Option<OpfsMode>,
    /// First failed IndexedDB flush, independent of the replaceable pfs.
    failed_flush: Cell<Option<u64>>,
    /// Only the last outstanding barrier is retained; settled batches and
    /// predecessor promises are released, not a history of all writes.
    flush_tail: RefCell<Option<(u64, js_sys::Promise)>>,
    flush_sequence: Cell<u64>,
}

struct OpfsMode {
    dir: web_sys::FileSystemDirectoryHandle,
    /// `<name>.graph`.
    file_name: String,
    file: Arc<OpfsFile>,
}

impl std::ops::Deref for Db {
    type Target = RefCell<BrowserDbInner>;
    fn deref(&self) -> &RefCell<BrowserDbInner> {
        &self.inner
    }
}

impl Db {
    fn new(inner: BrowserDbInner, opfs: Option<OpfsMode>) -> Rc<Db> {
        Rc::new(Db {
            inner: RefCell::new(inner),
            closed: Cell::new(false),
            importing: Cell::new(false),
            running: Cell::new(0),
            epoch: Cell::new(0),
            history: Cell::new(0),
            opfs,
            failed_flush: Cell::new(None),
            flush_tail: RefCell::new(None),
            flush_sequence: Cell::new(0),
        })
    }

    /// Whether a call on the database may start work: `API-018` once
    /// closed, then "busy" while importing. Callers check `INT-001` after.
    fn admit(&self) -> Result<(), JsValue> {
        if self.closed.get() {
            return Err(closed_error("database"));
        }
        self.refuse_importing()
    }

    /// [`admit`](Self::admit) for a dependent from `epoch`: `API-018` too
    /// when an import has replaced the database it was made on.
    fn admit_from(&self, epoch: u64, what: &str) -> Result<(), JsValue> {
        if self.closed.get() {
            return Err(closed_error("database"));
        }
        if self.epoch.get() != epoch {
            return Err(replaced_error(what));
        }
        self.refuse_importing()
    }

    fn admit_history(&self, epoch: u64, history: u64, what: &str) -> Result<(), JsValue> {
        self.admit_from(epoch, what)?;
        if self.history.get() != history {
            return Err(replaced_error(what));
        }
        Ok(())
    }

    fn refuse_importing(&self) -> Result<(), JsValue> {
        if self.importing.get() {
            return Err(busy("an import is in progress"));
        }
        Ok(())
    }

    fn refuse_failed_flush(&self) -> Result<(), JsValue> {
        if self.failed_flush.get().is_some() {
            return Err(to_js_error(err_coded!(ErrorCode::Stg046)));
        }
        Ok(())
    }

    fn fail_flush(&self, sequence: u64) {
        self.failed_flush.set(Some(
            self.failed_flush
                .get()
                .map_or(sequence, |old| old.min(sequence)),
        ));
    }

    /// Reserve the flush's place in the IndexedDB sequence synchronously,
    /// before returning the JavaScript promise that does the work. Internal
    /// barriers resolve even on failure, so an earlier flush cannot cause an
    /// unhandled promise rejection. Each operation reports its own error.
    fn flush(self: &Rc<Self>, work: FlushWork) -> js_sys::Promise {
        let idb = self
            .borrow()
            .idb
            .as_ref()
            .map(IndexedDbBackend::clone_handle);
        let Some(idb) = idb else {
            return match work.0 {
                Ok(_) => js_sys::Promise::resolve(&JsValue::UNDEFINED),
                Err(error) => js_sys::Promise::reject(&error),
            };
        };
        let sequence = self.flush_sequence.get() + 1;
        self.flush_sequence.set(sequence);
        if work.0.is_err() {
            // Preparation failed after memory changed. Record it now, but
            // allow earlier flushes to finish their own successful prefix.
            self.fail_flush(sequence);
        }
        let previous = self.flush_tail.borrow_mut().take();
        if previous.is_none() && work.0.as_ref().is_ok_and(Flush::is_empty) {
            return js_sys::Promise::resolve(&JsValue::UNDEFINED);
        }
        let mut release = None;
        let barrier = js_sys::Promise::new(&mut |resolve, _| release = Some(resolve));
        *self.flush_tail.borrow_mut() = Some((sequence, barrier));
        let db = self.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            if let Some((_, previous)) = previous {
                let _ = wasm_bindgen_futures::JsFuture::from(previous).await;
            }
            let result = async {
                if db.closed.get() {
                    return Err(closed_error("database"));
                }
                if db
                    .failed_flush
                    .get()
                    .is_some_and(|failed| failed < sequence)
                {
                    return Err(to_js_error(err_coded!(ErrorCode::Stg046)));
                }
                let flush = work.0?;
                idb.write_pages(flush.puts, flush.deletes)
                    .await
                    .inspect_err(|_| db.fail_flush(sequence))
            }
            .await;
            if db
                .flush_tail
                .borrow()
                .as_ref()
                .is_some_and(|(last, _)| *last == sequence)
            {
                db.flush_tail.borrow_mut().take();
            }
            if let Some(release) = release {
                let _ = release.call0(&JsValue::NULL);
            }
            result.map(|()| JsValue::UNDEFINED)
        })
    }

    /// Count a running query until the guard drops.
    fn run(&self) -> Running<'_> {
        self.running.set(self.running.get() + 1);
        Running(self)
    }

    /// Close: release the OPFS handle or the IndexedDB connection, keep
    /// nothing to save. Already closed: nothing to do.
    fn close(&self) -> Result<(), JsValue> {
        if self.closed.get() {
            return Ok(());
        }
        self.refuse_importing()?;
        if self.running.get() > 0 {
            return Err(busy(
                "close() was called while a query of this database runs",
            ));
        }
        self.closed.set(true);
        if let Some(opfs) = &self.opfs {
            opfs.file.close();
        }
        if let Ok(mut inner) = self.inner.try_borrow_mut() {
            inner.pfs.discard();
            inner.tx_open = false;
            inner.withheld.clear();
            if let Some(idb) = inner.idb.take() {
                idb.db.close();
            }
        }
        Ok(())
    }
}

impl Drop for Db {
    /// Freeing the database and every dependent saves nothing: each write
    /// was stored when it was acknowledged, or failed.
    fn drop(&mut self) {
        self.inner.get_mut().pfs.discard();
        if let Some(opfs) = &self.opfs {
            opfs.file.close();
        }
    }
}

/// A query of the database is running while this lives.
struct Running<'a>(&'a Db);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.running.set(self.0.running.get() - 1);
    }
}

/// `[API-018]`: `what` is closed.
fn closed_error(what: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&crate::MinigrafError::closed(what).to_string())
}

fn replaced_error(what: &str) -> JsValue {
    closed_error(format!("{what} (an import replaced its database)"))
}

/// `[API-027]`: the database is busy, because of `why`.
fn busy(why: &str) -> JsValue {
    to_js_error(err_coded!(ErrorCode::Api027, why))
}

/// A thrown JavaScript value as text, for messages.
fn js_text(e: &JsValue) -> String {
    e.as_string().unwrap_or_else(|| format!("{e:?}"))
}

/// Internal state shared by all `BrowserDb` clones.
struct BrowserDbInner {
    fact_storage: FactStorage,
    rules: Arc<RwLock<RuleRegistry>>,
    functions: Arc<Functions>,
    pfs: PersistentFactStorage<BrowserBackend>,
    /// `None` for in-memory databases (no IDB backing).
    idb: Option<IndexedDbBackend>,
    /// Free pages whose bytes are kept because an open cursor's generation
    /// may read them (#543); dropped by a later commit once out of force.
    withheld: Vec<u64>,
    /// Whether a `BrowserWriteTransaction` is open (#824): every other call
    /// that reads or writes is then `INT-001`.
    tx_open: bool,
}

impl BrowserDbInner {
    /// `INT-001` while a transaction is open.
    fn refuse_in_tx(&self) -> anyhow::Result<()> {
        if self.tx_open {
            crate::error::bail_coded!(crate::error::ErrorCode::Int001);
        }
        Ok(())
    }
}

/// `INT-001` while a transaction of `db` is open.
fn refuse_in_tx(db: &Db) -> Result<(), JsValue> {
    db.borrow().refuse_in_tx().map_err(to_js_error)
}

/// Browser-only Minigraf database handle: in memory (`openInMemory`),
/// backed by IndexedDB (`open`), or backed by an OPFS file in a dedicated
/// worker (`openOpfs`).
///
/// `execute`, `checkpoint`, `importGraph` and a transaction's `commit` and
/// `commitWithVersion` return `Promise`s; the other methods are synchronous.
///
/// IndexedDB flushes are atomic and ordered. A failed flush rejects with
/// `[STG-048]`; a failure preparing pages keeps its engine code. The handle
/// then refuses new writes, commits, checkpoints and imports with `[STG-046]`
/// until close and reopen. Reads and export still include work already applied
/// in memory, including rejected work; export is not a durability acknowledgement.
/// Reopen recovers the successful prefix before the failed flush.
///
/// **Not compatible with Node.js.** Use `@minigraf/node` for server-side use.
#[wasm_bindgen]
pub struct BrowserDb {
    inner: Rc<Db>,
}

/// A new database's state over `pfs`.
fn inner_over(
    pfs: PersistentFactStorage<BrowserBackend>,
    idb: Option<IndexedDbBackend>,
) -> BrowserDbInner {
    BrowserDbInner {
        fact_storage: pfs.storage().clone(),
        rules: Arc::new(RwLock::new(RuleRegistry::new())),
        functions: Arc::new(Functions::with_builtins()),
        pfs,
        idb,
        withheld: Vec::new(),
        tx_open: false,
    }
}

#[wasm_bindgen]
impl BrowserDb {
    /// Open an in-memory database (no IndexedDB — for testing only).
    ///
    /// Data is lost when the page is closed. Use `BrowserDb.open()` for persistence.
    #[wasm_bindgen(js_name = openInMemory)]
    pub fn open_in_memory() -> Result<BrowserDb, JsValue> {
        let buffer = BrowserBackend::Buffer(BrowserBufferBackend::new());
        // Page cache capacity 0: `BrowserBufferBackend` is already an in-memory
        // page store, so the LRU cache would only duplicate pages and add
        // HashMap overhead for zero benefit. See #275.
        let pfs = PersistentFactStorage::new(buffer, 0).map_err(to_js_error)?;
        Ok(BrowserDb {
            inner: Db::new(inner_over(pfs, None), None),
        })
    }

    /// Open or create a database backed by IndexedDB.
    ///
    /// `db_name` is used as both the IndexedDB database name and object store name.
    /// Called as `await BrowserDb.open("mydb")` — NOT `new BrowserDb()`.
    #[wasm_bindgen(js_name = open)]
    pub async fn open(db_name: &str) -> Result<BrowserDb, JsValue> {
        let idb = IndexedDbBackend::open(db_name).await?;
        let existing = idb.load_all_pages().await?;

        let buffer = BrowserBackend::Buffer(BrowserBufferBackend::load_pages(existing));
        // Page cache capacity 0 — see comment in `open_in_memory` above.
        let mut pfs = PersistentFactStorage::new(buffer, 0).map_err(to_js_error)?;

        // Opening may have written pages: a v7 store is migrated to v8 (#411).
        // Store them, and drop the free pages (after a migration, the whole v7
        // region) from memory and from IndexedDB (#440). A v8 store with no
        // free page bytes left writes nothing.
        let free = pfs.free_page_ids().map_err(to_js_error)?;
        let flush = take_flush(&mut pfs, free)?;
        idb.write_pages(flush.puts, flush.deletes).await?;

        Ok(BrowserDb {
            inner: Db::new(inner_over(pfs, Some(idb)), None),
        })
    }

    /// Open or create the database `name` as one file in the Origin Private
    /// File System (#441), read and written in place through a sync access
    /// handle: no page is held in memory beyond a 1 MiB page cache, and each
    /// commit is stored before its promise resolves. Call it from a
    /// dedicated worker:
    ///
    /// ```js
    /// const db = await BrowserDb.openOpfs('mydb');
    /// await db.execute('(transact [[:alice :name "Alice"]])');
    /// db.close();
    /// ```
    ///
    /// The file is `<name>.graph` in the origin's OPFS root; OPFS-mode and
    /// IndexedDB-mode databases of one name are unrelated. Elsewhere than a
    /// dedicated worker with OPFS this rejects with `[API-026]`, creating
    /// nothing; an empty name, one with `/` or `\`, or `.`/`..` is
    /// `[API-017]`. While the database is open, a second `openOpfs` of it
    /// from any worker or tab rejects with `[STG-026]`; `close()`, or the
    /// worker ending, releases it.
    #[wasm_bindgen(js_name = openOpfs)]
    pub async fn open_opfs(name: String) -> Result<BrowserDb, JsValue> {
        opfs::check_name(&name)?;
        let dir = opfs::root().await?;
        let file_name = format!("{name}{}", opfs::FILE_SUFFIX);
        let staging = format!("{file_name}{}", opfs::STAGING_SUFFIX);
        let file = opfs::open_file(&dir, &file_name, true)
            .await
            .map_err(to_js_error)?
            .ok_or_else(|| {
                to_js_error(opfs::storage_error(
                    format!("open {file_name}"),
                    "NotFoundError",
                ))
            })?;
        // The handle is the lock. Every failure from here drops `file`,
        // which releases it; a refused open writes nothing.
        opfs::recover_import(&dir, &staging, &file)
            .await
            .map_err(to_js_error)?;
        let pfs = PersistentFactStorage::open_wal_less(
            BrowserBackend::Opfs(OpfsBackend::new(file.clone())),
            OPFS_PAGE_CACHE,
        )
        .map_err(to_js_error)?;
        Ok(BrowserDb {
            inner: Db::new(
                inner_over(pfs, None),
                Some(OpfsMode {
                    dir,
                    file_name,
                    file,
                }),
            ),
        })
    }

    /// Close the database (#441). Synchronous and idempotent; it stores
    /// nothing, since every acknowledged write is already stored: an open
    /// write transaction is discarded, and an in-memory database is gone.
    /// In OPFS mode it releases the file's lock; in IndexedDB mode it closes
    /// the connection, so a commit whose flush had not started rejects with
    /// `[API-018]`.
    ///
    /// Afterwards every method of the database and of its cursors, prepared
    /// queries and transactions fails with `[API-018]`, except a cursor's
    /// `close()`, a transaction's `rollback()`, `free()` and `close()`
    /// itself. Refused with `[API-027]` while an import runs, and when called
    /// from a user function while a query of this database runs.
    pub fn close(&self) -> Result<(), JsValue> {
        self.inner.close()
    }

    /// Execute a Datalog command string and return a JSON-encoded result.
    ///
    /// In IndexedDB mode, a failed flush rejects with `[STG-048]` and later
    /// transact/retract calls reject with `[STG-046]` without changing memory.
    /// Queries and rules remain available; close and reopen to recover.
    ///
    /// Returns a `Promise<string>` in JavaScript. The string contains one of these JSON results:
    /// - Query: `{"variables": [...], "results": [[...], ...]}`
    /// - Transact: `{"transacted": <tx_id>}`
    /// - Retract: `{"retracted": <tx_id>}`
    /// - Rule: `{"ok": true}`
    #[wasm_bindgen(js_name = execute)]
    pub async fn execute(&self, datalog: String) -> Result<String, JsValue> {
        self.inner.admit()?;
        refuse_in_tx(&self.inner)?;
        let cmd = parse_datalog_command(&datalog).map_err(to_js_error)?;
        // BrowserDb takes no options: the default override list (#869).
        if let DatalogCommand::Query(q) = &cmd {
            crate::overrides::check_overrides(q, crate::Overridable::DEFAULTS)
                .map_err(to_js_error)?;
        }

        // Peek at the discriminant before consuming `cmd`.
        let is_read = matches!(cmd, DatalogCommand::Query(_) | DatalogCommand::Rule(_));

        if is_read {
            let _running = self.inner.run();
            let executor = {
                let inner = self.inner.borrow();
                DatalogExecutor::new_with_rules_and_functions(
                    inner.fact_storage.clone(),
                    inner.rules.clone(),
                    inner.functions.clone(),
                )
            };
            let result = executor.execute(cmd).map_err(to_js_error)?;
            return Ok(query_result_to_json(result));
        }

        self.inner.refuse_failed_flush()?;
        match cmd {
            DatalogCommand::Update(_) => Err(to_js_error(err_coded!(ErrorCode::Api028))),
            DatalogCommand::Transact(tx) => {
                let facts =
                    crate::db::Minigraf::materialize_transaction(&tx).map_err(to_js_error)?;
                self.apply_write(facts, false).await
            }
            DatalogCommand::Retract(tx) => {
                let facts =
                    crate::db::Minigraf::materialize_retraction(&tx).map_err(to_js_error)?;
                self.apply_write(facts, true).await
            }
            // Handled above; unreachable but required for exhaustiveness.
            DatalogCommand::Query(_) | DatalogCommand::Rule(_) => unreachable!(),
        }
    }

    /// Open a cursor over a `(query ...)` and return its rows in batches.
    ///
    /// The answer is fixed when the cursor opens: later writes do not change
    /// it. Synchronous, since reading never touches IndexedDB.
    ///
    /// Throws `[API-012]` for a `transact`, `retract` or `rule`, and
    /// `[API-010]` for a query with `$slot` bind slots.
    #[wasm_bindgen(js_name = query)]
    pub fn query(&self, datalog: &str) -> Result<BrowserCursor, JsValue> {
        self.inner.admit()?;
        refuse_in_tx(&self.inner)?;
        let cursor = {
            let _running = self.inner.run();
            self.query_inner(datalog).map_err(to_js_error)?
        };
        Ok(BrowserCursor::new(&self.inner, cursor))
    }

    /// Parse and validate a `(query ...)` once, for running many times with
    /// different bind values in its `$name` slots.
    ///
    /// Synchronous. Throws `[API-005]`/`[API-006]`/`[API-007]` for a
    /// `transact`, `retract` or `rule`, and `[API-023]` for a slot in an
    /// attribute position.
    ///
    /// ```js
    /// const pq = db.prepare('(query [:find ?name :where [?e :age $age] [?e :name ?name]])');
    /// const thirty = JSON.parse(pq.execute({ age: 30 })).results;
    /// const forty = JSON.parse(pq.execute({ age: 40n })).results;
    /// ```
    #[wasm_bindgen(js_name = prepare)]
    pub fn prepare(&self, datalog: &str) -> Result<BrowserPreparedQuery, JsValue> {
        self.inner.admit()?;
        refuse_in_tx(&self.inner)?;
        let query = self.prepare_inner(datalog).map_err(to_js_error)?;
        Ok(BrowserPreparedQuery {
            epoch: self.inner.epoch.get(),
            history: self.inner.history.get(),
            db: self.inner.clone(),
            query,
        })
    }

    /// Flush all dirty pages to IndexedDB.
    ///
    /// Waits for every IndexedDB write applied before this call, even if this
    /// checkpoint has no pages to flush. It does not wait for later writes.
    /// If this call's flush fails, it returns
    /// `[STG-048]`. If an earlier flush failed, it returns `[STG-046]`.
    /// Close and reopen to recover. With no earlier work or dirty pages it
    /// resolves immediately. In memory and OPFS every commit is already stored.
    pub async fn checkpoint(&self) -> Result<(), JsValue> {
        self.inner.admit()?;
        refuse_in_tx(&self.inner)?;
        self.inner.refuse_failed_flush()?;
        let work = {
            let mut inner = self.inner.borrow_mut();
            FlushWork(
                inner
                    .pfs
                    .save()
                    .map_err(to_js_error)
                    .and_then(|()| take_commit_flush(&mut inner)),
            )
        };
        wasm_bindgen_futures::JsFuture::from(self.inner.flush(work)).await?;
        Ok(())
    }

    /// Serialise the current database to a portable `.graph` blob.
    ///
    /// The blob is byte-for-bit compatible with native `.graph` files opened by
    /// `Minigraf::open()`. Pages are always in ascending `page_id` order. Free
    /// pages are written as zeros. On a failed IndexedDB handle this includes
    /// rejected work already applied in memory; it does not acknowledge durability.
    ///
    /// Call `checkpoint()` on native before importing a file here to ensure
    /// no WAL entries are missing from the main file.
    #[wasm_bindgen(js_name = exportGraph)]
    pub fn export_graph(&self) -> Result<js_sys::Uint8Array, JsValue> {
        self.inner.admit()?;
        let inner = self.inner.borrow();
        if self.inner.opfs.is_some() {
            return export_image(&inner.pfs);
        }
        // Free pages hold no bytes (#440), so the trailing ones may be absent:
        // the file is as long as the meta says.
        let page_count = inner
            .pfs
            .with_backend(|b| b.page_count())
            .map_err(to_js_error)?
            .max(inner.pfs.committed_page_count());
        let capacity = usize::try_from(page_count)
            .ok()
            .and_then(|n| n.checked_mul(crate::storage::PAGE_SIZE))
            .ok_or_else(|| JsValue::from_str("database is too large to export"))?;

        let mut blob = Vec::with_capacity(capacity);
        for id in 0..page_count {
            let page = inner
                .pfs
                .with_backend(|b| match b.buffer() {
                    Some(buffer) => buffer.export_page(id),
                    None => b.read_page(id),
                })
                .map_err(to_js_error)?;
            blob.extend_from_slice(&page);
        }
        Ok(js_sys::Uint8Array::from(blob.as_slice()))
    }

    /// Replace the current database with a `.graph` blob.
    ///
    /// The blob must be a checkpointed native `.graph` file (no pending WAL sidecar).
    /// All existing data is overwritten. After import, the new data is immediately
    /// queryable and all dirty pages are flushed to IndexedDB.
    /// An IndexedDB flush failure is `[STG-048]`: memory retains the imported
    /// graph, while IndexedDB retains the previous graph. Later durable work
    /// is `[STG-046]` until close and reopen, including imports (no live swap).
    ///
    /// Once the import replaces the database, earlier prepared queries throw
    /// `[API-018]` even if the IndexedDB flush then fails. In memory and
    /// IndexedDB modes, open cursors keep returning their rows and only
    /// `snapshotVersion()` throws `[API-018]`. In OPFS mode, earlier cursors
    /// throw `[API-018]` too. A refused import leaves them all as they were.
    #[wasm_bindgen(js_name = importGraph)]
    pub async fn import_graph(&self, data: js_sys::Uint8Array) -> Result<(), JsValue> {
        self.inner.admit()?;
        refuse_in_tx(&self.inner)?;
        self.inner.refuse_failed_flush()?;
        if self.inner.opfs.is_some() {
            return self.import_opfs(data).await;
        }
        let bytes = data.to_vec();
        if !bytes.len().is_multiple_of(crate::storage::PAGE_SIZE) {
            return Err(JsValue::from_str(
                "import data length is not a multiple of PAGE_SIZE",
            ));
        }

        let mut pages = std::collections::HashMap::new();
        for (i, chunk) in bytes.chunks(crate::storage::PAGE_SIZE).enumerate() {
            pages.insert(i as u64, chunk.to_vec());
        }

        // ── Sync section ──────────────────────────────────────────────────────────
        let work = {
            let mut inner = self.inner.borrow_mut();
            let buffer = BrowserBackend::Buffer(BrowserBufferBackend::load_pages_all_dirty(pages));
            let new_pfs = PersistentFactStorage::new(buffer, 0).map_err(to_js_error)?;
            let new_ids: std::collections::HashSet<u64> =
                new_pfs.with_backend(|b| buffer_page_ids(b).collect());
            let stale: Vec<u64> = inner.pfs.with_backend(|b| {
                buffer_page_ids(b)
                    .filter(|id| !new_ids.contains(id))
                    .collect()
            });
            // Make the imported data visible in memory before flushing it.
            // Record a flush failure on Db, not on the replacement storage.
            inner.fact_storage = new_pfs.storage().clone();
            inner.pfs = new_pfs;
            inner.withheld.clear();
            self.inner.history.set(self.inner.history.get() + 1);
            FlushWork((|| {
                let free = inner.pfs.free_page_ids().map_err(to_js_error)?;
                let mut flush = take_flush(&mut inner.pfs, free)?;
                flush.deletes.extend(stale);
                flush.deletes.sort_unstable();
                flush.deletes.dedup();
                Ok(flush)
            })())
        };
        wasm_bindgen_futures::JsFuture::from(self.inner.flush(work)).await?;
        Ok(())
    }

    /// Begin a write transaction (#824): its `execute` stages writes and
    /// reads them back, `commit()` applies them as one transaction and
    /// stores it, and `rollback()` discards them.
    ///
    /// Synchronous. Takes no options. While it is open, every other call on
    /// this database that reads or writes (`execute`, `query`, `prepare`,
    /// `checkpoint`, `importGraph`, another `beginWrite`, and a prepared
    /// query's `execute`/`query`) throws or rejects with `[INT-001]`, so
    /// other asynchronous code cannot mistake the database for the
    /// transaction. A cursor opened before keeps returning its rows. Always
    /// end it, in a `finally` if need be:
    ///
    /// ```js
    /// const tx = db.beginWrite();
    /// try {
    ///   tx.execute('(transact [[:alice :balance 90] [:bob :balance 110]])');
    ///   const rows = JSON.parse(tx.execute('(query [:find ?b :where [:alice :balance ?b]])'));
    ///   if (rows.results[0][0] < 0) tx.rollback(); else await tx.commit();
    /// } finally {
    ///   tx.rollback(); // does nothing once committed
    /// }
    /// ```
    #[wasm_bindgen(js_name = beginWrite)]
    pub fn begin_write(&self) -> Result<BrowserWriteTransaction, JsValue> {
        self.inner.admit()?;
        // Before the mutable borrow: a user function of a transaction's query
        // calling this gets INT-001, not a borrow panic.
        refuse_in_tx(&self.inner)?;
        let mut inner = self.inner.borrow_mut();
        inner.tx_open = true;
        let staged = crate::db::Staged::new(inner.fact_storage.current_tx_count());
        Ok(BrowserWriteTransaction {
            db: self.inner.clone(),
            staged: RefCell::new(Some(staged)),
        })
    }
}

impl BrowserDb {
    /// OPFS mode's `importGraph` (#441): old or new database, never a mix,
    /// whenever it is interrupted.
    ///
    /// The image is checked whole in memory first (meta, length, `verify()`;
    /// a v7 file is migrated). It is then written to the staging file
    /// `<name>.graph-import`, with zeros in its meta slots, and flushed. The
    /// publication point is the staging file's meta page: written and
    /// flushed, it makes the new database recoverable, since every open
    /// copies a staged image newer than the database file into it. The image
    /// is stamped with an odd generation above every meta of the old file,
    /// so a copy that finished is never redone over later commits. Then the image
    /// is copied into the database file (meta last), the storage reopened on
    /// it, and the staging file removed; a failed removal is left to the
    /// next open.
    async fn import_opfs(&self, data: js_sys::Uint8Array) -> Result<(), JsValue> {
        let db = &self.inner;
        let Some(opfs) = db.opfs.as_ref() else {
            return Err(JsValue::from_str("not an OPFS database"));
        };
        let len = data.length();
        if !(len as usize).is_multiple_of(crate::storage::PAGE_SIZE) {
            return Err(JsValue::from_str(
                &crate::MinigrafError::invalid_argument(format!(
                    "importGraph: {len} bytes is not a whole number of {}-byte pages",
                    crate::storage::PAGE_SIZE
                ))
                .to_string(),
            ));
        }
        db.importing.set(true);
        let _importing = Importing(db);

        let image = image_of(data.to_vec()).map_err(to_js_error)?;
        let staging = format!("{}{}", opfs.file_name, opfs::STAGING_SUFFIX);
        let newest = opfs
            .file
            .newest_generation()
            .map_err(to_js_error)?
            .unwrap_or(0)
            .max(db.borrow().pfs.generation());
        // Odd, so the meta page is page 0 and the file starts with the
        // magic, as a native file does after its first commit.
        let generation = newest
            .checked_add(1)
            .map(|g| g.max(image.generation()))
            .and_then(|g| g.checked_add(1 - g % 2))
            .ok_or_else(|| to_js_error(err_coded!(ErrorCode::Int048, "generation overflow")))?;
        let stage = opfs::open_file(&opfs.dir, &staging, true)
            .await
            .map_err(to_js_error)?
            .ok_or_else(|| {
                to_js_error(opfs::storage_error(
                    format!("open {staging}"),
                    "NotFoundError",
                ))
            })?;

        // Before the publication point: on failure the old database stays.
        let meta_page = match stage_image(&image, &stage, generation) {
            Ok(m) => m,
            Err(e) => {
                stage.close();
                drop(stage);
                opfs::remove_quietly(&opfs.dir, &staging).await;
                return Err(to_js_error(e));
            }
        };
        drop(image);

        // The publication step, with no await in it: nothing else runs
        // until the database is the new one or closed.
        let published = publish_image(&stage, &opfs.file, &meta_page).and_then(|()| {
            PersistentFactStorage::open_wal_less(
                BrowserBackend::Opfs(OpfsBackend::new(opfs.file.clone())),
                OPFS_PAGE_CACHE,
            )
        });
        let swapped = published.map_err(to_js_error).and_then(|pfs| {
            let mut inner = db
                .try_borrow_mut()
                .map_err(|_| busy("the database is in use"))?;
            inner.fact_storage = pfs.storage().clone();
            let mut old = std::mem::replace(&mut inner.pfs, pfs);
            old.discard();
            inner.withheld.clear();
            db.epoch.set(db.epoch.get() + 1);
            Ok(())
        });
        stage.close();
        drop(stage);
        if let Err(e) = swapped {
            // Old or new, the file holds one of them whole; this handle no
            // longer knows which. Reopening tells.
            db.importing.set(false);
            let _ = db.close();
            return Err(e);
        }
        // Cleanup: a failure here leaves a consumed staging file, which the
        // next open removes.
        opfs::remove_quietly(&opfs.dir, &staging).await;
        Ok(())
    }

    fn prepare_inner(&self, datalog: &str) -> anyhow::Result<PreparedQuery> {
        use crate::error::{ErrorCode, bail_coded};

        let query = match parse_datalog_command(datalog)? {
            DatalogCommand::Query(q) => q,
            DatalogCommand::Update(_) => bail_coded!(ErrorCode::Api028),
            DatalogCommand::Transact(_) => bail_coded!(ErrorCode::Api005),
            DatalogCommand::Retract(_) => bail_coded!(ErrorCode::Api006),
            DatalogCommand::Rule(_) => bail_coded!(ErrorCode::Api007),
        };
        crate::overrides::check_overrides(&query, crate::Overridable::DEFAULTS)?;
        let inner = self.inner.borrow();
        // The limits `query` runs with (`DatalogExecutor`'s defaults).
        crate::query::datalog::prepared::prepare_query(
            query,
            inner.fact_storage.clone(),
            inner.rules.clone(),
            inner.functions.clone(),
            crate::query::engine::Limits::default(),
            std::sync::Arc::default(),
        )
    }

    fn query_inner(&self, datalog: &str) -> anyhow::Result<crate::Cursor> {
        use crate::error::{ErrorCode, bail_coded};

        let cmd = parse_datalog_command(datalog)?;
        match &cmd {
            DatalogCommand::Query(q) => {
                crate::overrides::check_overrides(q, crate::Overridable::DEFAULTS)?;
                crate::query::datalog::prepared::reject_unbound_slots(q)?
            }
            DatalogCommand::Update(_) => bail_coded!(ErrorCode::Api012, "update"),
            DatalogCommand::Transact(_) => bail_coded!(ErrorCode::Api012, "transact"),
            DatalogCommand::Retract(_) => bail_coded!(ErrorCode::Api012, "retract"),
            DatalogCommand::Rule(_) => bail_coded!(ErrorCode::Api012, "rule"),
        }
        let (executor, snapshot) = {
            let inner = self.inner.borrow();
            let snapshot = inner.fact_storage.snapshot()?;
            let mut executor = DatalogExecutor::new_with_rules_and_functions(
                inner.fact_storage.clone(),
                inner.rules.clone(),
                inner.functions.clone(),
            );
            executor.set_snapshot(snapshot.clone());
            (executor, snapshot)
        };
        // Opening a rule query can run a user function that calls beginWrite().
        crate::Cursor::open(executor.open(cmd)?, snapshot)
    }

    /// Apply a batch of pre-materialized facts to the in-memory store and
    /// flush dirty pages to IndexedDB (if present).
    ///
    /// The `RefCell` borrow is fully released before the `.await` so that no
    /// borrow is held across the async boundary.
    async fn apply_write(
        &self,
        facts: Vec<crate::graph::types::Fact>,
        is_retract: bool,
    ) -> Result<String, JsValue> {
        use crate::db::VALID_FROM_USE_TX_TIME;
        use crate::graph::types::tx_id_now;

        // ── Sync section: hold borrow, do ALL sync work, collect owned data ──
        let (flush, result_json) = {
            let mut inner = self.inner.borrow_mut();

            // Before allocating: a rejected transaction takes no tx_count
            // (#435, #436).
            let tx_id = tx_id_now();
            crate::graph::storage::check_valid_windows(&facts, tx_id).map_err(to_js_error)?;
            crate::graph::storage::check_one_window_per_triple(&facts).map_err(to_js_error)?;
            let tx_count = inner
                .fact_storage
                .allocate_tx_count()
                .map_err(to_js_error)?;

            let stamped: Vec<crate::graph::types::Fact> = facts
                .into_iter()
                .map(|mut f| {
                    f.tx_id = tx_id;
                    f.tx_count = tx_count;
                    if f.asserted && f.valid_from == VALID_FROM_USE_TX_TIME {
                        f.valid_from = tx_id.cast_signed();
                    }
                    f
                })
                .collect();

            let flush = commit_stamped(&mut inner, stamped);

            let json = if is_retract {
                format!(r#"{{"retracted":{}}}"#, tx_id)
            } else {
                format!(r#"{{"transacted":{}}}"#, tx_id)
            };

            (flush, json)
        };
        // ── Borrow dropped here ───────────────────────────────────────────────

        // ── Async section: flush to IDB (no RefCell borrow held) ─────────────
        wasm_bindgen_futures::JsFuture::from(self.inner.flush(flush)).await?;

        Ok(result_json)
    }
}

/// Apply stamped facts as one transaction and save: what an `execute` write
/// and a transaction's commit share. Returns what to send to IndexedDB.
fn commit_stamped(
    inner: &mut BrowserDbInner,
    stamped: Vec<crate::graph::types::Fact>,
) -> FlushWork {
    FlushWork((|| {
        // One batch, so no query sees part of the transaction (#554).
        inner
            .fact_storage
            .load_facts(stamped)
            .map_err(to_js_error)?;

        inner.pfs.mark_dirty();
        inner.pfs.save().map_err(to_js_error)?;

        // Collect dirty pages as owned Vec<(u64, Vec<u8>)> — no borrows
        // escape — and drop the pages this commit freed (#440).
        take_commit_flush(inner)
    })())
}

// ── BrowserWriteTransaction ─────────────────────────────────────────────────

/// A write transaction from `BrowserDb.beginWrite()` (#824).
///
/// `execute` is synchronous: a `transact`/`retract`/`update` is staged and returns
/// `{"ok":true}`; a `query` reads the committed facts plus the staged ones
/// and returns `BrowserDb.execute`'s JSON; a `rule` is registered at once,
/// and stays after a rollback. A statement that fails stages nothing and
/// leaves the transaction open.
///
/// `commit()` returns a `Promise`: the staged facts are applied as one
/// transaction (one `tx_count`) when it is called, and the promise resolves
/// once they are stored in IndexedDB. `commitWithVersion()` does the same and
/// resolves to that `tx_count`. `rollback()`, or freeing the object while
/// open, discards the staged facts. After any of these, the transaction is
/// finished: `execute`, `executeWith`, `incomingRefs`, `commit` and
/// `commitWithVersion` fail with `[API-018]`, and `rollback` does nothing. Calls back into this transaction from a user function of its
/// own statement fail with `[INT-001]` before checking whether the transaction
/// has finished or validating arguments.
///
/// `incomingRefs(target, maxLinks, maxRecords)` returns a plain object, not a
/// promise. Check its `status` to tell whether it contains the complete list or
/// a limit was reached. It never returns a partial list. It reads earlier
/// statements without staging writes, taking a `tx_count`, or starting a flush,
/// even after a failed IndexedDB flush.
#[wasm_bindgen]
pub struct BrowserWriteTransaction {
    db: Rc<Db>,
    /// `None` once finished.
    staged: RefCell<Option<crate::db::Staged>>,
}

#[wasm_bindgen(typescript_custom_section)]
const INCOMING_REFS_TYPES: &str = r#"
/** Complete scalar Ref links, or exhaustion without a partial list. */
export type IncomingRefs =
    | { status: 'complete'; links: Array<{ source: string; attribute: string }>; recordsExamined: number }
    | { status: 'exhausted'; budget: 'links' | 'records'; recordsExamined: number };
"#;

#[wasm_bindgen]
impl BrowserWriteTransaction {
    /// Run one Datalog command inside the transaction; see the type's docs.
    pub fn execute(&self, datalog: &str) -> Result<String, JsValue> {
        let mut slot = self.borrow_staged()?;
        self.db.admit()?;
        let Some(staged) = slot.as_mut() else {
            return Err(finished());
        };
        let _running = self.db.run();
        tx_execute(&self.db, staged, datalog)
            .map(query_result_to_json)
            .map_err(to_js_error)
    }

    /// Run a query or bounded update with the same bind values as prepared
    /// queries. Returns JSON as `execute` does. Updates remain staged until
    /// commit; a rejected statement leaves earlier staging intact.
    /// Reentry is `[INT-001]`, then finished/closed is `[API-018]`, before
    /// bindings are read. Other commands are `[API-029]`.
    #[wasm_bindgen(js_name = executeWith)]
    pub fn execute_with(
        &self,
        datalog: &str,
        #[wasm_bindgen(unchecked_optional_param_type = "object | null")] bindings: JsValue,
    ) -> Result<String, JsValue> {
        let mut slot = self.borrow_staged()?;
        self.db.admit()?;
        let staged = slot.as_mut().ok_or_else(finished)?;
        let _running = self.db.run();
        let bindings = binds::read_bindings(&bindings)?;
        tx_execute_command(&self.db, staged, datalog, Some(&as_slice(&bindings)))
            .map(query_result_to_json)
            .map_err(to_js_error)
    }

    /// Find every live scalar Ref to a UUID in the current write view, ignoring
    /// valid time. Keywords, UUID-looking strings and refs inside sets are excluded.
    /// Sources are canonical lowercase UUID strings; link order is unspecified.
    ///
    /// Both budgets must be finite integer JS numbers in `0..=4294967295`;
    /// zero (including `-0`) is a real limit, with no unlimited sentinel.
    /// Invalid budgets or UUIDs throw `[API-017]`. Reentry from this transaction's
    /// user function throws `[INT-001]` first, then finished/closed `[API-018]`,
    /// before argument validation. Exhaustion and errors leave staging intact.
    /// Require `status === 'complete'` before deleting; otherwise retry with
    /// larger budgets or abandon the delete. This read starts no persistence work.
    #[wasm_bindgen(js_name = incomingRefs, unchecked_return_type = "IncomingRefs")]
    pub fn incoming_refs(
        &self,
        #[wasm_bindgen(unchecked_param_type = "string")] target: JsValue,
        #[wasm_bindgen(js_name = maxLinks, unchecked_param_type = "number")] max_links: JsValue,
        #[wasm_bindgen(js_name = maxRecords, unchecked_param_type = "number")] max_records: JsValue,
    ) -> Result<JsValue, JsValue> {
        let slot = self.borrow_staged()?;
        self.db.admit()?;
        let staged = slot.as_ref().ok_or_else(finished)?;
        let target = target
            .as_string()
            .and_then(|text| uuid::Uuid::parse_str(&text).ok())
            .ok_or_else(|| {
                to_js_error(
                    crate::MinigrafError::invalid_argument("target must be a UUID string").into(),
                )
            })?;
        let limits = crate::IncomingRefLimits::new(
            incoming_budget(&max_links)?,
            incoming_budget(&max_records)?,
        );
        let snapshot = self
            .db
            .borrow()
            .fact_storage
            .snapshot()
            .map_err(to_js_error)?;
        let outcome =
            crate::db::incoming_refs(&snapshot, staged, target, limits).map_err(to_js_error)?;
        incoming_object(outcome)
    }

    /// Apply the staged facts as one transaction and store it. The promise
    /// resolves after the IndexedDB flush, and rejects as a failed flush of
    /// `BrowserDb.execute` does; in OPFS mode the commit is stored before
    /// this returns. The transaction is finished either way: a
    /// commit that is refused (for example `[API-019]`, a valid time that
    /// ended before the commit time) discards the staged facts.
    ///
    /// After an IndexedDB flush fails, even an empty commit rejects with
    /// `[STG-046]`, discards staging and finishes without changing the database.
    /// The failed flush itself is `[STG-048]` (preparation errors keep their
    /// engine code); already applied facts stay readable until close/reopen.
    ///
    /// If `close()` runs before an IndexedDB flush starts, the flush is not
    /// started and the promise rejects with `[API-018]`.
    pub fn commit(&self) -> js_sys::Promise {
        match self.commit_applied() {
            Ok((flushed, _)) => flushed,
            Err(e) => js_sys::Promise::reject(&e),
        }
    }

    /// `commit()`, whose promise resolves to the transaction number recorded
    /// on the committed facts, or to `undefined` when there were none. Compare
    /// it with a cursor's `snapshotVersion()` on the same open database.
    /// Discard it when you call `importGraph()`, even if that rejects or this
    /// promise is still pending: the number says nothing about an imported
    /// history.
    ///
    /// A rejection carries no number, even if reads already show the facts.
    #[wasm_bindgen(
        js_name = commitWithVersion,
        unchecked_return_type = "Promise<bigint | undefined>"
    )]
    pub fn commit_with_version(&self) -> js_sys::Promise {
        match self.commit_applied() {
            Ok((flushed, version)) => wasm_bindgen_futures::future_to_promise(async move {
                wasm_bindgen_futures::JsFuture::from(flushed).await?;
                Ok(version.into())
            }),
            Err(e) => js_sys::Promise::reject(&e),
        }
    }

    /// Discard the staged facts and finish the transaction. Does nothing on a
    /// finished one. Throws `[INT-001]` on reentry from its own user function.
    pub fn rollback(&self) -> Result<(), JsValue> {
        if self.borrow_staged()?.take().is_some() {
            self.db.borrow_mut().tx_open = false;
        }
        Ok(())
    }
}

impl BrowserWriteTransaction {
    /// Finish the transaction, apply its facts and queue their flush, all
    /// before returning. Gives the flush and the facts' `tx_count`.
    fn commit_applied(&self) -> Result<(js_sys::Promise, Option<u64>), JsValue> {
        let mut slot = self.borrow_staged()?;
        self.db.admit()?;
        let staged = slot.take().ok_or_else(finished)?;
        let (work, version) = {
            let mut inner = self.db.borrow_mut();
            inner.tx_open = false;
            self.db.refuse_failed_flush()?;
            tx_commit(&mut inner, staged)?
        };
        Ok((self.db.flush(work), version))
    }

    /// Shared receivers let reentry reach this guard through the JS glue.
    fn borrow_staged(&self) -> Result<std::cell::RefMut<'_, Option<crate::db::Staged>>, JsValue> {
        self.staged
            .try_borrow_mut()
            .map_err(|_| to_js_error(err_coded!(ErrorCode::Int001)))
    }
}

impl Drop for BrowserWriteTransaction {
    fn drop(&mut self) {
        if self.staged.get_mut().take().is_some()
            && let Ok(mut inner) = self.db.try_borrow_mut()
        {
            inner.tx_open = false;
        }
    }
}

/// No JS coercion: the numeric cap must fit wasm32 usize exactly.
fn incoming_budget(value: &JsValue) -> Result<usize, JsValue> {
    if let Some(n) = value.as_f64()
        && n.is_finite()
        && n.fract() == 0.0
        && (0.0..=f64::from(u32::MAX)).contains(&n)
    {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        return Ok(n as usize);
    }
    Err(to_js_error(
        crate::MinigrafError::invalid_argument(
            "incoming-reference budgets must be integer numbers in 0..=4294967295",
        )
        .into(),
    ))
}

fn incoming_object(outcome: crate::IncomingRefs) -> Result<JsValue, JsValue> {
    use crate::{IncomingRefBudget, IncomingRefs};
    let out = js_sys::Object::new();
    let records = match outcome {
        IncomingRefs::Complete {
            links,
            records_examined,
        } => {
            js_sys::Reflect::set(&out, &"status".into(), &"complete".into())?;
            let array = js_sys::Array::new();
            for link in links {
                let item = js_sys::Object::new();
                js_sys::Reflect::set(&item, &"source".into(), &link.source.to_string().into())?;
                js_sys::Reflect::set(&item, &"attribute".into(), &link.attribute.into())?;
                array.push(&item);
            }
            js_sys::Reflect::set(&out, &"links".into(), &array)?;
            records_examined
        }
        IncomingRefs::Exhausted {
            budget,
            records_examined,
        } => {
            js_sys::Reflect::set(&out, &"status".into(), &"exhausted".into())?;
            let budget = match budget {
                IncomingRefBudget::Links => "links",
                IncomingRefBudget::Records => "records",
            };
            js_sys::Reflect::set(&out, &"budget".into(), &budget.into())?;
            records_examined
        }
    };
    js_sys::Reflect::set(
        &out,
        &"recordsExamined".into(),
        &JsValue::from_f64(records as f64),
    )?;
    Ok(out.into())
}

/// `[API-018]`: a call on a finished transaction.
fn finished() -> JsValue {
    JsValue::from_str(&crate::MinigrafError::closed("write transaction").to_string())
}

/// A transaction's `execute`, as the native transaction's on an in-memory
/// database: stage a write, read the staged state, or register a rule.
fn tx_execute(
    db: &Db,
    staged: &mut crate::db::Staged,
    datalog: &str,
) -> anyhow::Result<QueryResult> {
    use crate::query::datalog::parser::statement;

    if let Some(kind) = statement::kind_of(datalog) {
        let chunk = statement::tx_chunk_facts(statement::DEFAULT_TX_CHUNK_FACTS);
        let statement = statement::read_statement(datalog, kind, staged.next_tx_id(), chunk)?;
        let facts = statement.facts()?;
        crate::graph::storage::check_one_window_per_triple(&facts)?;
        staged.stage(facts);
        return Ok(QueryResult::Ok);
    }
    tx_execute_command(db, staged, datalog, None)
}

fn tx_execute_command(
    db: &Db,
    staged: &mut crate::db::Staged,
    datalog: &str,
    bindings: Option<&[(&str, BindValue)]>,
) -> anyhow::Result<QueryResult> {
    use crate::error::bail_coded;
    use crate::query::datalog::prepared::{substitute, validate_no_attribute_slots};

    let cmd = parse_datalog_command(datalog)?;
    if bindings.is_some() && !matches!(cmd, DatalogCommand::Query(_) | DatalogCommand::Update(_)) {
        bail_coded!(ErrorCode::Api029);
    }
    let inner = db.borrow();
    let mut executor = DatalogExecutor::new_with_rules_and_functions(
        inner.fact_storage.clone(),
        inner.rules.clone(),
        inner.functions.clone(),
    );
    match cmd {
        DatalogCommand::Update(update) => {
            let facts = crate::db::update::prepare_delta(
                executor,
                *update,
                bindings,
                crate::Overridable::DEFAULTS,
                |work| {
                    Ok(inner
                        .fact_storage
                        .snapshot()?
                        .with_staged(staged.read_view(Some(work))?))
                },
            )?;
            crate::graph::storage::check_valid_windows(&facts, staged.next_tx_id())?;
            crate::graph::storage::check_one_window_per_triple(&facts)?;
            if !facts.is_empty() {
                staged.stage(facts);
            }
            Ok(QueryResult::Ok)
        }
        DatalogCommand::Transact(_) | DatalogCommand::Retract(_) => bail_coded!(ErrorCode::Api002),
        DatalogCommand::Query(mut query) => {
            crate::overrides::check_overrides(&query, crate::Overridable::DEFAULTS)?;
            if let Some(bindings) = bindings {
                validate_no_attribute_slots(&query)?;
                let bindings = bindings
                    .iter()
                    .map(|(name, value)| (*name, value))
                    .collect();
                query = substitute(&query, &bindings)?;
            } else {
                crate::query::datalog::prepared::reject_unbound_slots(&query)?;
            }
            let snapshot = inner.fact_storage.snapshot()?;
            executor.set_snapshot(snapshot.with_staged(staged.read_view(None)?));
            executor.execute(DatalogCommand::Query(query))
        }
        DatalogCommand::Rule(_) => executor.execute(cmd),
    }
}

/// Validate staged facts before applying them, and return their `tx_count`.
/// With no facts, return empty flush work so the caller can still wait for
/// earlier IndexedDB writes.
fn tx_commit(
    inner: &mut BrowserDbInner,
    mut staged: crate::db::Staged,
) -> Result<(FlushWork, Option<u64>), JsValue> {
    let facts = staged.take_facts();
    if facts.is_empty() {
        return Ok((FlushWork(Ok(Flush::default())), None));
    }
    let (facts, tx_id) = crate::db::Staged::checked_for_commit(facts).map_err(to_js_error)?;
    let tx_count = inner
        .fact_storage
        .allocate_tx_count()
        .map_err(to_js_error)?;
    let stamped = crate::db::Staged::stamp(facts, tx_id, tx_count);
    Ok((commit_stamped(inner, stamped), Some(tx_count)))
}

// ── BrowserCursor ───────────────────────────────────────────────────────────

/// A cursor from `BrowserDb.query()`: the rows of one query answer, in batches.
///
/// ```js
/// const cursor = db.query("(query [:find ?n :where [?e :name ?n]])");
/// try {
///   let batch;
///   while ((batch = cursor.nextBatch(1000)) !== undefined) {
///     for (const row of JSON.parse(batch)) console.log(row);
///   }
/// } finally {
///   cursor.close();
/// }
/// ```
#[wasm_bindgen]
pub struct BrowserCursor {
    vars: Vec<String>,
    /// `None` after `close()`.
    cursor: Option<crate::Cursor>,
    db: Rc<Db>,
    /// The database's epoch when it opened (#441).
    epoch: u64,
    /// The history it reads, which an import can replace in the database.
    history: u64,
}

impl BrowserCursor {
    fn new(db: &Rc<Db>, cursor: crate::Cursor) -> BrowserCursor {
        BrowserCursor {
            vars: cursor.vars().to_vec(),
            cursor: Some(cursor),
            db: db.clone(),
            epoch: db.epoch.get(),
            history: db.history.get(),
        }
    }
}

#[wasm_bindgen]
impl BrowserCursor {
    /// The query's `:find` variables, in column order. `[API-018]` once its
    /// database is closed.
    pub fn vars(&self) -> Result<Vec<String>, JsValue> {
        self.db.admit_from(self.epoch, "cursor")?;
        Ok(self.vars.clone())
    }

    /// The next batch of at most `maxRows` rows (`0` counts as 1), as a JSON
    /// array of rows encoded like `execute()`'s `results`, or `undefined` at
    /// the end. A batch is never empty. After `close()` it returns
    /// `undefined`. `[API-018]` once its database is closed, or in OPFS
    /// mode replaced by an import.
    #[wasm_bindgen(js_name = nextBatch)]
    pub fn next_batch(&mut self, max_rows: u32) -> Result<Option<String>, JsValue> {
        self.db.admit_from(self.epoch, "cursor")?;
        let Some(cursor) = self.cursor.as_mut() else {
            return Ok(None);
        };
        let _running = self.db.run();
        let batch = cursor
            .next_batch(max_rows as usize)
            .map_err(|e| JsValue::from_str(&e.to_string()))?;
        Ok(batch.map(|b| rows_to_json(b.rows())))
    }

    /// The newest transaction number recorded in the history this cursor
    /// reads, or `0n` for an empty history. Filters, later commits and the
    /// rows read so far do not change it. It is at least the number from a
    /// `commitWithVersion()` on the same open database exactly when the
    /// history includes that commit, unless an `importGraph()` came between.
    ///
    /// `[API-018]` after `close()`, once its database is closed, or once an
    /// import has replaced the history it reads. A failed lookup throws
    /// without moving the cursor.
    #[wasm_bindgen(js_name = snapshotVersion)]
    pub fn snapshot_version(&self) -> Result<u64, JsValue> {
        let cursor = self.cursor.as_ref().ok_or_else(|| closed_error("cursor"))?;
        self.db.admit_history(self.epoch, self.history, "cursor")?;
        cursor
            .snapshot_version()
            .map_err(|e| JsValue::from_str(&e.to_string()))
    }

    /// Release the cursor's rows. Later `nextBatch()` calls return
    /// `undefined`, and `snapshotVersion()` throws `[API-018]`.
    pub fn close(&mut self) {
        self.cursor = None;
    }
}

// ── BrowserPreparedQuery ────────────────────────────────────────────────────

/// A query parsed once by `BrowserDb.prepare`, run with bind values.
///
/// Bindings are an object of slot name (without the `$`) to bind value: a
/// boolean, a `number` (an integer when `Number.isInteger`, else a float), a
/// `bigint`, a string, `null`, or a typed `{ type, value }` form for a float
/// with no fractional part, a keyword, a ref, an entity, a `txCount`, a
/// `timestamp` or `anyValidTime`. Names the query does not use are ignored.
///
/// It keeps its database open, and each run reads the database as it is then.
/// Once you close the database or `importGraph()` replaces it, every method
/// throws `[API-018]`, including on queries derived from this one. Call
/// `prepare()` again to read the imported data.
#[wasm_bindgen]
pub struct BrowserPreparedQuery {
    /// Keeps the database alive while the prepared query is.
    db: Rc<Db>,
    /// The database's epoch when it was prepared (#441).
    epoch: u64,
    /// The database's history when the query was prepared.
    history: u64,
    query: PreparedQuery,
}

#[wasm_bindgen]
impl BrowserPreparedQuery {
    /// Run the query with `bindings` and return its result as JSON, encoded
    /// like `BrowserDb.execute`'s. Throws a `TypeError` for a binding that is
    /// not a bind value, `[API-017]` for a typed value that does not fit its
    /// type, `[API-022]` for a missing slot and `[API-024]` for a bind value
    /// of the wrong kind.
    pub fn execute(&self, bindings: JsValue) -> Result<String, JsValue> {
        self.admit()?;
        refuse_in_tx(&self.db)?;
        let binds = binds::read_bindings(&bindings)?;
        let _running = self.db.run();
        self.query
            .execute(&as_slice(&binds))
            .map(query_result_to_json)
            .map_err(|e| JsValue::from_str(&e.to_string()))
    }

    /// Run the query with `bindings` and return a cursor over its rows. The
    /// answer is fixed when the cursor opens. Throws as `execute` does.
    pub fn query(&self, bindings: JsValue) -> Result<BrowserCursor, JsValue> {
        self.admit()?;
        refuse_in_tx(&self.db)?;
        let binds = binds::read_bindings(&bindings)?;
        let cursor = {
            let _running = self.db.run();
            self.query
                .query(&as_slice(&binds))
                .map_err(|e| JsValue::from_str(&e.to_string()))?
        };
        Ok(BrowserCursor::new(&self.db, cursor))
    }

    /// A new prepared query with `n` as its derived-facts limit; this one is
    /// unchanged (#872). An allowed `:max-derived-facts` or `:max-results` in
    /// the query still overrides it. `n` is a non-negative integer; at or
    /// above the platform's largest `usize` (2^32 − 1) it means no limit.
    /// Anything else throws `[API-017]`.
    #[wasm_bindgen(js_name = withMaxDerivedFacts)]
    pub fn with_max_derived_facts(&self, n: f64) -> Result<BrowserPreparedQuery, JsValue> {
        self.admit()?;
        let n = limit_arg("withMaxDerivedFacts", n)?;
        Ok(self.derive(|q| q.with_max_derived_facts(n)))
    }

    /// A new prepared query with `bytes` as its query memory limit; this one
    /// is unchanged (#872). `0` lets only queries that hold no state run.
    /// Takes its argument as `withMaxDerivedFacts` does.
    #[wasm_bindgen(js_name = withQueryMemoryLimit)]
    pub fn with_query_memory_limit(&self, bytes: f64) -> Result<BrowserPreparedQuery, JsValue> {
        self.admit()?;
        let bytes = limit_arg("withQueryMemoryLimit", bytes)?;
        Ok(self.derive(|q| q.with_query_memory_limit(bytes)))
    }

    /// A new prepared query with `n` as its rounds-per-stratum limit; this
    /// one is unchanged (#872). An allowed `:max-iterations` in the query
    /// still overrides it. Takes its argument as `withMaxDerivedFacts` does.
    #[wasm_bindgen(js_name = withMaxIterations)]
    pub fn with_max_iterations(&self, n: f64) -> Result<BrowserPreparedQuery, JsValue> {
        self.admit()?;
        let n = limit_arg("withMaxIterations", n)?;
        Ok(self.derive(|q| q.with_max_iterations(n)))
    }

    fn admit(&self) -> Result<(), JsValue> {
        self.db
            .admit_history(self.epoch, self.history, "prepared query")
    }

    fn derive(&self, set: impl FnOnce(PreparedQuery) -> PreparedQuery) -> BrowserPreparedQuery {
        BrowserPreparedQuery {
            db: self.db.clone(),
            epoch: self.epoch,
            history: self.history,
            query: set(self.query.clone()),
        }
    }
}

/// A setter's count: a non-negative integer, saturated at `usize::MAX` (no
/// limit); a negative, fractional or non-finite number is `API-017`.
fn limit_arg(what: &str, n: f64) -> Result<usize, JsValue> {
    if !n.is_finite() || n < 0.0 || n.fract() != 0.0 {
        return Err(JsValue::from_str(
            &crate::MinigrafError::invalid_argument(format!(
                "{what}: {n} is not a non-negative integer"
            ))
            .to_string(),
        ));
    }
    // Checked above: whole and non-negative, and `as` saturates at
    // `usize::MAX`, so a number at or above it is no limit.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(n as usize)
}

fn as_slice(binds: &[(String, BindValue)]) -> Vec<(&str, BindValue)> {
    binds
        .iter()
        .map(|(name, value)| (name.as_str(), value.clone()))
        .collect()
}

/// The bytes of every page the last `save()` dirtied, clearing the dirty set.
/// A page that cannot be read is an error, never a page silently left out of
/// the flush to IndexedDB.
fn take_dirty_pages(
    pfs: &mut PersistentFactStorage<BrowserBackend>,
) -> Result<Vec<(u64, Vec<u8>)>, JsValue> {
    let ids = pfs.with_backend_mut(BrowserBackend::take_dirty);
    pfs.with_backend(|b| {
        ids.into_iter()
            .map(|id| b.read_page(id).map(|d| (id, d)))
            .collect::<anyhow::Result<Vec<_>>>()
    })
    .map_err(to_js_error)
}

/// What one commit sends to IndexedDB, in one transaction: the pages it wrote
/// (its meta page among them) and the keys of the free pages it dropped.
#[derive(Default)]
struct Flush {
    puts: Vec<(u64, Vec<u8>)>,
    deletes: Vec<u64>,
}

impl Flush {
    fn is_empty(&self) -> bool {
        self.puts.is_empty() && self.deletes.is_empty()
    }
}

/// Memory was applied; any error here is a failed flush preparation, unlike
/// parse/validation errors before application. Preserve its engine code.
struct FlushWork(Result<Flush, JsValue>);

/// The flush of a commit: drop the bytes of the pages it freed and of those
/// withheld earlier, except the ids still in force, which a pinned generation
/// (an open cursor's) may read (#543); those stay withheld.
fn take_commit_flush(inner: &mut BrowserDbInner) -> Result<Flush, JsValue> {
    let listed = inner.pfs.take_released();
    if inner.pfs.with_backend(|b| b.buffer().is_none()) {
        // An OPFS file keeps its free pages, and is already written.
        return Ok(Flush {
            puts: Vec::new(),
            deletes: Vec::new(),
        });
    }
    let in_force = inner.pfs.storage().pages_in_force();
    let withheld = std::mem::take(&mut inner.withheld);
    let (free, withheld) = inner.pfs.with_backend(|b| {
        crate::storage::pins::split_released(listed, withheld, &in_force, |id| b.is_dirty(id))
    });
    inner.withheld = withheld;
    take_flush(&mut inner.pfs, free)
}

/// Drop the bytes of the free pages `free` (#440), then take the dirty pages.
/// No reader needs them: the caller leaves out pages a pinned generation may
/// read, and any other free page is written before it is read again.
fn take_flush(
    pfs: &mut PersistentFactStorage<BrowserBackend>,
    free: Vec<u64>,
) -> Result<Flush, JsValue> {
    let deletes = pfs.with_backend_mut(|b| b.release(free));
    let puts = take_dirty_pages(pfs)?;
    Ok(Flush { puts, deletes })
}

/// The ids of the pages a buffer holds; none for an OPFS file.
fn buffer_page_ids(b: &BrowserBackend) -> impl Iterator<Item = u64> + '_ {
    b.buffer()
        .into_iter()
        .flat_map(BrowserBufferBackend::page_ids)
}

/// OPFS mode's export: the committed state as a clean `.graph` file
/// (`write_image`), so a native open with no WAL accepts it even when the
/// file still holds pages of a commit interrupted before its meta (#441).
fn export_image(
    pfs: &PersistentFactStorage<BrowserBackend>,
) -> Result<js_sys::Uint8Array, JsValue> {
    let pages = usize::try_from(pfs.committed_page_count())
        .ok()
        .and_then(|n| n.checked_mul(crate::storage::PAGE_SIZE))
        .ok_or_else(|| JsValue::from_str("database is too large to export"))?;
    let mut blob = Vec::with_capacity(pages);
    pfs.write_image(pfs.generation(), OtherSlot::KeepOlder, |_, page| {
        blob.extend_from_slice(page);
        Ok(())
    })
    .map_err(to_js_error)?;
    Ok(js_sys::Uint8Array::from(blob.as_slice()))
}

/// The OPFS import flag of a database, cleared when the import's body ends.
struct Importing<'a>(&'a Db);

impl Drop for Importing<'_> {
    fn drop(&mut self) {
        self.0.importing.set(false);
    }
}

/// An import's image, opened and checked in memory (#441): a v7 image is
/// migrated, a meta counting pages the image lacks is `STG-044` as for a
/// file, and any finding of the integrity walk (`verify()`) rejects it.
fn image_of(bytes: Vec<u8>) -> anyhow::Result<PersistentFactStorage<BrowserBackend>> {
    // Import admits only an actual empty blob, a selectable v8 meta, or
    // a supported v7 header. Open/create may repair a torn initial meta;
    // doing that to a nonempty import would silently replace user data.
    let mut unselectable = false;
    if !bytes.is_empty() {
        use crate::storage::meta::{MetaPage, SlotState};
        let have = (bytes.len() / crate::storage::PAGE_SIZE) as u64;
        let selected = bytes
            .chunks(crate::storage::PAGE_SIZE)
            .take(2)
            .filter_map(|page| match MetaPage::decode(page) {
                SlotState::Valid(meta) => Some(meta),
                _ => None,
            })
            .max_by_key(|meta| meta.generation);
        if let Some(meta) = selected {
            meta.check_features()?;
            if meta.page_count > have {
                crate::error::bail_coded!(ErrorCode::Stg044, meta.page_count, have);
            }
        } else if crate::storage::LegacyHeaderV7::detect(
            bytes
                .get(..crate::storage::PAGE_SIZE)
                .unwrap_or(bytes.as_slice()),
        )?
        .is_none()
        {
            // Let the shared select_meta path classify invalid input first
            // (in particular foreign files are STG-002). If open succeeds by
            // repairing a torn initial image in this temporary buffer, refuse
            // it below, before staging or touching the destination.
            unselectable = true;
        }
    }
    let pages: std::collections::HashMap<u64, Vec<u8>> = bytes
        .chunks(crate::storage::PAGE_SIZE)
        .enumerate()
        .map(|(i, chunk)| (i as u64, chunk.to_vec()))
        .collect();
    drop(bytes);
    let pfs = PersistentFactStorage::new(
        BrowserBackend::Buffer(BrowserBufferBackend::load_pages(pages)),
        0,
    )?;
    if unselectable {
        crate::error::bail_coded!(ErrorCode::Stg032);
    }
    // The buffer's length after open: a v7 image's migration appends.
    let have = pfs.with_backend(|b| b.page_count())?;
    let need = pfs.committed_page_count();
    if need > have {
        crate::error::bail_coded!(ErrorCode::Stg044, need, have);
    }
    if let Some(problem) = pfs.verify()?.problems.into_iter().next() {
        return Err(problem);
    }
    Ok(pfs)
}

/// Write `image` stamped `generation` into the staging file, all but its
/// meta page (that slot and the other stay zero), and flush. Returns the
/// meta page, for [`publish_image`].
fn stage_image(
    image: &PersistentFactStorage<BrowserBackend>,
    stage: &OpfsFile,
    generation: u64,
) -> anyhow::Result<Vec<u8>> {
    let slot = crate::storage::meta::slot_page(generation);
    let mut meta = None;
    stage.truncate(0)?;
    image.write_image(generation, OtherSlot::Zero, |id, page| {
        if id == slot {
            meta = Some(page.to_vec());
            Ok(())
        } else {
            stage.write_page(id, page)
        }
    })?;
    stage.flush()?;
    meta.ok_or_else(|| err_coded!(ErrorCode::Int048, "image has no meta page"))
}

/// The publication step: the staging file's meta page (the publication
/// point), then the image copied into the database file.
fn publish_image(stage: &OpfsFile, main: &OpfsFile, meta_page: &[u8]) -> anyhow::Result<()> {
    let crate::storage::meta::SlotState::Valid(meta) =
        crate::storage::meta::MetaPage::decode(meta_page)
    else {
        crate::error::bail_coded!(ErrorCode::Int048, "staged meta page is not valid");
    };
    stage.write_page(crate::storage::meta::slot_page(meta.generation), meta_page)?;
    stage.flush()?;
    opfs::copy_staged(stage, main, &meta)
}

/// Every error a `BrowserDb` method rejects with goes through this, so the
/// message carries its code (`[PRS-001] ...`), as on every other API (#673).
fn to_js_error(e: anyhow::Error) -> JsValue {
    JsValue::from_str(&crate::MinigrafError::from(e).to_string())
}

// ── JSON serialisation helpers (free functions, not exported to WASM) ────────

fn query_result_to_json(result: QueryResult) -> String {
    use serde_json::{Value as JVal, json};

    let val: JVal = match result {
        QueryResult::Transacted(tx_id) => {
            json!({"transacted": tx_id})
        }
        QueryResult::Retracted(tx_id) => {
            json!({"retracted": tx_id})
        }
        QueryResult::Ok => json!({"ok": true}),
        QueryResult::QueryResults { vars, results } => {
            let rows: Vec<Vec<JVal>> = results
                .iter()
                .map(|row| row.iter().map(value_to_json).collect())
                .collect();
            json!({"variables": vars, "results": rows})
        }
    };
    val.to_string()
}

fn rows_to_json(rows: &[Vec<crate::graph::types::Value>]) -> String {
    let rows: Vec<Vec<serde_json::Value>> = rows
        .iter()
        .map(|row| row.iter().map(value_to_json).collect())
        .collect();
    serde_json::Value::from(rows).to_string()
}

fn value_to_json(v: &crate::graph::types::Value) -> serde_json::Value {
    use crate::graph::types::Value;
    use serde_json::Value as JVal;
    match v {
        Value::String(s) => JVal::String(s.clone()),
        Value::Integer(i) => JVal::Number((*i).into()),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(JVal::Number)
            .unwrap_or(JVal::Null),
        Value::Boolean(b) => JVal::Bool(*b),
        Value::Ref(uuid) => JVal::String(uuid.to_string()),
        Value::Keyword(k) => JVal::String(k.clone()),
        Value::Null => JVal::Null,
        Value::Set(s) => JVal::Array(s.iter().map(value_to_json).collect()),
    }
}

#[cfg(all(target_arch = "wasm32", feature = "browser", test))]
mod tests {
    use super::*;
    use wasm_bindgen_test::*;

    // The worker build (`--cfg minigraf_browser_worker`) runs every test in a
    // dedicated worker, where OPFS mode exists (#441).
    #[cfg(not(minigraf_browser_worker))]
    wasm_bindgen_test_configure!(run_in_browser);
    #[cfg(minigraf_browser_worker)]
    wasm_bindgen_test_configure!(run_in_dedicated_worker);

    /// A name no other test uses, for a persistent database.
    #[cfg(minigraf_browser_worker)]
    pub(crate) fn unique(prefix: &str) -> String {
        thread_local! {
            static NEXT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        }
        let n = NEXT.with(|c| {
            c.set(c.get() + 1);
            c.get()
        });
        format!("{prefix}-{}-{n}", js_sys::Date::now())
    }

    /// The database the mode-independent tests run on: in memory on the
    /// main thread, and a new OPFS database in the worker build (#441), so
    /// every one of them also checks OPFS mode's parity.
    pub(crate) async fn scratch() -> BrowserDb {
        #[cfg(minigraf_browser_worker)]
        {
            BrowserDb::open_opfs(unique("scratch"))
                .await
                .expect("openOpfs")
        }
        #[cfg(not(minigraf_browser_worker))]
        {
            BrowserDb::open_in_memory().expect("open_in_memory")
        }
    }

    /// A new, empty persistent database `name`: IndexedDB on the main
    /// thread, OPFS in the worker build.
    pub(crate) async fn fresh_persistent(name: &str) -> BrowserDb {
        #[cfg(minigraf_browser_worker)]
        {
            BrowserDb::open_opfs(unique(name)).await.expect("openOpfs")
        }
        #[cfg(not(minigraf_browser_worker))]
        {
            drop(empty_store(name).await);
            BrowserDb::open(name).await.expect("open")
        }
    }

    /// Close `db` (from [`fresh_persistent`]) and open it again.
    pub(crate) async fn reopen_persistent(db: BrowserDb) -> BrowserDb {
        let opfs_name = db.inner.opfs.as_ref().map(|o| {
            o.file_name
                .strip_suffix(opfs::FILE_SUFFIX)
                .unwrap_or(&o.file_name)
                .to_string()
        });
        let idb_name = db.inner.borrow().idb.as_ref().map(|i| i.store_name.clone());
        db.close().expect("close");
        drop(db);
        match (opfs_name, idb_name) {
            (Some(name), _) => BrowserDb::open_opfs(name).await.expect("reopen OPFS"),
            (None, Some(name)) => BrowserDb::open(&name).await.expect("reopen IndexedDB"),
            (None, None) => panic!("not a persistent database"),
        }
    }

    #[wasm_bindgen_test]
    fn take_dirty_pages_returns_written_pages() {
        use crate::storage::StorageBackend;
        let mut pfs =
            PersistentFactStorage::new(BrowserBackend::Buffer(BrowserBufferBackend::new()), 0)
                .unwrap();
        let _ = pfs.with_backend_mut(|b| b.take_dirty());
        pfs.with_backend_mut(|b| b.write_page(3, &[7u8; crate::storage::PAGE_SIZE]))
            .unwrap();
        let pages = take_dirty_pages(&mut pfs).expect("dirty pages");
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].0, 3);
        assert!(take_dirty_pages(&mut pfs).expect("second call").is_empty());
    }

    #[wasm_bindgen_test]
    fn unreadable_dirty_page_is_an_error_not_skipped() {
        let mut pfs =
            PersistentFactStorage::new(BrowserBackend::Buffer(BrowserBufferBackend::new()), 0)
                .unwrap();
        // A dirty id with no page behind it: before the fix it was dropped
        // from the flush and the caller still saw success.
        pfs.with_backend_mut(|b| b.mark_dirty_for_test(99));
        assert!(take_dirty_pages(&mut pfs).is_err());
    }

    // #673: a rejection carries the same error code as the native API.
    #[wasm_bindgen_test]
    fn a_set_is_a_json_array_in_canonical_order() {
        use crate::graph::types::{Value, ValueSet};
        let set = ValueSet::new(vec![
            Value::Integer(2),
            Value::Keyword(":k".into()),
            Value::String("a".into()),
        ])
        .unwrap();
        assert_eq!(
            value_to_json(&Value::Set(set)).to_string(),
            r#"["a",2,":k"]"#
        );
        assert_eq!(
            value_to_json(&Value::Set(ValueSet::default())).to_string(),
            "[]"
        );
    }

    #[wasm_bindgen_test]
    async fn execute_errors_carry_their_code() {
        let db = scratch().await;
        for (datalog, code) in [
            ("(nosuchcommand [])", "[PRS-011] "),
            (
                "(query [:find ?x :where [?e :a ?x] [(nosuchfn ?x)]])",
                "[QRY-007] ",
            ),
            ("(transact [[:a :b]])", "[PRS-046] "),
        ] {
            let err = db
                .execute(datalog.to_string())
                .await
                .expect_err("invalid command must reject");
            let text = err.as_string().expect("rejection is a string");
            assert!(
                text.starts_with(code),
                "rejection does not start with {code}"
            );
        }
    }

    // #869: BrowserDb takes no options, so the default override list applies.
    #[wasm_bindgen_test]
    async fn default_override_keywords_still_run() {
        let db = scratch().await;
        db.execute("(transact [[:a :edge :b]])".to_string())
            .await
            .expect("transact");
        db.execute("(rule [(reach ?x ?y) [?x :edge ?y]])".to_string())
            .await
            .expect("rule");
        for q in [
            "(query [:find ?x ?y :where (reach ?x ?y) :max-derived-facts 10])",
            "(query [:find ?x ?y :where (reach ?x ?y) :max-results 10])",
        ] {
            let r = db.execute(q.to_string()).await.expect("query");
            let v: serde_json::Value = serde_json::from_str(&r).unwrap();
            assert_eq!(v["results"].as_array().unwrap().len(), 1);
        }
    }

    // #870: `:query-memory-limit` is not in the default list, so BrowserDb
    // refuses it.
    #[wasm_bindgen_test]
    async fn query_memory_limit_keyword_is_refused() {
        let db = scratch().await;
        let err = db
            .execute("(query [:find ?x :where [?e :a ?x] :query-memory-limit 1000])".to_string())
            .await
            .expect_err("refused");
        let text = err.as_string().expect("rejection is a string");
        assert!(text.starts_with("[API-025] "), "rejection is API-025");
        assert!(text.contains(":query-memory-limit"), "names the keyword");
    }

    // #861: `:max-iterations` is in the default list, so BrowserDb runs it.
    #[wasm_bindgen_test]
    async fn max_iterations_keyword_is_allowed() {
        let db = scratch().await;
        db.execute("(transact [[:a :edge :b] [:b :edge :c]])".to_string())
            .await
            .expect("transact");
        db.execute("(rule [(reach ?x ?y) [?x :edge ?y]])".to_string())
            .await
            .expect("rule");
        db.execute("(rule [(reach ?x ?y) [?x :edge ?z] (reach ?z ?y)])".to_string())
            .await
            .expect("rule");
        let q = |n: u32| format!("(query [:find ?x ?y :where (reach ?x ?y) :max-iterations {n}])");
        db.execute(q(10)).await.expect("allowed");
        let err = db.execute(q(1)).await.expect_err("over the limit");
        let text = err.as_string().expect("rejection is a string");
        assert!(text.starts_with("[INT-020] "), "rejection is INT-020");
    }

    async fn reach_db() -> BrowserDb {
        let db = scratch().await;
        db.execute("(transact [[:a :edge :b] [:b :edge :c] [:c :edge :d]])".to_string())
            .await
            .expect("transact");
        db.execute("(transact [[:p :v 1] [:q :v 1] [:r :v 2]])".to_string())
            .await
            .expect("transact");
        db.execute("(rule [(reach ?x ?y) [?x :edge ?y]])".to_string())
            .await
            .expect("rule");
        db.execute("(rule [(reach ?x ?y) [?x :edge ?z] (reach ?z ?y)])".to_string())
            .await
            .expect("rule");
        db
    }

    fn result_rows(json: &str) -> usize {
        let v: serde_json::Value = serde_json::from_str(json).unwrap();
        v["results"].as_array().unwrap().len()
    }

    fn rejection<T>(r: Result<T, JsValue>) -> String {
        r.err()
            .and_then(|e| e.as_string())
            .expect("rejection is a string")
    }

    const REACH: &str = "(query [:find ?x ?y :where (reach ?x ?y)])";
    const GROUPED: &str = "(query [:find ?v (count ?e) :where [?e :v ?v]])";

    // #872: each setter returns a new prepared query; the receiver keeps its
    // limits. The query text has no override keyword.
    #[wasm_bindgen_test]
    async fn prepared_setters_derive_new_queries() {
        let db = reach_db().await;
        let pq = db.prepare(REACH).expect("prepare");
        let none = JsValue::UNDEFINED;
        for derived in [
            pq.with_max_derived_facts(1.0).expect("setter"),
            pq.with_max_iterations(1.0).expect("setter"),
        ] {
            let text = rejection(derived.execute(none.clone()));
            assert!(text.starts_with("[INT-020] "), "derived query is INT-020");
            assert!(derived.query(none.clone()).is_err(), "cursor is refused");
        }
        assert_eq!(result_rows(&pq.execute(none.clone()).expect("receiver")), 6);

        let grouped = db.prepare(GROUPED).expect("prepare");
        let small = grouped.with_query_memory_limit(16.0).expect("setter");
        let text = rejection(small.execute(none.clone()));
        assert!(text.starts_with("[QRY-012] "), "derived query is QRY-012");
        assert_eq!(
            result_rows(&grouped.execute(none.clone()).expect("receiver")),
            2
        );

        // A derived query takes another setter; the last value applies and
        // the others are kept.
        let raised = pq
            .with_max_iterations(1.0)
            .and_then(|q| q.with_max_derived_facts(1.0))
            .and_then(|q| q.with_max_iterations(1e300))
            .expect("setters");
        let text = rejection(raised.execute(none.clone()));
        assert!(text.starts_with("[INT-020] "), "derived-facts limit kept");
        let unlimited = pq
            .with_max_iterations(1.0)
            .and_then(|q| q.with_max_iterations(usize::MAX as f64))
            .expect("setters");
        assert_eq!(result_rows(&unlimited.execute(none).expect("no limit")), 6);
    }

    // #872: a setter's argument is a non-negative integer number.
    #[wasm_bindgen_test]
    async fn prepared_setters_reject_bad_counts() {
        let db = reach_db().await;
        let pq = db.prepare(REACH).expect("prepare");
        for n in [-1.0, 1.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for r in [
                pq.with_max_derived_facts(n),
                pq.with_query_memory_limit(n),
                pq.with_max_iterations(n),
            ] {
                let text = r.err().and_then(|e| e.as_string()).expect("rejected");
                assert!(text.starts_with("[API-017] "), "rejection is API-017");
            }
        }
        assert!(pq.with_max_iterations(0.0).is_ok(), "zero passes through");
        assert!(
            pq.with_max_iterations(-0.0).is_ok(),
            "negative zero is zero"
        );
    }

    #[wasm_bindgen_test]
    async fn an_import_closes_earlier_prepared_queries_but_keeps_open_cursors_readable() {
        const NUMBERS: &str = "(query [:find ?n :where [?e :n ?n] :order-by [?n :asc]])";
        const CLOSED: &str = "[API-018] prepared query (an import replaced its database) is closed";

        let other = BrowserDb::open_in_memory().unwrap();
        other
            .execute("(transact [[:a :n 4] [:b :n 3]])".into())
            .await
            .unwrap();
        let image = other.export_graph().unwrap();
        let name = format!("pq-{}-{}", js_sys::Date::now(), js_sys::Math::random());
        let indexeddb = BrowserDb::open(&name).await.unwrap();
        for db in [BrowserDb::open_in_memory().unwrap(), indexeddb] {
            db.execute("(transact [[:a :n 2] [:b :n 1]])".into())
                .await
                .unwrap();
            let prepared = db.prepare(NUMBERS).unwrap();
            let derived = prepared.with_max_derived_facts(10.0).unwrap();

            let invalid = js_sys::Uint8Array::new_with_length(1);
            assert_eq!(
                rejection(db.import_graph(invalid).await),
                "import data length is not a multiple of PAGE_SIZE"
            );
            for old in [&prepared, &derived] {
                let again = old.with_max_iterations(10.0).unwrap();
                for query in [old, &again] {
                    let json = query.execute(JsValue::UNDEFINED).unwrap();
                    let result: serde_json::Value = serde_json::from_str(&json).unwrap();
                    assert_eq!(result["results"], serde_json::json!([[1], [2]]));
                }
            }

            let cursors = [
                db.query(NUMBERS).unwrap(),
                prepared.query(JsValue::UNDEFINED).unwrap(),
                derived.query(JsValue::UNDEFINED).unwrap(),
            ];
            db.import_graph(image.clone()).await.unwrap();
            for mut cursor in cursors {
                assert_eq!(
                    rejection(cursor.snapshot_version()),
                    "[API-018] cursor (an import replaced its database) is closed"
                );
                assert_eq!(cursor.next_batch(2).unwrap().as_deref(), Some("[[1],[2]]"));
                assert_eq!(cursor.next_batch(2).unwrap(), None);
            }
            let fresh = db.prepare(NUMBERS).unwrap();
            let json = fresh.execute(JsValue::UNDEFINED).unwrap();
            let result: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(result["results"], serde_json::json!([[3], [4]]));

            for old in [&prepared, &derived] {
                assert_eq!(rejection(old.execute(JsValue::UNDEFINED)), CLOSED);
                assert_eq!(rejection(old.query(JsValue::UNDEFINED)), CLOSED);
                assert_eq!(rejection(old.with_max_derived_facts(10.0)), CLOSED);
                assert_eq!(rejection(old.with_query_memory_limit(1024.0)), CLOSED);
                assert_eq!(rejection(old.with_max_iterations(10.0)), CLOSED);
            }
        }
    }

    #[wasm_bindgen_test]
    async fn in_memory_transact_and_query() {
        let db = scratch().await;
        let transact_result = db
            .execute(r#"(transact [[:alice :name "Alice"] [:alice :age 30]])"#.to_string())
            .await
            .expect("transact");
        let v: serde_json::Value = serde_json::from_str(&transact_result).unwrap();
        assert!(v.get("transacted").is_some());

        let query_result = db
            .execute(r#"(query [:find ?name :where [:alice :name ?name]])"#.to_string())
            .await
            .expect("query");
        let v: serde_json::Value = serde_json::from_str(&query_result).unwrap();
        let results = v["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0][0], serde_json::Value::String("Alice".into()));
    }

    #[wasm_bindgen_test]
    async fn cursor_batches_match_execute() {
        let db = scratch().await;
        for i in 0..20 {
            db.execute(format!("(transact [[:e{i} :n {i}]])"))
                .await
                .expect("transact");
        }
        let q = "(query [:find ?n :where [?e :n ?n]])";
        let all: serde_json::Value =
            serde_json::from_str(&db.execute(q.to_string()).await.expect("execute")).unwrap();
        let mut expected: Vec<i64> = all["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r[0].as_i64().unwrap())
            .collect();
        expected.sort_unstable();
        for size in [1u32, 7, 1000] {
            let mut cursor = db.query(q).expect("query");
            assert_eq!(cursor.vars().expect("vars"), vec!["?n".to_string()]);
            let mut got = Vec::new();
            while let Some(batch) = cursor.next_batch(size).expect("next_batch") {
                let rows: Vec<Vec<i64>> = serde_json::from_str(&batch).unwrap();
                assert!(!rows.is_empty() && rows.len() <= size as usize);
                got.extend(rows.into_iter().map(|r| r[0]));
            }
            got.sort_unstable();
            assert_eq!(got, expected, "batch size {size}");
        }
    }

    #[wasm_bindgen_test]
    async fn cursor_is_fixed_at_open_and_closes() {
        let db = scratch().await;
        db.execute(r#"(transact [[:a :n 1]])"#.to_string())
            .await
            .expect("transact");
        let mut cursor = db
            .query("(query [:find ?n :where [?e :n ?n]])")
            .expect("query");
        db.execute(r#"(transact [[:b :n 2]])"#.to_string())
            .await
            .expect("transact");
        assert_eq!(
            cursor.next_batch(10).expect("batch").as_deref(),
            Some("[[1]]")
        );
        assert_eq!(cursor.next_batch(10).expect("end"), None);

        let mut cursor = db
            .query("(query [:find ?n :where [?e :n ?n]])")
            .expect("query");
        assert!(cursor.next_batch(1).expect("batch").is_some());
        cursor.close();
        assert_eq!(cursor.next_batch(1).expect("closed"), None);
    }

    #[wasm_bindgen_test]
    fn cursor_rejects_non_queries() {
        let db = BrowserDb::open_in_memory().expect("open_in_memory");
        let err = db
            .query(r#"(transact [[:a :n 1]])"#)
            .err()
            .and_then(|e| e.as_string())
            .expect("error string");
        assert!(err.starts_with("[API-012]"), "expected API-012");
    }

    #[wasm_bindgen_test]
    async fn empty_query_returns_empty_results() {
        let db = scratch().await;
        let result = db
            .execute(r#"(query [:find ?e :where [?e :name _]])"#.to_string())
            .await
            .expect("query");
        let v: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(v["results"].as_array().unwrap().len(), 0);
    }

    #[wasm_bindgen_test]
    async fn export_import_round_trip() {
        let db = scratch().await;
        db.execute(r#"(transact [[:bob :role "admin"]])"#.to_string())
            .await
            .expect("transact");

        let blob = db.export_graph().expect("export");
        let bytes = blob.to_vec();
        assert_eq!(
            &bytes[0..4],
            b"MGRF",
            "exported blob must start with MGRF magic"
        );

        let db2 = scratch().await;
        db2.import_graph(blob).await.expect("import");

        let result = db2
            .execute(r#"(query [:find ?role :where [:bob :role ?role]])"#.to_string())
            .await
            .expect("query after import");
        let v: serde_json::Value = serde_json::from_str(&result).unwrap();
        let results = v["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0][0], serde_json::Value::String("admin".into()));
    }

    #[wasm_bindgen_test]
    async fn export_size_is_page_aligned() {
        let db = scratch().await;
        db.execute(r#"(transact [[:e :v 1]])"#.to_string())
            .await
            .expect("transact");
        let blob = db.export_graph().expect("export");
        assert_eq!(blob.byte_length() as usize % crate::storage::PAGE_SIZE, 0);
    }

    /// Load the committed binary fixture (produced by `cargo run --example
    /// generate_compat_fixture` from the native build) into a `BrowserDb` via
    /// `import_graph` and verify the known facts are queryable.
    ///
    /// This is the **native → browser** direction of the cross-platform
    /// compatibility test.  The companion native side lives in
    /// `tests/cross_platform_compat_test.rs`.
    #[wasm_bindgen_test]
    async fn native_fixture_readable_by_browser_db() {
        let fixture: &[u8] = include_bytes!("../../tests/fixtures/compat.graph");
        let db = scratch().await;
        let arr = js_sys::Uint8Array::from(fixture);
        db.import_graph(arr).await.expect("import native fixture");

        let r = db
            .execute(r#"(query [:find ?name :where [?e :name ?name]])"#.to_string())
            .await
            .expect("query name");
        let v: serde_json::Value = serde_json::from_str(&r).unwrap();
        let results = v["results"].as_array().unwrap();
        assert_eq!(
            results.len(),
            1,
            "expected 1 name result from native fixture"
        );
        assert_eq!(results[0][0], serde_json::Value::String("Alice".into()));

        let r2 = db
            .execute("(query [:find ?age :where [?e :age ?age]])".to_string())
            .await
            .expect("query age");
        let v2: serde_json::Value = serde_json::from_str(&r2).unwrap();
        let results2 = v2["results"].as_array().unwrap();
        assert_eq!(
            results2.len(),
            1,
            "expected 1 age result from native fixture"
        );
        assert_eq!(results2[0][0], serde_json::Value::Number(30.into()));

        let exported = db.export_graph().expect("export after import");
        let bytes = exported.to_vec();
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            8,
            "v7 fixture must be upgraded to v8 on import"
        );
    }

    /// #275: `BrowserBufferBackend` is already an in-memory page store, so the
    /// `PersistentFactStorage` LRU page cache is redundant on top of it and
    /// should be disabled (capacity 0) for all three `BrowserDb` constructors.
    #[wasm_bindgen_test]
    async fn open_in_memory_disables_page_cache() {
        let db = BrowserDb::open_in_memory().expect("open_in_memory");
        assert_eq!(db.inner.borrow().pfs.page_cache_capacity(), 0);
    }

    #[wasm_bindgen_test]
    async fn open_disables_page_cache() {
        let db = BrowserDb::open("minigraf-test-zero-page-cache-open")
            .await
            .expect("open");
        assert_eq!(db.inner.borrow().pfs.page_cache_capacity(), 0);
    }

    #[wasm_bindgen_test]
    async fn import_graph_disables_page_cache() {
        let db = BrowserDb::open_in_memory().expect("open_in_memory");
        db.execute(r#"(transact [[:e :v 1]])"#.to_string())
            .await
            .expect("transact");
        let blob = db.export_graph().expect("export");

        let db2 = BrowserDb::open_in_memory().expect("open_in_memory 2");
        db2.import_graph(blob).await.expect("import");
        assert_eq!(db2.inner.borrow().pfs.page_cache_capacity(), 0);
    }

    #[wasm_bindgen_test]
    async fn idb_persistence_round_trip() {
        let db_name = "minigraf-test-persistence";

        let db1 = BrowserDb::open(db_name).await.expect("open db1");
        db1.execute(r#"(transact [[:carol :dept "eng"]])"#.to_string())
            .await
            .expect("transact");
        drop(db1);

        let db2 = BrowserDb::open(db_name).await.expect("open db2");
        let result = db2
            .execute(r#"(query [:find ?dept :where [:carol :dept ?dept]])"#.to_string())
            .await
            .expect("query after reopen");
        let v: serde_json::Value = serde_json::from_str(&result).unwrap();
        let results = v["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0][0], serde_json::Value::String("eng".into()));
    }
    // ── #411 / #440: migrated pages are stored, free pages hold no bytes ──

    /// Open `name` with its object store emptied, so earlier runs leave nothing.
    pub(super) async fn empty_store(name: &str) -> IndexedDbBackend {
        let idb = IndexedDbBackend::open(name).await.expect("idb open");
        let keys: Vec<u64> = idb
            .load_all_pages()
            .await
            .expect("load")
            .into_keys()
            .collect();
        idb.write_pages(Vec::new(), keys).await.expect("clear");
        idb
    }

    /// Pages the active meta does not list as free: the only ones that should
    /// hold bytes.
    fn live_pages(db: &BrowserDb) -> usize {
        let m = db.inner.borrow().pfs.meta();
        usize::try_from(m.page_count - m.freelist_count).unwrap()
    }

    fn stored_pages(db: &BrowserDb) -> usize {
        db.inner.borrow().pfs.with_backend(|b| {
            b.buffer()
                .map_or(0, BrowserBufferBackend::stored_page_count)
        })
    }

    async fn idb_keys(name: &str) -> std::collections::HashMap<u64, Vec<u8>> {
        IndexedDbBackend::open(name)
            .await
            .expect("idb open")
            .load_all_pages()
            .await
            .expect("load")
    }

    async fn count(db: &BrowserDb, q: &str) -> usize {
        let r = db.execute(q.to_string()).await.expect("query");
        let v: serde_json::Value = serde_json::from_str(&r).unwrap();
        v["results"].as_array().unwrap().len()
    }

    #[wasm_bindgen_test]
    async fn pages_an_open_cursor_pins_keep_their_bytes_until_it_closes() {
        let db = BrowserDb::open_in_memory().expect("open");
        for i in 0..20 {
            db.execute(format!("(transact [[:e :n {i}]])"))
                .await
                .expect("transact");
        }
        let q = "(query [:find ?n :where [?e :n ?n]])";
        let mut cursor = db.query(q).expect("query");
        // A second reader of the same generation, which reads its pages.
        let snap = db.inner.borrow().fact_storage.snapshot().expect("snapshot");
        let at_open = snap.all_facts().expect("read").len();
        for i in 20..40 {
            db.execute(format!("(transact [[:e :n {i}]])"))
                .await
                .expect("transact");
        }
        assert!(
            !db.inner.borrow().withheld.is_empty(),
            "commits freed pinned pages"
        );
        assert_eq!(
            snap.all_facts().expect("pinned pages still read").len(),
            at_open
        );
        assert!(cursor.next_batch(100).expect("batch").is_some());

        cursor.close();
        drop(snap);
        db.execute("(transact [[:e :n 40]])".to_string())
            .await
            .expect("transact");
        assert!(db.inner.borrow().withheld.is_empty(), "released at last");
        assert_eq!(stored_pages(&db), live_pages(&db));
        assert_eq!(count(&db, q).await, 41);
    }

    #[wasm_bindgen_test]
    async fn open_stores_migrated_v7_pages_and_drops_the_v7_region() {
        let name = "minigraf-test-411-migrate";
        let fixture: &[u8] = include_bytes!("../../tests/fixtures/compat.graph");
        let v7_pages: Vec<(u64, Vec<u8>)> = fixture
            .chunks(crate::storage::PAGE_SIZE)
            .enumerate()
            .map(|(i, c)| (i as u64, c.to_vec()))
            .collect();
        let idb = empty_store(name).await;
        idb.write_pages(v7_pages, Vec::new())
            .await
            .expect("seed v7");

        let db = BrowserDb::open(name).await.expect("open v7 store");
        assert_eq!(
            count(&db, "(query [:find ?n :where [?e :name ?n]])").await,
            1,
            "fixture fact readable"
        );

        let stored = idb_keys(name).await;
        let page0 = stored.get(&0).expect("page 0 stored");
        assert_eq!(&page0[0..4], b"MGRF");
        assert_eq!(u32::from_le_bytes(page0[4..8].try_into().unwrap()), 8);
        assert_eq!(&page0[8..12], b"META", "page 0 is a v8 meta in IndexedDB");
        let m = db.inner.borrow().pfs.meta();
        assert!(m.freelist_count > 0, "the v7 region is free");
        assert_eq!(
            stored.len(),
            live_pages(&db),
            "IndexedDB holds live pages only"
        );
        assert_eq!(
            stored_pages(&db),
            live_pages(&db),
            "memory holds live pages only"
        );
        drop(db);

        // The store is v8 now: reopening migrates nothing and writes nothing.
        let db = BrowserDb::open(name).await.expect("reopen");
        assert_eq!(db.inner.borrow().pfs.meta().generation, m.generation);
        assert_eq!(idb_keys(name).await.len(), stored.len());
        assert_eq!(
            count(&db, "(query [:find ?a :where [?e :age ?a]])").await,
            1,
            "fixture fact readable after reopen"
        );
    }

    #[wasm_bindgen_test]
    async fn transacts_keep_only_live_pages() {
        let name = "minigraf-test-440-churn";
        let _ = empty_store(name).await;
        let db = BrowserDb::open(name).await.expect("open");
        let mut high_water = Vec::new();
        for i in 0..60 {
            db.execute(format!(r#"(transact [[:e{i} :n {i}] [:e{i} :s "v{i}"]])"#))
                .await
                .expect("transact");
            assert_eq!(stored_pages(&db), live_pages(&db), "memory after tx {i}");
            high_water.push(db.inner.borrow().pfs.meta().page_count);
        }
        assert_eq!(idb_keys(name).await.len(), live_pages(&db), "IndexedDB");
        // Without reuse each commit abandons a path in all five trees, so the
        // file would grow by several pages per transact. With reuse the last
        // 30 transacts grow it by far less than one page each.
        let grown = high_water[59] - high_water[29];
        assert!(grown < 30, "page_count grew by {grown} over 30 transacts");

        drop(db);
        let db = BrowserDb::open(name).await.expect("reopen");
        assert_eq!(count(&db, "(query [:find ?n :where [?e :n ?n]])").await, 60);
        assert_eq!(stored_pages(&db), live_pages(&db), "memory after reopen");
    }

    #[wasm_bindgen_test]
    async fn unflushed_commit_reopens_at_the_previous_one() {
        let name = "minigraf-test-440-unflushed";
        let _ = empty_store(name).await;
        let db = BrowserDb::open(name).await.expect("open");
        for i in 0..5 {
            db.execute(format!("(transact [[:a{i} :n {i}]])"))
                .await
                .expect("transact");
        }
        // A commit that reaches the buffer but never IndexedDB, as when the tab
        // closes before the flush: its writes and its deletes are both lost.
        {
            let mut inner = db.inner.borrow_mut();
            let cmd = parse_datalog_command("(transact [[:lost :n 99]])").unwrap();
            let DatalogCommand::Transact(tx) = cmd else {
                panic!("transact")
            };
            let tx_count = inner.fact_storage.allocate_tx_count().unwrap();
            for mut f in crate::db::Minigraf::materialize_transaction(&tx).unwrap() {
                f.tx_count = tx_count;
                f.tx_id = crate::graph::types::tx_id_now();
                f.valid_from = f.tx_id.cast_signed();
                inner.fact_storage.load_fact(f).unwrap();
            }
            inner.pfs.mark_dirty();
            inner.pfs.save().unwrap();
            let flush = take_commit_flush(&mut inner).unwrap();
            assert!(!flush.puts.is_empty(), "the commit wrote pages");
        }
        drop(db);

        let db = BrowserDb::open(name).await.expect("reopen");
        assert_eq!(count(&db, "(query [:find ?n :where [?e :n ?n]])").await, 5);
        assert_eq!(stored_pages(&db), live_pages(&db));
        db.execute("(transact [[:b :n 7]])".to_string())
            .await
            .expect("transact after reopen");
        assert_eq!(count(&db, "(query [:find ?n :where [?e :n ?n]])").await, 6);
        assert_eq!(idb_keys(name).await.len(), live_pages(&db));
    }

    #[wasm_bindgen_test]
    async fn export_after_churn_pads_free_pages_and_imports_back() {
        let db = BrowserDb::open_in_memory().expect("open");
        for i in 0..30 {
            db.execute(format!("(transact [[:e{i} :n {i}]])"))
                .await
                .expect("transact");
        }
        let m = db.inner.borrow().pfs.meta();
        assert!(m.freelist_count > 0, "churn left free pages");
        assert_eq!(stored_pages(&db), live_pages(&db));
        let bytes = db.export_graph().expect("export").to_vec();
        assert_eq!(
            bytes.len(),
            usize::try_from(m.page_count).unwrap() * crate::storage::PAGE_SIZE
        );

        let db2 = BrowserDb::open_in_memory().expect("open2");
        db2.import_graph(js_sys::Uint8Array::from(bytes.as_slice()))
            .await
            .expect("import");
        assert_eq!(
            count(&db2, "(query [:find ?n :where [?e :n ?n]])").await,
            30
        );
        assert_eq!(
            stored_pages(&db2),
            live_pages(&db2),
            "import drops free pages"
        );
        db2.execute("(transact [[:x :n 100]])".to_string())
            .await
            .expect("transact after import");
        assert_eq!(
            count(&db2, "(query [:find ?n :where [?e :n ?n]])").await,
            31
        );
    }

    #[wasm_bindgen_test]
    async fn import_deletes_the_old_databases_pages() {
        let name = "minigraf-test-440-import";
        let _ = empty_store(name).await;
        let small = BrowserDb::open_in_memory().expect("small");
        small
            .execute(r#"(transact [[:only :n 1]])"#.to_string())
            .await
            .expect("transact");
        let blob = small.export_graph().expect("export");

        let db = BrowserDb::open(name).await.expect("open");
        for i in 0..40 {
            let long = "x".repeat(200 + i);
            db.execute(format!(r#"(transact [[:e{i} :s "{long}"]])"#))
                .await
                .expect("transact");
        }
        let before = idb_keys(name).await.len();
        db.import_graph(blob).await.expect("import");
        let after = idb_keys(name).await;
        assert!(after.len() < before, "the old pages are gone");
        assert_eq!(after.len(), stored_pages(&db), "IndexedDB matches memory");
        drop(db);

        let db = BrowserDb::open(name).await.expect("reopen");
        assert_eq!(count(&db, "(query [:find ?n :where [?e :n ?n]])").await, 1);
        assert_eq!(count(&db, "(query [:find ?s :where [?e :s ?s]])").await, 0);
    }
}

#[cfg(all(target_arch = "wasm32", feature = "browser", test))]
mod prepared_tests {
    use super::tests::scratch;
    use super::*;
    use js_sys::{BigInt, Object, Reflect};
    use wasm_bindgen_test::*;

    // The worker build (`--cfg minigraf_browser_worker`) runs every test in a
    // dedicated worker, where OPFS mode exists (#441).
    #[cfg(not(minigraf_browser_worker))]
    wasm_bindgen_test_configure!(run_in_browser);
    #[cfg(minigraf_browser_worker)]
    wasm_bindgen_test_configure!(run_in_dedicated_worker);

    /// A JS object with `pairs` as its properties.
    fn obj(pairs: &[(&str, JsValue)]) -> JsValue {
        let o = Object::new();
        for (k, v) in pairs {
            Reflect::set(&o, &JsValue::from_str(k), v).expect("set");
        }
        o.into()
    }

    /// A typed bind value `{type, value}`.
    fn typed(kind: &str, value: Option<JsValue>) -> JsValue {
        let mut pairs = vec![("type", JsValue::from_str(kind))];
        if let Some(v) = value {
            pairs.push(("value", v));
        }
        obj(&pairs)
    }

    /// The result rows of a prepared execution.
    fn rows(json: &str) -> Vec<serde_json::Value> {
        let v: serde_json::Value = serde_json::from_str(json).expect("json");
        v["results"].as_array().expect("results").clone()
    }

    fn rejection(r: Result<String, JsValue>) -> JsValue {
        r.expect_err("must reject")
    }

    fn starts_with(e: &JsValue, code: &str) -> bool {
        e.as_string().is_some_and(|s| s.starts_with(code))
    }

    async fn seeded() -> BrowserDb {
        let db = scratch().await;
        db.execute(
            r#"(transact [[:a :n 1] [:b :n 2] [:c :n 3]
                          [:a :s "x"] [:a :f 2.0] [:a :t true] [:a :k :kw] [:a :z nil]])"#
                .to_string(),
        )
        .await
        .expect("transact");
        db
    }

    #[wasm_bindgen_test]
    async fn prepared_query_runs_again_with_new_bindings() {
        let db = seeded().await;
        let pq = db
            .prepare("(query [:find ?e :where [?e :n $n]])")
            .expect("prepare");
        for n in [1.0, 2.0, 3.0] {
            let r = pq
                .execute(obj(&[("n", JsValue::from_f64(n))]))
                .expect("execute");
            assert_eq!(rows(&r).len(), 1, "one entity per value");
        }
        let r = pq
            .execute(obj(&[("n", JsValue::from_f64(9.0))]))
            .expect("execute");
        assert!(rows(&r).is_empty(), "no entity has 9");
    }

    #[wasm_bindgen_test]
    async fn every_plain_value_binds() {
        let db = seeded().await;
        for (attr, value) in [
            (":n", JsValue::from_f64(1.0)),
            (":n", BigInt::from(1i64).into()),
            (":f", typed("float", Some(JsValue::from_f64(2.0)))),
            (":s", JsValue::from_str("x")),
            (":t", JsValue::TRUE),
            (":z", JsValue::NULL),
        ] {
            let pq = db
                .prepare(&format!("(query [:find ?e :where [?e {attr} $v]])"))
                .expect("prepare");
            let r = pq.execute(obj(&[("v", value)])).expect("execute");
            assert_eq!(rows(&r).len(), 1, "the plain or typed value matches");
        }
        // A whole-number `number` is an integer, so it does not match the float.
        let pq = db
            .prepare("(query [:find ?e :where [?e :f $v]])")
            .expect("prepare");
        let r = pq
            .execute(obj(&[("v", JsValue::from_f64(2.0))]))
            .expect("execute");
        assert!(rows(&r).is_empty(), "2 binds an integer");
        let r = pq
            .execute(obj(&[("v", JsValue::from_f64(2.5))]))
            .expect("execute");
        assert!(rows(&r).is_empty(), "2.5 binds a float that is not stored");
    }

    #[wasm_bindgen_test]
    async fn every_typed_value_binds() {
        let db = seeded().await;
        let a = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b":a").to_string();
        for (q, value) in [
            (
                "(query [:find ?e :where [?e :n $v]])",
                typed("integer", Some(BigInt::from(1i64).into())),
            ),
            (
                "(query [:find ?e :where [?e :n $v]])",
                typed("integer", Some(JsValue::from_f64(1.0))),
            ),
            (
                "(query [:find ?e :where [?e :s $v]])",
                typed("string", Some("x".into())),
            ),
            (
                "(query [:find ?e :where [?e :t $v]])",
                typed("boolean", Some(JsValue::TRUE)),
            ),
            (
                "(query [:find ?e :where [?e :k $v]])",
                typed("keyword", Some(":kw".into())),
            ),
            ("(query [:find ?e :where [?e :z $v]])", typed("null", None)),
            (
                "(query [:find ?x :where [$v :n ?x]])",
                typed("entity", Some(a.as_str().into())),
            ),
            (
                "(query [:find ?x :where [$v :n ?x]])",
                typed("ref", Some(a.as_str().into())),
            ),
            (
                "(query [:find ?x :as-of $v :where [?e :n ?x]])",
                typed("txCount", Some(BigInt::from(1i64).into())),
            ),
            (
                "(query [:find ?x :as-of $v :where [?e :n ?x]])",
                typed("txCount", Some(JsValue::from_f64(1.0))),
            ),
            (
                "(query [:find ?x :valid-at $v :where [:a :n ?x]])",
                // A minute ahead: the fact's valid-from is the Rust clock at
                // transact, which `Date.now()` can trail.
                typed(
                    "timestamp",
                    Some(JsValue::from_f64(js_sys::Date::now() + 60_000.0)),
                ),
            ),
            (
                "(query [:find ?x :valid-at $v :where [:a :n ?x]])",
                typed("anyValidTime", None),
            ),
        ] {
            let pq = db.prepare(q).expect("prepare");
            let r = pq.execute(obj(&[("v", value)])).expect("execute");
            assert!(!rows(&r).is_empty(), "the typed value matches");
        }
    }

    #[wasm_bindgen_test]
    async fn prepared_cursor_matches_execute() {
        let db = seeded().await;
        let pq = db
            .prepare("(query [:find ?e ?n :where [?e :n ?n] [(>= ?n $min)]])")
            .expect("prepare");
        let binds = obj(&[("min", JsValue::from_f64(2.0))]);
        let all = rows(&pq.execute(binds.clone()).expect("execute"));
        let mut cursor = pq.query(binds).expect("query");
        assert_eq!(
            cursor.vars().expect("vars"),
            vec!["?e".to_string(), "?n".to_string()]
        );
        let mut seen = 0;
        while let Some(batch) = cursor.next_batch(1).expect("batch") {
            seen += serde_json::from_str::<Vec<serde_json::Value>>(&batch)
                .expect("rows")
                .len();
        }
        assert_eq!(seen, all.len(), "the cursor returns every row");
        assert_eq!(seen, 2);
    }

    #[wasm_bindgen_test]
    async fn bad_bindings_are_rejected() {
        let db = seeded().await;
        let pq = db
            .prepare("(query [:find ?e :where [?e :n $n]])")
            .expect("prepare");
        for bad in [JsValue::UNDEFINED, obj(&[("type", "nonsense".into())])] {
            let e = rejection(pq.execute(obj(&[("n", bad)])));
            assert!(e.is_instance_of::<js_sys::TypeError>(), "a TypeError");
        }
        let e = rejection(pq.execute(JsValue::from_f64(1.0)));
        assert!(
            e.is_instance_of::<js_sys::TypeError>(),
            "bindings must be an object"
        );

        let entity = db
            .prepare("(query [:find ?x :where [$e :n ?x]])")
            .expect("prepare");
        let e =
            rejection(entity.execute(obj(&[("e", typed("entity", Some("not-a-uuid".into())))])));
        assert!(starts_with(&e, "[API-017] "), "a bad UUID is API-017");

        let as_of = db
            .prepare("(query [:find ?x :as-of $t :where [?e :n ?x]])")
            .expect("prepare");
        let e = rejection(as_of.execute(obj(&[(
            "t",
            typed("txCount", Some(JsValue::from_f64(-1.0))),
        )])));
        assert!(
            starts_with(&e, "[API-017] "),
            "a negative tx count is API-017"
        );

        for no_value in ["null", "anyValidTime"] {
            let e =
                rejection(pq.execute(obj(&[("n", typed(no_value, Some(JsValue::from_f64(1.0))))])));
            assert!(
                starts_with(&e, "[API-017] "),
                "null and anyValidTime take no value"
            );
        }

        let wrong = obj(&[("n", typed("txCount", Some(JsValue::from_f64(1.0))))]);
        let e = rejection(pq.execute(wrong.clone()));
        assert!(
            starts_with(&e, "[API-024] "),
            "a tx count in a value slot is API-024"
        );
        let e = pq
            .query(wrong)
            .map(|_| ())
            .expect_err("query must reject too");
        assert!(
            starts_with(&e, "[API-024] "),
            "a tx count in a value slot is API-024"
        );

        let e = rejection(pq.execute(obj(&[])));
        assert!(starts_with(&e, "[API-022] "), "a missing slot is API-022");
        let e = pq
            .query(obj(&[]))
            .map(|_| ())
            .expect_err("query must reject too");
        assert!(starts_with(&e, "[API-022] "), "a missing slot is API-022");

        let e = db
            .prepare("(query [:find ?v :where [?e $a ?v]])")
            .map(|_| ())
            .expect_err("attribute slot");
        assert!(
            starts_with(&e, "[API-023] "),
            "an attribute slot is API-023"
        );

        let e = db
            .prepare("(transact [[:a :n 1]])")
            .map(|_| ())
            .expect_err("not a query");
        assert!(starts_with(&e, "[API-005] "), "transact is not preparable");
    }

    /// A JS `Set` of `elements`.
    fn js_set(elements: &[JsValue]) -> JsValue {
        let set = js_sys::Set::new(&JsValue::UNDEFINED);
        for e in elements {
            set.add(e);
        }
        set.into()
    }

    /// A typed set `{type: 'set', value: [..]}`.
    fn typed_set(elements: &[JsValue]) -> JsValue {
        typed(
            "set",
            Some(elements.iter().collect::<js_sys::Array>().into()),
        )
    }

    #[wasm_bindgen_test]
    async fn sets_bind_and_come_back_as_arrays() {
        let db = seeded().await;
        db.execute(r#"(transact [[:a :tags #{1 :k "x"}]])"#.to_string())
            .await
            .expect("transact");
        let member = db
            .prepare("(query [:find ?e :where [?e :n ?n] [(in? ?n $s)]])")
            .expect("prepare");
        for (set, want) in [
            (typed_set(&[1.0.into(), 3.0.into()]), 2),
            (typed_set(&[2.0.into(), 2.0.into()]), 1),
            (js_set(&[2.0.into(), BigInt::from(3i64).into()]), 2),
            (typed_set(&[]), 0),
            (js_set(&[]), 0),
        ] {
            let r = member.execute(obj(&[("s", set)])).expect("execute");
            assert_eq!(rows(&r).len(), want, "the set's members match");
        }

        // A set binds a set-valued attribute, element types kept.
        let equal = db
            .prepare("(query [:find ?e :where [?e :tags $s]])")
            .expect("prepare");
        let tags = || {
            vec![
                typed("keyword", Some(":k".into())),
                JsValue::from_f64(1.0),
                JsValue::from_str("x"),
            ]
        };
        for set in [typed_set(&tags()), js_set(&tags())] {
            let r = equal.execute(obj(&[("s", set)])).expect("execute");
            assert_eq!(rows(&r).len(), 1, "an equal set matches");
        }
        let r = equal
            .execute(obj(&[(
                "s",
                typed_set(&[":k".into(), 1.0.into(), "x".into()]),
            )]))
            .expect("execute");
        assert!(rows(&r).is_empty(), "the string \":k\" is no keyword");

        let out = db
            .prepare("(query [:find ?t :where [:a :tags ?t]])")
            .expect("prepare");
        let r = rows(&out.execute(obj(&[])).expect("execute"));
        assert_eq!(
            r[0][0],
            serde_json::json!(["x", 1, ":k"]),
            "a set is an array in canonical order"
        );
    }

    #[wasm_bindgen_test]
    async fn bad_sets_are_rejected() {
        let db = seeded().await;
        let pq = db
            .prepare("(query [:find ?e :where [?e :n ?n] [(in? ?n $s)]])")
            .expect("prepare");
        for nested in [
            typed_set(&[typed_set(&[1.0.into()])]),
            js_set(&[js_set(&[1.0.into()])]),
            typed_set(&[js_set(&[])]),
        ] {
            let e = rejection(pq.execute(obj(&[("s", nested)])));
            assert!(starts_with(&e, "[API-021] "), "a set in a set is API-021");
        }
        let a = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b":a").to_string();
        for bad in [
            typed_set(&[typed("entity", Some(a.as_str().into()))]),
            typed_set(&[typed("anyValidTime", None)]),
            typed("set", Some(JsValue::from_f64(1.0))),
            typed("set", None),
        ] {
            let e = rejection(pq.execute(obj(&[("s", bad)])));
            assert!(starts_with(&e, "[API-017] "), "no set of values is API-017");
        }
        for bad in [
            [JsValue::from_f64(1.0)]
                .iter()
                .collect::<js_sys::Array>()
                .into(),
            typed_set(&[JsValue::UNDEFINED]),
            typed_set(&[Object::new().into()]),
            typed_set(&[[JsValue::from_f64(1.0)]
                .iter()
                .collect::<js_sys::Array>()
                .into()]),
        ] {
            let e = rejection(pq.execute(obj(&[("s", bad)])));
            assert!(e.is_instance_of::<js_sys::TypeError>(), "a TypeError");
        }
    }

    #[wasm_bindgen_test]
    async fn prepared_query_sees_later_writes() {
        let db = seeded().await;
        let pq = db
            .prepare("(query [:find ?e :where [?e :n $n]])")
            .expect("prepare");
        let binds = obj(&[("n", JsValue::from_f64(4.0))]);
        assert!(rows(&pq.execute(binds.clone()).expect("execute")).is_empty());
        db.execute("(transact [[:d :n 4]])".to_string())
            .await
            .expect("transact");
        assert_eq!(rows(&pq.execute(binds).expect("execute")).len(), 1);
    }
}
