//! Fault-injection matrix through the whole `Minigraf` write path (#390).
//!
//! Each case builds a file database (checkpointed facts, multi-valued and
//! retracted facts, long values, entries pending in the WAL), arms one fault
//! at the `k`-th write or sync of one operation, runs the operation, and
//! then:
//!
//! - checks that a later write either succeeds or is refused with WAL-007 or
//!   STG-046, and that after a failed checkpoint another one is STG-046
//!   (never retried);
//! - kills the handle (no close-time checkpoint) and reopens with working
//!   I/O: the facts are exactly what the handle held, plus, only when the
//!   transaction's own write failed, that whole transaction or none of it.
//!   `verify` finds nothing;
//! - commits once more, kills, reopens, and finds that commit too.
//!
//! `k` runs from 0 until the operation finishes without reaching the fault.
//!
//! The mixed-mode operations ([`Mix`], #871) commit `X` through
//! `begin_write_with` with a WAL sync mode other than the database's, or
//! after entries committed without a sync. A lost sync may then lose those
//! entries, so their reopen check is the prefix guarantee instead.
//!
//! The transaction cases run again through an `OwnedWriteTransaction`
//! (#824), which shares the borrowed transaction's staging and commit but
//! holds the write lock differently: [`with_owned`].

use crate::db::{Minigraf, OpenOptions, SyncMode, TxOptions};
use crate::fact_log::FactFilter;
use crate::storage::fault::{self, Fault, Site};
use std::path::Path;

/// One fact version, comparable across handles.
type Rec = (String, String, String, u64, u64, i64, i64, bool);

fn snapshot(db: &Minigraf) -> Vec<Rec> {
    let mut v: Vec<Rec> = db
        .fact_log(&FactFilter::new())
        .unwrap()
        .map(|r| {
            let r = r.unwrap();
            (
                r.entity.to_string(),
                r.attribute,
                format!("{:?}", r.value),
                r.tx_count,
                r.tx_id,
                r.valid_from,
                r.valid_to,
                r.asserted,
            )
        })
        .collect();
    v.sort();
    v
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    /// A transact appended to an existing WAL.
    Transact,
    /// A transact that creates the WAL (header, directory sync).
    TransactNewWal,
    /// A transact whose WAL entry reaches the checkpoint threshold.
    AutoCheckpoint,
    /// `checkpoint()` with entries pending.
    Checkpoint,
    /// Dropping the handle: the close-time checkpoint.
    Close,
    /// `rebuild_indexes()` with entries pending.
    Rebuild,
    /// A large transaction (#550): chunks written into working trees and
    /// committed as a checkpoint. `one_slot`: on a file never checkpointed,
    /// with one valid meta slot; else on the file `build` makes. `wal`: with
    /// entries pending in the WAL beforehand, else with no WAL. `tx`: as a
    /// `WriteTransaction` of several statements (statement bases).
    Large { one_slot: bool, wal: bool, tx: bool },
}

impl Op {
    /// Whether the operation writes its own transaction (`X`).
    fn writes_x(self) -> bool {
        matches!(
            self,
            Op::Transact | Op::TransactNewWal | Op::AutoCheckpoint | Op::Large { .. }
        )
    }

    /// The transaction the operation writes, and how many records it leaves.
    fn x(self) -> (&'static str, usize) {
        match self {
            Op::Large { tx: true, .. } => (X_LARGE, X_TX_FACTS),
            Op::Large { .. } => (X_LARGE, X_LARGE_FACTS),
            _ => (X, X_FACTS),
        }
    }
}

const X: &str = r#"(transact [[:x1 :p/x 1] [:x1 :p/x 2] [:x2 :p/xlong "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"]])"#;
const X_FACTS: usize = 3;

/// A large transaction at a chunk size of [`LARGE_CHUNK`]: several values of
/// one attribute, long values shared by two facts, and a repeated fact, which
/// is stored once.
const X_LARGE: &str = r#"(transact [[:x1 :p/x 1] [:x1 :p/x 2] [:x1 :p/x 3]
    [:x2 :p/xlong "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"]
    [:x3 :p/xlong "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"]
    [:x4 :p/x 4] [:x5 :p/x 5] [:x1 :p/x 1] [:x6 :p/xref :x1] [:x7 :p/x 7] [:x8 :p/x 8]])"#;
const X_LARGE_FACTS: usize = 10;
const LARGE_CHUNK: usize = 3;

/// A `WriteTransaction` around [`X_LARGE`]: a staged statement first, then,
/// after it, a statement that fails `API-011` after writing a chunk and one
/// that repeats and changes earlier statements' triples. It leaves
/// [`X_TX_FACTS`] records.
const X_TX_BEFORE: &str = "(transact [[:x1 :p/x 1] [:x9 :p/x 9]])";
const X_TX_FAILS: &str = r#"(transact [[:x11 :p/x 1 {:valid-from "2020-01-01T00:00:00Z"}]
    [:x12 :p/x 1] [:x13 :p/x 1] [:x11 :p/x 1 {:valid-from "2021-01-01T00:00:00Z"}]])"#;
const X_TX_AFTER: &str =
    r#"(transact [[:x1 :p/x 2 {:valid-from "2020-01-01T00:00:00Z"}] [:x10 :p/x 10] [:x9 :p/x 9]])"#;
const X_TX_FACTS: usize = 12;

