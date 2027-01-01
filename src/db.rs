//! Public `Minigraf` facade with `WriteTransaction` and `OpenOptions`.
//!
//! This module provides the primary user-facing API for Minigraf:
//! - `Minigraf::open()` / `Minigraf::in_memory()` for database creation
//! - `Minigraf::execute()` for implicit (self-contained) transactions
//! - `Minigraf::begin_write()` / `WriteTransaction` for explicit transactions
//! - `Minigraf::checkpoint()` for manual WAL compaction

use crate::graph::types::{Fact, TxId, VALID_TIME_FOREVER};

/// Sentinel value used in `materialize_transaction` to signal "no explicit `valid_from`
/// was provided; use the transaction timestamp at commit time."
///
/// `i64::MIN` is chosen because it is not a representable Unix millisecond timestamp
/// in any practical context, avoiding the collision that `0` would have with the Unix
/// epoch (1970-01-01T00:00:00Z), which is a legitimate `valid_from` value.
pub(crate) const VALID_FROM_USE_TX_TIME: i64 = i64::MIN;
use crate::error::{ErrorCode, MinigrafError, bail_coded, err_coded};
use crate::graph::FactStorage;
use crate::graph::types::Value;
use crate::query::datalog::evaluator::DEFAULT_MAX_DERIVED_FACTS;
use crate::query::datalog::evaluator::DEFAULT_MAX_RESULTS;
use crate::query::datalog::executor::DatalogExecutor;
use crate::query::datalog::executor::QueryResult;
use crate::query::datalog::functions::{
    AggImpl, AggregateDesc, FunctionRegistry, PredicateDesc, UdfFinaliseFn, UdfOps, UdfStepFn,
};
use crate::query::datalog::parser::parse_datalog_command;
use crate::query::datalog::prepared::reject_unbound_slots;
use crate::query::datalog::rules::RuleRegistry;
use crate::query::datalog::types::{AttributeSpec, DatalogCommand, Transaction};
use crate::storage::backend::MemoryBackend;
#[cfg(not(target_arch = "wasm32"))]
use crate::storage::backend::file::FileBackend;
use crate::storage::persistent_facts::PersistentFactStorage;
#[cfg(not(target_arch = "wasm32"))]
use crate::wal::WalWriter;
use anyhow::Result;
use std::any::Any;
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

// ─── Thread-local reentrant-write detection ─────────────────────────────────

thread_local! {
    /// Set to `true` while a `WriteTransaction` is active on this thread.
    /// Prevents same-thread deadlock when `db.execute()` is called while
    /// a `WriteTransaction` is in progress.
    static WRITE_TX_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn set_write_tx_active(val: bool) {
    WRITE_TX_ACTIVE.with(|f| f.set(val));
}

pub(crate) fn is_write_tx_active() -> bool {
    WRITE_TX_ACTIVE.with(|f| f.get())
}

// ─── Page cache sizing ─────────────────────────────────────────────────────────

/// Page cache capacity to use for an in-memory (`MemoryBackend`) database.
///
/// `MemoryBackend` serves every read and write directly from RAM and never
/// consults the page cache, so `opts.page_cache_size` — which only affects
/// file-backed databases — is ignored here and zero capacity is always used.
fn memory_page_cache_capacity(_opts: &OpenOptions) -> usize {
    0
}

// ─── SyncMode ────────────────────────────────────────────────────────────────

/// Controls how aggressively WAL writes are flushed to disk.
///
/// Independent of [`Minigraf::checkpoint`], which always fsyncs the main
/// `.graph` file regardless of this setting — see [`OpenOptions::synchronous`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    /// `fdatasync` after every WAL write. Default; matches Minigraf's
    /// behavior before this option existed — every committed `transact`/
    /// `retract` is durable immediately.
    Full,
    /// No per-write flush. The WAL entry is still `write_all()`'d — safe
    /// across an ordinary process crash — but not forced to disk until the
    /// next checkpoint (auto-threshold, explicit `checkpoint()`, or clean
    /// close), which fsyncs the main file directly rather than the WAL —
    /// the WAL is simply deleted once the main file holds the same data.
    /// Data written since the last checkpoint is lost only on OS crash or
    /// power loss, not process death. Intended for bulk loaders that can
    /// safely re-run from a checkpoint watermark on failure.
    ///
    /// Combined with [`OpenOptions::wal_checkpoint_threshold`] set to
    /// `usize::MAX`, nothing is ever forced to disk for the handle's
    /// lifetime — no per-write flush, no auto-checkpoint, and no
    /// close-time checkpoint (the same sentinel also suppresses that).
    /// Callers wanting a bounded durability window should keep an explicit
    /// `checkpoint()` call or a finite threshold.
    Normal,
}

// ─── OpenOptions ─────────────────────────────────────────────────────────────

/// Configuration options for opening a `Minigraf` database.
///
/// `#[non_exhaustive]`: construct via [`OpenOptions::new`]/[`OpenOptions::default`]
/// plus the builder methods, or `..Default::default()`, not a full struct literal.
/// This is the third field added since 1.0 (`allow_unlocked`, `synchronous`); marking
/// it non-exhaustive now means the next one won't be a breaking change.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct OpenOptions {
    /// Number of WAL entries committed before an automatic checkpoint is triggered.
    ///
    /// Defaults to 1000. Lower values mean more frequent checkpoints (smaller WAL,
    /// more I/O). Higher values mean less frequent checkpoints (larger WAL, less I/O).
    ///
    /// A checkpoint's cost grows with the total size of the database (see
    /// [`Minigraf::checkpoint`]), while durability does not depend on it: the WAL
    /// is crash-durable. Raise this for write-heavy workloads on large graphs.
    ///
    /// `usize::MAX` turns off every implicit checkpoint: no auto-checkpoint and
    /// nothing written to the `.graph` file on close. Only an explicit
    /// [`Minigraf::checkpoint`] writes it; until then the WAL holds the pending
    /// facts, and the next open replays them.
    pub wal_checkpoint_threshold: usize,
    /// Number of pages to hold in the LRU page cache. Default: 256 (= 1MB at 4KB pages).
    ///
    /// **File-backed databases only.** In-memory databases (`Minigraf::in_memory`,
    /// `open_memory`) ignore this option — `MemoryBackend` serves every read and
    /// write directly from RAM and never consults the page cache.
    pub page_cache_size: usize,
    /// Maximum facts that can be derived per recursive rule iteration.
    /// Defaults to 1_000_000. Use to prevent runaway recursive rules.
    pub max_derived_facts: usize,
    /// Maximum facts a rule query may derive. Defaults to 1_000_000.
    /// The database's own facts do not count against it.
    pub max_results: usize,
    /// Open even when the filesystem cannot lock files at all.
    ///
    /// Defaults to `false`, which refuses to open rather than run without the
    /// protection the lock provides. Set this only when you know the database
    /// has a single writer by other means — for example an NFSv3 mount with no
    /// `lockd`, where locking is unavailable rather than merely contended.
    ///
    /// This does **not** override a lock that another handle actually holds.
    /// Opening a database twice is refused regardless of this setting.
    pub allow_unlocked: bool,
    /// Controls WAL write durability. See [`SyncMode`]. Defaults to `SyncMode::Full`.
    ///
    /// The other durability/throughput lever is batching: `begin_write()` +
    /// several `execute()` calls + one `commit()` collapses every staged
    /// fact into a single WAL write and a single fsync, regardless of this
    /// setting.
    ///
    /// No effect on in-memory databases, which have no WAL.
    pub synchronous: SyncMode,
}

impl Default for OpenOptions {
    fn default() -> Self {
        OpenOptions {
            wal_checkpoint_threshold: 1000,
            page_cache_size: 256,
            max_derived_facts: DEFAULT_MAX_DERIVED_FACTS,
            max_results: DEFAULT_MAX_RESULTS,
            allow_unlocked: false,
            synchronous: SyncMode::Full,
        }
    }
}

impl OpenOptions {
    /// Create a new `OpenOptions` with default settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the number of WAL entries committed before an automatic checkpoint
    /// is triggered. See [`OpenOptions::wal_checkpoint_threshold`].
    #[must_use]
    pub fn wal_checkpoint_threshold(mut self, n: usize) -> Self {
        self.wal_checkpoint_threshold = n;
        self
    }

    /// Set the number of pages to hold in the LRU page cache.
    ///
    /// Each page is 4KB, so the default of 256 pages uses ~1MB of memory.
    ///
    /// **File-backed databases only** — ignored when opening an in-memory
    /// database (see [`OpenOptions::page_cache_size`]).
    pub fn page_cache_size(mut self, size: usize) -> Self {
        self.page_cache_size = size;
        self
    }

    /// Set the maximum facts that can be derived per recursive rule iteration.
    ///
    /// Defaults to 1_000_000. Use lower values to prevent runaway recursive rules
    /// from consuming excessive memory. Can be overridden per-query using
    /// `:max-derived-facts N` in the query vector.
    pub fn max_derived_facts(mut self, n: usize) -> Self {
        self.max_derived_facts = n;
        self
    }

    /// Set the maximum number of facts a rule query may derive.
    ///
    /// Defaults to 1_000_000. The database's own facts do not count against it,
    /// and queries without rules are not limited by it.
    pub fn max_results(mut self, n: usize) -> Self {
        self.max_results = n;
        self
    }

    /// Open even when the filesystem cannot lock files. See
    /// [`OpenOptions::allow_unlocked`] for when this is appropriate.
    #[must_use]
    pub fn allow_unlocked(mut self, allow: bool) -> Self {
        self.allow_unlocked = allow;
        self
    }

    /// Set the WAL durability mode. See [`SyncMode`].
    #[must_use]
    pub fn synchronous(mut self, mode: SyncMode) -> Self {
        self.synchronous = mode;
        self
    }

    /// Set the path for a file-backed database.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn path(self, path: impl AsRef<Path>) -> OpenOptionsWithPath {
        OpenOptionsWithPath {
            opts: self,
            path: path.as_ref().to_path_buf(),
        }
    }

    /// Open an in-memory (non-persistent) database.
    ///
    /// Uses the options set on the builder. WAL-related options are ignored.
    ///
    /// # Errors
    ///
    /// Returns an error if the in-memory storage backend fails to initialise.
    pub fn open_memory(self) -> Result<Minigraf, MinigrafError> {
        Minigraf::in_memory_with_options(self)
    }
}

/// `OpenOptions` combined with a file path, ready to open.
#[cfg(not(target_arch = "wasm32"))]
pub struct OpenOptionsWithPath {
    opts: OpenOptions,
    path: PathBuf,
}

#[cfg(not(target_arch = "wasm32"))]
impl OpenOptionsWithPath {
    /// Open or create the file-backed database.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be opened, the header is corrupt,
    /// or WAL replay fails.
    pub fn open(self) -> Result<Minigraf, MinigrafError> {
        Minigraf::open_with_options(self.path, self.opts)
    }
}

// ─── WriteContext ─────────────────────────────────────────────────────────────

/// Internal write context: distinguishes in-memory from file-backed databases.
enum WriteContext {
    /// In-memory database: no WAL, no persistence.
    Memory,
    /// File-backed database: has a WAL sidecar and a persistent storage layer.
    #[cfg(not(target_arch = "wasm32"))]
    File {
        pfs: PersistentFactStorage<FileBackend>,
        /// WAL writer. Its file is closed after a checkpoint until the next write.
        wal: WalWriter,
        db_path: PathBuf,
        /// Count of WAL entries written since the last checkpoint (or since open).
        wal_entry_count: usize,
    },
}

// ─── Inner ────────────────────────────────────────────────────────────────────

