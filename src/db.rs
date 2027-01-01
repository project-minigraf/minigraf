//! Public `Minigraf` facade with `WriteTransaction` and `OpenOptions`.
//!
//! This module provides the primary user-facing API for Minigraf:
//! - `Minigraf::open()` / `Minigraf::in_memory()` for database creation
//! - `Minigraf::execute()` for implicit (self-contained) transactions
//! - `Minigraf::begin_write()` / `WriteTransaction` for explicit transactions
//! - `Minigraf::checkpoint()` for manual WAL compaction

pub(crate) mod update;

use crate::graph::types::{Fact, TxId};

/// Sentinel value used in `materialize_transaction` to signal "no explicit `valid_from`
/// was provided; use the transaction timestamp at commit time."
///
/// `i64::MIN` is chosen because it is not a representable Unix millisecond timestamp
/// in any practical context, avoiding the collision that `0` would have with the Unix
/// epoch (1970-01-01T00:00:00Z), which is a legitimate `valid_from` value.
pub(crate) const VALID_FROM_USE_TX_TIME: i64 = i64::MIN;
use crate::cursor::Cursor;
use crate::error::{ErrorCode, MinigrafError, bail_coded, err_coded};
use crate::graph::FactStorage;
use crate::graph::storage::Snapshot;
use crate::graph::types::Value;
use crate::overrides::{Overridable, check_overrides};
use crate::query::datalog::evaluator::{DEFAULT_MAX_DERIVED_FACTS, DEFAULT_MAX_ITERATIONS};
use crate::query::datalog::executor::DatalogExecutor;
use crate::query::datalog::executor::QueryResult;
use crate::query::datalog::functions::{Functions, UdfError, udf_aggregate, udf_predicate};
use crate::query::datalog::parser::parse_datalog_command;
use crate::query::datalog::parser::statement::{self, Kind};
use crate::query::datalog::prepared::reject_unbound_slots;
use crate::query::datalog::rules::RuleRegistry;
use crate::query::datalog::types::DatalogCommand;
use crate::storage::backend::MemoryBackend;
#[cfg(not(target_arch = "wasm32"))]
use crate::storage::backend::file::{FileBackend, LockMode};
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

/// The begin thread of a database's open [`OwnedWriteTransaction`] (#824).
///
/// The borrowed transaction's thread-local flag cannot follow a transaction
/// that moves between threads, so an owned one records the thread that
/// began it here, per database, until it finishes. The calls a borrowed
/// transaction refuses on its thread (`INT-001`) are refused on this one.
/// The mutex is only ever held to read or set the id.
#[derive(Default)]
pub(crate) struct TxOwner {
    thread: Mutex<Option<std::thread::ThreadId>>,
}

impl TxOwner {
    /// Whether the current thread began this database's open owned
    /// transaction.
    fn held_here(&self) -> bool {
        let current = std::thread::current().id();
        *self
            .thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            == Some(current)
    }

    fn set(&self, thread: Option<std::thread::ThreadId>) {
        *self
            .thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = thread;
    }

    /// Fail with `INT-001` on a thread with an open transaction on this
    /// database: a borrowed one (any database, as before #824) or an owned
    /// one it began.
    pub(crate) fn refuse_reentry(&self) -> Result<()> {
        if is_write_tx_active() || self.held_here() {
            bail_coded!(ErrorCode::Int001);
        }
        Ok(())
    }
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
/// The database's mode is set at open; one `WriteTransaction` can choose its
/// own with [`TxOptions::synchronous`] and [`Minigraf::begin_write_with`].
/// A `Full` commit syncs the whole WAL, so it also makes earlier `Normal`
/// commits durable.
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
    /// A checkpoint's cost follows the facts written since the last one, not the
    /// size of the database (see [`Minigraf::checkpoint`]), and durability does not
    /// depend on it: the WAL is crash-durable. Lower values keep the WAL and reopen
    /// time small; higher values batch more facts per checkpoint.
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
    ///
    /// Every read of a committed page goes through this cache, including on a
    /// [`read_only`](Self::read_only) handle. A tool that reads the whole file
    /// can keep it resident with `file_size / 4096` pages.
    pub page_cache_size: usize,
    /// Maximum facts the rules of one query may derive in total; the
    /// database's own facts do not count. Defaults to 1_000_000. Stops a
    /// runaway recursive rule with `INT-020`; it never limits returned rows.
    pub max_derived_facts: usize,
    /// Deprecated alias of [`max_derived_facts`](Self::max_derived_facts):
    /// the lower of the two applies (#553). Defaults to `usize::MAX`, no
    /// limit of its own, so it can lower the limit but not raise it; raise
    /// `max_derived_facts` instead. It never limited returned rows.
    #[deprecated(
        since = "3.0.0",
        note = "use `max_derived_facts`; the lower of the two applies"
    )]
    pub max_results: usize,
    /// The most rounds one stratum of a rule query may run (#861). Defaults
    /// to 1,000,000, the same as [`max_derived_facts`](Self::max_derived_facts):
    /// a stratum only starts another round after deriving a new fact, so at
    /// the defaults the derived-facts limit is reached first. A stratum
    /// still deriving facts after this many rounds fails with `INT-020`;
    /// `0` fails every rule query. Overridden per query by
    /// `:max-iterations N`.
    pub max_iterations: usize,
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
    ///
    /// One `WriteTransaction` can use the other mode: see
    /// [`TxOptions::synchronous`] and [`Minigraf::begin_write_with`].
    pub synchronous: SyncMode,
    /// Open the database read-only. Defaults to `false`.
    ///
    /// Nothing done through the handle writes to the `.graph` file or its WAL:
    /// a missing file is an error (`STG-042`) rather than created, a WAL left
    /// by a previous session is applied in memory but not checkpointed or
    /// deleted, and a format v7 file is read into memory instead of migrated.
    /// The handle shows the same data a read-write open would.
    ///
    /// The file is locked in shared mode, so any number of read-only handles,
    /// in this process or others, can hold it at once; a read-write open
    /// excludes them and they exclude it (`STG-025`/`STG-026`).
    ///
    /// `transact`, `retract`, [`Minigraf::begin_write`],
    /// [`Minigraf::checkpoint`] and [`Minigraf::rebuild_indexes`] fail with
    /// `API-014`. Queries, cursors, [`Minigraf::fact_log`],
    /// [`Minigraf::verify`] and rule registration (which lives in memory) work.
    pub read_only: bool,
    /// The most bytes one query may hold, or `usize::MAX` (the default) for
    /// no limit (#549).
    ///
    /// A query that would hold more fails with `QRY-012` instead, and frees
    /// what it held; the database and other queries are unaffected. Each
    /// operator that keeps state — a hash join's build side, a negation or
    /// `or` table, a distinct set, the groups of an aggregate, the rows of
    /// a window, the facts a rule query derives, and the query's entity and
    /// ident ids — counts an estimate of its bytes per entry, the same on
    /// every platform. Rows passing between operators are not counted, and
    /// neither is the answer [`Minigraf::execute`] collects; read a large
    /// answer through [`Minigraf::query`]. `0` fails any query that keeps
    /// state.
    pub query_memory_limit: usize,
    /// The most facts a transaction holds in memory on a file database, and
    /// so its chunk size (#550). Defaults to 65,536.
    ///
    /// A transaction whose facts would pass it is *large*: it writes them a
    /// chunk at a time into the file's index trees and commits as a
    /// checkpoint, with no WAL entry, so its memory stays at one chunk
    /// whatever its size. At 1M facts the default held 40–55 MiB; 16,384
    /// held under 10 MiB but took up to twice as long when the facts were
    /// spread over many entities. A large transaction's `tx_id` is the time
    /// it became large.
    ///
    /// Kept between 1 and 1,000,000 (the most facts one WAL entry holds). In-memory
    /// databases never write chunks; a statement is still read a chunk at a
    /// time.
    ///
    /// One `WriteTransaction` can use another size: see
    /// [`TxOptions::chunk_facts`] and [`Minigraf::begin_write_with`].
    pub transaction_chunk_facts: usize,
    /// The query keywords that may override this database's settings (#862).
    /// Defaults to [`Overridable::DEFAULTS`], every keyword that could
    /// override a setting before the list existed.
    ///
    /// A query using a keyword the list leaves out fails with `API-025`
    /// before it runs, from [`Minigraf::execute`], [`Minigraf::query`],
    /// [`Minigraf::prepare`] and [`WriteTransaction::execute`]. The list is
    /// not stored in the file: each open sets it. See
    /// [`OpenOptions::allow_overrides`](Self::allow_overrides) for setting it.
    pub allow_overrides: Vec<Overridable>,
}

#[allow(deprecated)] // `max_results`, kept as an alias until it is removed
impl Default for OpenOptions {
    fn default() -> Self {
        OpenOptions {
            wal_checkpoint_threshold: 1000,
            page_cache_size: 256,
            max_derived_facts: DEFAULT_MAX_DERIVED_FACTS,
            max_results: usize::MAX,
            max_iterations: DEFAULT_MAX_ITERATIONS,
            allow_unlocked: false,
            synchronous: SyncMode::Full,
            read_only: false,
            query_memory_limit: usize::MAX,
            transaction_chunk_facts: statement::DEFAULT_TX_CHUNK_FACTS,
            allow_overrides: Overridable::DEFAULTS.to_vec(),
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

    /// Set the maximum facts the rules of one query may derive in total.
    ///
    /// Defaults to 1_000_000. The database's own facts do not count against it,
    /// and queries without rules are not limited by it. A query that derives
    /// more fails with `INT-020`, which stops a runaway recursive rule. Can be
    /// overridden per query with `:max-derived-facts N` in the query vector.
    pub fn max_derived_facts(mut self, n: usize) -> Self {
        self.max_derived_facts = n;
        self
    }

    /// Deprecated alias of [`max_derived_facts`](Self::max_derived_facts):
    /// the lower of the two applies (#553), so it can lower the limit but not
    /// raise it above `max_derived_facts`. It never limited the rows a query
    /// returns.
    #[deprecated(
        since = "3.0.0",
        note = "use `max_derived_facts`; the lower of the two applies"
    )]
    #[allow(deprecated)]
    pub fn max_results(mut self, n: usize) -> Self {
        self.max_results = n;
        self
    }

    /// Set the most rounds one stratum of a rule query may run. See
    /// [`OpenOptions::max_iterations`].
    #[must_use]
    pub fn max_iterations(mut self, n: usize) -> Self {
        self.max_iterations = n;
        self
    }

    /// Set the most bytes one query may hold. See
    /// [`OpenOptions::query_memory_limit`].
    #[must_use]
    pub fn query_memory_limit(mut self, bytes: usize) -> Self {
        self.query_memory_limit = bytes;
        self
    }

    /// Set the most facts a transaction holds in memory. See
    /// [`OpenOptions::transaction_chunk_facts`].
    #[must_use]
    pub fn transaction_chunk_facts(mut self, facts: usize) -> Self {
        self.transaction_chunk_facts = facts;
        self
    }

    /// The limits queries run with; the derived-facts limit is the lower of
    /// `max_derived_facts` and its deprecated alias `max_results` (#553).
    #[allow(deprecated)]
    fn limits(&self) -> crate::query::engine::Limits {
        crate::query::engine::Limits {
            max_iterations: self.max_iterations,
            max_derived_facts: self.max_derived_facts.min(self.max_results),
            query_memory: self.query_memory_limit,
        }
    }

    /// Set the query keywords that may override this database's settings.
    /// See [`OpenOptions::allow_overrides`](Self::allow_overrides) (the field).
    ///
    /// The list **replaces** the defaults rather than adding to them: an
    /// empty list refuses every override keyword with `API-025`, and listing
    /// only one refuses the others. To add to the defaults, chain them:
    ///
    /// ```
    /// use minigraf::{OpenOptions, Overridable};
    ///
    /// // Refuse every query keyword that overrides a limit.
    /// let locked = OpenOptions::new().allow_overrides([]).open_memory().unwrap();
    /// locked.execute("(rule [(r ?x) [?x :a 1]])").unwrap();
    /// let err = locked
    ///     .execute("(query [:find ?x :where (r ?x) :max-derived-facts 10])")
    ///     .unwrap_err();
    /// assert_eq!(err.code(), "API-025");
    ///
    /// // The defaults plus anything else (duplicates have no effect).
    /// let opts = OpenOptions::new().allow_overrides(
    ///     Overridable::DEFAULTS.iter().copied().chain([Overridable::MaxResults]),
    /// );
    /// assert!(opts.allow_overrides.contains(&Overridable::MaxDerivedFacts));
    /// ```
    #[must_use]
    pub fn allow_overrides(mut self, list: impl IntoIterator<Item = Overridable>) -> Self {
        self.allow_overrides = list.into_iter().collect();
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

    /// Open the database read-only. See [`OpenOptions::read_only`].
    #[must_use]
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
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

// ─── TxOptions ───────────────────────────────────────────────────────────────

/// Options for one explicit write transaction, passed to
/// [`Minigraf::begin_write_with`] (#871).
///
/// Each field is `None` by default, which means the database's value from
/// [`OpenOptions`]. A value applies to that transaction only: later
/// transactions, and `transact`/`retract` through [`Minigraf::execute`], use
/// the database's values again. Nothing about it is stored in the file.
///
/// `#[non_exhaustive]`: construct via [`TxOptions::new`]/[`TxOptions::default`]
/// plus the builder methods.
///
/// ```no_run
/// # #[cfg(not(target_arch = "wasm32"))] {
/// use minigraf::{OpenOptions, SyncMode, TxOptions};
///
/// let db = OpenOptions::new().path("bulk.graph").open().unwrap();
/// // A bulk load that can be re-run: no WAL sync at its commit.
/// let mut tx = db
///     .begin_write_with(TxOptions::new().synchronous(SyncMode::Normal))
///     .unwrap();
/// tx.execute(r#"(transact [[:alice :person/name "Alice"]])"#).unwrap();
/// tx.commit().unwrap();
/// # }
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TxOptions {
    /// The WAL durability mode of this transaction's commit, or `None` for
    /// [`OpenOptions::synchronous`].
    ///
    /// It decides only whether the WAL entry this transaction's commit
    /// appends is synced: `Full` syncs it, `Normal` does not, whatever the
    /// database's mode. A `Full` commit syncs the whole WAL, so it also makes
    /// every entry committed before it durable, including entries committed
    /// with `Normal`; a `Normal` commit never weakens one committed before it.
    /// See [`SyncMode`] for what survives a crash.
    ///
    /// No effect on a transaction that becomes large (see
    /// [`OpenOptions::transaction_chunk_facts`]): it commits as a
    /// checkpoint, which is durable in either mode, and its WAL guard is
    /// always synced. No effect on an in-memory database, which has no WAL.
    pub synchronous: Option<SyncMode>,
    /// The chunk size of this transaction, or `None` for
    /// [`OpenOptions::transaction_chunk_facts`].
    ///
    /// Every `transact`/`retract` of the transaction is read a chunk of this
    /// many facts at a time, and on a file database the transaction becomes
    /// large once its facts pass it. Kept between 1 and 1,000,000, as the
    /// database value is.
    pub chunk_facts: Option<usize>,
}

impl TxOptions {
    /// Every option `None`: the database's values.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set this transaction's WAL durability mode. See [`TxOptions::synchronous`].
    #[must_use]
    pub fn synchronous(mut self, mode: SyncMode) -> Self {
        self.synchronous = Some(mode);
        self
    }

    /// Set this transaction's chunk size. See [`TxOptions::chunk_facts`].
    #[must_use]
    pub fn chunk_facts(mut self, facts: usize) -> Self {
        self.chunk_facts = Some(facts);
        self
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
        /// WAL writer. `None` after a checkpoint until the next write.
        wal: Option<WalWriter>,
        db_path: PathBuf,
        /// Count of WAL entries written since the last checkpoint (or since open).
        wal_entry_count: usize,
    },
    /// File-backed database opened with [`OpenOptions::read_only`]: the
    /// storage (and with it the shared file lock), and no WAL writer.
    #[cfg(not(target_arch = "wasm32"))]
    ReadOnly {
        pfs: PersistentFactStorage<FileBackend>,
    },
}

/// The write lock's state: the context, and whether an owned transaction
/// holds the lock between its calls (#824). While `owned` is set, every
/// writer other than that transaction waits on `Inner::write_free`.
struct WriteSlot {
    ctx: WriteContext,
    owned: bool,
}

impl std::ops::Deref for WriteSlot {
    type Target = WriteContext;
    fn deref(&self) -> &WriteContext {
        &self.ctx
    }
}

impl std::ops::DerefMut for WriteSlot {
    fn deref_mut(&mut self) -> &mut WriteContext {
        &mut self.ctx
    }
}

// ─── IntegrityReport ──────────────────────────────────────────────────────────

/// The result of [`Minigraf::verify`].
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct IntegrityReport {
    /// Facts in the committed file (EAVT entries).
    pub facts: u64,
    /// Pages checked.
    pub pages: u64,
    /// One structured error per finding; empty when the file is intact.
    pub problems: Vec<MinigrafError>,
}

impl IntegrityReport {
    /// True if no problem was found.
    pub fn is_ok(&self) -> bool {
        self.problems.is_empty()
    }
}

// ─── Inner ────────────────────────────────────────────────────────────────────

struct Inner {
    /// The shared in-memory fact store. Cloning is cheap (Arc-based).
    fact_storage: FactStorage,
    /// Shared rule registry, persists across all `execute()` calls.
    rules: Arc<RwLock<RuleRegistry>>,
    /// Function registry for aggregates, window functions and predicates;
    /// each query reads a snapshot of it (#180).
    functions: Arc<Functions>,
    /// Serialises all writes. Holds `WriteContext` which contains the PFS/WAL
    /// for file-backed databases. Take it with [`Inner::lock_write`], which
    /// waits while an owned transaction holds it.
    write_lock: Mutex<WriteSlot>,
    /// Signalled when an owned transaction releases the write lock.
    write_free: std::sync::Condvar,
    /// The begin thread of the open owned transaction, if any.
    owner: Arc<TxOwner>,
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
        if self.options.read_only {
            return;
        }
        if self.options.wal_checkpoint_threshold == usize::MAX {
            #[cfg(not(target_arch = "wasm32"))]
            if let Ok(WriteSlot {
                ctx: WriteContext::File { pfs, .. },
                ..
            }) = self.write_lock.get_mut()
            {
                pfs.discard();
            }
            return;
        }
        if let Ok(mut ctx) = self.write_lock.lock() {
            let _ = Minigraf::do_checkpoint(&self.fact_storage, &mut ctx);
        }
    }
}

impl Inner {
    /// Take the write lock for a write, a checkpoint or a begin: wait first
    /// while an owned transaction holds it (#824). `API-001` if poisoned.
    fn lock_write(&self) -> Result<MutexGuard<'_, WriteSlot>> {
        let mut slot = self
            .write_lock
            .lock()
            .map_err(|_| err_coded!(ErrorCode::Api001))?;
        #[cfg(all(test, not(target_arch = "wasm32")))]
        if slot.owned {
            version_races::pause(version_races::Point::Waiting);
        }
        while slot.owned {
            slot = self
                .write_free
                .wait(slot)
                .map_err(|_| err_coded!(ErrorCode::Api001))?;
        }
        Ok(slot)
    }