thread_local! {
    /// Run the transaction cases through `begin_write_owned_with` (#824).
    static OWNED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with the transaction cases using an `OwnedWriteTransaction`.
fn with_owned(f: impl FnOnce()) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            OWNED.with(|o| o.set(false));
        }
    }
    OWNED.with(|o| o.set(true));
    let _reset = Reset;
    f();
}

/// A transaction of either kind, as [`with_owned`] chose.
enum AnyTx<'a> {
    Borrowed(crate::db::WriteTransaction<'a>),
    Owned(crate::db::OwnedWriteTransaction),
}

impl AnyTx<'_> {
    fn begin(db: &Minigraf, options: TxOptions) -> Result<AnyTx<'_>, crate::MinigrafError> {
        if OWNED.with(std::cell::Cell::get) {
            db.begin_write_owned_with(options).map(AnyTx::Owned)
        } else {
            db.begin_write_with(options).map(AnyTx::Borrowed)
        }
    }

    fn execute(&mut self, stmt: &str) -> Result<crate::QueryResult, crate::MinigrafError> {
        match self {
            AnyTx::Borrowed(tx) => tx.execute(stmt),
            AnyTx::Owned(tx) => tx.execute(stmt),
        }
    }

    fn commit(self) -> Result<(), crate::MinigrafError> {
        match self {
            AnyTx::Borrowed(tx) => tx.commit(),
            AnyTx::Owned(tx) => tx.commit(),
        }
    }
}

/// Run the `WriteTransaction` of `Op::Large { tx: true, .. }`.
fn large_write_tx(db: &Minigraf) -> Result<(), crate::MinigrafError> {
    let mut tx = AnyTx::begin(db, TxOptions::default())?;
    tx.execute(X_TX_BEFORE)?;
    tx.execute(X_LARGE)?;
    match tx.execute(X_TX_FAILS) {
        Err(e) if e.code() == "API-011" => {}
        Err(e) => return Err(e),
        Ok(_) => panic!("a statement with two windows of a triple was accepted"),
    }
    tx.execute(X_TX_AFTER)?;
    tx.commit()
}

fn open(path: &Path, op: Op) -> Minigraf {
    let threshold = if op == Op::AutoCheckpoint { 3 } else { 1000 };
    OpenOptions::new()
        .wal_checkpoint_threshold(threshold)
        .path(path)
        .open()
        .expect("open")
}

/// `n` facts on entities `<prefix>0..n`, some with long values.
fn bulk(prefix: &str, n: usize) -> String {
    let mut s = String::from("(transact [");
    for i in 0..n {
        s.push_str(&format!(
            "[:{prefix}{i} :p/n {i}] [:{prefix}{i} :p/name \"name {prefix} {i}\"]"
        ));
        if i % 25 == 0 {
            s.push_str(&format!(
                "[:{prefix}{i} :p/long \"{}\"]",
                "l".repeat(80 + i % 7)
            ));
        }
    }
    s.push_str("])");
    s
}

/// A database committed over two checkpoints (multi-level trees, a free
/// list, multi-valued and retracted facts, long values) and, except for
/// `TransactNewWal`, two entries pending in the WAL.
fn build(path: &Path, op: Op) -> Minigraf {
    let db = open(path, op);
    fill(&db, op);
    db
}