struct Inner {
    /// The shared in-memory fact store. Cloning is cheap (Arc-based).
    fact_storage: FactStorage,
    /// Shared rule registry, persists across all `execute()` calls.
    rules: Arc<RwLock<RuleRegistry>>,
    /// Function registry for aggregates and window functions.
    /// `RwLock` is used in anticipation of the 7.7b `register_aggregate`/`register_predicate` mutation API.
    functions: Arc<RwLock<FunctionRegistry>>,
    /// Serialises all writes. Holds `WriteContext` which contains the PFS/WAL
    /// for file-backed databases.
    write_lock: Mutex<WriteContext>,
    /// Configuration options.
    options: OpenOptions,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // On clean close, perform a best-effort checkpoint to reduce WAL size.
        // Errors are silently ignored (can't propagate from Drop).
        // Skip if wal_checkpoint_threshold is usize::MAX — that sentinel suppresses
        // all checkpointing (used by benchmarks to keep WAL entries pending),
        // including the storage's own save on drop (#476). The WAL holds every
        // pending fact, and the next open replays it.
        if self.options.wal_checkpoint_threshold == usize::MAX {
            #[cfg(not(target_arch = "wasm32"))]
            if let Ok(WriteContext::File { pfs, .. }) = self.write_lock.get_mut() {
                pfs.discard();
            }
            return;
        }
        if let Ok(mut ctx) = self.write_lock.lock() {
            let _ = Minigraf::do_checkpoint(&self.fact_storage, &mut ctx);
        }
    }
}

// ─── Fact size validation (moved to WAL serialization) ────────────────────────

// ─── Minigraf ─────────────────────────────────────────────────────────────────

/// The primary embedded graph database handle.
///
/// `Minigraf` is cheap to clone — all clones share the same underlying database.
///
/// # File-backed usage
/// ```no_run
/// # #[cfg(not(target_arch = "wasm32"))] {
/// use minigraf::db::Minigraf;
///
/// let db = Minigraf::open("mydb.graph").unwrap();
/// db.execute(r#"(transact [[:alice :person/name "Alice"]])"#).unwrap();
/// # }
/// ```
///
/// # In-memory usage
/// ```
/// use minigraf::db::Minigraf;
///
/// let db = Minigraf::in_memory().unwrap();
/// db.execute(r#"(transact [[:alice :person/name "Alice"]])"#).unwrap();
/// ```
///
/// # Fact Size Limit (file-backed databases only)
///
/// Each fact persisted to a `.graph` file must serialise to at most
/// 4 080 bytes (the per-page capacity limit).
///
/// In practice, `Value::String` content is limited to roughly **3 900–4 000 bytes**
/// depending on entity and attribute name lengths.
///
/// Facts that exceed this limit are rejected at insertion time with a descriptive
/// error. This check does **not** apply to `Minigraf::in_memory()`.
///
/// ## Workarounds for large payloads
///
/// - **External blob reference** — store the payload in a file or object store
///   and record its path, URL, or content-addressed hash as a `Value::String`:
///   ```text
///   (transact [[:doc123 :blob/sha256 "a3f5c9..."]])
///   ```
/// - **Entity decomposition** — split large values across multiple facts using
///   a continuation-entity pattern.
/// - **In-memory database** — `Minigraf::in_memory()` has no fact size limit
///   and is suitable for workloads that do not require persistence.
#[derive(Clone)]
pub struct Minigraf {
    inner: Arc<Inner>,
}

impl Minigraf {
    // ── Constructors ─────────────────────────────────────────────────────────