    /// End an owned transaction's hold on the write lock and wake the
    /// writers waiting for it.
    fn release_owned(&self, slot: &mut WriteSlot) {
        slot.owned = false;
        self.owner.set(None);
        self.write_free.notify_all();
    }
}

/// Refuse a write, before it takes a `tx_count`, on a handle where an earlier
/// write failed: a checkpoint (STG-046) or a WAL append (WAL-007). See #390
/// and #513.
fn refuse_if_failed(ctx: &WriteContext) -> Result<()> {
    #[cfg(not(target_arch = "wasm32"))]
    if let WriteContext::File { pfs, wal, .. } = ctx {
        if pfs.failed() {
            bail_coded!(ErrorCode::Stg046);
        }
        if wal.as_ref().is_some_and(WalWriter::failed) {
            bail_coded!(ErrorCode::Wal007);
        }
    }
    #[cfg(target_arch = "wasm32")]
    let _ = ctx;
    Ok(())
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

        // Derive WAL path: "<db_path>.wal"
        let wal_path = Self::wal_path_for(&db_path);

        // Open the main .graph file. The WAL's base generation (if a WAL exists)
        // decides which meta page to trust when only one is valid.
        let mode = if opts.read_only {
            LockMode::Shared
        } else {
            LockMode::Exclusive
        };
        let backend = FileBackend::open_with(&db_path, opts.allow_unlocked, mode)?;
        let has_wal = crate::wal::wal_exists(&wal_path)?;
        let wal_base = if has_wal {
            crate::wal::WalReader::open(&wal_path)?.base_generation()
        } else {
            None
        };
        let mut pfs = if opts.read_only {
            PersistentFactStorage::open_read_only(backend, opts.page_cache_size, wal_base)?
        } else {
            PersistentFactStorage::open(backend, opts.page_cache_size, wal_base)?
        };

        // Share the fact storage
        let fact_storage = pfs.storage().clone();

        // Replay any existing WAL entries before opening the writer
        let wal_entry_count = if has_wal {
            Self::replay_wal(&wal_path, &fact_storage, &pfs)?
        } else {
            0
        };

        if opts.read_only {
            // The WAL was applied in memory; it is neither written nor deleted.
            return Ok(Self::from_parts(
                fact_storage,
                WriteContext::ReadOnly { pfs },
                opts,
            ));
        }

        // Open the WAL writer only if the WAL file already exists from a previous session.
        // Otherwise, create it lazily on the first write.
        let wal = if has_wal {
            let writer = WalWriter::open_or_create_at(&wal_path, pfs.generation())?;
            // A WAL is deleted only after a meta of a later generation than
            // its base is durable: the first checkpoint commits one even with
            // nothing to write. A large transaction that crashed left pages of
            // `g + 1` behind this WAL, and without it a file with one valid
            // meta slot would be refused (#550 spec §4.5).
            pfs.force_dirty();
            Some(writer)
        } else {
            None
        };

        let ctx = WriteContext::File {
            pfs,
            wal,
            db_path,
            wal_entry_count,
        };

        Ok(Self::from_parts(fact_storage, ctx, opts))
    }

    fn from_parts(fact_storage: FactStorage, ctx: WriteContext, options: OpenOptions) -> Self {
        Minigraf {
            inner: Arc::new(Inner {
                fact_storage,
                rules: Arc::new(RwLock::new(RuleRegistry::new())),
                functions: Arc::new(Functions::with_builtins()),
                write_lock: Mutex::new(WriteSlot { ctx, owned: false }),
                write_free: std::sync::Condvar::new(),
                owner: Arc::default(),
                options,
            }),
        }
    }

    /// Fail with API-014 if this handle was opened read-only.
    fn reject_if_read_only(&self, op: &str) -> Result<()> {
        if self.inner.options.read_only {
            bail_coded!(ErrorCode::Api014, op);
        }
        Ok(())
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

        Ok(Self::from_parts(fact_storage, WriteContext::Memory, opts))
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
            // An empty transaction has a number but no facts (#1046).
            let counts = entry.facts.iter().map(|f| f.tx_count);
            fact_storage.raise_tx_counter(counts.fold(entry.tx_count, u64::max));
            #[allow(clippy::arithmetic_side_effects)]
            {
                replayed += 1;
            }
        }

        Ok(replayed)
    }

    // ── Execute ──────────────────────────────────────────────────────────────

    /// Execute a Datalog command as a self-contained implicit transaction.
    ///
    /// An ordinary file-backed write appends its facts to the WAL **before**
    /// applying them in memory. On success the facts are visible in memory
    /// and recorded in the WAL unless a checkpoint has already moved them
    /// into the database file. In either sync mode, a process crash preserves
    /// the write. The next open replays any uncheckpointed entries.
    ///
    /// [`SyncMode::Full`] (the default) syncs the WAL before publication, so
    /// the write also survives an OS crash or power loss. [`SyncMode::Normal`]
    /// skips that sync. Recovery keeps the prefix of complete entries that
    /// reached disk. A later successful `Full` write or checkpoint makes
    /// earlier `Normal` writes durable. A large file-backed write commits
    /// directly as a checkpoint and is durable in either mode.
    ///
    /// # Errors
    ///
    /// Returns an error on parsing, execution or storage failure. Calling
    /// this method on the same thread that holds an active [`WriteTransaction`]
    /// returns `INT-001`. Use [`WriteTransaction::execute`] instead. The same
    /// restriction applies on the thread that began an open owned transaction
    /// on this database.
    ///
    /// If writing or syncing a WAL entry fails, the handle does not publish
    /// the facts. Reads keep working, but the WAL may end in a partial entry.
    /// Later fact writes through this handle fail with `WAL-007` until a
    /// successful [`checkpoint`](Self::checkpoint) or reopen. After reopening,
    /// the failed transaction is present in full or absent entirely.
    ///
    /// An automatic checkpoint can fail **after** the facts become visible.
    /// If a large write's final meta page sync fails, this handle does not
    /// show the write, but it may be present after reopening. Removing the
    /// WAL can fail after the large write has committed.
    /// After an I/O error, reopen and check the data before retrying.
    /// See the [durability guide](https://github.com/project-minigraf/minigraf/blob/main/docs/DURABILITY.md#failures-while-running).
    pub fn execute(&self, input: &str) -> Result<QueryResult, MinigrafError> {
        self.execute_inner(input).map_err(MinigrafError::from)
    }

    fn execute_inner(&self, input: &str) -> Result<QueryResult> {
        // Detect same-thread reentrant write (would deadlock on the Mutex).
        self.inner.owner.refuse_reentry()?;

        if let Some(kind) = statement::kind_of(input) {
            return self.execute_statement(input, kind);
        }
        let cmd = parse_datalog_command(input)?;
        match cmd {
            DatalogCommand::Update(_) => {
                self.reject_if_read_only("update")?;
                bail_coded!(ErrorCode::Api028);
            }
            DatalogCommand::Query(ref q) => {
                check_overrides(q, &self.inner.options.allow_overrides)?;
                reject_unbound_slots(q)?;
                // Read-only: no lock needed
                let snapshot = self.inner.fact_storage.snapshot()?;
                self.read_executor(snapshot).execute(cmd)
            }
            DatalogCommand::Rule(_) => {
                // Rule registration is a write: it mutates the shared
                // RuleRegistry, so it runs under write_lock (no WAL needed).
                let _ctx = self.inner.lock_write()?;
                let executor = DatalogExecutor::new_with_rules_and_functions(
                    self.inner.fact_storage.clone(),
                    self.inner.rules.clone(),
                    self.inner.functions.clone(),
                );
                executor.execute(cmd)
            }
            DatalogCommand::Transact(_) | DatalogCommand::Retract(_) => {
                Err(err_coded!(ErrorCode::Api002))
            }
        }
    }

    /// Execute a `transact` or `retract` with correct WAL-first ordering:
    /// 1. Read the statement (pass 1, #550) and materialize its facts (no storage mutation yet)
    /// 2. Allocate tx_count + tx_id and stamp facts
    /// 3. Write WAL entry FIRST — if this fails, FactStorage is unchanged
    /// 4. Apply facts to shared FactStorage
    fn execute_statement(&self, input: &str, kind: Kind) -> Result<QueryResult> {
        // Before the lock, as parsing is: a malformed statement never waits.
        // Its materialisation and window errors come with its facts, below.
        let statement = statement::read_statement(
            input,
            kind,
            crate::graph::types::tx_id_now(),
            self.chunk_facts(),
        )?;
        self.reject_if_read_only(kind.name())?;
        {
            let mut ctx = self.inner.lock_write()?;

            #[cfg(not(target_arch = "wasm32"))]
            if statement.is_large() && matches!(ctx.ctx, WriteContext::File { .. }) {
                return self.execute_large(&mut ctx, statement, kind);
            }

            let stamped = statement.facts()?;
            let is_retract = kind == Kind::Retract;
            // Before allocating: a rejected transaction takes no tx_count.
            let tx_id = crate::graph::types::tx_id_now();
            crate::graph::storage::check_valid_windows(&stamped, tx_id)?;
            crate::graph::storage::check_one_window_per_triple(&stamped)?;
            refuse_if_failed(&ctx)?;
            let tx_count = self.inner.fact_storage.allocate_tx_count()?;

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
                self.inner.options.synchronous,
                tx_count,
                &stamped,
            )?;

            // WAL succeeded — now apply facts to shared FactStorage, in one
            // batch so no query sees part of the transaction (#554).
            let _ = self.inner.fact_storage.load_facts(stamped)?;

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
        }
    }

    /// A statement with more facts than one chunk, on a file database (#550
    /// spec §4): written a chunk at a time into copy-on-write working trees
    /// and committed as a checkpoint, with no WAL entry. Its `tx_id` is the
    /// time it became large.
    #[cfg(not(target_arch = "wasm32"))]
    fn execute_large(
        &self,
        ctx: &mut WriteContext,
        statement: statement::Statement<'_>,
        kind: Kind,
    ) -> Result<QueryResult> {
        use crate::storage::persistent_facts::ChunkError;
        let chunks = statement.chunks()?;
        refuse_if_failed(ctx)?;
        let WriteContext::File {
            pfs,
            wal,
            db_path,
            wal_entry_count,
        } = ctx
        else {
            bail_coded!(ErrorCode::Int019, "a large statement without a file");
        };
        // Before the guard, so a write refused here does not touch the WAL.
        pfs.storage().next_tx_count()?;
        // The WAL guard: a crash before the commit point finds a WAL whose
        // base is this generation, never an orphan `g + 1` page (§4.5).
        Self::open_wal(wal, db_path, pfs.generation())?;
        let mut tx = pfs.begin_large(crate::graph::types::tx_id_now())?;
        for chunk in chunks {
            let written = match chunk {
                Ok(mut chunk) => pfs.write_large_chunk(&mut tx, &mut chunk),
                Err(e) => Err(ChunkError::Statement(e)),
            };
            if let Err(ChunkError::Statement(e) | ChunkError::Failure(e)) = written {
                pfs.rollback_large(tx);
                return Err(e);
            }
        }
        let tx_id = tx.tx_id();
        pfs.commit_large(tx)?;
        Self::delete_wal(wal, db_path, wal_entry_count)?;
        Ok(match kind {
            Kind::Retract => QueryResult::Retracted(tx_id),
            Kind::Transact => QueryResult::Transacted(tx_id),
        })
    }

    /// The WAL writer, opening the file (or creating it with the header only,
    /// base generation `generation`) if it is not open.
    #[cfg(not(target_arch = "wasm32"))]
    fn open_wal<'w>(
        wal: &'w mut Option<WalWriter>,
        db_path: &Path,
        generation: u64,
    ) -> Result<&'w mut WalWriter> {
        if wal.is_none() {
            let wal_path = Self::wal_path_for(db_path);
            *wal = Some(WalWriter::open_or_create_at(&wal_path, generation)?);
        }
        wal.as_mut().ok_or_else(|| err_coded!(ErrorCode::Api009))
    }

    /// The statement chunk size (`OpenOptions::transaction_chunk_facts`).
    fn chunk_facts(&self) -> usize {
        statement::tx_chunk_facts(self.inner.options.transaction_chunk_facts)
    }

    /// The executor for a read-only command: no lock, the database's limits,
    /// every read from `snapshot`.
    fn read_executor(&self, snapshot: Snapshot) -> DatalogExecutor {
        let mut executor = DatalogExecutor::new_with_rules_and_functions(
            self.inner.fact_storage.clone(),
            self.inner.rules.clone(),
            self.inner.functions.clone(),
        );
        executor.set_limits(self.inner.options.limits());
        executor.set_snapshot(snapshot);
        executor
    }

    /// Run a query and return a [`Cursor`] over its rows.
    ///
    /// The cursor's answer is fixed when this returns: writes that commit
    /// while it is open do not change it. The cursor owns what it needs, so it
    /// can outlive this handle and move to another thread. Queries the
    /// streaming engine runs produce rows as they are pulled; others compute
    /// the whole answer here, and `max_derived_facts` applies exactly as it
    /// does to [`Minigraf::execute`].
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - A `WriteTransaction` is active on **this thread** (`INT-001`).
    /// - Parsing fails.
    /// - The command is not a `(query ...)` (`API-012`), or it has bind slots
    ///   (`API-010`; use [`Minigraf::prepare`] and [`PreparedQuery::query`]).
    /// - Execution fails.
    ///
    /// [`PreparedQuery::query`]: crate::PreparedQuery::query
    pub fn query(&self, input: &str) -> Result<Cursor, MinigrafError> {
        self.query_inner(input).map_err(MinigrafError::from)
    }

    fn query_inner(&self, input: &str) -> Result<Cursor> {
        self.inner.owner.refuse_reentry()?;
        let cmd = parse_datalog_command(input)?;
        match &cmd {
            DatalogCommand::Query(q) => {
                check_overrides(q, &self.inner.options.allow_overrides)?;
                reject_unbound_slots(q)?
            }
            DatalogCommand::Update(_) => bail_coded!(ErrorCode::Api012, "update"),
            DatalogCommand::Transact(_) => bail_coded!(ErrorCode::Api012, "transact"),
            DatalogCommand::Retract(_) => bail_coded!(ErrorCode::Api012, "retract"),
            DatalogCommand::Rule(_) => bail_coded!(ErrorCode::Api012, "rule"),
        }
        #[cfg(all(test, not(target_arch = "wasm32")))]
        version_races::pause(version_races::Point::Selecting);
        let snapshot = self.inner.fact_storage.snapshot()?;
        #[cfg(all(test, not(target_arch = "wasm32")))]
        version_races::pause(version_races::Point::Selected);
        let answer = self.read_executor(snapshot.clone()).open(cmd)?;
        Cursor::open(answer, snapshot)
    }

    /// Stream every fact record (assertions and retractions, with their
    /// transaction and valid-time bounds) that `filter` keeps, without Datalog.
    ///
    /// The log reads the database as it is when this returns; writes that
    /// commit later are not in it. Memory does not grow with the database:
    /// [`FactOrder::Tx`](crate::FactOrder::Tx) holds at most
    /// [`FactFilter::window`](crate::FactFilter::window) records,
    /// [`FactOrder::Storage`](crate::FactOrder::Storage) one batch.
    ///
    /// Writes, [`checkpoint`] and [`rebuild_indexes`] go on while a log is
    /// open. The log pins the committed generation it opened on: no checkpoint
    /// reuses a page it may read, so the file grows by the pages checkpoints
    /// replace until the log is closed or dropped (or read to the end). Keep
    /// logs short-lived on a database that takes many writes. The log owns
    /// what it reads, so it can outlive this handle and move to another
    /// thread; the database file stays open until it is dropped.
    ///
    /// # Errors
    ///
    /// Returns an error if a `WriteTransaction` is active on **this thread**
    /// (`INT-001`), or if the dictionary cannot be read.
    ///
    /// [`checkpoint`]: Self::checkpoint
    /// [`rebuild_indexes`]: Self::rebuild_indexes
    pub fn fact_log(&self, filter: &crate::FactFilter) -> Result<crate::FactLog, MinigrafError> {
        self.fact_log_inner(filter).map_err(MinigrafError::from)
    }

    fn fact_log_inner(&self, filter: &crate::FactFilter) -> Result<crate::FactLog> {
        self.inner.owner.refuse_reentry()?;
        // No write lock: the snapshot holds whole transactions, and its pin
        // keeps checkpoints from reusing the pages it reads (#473 spec §4).
        crate::FactLog::open(&self.inner.fact_storage, filter)
    }

    // ── Explicit transaction ──────────────────────────────────────────────────

    /// Begin an explicit write transaction with the database's options:
    /// [`begin_write_with`](Self::begin_write_with) with
    /// [`TxOptions::default`]. To choose the WAL durability mode or the chunk
    /// size of one transaction, use `begin_write_with`.
    ///
    /// Acquires the write lock; held until `commit()`, `rollback()`, or drop.
    ///
    /// # Errors
    ///
    /// Returns an error if a `WriteTransaction` is already active on **this
    /// thread** (`INT-001`), or the handle is read-only (`API-014`).
    pub fn begin_write(&self) -> Result<WriteTransaction<'_>, MinigrafError> {
        self.begin_write_with(TxOptions::default())
    }

    /// Begin an explicit write transaction with `options` (#871): its WAL
    /// durability mode ([`TxOptions::synchronous`]) and chunk size
    /// ([`TxOptions::chunk_facts`]). A `None` option is the database's value
    /// from [`OpenOptions`]. The options apply to this transaction only.
    ///
    /// Acquires the write lock; held until `commit()`, `rollback()`, or drop.
    ///
    /// ```
    /// use minigraf::{Minigraf, SyncMode, TxOptions};
    ///
    /// // On a file database this commit is not synced, and the transaction
    /// // is written a chunk of 10,000 facts at a time once it passes that
    /// // many; in memory (as here, so the example runs everywhere) the
    /// // options change nothing.
    /// let db = Minigraf::in_memory().unwrap();
    /// let opts = TxOptions::new()
    ///     .synchronous(SyncMode::Normal)
    ///     .chunk_facts(10_000);
    /// let mut tx = db.begin_write_with(opts.clone()).unwrap();
    /// tx.execute(r#"(transact [[:alice :person/name "Alice"]])"#).unwrap();
    /// tx.commit().unwrap();
    /// // Later transactions use the database's options again.
    /// db.execute(r#"(transact [[:bob :person/name "Bob"]])"#).unwrap();
    /// ```
    ///
    /// # Errors
    ///
    /// Fails as [`begin_write`](Self::begin_write) does: `INT-001` while a
    /// `WriteTransaction` is active on **this thread**, `API-014` on a
    /// read-only handle. A failed call leaves the handle usable.
    pub fn begin_write_with(
        &self,
        options: TxOptions,
    ) -> Result<WriteTransaction<'_>, MinigrafError> {
        self.begin_write_inner(options).map_err(MinigrafError::from)
    }

    fn begin_write_inner(&self, options: TxOptions) -> Result<WriteTransaction<'_>> {
        self.inner.owner.refuse_reentry()?;
        self.reject_if_read_only("begin_write")?;
        let guard = self.inner.lock_write()?;
        // Set flag only after successfully acquiring the lock
        set_write_tx_active(true);
        Ok(WriteTransaction {
            state: TxState::new(&self.inner, options),
            guard,
            inner: &self.inner,
            committed: false,
        })
    }

    /// Begin an [`OwnedWriteTransaction`] with the database's options:
    /// [`begin_write_owned_with`](Self::begin_write_owned_with) with
    /// [`TxOptions::default`].
    ///
    /// # Errors
    ///
    /// As [`begin_write_owned_with`](Self::begin_write_owned_with).
    pub fn begin_write_owned(&self) -> Result<OwnedWriteTransaction, MinigrafError> {
        self.begin_write_owned_with(TxOptions::default())
    }

    /// Begin an [`OwnedWriteTransaction`] with `options`, which apply as they
    /// do to [`begin_write_with`](Self::begin_write_with) (#824).
    ///
    /// Takes the write lock, and holds it until the transaction commits,
    /// rolls back or is dropped, on whichever thread that happens. While
    /// another transaction (of either kind) holds it, this waits.
    ///
    /// # Errors
    ///
    /// `INT-001` on a thread with an open `WriteTransaction`, or with an open
    /// owned transaction of this database that it began; `API-014` on a
    /// read-only handle. A failed call leaves the handle usable.
    pub fn begin_write_owned_with(
        &self,
        options: TxOptions,
    ) -> Result<OwnedWriteTransaction, MinigrafError> {
        self.begin_write_owned_inner(options)
            .map_err(MinigrafError::from)
    }

    fn begin_write_owned_inner(&self, options: TxOptions) -> Result<OwnedWriteTransaction> {
        self.inner.owner.refuse_reentry()?;
        self.reject_if_read_only("begin_write")?;
        let mut slot = self.inner.lock_write()?;
        slot.owned = true;
        self.inner.owner.set(Some(std::thread::current().id()));
        let state = TxState::new(&self.inner, options);
        drop(slot);
        Ok(OwnedWriteTransaction {
            db: self.clone(),
            state,
            finished: false,
        })
    }

    // ── Checkpoint ───────────────────────────────────────────────────────────

    /// Manually trigger a checkpoint: flush all in-memory facts to the main file
    /// and delete the WAL sidecar.
    ///
    /// For an ordinary file-backed transaction in [`SyncMode::Full`], the
    /// write syncs its WAL entry before applying the facts in memory. In
    /// [`SyncMode::Normal`], the entry is not synced by that write. A later
    /// `Full` write can sync it, or a successful checkpoint can make those
    /// facts durable by syncing the main file. Reopen replays WAL entries
    /// not yet checkpointed.
    ///
    /// Cost: a checkpoint is copy-on-write. It writes only the index leaves that
    /// receive new facts, their paths to the root, new long-string pages, a few
    /// free-list pages and one meta page, so its cost follows the number of new
    /// facts, not the size of the database. A crash at any point leaves the
    /// previous checkpoint intact.
    ///
    /// No-op for in-memory databases.
    ///
    /// # Errors
    ///
    /// Returns an error if the write lock is poisoned or the checkpoint I/O fails.
    ///
    /// A failed checkpoint is never retried on the same handle: after a failed
    /// `fsync` the operating system may have dropped the written pages, and a
    /// retry could report success over them. Every later write, checkpoint
    /// and index rebuild through the handle fails with STG-046; queries keep
    /// working. After reopening, recovery uses the WAL and whichever complete
    /// checkpoint is on disk. A failed automatic checkpoint can return an
    /// error from `transact` or `commit` after its facts were applied in
    /// memory. An unsynced `Normal` entry is not guaranteed to survive power
    /// loss. A large transaction can also report an error deleting the WAL
    /// after it has committed to the main file. After reopening, check
    /// whether the write took effect before retrying it.
    pub fn checkpoint(&self) -> Result<(), MinigrafError> {
        self.checkpoint_inner().map_err(MinigrafError::from)
    }

    fn checkpoint_inner(&self) -> Result<()> {
        self.inner.owner.refuse_reentry()?;
        self.reject_if_read_only("checkpoint")?;
        let mut ctx = self.inner.lock_write()?;
        Self::do_checkpoint(&self.inner.fact_storage, &mut ctx)
    }

    // ── Integrity ────────────────────────────────────────────────────────────

    /// Check the committed database file for damage that page checksums cannot
    /// see.
    ///
    /// Every page read already checks its checksum, id and generation, so a
    /// torn or rotted page is an error on the read that hits it. `verify` looks
    /// for logical damage: an index holding different facts than EAVT, keys
    /// out of order, an id with no dictionary entry, a page that is leaked,
    /// listed free while in use, or used twice. Each finding is one structured
    /// error in [`IntegrityReport::problems`] (codes STG-035, STG-036, STG-038,
    /// STG-039, STG-040, or a page read error).
    ///
    /// Reads every page: O(file). Uncheckpointed writes are not checked here;
    /// they live in memory and in the WAL, whose entries carry their own CRC.
    /// Holds the write lock, so writes and checkpoints wait; queries keep
    /// running. In-memory databases have no committed pages and always pass.
    ///
    /// # Errors
    ///
    /// Returns an error only if the check cannot run (for example, the write
    /// lock is poisoned). Damage is reported in the returned report.
    pub fn verify(&self) -> Result<IntegrityReport, MinigrafError> {
        self.verify_inner().map_err(MinigrafError::from)
    }

    fn verify_inner(&self) -> Result<IntegrityReport> {
        self.inner.owner.refuse_reentry()?;
        let ctx = self.inner.lock_write()?;
        match &ctx.ctx {
            WriteContext::Memory => Ok(IntegrityReport::default()),
            #[cfg(not(target_arch = "wasm32"))]
            WriteContext::File { pfs, .. } | WriteContext::ReadOnly { pfs } => {
                let f = pfs.verify()?;
                Ok(IntegrityReport {
                    facts: f.facts,
                    pages: f.pages,
                    problems: f.problems.into_iter().map(MinigrafError::from).collect(),
                })
            }
        }
    }

    /// Rebuild the four indexes (EAVT, AEVT, AVET, VAET) from an intact one,
    /// and checkpoint.
    ///
    /// Use this when [`verify`](Self::verify) reports index damage (STG-038,
    /// STG-039 on an index tree, a page read error inside an index, or a
    /// free-list problem, STG-035). EAVT, AEVT and AVET each hold every fact.
    /// The source is the first of them (in that order) that is intact and
    /// agrees with another intact one, or else the only intact one. The free
    /// list is derived again from the pages the rebuilt file uses.
    ///
    /// The rebuild commits like a checkpoint: uncheckpointed writes are
    /// included, the WAL is deleted afterwards, and a crash at any point leaves
    /// the previous checkpoint intact. It takes O(facts) time and memory, and
    /// the file may grow by one copy of the indexes; the old pages are reused
    /// by later checkpoints. No-op for in-memory databases.
    ///
    /// # Errors
    ///
    /// - STG-041 if no index can serve as the source, or the dictionary is
    ///   damaged. The file is not modified; restore from backup.
    /// - An I/O error from the rebuild or the WAL delete.
    pub fn rebuild_indexes(&self) -> Result<(), MinigrafError> {
        self.rebuild_indexes_inner().map_err(MinigrafError::from)
    }

    fn rebuild_indexes_inner(&self) -> Result<()> {
        self.inner.owner.refuse_reentry()?;
        self.reject_if_read_only("rebuild_indexes")?;
        let mut ctx = self.inner.lock_write()?;
        match &mut ctx.ctx {
            WriteContext::Memory => Ok(()),
            #[cfg(not(target_arch = "wasm32"))]
            WriteContext::File {
                pfs,
                wal,
                db_path,
                wal_entry_count,
            } => {
                pfs.rebuild_indexes()?;
                Self::delete_wal(wal, db_path, wal_entry_count)
            }
            #[cfg(not(target_arch = "wasm32"))]
            WriteContext::ReadOnly { .. } => bail_coded!(ErrorCode::Api014, "rebuild_indexes"),
        }
    }

    /// Returns the transaction allocation counter, initially zero for a new
    /// database. `:as-of N` compares each fact's `tx_count` against `N` in
    /// this numbering.
    ///
    /// Each successful autocommit `transact` or `retract` increments the
    /// counter once, regardless of batch size. An explicit transaction
    /// increments it once for all the facts it commits across all statements,
    /// including `update`. An explicit commit with no facts uses no number.
    ///
    /// The counter can advance before facts become visible, and empty or
    /// failed writes can leave gaps. Another writer can also advance it
    /// between a commit and this call. To identify a read's history, use
    /// [`Cursor::snapshot_version`]. For an explicit write's own `:as-of`
    /// number, use [`WriteTransaction::commit_with_version`] or
    /// [`OwnedWriteTransaction::commit_with_version`].
    pub fn current_tx_count(&self) -> u64 {
        self.inner.fact_storage.current_tx_count()
    }

    /// One state of the store, for tests that open the engine directly.
    #[cfg(all(test, any(not(target_arch = "wasm32"), feature = "browser")))]
    pub(crate) fn snapshot(&self) -> Result<Snapshot> {
        self.inner.fact_storage.snapshot()
    }

    /// The active meta page's generation (0 without a file), for tests that
    /// check when a checkpoint commits.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn generation(&self) -> u64 {
        match &self.inner.write_lock.lock().unwrap().ctx {
            WriteContext::File { pfs, .. } | WriteContext::ReadOnly { pfs } => pfs.generation(),
            WriteContext::Memory => 0,
        }
    }

    /// End the handle as a killed process would: no close-time checkpoint and
    /// no save on drop. Whatever reached the file stays; the lock is released.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn kill(self) {
        let mut ctx = self.inner.write_lock.lock().unwrap();
        if let WriteContext::File { mut pfs, .. } =
            std::mem::replace(&mut ctx.ctx, WriteContext::Memory)
        {
            pfs.discard();
        }
    }

    /// End the handle as a power loss between operations would (#871): as
    /// [`kill`](Self::kill), and the WAL is cut back to its length at its
    /// last successful sync, losing every entry committed since without one.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn power_loss(self) {
        let mut ctx = self.inner.write_lock.lock().unwrap();
        if let WriteContext::File { mut pfs, wal, .. } =
            std::mem::replace(&mut ctx.ctx, WriteContext::Memory)
        {
            if let Some(mut wal) = wal {
                wal.lose_unsynced().unwrap();
            }
            pfs.discard();
        }
    }

    /// Whether the WAL is open and every byte written to it is synced, for
    /// tests that check whether a commit synced it.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn wal_synced(&self) -> Option<bool> {
        match &self.inner.write_lock.lock().unwrap().ctx {
            WriteContext::File { wal, .. } => wal.as_ref().map(WalWriter::is_synced),
            _ => None,
        }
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
                // Skip checkpoint if nothing to flush.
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
                if *wal_entry_count == 0 && !pfs.is_dirty() {
                    return Self::delete_wal(wal, db_path, wal_entry_count);
                }
                // `force_dirty` is needed for the WAL-replay case: facts were loaded
                // into memory during `replay_wal` but `pfs.dirty` was not set because
                // no write path was exercised. Without it `save()` would no-op and
                // the replayed facts would never reach the main file.
                pfs.force_dirty();
                pfs.save()?;
                Self::delete_wal(wal, db_path, wal_entry_count)?;
            }
            #[cfg(not(target_arch = "wasm32"))]
            WriteContext::ReadOnly { .. } => bail_coded!(ErrorCode::Api014, "checkpoint"),
        }
        Ok(())
    }

    /// Delete the WAL sidecar after a commit made its entries durable in the
    /// main file. The writer is recreated lazily on the next write.
    #[cfg(not(target_arch = "wasm32"))]
    fn delete_wal(
        wal: &mut Option<WalWriter>,
        db_path: &Path,
        wal_entry_count: &mut usize,
    ) -> Result<()> {
        let wal_path = Self::wal_path_for(db_path);
        let exists = crate::wal::wal_exists(&wal_path)?;
        // Close the WAL writer (drop it) before deleting the file.
        *wal = None;
        if exists {
            WalWriter::delete_file(&wal_path)?;
        }
        *wal_entry_count = 0;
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

        self.inner.owner.refuse_reentry()?;

        let cmd = parse_datalog_command(query_str)?;

        let query = match cmd {
            DatalogCommand::Update(_) => bail_coded!(ErrorCode::Api028),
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
        check_overrides(&query, &self.inner.options.allow_overrides)?;

        prepare_query(
            query,
            self.inner.fact_storage.clone(),
            self.inner.rules.clone(),
            self.inner.functions.clone(),
            self.inner.options.limits(),
            self.inner.owner.clone(),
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
    #[cfg(any(test, all(target_arch = "wasm32", feature = "browser")))]
    pub(crate) fn materialize_transaction(
        tx: &crate::query::datalog::types::Transaction,
    ) -> Result<Vec<Fact>> {
        tx.facts
            .iter()
            .map(|pattern| statement::materialize_assertion(pattern, tx.valid_from, tx.valid_to))
            .collect()
    }

    /// Convert a `Transaction` into a list of retraction `Fact`s.
    #[cfg(any(test, all(target_arch = "wasm32", feature = "browser")))]
    pub(crate) fn materialize_retraction(
        tx: &crate::query::datalog::types::Transaction,
    ) -> Result<Vec<Fact>> {
        tx.facts
            .iter()
            .map(statement::materialize_retraction_of)
            .collect()
    }

    // ── UDF registration ─────────────────────────────────────────────────────

    /// Register a custom aggregate function.
    ///
    /// `Acc` is any `Send + 'static` type that serves as the accumulator.
    /// It is type-erased internally. The function is usable in both `:find`
    /// grouping position and `:over` (window) position.
    ///
    /// As an aggregate, `step` receives the group's non-`nil` values in the
    /// order the query produces them, and `finalise` receives their count;
    /// with no values the result is `nil`. In a window, `step` receives
    /// every value, `nil` included, in the window's order, and `finalise`
    /// is called once per set of rows with equal `:order-by` values, with
    /// the number of rows stepped so far. The order of an aggregate's
    /// values can differ between equivalent queries, so a function whose
    /// result depends on that order (anything but a commutative,
    /// associative combination) may answer them differently.
    ///
    /// # Snapshots and re-entry
    ///
    /// A query reads its functions from the registry as it was when the
    /// query opened, so a function registered later is not visible to a
    /// query or cursor that is already open; it is visible to every query
    /// opened afterwards. No database lock is held while a user function
    /// runs, so it may call back into the same database: query, prepare,
    /// read the fact log, write, define rules, register functions,
    /// checkpoint, verify or rebuild indexes. A write it makes is not seen
    /// by the query that called it. Inside a [`WriteTransaction`] every one
    /// of those calls except registration returns `INT-001` on that thread,
    /// as it does outside a user function.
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
        self.register_aggregate_inner(
            name,
            move || Ok(init()),
            move |acc, v| {
                step(acc, v);
                Ok(())
            },
            move |acc, n| Ok(finalise(acc, n)),
        )
        .map_err(MinigrafError::from)
    }

    /// Register a custom aggregate function whose calls may fail.
    ///
    /// As [`register_aggregate`](Self::register_aggregate), except that
    /// `init`, `step` and `finalise` return a `Result`. A call that returns
    /// `Err(UdfError)` fails the query with `QRY-014`, naming the function
    /// and the error's message, and no later call of any user function is
    /// made for that query.
    ///
    /// # Snapshots and re-entry
    ///
    /// A query reads its functions from the registry as it was when the
    /// query opened, so a function registered later is not visible to a
    /// query or cursor that is already open; it is visible to every query
    /// opened afterwards. No database lock is held while a user function
    /// runs, so it may call back into the same database: query, prepare,
    /// read the fact log, write, define rules, register functions,
    /// checkpoint, verify or rebuild indexes. A write it makes is not seen
    /// by the query that called it. Inside a [`WriteTransaction`] every one
    /// of those calls except registration returns `INT-001` on that thread,
    /// as it does outside a user function.
    ///
    /// # Errors
    ///
    /// Returns an error if `name` is already registered (built-in or UDF)
    /// or the function registry lock is poisoned.
    ///
    /// # Example
    /// ```
    /// # use minigraf::db::Minigraf;
    /// # use minigraf::{UdfError, Value};
    /// let db = Minigraf::in_memory().unwrap();
    /// db.try_register_aggregate(
    ///     "intsum",
    ///     || Ok(0i64),
    ///     |acc: &mut i64, v: &Value| match v {
    ///         Value::Integer(i) => { *acc += i; Ok(()) }
    ///         _ => Err(UdfError::new("not an integer")),
    ///     },
    ///     |acc: &i64, _n: usize| Ok(Value::Integer(*acc)),
    /// ).unwrap();
    /// ```
    pub fn try_register_aggregate<Acc>(
        &self,
        name: &str,
        init: impl Fn() -> std::result::Result<Acc, UdfError> + Send + Sync + 'static,
        step: impl Fn(&mut Acc, &Value) -> std::result::Result<(), UdfError> + Send + Sync + 'static,
        finalise: impl Fn(&Acc, usize) -> std::result::Result<Value, UdfError> + Send + Sync + 'static,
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
        init: impl Fn() -> std::result::Result<Acc, UdfError> + Send + Sync + 'static,
        step: impl Fn(&mut Acc, &Value) -> std::result::Result<(), UdfError> + Send + Sync + 'static,
        finalise: impl Fn(&Acc, usize) -> std::result::Result<Value, UdfError> + Send + Sync + 'static,
    ) -> Result<()>
    where
        Acc: Any + Send + 'static,
    {
        let desc = udf_aggregate(init, step, finalise);
        self.inner
            .functions
            .register(|reg| reg.register_aggregate_desc(name.to_string(), desc))
    }

    /// Register a custom single-argument filter predicate.
    ///
    /// The predicate is usable in `[(name? ?var)]` `:where` clauses.
    ///
    /// # Snapshots and re-entry
    ///
    /// A query reads its functions from the registry as it was when the
    /// query opened, so a function registered later is not visible to a
    /// query or cursor that is already open; it is visible to every query
    /// opened afterwards. No database lock is held while a user function
    /// runs, so it may call back into the same database: query, prepare,
    /// read the fact log, write, define rules, register functions,
    /// checkpoint, verify or rebuild indexes. A write it makes is not seen
    /// by the query that called it. Inside a [`WriteTransaction`] every one
    /// of those calls except registration returns `INT-001` on that thread,
    /// as it does outside a user function.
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
        self.register_predicate_inner(name, move |v| Ok(f(v)))
            .map_err(MinigrafError::from)
    }

    /// Register a custom single-argument filter predicate whose calls may
    /// fail.
    ///
    /// As [`register_predicate`](Self::register_predicate), except that `f`
    /// returns a `Result`. A call that returns `Err(UdfError)` fails the
    /// query with `QRY-014`, naming the predicate and the error's message,
    /// and no later call of any user function is made for that query. It
    /// is never read as `false`.
    ///
    /// # Snapshots and re-entry
    ///
    /// A query reads its functions from the registry as it was when the
    /// query opened, so a function registered later is not visible to a
    /// query or cursor that is already open; it is visible to every query
    /// opened afterwards. No database lock is held while a user function
    /// runs, so it may call back into the same database: query, prepare,
    /// read the fact log, write, define rules, register functions,
    /// checkpoint, verify or rebuild indexes. A write it makes is not seen
    /// by the query that called it. Inside a [`WriteTransaction`] every one
    /// of those calls except registration returns `INT-001` on that thread,
    /// as it does outside a user function.
    ///
    /// # Errors
    ///
    /// Returns an error if `name` is already registered (built-in or UDF)
    /// or the function registry lock is poisoned.
    ///
    /// # Example
    /// ```
    /// # use minigraf::db::Minigraf;
    /// # use minigraf::{UdfError, Value};
    /// let db = Minigraf::in_memory().unwrap();
    /// db.try_register_predicate("email?", |v: &Value| match v {
    ///     Value::String(s) => Ok(s.contains('@')),
    ///     _ => Err(UdfError::new("not a string")),
    /// }).unwrap();
    /// ```
    pub fn try_register_predicate(
        &self,
        name: &str,
        f: impl Fn(&Value) -> std::result::Result<bool, UdfError> + Send + Sync + 'static,
    ) -> Result<(), MinigrafError> {
        self.register_predicate_inner(name, f)
            .map_err(MinigrafError::from)
    }

    fn register_predicate_inner(
        &self,
        name: &str,
        f: impl Fn(&Value) -> std::result::Result<bool, UdfError> + Send + Sync + 'static,
    ) -> Result<()> {
        let desc = udf_predicate(f);
        self.inner
            .functions
            .register(|reg| reg.register_predicate_desc(name.to_string(), desc))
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
///
/// It borrows the database and stays on the thread that began it. To hold a
/// transaction in an object that outlives the borrow or moves between
/// threads, use [`OwnedWriteTransaction`].
pub struct WriteTransaction<'a> {
    guard: MutexGuard<'a, WriteSlot>,
    inner: &'a Inner,
    state: TxState,
    /// Set to `true` after a successful `commit()` to suppress rollback in `Drop`.
    committed: bool,
}

/// What a transaction has staged, shared by [`WriteTransaction`] and
/// [`OwnedWriteTransaction`]. Every method runs under the write lock.
struct TxState {
    /// This transaction's WAL durability mode (`TxOptions::synchronous`,
    /// else the database's).
    sync: SyncMode,
    /// This transaction's configured chunk size, before the clamp
    /// (`TxOptions::chunk_facts`, else the database's).
    chunk_facts: usize,
    /// What the transaction staged while small.
    staged: Staged,
    /// The working state once the transaction is large (#550 spec §4): its
    /// statements are then in copy-on-write working trees, not staged.
    #[cfg(not(target_arch = "wasm32"))]
    large: Option<crate::storage::persistent_facts::LargeTx>,
}

/// A statement that makes a `WriteTransaction` large (#550 plan decision 25).
#[cfg(not(target_arch = "wasm32"))]
enum Current<'s> {
    /// At most one chunk of facts, checked through `API-011`.
    Small(Vec<Fact>),
    /// A statement of more than one chunk.
    Large(statement::Statement<'s>),
}

impl TxState {
    fn new(inner: &Inner, options: TxOptions) -> Self {
        TxState {
            sync: options.synchronous.unwrap_or(inner.options.synchronous),
            chunk_facts: options
                .chunk_facts
                .unwrap_or(inner.options.transaction_chunk_facts),
            staged: Staged::new(inner.fact_storage.current_tx_count()),
            #[cfg(not(target_arch = "wasm32"))]
            large: None,
        }
    }

    fn execute(
        &mut self,
        ctx: &mut WriteContext,
        inner: &Inner,
        input: &str,
    ) -> Result<QueryResult> {
        if let Some(kind) = statement::kind_of(input) {
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(tx) = &self.large {
                // Every fact is stamped with the transaction's tx_id.
                let chunk = statement::tx_chunk_facts(self.chunk_facts);
                let statement = statement::read_statement(input, kind, tx.tx_id(), chunk)?;
                let chunks = statement.chunks()?;
                refuse_if_failed(ctx)?;
                self.write_statement(ctx, chunks)?;
                return Ok(QueryResult::Ok);
            }
            // A rejected statement stages nothing; the transaction stays
            // usable. Pass 1 checks windows at the staging time; `commit`
            // checks them again at the commit time.
            let staged_tx_id = self.staged.next_tx_id();
            let chunk = statement::tx_chunk_facts(self.chunk_facts);
            let statement = statement::read_statement(input, kind, staged_tx_id, chunk)?;
            #[cfg(not(target_arch = "wasm32"))]
            let file = matches!(*ctx, WriteContext::File { .. });
            #[cfg(not(target_arch = "wasm32"))]
            if file && statement.is_large() {
                self.become_large(ctx, Current::Large(statement))?;
                return Ok(QueryResult::Ok);
            }
            let facts = statement.facts()?;
            crate::graph::storage::check_one_window_per_triple(&facts)?;
            #[cfg(not(target_arch = "wasm32"))]
            if file && self.staged.pending_facts.len().saturating_add(facts.len()) > chunk {
                self.become_large(ctx, Current::Small(facts))?;
                return Ok(QueryResult::Ok);
            }
            self.staged.stage(facts);
            return Ok(QueryResult::Ok);
        }
        let cmd = parse_datalog_command(input)?;

        match cmd {
            DatalogCommand::Update(update) => self.execute_update(ctx, inner, *update, None),
            DatalogCommand::Transact(_) | DatalogCommand::Retract(_) => {
                Err(err_coded!(ErrorCode::Api002))
            }
            DatalogCommand::Query(ref q) => {
                check_overrides(q, &inner.options.allow_overrides)?;
                reject_unbound_slots(q)?;
                self.executor(ctx, inner)?.execute(cmd)
            }
            DatalogCommand::Rule(rule) => {
                let mut executor = DatalogExecutor::new_with_rules_and_functions(
                    inner.fact_storage.clone(),
                    inner.rules.clone(),
                    inner.functions.clone(),
                );
                executor.set_limits(inner.options.limits());
                executor.execute(DatalogCommand::Rule(rule))
            }
        }
    }

    fn execute_with(
        &mut self,
        ctx: &mut WriteContext,
        inner: &Inner,
        input: &str,
        bindings: &[(&str, crate::BindValue)],
    ) -> Result<QueryResult> {
        use crate::query::datalog::prepared::{substitute, validate_no_attribute_slots};
        match parse_datalog_command(input)? {
            DatalogCommand::Update(update) => {
                self.execute_update(ctx, inner, *update, Some(bindings))
            }
            DatalogCommand::Query(query) => {
                check_overrides(&query, &inner.options.allow_overrides)?;
                validate_no_attribute_slots(&query)?;
                let bindings = bindings
                    .iter()
                    .map(|(name, value)| (*name, value))
                    .collect();
                let query = substitute(&query, &bindings)?;
                let executor = self.executor(ctx, inner)?;
                executor.execute(DatalogCommand::Query(query))
            }
            _ => bail_coded!(ErrorCode::Api029),
        }
    }

    fn executor(&mut self, ctx: &WriteContext, inner: &Inner) -> Result<DatalogExecutor> {
        let mut executor = DatalogExecutor::new_with_rules_and_functions(
            inner.fact_storage.clone(),
            inner.rules.clone(),
            inner.functions.clone(),
        );
        executor.set_limits(inner.options.limits());
        executor.set_snapshot(self.read_snapshot(ctx, inner, None)?);
        Ok(executor)
    }

    fn execute_update(
        &mut self,
        ctx: &mut WriteContext,
        inner: &Inner,
        update: crate::query::datalog::types::DatalogUpdate,
        bindings: Option<&[(&str, crate::BindValue)]>,
    ) -> Result<QueryResult> {
        let mut executor = DatalogExecutor::new_with_rules_and_functions(
            inner.fact_storage.clone(),
            inner.rules.clone(),
            inner.functions.clone(),
        );
        executor.set_limits(inner.options.limits());
        let facts = update::prepare_delta(
            executor,
            update,
            bindings,
            &inner.options.allow_overrides,
            |work| self.read_snapshot(ctx, inner, Some(work)),
        )?;
        let tx_id = self.staged.next_tx_id();
        #[cfg(not(target_arch = "wasm32"))]
        let tx_id = self.large.as_ref().map_or(tx_id, |tx| tx.tx_id());
        crate::graph::storage::check_valid_windows(&facts, tx_id)?;
        crate::graph::storage::check_one_window_per_triple(&facts)?;
        refuse_if_failed(ctx)?;
        if facts.is_empty() {
            return Ok(QueryResult::Ok);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let chunk = statement::tx_chunk_facts(self.chunk_facts);
            if self.large.is_some() {
                let mut facts = facts;
                self.write_statement(ctx, facts.chunks_mut(chunk).map(Ok))?;
                return Ok(QueryResult::Ok);
            }
            if matches!(ctx, WriteContext::File { .. })
                && self.staged.pending_facts.len().saturating_add(facts.len()) > chunk
            {
                self.become_large(ctx, Current::Small(facts))?;
                return Ok(QueryResult::Ok);
            }
        }
        self.staged.stage(facts);
        Ok(QueryResult::Ok)
    }

    fn incoming_refs(
        &self,
        ctx: &WriteContext,
        inner: &Inner,
        target: crate::EntityId,
        limits: crate::IncomingRefLimits,
    ) -> Result<crate::IncomingRefs> {
        let snapshot = inner.fact_storage.snapshot()?;
        #[cfg(not(target_arch = "wasm32"))]
        let snapshot = if let (Some(tx), WriteContext::File { pfs, .. }) = (&self.large, ctx) {
            if self.staged.pending_facts.is_empty() {
                snapshot.with_committed(pfs.large_incoming_reader(tx))
            } else {
                snapshot
            }
        } else {
            snapshot
        };
        #[cfg(target_arch = "wasm32")]
        let _ = ctx;
        incoming_refs(&snapshot, &self.staged, target, limits)
    }

    /// The state a query inside the transaction reads (#550 spec §7): for a
    /// large transaction its working trees, which hold every committed and
    /// pending fact and its finished statements; otherwise the database with
    /// the staged facts after its pending ones.
    fn read_snapshot(
        &mut self,
        ctx: &WriteContext,
        inner: &Inner,
        work: Option<&crate::query::work::Work>,
    ) -> Result<Snapshot> {
        let snapshot = inner.fact_storage.snapshot()?;
        #[cfg(not(target_arch = "wasm32"))]
        if let (Some(tx), WriteContext::File { pfs, .. }) = (&self.large, ctx)
            && self.staged.pending_facts.is_empty()
        {
            return Ok(snapshot.with_committed(pfs.large_incoming_reader(tx)));
        }
        #[cfg(target_arch = "wasm32")]
        let _ = ctx;
        Ok(snapshot.with_staged(self.staged.read_view(work)?))
    }

    /// Make the transaction large with `current`, the statement that takes
    /// it over `TX_CHUNK_FACTS` staged facts (#550 spec §4.1, plan decision
    /// 26). The staged statements are checked at the transaction's `tx_id`
    /// first: a failure rejects `current` and leaves the transaction small.
    #[cfg(not(target_arch = "wasm32"))]
    fn become_large(&mut self, ctx: &mut WriteContext, current: Current<'_>) -> Result<()> {
        let tx_id = crate::graph::types::tx_id_now();
        let keep = last_statement_mask(&self.staged.pending_facts);
        let kept = || {
            self.staged
                .pending_facts
                .iter()
                .zip(&keep)
                .filter_map(|(f, k)| k.then_some(f))
        };
        for f in kept() {
            crate::graph::storage::check_valid_windows(std::slice::from_ref(f), tx_id)?;
        }
        for f in kept() {
            crate::wal::check_fact_size(f)?;
        }
        refuse_if_failed(ctx)?;
        let WriteContext::File {
            pfs, wal, db_path, ..
        } = &mut *ctx
        else {
            bail_coded!(ErrorCode::Int019, "a large transaction without a file");
        };
        // Before the guard, so a write refused here does not touch the WAL.
        pfs.storage().next_tx_count()?;
        // The WAL guard (§4.5), before any page is written. Its header is
        // synced whatever the transaction's mode (#871).
        Minigraf::open_wal(wal, db_path, pfs.generation())?;
        let mut tx = pfs.begin_large(tx_id)?;
        // Reduce before stamping: the newest statements must still win when
        // all retained records receive the same tx_count.
        let mut keep = keep.into_iter();
        self.staged
            .pending_facts
            .retain(|_| keep.next() == Some(true));
        drop(keep);
        let written = if self.staged.pending_facts.is_empty() {
            Ok(())
        } else {
            pfs.write_staged_chunk(&mut tx, self.staged.pending_facts.as_mut_slice())
        };
        self.staged.incoming = crate::incoming::RefPositions::default();
        self.staged.read_indexes = Default::default();
        if written.is_ok() {
            self.staged.pending_facts = Vec::new();
        } else {
            // Filtering and the writer may change positions; rebuild only
            // after failure, for reads of the completed staged statements.
            for (pos, fact) in self.staged.pending_facts.iter().enumerate() {
                self.staged.incoming.insert(fact, pos);
            }
        }
        // After a failure the transaction stays open: `commit` refuses it
        // (STG-046), and a rollback or drop discards it.
        self.large = Some(tx);
        written?;
        match current {
            Current::Small(mut facts) => {
                let chunk = statement::tx_chunk_facts(self.chunk_facts);
                self.write_statement(ctx, facts.chunks_mut(chunk).map(Ok))
            }
            Current::Large(statement) => self.write_statement(ctx, statement.chunks()?),
        }
    }

    /// Write one statement of a large transaction a chunk at a time, under
    /// a statement base (#550 spec §5): a rejected statement returns the
    /// working trees to it and leaves the transaction usable.
    #[cfg(not(target_arch = "wasm32"))]
    fn write_statement<C>(
        &mut self,
        ctx: &mut WriteContext,
        chunks: impl IntoIterator<Item = Result<C>>,
    ) -> Result<()>
    where
        C: std::ops::DerefMut<Target = [Fact]>,
    {
        use crate::storage::persistent_facts::ChunkError;
        let (WriteContext::File { pfs, .. }, Some(tx)) = (ctx, self.large.as_mut()) else {
            bail_coded!(
                ErrorCode::Int019,
                "a large statement without a large transaction"
            );
        };
        pfs.begin_statement(tx);
        for chunk in chunks {
            let written = match chunk {
                Ok(mut chunk) => pfs.write_large_chunk(tx, &mut chunk),
                Err(e) => Err(ChunkError::Statement(e)),
            };
            if let Err(ChunkError::Statement(e) | ChunkError::Failure(e)) = written {
                // A failure has failed the handle already; the base is
                // restored either way.
                let _ = pfs.end_statement(tx, false);
                return Err(e);
            }
        }
        pfs.end_statement(tx, true)
    }

    /// Commit what is staged. On an error the caller rolls back what is
    /// left (a large transaction's working state).
    fn commit(&mut self, ctx: &mut WriteContext, inner: &Inner) -> Result<Option<u64>> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(tx) = &self.large {
            // A failed handle is refused; the caller rolls the transaction back.
            refuse_if_failed(ctx)?;
            let version = tx.written_tx_count();
            if version.is_none() {
                self.rollback(ctx);
            } else if let (
                Some(tx),
                WriteContext::File {
                    pfs,
                    wal,
                    db_path,
                    wal_entry_count,
                },
            ) = (self.large.take(), ctx)
            {
                pfs.commit_large(tx)?;
                Minigraf::delete_wal(wal, db_path, wal_entry_count)?;
            }
            return Ok(version);
        }
        let facts_to_commit = self.staged.take_facts();

        if !facts_to_commit.is_empty() {
            let (facts_to_commit, tx_id) = Staged::checked_for_commit(facts_to_commit)?;
            refuse_if_failed(ctx)?;
            let tx_count = inner.fact_storage.allocate_tx_count()?;
            let stamped = Staged::stamp(facts_to_commit, tx_id, tx_count);

            // WAL write includes size validation — no separate check needed.

            // Write WAL entry FIRST — if this fails, no facts have been applied
            // to shared FactStorage, so nothing is published on this handle.
            let should_checkpoint = WriteTransaction::wal_write_stamped_batch(
                ctx,
                &inner.options,
                self.sync,
                tx_count,
                &stamped,
            )?;

            // WAL succeeded — now apply facts to shared FactStorage, in one
            // batch so no query sees part of the transaction (#554).
            #[cfg(all(test, not(target_arch = "wasm32")))]
            version_races::pause(version_races::Point::Allocated);
            let _ = inner.fact_storage.load_facts(stamped)?;
            #[cfg(all(test, not(target_arch = "wasm32")))]
            version_races::pause(version_races::Point::Published);

            // Trigger auto-checkpoint AFTER facts are in FactStorage so the
            // checkpoint captures the newly written facts.
            if should_checkpoint {
                Minigraf::do_checkpoint(&inner.fact_storage, ctx)?;
            }
            return Ok(Some(tx_count));
        }
        Ok(None)
    }

    /// Discard everything staged, and a large transaction's working state
    /// (#550 spec §4.4).
    fn rollback(&mut self, ctx: &mut WriteContext) {
        #[cfg(not(target_arch = "wasm32"))]
        if let (Some(tx), WriteContext::File { pfs, .. }) = (self.large.take(), ctx) {
            pfs.rollback_large(tx);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = ctx;
        self.staged.pending_facts.clear();
        self.staged.read_indexes = Default::default();
    }
}

impl<'a> WriteTransaction<'a> {
    /// Execute a Datalog command within this transaction.
    ///
    /// - **Writes** (transact / retract / update): staged; not durable until `commit()`.
    ///   Returns `Ok(QueryResult::Ok)` immediately (not `Transacted`/`Retracted`).
    /// - **Reads** (query): see committed facts in `FactStorage` **plus** all facts
    ///   buffered in this transaction (read-your-own-writes).
    /// - **Rules**: registered immediately into the shared rule registry.
    ///
    /// Use [`Self::execute_with`] for queries or updates with typed bind slots.
    ///
    /// # Errors
    ///
    /// Returns an error if parsing or execution fails.
    pub fn execute(&mut self, input: &str) -> Result<QueryResult, MinigrafError> {
        self.state
            .execute(&mut self.guard.ctx, self.inner, input)
            .map_err(MinigrafError::from)
    }

    /// Execute a `query` or bounded `update` with typed `$slot` bindings.
    ///
    /// Each call parses the input and substitutes bindings; this is not a prepared
    /// statement. Supply slot names without `$`. Unused bindings are ignored; the
    /// last binding wins if a name repeats. Other commands return `API-029`, even
    /// with empty bindings. Use [`Self::execute`] for literal writes and rules;
    /// it also accepts updates without slots. Unfilled slots there are `API-010`.
    ///
    /// # Semantics
    ///
    /// Updates require an explicit write transaction: [`WriteTransaction`],
    /// [`OwnedWriteTransaction`] or a binding's transaction, including the browser's
    /// `BrowserWriteTransaction` (`execute` / `executeWith`). Autocommit
    /// [`Minigraf::execute`], [`Minigraf::prepare`] and the REPL reject updates
    /// (`API-028`), as do the browser's database and prepared entry points.
    /// [`Minigraf::query`] returns `API-012`; read-only autocommit returns `API-014`.
    ///
    /// An update reads one pre-statement view, including earlier statements in
    /// this transaction but never its own writes. It returns [`QueryResult::Ok`];
    /// its writes are staged and are not durable until [`Self::commit`]. Queries
    /// return their ordinary [`QueryResult::QueryResults`].
    ///
    /// Templates are exactly `[E A V]` and preserve stored value types. An
    /// attribute must resolve to a real Keyword: a constant, a slot bound to
    /// `BindValue::Val(Value::Keyword(...))`, or a variable bound to a Keyword
    /// (including from a value position). Pseudo-attributes are rejected with
    /// `QRY-020`. Attribute slots in `:where` patterns remain `API-023`.
    ///
    /// Duplicate exact triples collapse. An assertion and retraction of the same
    /// triple conflict (`QRY-018`), taking precedence over write exhaustion
    /// (`QRY-017`); a work, memory or other discovery error can stop discovery
    /// first. There is no implicit replacement: retract the old value and assert
    /// the new one explicitly. Retractions withdraw whole triples. Assertions use
    /// `:valid-from` / `:valid-to`, defaulting to transaction time / forever;
    /// `:valid-at` and `:any-valid-time` only select matched data, not assertion
    /// windows. An empty match stages nothing, and an otherwise empty transaction
    /// takes no transaction count. Asserting an existing triple creates history,
    /// as `transact` does.
    ///
    /// Keyword/Ref matching is unchanged. `ref?` and `keyword?` test the
    /// representative value, not every stored value that joined it. To select
    /// exact Ref edges, bind the edge's value to its own variable, guard it with
    /// `ref?`, then compare it to the target. Registered user-defined functions,
    /// including those in called rules, are rejected in updates (`QRY-019`), but
    /// are permitted in queries through this method.
    ///
    /// # Budgets
    ///
    /// Both `:max-work` and `:max-writes` are required non-negative integers (or
    /// slots bound to `BindValue::Val(Value::Integer(n))`, `n >= 0`). Zero is a
    /// real limit. A zero-work update can succeed if discovery inspects nothing;
    /// an empty match can still exhaust work.
    ///
    /// `:max-work` charges each inspected stored version (including dead
    /// versions, lookahead, setup and cost probes), examined intermediate
    /// candidate (including rejected candidates and repeated probes), dictionary
    /// enumeration entry, and template attempt before deduplication. One counter
    /// covers all operators, rewound subplans and recursive rounds. Index routing,
    /// exact dictionary lookups, fixed prefix-end probes, applying the accepted
    /// delta, promotion and commit are not charged. Counts can differ by plan,
    /// representation and release; this is not a time, CPU or I/O limit.
    ///
    /// The first read lazily indexes only facts staged since the last read. This
    /// catch-up is outside both `:max-work` and the byte meter: one update may make
    /// one unbudgeted pass over that suffix. Repeated reads reuse the cache;
    /// discovery scans remain charged, and snapshots keep their captured prefix.
    /// Pending/staged same-attribute value probes may inspect all of that
    /// attribute's pending/staged facts
    /// ([#762](https://github.com/project-minigraf/minigraf/issues/762)); durable
    /// and large working-tree value probes remain target-local.
    ///
    /// `:max-writes` counts distinct assertions plus retractions after exact-triple
    /// deduplication, including absent retractions. It is checked after discovery,
    /// so it is neither an early-stop nor a memory bound.
    ///
    /// `:query-memory-limit` (else the database limit, unlimited by default) is an
    /// estimate in bytes over retained operator state, bindings, delta and
    /// deduplication state, not a total memory ceiling. Discovery temporaries are
    /// bounded in entries by charged work, not bytes: payload sizes, simultaneous
    /// representations, container overhead and fixed-batch exclusions also matter.
    /// Already-resident staging indexes and working trees are not query memory.
    /// Optional `:query-memory-limit`, `:max-derived-facts` and `:max-iterations`
    /// obey [`OpenOptions::allow_overrides`] (`API-025` if disallowed); the two
    /// required budgets are not overrides.
    ///
    /// # Errors
    ///
    /// - `API-022`: missing binding; `API-023`: a `:where` attribute slot;
    ///   `API-024`: wrong binding type, including a non-integer work/write cap
    ///   binding. A negative or non-integer cap literal, or a negative integer
    ///   cap binding, is `PRS-115`.
    /// - `API-029`: a command other than `query` or `update`.
    /// - `PRS-126`: unsupported update syntax; `PRS-127`: missing/repeated section;
    ///   `PRS-128`: template not exactly `[E A V]`; `PRS-129`: template variable
    ///   not bound in the outer `:where` scope. Other query parse errors can apply.
    /// - `QRY-012`: memory estimate exhausted; `QRY-016`: work exhausted;
    ///   `QRY-017`: write budget exhausted; `QRY-018`: assert/retract conflict;
    ///   `QRY-019`: registered callback; `QRY-020`: invalid instantiated template.
    /// - `API-019`: invalid assertion window.
    ///
    /// Binding, validation and discovery failures stage no fact effects; lazy
    /// read-cache catch-up may still have occurred. Storage failures during delta
    /// application, promotion or finalization retain failed-handle semantics:
    /// a failed handle refuses commit, rollback remains available, and no partial
    /// statement is committed. Do not assume every error leaves a usable handle.
    ///
    /// # Examples
    ///
    /// Replace a task's status, read it through a slotted query, then check the
    /// committed data:
    ///
    /// ```
    /// use minigraf::{BindValue, Minigraf, QueryResult, Value};
    ///
    /// let db = Minigraf::in_memory()?;
    /// let mut tx = db.begin_write()?;
    /// tx.execute("(transact [[:task :status :draft]])")?;
    /// tx.execute_with(
    ///     "(update [:where [?e :status :draft]
    ///               :retract [[?e :status :draft]] :assert [[?e :status $next]]
    ///               :max-work 100 :max-writes 2])",
    ///     &[("next", BindValue::Val(Value::Keyword(":ready".into())))],
    /// )?;
    /// let QueryResult::QueryResults { results, .. } = tx.execute_with(
    ///     "(query [:find ?status :where [?e :status ?status] [(= ?status $wanted)]])",
    ///     &[("wanted", BindValue::Val(Value::Keyword(":ready".into())))],
    /// )? else {
    ///     panic!("expected query results");
    /// };
    /// assert!(results == vec![vec![Value::Keyword(":ready".into())]]);
    /// tx.commit()?;
    /// let QueryResult::QueryResults { results, .. } =
    ///     db.execute("(query [:find ?status :where [:task :status ?status]])")?
    /// else {
    ///     panic!("expected query results");
    /// };
    /// assert!(results == vec![vec![Value::Keyword(":ready".into())]]);
    /// # Ok::<(), minigraf::MinigrafError>(())
    /// ```
    pub fn execute_with(
        &mut self,
        input: &str,
        bindings: &[(&str, crate::BindValue)],
    ) -> Result<QueryResult, MinigrafError> {
        self.state
            .execute_with(&mut self.guard.ctx, self.inner, input, bindings)
            .map_err(MinigrafError::from)
    }

    /// Find every live stored scalar [`Value::Ref`] to `target` in this write
    /// view. The newest transaction wins per triple; tied retractions win,
    /// and the last staged statement wins. Valid time is ignored, including
    /// future and expired assertions. Keywords, strings, sets and derived
    /// facts are excluded. Result order is unspecified.
    ///
    /// `max_links` bounds distinct live pairs; `max_records` bounds inspected
    /// versions across all layers, including retractions and superseded
    /// versions. Zero is a real limit. Exhaustion returns no partial list;
    /// require [`crate::IncomingRefs::Complete`] before staging a cascading
    /// delete. Retry with larger limits or abandon the delete on exhaustion.
    /// This read stages nothing, takes no transaction counter and does not
    /// promote or checkpoint. Failed write handles remain readable.
    ///
    /// # Errors
    /// Returns any lock, I/O or decoding error encountered by the lookup.
    ///
    /// ```
    /// use minigraf::{Minigraf, IncomingRefLimits, IncomingRefs};
    /// let db = Minigraf::in_memory().unwrap();
    /// let mut tx = db.begin_write().unwrap();
    /// let target = uuid::Uuid::nil();
    /// match tx.incoming_refs(target, IncomingRefLimits::new(100, 1000)).unwrap() {
    ///     IncomingRefs::Complete { links, .. } => assert!(links.is_empty()),
    ///     IncomingRefs::Exhausted { .. } => { /* retry or abandon delete */ }
    ///     _ => { /* future outcomes */ }
    /// }
    /// tx.rollback();
    /// ```
    pub fn incoming_refs(
        &mut self,
        target: crate::EntityId,
        limits: crate::IncomingRefLimits,
    ) -> Result<crate::IncomingRefs, MinigrafError> {
        self.state
            .incoming_refs(&self.guard.ctx, self.inner, target, limits)
            .map_err(MinigrafError::from)
    }

    /// This transaction's chunk size after the clamp, for tests.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn chunk(&self) -> usize {
        statement::tx_chunk_facts(self.state.chunk_facts)
    }

    /// Commit this transaction atomically and release the write lock.
    /// Use [`Self::commit_with_version`] to obtain its version.
    ///
    /// All buffered facts that this transaction commits are stamped with
    /// a single `tx_count` and `tx_id`. An ordinary file-backed commit writes
    /// those facts in one WAL entry before publishing them. The transaction's
    /// mode ([`TxOptions::synchronous`]) governs the sync. [`SyncMode::Full`]
    /// syncs the entry before publication and [`SyncMode::Normal`] skips it.
    /// A large transaction commits as a checkpoint in either mode.
    ///
    /// # Errors
    ///
    /// Validation, storage or fact application can fail. A failed WAL
    /// append leaves the facts unpublished on this handle, but recovery
    /// may find a complete entry. If a large transaction's final meta page
    /// sync fails, this handle does not show the transaction. After reopening,
    /// it is present in full if the new meta page survived, otherwise absent.
    ///
    /// An automatic checkpoint can fail after publication, as can WAL
    /// removal after a large commit. After an I/O error, reopen and check
    /// the data before retrying.
    /// See the [durability guide](https://github.com/project-minigraf/minigraf/blob/main/docs/DURABILITY.md#failures-while-running).
    pub fn commit(self) -> Result<(), MinigrafError> {
        self.commit_with_version().map(|_| ())
    }

    /// Commit as [`Self::commit`] does and return this transaction's version.
    ///
    /// `Some(v)` gives the `tx_count` stamped on every assertion and retraction
    /// this transaction recorded, even if the current answer did not change.
    /// `None` means the commit succeeded with no facts to record and used no
    /// transaction number.
    ///
    /// Within one open database and its clones, until the counter is exhausted,
    /// [`Cursor::snapshot_version`] is at least `v` exactly when the read's
    /// history contains this commit, even if filters hide its facts. Compare
    /// only within that open database. Numbers can be reused after a reopen.
    ///
    /// Versions exclude rules, registered functions and the current time.
    /// Success reflects the chosen sync mode and does not independently
    /// verify durability. Unsynced [`SyncMode::Normal`] writes can be lost.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::commit`]. An error carries no version.
    /// An automatic checkpoint can fail after publication, as can WAL removal
    /// after a large commit. After an I/O error, reopen and check the data
    /// before retrying. See the [durability guide](https://github.com/project-minigraf/minigraf/blob/main/docs/DURABILITY.md#failures-while-running).
    ///
    /// ```
    /// # use minigraf::{Minigraf, MinigrafError};
    /// # fn main() -> Result<(), MinigrafError> {
    /// let db = Minigraf::in_memory()?;
    /// let mut tx = db.begin_write()?;
    /// tx.execute("(transact [[:alice :age 30]])")?;
    /// let version = tx.commit_with_version()?.unwrap();
    /// let read = db.query("(query [:find ?age :where [?e :age ?age]])")?;
    /// assert_eq!(read.snapshot_version()?, version);
    /// assert_eq!(db.begin_write()?.commit_with_version()?, None);
    /// # Ok(())
    /// # }
    /// ```
    pub fn commit_with_version(mut self) -> Result<Option<u64>, MinigrafError> {
        let version = self
            .state
            .commit(&mut self.guard.ctx, self.inner)
            .map_err(MinigrafError::from)?;
        self.committed = true;
        set_write_tx_active(false);
        Ok(version)
    }

    /// Write a pre-stamped batch of facts to the WAL, synced if `sync` is
    /// `SyncMode::Full`.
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
        sync: SyncMode,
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
                // Lazily open the WAL writer if not already open.
                let wal_writer = Minigraf::open_wal(wal, db_path, pfs.generation())?;
                wal_writer.append_entry(tx_count, facts, sync)?;
                pfs.mark_dirty();
                *wal_entry_count = wal_entry_count.saturating_add(1);

                Ok(*wal_entry_count >= opts.wal_checkpoint_threshold)
            }
            #[cfg(not(target_arch = "wasm32"))]
            WriteContext::ReadOnly { .. } => bail_coded!(ErrorCode::Api014, "transact"),
        }
    }

    /// Explicitly roll back the transaction. Also happens implicitly on drop.
    pub fn rollback(mut self) {
        self.state.rollback(&mut self.guard.ctx);
        self.committed = true; // Suppress rollback in Drop
        set_write_tx_active(false);
    }
}