/// The commits of [`build`], on `db`.
fn fill(db: &Minigraf, op: Op) {
    if let Op::Large {
        one_slot: true,
        wal,
        ..
    } = op
    {
        if wal {
            db.execute(&bulk("c", 20)).unwrap();
            db.execute(r#"(transact [[:e1 :p/tag "c"] [:e3 :p/ref :e1]])"#)
                .unwrap();
        }
        return;
    }
    db.execute(&bulk("a", 150)).unwrap();
    db.execute(r#"(transact [[:e1 :p/tag "a"] [:e1 :p/tag "b"] [:e2 :p/n 1]])"#)
        .unwrap();
    db.checkpoint().unwrap();
    db.execute(&bulk("b", 150)).unwrap();
    db.execute(r#"(retract [[:e1 :p/tag "a"] [:a7 :p/n 7]])"#)
        .unwrap();
    db.checkpoint().unwrap();
    if !matches!(op, Op::TransactNewWal | Op::Large { wal: false, .. }) {
        db.execute(&bulk("c", 20)).unwrap();
        db.execute(r#"(transact [[:e1 :p/tag "c"] [:e3 :p/ref :e1]])"#)
            .unwrap();
    }
}

/// The records `after` has beyond `before`, if `before` is all in `after`.
fn extra(before: &[Rec], after: &[Rec]) -> Option<Vec<Rec>> {
    let mut rest = after.to_vec();
    for r in before {
        let i = rest.iter().position(|x| x == r)?;
        rest.remove(i);
    }
    Some(rest)
}

/// Whether `recs` is exactly one whole `X` transaction of `op`.
fn is_whole_x(recs: &[Rec], op: Op) -> bool {
    recs.len() == op.x().1
        && recs.iter().all(|r| r.1.starts_with(":p/x") && r.7)
        && recs.iter().all(|r| r.3 == recs[0].3)
}

fn code(e: crate::MinigrafError) -> &'static str {
    e.code()
}

fn reopen_and_check(path: &Path, op: Op, live: &[Rec], x_failed: bool) {
    let db = open(path, op);
    let reopened = snapshot(&db);
    let more = extra(live, &reopened).expect("a fact the handle held was lost");
    assert!(
        more.is_empty() || (x_failed && is_whole_x(&more, op)),
        "reopened file holds facts the handle never committed, or part of one"
    );
    let report = db.verify().unwrap();
    assert!(report.problems.is_empty(), "verify after reopen");

    // One more commit after recovery must survive a kill.
    db.execute(r#"(transact [[:z :p/z "after"]])"#).unwrap();
    let with_z = snapshot(&db);
    db.kill();
    let db = open(path, op);
    assert!(snapshot(&db) == with_z, "a commit after recovery was lost");
    assert!(db.verify().unwrap().problems.is_empty(), "verify after Z");
    db.kill();
}

/// Run `op` with `fault` at every call index. Returns how many indexes hit.
fn run(op: Op, f: Fault) -> u64 {
    let mut hits = 0;
    for k in 0u64.. {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.graph");
        let db = build(&path, op);
        let before = snapshot(&db);

        fault::arm(f, k);
        let (result, db) = match op {
            Op::Transact | Op::TransactNewWal | Op::AutoCheckpoint => {
                (db.execute(X).map(|_| ()), Some(db))
            }
            Op::Large { tx, .. } => {
                let _chunk =
                    crate::query::datalog::parser::statement::set_tx_chunk_facts(Some(LARGE_CHUNK));
                let result = if tx {
                    large_write_tx(&db)
                } else {
                    db.execute(X_LARGE).map(|_| ())
                };
                (result, Some(db))
            }
            Op::Checkpoint => (db.checkpoint(), Some(db)),
            Op::Rebuild => (db.rebuild_indexes(), Some(db)),
            Op::Close => {
                drop(db);
                (Ok(()), None)
            }
        };
        let tripped = fault::disarm();

        let live = match db {
            Some(db) => {
                let live = snapshot(&db);
                let applied = extra(&before, &live).expect("the handle lost a fact");
                if op.writes_x() {
                    assert!(
                        applied.is_empty() || is_whole_x(&applied, op),
                        "the handle applied part of a transaction"
                    );
                    if result.is_ok() {
                        assert!(
                            is_whole_x(&applied, op),
                            "a committed transaction is missing"
                        );
                    }
                } else {
                    assert!(applied.is_empty(), "a checkpoint changed the facts");
                }

                let checkpoint_failed =
                    result.is_err() && matches!(tripped, Some(Site::PageWrite | Site::PageSync));
                if checkpoint_failed {
                    let err = db.checkpoint().expect_err("a failed checkpoint is retried");
                    assert_eq!(code(err), "STG-046");
                }

                // A later write succeeds, or is refused as failed.
                let live = match db.execute(r#"(transact [[:y :p/y "later"]])"#) {
                    Ok(_) => snapshot(&db),
                    Err(e) => {
                        let c = code(e);
                        assert!(c == "WAL-007" || c == "STG-046", "later write: {c}");
                        assert!(result.is_err(), "a write refused after a success");

                        live
                    }
                };
                db.kill();
                live
            }
            // The close-time checkpoint's errors are not reported.
            None => before,
        };

        let x_failed = op.writes_x() && result.is_err();
        reopen_and_check(&path, op, &live, x_failed);

        if tripped.is_none() {
            assert!(result.is_ok(), "failed without a fault");
            break;
        }
        hits += 1;
    }
    hits
}

const FAULTS: [Fault; 7] = [
    Fault::Eio,
    Fault::Torn(1),
    Fault::Torn(40),
    Fault::Torn(4095),
    Fault::Enospc,
    Fault::SyncEio,
    Fault::SyncLost,
];

fn run_all(op: Op) {
    for f in FAULTS {
        let hits = run(op, f);
        assert!(hits > 0, "the fault never fired");
    }
}

#[test]
fn faults_during_transact() {
    run_all(Op::Transact);
}

#[test]
fn faults_during_transact_that_creates_the_wal() {
    run_all(Op::TransactNewWal);
}

#[test]
fn faults_during_auto_checkpoint() {
    run_all(Op::AutoCheckpoint);
}

#[test]
fn faults_during_checkpoint() {
    run_all(Op::Checkpoint);
}

#[test]
fn faults_during_close() {
    run_all(Op::Close);
}

#[test]
fn faults_during_rebuild_indexes() {
    run_all(Op::Rebuild);
}

#[test]
fn faults_during_a_large_transaction() {
    run_all(Op::Large {
        one_slot: false,
        wal: true,
        tx: false,
    });
}

#[test]
fn faults_during_a_large_transaction_that_creates_the_wal() {
    run_all(Op::Large {
        one_slot: false,
        wal: false,
        tx: false,
    });
}

/// One valid meta slot: without the WAL guard, a fault after the first page
/// write would leave a file refused with STG-033 (#550 spec §4.5).
#[test]
fn faults_during_a_large_transaction_on_a_new_file() {
    run_all(Op::Large {
        one_slot: true,
        wal: false,
        tx: false,
    });
}

#[test]
fn faults_during_a_large_transaction_on_a_new_file_with_a_wal() {
    run_all(Op::Large {
        one_slot: true,
        wal: true,
        tx: false,
    });
}

#[test]
fn faults_during_a_large_write_transaction() {
    run_all(Op::Large {
        one_slot: false,
        wal: true,
        tx: true,
    });
}

#[test]
fn faults_during_a_large_write_transaction_that_creates_the_wal() {
    run_all(Op::Large {
        one_slot: false,
        wal: false,
        tx: true,
    });
}

#[test]
fn faults_during_a_large_write_transaction_on_a_new_file() {
    run_all(Op::Large {
        one_slot: true,
        wal: false,
        tx: true,
    });
}

#[test]
fn faults_during_a_large_write_transaction_on_a_new_file_with_a_wal() {
    run_all(Op::Large {
        one_slot: true,
        wal: true,
        tx: true,
    });
}

#[test]
fn faults_during_a_large_owned_write_transaction() {
    with_owned(|| {
        run_all(Op::Large {
            one_slot: false,
            wal: true,
            tx: true,
        });
    });
}

#[test]
fn faults_during_a_large_owned_write_transaction_that_creates_the_wal() {
    with_owned(|| {
        run_all(Op::Large {
            one_slot: false,
            wal: false,
            tx: true,
        });
    });
}

#[test]
fn faults_during_a_large_owned_write_transaction_on_a_new_file() {
    with_owned(|| {
        run_all(Op::Large {
            one_slot: true,
            wal: false,
            tx: true,
        });
    });
}

#[test]
fn faults_during_a_large_owned_write_transaction_on_a_new_file_with_a_wal() {
    with_owned(|| {
        run_all(Op::Large {
            one_slot: true,
            wal: true,
            tx: true,
        });
    });
}

/// The disk fills part-way through a checkpoint: every write from then on
/// fails. The checkpoint fails, the handle refuses writes with STG-046, and
/// after space is freed a reopen holds every committed fact.
#[test]
fn disk_full_halfway_through_a_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.graph");
    let db = build(&path, Op::Checkpoint);
    for i in 0..200 {
        db.execute(&format!("(transact [[:bulk{i} :p/n {i}]])"))
            .unwrap();
    }
    db.kill();
    // Count the checkpoint's writes on a copy (Windows cannot copy a file
    // that is open), then fill the disk at half of them.
    let writes = checkpoint_calls(&path, Fault::Eio);
    let db = open(&path, Op::Checkpoint);
    let live = snapshot(&db);
    assert!(writes > 4, "the checkpoint writes several pages");

    fault::arm(Fault::Enospc, writes / 2);
    let err = db.checkpoint().expect_err("the disk is full");
    assert_eq!(fault::disarm(), Some(Site::PageWrite));
    let c = code(err);
    assert!(c.starts_with("INT") || c.starts_with("STG"), "{c}");
    let err = db
        .execute("(transact [[:late :p/n 1]])")
        .expect_err("writes are refused");
    assert_eq!(code(err), "STG-046");
    assert!(snapshot(&db) == live, "reads still see every fact");
    db.kill();

    reopen_and_check(&path, Op::Checkpoint, &live, false);
}

/// How many calls `fault` targets during a clean checkpoint of a copy of
/// the database at `path`.
fn checkpoint_calls(path: &Path, f: Fault) -> u64 {
    let copy_dir = tempfile::tempdir().unwrap();
    let copy = copy_dir.path().join("f.graph");
    std::fs::copy(path, &copy).unwrap();
    let mut wal = copy.as_os_str().to_owned();
    wal.push(".wal");
    let mut src_wal = path.as_os_str().to_owned();
    src_wal.push(".wal");
    if Path::new(&src_wal).exists() {
        std::fs::copy(&src_wal, &wal).unwrap();
    }
    let db = open(&copy, Op::Checkpoint);
    fault::arm(f, u64::MAX);
    db.checkpoint().unwrap();
    let n = fault::count();
    fault::disarm();
    db.kill();
    n
}

/// The fsyncgate case: the checkpoint's last fsync (after its meta page
/// write) fails, but the meta page reached the file. The handle must not
/// commit again: a retry would write the same generation into pages that
/// meta references, and a crash during it would leave the file pointing
/// at them. Here a later write and a retried checkpoint (crashing at each
/// of its writes) are both refused, and every reopen is intact.
#[test]
fn no_commit_after_a_failed_meta_fsync() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base.graph");
    build(&base, Op::Checkpoint).kill();
    let syncs = checkpoint_calls(&base, Fault::SyncEio);
    let writes = checkpoint_calls(&base, Fault::Eio);
    let mut base_wal = base.as_os_str().to_owned();
    base_wal.push(".wal");

    for j in 0..writes {
        let case = tempfile::tempdir().unwrap();
        let path = case.path().join("f.graph");
        std::fs::copy(&base, &path).unwrap();
        let mut wal = path.as_os_str().to_owned();
        wal.push(".wal");
        std::fs::copy(&base_wal, &wal).unwrap();

        let db = open(&path, Op::Checkpoint);
        let live = snapshot(&db);
        // The last two syncs are the meta page's and the directory's,
        // after the WAL is removed.
        fault::arm(Fault::SyncEio, syncs - 2);
        db.checkpoint().expect_err("the last fsync fails");
        assert_eq!(fault::disarm(), Some(Site::PageSync));

        let live = match db.execute(r#"(transact [[:y :p/y "later"] [:a3 :p/n 33]])"#) {
            Ok(_) => snapshot(&db),
            Err(e) => {
                assert_eq!(code(e), "STG-046");
                live
            }
        };
        fault::arm(Fault::Torn(2048), j);
        if let Err(e) = db.checkpoint() {
            if fault::disarm().is_none() {
                assert_eq!(code(e), "STG-046");
            }
        } else {
            fault::disarm();
        }
        db.kill();
        reopen_and_check(&path, Op::Checkpoint, &live, false);
    }
}

// ─── Mixed WAL sync modes (#871) ─────────────────────────────────────────────

/// A mixed-mode operation: `X` committed through `begin_write_with`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mix {
    /// (i) On a `Full` database whose WAL ends in an entry committed with
    /// `Normal`, `X` commits with `Full`.
    FullAfterNormal,
    /// (ii) On a `Full` database whose WAL holds synced entries, `X` commits
    /// with `Normal`.
    NormalOnFull,
    /// (iii) On a `Normal` database whose WAL holds unsynced entries, `X`
    /// commits with `Full`.
    FullOnNormal,
}

impl Mix {
    fn db_mode(self) -> SyncMode {
        match self {
            Mix::FullAfterNormal | Mix::NormalOnFull => SyncMode::Full,
            Mix::FullOnNormal => SyncMode::Normal,
        }
    }

    fn x_mode(self) -> SyncMode {
        match self {
            Mix::FullAfterNormal | Mix::FullOnNormal => SyncMode::Full,
            Mix::NormalOnFull => SyncMode::Normal,
        }
    }
}

/// The states a file may come back in: the records after each commit, in
/// commit order, and the first one every reopen must reach.
struct History {
    states: Vec<Vec<Rec>>,
    /// The last state at a successful WAL sync or a checkpoint: what even a
    /// lost sync keeps.
    durable: usize,
}

impl History {
    fn push(&mut self, db: &Minigraf) {
        self.states.push(snapshot(db));
        // No WAL: the last commit was a checkpoint.
        if db.wal_synced().is_none_or(|synced| synced) {
            self.durable = self.states.len() - 1;
        }
    }
}

fn commit_with(db: &Minigraf, mode: SyncMode, stmt: &str) -> Result<(), crate::MinigrafError> {
    let mut tx = AnyTx::begin(db, TxOptions::new().synchronous(mode))?;
    tx.execute(stmt)?;
    tx.commit()
}

/// Run `mix` with `f` at every call index. Returns how many indexes hit.
fn run_mixed(mix: Mix, f: Fault) -> u64 {
    let op = Op::Transact;
    let mut hits = 0;
    for k in 0u64.. {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.graph");
        let open_db = || {
            OpenOptions::new()
                .synchronous(mix.db_mode())
                .wal_checkpoint_threshold(1000)
                .path(&path)
                .open()
                .expect("open")
        };
        let db = open_db();
        // Two checkpoints, then two entries in the database mode.
        fill(&db, Op::TransactNewWal);
        let mut history = History {
            states: Vec::new(),
            durable: 0,
        };
        history.push(&db);
        db.execute(&bulk("c", 20)).unwrap();
        history.push(&db);
        db.execute(r#"(transact [[:e1 :p/tag "c"] [:e3 :p/ref :e1]])"#)
            .unwrap();
        history.push(&db);
        if mix == Mix::FullAfterNormal {
            commit_with(&db, SyncMode::Normal, r#"(transact [[:n1 :p/n "normal"]])"#).unwrap();
            history.push(&db);
        }
        assert_eq!(
            db.wal_synced(),
            Some(mix == Mix::NormalOnFull),
            "the WAL before X"
        );
        let before = snapshot(&db);

        fault::arm(f, k);
        let result = commit_with(&db, mix.x_mode(), X);
        let tripped = fault::disarm();

        let live = snapshot(&db);
        let applied = extra(&before, &live).expect("the handle lost a fact");
        assert!(
            applied.is_empty() || is_whole_x(&applied, op),
            "the handle applied part of a transaction"
        );
        if result.is_ok() {
            assert!(
                is_whole_x(&applied, op),
                "a committed transaction is missing"
            );
            history.push(&db);
        } else {
            assert!(applied.is_empty(), "a failed commit was applied");
        }

        // A later write succeeds, or is refused as failed.
        let live = match db.execute(r#"(transact [[:y :p/y "later"]])"#) {
            Ok(_) => {
                history.push(&db);
                snapshot(&db)
            }
            Err(e) => {
                let c = code(e);
                assert!(c == "WAL-007" || c == "STG-046", "later write: {c}");
                assert!(result.is_err(), "a write refused after a success");
                live
            }
        };
        db.kill();

        // Reopen: a prefix of the commit order, from the durable state on.
        let db = open_db();
        let reopened = snapshot(&db);
        let at = history.states.iter().rposition(|s| *s == reopened);
        // A failed X's entry may still have reached the file whole: then
        // every transaction before it is there too.
        let failed_x_on_disk =
            result.is_err() && extra(&before, &reopened).is_some_and(|more| is_whole_x(&more, op));
        assert!(
            at.is_some_and(|at| at >= history.durable) || failed_x_on_disk,
            "the reopened file is not a prefix of the commit order from its last sync"
        );
        if f == Fault::SyncLost && tripped == Some(Site::WalSync) {
            // X's lost sync takes every unsynced entry before it too: the
            // file is back at the last synced state, below the one before X.
            let before_x = history.states.len() - 1;
            assert!(
                at == Some(history.durable) && history.durable < before_x,
                "a lost sync kept an unsynced entry"
            );
        }
        if f != Fault::SyncLost {
            // Only a lost sync may lose an entry committed without one.
            assert!(
                extra(&live, &reopened).is_some(),
                "a fact the handle held was lost without a lost sync"
            );
        }
        assert!(
            db.verify().unwrap().problems.is_empty(),
            "verify after reopen"
        );

        // One more commit after recovery must survive a kill.
        db.execute(r#"(transact [[:z :p/z "after"]])"#).unwrap();
        let with_z = snapshot(&db);
        db.kill();
        let db = open_db();
        assert!(snapshot(&db) == with_z, "a commit after recovery was lost");
        assert!(db.verify().unwrap().problems.is_empty(), "verify after Z");
        db.kill();

        if tripped.is_none() {
            assert!(result.is_ok(), "failed without a fault");
            break;
        }
        hits += 1;
    }
    hits
}

fn run_all_mixed(mix: Mix) {
    for f in FAULTS {
        let hits = run_mixed(mix, f);
        // A `Normal` commit to an existing WAL makes no sync for a sync
        // fault to hit; every other fault fires.
        let syncs = mix.x_mode() == SyncMode::Full;
        let sync_fault = matches!(f, Fault::SyncEio | Fault::SyncLost);
        if sync_fault && !syncs {
            assert_eq!(hits, 0, "a Normal commit synced the WAL");
        } else {
            assert!(hits > 0, "the fault never fired");
        }
    }
}

#[test]
fn faults_during_a_full_commit_after_a_normal_one() {
    run_all_mixed(Mix::FullAfterNormal);
}

#[test]
fn faults_during_a_normal_commit_on_a_full_database() {
    run_all_mixed(Mix::NormalOnFull);
}

#[test]
fn faults_during_a_full_commit_on_a_normal_database() {
    run_all_mixed(Mix::FullOnNormal);
}

#[test]
fn faults_during_an_owned_full_commit_after_a_normal_one() {
    with_owned(|| run_all_mixed(Mix::FullAfterNormal));
}

#[test]
fn faults_during_an_owned_normal_commit_on_a_full_database() {
    with_owned(|| run_all_mixed(Mix::NormalOnFull));
}

#[test]
fn faults_during_an_owned_full_commit_on_a_normal_database() {
    with_owned(|| run_all_mixed(Mix::FullOnNormal));
}

mod versions {
    use super::{
        AnyTx, FactFilter, Fault, Minigraf, OpenOptions, Path, Site, SyncMode, TxOptions, fault,
        with_owned,
    };
    use crate::{MinigrafError, QueryResult, Value};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Commit {
        Append,
        Automatic,
        Large,
    }
    use Commit::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum State {
        Old,
        New,
        Later(u64),
    }
    use State::*;

    fn open(path: &Path, op: Commit) -> Minigraf {
        OpenOptions::new()
            .synchronous(SyncMode::Full)
            .page_cache_size(0)
            .wal_checkpoint_threshold(if op == Automatic { 2 } else { 1000 })
            .path(path)
            .open()
            .unwrap()
    }

    fn write(db: &Minigraf, n: i64) -> u64 {
        let QueryResult::Transacted(id) =
            db.execute(&format!("(transact [[:item :n {n}]])")).unwrap()
        else {
            panic!("expected a transaction")
        };
        id
    }

    struct Times {
        first: u64,
        pending: u64,
        committed: Option<u64>,
    }

    impl Times {
        fn seed(db: &Minigraf) -> Self {
            let first = write(db, 1);
            db.checkpoint().unwrap();
            let pending = write(db, 2);
            assert_eq!(db.wal_synced(), Some(true));
            assert_eq!(db.snapshot().unwrap().pending_len(), 1);
            let mut times = Self {
                first,
                pending,
                committed: None,
            };
            times.check(db, Old);
            times
        }

        fn check(&mut self, db: &Minigraf, history: State) {
            let cursor = db
                .query(
                    r#"(query [:find ?n :valid-at "9999-12-31" :where [?e :n ?n] :order-by [?n]])"#,
                )
                .unwrap();
            let (version, values) = match history {
                Old => (2, vec![1, 2]),
                New => (3, vec![1, 2, 3, 4]),
                Later(_) => (4, vec![1, 2, 3, 4, 5]),
            };
            assert_eq!(cursor.snapshot_version().unwrap(), version);
            let rows: Vec<_> = cursor
                .map(|row| match row.unwrap().as_slice() {
                    [Value::Integer(n)] => *n,
                    _ => panic!("expected one integer"),
                })
                .collect();
            assert_eq!(rows, values);

            let entity = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b":item");
            let mut log = Vec::new();
            for record in db.fact_log(&FactFilter::new()).unwrap() {
                let r = record.unwrap();
                assert!(r.entity == entity);
                assert_eq!(r.attribute, ":n");
                assert!(r.asserted);
                assert_eq!(r.valid_from, r.tx_id.cast_signed());
                assert_eq!(r.valid_to, i64::MAX);
                let Value::Integer(n) = r.value else {
                    panic!("expected an integer")
                };
                if r.tx_count == 3 {
                    self.committed.get_or_insert(r.tx_id);
                }
                log.push((r.tx_count, r.tx_id, n));
            }
            log.sort_unstable();
            let mut expected = vec![(1, self.first, 1), (2, self.pending, 2)];
            if history != Old {
                let id = self.committed.unwrap();
                expected.extend([(3, id, 3), (3, id, 4)]);
            }
            if let Later(id) = history {
                expected.push((4, id, 5));
            }
            assert_eq!(log, expected);
        }
    }

    fn stage(db: &Minigraf, op: Commit) -> AnyTx<'_> {
        let chunk = if op == Large { 1 } else { 10 };
        let mut tx = AnyTx::begin(db, TxOptions::new().chunk_facts(chunk)).unwrap();
        tx.execute("(transact [[:item :n 3] [:item :n 4]])")
            .unwrap();
        tx
    }

    fn calls(op: Commit, fault: Fault) -> u64 {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir.path().join("count.graph"), op);
        Times::seed(&db);
        let tx = stage(&db, op);
        fault::arm(fault, u64::MAX);
        let result = tx.commit();
        let count = fault::count();
        assert_eq!(fault::disarm(), None);
        result.unwrap();
        count
    }

    fn commit(tx: AnyTx<'_>, versioned: bool) -> Result<Option<u64>, MinigrafError> {
        if !versioned {
            return tx.commit().map(|()| None);
        }
        match tx {
            AnyTx::Borrowed(tx) => tx.commit_with_version(),
            AnyTx::Owned(tx) => tx.commit_with_version(),
        }
    }

    fn each_api(test: impl Fn(bool)) {
        for versioned in [false, true] {
            test(versioned);
            with_owned(|| test(versioned));
        }
    }

    #[test]
    fn successful_commits_agree() {
        for op in [Append, Automatic, Large] {
            each_api(|versioned| {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("success.graph");
                let db = open(&path, op);
                let mut times = Times::seed(&db);
                assert_eq!(
                    commit(stage(&db, op), versioned).unwrap(),
                    versioned.then_some(3)
                );
                times.check(&db, New);
                db.power_loss();
                times.check(&open(&path, op), New);
            });
        }
    }

    fn check(op: Commit, fault: Fault, at: u64, site: Site, live: State, recovered: State) {
        each_api(|versioned| {
            // A successful follow-up can checkpoint. Check it on a separate run.
            for follow_up in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("fault.graph");
                let db = open(&path, op);
                let mut times = Times::seed(&db);
                let tx = stage(&db, op);
                fault::arm(fault, at);
                let result = commit(tx, versioned);
                assert_eq!(fault::disarm(), Some(site), "{op:?} {fault:?} at {at}");
                let err = result.unwrap_err();
                let code = if site == Site::WalRemove {
                    "WAL-006"
                } else {
                    "INT-000"
                };
                assert_eq!(err.code(), code);
                assert!(err.to_string().contains("fault injection: EIO"), "{err}");
                times.check(&db, live);
                if !follow_up {
                    db.kill();
                    times.check(&open(&path, op), recovered);
                } else if site == Site::WalRemove {
                    times.check(&db, Later(write(&db, 5)));
                } else {
                    let refused = match site {
                        Site::WalWrite | Site::WalSync => "WAL-007",
                        Site::PageWrite | Site::PageSync | Site::PageRead => "STG-046",
                        _ => unreachable!(),
                    };
                    let Err(err) = db.execute("(transact [[:item :n 5]])") else {
                        panic!("write after {site:?} succeeded")
                    };
                    assert_eq!(err.code(), refused);
                    times.check(&db, live);
                }
            }
        });
    }

    #[test]
    fn wal_write_fails_or_tears() {
        for fault in [Fault::Eio, Fault::Torn(9)] {
            check(Append, fault, 0, Site::WalWrite, Old, Old);
        }
    }

    #[test]
    fn wal_sync_keeps_entry() {
        check(Append, Fault::SyncEio, 0, Site::WalSync, Old, New);
    }

    #[test]
    fn wal_sync_loses_entry() {
        check(Append, Fault::SyncLost, 0, Site::WalSync, Old, Old);
    }

    // Writes end with the meta page and then WAL removal. An automatic
    // checkpoint also has the transaction's WAL append before its pages.
    fn wal_removal(op: Commit) -> u64 {
        let writes = calls(op, Fault::Eio);
        assert!(writes >= if op == Large { 3 } else { 4 });
        writes - 1
    }

    #[test]
    fn automatic_checkpoint_page_failure() {
        for at in 1..wal_removal(Automatic) {
            check(Automatic, Fault::Eio, at, Site::PageWrite, New, New);
        }
        for at in [1, 2] {
            for fault in [Fault::SyncEio, Fault::SyncLost] {
                check(Automatic, fault, at, Site::PageSync, New, New);
            }
        }
    }

    #[test]
    fn automatic_checkpoint_wal_removal() {
        check(
            Automatic,
            Fault::Eio,
            wal_removal(Automatic),
            Site::WalRemove,
            New,
            New,
        );
    }

    #[test]
    fn large_before_meta() {
        let reads = calls(Large, Fault::ReadEio);
        for at in 0..reads {
            check(Large, Fault::ReadEio, at, Site::PageRead, Old, Old);
        }
        for at in 0..wal_removal(Large) {
            for fault in [Fault::Eio, Fault::Torn(9)] {
                check(Large, fault, at, Site::PageWrite, Old, Old);
            }
        }
        for fault in [Fault::SyncEio, Fault::SyncLost] {
            check(Large, fault, 0, Site::PageSync, Old, Old);
        }
    }

    #[test]
    fn large_final_sync_keeps_meta() {
        check(Large, Fault::SyncEio, 1, Site::PageSync, Old, New);
    }

    #[test]
    fn large_final_sync_loses_meta() {
        check(Large, Fault::SyncLost, 1, Site::PageSync, Old, Old);
    }

    #[test]
    fn large_wal_removal() {
        check(
            Large,
            Fault::Eio,
            wal_removal(Large),
            Site::WalRemove,
            New,
            New,
        );
    }
}