    /// Open or create a file-backed database with default options.
    ///
    /// A sidecar WAL file (`<path>.wal`) is created alongside the main file.
    /// Any existing WAL from a previous crash is replayed automatically.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be opened, the header is corrupt,
    /// or WAL replay fails.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open(path: impl AsRef<Path>) -> Result<Self, MinigrafError> {
        Self::open_with_options(path, OpenOptions::default())
    }

    /// Open or create a file-backed database with custom options.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be opened, the header is corrupt,
    /// or WAL replay fails.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_with_options(
        path: impl AsRef<Path>,
        opts: OpenOptions,
    ) -> Result<Self, MinigrafError> {
        Self::open_with_options_inner(path, opts).map_err(MinigrafError::from)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn open_with_options_inner(path: impl AsRef<Path>, opts: OpenOptions) -> Result<Self> {
        let db_path = path.as_ref().to_path_buf();

        // Open the main .graph file
        let backend = FileBackend::open_with(&db_path, opts.allow_unlocked)?;
        let pfs = PersistentFactStorage::new(backend, opts.page_cache_size)?;

        // Share the fact storage
        let fact_storage = pfs.storage().clone();

        // Derive WAL path: "<db_path>.wal"
        let wal_path = Self::wal_path_for(&db_path);

        // Replay any existing WAL entries before opening the writer
        let has_wal = crate::wal::wal_exists(&wal_path)?;
        let wal_entry_count = if has_wal {
            Self::replay_wal(&wal_path, &fact_storage, &pfs)?
        } else {
            0
        };

        // Open the WAL file only if it already exists from a previous session.
        // Otherwise, create it lazily on the first write.
        let wal = if has_wal {
            WalWriter::open_or_create(&wal_path, opts.synchronous)?
        } else {
            WalWriter::closed(opts.synchronous)
        };

        let ctx = WriteContext::File {
            pfs,
            wal,
            db_path,
            wal_entry_count,
        };

        Ok(Minigraf {
            inner: Arc::new(Inner {
                fact_storage,
                rules: Arc::new(RwLock::new(RuleRegistry::new())),
                functions: Arc::new(RwLock::new(FunctionRegistry::with_builtins())),
                write_lock: Mutex::new(ctx),
                options: opts,
            }),
        })
    }

    /// Create an in-memory database (no WAL, no persistence). Suitable for tests and REPL.
    ///
    /// # Errors
    ///
    /// Returns an error if the in-memory storage backend fails to initialise.
    pub fn in_memory() -> Result<Self, MinigrafError> {
        Self::in_memory_with_options(OpenOptions::default())
    }

    /// Create an in-memory database with custom options.
    ///
    /// Note: WAL-related options are ignored for in-memory databases, as is
    /// `page_cache_size` (see [`OpenOptions::page_cache_size`]).
    ///
    /// # Errors
    ///
    /// Returns an error if the in-memory storage backend fails to initialise.
    pub fn in_memory_with_options(opts: OpenOptions) -> Result<Self, MinigrafError> {
        Self::in_memory_with_options_inner(opts).map_err(MinigrafError::from)
    }

    fn in_memory_with_options_inner(opts: OpenOptions) -> Result<Self> {
        let backend = MemoryBackend::new();
        let pfs = PersistentFactStorage::new(backend, memory_page_cache_capacity(&opts))?;
        let fact_storage = pfs.storage().clone();

        // For in-memory databases we don't need the PFS beyond initialisation;
        // we just use the shared FactStorage directly.
        drop(pfs);

        Ok(Minigraf {
            inner: Arc::new(Inner {
                fact_storage,
                rules: Arc::new(RwLock::new(RuleRegistry::new())),
                functions: Arc::new(RwLock::new(FunctionRegistry::with_builtins())),
                write_lock: Mutex::new(WriteContext::Memory),
                options: opts,
            }),
        })
    }

    // ── WAL replay helper ────────────────────────────────────────────────────

    /// Replay any WAL entries that are newer than the main file's checkpoint.
    ///
    /// Returns the number of entries replayed (used to seed `wal_entry_count`).
    #[cfg(not(target_arch = "wasm32"))]
    fn replay_wal(
        wal_path: &Path,
        fact_storage: &FactStorage,
        pfs: &PersistentFactStorage<FileBackend>,
    ) -> Result<usize> {
        let mut reader = crate::wal::WalReader::open(wal_path)?;
        let entries = reader.read_entries()?;
        let last_checkpointed = pfs.last_checkpointed_tx_count();

        let mut replayed = 0;
        for entry in &entries {
            if entry.tx_count <= last_checkpointed {
                // Already present in the main file; skip.
                continue;
            }
            let _ = fact_storage.load_facts(entry.facts.iter().cloned())?;
            fact_storage.raise_tx_counter(entry.tx_count);
            #[allow(clippy::arithmetic_side_effects)]
            {
                replayed += 1;
            }
        }

        // A fact can carry a higher number than its entry in a malformed WAL.
        fact_storage.restore_tx_counter()?;

        Ok(replayed)
    }

    // ── Execute ──────────────────────────────────────────────────────────────

    /// Execute a Datalog command as a self-contained implicit transaction.
    ///
    /// For file-backed databases, the WAL entry is written **before** facts are
    /// applied to the in-memory store. A successful return means the facts are in
    /// both the WAL and the in-memory store; a crash after this call returns will
    /// replay the facts on next open.
    ///
    /// If the WAL write fails, an error is returned and the in-memory store is
    /// left unchanged. The WAL may then end in a partial entry, so later writes
    /// through this handle fail with WAL-007 until the database is reopened or
    /// a [`checkpoint`](Self::checkpoint) succeeds; reads keep working. Whether
    /// the failed transaction is durable is unknown: after a reopen it is there
    /// in full or not at all.
    ///
    /// Returns `Err` if called from the same thread that holds an active
    /// `WriteTransaction` (use `tx.execute()` instead).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - A `WriteTransaction` is already active on **this thread** (deadlock prevention).
    /// - Parsing fails.
    /// - Execution fails.
    /// - WAL write fails (file-backed databases).
    pub fn execute(&self, input: &str) -> Result<QueryResult, MinigrafError> {
        self.execute_inner(input).map_err(MinigrafError::from)
    }

    fn execute_inner(&self, input: &str) -> Result<QueryResult> {
        // Detect same-thread reentrant write (would deadlock on the Mutex).
        if is_write_tx_active() {
            bail_coded!(ErrorCode::Int001);
        }

        let cmd = parse_datalog_command(input)?;
        if let DatalogCommand::Query(q) = &cmd {
            reject_unbound_slots(q)?;
        }

        // Determine if this is a read-only command (query only).
        // Rule registration is treated as a write because it mutates the shared RuleRegistry.
        let is_write = matches!(
            cmd,
            DatalogCommand::Transact(_) | DatalogCommand::Retract(_) | DatalogCommand::Rule(_)
        );

        if is_write {
            let mut ctx = self
                .inner
                .write_lock
                .lock()
                .map_err(|_| err_coded!(ErrorCode::Api001))?;

            // Handle write commands with correct WAL-first ordering for Transact/Retract:
            // 1. Materialize facts (no storage mutation yet)
            // 2. Allocate tx_count + tx_id and stamp facts
            // 3. Write WAL entry FIRST — if this fails, FactStorage is unchanged
            // 4. Apply facts to shared FactStorage
            // For Rule registration: acquire lock to serialize rule changes, no WAL needed
            let (stamped, is_retract) = match &cmd {
                DatalogCommand::Transact(tx) => (Minigraf::materialize_transaction(tx)?, false),
                DatalogCommand::Retract(tx) => (Minigraf::materialize_retraction(tx)?, true),
                DatalogCommand::Rule(_) => {
                    // Rule registration: execute while holding write_lock to serialize
                    // rule registry changes (no WAL needed for rules)
                    let executor = DatalogExecutor::new_with_rules_and_functions(
                        self.inner.fact_storage.clone(),
                        self.inner.rules.clone(),
                        self.inner.functions.clone(),
                    );
                    return executor.execute(cmd);
                }
                _ => return Err(err_coded!(ErrorCode::Api002)),
            };

            let tx_count = self.inner.fact_storage.allocate_tx_count();
            let tx_id = crate::graph::types::tx_id_now();

            let stamped: Vec<Fact> = stamped
                .into_iter()
                .map(|mut f| {
                    f.tx_id = tx_id;
                    f.tx_count = tx_count;
                    // Fix valid_from if it was left as the sentinel
                    if f.asserted && f.valid_from == VALID_FROM_USE_TX_TIME {
                        f.valid_from = tx_id.cast_signed();
                    }
                    f
                })
                .collect();

            // WAL write includes size validation — no separate check needed.
            // Write WAL BEFORE applying to shared FactStorage.
            // If this fails, FactStorage is still unchanged — clean rollback.
            let should_checkpoint = WriteTransaction::wal_write_stamped_batch(
                &mut ctx,
                &self.inner.options,
                tx_count,
                &stamped,
            )?;

            // WAL succeeded — now apply facts to shared FactStorage, in one
            // batch so no query sees part of the transaction (#554).
            let _ = self
                .inner
                .fact_storage
                .load_facts(stamped.iter().cloned())?;

            // Trigger auto-checkpoint AFTER facts are in FactStorage so the
            // checkpoint captures the newly written facts.
            if should_checkpoint {
                Minigraf::do_checkpoint(&self.inner.fact_storage, &mut ctx)?;
            }

            // Return the same QueryResult the executor would have returned.
            if is_retract {
                Ok(QueryResult::Retracted(tx_id))
            } else {
                Ok(QueryResult::Transacted(tx_id))
            }
        } else {
            // Read-only: no lock needed
            let mut executor = DatalogExecutor::new_with_rules_and_functions(
                self.inner.fact_storage.clone(),
                self.inner.rules.clone(),
                self.inner.functions.clone(),
            );
            executor.set_limits(
                self.inner.options.max_derived_facts,
                self.inner.options.max_results,
            );
            executor.execute(cmd)
        }
    }

    // ── Explicit transaction ──────────────────────────────────────────────────

    /// Begin an explicit write transaction.
    ///
    /// Acquires the write lock; held until `commit()`, `rollback()`, or drop.
    ///
    /// # Errors
    ///
    /// Returns an error if a `WriteTransaction` is already active on **this thread**.
    pub fn begin_write(&self) -> Result<WriteTransaction<'_>, MinigrafError> {
        self.begin_write_inner().map_err(MinigrafError::from)
    }

    fn begin_write_inner(&self) -> Result<WriteTransaction<'_>> {
        if is_write_tx_active() {
            bail_coded!(ErrorCode::Int001);
        }
        let guard = self
            .inner
            .write_lock
            .lock()
            .map_err(|_| err_coded!(ErrorCode::Api001))?;
        // Set flag only after successfully acquiring the lock
        set_write_tx_active(true);
        Ok(WriteTransaction {
            guard,
            inner: &self.inner,
            pending_facts: Vec::new(),
            next_pending_tx_count: self.inner.fact_storage.current_tx_count().saturating_add(1),
            next_pending_tx_id: crate::graph::types::tx_id_now(),
            committed: false,
        })
    }

    // ── Checkpoint ───────────────────────────────────────────────────────────

    /// Manually trigger a checkpoint: flush all in-memory facts to the main file
    /// and delete the WAL sidecar.
    ///
    /// In [`SyncMode::Full`], the write syncs the WAL before applying facts
    /// in memory. In [`SyncMode::Normal`], the write appends its entry without
    /// syncing it. Syncing that WAL file also forces earlier entries to disk.
    /// A successful checkpoint syncs the main file in either mode. Reopen
    /// replays WAL entries not yet checkpointed. In 2.x a checkpoint
    /// interrupted by a crash is
    /// [not crash-atomic](https://github.com/project-minigraf/minigraf/issues/374).
    ///
    /// Cost: every checkpoint rewrites the four covering indexes after the fact
    /// pages, so it copies pages in proportion to the total index size; only the
    /// index leaves that receive new entries are decoded and re-encoded. Prefer
    /// checkpointing on a size or time budget over once per logical unit of work.
    ///
    /// No-op for in-memory databases.
    ///
    /// # Errors
    ///
    /// Returns an error if the write lock is poisoned or the checkpoint I/O fails.
    /// An automatic checkpoint can fail after the write has applied its facts
    /// in memory. A checkpoint error does not mean the write was rolled back.
    /// Check the recovered database before retrying the write.
    pub fn checkpoint(&self) -> Result<(), MinigrafError> {
        self.checkpoint_inner().map_err(MinigrafError::from)
    }

    fn checkpoint_inner(&self) -> Result<()> {
        if is_write_tx_active() {
            bail_coded!(ErrorCode::Int001);
        }
        let mut ctx = self
            .inner
            .write_lock
            .lock()
            .map_err(|_| err_coded!(ErrorCode::Api001))?;
        Self::do_checkpoint(&self.inner.fact_storage, &mut ctx)
    }

    /// Returns the current monotonic transaction counter.
    ///
    /// This is the value that `:as-of N` compares against. After a successful
    /// [`execute`](Self::execute) that returns [`QueryResult::Transacted`] or
    /// [`QueryResult::Retracted`], this reflects the count of that transaction.
    ///
    /// Starts at 0 for a new database and increments once per `transact`/`retract` call,
    /// regardless of how many facts the batch contains.
    pub fn current_tx_count(&self) -> u64 {
        self.inner.fact_storage.current_tx_count()
    }

    /// Every stored fact version, in insertion order.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn all_facts(&self) -> Vec<Fact> {
        self.inner.fact_storage.get_all_facts().unwrap()
    }

    /// Internal checkpoint logic (operates on an already-held write-lock guard).
    fn do_checkpoint(_fact_storage: &FactStorage, ctx: &mut WriteContext) -> Result<()> {
        match ctx {
            WriteContext::Memory => {
                // No-op for in-memory databases.
            }
            #[cfg(not(target_arch = "wasm32"))]
            WriteContext::File {
                pfs,
                wal,
                db_path,
                wal_entry_count,
            } => {
                // Skip the save if nothing to flush.
                //
                // `wal_entry_count` is non-zero when this handle has made writes *or*
                // replayed WAL entries on open (crash-recovery path). `pfs.is_dirty()`
                // catches any facts marked dirty via the normal write path.
                //
                // Kernel file locking refuses a second writer (another process, or a
                // second handle in this one — #304/#314). The guard still matters where
                // the filesystem cannot lock (e.g. NFSv3 without lockd, some FUSE
                // mounts) and the caller set `allow_unlocked`.
                //
                // A WAL can still exist here with every entry already in the file
                // (a crash between a checkpoint's commit and its WAL delete, or a
                // failed delete): replay counts only the entries it applies. Each
                // of those entries is at or below the committed tx count, so
                // removing the file loses nothing (#457).
                if *wal_entry_count != 0 || pfs.is_dirty() {
                    // `force_dirty` is needed for the WAL-replay case: facts were loaded
                    // into memory during `replay_wal` but `pfs.dirty` was not set because
                    // no write path was exercised. Without it `save()` would no-op and
                    // the replayed facts would never reach the main file.
                    pfs.force_dirty();
                    pfs.save()?;
                    // Nothing is left to save, so a retry only removes the WAL.
                    *wal_entry_count = 0;
                }

                // Derive WAL path and delete the sidecar.
                wal.delete(&Self::wal_path_for(db_path))?;
            }
        }
        Ok(())
    }

    /// Parse and validate a query once. Bind slots (`$name`) are filled on
    /// each execution, before the query is planned.
    ///
    /// Returns a [`crate::query::datalog::prepared::PreparedQuery`] that can be executed
    /// many times with different bind values via
    /// [`crate::query::datalog::prepared::PreparedQuery::execute`].
    ///
    /// # Errors
    /// - Parse failure.
    /// - A bind slot appears in an attribute position (rejected at prepare time).
    /// - The command is not a `(query ...)` — `transact`, `retract`, and `rule`
    ///   are not preparable.
    pub fn prepare(
        &self,
        query_str: &str,
    ) -> Result<crate::query::datalog::prepared::PreparedQuery, MinigrafError> {
        self.prepare_inner(query_str).map_err(MinigrafError::from)
    }

    fn prepare_inner(
        &self,
        query_str: &str,
    ) -> Result<crate::query::datalog::prepared::PreparedQuery> {
        use crate::query::datalog::prepared::prepare_query;

        if is_write_tx_active() {
            bail_coded!(ErrorCode::Int001);
        }

        let cmd = parse_datalog_command(query_str)?;

        let query = match cmd {
            DatalogCommand::Query(q) => q,
            DatalogCommand::Transact(_) => {
                bail_coded!(ErrorCode::Api005);
            }
            DatalogCommand::Retract(_) => {
                bail_coded!(ErrorCode::Api006);
            }
            DatalogCommand::Rule(_) => {
                bail_coded!(ErrorCode::Api007);
            }
        };

        prepare_query(
            query,
            self.inner.fact_storage.clone(),
            self.inner.rules.clone(),
            self.inner.functions.clone(),
            (
                self.inner.options.max_derived_facts,
                self.inner.options.max_results,
            ),
        )
    }

    /// Return an interactive REPL that reads commands from stdin.
    ///
    /// The REPL borrows the database for the duration of the session.
    /// Call [`crate::repl::Repl::run`] to start the interactive loop.
    ///
    /// # Example
    /// ```no_run
    /// # use minigraf::Minigraf;
    /// let db = Minigraf::in_memory().unwrap();
    /// db.repl().run();
    /// ```
    pub fn repl(&self) -> crate::repl::Repl<'_> {
        crate::repl::Repl::new(self)
    }

    /// Compute the WAL sidecar path for a given database path.
    #[cfg(not(target_arch = "wasm32"))]
    fn wal_path_for(db_path: &Path) -> PathBuf {
        let mut p = db_path.to_path_buf();
        let name = p
            .file_name()
            .map(|n| {
                let mut s = n.to_os_string();
                s.push(".wal");
                s
            })
            .unwrap_or_else(|| std::ffi::OsString::from("db.graph.wal"));
        p.set_file_name(name);
        p
    }

    // ── Materialize helpers ───────────────────────────────────────────────────

    /// Convert a `Transaction` into a list of assertion `Fact`s (tx_id and tx_count
    /// are set to 0 as placeholders; they are assigned at commit time).
    pub(crate) fn materialize_transaction(tx: &Transaction) -> Result<Vec<Fact>> {
        use crate::query::datalog::matcher::{edn_to_entity_id, edn_to_value};
        use crate::query::datalog::types::EdnValue;

        let tx_valid_from = tx.valid_from;
        let tx_valid_to = tx.valid_to;
        let mut facts = Vec::new();

        for pattern in &tx.facts {
            let entity =
                edn_to_entity_id(&pattern.entity).map_err(|e| err_coded!(ErrorCode::Int002, e))?;

            let attr = match &pattern.attribute {
                AttributeSpec::Real(EdnValue::Keyword(k)) => k.clone(),
                AttributeSpec::Real(_) => bail_coded!(ErrorCode::Api003),
                AttributeSpec::Pseudo(_) => bail_coded!(ErrorCode::Api004),
            };

            let value =
                edn_to_value(&pattern.value).map_err(|e| err_coded!(ErrorCode::Int003, e))?;

            let valid_from = pattern
                .valid_from
                .or(tx_valid_from)
                .unwrap_or(VALID_FROM_USE_TX_TIME);
            let valid_to = pattern
                .valid_to
                .or(tx_valid_to)
                .unwrap_or(VALID_TIME_FOREVER);

            facts.push(Fact::with_valid_time(
                entity, attr, value, 0, 0, valid_from, valid_to,
            ));
        }

        Ok(facts)
    }

    /// Convert a `Transaction` into a list of retraction `Fact`s.
    pub(crate) fn materialize_retraction(tx: &Transaction) -> Result<Vec<Fact>> {
        use crate::query::datalog::matcher::{edn_to_entity_id, edn_to_value};
        use crate::query::datalog::types::EdnValue;

        let mut facts = Vec::new();

        for pattern in &tx.facts {
            let entity =
                edn_to_entity_id(&pattern.entity).map_err(|e| err_coded!(ErrorCode::Int002, e))?;

            let attr = match &pattern.attribute {
                AttributeSpec::Real(EdnValue::Keyword(k)) => k.clone(),
                AttributeSpec::Real(_) => bail_coded!(ErrorCode::Api003),
                AttributeSpec::Pseudo(_) => bail_coded!(ErrorCode::Api004),
            };

            let value =
                edn_to_value(&pattern.value).map_err(|e| err_coded!(ErrorCode::Int003, e))?;

            let mut f = Fact::retract(entity, attr, value, 0);
            f.tx_count = 0;
            facts.push(f);
        }

        Ok(facts)
    }

    // ── UDF registration ─────────────────────────────────────────────────────

    /// Register a custom aggregate function.
    ///
    /// `Acc` is any `Send + 'static` type that serves as the accumulator.
    /// It is type-erased internally. The function is usable in both `:find`
    /// grouping position and `:over` (window) position.
    ///
    /// # Errors
    ///
    /// Returns an error if `name` is already registered (built-in or UDF)
    /// or the function registry lock is poisoned.
    ///
    /// # Example
    /// ```
    /// # use minigraf::db::Minigraf;
    /// # use minigraf::Value;
    /// let db = Minigraf::in_memory().unwrap();
    /// db.register_aggregate(
    ///     "mysum",
    ///     || 0i64,
    ///     |acc: &mut i64, v: &Value| { if let Value::Integer(i) = v { *acc += i; } },
    ///     |acc: &i64, _n: usize| Value::Integer(*acc),
    /// ).unwrap();
    /// ```
    pub fn register_aggregate<Acc>(
        &self,
        name: &str,
        init: impl Fn() -> Acc + Send + Sync + 'static,
        step: impl Fn(&mut Acc, &Value) + Send + Sync + 'static,
        finalise: impl Fn(&Acc, usize) -> Value + Send + Sync + 'static,
    ) -> Result<(), MinigrafError>
    where
        Acc: Any + Send + 'static,
    {
        self.register_aggregate_inner(name, init, step, finalise)
            .map_err(MinigrafError::from)
    }

    fn register_aggregate_inner<Acc>(
        &self,
        name: &str,
        init: impl Fn() -> Acc + Send + Sync + 'static,
        step: impl Fn(&mut Acc, &Value) + Send + Sync + 'static,
        finalise: impl Fn(&Acc, usize) -> Value + Send + Sync + 'static,
    ) -> Result<()>
    where
        Acc: Any + Send + 'static,
    {
        let init_boxed: Arc<dyn Fn() -> Box<dyn Any + Send> + Send + Sync> =
            Arc::new(move || Box::new(init()) as Box<dyn Any + Send>);
        let step_boxed: UdfStepFn = Arc::new(move |acc, v| {
            // `init_boxed` always creates `Box<Acc>`, so downcast is infallible.
            if let Some(typed_acc) = acc.downcast_mut::<Acc>() {
                step(typed_acc, v);
            }
        });
        let finalise_boxed: UdfFinaliseFn = Arc::new(move |acc, n| {
            acc.downcast_ref::<Acc>()
                .map(|typed_acc| finalise(typed_acc, n))
                .unwrap_or(Value::Null)
        });

        let desc = AggregateDesc {
            impl_: AggImpl::Udf(UdfOps {
                init: init_boxed,
                step: step_boxed,
                finalise: finalise_boxed,
            }),
            is_builtin: false,
        };
        self.inner
            .functions
            .write()
            .map_err(|_| err_coded!(ErrorCode::Api008))?
            .register_aggregate_desc(name.to_string(), desc)
    }

    /// Register a custom single-argument filter predicate.
    ///
    /// The predicate is usable in `[(name? ?var)]` `:where` clauses.
    ///
    /// # Errors
    ///
    /// Returns an error if `name` is already registered (built-in or UDF)
    /// or the function registry lock is poisoned.
    ///
    /// # Example
    /// ```
    /// # use minigraf::db::Minigraf;
    /// # use minigraf::Value;
    /// let db = Minigraf::in_memory().unwrap();
    /// db.register_predicate(
    ///     "email?",
    ///     |v: &Value| matches!(v, Value::String(s) if s.contains('@')),
    /// ).unwrap();
    /// ```
    pub fn register_predicate(
        &self,
        name: &str,
        f: impl Fn(&Value) -> bool + Send + Sync + 'static,
    ) -> Result<(), MinigrafError> {
        self.register_predicate_inner(name, f)
            .map_err(MinigrafError::from)
    }

    fn register_predicate_inner(
        &self,
        name: &str,
        f: impl Fn(&Value) -> bool + Send + Sync + 'static,
    ) -> Result<()> {
        let desc = PredicateDesc {
            f: Arc::new(f),
            is_builtin: false,
        };
        self.inner
            .functions
            .write()
            .map_err(|_| err_coded!(ErrorCode::Api008))?
            .register_predicate_desc(name.to_string(), desc)
    }
}