/// The facts a small transaction staged (#550 keeps a large one in working
/// trees instead), shared by [`WriteTransaction`], [`OwnedWriteTransaction`]
/// and the browser's transaction (#824), so all of them stage, read and
/// commit alike.
pub(crate) struct Staged {
    /// Facts buffered in this transaction (not yet committed to FactStorage).
    pub(crate) pending_facts: Vec<Fact>,
    incoming: crate::incoming::RefPositions,
    read_indexes: crate::graph::storage::StagedIndexes,
    /// Synthetic tx_count assigned to the next staged write batch.
    next_pending_tx_count: u64,
    /// Synthetic tx_id seed used to keep staged writes monotonic.
    next_pending_tx_id: TxId,
}

/// Walk only the target's committed, pending and staged records. Native and
/// browser transactions share this path without constructing a staged read view.
pub(crate) fn incoming_refs(
    snapshot: &Snapshot,
    staged: &Staged,
    target: crate::EntityId,
    limits: crate::IncomingRefLimits,
) -> Result<crate::IncomingRefs> {
    let mut lookup = crate::incoming::Lookup::new(limits);
    if let Some(reader) = &snapshot.committed {
        let done = reader.incoming_ref_records(
            target,
            lookup.remaining(),
            &mut |e, a, tx, asserted| {
                lookup.charge();
                lookup.record(e, a, tx, asserted);
            },
        )?;
        if !done {
            return Ok(lookup.finish(false));
        }
    }
    lookup.next_layer();
    if !snapshot.incoming_pending(target, &mut lookup)? {
        return Ok(lookup.finish(false));
    }
    lookup.next_layer();
    let done = staged
        .incoming
        .visit(target, &staged.pending_facts, &mut lookup);
    Ok(lookup.finish(done))
}