/// #1047: an open that cannot read the WAL fails and leaves both files as they
/// were, whether the read is replay's or the writer's own scan.
#[test]
fn a_failed_wal_read_loses_no_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("read.graph");
    let wal = dir.path().join("read.graph.wal");
    let open = |read_only| {
        OpenOptions::new()
            .wal_checkpoint_threshold(usize::MAX)
            .read_only(read_only)
            .path(&path)
            .open()
    };
    let db = open(false).unwrap();
    db.execute("(transact [[:a :n 1]])").unwrap();
    db.execute("(transact [[:b :n 2] [:c :n 3]])").unwrap();
    let committed = snapshot(&db);
    assert_eq!(committed.len(), 3);
    drop(db);
    let graph_bytes = std::fs::read(&path).unwrap();
    let wal_bytes = std::fs::read(&wal).unwrap();

    // One existence check, then for each scan one read for an entry's head, two
    // for a fact and one at the end of the file.
    for (read_only, reads) in [(true, 10), (false, 19)] {
        fault::arm(Fault::WalReadEio, u64::MAX);
        drop(open(read_only).unwrap());
        assert_eq!(fault::count(), reads);
        fault::disarm();
        for at in 0..reads {
            std::fs::write(&path, &graph_bytes).unwrap();
            std::fs::write(&wal, &wal_bytes).unwrap();
            fault::arm(Fault::WalReadEio, at);
            let opened = open(read_only);
            assert_eq!(fault::disarm(), Some(Site::WalRead));
            assert!(opened.is_err(), "read {at} failed but the open did not");
            assert!(std::fs::read(&wal).unwrap() == wal_bytes, "read {at}");
            assert!(std::fs::read(&path).unwrap() == graph_bytes, "read {at}");
            let db = open(read_only).unwrap();
            assert_eq!(snapshot(&db), committed, "read {at}");
            assert!(db.verify().unwrap().is_ok(), "read {at}");
        }
    }
}