// ─── WriteTransaction ─────────────────────────────────────────────────────────

/// An explicit write transaction. Holds the write lock for its lifetime.
///
/// # Usage
/// ```no_run
/// use minigraf::db::Minigraf;
///
/// let db = Minigraf::in_memory().unwrap();
/// let mut tx = db.begin_write().unwrap();
/// tx.execute(r#"(transact [[:alice :person/name "Alice"]])"#).unwrap();
/// tx.execute(r#"(transact [[:alice :person/age 30]])"#).unwrap();
/// tx.commit().unwrap();
/// ```
///
/// Dropping without committing performs an implicit rollback.
pub struct WriteTransaction<'a> {
    guard: MutexGuard<'a, WriteContext>,
    inner: &'a Inner,
    /// Facts buffered in this transaction (not yet committed to FactStorage).
    pending_facts: Vec<Fact>,
    /// Synthetic tx_count assigned to the next staged write batch.
    next_pending_tx_count: u64,
    /// Synthetic tx_id seed used to keep staged writes monotonic.
    next_pending_tx_id: TxId,
    /// Set to `true` after a successful `commit()` to suppress rollback in `Drop`.
    committed: bool,
}

impl<'a> WriteTransaction<'a> {
    /// Execute a Datalog command within this transaction.
    ///
    /// - **Writes** (transact / retract): buffered in-memory; not durable until `commit()`.
    ///   Returns `Ok(QueryResult::Ok)` immediately (not `Transacted`/`Retracted`).
    /// - **Reads** (query): see committed facts in `FactStorage` **plus** all facts
    ///   buffered in this transaction (read-your-own-writes).
    /// - **Rules**: registered immediately into the shared rule registry.
    ///
    /// # Errors
    ///
    /// Returns an error if parsing or execution fails.
    pub fn execute(&mut self, input: &str) -> Result<QueryResult, MinigrafError> {
        self.execute_inner(input).map_err(MinigrafError::from)
    }

    fn execute_inner(&mut self, input: &str) -> Result<QueryResult> {
        let cmd = parse_datalog_command(input)?;

        match cmd {
            DatalogCommand::Transact(tx) => {
                self.stage_pending_facts(Minigraf::materialize_transaction(&tx)?);
                Ok(QueryResult::Ok)
            }
            DatalogCommand::Retract(tx) => {
                self.stage_pending_facts(Minigraf::materialize_retraction(&tx)?);
                Ok(QueryResult::Ok)
            }
            DatalogCommand::Query(ref q) => {
                reject_unbound_slots(q)?;
                self.execute_read_command(cmd)
            }
            DatalogCommand::Rule(rule) => self.execute_rule_command(rule),
        }
    }

    fn execute_read_command(&self, cmd: DatalogCommand) -> Result<QueryResult> {
        if self.pending_facts.is_empty() {
            let mut executor = DatalogExecutor::new_with_rules_and_functions(
                self.inner.fact_storage.clone(),
                self.inner.rules.clone(),
                self.inner.functions.clone(),
            );
            executor.set_limits(
                self.inner.options.max_derived_facts,
                self.inner.options.max_results,
            );
            return executor.execute(cmd);
        }

        let merged_facts = self.merged_query_facts()?;
        let mut executor = DatalogExecutor::new_from_facts_with_rules_and_functions(
            merged_facts,
            self.pending_read_now_floor(),
            self.inner.rules.clone(),
            self.inner.functions.clone(),
        );
        executor.set_limits(
            self.inner.options.max_derived_facts,
            self.inner.options.max_results,
        );
        executor.execute(cmd)
    }

    fn execute_rule_command(
        &self,
        rule: crate::query::datalog::types::Rule,
    ) -> Result<QueryResult> {
        let mut executor = DatalogExecutor::new_with_rules_and_functions(
            self.inner.fact_storage.clone(),
            self.inner.rules.clone(),
            self.inner.functions.clone(),
        );
        executor.set_limits(
            self.inner.options.max_derived_facts,
            self.inner.options.max_results,
        );
        executor.execute(DatalogCommand::Rule(rule))
    }

    /// Stage buffered facts with stable synthetic read metadata.
    fn stage_pending_facts(&mut self, facts: Vec<Fact>) {
        let staged_tx_id = std::cmp::max(crate::graph::types::tx_id_now(), self.next_pending_tx_id);
        let staged_tx_count = self.next_pending_tx_count;

        self.pending_facts.extend(facts.into_iter().map(|mut fact| {
            fact.tx_id = staged_tx_id;
            fact.tx_count = staged_tx_count;
            fact
        }));

        self.next_pending_tx_id = staged_tx_id.saturating_add(1);
        self.next_pending_tx_count = self.next_pending_tx_count.saturating_add(1);
    }

    /// Commit this transaction atomically.
    ///
    /// All buffered facts are stamped with a single `tx_count` / `tx_id`, then
    /// the WAL entry is written and fsynced **before** any fact is applied to the
    /// shared `FactStorage`.  This guarantees that if the WAL write fails the
    /// database is left completely unchanged (clean rollback — no cleanup needed).
    ///
    /// # Errors
    ///
    /// Returns an error if the WAL write or fact application fails.
    pub fn commit(self) -> Result<(), MinigrafError> {
        self.commit_inner().map_err(MinigrafError::from)
    }

    fn commit_inner(mut self) -> Result<()> {
        let facts_to_commit = std::mem::take(&mut self.pending_facts);

        if !facts_to_commit.is_empty() {
            let tx_count = self.inner.fact_storage.allocate_tx_count();
            let tx_id = crate::graph::types::tx_id_now();

            // Stamp facts with tx_id and tx_count
            let stamped: Vec<Fact> = facts_to_commit
                .into_iter()
                .map(|mut f| {
                    f.tx_id = tx_id;
                    f.tx_count = tx_count;
                    // Fix valid_from if it was left as the sentinel (placeholder for "use tx time")
                    if f.valid_from == VALID_FROM_USE_TX_TIME && f.asserted {
                        f.valid_from = tx_id.cast_signed();
                    }
                    f
                })
                .collect();

            // WAL write includes size validation — no separate check needed.

            // Write WAL entry FIRST — if this fails, no facts have been applied
            // to shared FactStorage, so the database remains in a clean state.
            let should_checkpoint = Self::wal_write_stamped_batch(
                &mut self.guard,
                &self.inner.options,
                tx_count,
                &stamped,
            )?;

            // WAL succeeded — now apply facts to shared FactStorage, in one
            // batch so no query sees part of the transaction (#554).
            let _ = self.inner.fact_storage.load_facts(stamped)?;

            // Trigger auto-checkpoint AFTER facts are in FactStorage so the
            // checkpoint captures the newly written facts.
            if should_checkpoint {
                Minigraf::do_checkpoint(&self.inner.fact_storage, &mut self.guard)?;
            }
        }

        self.committed = true;
        set_write_tx_active(false);
        Ok(())
    }