impl Staged {
    /// Nothing staged, on a store whose last `tx_count` is `current_tx_count`.
    pub(crate) fn new(current_tx_count: u64) -> Self {
        Staged {
            pending_facts: Vec::new(),
            incoming: crate::incoming::RefPositions::default(),
            read_indexes: crate::graph::storage::StagedIndexes::default(),
            next_pending_tx_count: current_tx_count.saturating_add(1),
            next_pending_tx_id: crate::graph::types::tx_id_now(),
        }
    }

    /// The `tx_id` the next staged statement is read at.
    pub(crate) fn next_tx_id(&self) -> TxId {
        std::cmp::max(crate::graph::types::tx_id_now(), self.next_pending_tx_id)
    }

    /// Stage buffered facts with stable synthetic read metadata.
    pub(crate) fn stage(&mut self, facts: Vec<Fact>) {
        let staged_tx_id = self.next_tx_id();
        let staged_tx_count = self.next_pending_tx_count;
        self.pending_facts.reserve(facts.len());
        for mut fact in facts {
            fact.tx_id = staged_tx_id;
            fact.tx_count = staged_tx_count;
            self.incoming.insert(&fact, self.pending_facts.len());
            self.pending_facts.push(fact);
        }
        self.next_pending_tx_id = staged_tx_id.saturating_add(1);
        self.next_pending_tx_count = self.next_pending_tx_count.saturating_add(1);
    }