fn check_failed_wal_cleanup(failure: Fault, site: Site, expected: &str) {
    let dir = tempfile::tempdir().unwrap();
    let transact = |db: &Minigraf| db.execute("(transact [[:a :n 1]])").map(|_| ());
    let probe = Minigraf::open(dir.path().join("probe.graph")).unwrap();
    fault::arm(Fault::SyncEio, u64::MAX);
    transact(&probe).unwrap();
    let syncs = fault::count();
    fault::disarm();

    let path = dir.path().join("check.graph");
    let db = Minigraf::open(&path).unwrap();
    fault::arm(Fault::SyncEio, syncs - 1);
    assert_eq!(transact(&db).map_err(code), Err("INT-000"));
    assert_eq!(fault::disarm(), Some(Site::WalSync));

    fault::arm(failure, 0);
    assert_eq!(db.checkpoint().map_err(code), Err(expected));
    assert_eq!(fault::disarm(), Some(site));
    let write = db.execute("(transact [[:b :n 2]])");
    assert_eq!(write.map(|_| ()).map_err(code), Err("WAL-007"));
    {
        let _chunk =
            crate::query::datalog::parser::statement::set_tx_chunk_facts(Some(LARGE_CHUNK));
        let large = db.execute(X_LARGE).map(|_| ());
        assert_eq!(large.map_err(code), Err("WAL-007"));
        assert_eq!(large_write_tx(&db).map_err(code), Err("WAL-007"));
    }
    assert!(snapshot(&db).is_empty());

    db.checkpoint().unwrap();
    db.execute("(transact [[:c :n 3]])").unwrap();
    let live = snapshot(&db);
    assert_eq!(live.len(), 1);
    db.kill();
    assert_eq!(snapshot(&Minigraf::open(&path).unwrap()), live);
}