    /// Write a pre-stamped batch of facts to the WAL.
    ///
    /// Accepts an already-computed `tx_count` and `facts` slice.
    /// Called while the write lock is held.
    ///
    /// Returns `true` if an auto-checkpoint should be triggered.  The caller is
    /// responsible for applying facts to `FactStorage` **before** triggering the
    /// checkpoint, so that the checkpoint captures the newly written facts.
    #[allow(unused_variables)]
    fn wal_write_stamped_batch(
        ctx: &mut WriteContext,
        opts: &OpenOptions,
        tx_count: u64,
        facts: &[Fact],
    ) -> Result<bool> {
        match ctx {
            WriteContext::Memory => Ok(false),
            #[cfg(not(target_arch = "wasm32"))]
            WriteContext::File {
                pfs,
                wal,
                db_path,
                wal_entry_count,
            } => {
                // Lazily open the file unless a failed append still blocks writes.
                if wal.needs_open() {
                    let wal_path = Minigraf::wal_path_for(db_path);
                    *wal = WalWriter::open_or_create(&wal_path, opts.synchronous)?;
                }

                wal.append_entry(tx_count, facts)?;
                pfs.mark_dirty();
                *wal_entry_count = wal_entry_count.saturating_add(1);

                Ok(*wal_entry_count >= opts.wal_checkpoint_threshold)
            }
        }
    }

    /// Explicitly roll back the transaction. Also happens implicitly on drop.
    pub fn rollback(mut self) {
        self.pending_facts.clear();
        self.committed = true; // Suppress rollback in Drop
        set_write_tx_active(false);
    }

    /// Build a merged fact snapshot for transactional reads.
    ///
    /// Pending facts still carry `VALID_FROM_USE_TX_TIME` for assertions where no
    /// explicit `valid_from` was supplied (the sentinel is left intact so `commit()`
    /// can stamp it with the real commit timestamp).  We resolve it here using each
    /// fact's own staged `tx_id` so transactional queries see a coherent valid-time.
    fn merged_query_facts(&self) -> Result<Arc<[Fact]>> {
        let committed = self.inner.fact_storage.get_all_facts()?;
        let mut merged =
            Vec::with_capacity(committed.len().saturating_add(self.pending_facts.len()));
        merged.extend(committed);
        merged.extend(self.pending_facts.iter().cloned().map(|mut f| {
            if f.asserted && f.valid_from == VALID_FROM_USE_TX_TIME {
                f.valid_from = f.tx_id.cast_signed();
            }
            f
        }));
        Ok(Arc::from(merged))
    }

    /// Return the read-time floor implied by pending facts only.
    fn pending_read_now_floor(&self) -> Option<i64> {
        self.pending_facts
            .iter()
            .map(|fact| fact.tx_id.cast_signed())
            .max()
    }
}

impl Drop for WriteTransaction<'_> {
    fn drop(&mut self) {
        if !self.committed {
            // Implicit rollback: pending facts are simply discarded.
            // No changes were made to the shared FactStorage during buffering,
            // so no cleanup is required there.
            self.pending_facts.clear();
            set_write_tx_active(false);
        }
    }
}