    pub(crate) fn read_view(
        &mut self,
        work: Option<&crate::query::work::Work>,
    ) -> Result<crate::graph::storage::StagedStore> {
        self.read_indexes.snapshot(&self.pending_facts, work)
    }

    pub(crate) fn take_facts(&mut self) -> Vec<Fact> {
        self.read_indexes = Default::default();
        self.incoming = crate::incoming::RefPositions::default();
        std::mem::take(&mut self.pending_facts)
    }

    /// The staged `facts` a commit writes, and its `tx_id`, or the error that
    /// rejects the commit before it takes a `tx_count`.
    pub(crate) fn checked_for_commit(facts: Vec<Fact>) -> Result<(Vec<Fact>, TxId)> {
        // One tx_id cannot tell several versions of a fact apart, so the
        // last statement that wrote a triple decides it, as reads inside
        // the transaction already see (#477). Each statement passed
        // API-011 when staged, so every triple left has one window.
        let facts = keep_last_statement(facts);
        // Before allocating: a rejected transaction takes no tx_count.
        // A default `valid_from` becomes the commit time, so the windows
        // are checked again here (#436).
        let tx_id = crate::graph::types::tx_id_now();
        crate::graph::storage::check_valid_windows(&facts, tx_id)?;
        Ok((facts, tx_id))
    }