/// #1047: a checkpoint that cannot tell whether the WAL exists has not removed
/// it, so a handle whose append failed keeps refusing writes.
#[test]
fn a_failed_wal_check_keeps_refusing_writes() {
    check_failed_wal_cleanup(Fault::WalReadEio, Site::WalRead, "INT-000");
}

#[test]
fn a_failed_wal_deletion_keeps_refusing_writes() {
    check_failed_wal_cleanup(Fault::Eio, Site::WalRemove, "WAL-006");
}

#[test]
fn a_failed_wal_deletion_allows_writes_after_a_healthy_append() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("healthy.graph");
    let db = Minigraf::open(&path).unwrap();
    db.execute("(transact [[:a :n 1]])").unwrap();
    db.kill();
    let remove = checkpoint_calls(&path, Fault::Eio) - 1;
    let db = Minigraf::open(&path).unwrap();

    fault::arm(Fault::Eio, remove);
    assert_eq!(db.checkpoint().map_err(code), Err("WAL-006"));
    assert_eq!(fault::disarm(), Some(Site::WalRemove));
    db.execute("(transact [[:b :n 2]])").unwrap();
    let live = snapshot(&db);
    assert_eq!(live.len(), 2);
    db.kill();
    assert_eq!(snapshot(&Minigraf::open(&path).unwrap()), live);
}