// ─── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    // ── repl factory ────────────────────────────────────────────────────────

    #[test]
    fn repl_constructed_from_db() {
        let db = Minigraf::in_memory().unwrap();
        let _repl = db.repl();
    }

    // ── in_memory basic ─────────────────────────────────────────────────────

    #[test]
    fn test_in_memory_no_wal_file() {
        let db = Minigraf::in_memory().unwrap();

        db.execute(r#"(transact [[:alice :person/name "Alice"]])"#)
            .unwrap();
        db.execute(r#"(transact [[:alice :person/age 30]])"#)
            .unwrap();

        let facts = db.inner.fact_storage.get_asserted_facts().unwrap();
        assert_eq!(facts.len(), 2, "expected 2 facts after 2 transacts");
    }

    #[test]
    fn test_in_memory_page_cache_size_ignored() {
        // In-memory databases never consult the page cache (`MemoryBackend`
        // serves every read/write directly from RAM), so `page_cache_size`
        // must be ignored and the underlying `PageCache` always constructed
        // with zero capacity — regardless of what the caller requests. This
        // mirrors exactly what `Minigraf::in_memory_with_options` does.
        let opts = OpenOptions::default().page_cache_size(4096);
        let pfs =
            PersistentFactStorage::new(MemoryBackend::new(), memory_page_cache_capacity(&opts))
                .unwrap();
        assert_eq!(pfs.page_cache_capacity(), 0);
    }

    // ── begin_write / commit ─────────────────────────────────────────────────

    #[test]
    fn test_begin_write_commit_facts_visible() {
        let db = Minigraf::in_memory().unwrap();

        {
            let mut tx = db.begin_write().unwrap();
            tx.execute(r#"(transact [[:alice :person/name "Alice"]])"#)
                .unwrap();
            tx.execute(r#"(transact [[:alice :person/age 30]])"#)
                .unwrap();
            tx.commit().unwrap();
        }

        let facts = db.inner.fact_storage.get_asserted_facts().unwrap();
        assert_eq!(facts.len(), 2, "committed facts must be visible");
    }

    // ── begin_write / rollback ────────────────────────────────────────────────

    #[test]
    fn test_begin_write_rollback_no_facts_visible() {
        let db = Minigraf::in_memory().unwrap();

        {
            let mut tx = db.begin_write().unwrap();
            tx.execute(r#"(transact [[:alice :person/name "Alice"]])"#)
                .unwrap();
            tx.rollback();
        }

        let facts = db.inner.fact_storage.get_asserted_facts().unwrap();
        assert_eq!(facts.len(), 0, "rolled-back facts must not be visible");
    }

    // ── drop without commit = rollback ────────────────────────────────────────

    #[test]
    fn test_drop_without_commit_is_rollback() {
        let db = Minigraf::in_memory().unwrap();

        {
            let mut tx = db.begin_write().unwrap();
            tx.execute(r#"(transact [[:alice :person/name "Alice"]])"#)
                .unwrap();
            // tx dropped here without commit
        }

        let facts = db.inner.fact_storage.get_asserted_facts().unwrap();
        assert_eq!(facts.len(), 0, "dropped transaction must act as rollback");
    }

    // ── read-your-own-writes ──────────────────────────────────────────────────

    #[test]
    fn test_write_transaction_read_your_own_writes() {
        let db = Minigraf::in_memory().unwrap();

        let mut tx = db.begin_write().unwrap();
        tx.execute(r#"(transact [[:alice :person/name "Alice"]])"#)
            .unwrap();

        // Query within the same transaction should see the buffered fact.
        let result = tx
            .execute(r#"(query [:find ?name :where [?e :person/name ?name]])"#)
            .unwrap();

        match result {
            QueryResult::QueryResults { results, .. } => {
                assert_eq!(results.len(), 1, "buffered fact must be visible in query");
            }
            _ => panic!("expected QueryResults"),
        }

        tx.commit().unwrap();
    }

    #[test]
    fn test_write_transaction_query_with_pending_retraction_and_assertion() {
        let db = Minigraf::in_memory().unwrap();
        db.execute(r#"(transact [[:alice :person/name "Alice"] [:alice :person/age 30]])"#)
            .unwrap();

        let mut tx = db.begin_write().unwrap();
        tx.execute(r#"(retract [[:alice :person/age 30]])"#)
            .unwrap();
        tx.execute(r#"(transact [[:alice :person/age 31]])"#)
            .unwrap();

        let result = tx
            .execute(r#"(query [:find ?age :where [:alice :person/age ?age]])"#)
            .unwrap();

        match result {
            QueryResult::QueryResults { results, .. } => {
                assert_eq!(results.len(), 1, "should see only one visible age");
                assert_eq!(results[0][0], Value::Integer(31));
            }
            _ => panic!("expected QueryResults"),
        }
    }

    #[test]
    fn test_write_transaction_pending_retraction_only_hides_committed_fact() {
        let db = Minigraf::in_memory().unwrap();
        db.execute(r#"(transact [[:alice :person/age 30]])"#)
            .unwrap();

        let mut tx = db.begin_write().unwrap();
        tx.execute(r#"(retract [[:alice :person/age 30]])"#)
            .unwrap();

        let result = tx
            .execute(r#"(query [:find ?age :where [:alice :person/age ?age]])"#)
            .unwrap();

        match result {
            QueryResult::QueryResults { results, .. } => {
                assert_eq!(
                    results.len(),
                    0,
                    "retracted committed fact must not be visible"
                );
            }
            _ => panic!("expected QueryResults"),
        }
    }

    #[test]
    fn test_write_transaction_rule_query_with_pending_write() {
        let db = Minigraf::in_memory().unwrap();
        db.execute("(rule [(reachable ?x ?y) [?x :edge ?y]])")
            .unwrap();
        db.execute("(rule [(reachable ?x ?y) [?x :edge ?z] (reachable ?z ?y)])")
            .unwrap();
        db.execute("(transact [[:a :edge :b]])").unwrap();

        let mut tx = db.begin_write().unwrap();
        tx.execute("(transact [[:b :edge :c]])").unwrap();

        let result = tx
            .execute("(query [:find ?y :where (reachable :a ?y)])")
            .unwrap();

        match result {
            QueryResult::QueryResults { results, .. } => {
                assert!(
                    results
                        .iter()
                        .any(|row| row[0] == Value::Keyword(":c".to_string())),
                    "rule query should see pending edge"
                );
            }
            _ => panic!("expected QueryResults"),
        }
    }

    #[test]
    fn test_write_transaction_pending_metadata_is_stable_across_reads() {
        use chrono::{SecondsFormat, Utc};
        use std::time::Duration;

        let db = Minigraf::in_memory().unwrap();
        let mut tx = db.begin_write().unwrap();
        tx.execute(r#"(transact [[:alice :person/age 30]])"#)
            .unwrap();

        let first = tx
            .execute(
                r#"(query [:find ?tx ?tc ?vf :any-valid-time :where [:alice :person/age ?age] [:alice :db/tx-id ?tx] [:alice :db/tx-count ?tc] [:alice :db/valid-from ?vf]])"#,
            )
            .unwrap();
        std::thread::sleep(Duration::from_millis(3));
        let second = tx
            .execute(
                r#"(query [:find ?tx ?tc ?vf :any-valid-time :where [:alice :person/age ?age] [:alice :db/tx-id ?tx] [:alice :db/tx-count ?tc] [:alice :db/valid-from ?vf]])"#,
            )
            .unwrap();

        let (first_row, tx_id) = match &first {
            QueryResult::QueryResults { results, .. } => {
                assert_eq!(results.len(), 1);
                let row = results[0].clone();
                let tx_id = match row[0] {
                    Value::Integer(i) => i,
                    _ => panic!("expected tx id integer"),
                };
                assert_eq!(row[1], Value::Integer(1));
                assert_eq!(row[2], Value::Integer(tx_id));
                (row, tx_id)
            }
            _ => panic!("expected QueryResults"),
        };

        match second {
            QueryResult::QueryResults {
                results: second_results,
                ..
            } => {
                assert_eq!(second_results.len(), 1);
                assert_eq!(first_row, second_results[0]);
            }
            _ => panic!("expected QueryResults"),
        }

        tx.execute(r#"(transact [[:alice :person/age 31]])"#)
            .unwrap();

        let future_tx_id = tx_id as u64 + 60_000;
        let future_fact = Fact::with_valid_time(
            uuid::Uuid::new_v4(),
            ":future/marker".to_string(),
            Value::Integer(99),
            future_tx_id,
            1,
            future_tx_id.cast_signed(),
            VALID_TIME_FOREVER,
        );
        db.inner.fact_storage.load_fact(future_fact).unwrap();

        let as_of_timestamp = chrono::DateTime::<Utc>::from_timestamp_millis(tx_id)
            .unwrap()
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let as_of_query = format!(
            r#"(query [:find ?age :as-of "{}" :where [:alice :person/age ?age]])"#,
            as_of_timestamp
        );
        let as_of_result = tx.execute(&as_of_query).unwrap();

        match as_of_result {
            QueryResult::QueryResults { results, .. } => {
                assert_eq!(results.len(), 1);
                assert_eq!(results[0][0], Value::Integer(30));
            }
            _ => panic!("expected QueryResults"),
        }

        let future_query = tx
            .execute(r#"(query [:find ?v :where [?e :future/marker ?v]])"#)
            .unwrap();
        match future_query {
            QueryResult::QueryResults { results, .. } => {
                assert_eq!(
                    results.len(),
                    0,
                    "future committed facts must not become visible from pending-only floor"
                );
            }
            _ => panic!("expected QueryResults"),
        }
    }

    // ── thread-local flag: same-thread reentrant error ────────────────────────

    #[test]
    fn test_same_thread_reentrant_write_returns_error() {
        let db = Minigraf::in_memory().unwrap();

        let _tx = db.begin_write().unwrap();

        // While _tx is active, db.execute() on the same thread should fail fast.
        let err = db
            .execute(r#"(transact [[:bob :person/name "Bob"]])"#)
            .unwrap_err();

        assert_eq!(err.code(), "INT-001");
    }

    #[test]
    fn test_same_thread_reentrant_begin_write_returns_error() {
        let db = Minigraf::in_memory().unwrap();

        let _tx = db.begin_write().unwrap();

        // While _tx is active, begin_write() on the same thread should fail fast
        // (INT-001, same code as the execute()-path reentrancy check above).
        let Err(err) = db.begin_write() else {
            panic!("expected begin_write() to fail");
        };

        assert_eq!(err.code(), "INT-001");
    }

    // ── API-001: write lock poisoned ───────────────────────────────────────────

    #[test]
    fn test_write_lock_poisoned_returns_api001() {
        let db = Minigraf::in_memory().unwrap();

        // Poison the write-lock mutex by panicking while holding it.
        let poison_db = db.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = poison_db.inner.write_lock.lock().unwrap();
            panic!("intentionally poisoning the write lock for a test");
        }));

        let err = db
            .execute(r#"(transact [[:bob :person/name "Bob"]])"#)
            .unwrap_err();
        assert_eq!(err.code(), "API-001");

        let Err(err) = db.begin_write() else {
            panic!("expected begin_write() to fail");
        };
        assert_eq!(err.code(), "API-001");

        let err = db.checkpoint().unwrap_err();
        assert_eq!(err.code(), "API-001");
    }

    // ── API-005/006/007: only query commands can be prepared ──────────────────

    #[test]
    fn test_prepare_transact_returns_api005() {
        let db = Minigraf::in_memory().unwrap();
        let err = db
            .prepare(r#"(transact [[:bob :person/name "Bob"]])"#)
            .unwrap_err();
        assert_eq!(err.code(), "API-005");
    }

    #[test]
    fn test_prepare_retract_returns_api006() {
        let db = Minigraf::in_memory().unwrap();
        let err = db
            .prepare(r#"(retract [[:bob :person/name "Bob"]])"#)
            .unwrap_err();
        assert_eq!(err.code(), "API-006");
    }

    #[test]
    fn test_prepare_rule_returns_api007() {
        let db = Minigraf::in_memory().unwrap();
        let err = db
            .prepare("(rule [(ancestor ?x ?y) [?x :parent ?y]])")
            .unwrap_err();
        assert_eq!(err.code(), "API-007");
    }

    // ── API-008: function registry lock poisoned ───────────────────────────────

    #[test]
    fn test_function_registry_lock_poisoned_returns_api008() {
        use crate::graph::types::Value;

        let db = Minigraf::in_memory().unwrap();

        let poison_db = db.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = poison_db.inner.functions.write().unwrap();
            panic!("intentionally poisoning the function registry lock for a test");
        }));

        let err = db
            .register_predicate("always_true", |_: &Value| true)
            .unwrap_err();
        assert_eq!(err.code(), "API-008");
    }

    // ── thread-local flag cleared after commit ────────────────────────────────

    #[test]
    fn test_thread_local_flag_cleared_after_commit() {
        let db = Minigraf::in_memory().unwrap();

        {
            let mut tx = db.begin_write().unwrap();
            tx.execute(r#"(transact [[:alice :person/name "Alice"]])"#)
                .unwrap();
            tx.commit().unwrap();
        }

        // After commit, begin_write should succeed again on the same thread.
        let result = db.begin_write();
        assert!(
            result.is_ok(),
            "begin_write must succeed after commit clears the flag"
        );
        result.unwrap().rollback();
    }

    // ── thread-local flag cleared after rollback ──────────────────────────────

    #[test]
    fn test_thread_local_flag_cleared_after_rollback() {
        let db = Minigraf::in_memory().unwrap();

        {
            let tx = db.begin_write().unwrap();
            tx.rollback();
        }

        let result = db.begin_write();
        assert!(
            result.is_ok(),
            "begin_write must succeed after rollback clears the flag"
        );
        result.unwrap().rollback();
    }

    // ── thread-local flag cleared after drop ─────────────────────────────────

    #[test]
    fn test_thread_local_flag_cleared_after_drop() {
        let db = Minigraf::in_memory().unwrap();

        {
            let mut tx = db.begin_write().unwrap();
            tx.execute(r#"(transact [[:alice :person/name "Alice"]])"#)
                .unwrap();
            // dropped here without commit
        }

        let result = db.begin_write();
        assert!(
            result.is_ok(),
            "begin_write must succeed after drop clears the flag"
        );
        result.unwrap().rollback();
    }

    // ── in-memory checkpoint is a no-op ──────────────────────────────────────

    #[test]
    fn test_in_memory_checkpoint_is_noop() {
        let db = Minigraf::in_memory().unwrap();
        db.execute(r#"(transact [[:alice :person/name "Alice"]])"#)
            .unwrap();
        // Should not error
        db.checkpoint().unwrap();
        // Facts should still be present
        let facts = db.inner.fact_storage.get_asserted_facts().unwrap();
        assert_eq!(facts.len(), 1);
    }

    // ── file-backed: open_with_options custom threshold ───────────────────────

    #[test]
    fn test_open_with_options_custom_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.graph");

        let opts = OpenOptions {
            wal_checkpoint_threshold: 5,
            page_cache_size: 256,
            max_derived_facts: 100_000,
            max_results: 1_000_000,
            allow_unlocked: false,
            synchronous: SyncMode::Full,
        };
        let db = Minigraf::open_with_options(&path, opts).unwrap();
        assert_eq!(db.inner.options.wal_checkpoint_threshold, 5);
    }

    #[test]
    fn test_sync_mode_defaults_to_full() {
        assert_eq!(
            OpenOptions::default().synchronous,
            SyncMode::Full,
            "default sync mode"
        );
    }

    #[test]
    fn test_sync_mode_builder_sets_normal() {
        let opts = OpenOptions::new().synchronous(SyncMode::Normal);
        assert_eq!(
            opts.synchronous,
            SyncMode::Normal,
            "builder should set Normal"
        );
    }

    // ── file-backed: normal sync mode survives checkpoint and reopen ─────────────

    #[test]
    fn test_normal_sync_mode_survives_checkpoint_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.graph");

        {
            let db = OpenOptions::new()
                .synchronous(SyncMode::Normal)
                .path(&path)
                .open()
                .unwrap();
            db.execute(r#"(transact [[:alice :name "Alice"]])"#)
                .unwrap();
            db.execute(r#"(transact [[:bob :name "Bob"]])"#).unwrap();
            db.checkpoint().unwrap();
        }

        let db = Minigraf::open(&path).unwrap();
        let facts = db.inner.fact_storage.get_asserted_facts().unwrap();
        assert_eq!(
            facts.len(),
            2,
            "both facts should survive checkpoint + reopen under Normal sync mode"
        );
    }

    // ── Both file-backed WalWriter calls use the selected sync mode ──

    /// #476: an in-memory handle under the `usize::MAX` sentinel closes
    /// without a checkpoint and without touching any file storage.
    #[test]
    fn test_max_threshold_in_memory_drop() {
        let db = Minigraf::in_memory_with_options(
            OpenOptions::new().wal_checkpoint_threshold(usize::MAX),
        )
        .unwrap();
        db.execute("(transact [[:e0 :a0 1]])").unwrap();
        assert_eq!(db.current_tx_count(), 1, "write applied");
        drop(db);
    }

    #[test]
    fn test_normal_sync_mode_reaches_both_wal_writer_call_sites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.graph");

        {
            // Lazy-reopen call site (wal_write_stamped_batch): opened here because
            // no .wal file exists yet, so open_with_options leaves the file closed and
            // the first write creates it lazily.
            let opts = OpenOptions {
                synchronous: SyncMode::Normal,
                wal_checkpoint_threshold: usize::MAX,
                ..OpenOptions::default()
            };
            let db = opts.path(&path).open().unwrap();
            db.execute(r#"(transact [[:alice :name "Alice"]])"#)
                .unwrap();

            let ctx = db.inner.write_lock.lock().unwrap();
            match &*ctx {
                WriteContext::File { wal, .. } => {
                    assert_eq!(
                        wal.sync_mode(),
                        Some(SyncMode::Normal),
                        "lazy-reopen call site should honor opts.synchronous"
                    );
                }
                WriteContext::Memory => panic!("expected file-backed WriteContext"),
            }
            drop(ctx);
            // Handle drops here without checkpointing: wal_checkpoint_threshold ==
            // usize::MAX suppresses both auto-checkpoint and the close-time
            // checkpoint in `Inner::drop`, so the .wal file survives on disk.
        }

        let wal_path = {
            let mut p = path.as_os_str().to_owned();
            p.push(".wal");
            std::path::PathBuf::from(p)
        };
        assert!(
            wal_path.exists(),
            "WAL file must survive the drop of a Normal-sync, MAX-threshold handle"
        );

        // Initial-open call site (open_with_options): the .wal file already
        // exists on disk from the previous block, so the writer opens the
        // WAL eagerly instead of lazily on first write.
        let db = OpenOptions::new()
            .synchronous(SyncMode::Normal)
            .path(&path)
            .open()
            .unwrap();

        let ctx = db.inner.write_lock.lock().unwrap();
        match &*ctx {
            WriteContext::File { wal, .. } => {
                assert_eq!(
                    wal.sync_mode(),
                    Some(SyncMode::Normal),
                    "initial-open call site should honor opts.synchronous"
                );
            }
            WriteContext::Memory => panic!("expected file-backed WriteContext"),
        }
    }

    // ── failed commit leaves database unchanged ───────────────────────────────

    #[test]
    #[cfg(unix)] // directory-as-WAL trick is Unix-specific; skipped on Windows
    fn test_failed_commit_leaves_database_unchanged() {
        fn count_results(result: QueryResult) -> usize {
            match result {
                QueryResult::QueryResults { results, .. } => results.len(),
                _ => 0,
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.graph");
        let wal_path = {
            let mut p = db_path.as_os_str().to_owned();
            p.push(".wal");
            std::path::PathBuf::from(p)
        };

        // Open file-backed db and commit one fact so the main file + WAL both exist
        let db = Minigraf::open(&db_path).unwrap();
        db.execute("(transact [[:alice :name \"Alice\"]])").unwrap();

        // Checkpoint: flushes Alice to the main file, closes and deletes the WAL.
        // After this, the next commit will try to create a new WAL file at wal_path.
        db.checkpoint().unwrap();
        assert!(!wal_path.exists(), "WAL must be gone after checkpoint");

        // Place a directory at the WAL path so WalWriter::open_or_create() fails
        // with EISDIR when it tries to open the path for writing.
        std::fs::create_dir(&wal_path).unwrap();

        // Begin a transaction and buffer a fact
        let mut tx = db.begin_write().unwrap();
        tx.execute("(transact [[:bob :name \"Bob\"]])").unwrap();

        // Commit should fail because the WAL path is now a directory
        let result = tx.commit();

        // Restore the directory so tempdir cleanup works
        std::fs::remove_dir(&wal_path).unwrap();

        assert!(
            result.is_err(),
            "commit should fail when WAL path is a directory"
        );

        // Bob must NOT be visible (failed commit must not apply facts)
        let n = count_results(
            db.execute("(query [:find ?name :where [?e :name ?name]])")
                .unwrap(),
        );
        assert_eq!(
            n, 1,
            "only Alice should be visible; Bob's failed commit must be rolled back"
        );
    }

    // ── #513: a failed WAL append ─────────────────────────────────────────────

    /// #1047: an open that cannot read the WAL fails and leaves both files as
    /// they were, whether the read is replay's or the writer's own scan.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_failed_wal_read_loses_no_transaction() {
        use crate::wal::fail_wal_read;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("read.graph");
        let wal = dir.path().join("read.graph.wal");
        let open = || {
            OpenOptions::new()
                .wal_checkpoint_threshold(usize::MAX)
                .path(&path)
                .open()
        };
        let facts = |db: &Minigraf| {
            let facts = db.inner.fact_storage.get_all_facts().unwrap();
            let mut counts: Vec<_> = facts
                .iter()
                .map(|f| (f.tx_count, f.attribute.clone()))
                .collect();
            counts.sort();
            counts
        };
        let db = open().unwrap();
        db.execute("(transact [[:x :a 1]])").unwrap();
        db.execute("(transact [[:x :b 2] [:x :c 3]])").unwrap();
        drop(db);
        let committed = [(1, ":a"), (2, ":b"), (2, ":c")].map(|(n, a)| (n, a.to_string()));
        let graph_bytes = std::fs::read(&path).unwrap();
        let wal_bytes = std::fs::read(&wal).unwrap();

        // One existence check, then for each scan three reads for an entry, two
        // for a fact and one at the end of the file.
        let reads = 27;
        fail_wal_read(Some(reads));
        drop(open().unwrap());
        assert_eq!(fail_wal_read(None), Some(0), "reads in an open");
        for at in 0..reads {
            fail_wal_read(Some(at));
            let opened = open();
            assert_eq!(fail_wal_read(None), None, "read {at} was reached");
            assert!(opened.is_err(), "read {at} failed but the open did not");
            assert!(std::fs::read(&wal).unwrap() == wal_bytes, "read {at}");
            assert!(std::fs::read(&path).unwrap() == graph_bytes, "read {at}");
            assert_eq!(facts(&open().unwrap()), committed, "read {at}");
        }
    }

    /// #1047: a checkpoint that cannot tell whether the WAL exists has not
    /// removed it, so a handle whose append failed keeps refusing writes.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_failed_wal_check_keeps_refusing_writes() {
        check_failed_wal_cleanup(|db| {
            crate::wal::fail_wal_read(Some(0));
            assert_eq!(db.checkpoint().map_err(|e| e.code()), Err("INT-000"));
            assert_eq!(crate::wal::fail_wal_read(None), None);
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_failed_wal_deletion_keeps_refusing_writes() {
        check_failed_wal_cleanup(|db| {
            crate::wal::fail_next_delete();
            assert_eq!(db.checkpoint().map_err(|e| e.code()), Err("WAL-006"));
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn check_failed_wal_cleanup(fail_checkpoint: impl Fn(&Minigraf)) {
        let dir = tempfile::tempdir().unwrap();
        // Without and with an earlier entry for the checkpoint to save.
        for earlier in [0, 1] {
            let path = dir.path().join(format!("check{earlier}.graph"));
            let db = Minigraf::open(&path).unwrap();
            let transact = |attribute: &str| {
                db.execute(&format!("(transact [[:x {attribute} 1]])"))
                    .map(|_| ())
                    .map_err(|e| e.code())
            };
            let mut expected = Vec::new();
            if earlier == 1 {
                transact(":earlier").unwrap();
                expected.push(":earlier");
            }
            crate::wal::tear_next_append(9);
            assert_eq!(transact(":torn"), Err("INT-000"));
            fail_checkpoint(&db);
            let wal_path = Minigraf::wal_path_for(&path);
            assert!(wal_path.try_exists().unwrap());
            assert_eq!(transact(":refused"), Err("WAL-007"), "{earlier} earlier");

            // The size, because Windows refuses to read a locked file. Another
            // save would append a fact page.
            let size = || std::fs::metadata(&path).unwrap().len();
            let saved = size();
            db.checkpoint().unwrap();
            assert!(!wal_path.try_exists().unwrap());
            assert_eq!(size(), saved, "only the WAL goes, {earlier} earlier");
            transact(":later").unwrap();
            expected.push(":later");
            check_reopened_facts(db, &path, &expected);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_failed_wal_deletion_allows_writes_after_a_healthy_append() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("healthy.graph");
        let db = OpenOptions::new()
            .wal_checkpoint_threshold(usize::MAX)
            .path(&path)
            .open()
            .unwrap();
        db.execute("(transact [[:x :earlier 1]])").unwrap();
        crate::wal::fail_next_delete();
        assert_eq!(db.checkpoint().map_err(|e| e.code()), Err("WAL-006"));
        db.execute("(transact [[:x :later 2]])").unwrap();
        check_reopened_facts(db, &path, &[":earlier", ":later"]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn check_reopened_facts(db: Minigraf, path: &Path, expected: &[&str]) {
        let facts = db.all_facts();
        let attributes: Vec<_> = facts.iter().map(|f| f.attribute.as_str()).collect();
        assert_eq!(attributes, expected);
        drop(db);
        assert!(Minigraf::open(path).unwrap().all_facts() == facts);
    }

    /// A WAL append that fails part-way leaves its transaction unapplied and
    /// refuses later writes with WAL-007, so nothing lands after the partial
    /// entry. A checkpoint deletes the WAL and writes work again.
    #[test]
    fn test_failed_wal_append_refuses_writes_until_checkpoint() {
        fn names(db: &Minigraf) -> usize {
            match db
                .execute("(query [:find ?n :where [?e :name ?n]])")
                .unwrap()
            {
                QueryResult::QueryResults { results, .. } => results.len(),
                _ => 0,
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.graph");
        let db = Minigraf::open(&db_path).unwrap();
        db.execute("(transact [[:a :name \"A\"]])").unwrap();

        crate::wal::tear_next_append(9);
        db.execute("(transact [[:b :name \"B\"]])")
            .expect_err("the torn append fails");
        assert_eq!(names(&db), 1, "the failed transaction is not applied");

        let err = db
            .execute("(transact [[:c :name \"C\"]])")
            .expect_err("later writes are refused");
        assert_eq!(err.code(), "WAL-007");
        let mut tx = db.begin_write().unwrap();
        tx.execute("(transact [[:c :name \"C\"]])").unwrap();
        assert_eq!(tx.commit().unwrap_err().code(), "WAL-007");
        assert_eq!(names(&db), 1);

        db.checkpoint().unwrap();
        db.execute("(transact [[:d :name \"D\"]])").unwrap();
        assert_eq!(names(&db), 2);
        drop(db);
        let db = Minigraf::open(&db_path).unwrap();
        assert_eq!(names(&db), 2, "A and D survive reopen");
    }

    // ── file-backed: checkpoint deletes WAL and updates main file ─────────────

    #[test]
    fn test_file_backed_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.graph");
        let wal_path = dir.path().join("test.graph.wal");

        {
            let db = Minigraf::open(&path).unwrap();
            db.execute(r#"(transact [[:alice :person/name "Alice"]])"#)
                .unwrap();

            // WAL should exist before checkpoint
            assert!(wal_path.exists(), "WAL must exist after a write");

            db.checkpoint().unwrap();

            // WAL should be deleted after checkpoint
            assert!(!wal_path.exists(), "WAL must be deleted after checkpoint");
        }

        // Reopen after first handle is dropped (releases file lock)
        let db2 = Minigraf::open(&path).unwrap();
        let facts = db2.inner.fact_storage.get_asserted_facts().unwrap();
        assert_eq!(facts.len(), 1, "facts must survive checkpoint");
    }

    #[test]
    fn test_materialize_transaction_non_keyword_real_attr_error() {
        // Exercises db.rs line 576: Real(_) bail! in materialize_transaction (non-keyword Real attr)
        use crate::query::datalog::types::EdnValue;
        use crate::query::datalog::types::{Pattern, Transaction};
        let tx = Transaction {
            facts: vec![Pattern::new(
                EdnValue::Keyword(":alice".to_string()),
                EdnValue::Integer(42), // Real(Integer) — not a keyword
                EdnValue::Integer(0),
            )],
            valid_from: None,
            valid_to: None,
        };
        let r = Minigraf::materialize_transaction(&tx);
        let err: crate::error::MinigrafError = r.unwrap_err().into();
        assert_eq!(err.code(), "API-003");
    }

    #[test]
    fn test_materialize_retraction_non_keyword_real_attr_error() {
        // Exercises db.rs line 613: Real(_) bail! in materialize_retraction (non-keyword Real attr)
        use crate::query::datalog::types::EdnValue;
        use crate::query::datalog::types::{Pattern, Transaction};
        let tx = Transaction {
            facts: vec![Pattern::new(
                EdnValue::Keyword(":alice".to_string()),
                EdnValue::String("not-a-keyword".to_string()), // Real(String) — not a keyword
                EdnValue::Integer(0),
            )],
            valid_from: None,
            valid_to: None,
        };
        let r = Minigraf::materialize_retraction(&tx);
        let err: crate::error::MinigrafError = r.unwrap_err().into();
        assert_eq!(err.code(), "API-003");
    }

    #[test]
    fn test_materialize_transaction_pseudo_attr_error() {
        // Exercises db.rs line ~577: Pseudo(_) bail! in materialize_transaction
        use crate::query::datalog::types::EdnValue;
        use crate::query::datalog::types::{Pattern, PseudoAttr, Transaction};
        let tx = Transaction {
            facts: vec![Pattern::pseudo(
                EdnValue::Keyword(":alice".to_string()),
                PseudoAttr::ValidFrom,
                EdnValue::Integer(0),
            )],
            valid_from: None,
            valid_to: None,
        };
        let r = Minigraf::materialize_transaction(&tx);
        let err: crate::error::MinigrafError = r.unwrap_err().into();
        assert_eq!(err.code(), "API-004");
    }

    #[test]
    fn test_materialize_retraction_pseudo_attr_error() {
        // Exercises db.rs line ~614: Pseudo(_) bail! in materialize_retraction
        use crate::query::datalog::types::EdnValue;
        use crate::query::datalog::types::{Pattern, PseudoAttr, Transaction};
        let tx = Transaction {
            facts: vec![Pattern::pseudo(
                EdnValue::Keyword(":alice".to_string()),
                PseudoAttr::TxCount,
                EdnValue::Integer(0),
            )],
            valid_from: None,
            valid_to: None,
        };
        let r = Minigraf::materialize_retraction(&tx);
        let err: crate::error::MinigrafError = r.unwrap_err().into();
        assert_eq!(err.code(), "API-004");
    }

    #[test]
    fn test_materialize_transaction_invalid_entity_returns_int002() {
        use crate::query::datalog::types::EdnValue;
        use crate::query::datalog::types::{Pattern, Transaction};
        let tx = Transaction {
            facts: vec![Pattern::new(
                EdnValue::Boolean(true), // not resolvable to an entity id
                EdnValue::Keyword(":person/name".to_string()),
                EdnValue::String("Alice".to_string()),
            )],
            valid_from: None,
            valid_to: None,
        };
        let r = Minigraf::materialize_transaction(&tx);
        let err: crate::error::MinigrafError = r.unwrap_err().into();
        assert_eq!(err.code(), "INT-002");
    }

    #[test]
    fn test_materialize_retraction_invalid_entity_returns_int002() {
        use crate::query::datalog::types::EdnValue;
        use crate::query::datalog::types::{Pattern, Transaction};
        let tx = Transaction {
            facts: vec![Pattern::new(
                EdnValue::Boolean(true),
                EdnValue::Keyword(":person/name".to_string()),
                EdnValue::String("Alice".to_string()),
            )],
            valid_from: None,
            valid_to: None,
        };
        let r = Minigraf::materialize_retraction(&tx);
        let err: crate::error::MinigrafError = r.unwrap_err().into();
        assert_eq!(err.code(), "INT-002");
    }

    #[test]
    fn test_materialize_transaction_invalid_value_returns_int003() {
        use crate::query::datalog::types::EdnValue;
        use crate::query::datalog::types::{Pattern, Transaction};
        let tx = Transaction {
            facts: vec![Pattern::new(
                EdnValue::Keyword(":alice".to_string()),
                EdnValue::Keyword(":person/tags".to_string()),
                EdnValue::Vector(vec![]), // not a storable Value
            )],
            valid_from: None,
            valid_to: None,
        };
        let r = Minigraf::materialize_transaction(&tx);
        let err: crate::error::MinigrafError = r.unwrap_err().into();
        assert_eq!(err.code(), "INT-003");
    }

    #[test]
    fn test_materialize_retraction_invalid_value_returns_int003() {
        use crate::query::datalog::types::EdnValue;
        use crate::query::datalog::types::{Pattern, Transaction};
        let tx = Transaction {
            facts: vec![Pattern::new(
                EdnValue::Keyword(":alice".to_string()),
                EdnValue::Keyword(":person/tags".to_string()),
                EdnValue::Vector(vec![]),
            )],
            valid_from: None,
            valid_to: None,
        };
        let r = Minigraf::materialize_retraction(&tx);
        let err: crate::error::MinigrafError = r.unwrap_err().into();
        assert_eq!(err.code(), "INT-003");
    }

    // ── begin_write flag not leaked on lock failure ────────────────────────────────

    #[test]
    fn test_begin_write_flag_not_leaked_on_lock_failure() {
        // This test verifies that the thread-local flag is not set if lock acquisition fails.
        // We can't easily simulate lock failure in normal test, but we can verify the
        // flag is correctly managed: set after lock acquired, cleared on drop.

        let db = Minigraf::in_memory().unwrap();

        // Normal flow: begin_write succeeds, flag should be set
        {
            let _tx = db.begin_write().unwrap();
            assert!(
                is_write_tx_active(),
                "flag should be set during active transaction"
            );
        }
        // After drop, flag should be cleared
        assert!(
            !is_write_tx_active(),
            "flag should be cleared after transaction ends"
        );

        // Multiple sequential transactions should work
        {
            let _tx = db.begin_write().unwrap();
        }
        assert!(
            !is_write_tx_active(),
            "flag should be cleared after second transaction"
        );

        {
            let _tx = db.begin_write().unwrap();
        }
        assert!(
            !is_write_tx_active(),
            "flag should be cleared after third transaction"
        );
    }

    // ── query complexity limits ───────────────────────────────────────────────────

    #[test]
    fn test_max_derived_facts_limit_enforced() {
        // Recursive rule will derive many facts
        // Low limit should trigger error
        let low_opts = OpenOptions::default()
            .max_derived_facts(5)
            .max_results(1_000_000);
        let db_low = Minigraf::in_memory_with_options(low_opts).unwrap();

        // Add base edges in a chain
        db_low.execute("(transact [[:a :edge :b] [:b :edge :c] [:c :edge :d] [:d :edge :e] [:e :edge :f]])").unwrap();

        // Register recursive rule
        db_low
            .execute(r#"(rule [(reachable ?x ?y) [?x :edge ?y]])"#)
            .unwrap();
        db_low
            .execute(r#"(rule [(reachable ?x ?y) [?x :edge ?z] (reachable ?z ?y)])"#)
            .unwrap();

        let result = db_low.execute("(query [:find ?to :where (reachable :a ?to)])");
        assert!(
            result.is_err(),
            "Query should fail with max_derived_facts limit"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("derived") || err_msg.contains("limit"),
            "Error should mention derived facts limit, got: {}",
            err_msg
        );

        // Same query with higher limit should succeed
        let high_opts = OpenOptions::default()
            .max_derived_facts(100_000)
            .max_results(1_000_000);
        let db_high = Minigraf::in_memory_with_options(high_opts).unwrap();

        db_high.execute("(transact [[:a :edge :b] [:b :edge :c] [:c :edge :d] [:d :edge :e] [:e :edge :f]])").unwrap();
        db_high
            .execute(r#"(rule [(reachable ?x ?y) [?x :edge ?y]])"#)
            .unwrap();
        db_high
            .execute(r#"(rule [(reachable ?x ?y) [?x :edge ?z] (reachable ?z ?y)])"#)
            .unwrap();

        let result = db_high.execute("(query [:find ?to :where (reachable :a ?to)])");
        assert!(result.is_ok(), "Query should succeed with higher limit");
    }

    #[test]
    fn test_per_query_max_derived_facts_via_execute() {
        let db = OpenOptions::new()
            .max_derived_facts(1_000_000)
            .open_memory()
            .unwrap();

        db.execute("(rule [(reachable ?x ?y) [?x :edge ?y]])")
            .unwrap();
        db.execute("(rule [(reachable ?x ?z) [?x :edge ?y] (reachable ?y ?z)])")
            .unwrap();
        db.execute(r#"(transact [[:a :edge :b] [:b :edge :c]])"#)
            .unwrap();

        // Per-query limit of 1 — too tight, must fail
        let result =
            db.execute("(query [:find ?x ?y :where (reachable ?x ?y) :max-derived-facts 1])");
        assert!(result.is_err(), "per-query limit of 1 should fail");

        // Per-query limit of 1M — should succeed
        let result =
            db.execute("(query [:find ?x ?y :where (reachable ?x ?y) :max-derived-facts 1000000])");
        assert!(result.is_ok(), "per-query limit of 1M should succeed");

        // No per-query limit — should fall back to OpenOptions default (1M) and succeed
        let result = db.execute("(query [:find ?x ?y :where (reachable ?x ?y)])");
        assert!(
            result.is_ok(),
            "no per-query limit should use database default"
        );
    }

    #[test]
    fn test_per_query_max_results_via_execute() {
        let db = Minigraf::in_memory().unwrap();
        db.execute(r#"(transact [[:a :v 1] [:b :v 2] [:c :v 3]])"#)
            .unwrap();

        // Confirms the field parses cleanly and the query succeeds
        let result = db.execute("(query [:find ?e :where [?e :v ?v] :max-results 1])");
        assert!(
            result.is_ok(),
            "query with :max-results should parse and execute"
        );
    }

    // ── read-only handle drop must not modify the file ────────────────────────

    #[test]
    fn test_readonly_handle_drop_does_not_modify_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.graph");

        // Write a fact and checkpoint so the main file is clean and WAL is gone.
        {
            let db = Minigraf::open(&path).unwrap();
            db.execute(r#"(transact [[:alice :person/name "Alice"]])"#)
                .unwrap();
            db.checkpoint().unwrap();
        }

        // db2 is opened with the standard read-write constructor — there is no
        // dedicated read-only open API.  The fix being tested is behavioral:
        // Drop must not checkpoint when no writes were made on this handle.
        let meta_before = std::fs::metadata(&path).unwrap();
        let len_before = meta_before.len();

        // Open a second handle, do a read-only query, then drop it.
        {
            let db2 = Minigraf::open(&path).unwrap();
            let result = db2
                .execute(r#"(query [:find ?name :where [?e :person/name ?name]])"#)
                .unwrap();
            match result {
                QueryResult::QueryResults { results, .. } => {
                    assert_eq!(results.len(), 1, "Alice must be visible");
                }
                _ => panic!("expected QueryResults"),
            }
            // db2 dropped here — Drop must NOT write to the file
        }

        // File must be byte-for-byte identical (same size).
        let meta_after = std::fs::metadata(&path).unwrap();
        assert_eq!(
            meta_after.len(),
            len_before,
            "file size must not change after read-only handle drop"
        );
    }

    #[test]
    fn test_allow_unlocked_defaults_to_false() {
        assert!(!OpenOptions::default().allow_unlocked);
    }

    #[test]
    fn test_allow_unlocked_builder_sets_the_field() {
        assert!(OpenOptions::default().allow_unlocked(true).allow_unlocked);
    }

    /// `allow_unlocked` does not override a held lock. It applies only when
    /// the filesystem does not support locking.
    #[test]
    fn test_allow_unlocked_does_not_bypass_a_live_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("allow_unlocked.graph");

        let first = Minigraf::open(&path).unwrap();
        let opts = OpenOptions::default().allow_unlocked(true);
        assert!(
            Minigraf::open_with_options(&path, opts).is_err(),
            "allow_unlocked must not bypass a lock that is actually held"
        );
        drop(first);
    }
}

// ─── WASI smoke test ─────────────────────────────────────────────────────────
// Gated to target_os = "wasi" only. Regular #[test] works here because
// cargo test --target wasm32-wasip1 uses Wasmtime as the runner
// (CARGO_TARGET_WASM32_WASIP1_RUNNER). Not gated on target_arch = "wasm32"
// because the browser target (wasm32-unknown-unknown) requires
// #[wasm_bindgen_test] instead, which is a separate harness.
#[cfg(all(target_os = "wasi", test))]
mod wasi_tests {
    use crate::db::Minigraf;
    use crate::query::datalog::executor::QueryResult;

    #[test]
    fn in_memory_smoke() {
        let db = Minigraf::in_memory().expect("open in-memory db");
        db.execute("(transact [[:e1 :name \"hello\"]])")
            .expect("transact");
        let r = db
            .execute("(query [:find ?e :where [?e :name _]])")
            .expect("query");
        match r {
            QueryResult::QueryResults { results, .. } => {
                assert!(!results.is_empty());
            }
            _ => panic!("expected QueryResults"),
        }
    }
}