    /// Stamp `facts` with the commit's `tx_id` and `tx_count`.
    pub(crate) fn stamp(facts: Vec<Fact>, tx_id: TxId, tx_count: u64) -> Vec<Fact> {
        facts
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
            .collect()
    }
}

/// Keep, for each `(entity, attribute, value)`, only the staged records of
/// the newest statement that wrote it (#477). Staged facts carry their
/// statement's synthetic `tx_count`; the order of what is kept is unchanged.
fn keep_last_statement(facts: Vec<Fact>) -> Vec<Fact> {
    let keep = last_statement_mask(&facts);
    facts
        .into_iter()
        .zip(keep)
        .filter_map(|(fact, kept)| kept.then_some(fact))
        .collect()
}

/// For each of `facts`, whether [`keep_last_statement`] keeps it.
fn last_statement_mask(facts: &[Fact]) -> Vec<bool> {
    use crate::storage::index::encode_value;
    use std::collections::HashMap;

    let encoded: Vec<Vec<u8>> = facts.iter().map(|f| encode_value(&f.value)).collect();
    let mut newest: HashMap<(&crate::graph::types::EntityId, &str, &[u8]), u64> = HashMap::new();
    for (fact, value) in facts.iter().zip(&encoded) {
        let slot = newest
            .entry((&fact.entity, fact.attribute.as_str(), value.as_slice()))
            .or_insert(fact.tx_count);
        *slot = (*slot).max(fact.tx_count);
    }
    facts
        .iter()
        .zip(&encoded)
        .map(|(fact, value)| {
            newest.get(&(&fact.entity, fact.attribute.as_str(), value.as_slice()))
                == Some(&fact.tx_count)
        })
        .collect()
}

impl Drop for WriteTransaction<'_> {
    fn drop(&mut self) {
        if !self.committed {
            // Implicit rollback: pending facts are simply discarded.
            // No changes were made to the shared FactStorage during buffering,
            // so no cleanup is required there. A large transaction's working
            // pages are discarded (#550 spec §4.4).
            self.state.rollback(&mut self.guard.ctx);
            set_write_tx_active(false);
        }
    }
}

// ─── OwnedWriteTransaction ────────────────────────────────────────────────────

/// An explicit write transaction that owns what it needs (#824): it keeps
/// the database open, is `Send` and `'static`, and may begin on one thread
/// and run statements, commit, roll back or be dropped on another. Language
/// bindings hold it in their transaction objects. Begin one with
/// [`Minigraf::begin_write_owned`] or [`Minigraf::begin_write_owned_with`].
///
/// It stages, reads and commits exactly as a [`WriteTransaction`] given the
/// same statements and options does, and holds the database's write lock
/// until it finishes: a write, a checkpoint or a begin from another thread
/// waits until then, and a query from another thread reads the committed
/// state without waiting. On the thread that began it, every call on the
/// database that a `WriteTransaction` refuses is refused (`INT-001`) while
/// it is open, whichever thread uses the transaction meanwhile, and on the
/// thread running one of its statements (so a user function that calls back
/// into the database gets `INT-001`). A thread that did not begin it and,
/// between its statements, writes through the database waits on its own
/// transaction.
///
/// ```
/// use minigraf::Minigraf;
///
/// let db = Minigraf::in_memory().unwrap();
/// let mut tx = db.begin_write_owned().unwrap();
/// tx.execute(r#"(transact [[:alice :person/name "Alice"]])"#).unwrap();
/// let tx = std::thread::spawn(move || {
///     tx.execute(r#"(transact [[:alice :person/age 30]])"#).unwrap();
///     tx
/// })
/// .join()
/// .unwrap();
/// tx.commit().unwrap();
/// ```
///
/// Dropping it without committing rolls it back.
pub struct OwnedWriteTransaction {
    db: Minigraf,
    state: TxState,
    /// Set once the transaction committed, failed to commit or rolled back:
    /// the drop then has nothing to release.
    finished: bool,
}

impl std::fmt::Debug for OwnedWriteTransaction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnedWriteTransaction")
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl OwnedWriteTransaction {
    /// Execute a Datalog command within this transaction, as
    /// [`WriteTransaction::execute`] does: a `transact`/`retract`/`update` is staged
    /// and returns `QueryResult::Ok`, a query reads the committed state plus
    /// what is staged, and a rule is registered at once.
    ///
    /// # Errors
    ///
    /// As [`WriteTransaction::execute`]; update failures follow
    /// [`WriteTransaction::execute_with`]. `API-001` if the write lock is poisoned.
    pub fn execute(&mut self, input: &str) -> Result<QueryResult, MinigrafError> {
        // The write lock is this transaction's (`WriteSlot::owned`): no other
        // caller holds the mutex for longer than it takes to see that.
        let inner = &self.db.inner;
        let mut slot = inner
            .write_lock
            .lock()
            .map_err(|_| MinigrafError::from(err_coded!(ErrorCode::Api001)))?;
        // While the statement runs, this thread holds the write mutex: a user
        // function it calls must get INT-001 from the database, as on the
        // begin thread, not lock the mutex again or read outside the
        // transaction.
        let _running = RunningHere::enter();
        self.state
            .execute(&mut slot.ctx, inner, input)
            .map_err(MinigrafError::from)
    }

    /// Execute a query or bounded update with typed bindings.
    ///
    /// See [`WriteTransaction::execute_with`] for the shared semantics, budgets,
    /// errors and runnable example. This method may run on any thread; callbacks
    /// that reenter the database receive `INT-001`.
    ///
    /// # Errors
    ///
    /// As [`WriteTransaction::execute_with`], plus `API-001` if the write lock
    /// is poisoned.
    pub fn execute_with(
        &mut self,
        input: &str,
        bindings: &[(&str, crate::BindValue)],
    ) -> Result<QueryResult, MinigrafError> {
        let inner = &self.db.inner;
        let mut slot = inner
            .write_lock
            .lock()
            .map_err(|_| MinigrafError::from(err_coded!(ErrorCode::Api001)))?;
        let _running = RunningHere::enter();
        self.state
            .execute_with(&mut slot.ctx, inner, input, bindings)
            .map_err(MinigrafError::from)
    }

    /// Bounded incoming scalar references, with exactly the visibility,
    /// valid-time, exhaustion and read-only semantics of
    /// [`WriteTransaction::incoming_refs`]. Require a complete result before
    /// deleting. May run on any thread; both budgets apply across all layers.
    ///
    /// # Errors
    /// Returns read errors, or `API-001` if the write mutex is poisoned.
    pub fn incoming_refs(
        &mut self,
        target: crate::EntityId,
        limits: crate::IncomingRefLimits,
    ) -> Result<crate::IncomingRefs, MinigrafError> {
        let inner = &self.db.inner;
        let slot = inner
            .write_lock
            .lock()
            .map_err(|_| MinigrafError::from(err_coded!(ErrorCode::Api001)))?;
        let _running = RunningHere::enter();
        self.state
            .incoming_refs(&slot.ctx, inner, target, limits)
            .map_err(MinigrafError::from)
    }

    /// Commit as [`WriteTransaction::commit`] does and release the write lock.
    /// Use [`Self::commit_with_version`] to obtain its version.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`WriteTransaction::commit`], plus `API-001`
    /// if the write lock is poisoned. If a large transaction's final meta
    /// page sync fails, this handle does not show the transaction, but it
    /// may be present after reopening. An automatic checkpoint can fail
    /// after publication, as can WAL removal after a large commit. After
    /// an I/O error, reopen and check the data before retrying.
    /// See the [durability guide](https://github.com/project-minigraf/minigraf/blob/main/docs/DURABILITY.md#failures-while-running).
    pub fn commit(self) -> Result<(), MinigrafError> {
        self.commit_with_version().map(|_| ())
    }

    /// Commit and release the write lock, returning the `tx_count` of this
    /// transaction's assertions and retractions as `Some(v)`. A successful
    /// commit with no facts to record returns `None` and consumes no number.
    ///
    /// Within one open database and its clones, until the counter is exhausted,
    /// [`Cursor::snapshot_version`] is at least `v` exactly when the read's
    /// history contains this commit, even if filters hide its facts. Do not
    /// compare versions across opens. Rules, registered functions and the
    /// current time are outside the version.
    ///
    /// As with [`WriteTransaction::commit_with_version`], success reflects
    /// the chosen sync mode and does not independently verify durability.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::commit`], including `API-001` for
    /// a poisoned write lock. An error carries no version. An automatic
    /// checkpoint can fail after publication, as can WAL removal after a
    /// large commit. After an I/O error, reopen and check the data before
    /// retrying. See the [durability guide](https://github.com/project-minigraf/minigraf/blob/main/docs/DURABILITY.md#failures-while-running).
    ///
    /// ```
    /// # use minigraf::{Minigraf, MinigrafError};
    /// # fn main() -> Result<(), MinigrafError> {
    /// let db = Minigraf::in_memory()?;
    /// let mut tx = db.begin_write_owned()?;
    /// tx.execute("(transact [[:alice :age 30]])")?;
    /// let commit = std::thread::spawn(move || tx.commit_with_version());
    /// let version = commit.join().unwrap()?.unwrap();
    /// let read = db.query("(query [:find ?age :where [?e :age ?age]])")?;
    /// assert_eq!(read.snapshot_version()?, version);
    /// assert_eq!(db.begin_write_owned()?.commit_with_version()?, None);
    /// # Ok(())
    /// # }
    /// ```
    pub fn commit_with_version(mut self) -> Result<Option<u64>, MinigrafError> {
        let result = match self.db.inner.write_lock.lock() {
            Ok(mut slot) => {
                let committed = self.state.commit(&mut slot.ctx, &self.db.inner);
                if committed.is_err() {
                    self.state.rollback(&mut slot.ctx);
                }
                self.db.inner.release_owned(&mut slot);
                committed
            }
            Err(poisoned) => {
                let mut slot = poisoned.into_inner();
                self.state.rollback(&mut slot.ctx);
                self.db.inner.release_owned(&mut slot);
                Err(err_coded!(ErrorCode::Api001))
            }
        };
        self.finished = true;
        result.map_err(MinigrafError::from)
    }

    /// Roll the transaction back and release the write lock. Also happens
    /// when it is dropped open.
    pub fn rollback(mut self) {
        self.finish_rollback();
    }

    fn finish_rollback(&mut self) {
        if self.finished {
            return;
        }
        // A poisoned lock is still released: the transaction ends either way.
        let mut slot = self
            .db
            .inner
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.state.rollback(&mut slot.ctx);
        self.db.inner.release_owned(&mut slot);
        self.finished = true;
    }
}

/// Marks the current thread as running a transaction statement (the
/// thread-local flag `refuse_reentry` reads) until dropped, then restores it.
struct RunningHere(bool);

impl RunningHere {
    fn enter() -> Self {
        let was = is_write_tx_active();
        set_write_tx_active(true);
        RunningHere(was)
    }
}

impl Drop for RunningHere {
    fn drop(&mut self) {
        set_write_tx_active(self.0);
    }
}

impl Drop for OwnedWriteTransaction {
    fn drop(&mut self) {
        self.finish_rollback();
    }
}

// ─── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    #[test]
    fn staged_snapshot_keeps_its_prefix_and_defaults() {
        let storage = FactStorage::new();
        let mut staged = Staged::new(0);
        let fact = Fact::with_valid_time(
            uuid::Uuid::from_u128(1),
            ":a".into(),
            Value::Integer(1),
            0,
            0,
            VALID_FROM_USE_TX_TIME,
            i64::MAX,
        );
        staged.stage(vec![fact.clone(), fact]);
        let before = storage
            .snapshot()
            .unwrap()
            .with_staged(staged.read_view(None).unwrap());
        let concurrent = before.clone();
        let reader = std::thread::spawn(move || {
            for _ in 0..100 {
                let facts = concurrent
                    .pending_records(crate::storage::Scan::All, &crate::storage::TxBound::All)
                    .unwrap();
                assert_eq!(facts.len(), 1);
                assert!(facts[0].asserted);
            }
        });
        staged.stage(vec![Fact::retract(
            uuid::Uuid::from_u128(1),
            ":a".into(),
            Value::Integer(1),
            0,
        )]);
        let after = storage
            .snapshot()
            .unwrap()
            .with_staged(staged.read_view(None).unwrap());
        let old = before.pending_range(0, usize::MAX).unwrap();
        let new = after.pending_range(0, usize::MAX).unwrap();
        assert_eq!(old.len(), 1);
        assert_eq!(new.len(), 2);
        assert!(old[0].asserted);
        assert!(!new[1].asserted);
        assert_eq!(old[0].valid_from, old[0].tx_id.cast_signed());
        assert_eq!(staged.pending_facts[0].valid_from, VALID_FROM_USE_TX_TIME);
        assert_eq!(before.pending_len(), 1);
        assert_eq!(after.pending_len(), 2);
        let retained = before
            .pending_records(crate::storage::Scan::All, &crate::storage::TxBound::All)
            .unwrap();
        assert_eq!(retained.len(), 1);
        assert!(retained[0].asserted);
        reader.join().unwrap();
    }

    #[test]
    fn rollback_resets_staged_read_cache() {
        let db = Minigraf::in_memory().unwrap();
        let mut tx = db.begin_write().unwrap();
        let query = "(query [:find ?v :where [?e :a ?v]])";
        tx.execute("(transact [[:e :a 1]])").unwrap();
        let result = tx.execute(query).unwrap();
        assert!(
            matches!(result, QueryResult::QueryResults { results, .. } if results == vec![vec![Value::Integer(1)]])
        );

        tx.state.rollback(&mut tx.guard.ctx);
        let result = tx.execute(query).unwrap();
        assert!(matches!(result, QueryResult::QueryResults { results, .. } if results.is_empty()));

        tx.execute("(transact [[:e :a 2]])").unwrap();
        let result = tx.execute(query).unwrap();
        assert!(
            matches!(result, QueryResult::QueryResults { results, .. } if results == vec![vec![Value::Integer(2)]])
        );
    }

    #[test]
    fn staged_index_batches_resume_in_both_orders() {
        use std::fmt::Write;
        let db = Minigraf::in_memory().unwrap();
        let mut tx = db.begin_write().unwrap();
        for batch in 0..3 {
            let mut statement = String::from("(transact [");
            for i in (batch * 500..(batch + 1) * 500).rev() {
                write!(statement, "[:e{i} :a {i}][:e{i} :b {i}][:e{i} :a {i}]").unwrap();
            }
            statement.push_str("])");
            tx.execute(&statement).unwrap();
        }
        tx.execute("(retract [[:e0 :a 0][:e1499 :a 1499]])")
            .unwrap();
        let expected: Vec<_> = (1..1499).map(|i| vec![Value::Integer(i)]).collect();
        for _ in 0..2 {
            let result = tx
                .execute("(query [:find ?v :where [?e :a ?v] :order-by [?v :asc]])")
                .unwrap();
            assert!(
                matches!(result, QueryResult::QueryResults { results, .. } if results == expected)
            );
            let result = tx
                .execute("(query [:find ?v :where [?e ?a ?v] :order-by [?v :asc]])")
                .unwrap();
            let expected: Vec<_> = (0..1500)
                .flat_map(|i| {
                    std::iter::repeat_n(
                        vec![Value::Integer(i)],
                        if i == 0 || i == 1499 { 1 } else { 2 },
                    )
                })
                .collect();
            assert!(
                matches!(result, QueryResult::QueryResults { results, .. } if results == expected)
            );
        }
        tx.commit().unwrap();
    }

    #[test]
    fn staged_reads_incremental() {
        use std::fmt::Write;
        for (file, owned) in [(false, false), (false, true), (true, false), (true, true)] {
            let dir = tempfile::tempdir().unwrap();
            let db = if file {
                Minigraf::open_with_options(
                    dir.path().join("staged.graph"),
                    OpenOptions::default().transaction_chunk_facts(1_000_000),
                )
                .unwrap()
            } else {
                Minigraf::in_memory().unwrap()
            };
            db.execute("(transact [[:target :wanted 1]])").unwrap();
            let mut unrelated = String::from("(transact [");
            for i in 0..100_000 {
                write!(unrelated, "[:other{i} :unrelated {i}]").unwrap();
            }
            unrelated.push_str("])");
            let query = "(query [:find ?v :where [:target :wanted ?v]])";
            let queries = [
                query,
                "(query [:find ?v :where [:target ?a ?v]])",
                "(query [:find ?v :where [?e :wanted ?v]])",
            ];
            let baseline = {
                let mut tx = db.begin_write().unwrap();
                tx.execute("(retract [[:target :wanted 1]])").unwrap();
                tx.execute("(transact [[:target :wanted 2]])").unwrap();
                tx.execute(query).unwrap();
                let baseline: Vec<_> = queries.iter().map(|query| {
                    crate::incoming::enumeration();
                    let before = tx.execute(query).unwrap();
                    let work = crate::incoming::enumeration();
                    assert!(matches!(before, QueryResult::QueryResults { results, .. } if results == vec![vec![Value::Integer(2)]]));
                    work
                }).collect();
                tx.rollback();
                baseline
            };
            let check = |execute: &mut dyn FnMut(&str) -> QueryResult| {
                execute("(retract [[:target :wanted 1]])");
                execute("(transact [[:target :wanted 2]])");
                execute(&unrelated);
                crate::incoming::enumeration();
                execute(query);
                let first = crate::incoming::enumeration().0;
                assert_eq!(first, baseline[0].0 + 100_002);
                for _ in 0..2 {
                    for (query, baseline) in queries.iter().zip(&baseline) {
                        crate::incoming::enumeration();
                        let after = execute(query);
                        let work = crate::incoming::enumeration();
                        assert!(
                            matches!(after, QueryResult::QueryResults { results, .. } if results == vec![vec![Value::Integer(2)]])
                        );
                        assert!(
                            work.0 <= baseline.0 + 2,
                            "unrelated staged records must not be enumerated per read: {} vs {}",
                            work.0,
                            baseline.0
                        );
                    }
                }
                execute("(retract [[:target :wanted 2]])");
                execute("(transact [[:target :wanted 3]])");
                crate::incoming::enumeration();
                assert!(
                    matches!(execute(query), QueryResult::QueryResults { results, .. } if results == vec![vec![Value::Integer(3)]])
                );
                let catch_up = crate::incoming::enumeration().0;
                execute(query);
                assert_eq!(catch_up, crate::incoming::enumeration().0 + 2);
            };
            if owned {
                let mut tx = db.begin_write_owned().unwrap();
                check(&mut |q| tx.execute(q).unwrap());
                tx.commit().unwrap();
            } else {
                let mut tx = db.begin_write().unwrap();
                check(&mut |q| tx.execute(q).unwrap());
                tx.commit().unwrap();
            }
            assert!(
                matches!(db.execute("(query [:find ?v :where [:target :wanted ?v]])").unwrap(), QueryResult::QueryResults { results, .. } if results == vec![vec![Value::Integer(3)]])
            );
        }
    }

    use super::*;
    use crate::graph::types::VALID_TIME_FOREVER;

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

    // ── same triple in several statements (#477) ─────────────────────────────

    #[test]
    fn keep_last_statement_drops_earlier_records_of_a_triple() {
        let e = uuid::Uuid::from_u128(1);
        let staged = |v: i64, tx_count: u64, asserted: bool| {
            let mut f = if asserted {
                Fact::new(e, ":a".to_string(), Value::Integer(v), 0)
            } else {
                Fact::retract(e, ":a".to_string(), Value::Integer(v), 0)
            };
            f.tx_count = tx_count;
            f
        };
        let kept = keep_last_statement(vec![
            staged(1, 10, true),
            staged(2, 10, true),
            staged(1, 11, false),
            staged(3, 11, false),
            staged(3, 12, true),
            staged(3, 12, true),
        ]);
        let got: Vec<(i64, u64, bool)> = kept
            .iter()
            .map(|f| match f.value {
                Value::Integer(v) => (v, f.tx_count, f.asserted),
                _ => (0, 0, false),
            })
            .collect();
        assert_eq!(
            got,
            vec![(2, 10, true), (1, 11, false), (3, 12, true), (3, 12, true)],
            "each triple keeps its newest statement, in order"
        );
    }

    /// A default `valid_from` becomes the commit time, so a `valid_to` that
    /// was still ahead when staged but is behind at commit is API-019 (#436).
    #[test]
    fn commit_rejects_window_that_ended_before_commit_time() {
        let db = Minigraf::in_memory().unwrap();
        let mut tx = db.begin_write().unwrap();
        tx.execute(r#"(transact [[:alice :person/age 30]])"#)
            .unwrap();
        let soon = crate::graph::types::tx_id_now().saturating_add(20);
        for f in &mut tx.state.staged.pending_facts {
            f.valid_to = soon.cast_signed();
        }
        while crate::graph::types::tx_id_now() <= soon {
            std::thread::yield_now();
        }
        let err = tx.commit().expect_err("window ends before the commit time");
        assert_eq!(err.code(), "API-019");
        assert_eq!(db.current_tx_count(), 0, "no tx_count taken");
    }

    /// A failed commit of an owned transaction finishes it, rolls it back
    /// and releases the write lock (#824).
    #[test]
    fn owned_commit_failure_releases_the_lock() {
        let db = Minigraf::in_memory().unwrap();
        let mut tx = db.begin_write_owned().unwrap();
        tx.execute(r#"(transact [[:alice :person/age 30]])"#)
            .unwrap();
        let soon = crate::graph::types::tx_id_now().saturating_add(20);
        for f in &mut tx.state.staged.pending_facts {
            f.valid_to = soon.cast_signed();
        }
        while crate::graph::types::tx_id_now() <= soon {
            std::thread::yield_now();
        }
        let err = tx.commit().expect_err("window ends before the commit time");
        assert_eq!(err.code(), "API-019");
        assert_eq!(db.current_tx_count(), 0, "no tx_count taken");
        db.execute(r#"(transact [[:bob :person/age 40]])"#)
            .expect("the write lock is free");
        assert_eq!(db.current_tx_count(), 1);
    }

    /// A panic inside an owned transaction's statement poisons the write
    /// lock: the transaction still finishes and later calls see API-001, as
    /// after any poisoning (#824).
    #[test]
    fn owned_tx_finishes_on_a_poisoned_lock() {
        let db = Minigraf::in_memory().unwrap();
        let tx = db.begin_write_owned().unwrap();
        let poison = db.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poison.inner.write_lock.lock().unwrap();
            panic!("poison the write lock");
        })
        .join();
        assert_eq!(tx.commit().expect_err("poisoned").code(), "API-001");
        let slot = db
            .inner
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!slot.owned, "the commit released the write lock");
        drop(slot);
        let tx = db.begin_write_owned();
        assert_eq!(tx.expect_err("poisoned").code(), "API-001");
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

        let mut as_of_timestamp = crate::temporal::millis_to_timestamp_string(tx_id).unwrap();
        as_of_timestamp.pop(); // Replace the trailing Z with millisecond precision.
        as_of_timestamp.push_str(&format!(".{:03}Z", tx_id.rem_euclid(1000)));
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

        db.inner.functions.poison();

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
    #[allow(deprecated)] // every field, `max_results` too
    fn test_open_with_options_custom_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.graph");

        let opts = OpenOptions {
            wal_checkpoint_threshold: 5,
            page_cache_size: 256,
            max_derived_facts: 100_000,
            max_results: 1_000_000,
            max_iterations: 1_000,
            allow_unlocked: false,
            synchronous: SyncMode::Full,
            read_only: false,
            query_memory_limit: usize::MAX,
            transaction_chunk_facts: 65_536,
            allow_overrides: Overridable::DEFAULTS.to_vec(),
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
            // no .wal file exists yet, so open_with_options leaves `wal: None` and
            // the first write creates it lazily.
            let opts = OpenOptions {
                synchronous: SyncMode::Normal,
                wal_checkpoint_threshold: usize::MAX,
                ..OpenOptions::default()
            };
            let db = opts.path(&path).open().unwrap();
            db.execute(r#"(transact [[:alice :name "Alice"]])"#)
                .unwrap();

            // The writer keeps no mode (#871): the append was not synced.
            assert_eq!(
                db.wal_synced(),
                Some(false),
                "lazy-reopen call site should honor opts.synchronous"
            );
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
        // exists on disk from the previous block, so this reopen constructs the
        // WalWriter eagerly instead of lazily on first write.
        let db = OpenOptions::new()
            .synchronous(SyncMode::Normal)
            .path(&path)
            .open()
            .unwrap();

        assert_eq!(
            db.wal_synced(),
            Some(true),
            "WAL should be opened eagerly since the .wal file pre-existed"
        );
        db.execute(r#"(transact [[:bob :name "Bob"]])"#).unwrap();
        assert_eq!(
            db.wal_synced(),
            Some(false),
            "initial-open call site should honor opts.synchronous"
        );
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
        // After this, WriteContext::File { wal: None } so the next commit will
        // try to create a new WAL file at wal_path.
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

        crate::storage::fault::arm(crate::storage::fault::Fault::Torn(9), 0);
        db.execute("(transact [[:b :name \"B\"]])")
            .expect_err("the torn append fails");
        crate::storage::fault::disarm();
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
        let low_opts = OpenOptions::default().max_derived_facts(5);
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
        let high_opts = OpenOptions::default().max_derived_facts(100_000);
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

    /// A chain a → b → c → d → e → f and transitive `reachable`: 15 pairs
    /// derived, never more than 5 new in one iteration.
    fn chain_db(opts: OpenOptions) -> Minigraf {
        let db = Minigraf::in_memory_with_options(opts).unwrap();
        db.execute(
            "(transact [[:a :edge :b] [:b :edge :c] [:c :edge :d] [:d :edge :e] [:e :edge :f]])",
        )
        .unwrap();
        db.execute("(rule [(reachable ?x ?y) [?x :edge ?y]])")
            .unwrap();
        db.execute("(rule [(reachable ?x ?y) [?x :edge ?z] (reachable ?z ?y)])")
            .unwrap();
        db
    }

    const CHAIN_QUERY: &str = "(query [:find ?x ?y :where (reachable ?x ?y)])";

    fn chain_code(db: &Minigraf, query: &str) -> Option<String> {
        db.execute(query).err().map(|e| e.code().to_string())
    }

    #[test]
    fn max_derived_facts_limits_the_total_not_one_iteration() {
        // #553: the limit counts every fact derived, across iterations.
        let db = chain_db(OpenOptions::default().max_derived_facts(15));
        assert_eq!(chain_code(&db, CHAIN_QUERY), None, "15 derived facts fit");
        let db = chain_db(OpenOptions::default().max_derived_facts(14));
        let err = db.execute(CHAIN_QUERY).unwrap_err();
        assert_eq!(err.code(), "INT-020");
        assert!(
            err.to_string().contains("Max derived facts (14) exceeded"),
            "INT-020 names derived facts"
        );
    }

    #[test]
    #[allow(deprecated)]
    fn max_results_is_an_alias_and_the_lower_limit_applies() {
        let int020 = Some("INT-020".to_string());
        let db = chain_db(OpenOptions::default().max_results(14));
        assert_eq!(chain_code(&db, CHAIN_QUERY), int020, "alias alone");
        let db = chain_db(OpenOptions::default().max_results(15));
        assert_eq!(chain_code(&db, CHAIN_QUERY), None, "alias alone, enough");
        let db = chain_db(
            OpenOptions::default()
                .max_derived_facts(14)
                .max_results(1_000),
        );
        assert_eq!(
            chain_code(&db, CHAIN_QUERY),
            int020,
            "max_derived_facts lower"
        );
        let db = chain_db(
            OpenOptions::default()
                .max_derived_facts(1_000)
                .max_results(14),
        );
        assert_eq!(chain_code(&db, CHAIN_QUERY), int020, "max_results lower");
    }

    #[test]
    #[allow(deprecated)]
    fn max_derived_facts_alone_raises_the_limit_above_the_default() {
        // The alias has no limit of its own unless set (#553).
        let opts = OpenOptions::default().max_derived_facts(2_000_000);
        assert_eq!(opts.limits().max_derived_facts, 2_000_000);
        assert_eq!(OpenOptions::default().limits().max_derived_facts, 1_000_000);
        assert_eq!(
            OpenOptions::default()
                .max_results(2_000_000)
                .limits()
                .max_derived_facts,
            1_000_000,
            "the alias does not raise the limit"
        );
    }

    #[test]
    fn per_query_limits_replace_the_database_limit_and_the_lower_applies() {
        let int020 = Some("INT-020".to_string());
        let q = |opts: &str| format!("(query [:find ?x ?y :where (reachable ?x ?y) {opts}])");
        let db = chain_db(OpenOptions::default().max_derived_facts(14));
        assert_eq!(
            chain_code(&db, &q(":max-derived-facts 15")),
            None,
            "replaces"
        );
        assert_eq!(
            chain_code(&db, &q(":max-results 15")),
            None,
            "alias replaces"
        );
        let db = chain_db(OpenOptions::default());
        assert_eq!(chain_code(&db, &q(":max-results 14")), int020, "alias");
        assert_eq!(
            chain_code(&db, &q(":max-derived-facts 15 :max-results 14")),
            int020,
            ":max-results lower"
        );
        assert_eq!(
            chain_code(&db, &q(":max-derived-facts 14 :max-results 15")),
            int020,
            ":max-derived-facts lower"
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

#[cfg(all(test, not(target_arch = "wasm32")))]
mod incoming_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod update_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod commit_version_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) mod version_races;
