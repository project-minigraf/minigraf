//! Integration tests for WAL-backed crash safety, recovery, and checkpoint.
//!
//! These tests exercise the file-backed `Minigraf` API end-to-end, verifying:
//! - Basic persistence (write → drop → reopen)
//! - WAL crash recovery (real crash via a child process that aborts)
//! - Duplicate-free recovery after post-checkpoint crash
//! - Partial WAL entry discarding
//! - Manual checkpoint behaviour
//! - Auto-checkpoint threshold
//! - Explicit transaction commit and rollback
//! - Concurrent reads while writer holds the write lock
//! - V2 → V3 file format upgrade on first checkpoint
#![cfg(not(target_arch = "wasm32"))]

use minigraf::QueryResult;
use minigraf::db::{Minigraf, OpenOptions};

mod common;
use common::{CrashTx, run_crashing_child};

/// File format page size (4 KiB) — matches the internal `PAGE_SIZE` constant.
const PAGE_SIZE: usize = 4096;

// ── helpers ──────────────────────────────────────────────────────────────────

fn count_results(result: QueryResult) -> usize {
    match result {
        QueryResult::QueryResults { results, .. } => results.len(),
        _ => 0,
    }
}

fn wal_path_for(db_path: &std::path::Path) -> std::path::PathBuf {
    let mut p = db_path.as_os_str().to_owned();
    p.push(".wal");
    std::path::PathBuf::from(p)
}

// ── 1. Basic file-backed persistence ─────────────────────────────────────────

/// Write a fact, drop (triggering checkpoint), reopen and verify the fact is present.
#[test]
fn test_file_backed_basic_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("basic.graph");

    // Session 1: write and close (drop triggers checkpoint)
    {
        let db = Minigraf::open(&db_path).unwrap();
        db.execute(r#"(transact [[:alice :name "Alice"]])"#)
            .unwrap();
    }

    // Session 2: reopen and verify
    let db2 = Minigraf::open(&db_path).unwrap();
    let n = count_results(
        db2.execute("(query [:find ?name :where [?e :name ?name]])")
            .unwrap(),
    );
    assert_eq!(n, 1, "Alice must survive close/reopen");
}

// ── 2. WAL recovery after simulated crash ─────────────────────────────────────

/// Write a fact with a very high checkpoint threshold so the checkpoint never fires,
/// then crash a child process holding the DB (skipping the Drop checkpoint).
/// Verify the WAL exists, then reopen and confirm the fact was recovered.
#[test]
fn test_wal_recovery_after_simulated_crash() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("crash.graph");
    let wal_path = wal_path_for(&db_path);

    // "Crash" session: write fact, skip Drop
    run_crashing_child(
        &db_path,
        1_000_000,
        &[r#"(transact [[:alice :name "Alice"]])"#],
        CrashTx::Implicit,
    );

    // WAL must still exist (no checkpoint happened)
    assert!(wal_path.exists(), "WAL must exist after simulated crash");

    // Recovery session: opening should replay the WAL
    let db2 = Minigraf::open(&db_path).unwrap();
    let n = count_results(
        db2.execute("(query [:find ?name :where [?e :name ?name]])")
            .unwrap(),
    );
    assert_eq!(
        n, 1,
        "Alice must be recovered from WAL after simulated crash"
    );
}

// ── 3. No duplicate facts after post-checkpoint crash ────────────────────────

/// Write a fact, crash (no checkpoint), then backup the WAL, reopen (which
/// replays the WAL and checkpoints), restore the WAL backup, and reopen again.
/// The second reopen must not produce duplicate facts even though the WAL
/// contains entries that are now also in the main file.
#[test]
fn test_no_duplicate_facts_after_post_checkpoint_crash() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("dedup.graph");
    let wal_path = wal_path_for(&db_path);

    // Session 1: write fact and crash (skip Drop)
    run_crashing_child(
        &db_path,
        usize::MAX,
        &[r#"(transact [[:alice :name "Alice"]])"#],
        CrashTx::Implicit,
    );

    // Back up the WAL before the next open checkpoints it away
    let wal_backup = std::fs::read(&wal_path).unwrap();

    // Session 2: normal open replays WAL then checkpoint on close
    {
        let db = Minigraf::open(&db_path).unwrap();
        let n = count_results(
            db.execute("(query [:find ?name :where [?e :name ?name]])")
                .unwrap(),
        );
        assert_eq!(n, 1, "Alice must be visible in session 2");
        // Drop triggers checkpoint: WAL is flushed to main file and deleted
    }

    // WAL must be gone after normal close
    assert!(!wal_path.exists(), "WAL must be deleted after normal close");

    // Restore the stale WAL backup to simulate the scenario where the checkpoint
    // write succeeded but the WAL deletion failed (crash between the two).
    std::fs::write(&wal_path, &wal_backup).unwrap();

    // Session 3: open again with the stale WAL present; replay should skip already-
    // checkpointed entries, producing exactly 1 fact.
    let db3 = Minigraf::open(&db_path).unwrap();
    let n = count_results(
        db3.execute("(query [:find ?name :where [?e :name ?name]])")
            .unwrap(),
    );
    assert_eq!(
        n, 1,
        "must have exactly 1 Alice — no duplicates after stale WAL replay"
    );
}

/// #447: reopening next to a WAL whose entries are all checkpointed must not
/// rewind the transaction counter. Before the fix, the next transactions
/// reused tx 1 and 2, so `:as-of` saw them as part of history they never were.
#[test]
fn test_reopen_with_checkpointed_wal_does_not_reuse_tx_counts() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("rewind.graph");
    let wal_path = wal_path_for(&db_path);
    {
        // usize::MAX: no close-time checkpoint, so the restored WAL survives drop.
        let db = OpenOptions::default()
            .wal_checkpoint_threshold(usize::MAX)
            .path(db_path.to_str().unwrap())
            .open()
            .unwrap();
        db.execute("(transact [[:alice :age 30]])").unwrap(); // tx 1
        db.execute("(transact [[:alice :age 31]])").unwrap(); // tx 2
        let stale = std::fs::read(&wal_path).unwrap();
        db.checkpoint().unwrap();
        // Crash between the checkpoint's commit and the WAL delete.
        std::fs::write(&wal_path, &stale).unwrap();
    }
    let ages = |db: &Minigraf, q: &str| -> Vec<i64> {
        let QueryResult::QueryResults { results, .. } = db.execute(q).unwrap() else {
            panic!("expected query results");
        };
        let mut v: Vec<i64> = results
            .iter()
            .flatten()
            .map(|v| match v {
                minigraf::Value::Integer(n) => *n,
                _ => panic!("expected an integer"),
            })
            .collect();
        v.sort_unstable();
        v
    };
    for reopen in 0..2 {
        let db = Minigraf::open(&db_path).unwrap();
        if reopen == 0 {
            db.execute("(retract [[:alice :age 30]])").unwrap(); // tx 3
            db.execute("(transact [[:alice :age 99]])").unwrap(); // tx 4
        }
        let when = if reopen == 0 {
            "before reopen"
        } else {
            "after reopen"
        };
        let q = |n| format!("(query [:find ?a :as-of {n} :where [:alice :age ?a]])");
        assert_eq!(ages(&db, &q(1)), vec![30], "as-of 1 {when}");
        assert_eq!(ages(&db, &q(2)), vec![30, 31], "as-of 2 {when}");
        assert_eq!(ages(&db, &q(3)), vec![31], "as-of 3 {when}");
        let now = ages(&db, "(query [:find ?a :where [:alice :age ?a]])");
        assert_eq!(now, vec![31, 99], "current {when}");
    }
}

/// #1046: an empty transaction has no facts to carry its number, so replay must
/// take it from the WAL entry. Otherwise the next write reuses it.
#[test]
fn an_empty_transaction_keeps_its_number_after_wal_replay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("empty.graph");
    // No close-time checkpoint: the number is only in the WAL.
    let open = || {
        OpenOptions::new()
            .wal_checkpoint_threshold(usize::MAX)
            .path(&path)
            .open()
            .unwrap()
    };
    let values = |db: &Minigraf, q: &str| match db.execute(q).unwrap() {
        QueryResult::QueryResults { mut results, .. } => {
            results.sort();
            results.concat()
        }
        _ => panic!("expected query results"),
    };
    let (one, two) = (minigraf::Value::Integer(1), minigraf::Value::Integer(2));

    let db = open();
    db.execute("(transact [[:x :n 1]])").unwrap();
    db.execute("(transact [])").unwrap();
    assert_eq!(db.current_tx_count(), 2);
    drop(db);

    let db = open();
    assert_eq!(db.current_tx_count(), 2, "replayed");
    db.checkpoint().unwrap();
    drop(db);

    let db = open();
    assert_eq!(db.current_tx_count(), 2, "checkpointed");
    db.execute("(transact [[:y :n 2]])").unwrap();
    let at_2 = "(query [:find ?n :as-of 2 :valid-at :any-valid-time :where [?e :n ?n]])";
    assert_eq!(values(&db, at_2), [one.clone()], "2 stays empty");
    drop(db);

    let db = open();
    assert_eq!(db.current_tx_count(), 3, "a nonempty last entry");
    assert_eq!(values(&db, at_2), [one.clone()]);
    let all = "(query [:find ?n :where [?e :n ?n]])";
    assert_eq!(values(&db, all), [one, two]);
}

/// #457: a checkpoint with nothing to flush still removes a WAL whose entries
/// are all checkpointed already. Before the fix it stayed until a later write
/// was checkpointed.
#[test]
fn test_checkpoint_removes_wal_whose_entries_are_all_checkpointed() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("stale.graph");
    let wal_path = wal_path_for(&db_path);
    {
        // usize::MAX: no close-time checkpoint, so the restored WAL survives drop.
        let db = OpenOptions::default()
            .wal_checkpoint_threshold(usize::MAX)
            .path(db_path.to_str().unwrap())
            .open()
            .unwrap();
        db.execute("(transact [[:alice :age 30]])").unwrap();
        let stale = std::fs::read(&wal_path).unwrap();
        db.checkpoint().unwrap();
        // Crash between the checkpoint's commit and the WAL delete.
        std::fs::write(&wal_path, &stale).unwrap();
    }
    {
        let db = OpenOptions::default()
            .wal_checkpoint_threshold(usize::MAX)
            .path(db_path.to_str().unwrap())
            .open()
            .unwrap();
        assert!(wal_path.exists(), "stale WAL present after open");
        db.checkpoint().unwrap();
        assert!(!wal_path.exists(), "stale WAL removed by checkpoint");
        // A second checkpoint with no WAL at all is still a no-op.
        db.checkpoint().unwrap();
    }
    let db = Minigraf::open(&db_path).unwrap();
    let n = count_results(
        db.execute("(query [:find ?a :where [:alice :age ?a]])")
            .unwrap(),
    );
    assert_eq!(n, 1, "fact kept after the stale WAL is removed");
    db.execute("(transact [[:alice :age 31]])").unwrap();
    let n = count_results(
        db.execute("(query [:find ?a :as-of 1 :where [:alice :age ?a]])")
            .unwrap(),
    );
    assert_eq!(n, 1, "the next write does not reuse tx 1");
}

// ── 4. Partial WAL entry is discarded; earlier entries intact ─────────────────

/// Write 1 fact, crash (no checkpoint), then append garbage bytes to the WAL
/// to simulate a partial write. Reopen and verify exactly 1 fact is recovered.
#[test]
fn test_partial_wal_entry_discarded_earlier_entries_intact() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("partial.graph");
    let wal_path = wal_path_for(&db_path);

    // Session 1: write 1 fact and crash
    run_crashing_child(
        &db_path,
        usize::MAX,
        &[r#"(transact [[:alice :name "Alice"]])"#],
        CrashTx::Implicit,
    );

    // Append garbage bytes after the valid WAL entry (simulate partial second write)
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&wal_path)
            .unwrap();
        // Bad checksum + partial payload
        file.write_all(&[0xFF, 0xFF, 0xFF, 0xFF, 0xDE, 0xAD, 0xBE, 0xEF])
            .unwrap();
    }

    // Recovery session
    let db2 = Minigraf::open(&db_path).unwrap();
    let n = count_results(
        db2.execute("(query [:find ?name :where [?e :name ?name]])")
            .unwrap(),
    );
    assert_eq!(
        n, 1,
        "exactly 1 fact (Alice) must survive despite partial WAL entry"
    );
}

// ── 5. Manual checkpoint deletes WAL ─────────────────────────────────────────

/// Write with a high threshold (WAL will not auto-checkpoint), verify WAL exists,
/// then call checkpoint() and verify the fact is still visible (and WAL is gone).
#[test]
fn test_manual_checkpoint_deletes_wal() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("manual_cp.graph");
    let wal_path = wal_path_for(&db_path);

    let db = Minigraf::open_with_options(
        &db_path,
        OpenOptions::default().wal_checkpoint_threshold(usize::MAX),
    )
    .unwrap();

    db.execute(r#"(transact [[:alice :name "Alice"]])"#)
        .unwrap();

    // WAL must exist (no auto-checkpoint fired)
    assert!(
        wal_path.exists(),
        "WAL must exist after write with high threshold"
    );

    // Manual checkpoint
    db.checkpoint().unwrap();

    // WAL must be gone
    assert!(
        !wal_path.exists(),
        "WAL must be deleted after manual checkpoint"
    );

    // Fact must still be visible
    let n = count_results(
        db.execute("(query [:find ?name :where [?e :name ?name]])")
            .unwrap(),
    );
    assert_eq!(n, 1, "Alice must still be visible after checkpoint");

    // Nothing is pending after the checkpoint above (no WAL to lose), so a
    // real crash and a normal close are observationally identical here.
    // Dropping `db` releases the kernel file lock exactly as process death
    // would — no subprocess is needed just to prove that.
    drop(db);

    // Main file header must reflect the checkpoint.
    // Reads the raw bytes: version is at offset 4..8 (u32 LE),
    // last_checkpointed_tx_count is at offset 24..32 (u64 LE).
    //
    // This read has to come AFTER the drop above. Windows file locks are
    // mandatory rather than advisory, and they exclude every other handle --
    // including another handle in this same process. Reading the header
    // through a second `File` while `db` still holds the lock fails on
    // Windows with os error 33, "another process has locked a portion of the
    // file", even though the "other process" is us. On Unix the lock is
    // advisory and the read would succeed either way, which is exactly why
    // this only ever failed on one leg of the CI matrix.
    {
        use std::io::Read;
        let mut f = std::fs::File::open(&db_path).unwrap();
        let mut page = vec![0u8; PAGE_SIZE];
        f.read_exact(&mut page).unwrap();
        let last_checkpointed_tx_count = u64::from_le_bytes(page[24..32].try_into().unwrap());
        assert!(
            last_checkpointed_tx_count > 0,
            "last_checkpointed_tx_count must be set after checkpoint"
        );
    }

    // Reopen: must recover the fact from the main file alone (no WAL needed)
    let db2 = Minigraf::open(&db_path).unwrap();
    let n2 = count_results(
        db2.execute("(query [:find ?name :where [?e :name ?name]])")
            .unwrap(),
    );
    assert_eq!(
        n2, 1,
        "Alice must be present after reopen when already checkpointed"
    );
}

// ── 6. Auto-checkpoint fires at threshold ─────────────────────────────────────

/// Set threshold=2, write 2 facts (triggering auto-checkpoint on the 2nd write),
/// close, then reopen. The facts must be in the main file — no WAL needed for
/// recovery.
#[test]
fn test_auto_checkpoint_fires_at_threshold() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("autocheckpoint.graph");
    let wal_path = wal_path_for(&db_path);

    // Session 1: 2 writes → auto-checkpoint fires on 2nd write
    {
        let db = Minigraf::open_with_options(
            &db_path,
            OpenOptions::default().wal_checkpoint_threshold(2),
        )
        .unwrap();
        db.execute(r#"(transact [[:alice :name "Alice"]])"#)
            .unwrap();
        db.execute(r#"(transact [[:bob :name "Bob"]])"#).unwrap();
        // After 2nd write the auto-checkpoint should have fired and deleted the WAL.
        assert!(
            !wal_path.exists(),
            "WAL must be deleted after auto-checkpoint at threshold=2"
        );
        // Nothing is pending here — the auto-checkpoint above already
        // flushed the WAL, so a normal drop releases the kernel lock
        // exactly as a real crash would, with nothing left to lose.
    }

    // No WAL after close
    assert!(
        !wal_path.exists(),
        "WAL must not exist after auto-checkpoint close"
    );

    // Session 2: facts must be in main file (no WAL replay needed)
    let db2 = Minigraf::open(&db_path).unwrap();
    let n = count_results(
        db2.execute("(query [:find ?name :where [?e :name ?name]])")
            .unwrap(),
    );
    assert_eq!(
        n, 2,
        "both Alice and Bob must survive via main file after auto-checkpoint"
    );
}

// ── 7. Explicit tx: all-or-nothing commit ─────────────────────────────────────

/// begin_write → 2 transacts → commit → crash → reopen.
/// Both facts must be present.
#[test]
fn test_explicit_tx_all_or_nothing_commit() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("explicit_commit.graph");

    // Session 1: one explicit transaction with both facts, committed
    // together, then crash before checkpoint. `CrashTx::Explicit` makes the
    // child wrap both statements in a single `begin_write()` / `commit()`,
    // so this pins two distinct things: that `WriteTransaction::commit()`
    // itself writes to the WAL (not just the implicit per-statement
    // `db.execute()` path, which `test_implicit_tx_execute_survives_replay`
    // already covers), and that the commit is atomic as a unit — recovery
    // below must see both facts together, never just one of them.
    run_crashing_child(
        &db_path,
        usize::MAX,
        &[
            r#"(transact [[:alice :name "Alice"]])"#,
            r#"(transact [[:bob :name "Bob"]])"#,
        ],
        CrashTx::Explicit,
    );

    // Recovery session
    let db2 = Minigraf::open(&db_path).unwrap();
    let n = count_results(
        db2.execute("(query [:find ?name :where [?e :name ?name]])")
            .unwrap(),
    );
    assert_eq!(
        n, 2,
        "both Alice and Bob must survive explicit commit + crash"
    );
}

// ── 8. Explicit tx: rollback not persisted ────────────────────────────────────

/// begin_write → transact → rollback → close normally → reopen.
/// Zero facts must be present.
#[test]
fn test_explicit_tx_rollback_not_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("rollback.graph");

    // Session 1: write then rollback
    {
        let db = Minigraf::open(&db_path).unwrap();
        let mut tx = db.begin_write().unwrap();
        tx.execute(r#"(transact [[:alice :name "Alice"]])"#)
            .unwrap();
        tx.rollback();
        // Normal close (Drop checkpoints — nothing to checkpoint since rollback
        // means no WAL entry was written).
    }

    // Session 2: reopen and verify 0 facts
    let db2 = Minigraf::open(&db_path).unwrap();
    let n = count_results(
        db2.execute("(query [:find ?name :where [?e :name ?name]])")
            .unwrap(),
    );
    assert_eq!(n, 0, "rolled-back facts must not survive reopen");
}

// ── 9. Explicit tx: multiple transacts then rollback ─────────────────────────

/// begin_write → 2 transacts → rollback → close normally → reopen.
/// Zero facts must be present (both transacts were inside the rolled-back tx).
#[test]
fn test_explicit_tx_multiple_transacts_rollback_not_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("multi_rollback.graph");
    let opts = OpenOptions::default().wal_checkpoint_threshold(usize::MAX);

    {
        let db = Minigraf::open_with_options(&db_path, opts).unwrap();
        let mut tx = db.begin_write().unwrap();
        tx.execute(r#"(transact [[:alice :name "Alice"]])"#)
            .unwrap();
        tx.execute(r#"(transact [[:bob :name "Bob"]])"#).unwrap();
        tx.rollback();
        // db drops here → checkpoint (nothing to checkpoint since both facts were rolled back)
    }

    let db2 = Minigraf::open(&db_path).unwrap();
    let n = count_results(
        db2.execute("(query [:find ?name :where [?e :name ?name]])")
            .unwrap(),
    );
    assert_eq!(n, 0, "both rolled-back facts must not persist after reopen");
}

// ── 10. Concurrent reads while writer holds lock ─────────────────────────────

/// Commit a fact, then begin_write on the main thread (holds write lock).
/// Spawn a reader thread — it should be able to execute a query concurrently
/// because read-only `execute()` does not acquire the write lock.
#[test]
fn test_concurrent_reads_while_writer_holds_lock() {
    use std::sync::{Arc, Barrier};

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.graph");

    let db = Minigraf::open(&db_path).unwrap();
    db.execute("(transact [[:alice :name \"Alice\"]])").unwrap();
    db.checkpoint().unwrap();

    let db2 = db.clone();
    let barrier = Arc::new(Barrier::new(2));
    let barrier2 = Arc::clone(&barrier);

    // Hold write lock on main thread
    let _tx = db.begin_write().unwrap();

    // Spawn reader — must wait at barrier (guaranteeing write lock is held), then query
    let reader = std::thread::spawn(move || {
        barrier2.wait(); // synchronize: write lock is held at this point
        count_results(
            db2.execute("(query [:find ?name :where [?e :name ?name]])")
                .unwrap(),
        )
    });

    barrier.wait(); // signal: write lock is now held, reader may proceed
    let n = reader.join().unwrap();
    assert_eq!(
        n, 1,
        "reader must see committed state while writer holds the lock"
    );
    // _tx drops here (implicit rollback)
}

// ── 11. Implicit execute() write survives WAL replay ─────────────────────────

/// Verifies that `Minigraf::execute("(transact ...)")` writes to the WAL
/// *before* applying facts to in-memory FactStorage, so that WAL replay on
/// reopen returns the correct facts.
///
/// Test strategy:
/// 1. Open a file-backed database with a very high checkpoint threshold.
/// 2. Call `execute("(transact ...)")` — the implicit-transaction path.
/// 3. Crash a child process holding the database (no Drop checkpoint).
/// 4. Reopen the database (triggers WAL replay).
/// 5. Assert the fact is present — proving the WAL was written during step 2.
#[test]
fn test_implicit_tx_execute_survives_replay() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("implicit_tx.graph");
    let wal_path = wal_path_for(&db_path);

    // Session 1: write via implicit execute() then crash (skip Drop)
    run_crashing_child(
        &db_path,
        usize::MAX,
        &[r#"(transact [[:alice :name "Alice"]])"#],
        CrashTx::Implicit,
    );

    // WAL must exist — no checkpoint fired.
    assert!(wal_path.exists(), "WAL must exist after simulated crash");

    // Session 2: reopen triggers WAL replay.
    let db2 = Minigraf::open(&db_path).unwrap();
    let n = count_results(
        db2.execute("(query [:find ?name :where [?e :name ?name]])")
            .unwrap(),
    );
    assert_eq!(
        n, 1,
        "Alice must be recovered via WAL replay after implicit execute() crash"
    );
}

// ══ #209 WAL crash-recovery matrix ════════════════════════════════════════

fn read_wal_bytes(db_path: &std::path::Path) -> Vec<u8> {
    std::fs::read(wal_path_for(db_path)).unwrap_or_default()
}

fn write_wal_bytes(db_path: &std::path::Path, bytes: &[u8]) {
    std::fs::write(wal_path_for(db_path), bytes).unwrap();
}

fn setup_db_with_one_fact() -> (tempfile::TempDir, std::path::PathBuf, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.graph");
    run_crashing_child(
        &db_path,
        1000,
        &[r#"(transact [[:e1 :name "Alice"]])"#],
        CrashTx::Implicit,
    );
    let wal_bytes = read_wal_bytes(&db_path);
    (dir, db_path, wal_bytes)
}

fn query_names(db_path: &std::path::Path) -> Vec<String> {
    let db = minigraf::db::Minigraf::open(db_path).unwrap();
    match db
        .execute("(query [:find ?n :where [?e :name ?n]])")
        .unwrap()
    {
        minigraf::QueryResult::QueryResults { results, .. } => results
            .into_iter()
            .flatten()
            .filter_map(|v| match v {
                minigraf::Value::String(s) => Some(s),
                _ => None,
            })
            .collect(),
        _ => vec![],
    }
}

#[test]
fn wal_recover_truncated_length_header() {
    let (_dir, db_path, wal_bytes) = setup_db_with_one_fact();
    assert!(!wal_bytes.is_empty(), "WAL should have content");
    write_wal_bytes(&db_path, &wal_bytes[..wal_bytes.len() / 2]);
    let names = query_names(&db_path);
    assert_eq!(names.len(), 0, "partial WAL entry must not be applied");
}

#[test]
fn wal_recover_truncated_payload() {
    let (_dir, db_path, wal_bytes) = setup_db_with_one_fact();
    let truncation_point = (wal_bytes.len() * 3) / 4;
    write_wal_bytes(&db_path, &wal_bytes[..truncation_point]);
    let names = query_names(&db_path);
    assert_eq!(
        names.len(),
        0,
        "entry with truncated payload must not be applied"
    );
}

#[test]
fn wal_recover_bad_checksum_second_entry() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.graph");
    run_crashing_child(
        &db_path,
        1000,
        &[
            r#"(transact [[:e1 :name "Alice"]])"#,
            r#"(transact [[:e2 :name "Bob"]])"#,
        ],
        CrashTx::Implicit,
    );
    let mut wal_bytes = read_wal_bytes(&db_path);
    assert!(wal_bytes.len() > 36, "WAL too short to corrupt");
    let n = wal_bytes.len();
    wal_bytes[n - 4] ^= 0xFF;
    wal_bytes[n - 3] ^= 0xFF;
    write_wal_bytes(&db_path, &wal_bytes);
    let names = query_names(&db_path);
    assert_eq!(
        names.len(),
        1,
        "only the entry before bad checksum should replay"
    );
    assert!(names.contains(&"Alice".to_string()), "Alice should survive");
}

#[test]
fn wal_recover_committed_tx_crash_before_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.graph");
    // `CrashTx::Explicit` makes the child commit through
    // `begin_write()`/`commit()`, pinning that an explicitly committed
    // transaction (not just the implicit `db.execute()` path) survives a
    // crash before checkpoint.
    run_crashing_child(
        &db_path,
        1000,
        &[r#"(transact [[:e1 :name "Charlie"]])"#],
        CrashTx::Explicit,
    );
    let names = query_names(&db_path);
    assert_eq!(
        names.len(),
        1,
        "committed tx must survive crash before checkpoint"
    );
    assert!(
        names.contains(&"Charlie".to_string()),
        "Charlie must be present"
    );
}

#[test]
fn wal_recover_rollback_not_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.graph");
    {
        let db = minigraf::db::Minigraf::open(&db_path).unwrap();
        let mut tx = db.begin_write().unwrap();
        tx.execute(r#"(transact [[:e1 :name "Dave"]])"#).unwrap();
        tx.rollback();
        // Rollback discards pending facts before they are ever flushed to
        // the WAL, so a normal drop here releases the kernel lock with
        // nothing left to recover on reopen.
    }
    let names = query_names(&db_path);
    assert_eq!(
        names.len(),
        0,
        "rolled-back fact must not appear after reopen"
    );
}

#[test]
fn wal_recover_multiple_committed_corrupt_tail() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.graph");
    run_crashing_child(
        &db_path,
        1000,
        &[
            r#"(transact [[:e1 :name "Eve"]])"#,
            r#"(transact [[:e2 :name "Frank"]])"#,
        ],
        CrashTx::Implicit,
    );
    let mut wal_bytes = read_wal_bytes(&db_path);
    wal_bytes.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0x00, 0x00]);
    write_wal_bytes(&db_path, &wal_bytes);
    let names = query_names(&db_path);
    assert_eq!(
        names.len(),
        2,
        "both valid entries must replay; junk tail is discarded"
    );
}

#[test]
fn wal_corrupt_tail_never_applied() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.graph");
    run_crashing_child(
        &db_path,
        1000,
        &[r#"(transact [[:e1 :name "Grace"]])"#],
        CrashTx::Implicit,
    );
    let mut wal_bytes = read_wal_bytes(&db_path);
    let mut fake_entry: Vec<u8> = Vec::new();
    fake_entry.extend_from_slice(&0u32.to_le_bytes());
    fake_entry.extend_from_slice(&999u64.to_le_bytes());
    fake_entry.extend_from_slice(&1000u64.to_le_bytes());
    wal_bytes.extend_from_slice(&fake_entry);
    write_wal_bytes(&db_path, &wal_bytes);
    let names = query_names(&db_path);
    assert!(names.contains(&"Grace".to_string()), "Grace should replay");
    assert_eq!(names.len(), 1, "fake entry must not create phantom facts");
}

/// A crash during an append leaves a torn entry at the end of the WAL. The
/// next session's commits must not be appended after it, or recovery stops
/// at the torn entry and loses them after a second crash (#513).
#[test]
fn wal_commit_after_torn_tail_survives_second_crash() {
    // A second entry to tear: the WAL of a session that wrote two facts.
    let (_template_dir, template_path, one_entry) = setup_db_with_one_fact();
    run_crashing_child(
        &template_path,
        1000,
        &[r#"(transact [[:e9 :name "Torn"]])"#],
        CrashTx::Implicit,
    );
    let two_entries = read_wal_bytes(&template_path);
    let second_entry = &two_entries[one_entry.len()..];
    assert!(second_entry.len() > 12, "second entry too short to tear");
    let mut bad_crc = second_entry.to_vec();
    bad_crc[0] ^= 0xFF;

    let tails: [(&str, Vec<u8>); 4] = [
        ("partial checksum", second_entry[..2].to_vec()),
        ("partial header", second_entry[..10].to_vec()),
        (
            "partial payload",
            second_entry[..second_entry.len() - 3].to_vec(),
        ),
        ("bad checksum", bad_crc),
    ];
    for (name, tail) in tails {
        let (_dir, db_path, mut torn) = setup_db_with_one_fact();
        torn.extend_from_slice(&tail);
        write_wal_bytes(&db_path, &torn);
        run_crashing_child(
            &db_path,
            1000,
            &[r#"(transact [[:e2 :name "Bob"]])"#],
            CrashTx::Implicit,
        );
        let mut names = query_names(&db_path);
        names.sort();
        assert_eq!(
            names,
            ["Alice", "Bob"],
            "a commit after a torn tail must survive ({name})"
        );
    }
}

// ══ #214 lock-leak tests ══════════════════════════════════════════════════

#[test]
fn write_lock_not_leaked_after_rollback() {
    let db = minigraf::db::Minigraf::in_memory().unwrap();
    let mut tx1 = db.begin_write().unwrap();
    tx1.execute(r#"(transact [[:e1 :name "Temp"]])"#).unwrap();
    tx1.rollback();
    let mut tx2 = db.begin_write().unwrap();
    tx2.execute(r#"(transact [[:e2 :name "Perm"]])"#).unwrap();
    tx2.commit().unwrap();
    let n = count_results(
        db.execute("(query [:find ?n :where [?e :name ?n]])")
            .unwrap(),
    );
    assert_eq!(n, 1, "only committed fact should be visible");
}

#[test]
fn write_state_clean_after_drop() {
    let db = minigraf::db::Minigraf::in_memory().unwrap();
    {
        let mut tx = db.begin_write().unwrap();
        tx.execute(r#"(transact [[:e1 :name "Ghost"]])"#).unwrap();
        // drop without commit or rollback
    }
    let mut tx2 = db.begin_write().unwrap();
    tx2.execute(r#"(transact [[:e2 :name "Real"]])"#).unwrap();
    tx2.commit().unwrap();
    let n = count_results(
        db.execute("(query [:find ?n :where [?e :name ?n]])")
            .unwrap(),
    );
    assert_eq!(n, 1, "only committed fact visible after dropped tx");
}

// ── 12. V2 file upgrades to V3 on checkpoint ─────────────────────────────────

/// Create a v2-format `.graph` file manually (version field = 2, no
/// `last_checkpointed_tx_count`), open it with `Minigraf`, write a fact,
/// checkpoint, then read the raw header and verify it is now v3.
#[test]
fn test_v2_file_opens_and_upgrades_to_v3_on_checkpoint() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("v2.graph");

    // ── Build a minimal v2 `.graph` file ──────────────────────────────────
    //
    // V2 and V3 have identical binary layouts.
    // The only difference is the version field (bytes 4-7): 2 vs 3.
    // In V2, bytes 24-31 were the unused `edge_count` field (always 0).
    // Phase 5 repurposed that slot as `last_checkpointed_tx_count` without
    // changing the wire layout. Opening a V2 file with Phase 5 code works
    // transparently because `last_checkpointed_tx_count` reads as 0 from
    // the old `edge_count` slot.
    //
    // The file contains exactly 1 page (the header page, 4096 bytes).
    {
        let mut page = vec![0u8; PAGE_SIZE];
        // magic
        page[0..4].copy_from_slice(b"MGRF");
        // version = 2
        page[4..8].copy_from_slice(&2u32.to_le_bytes());
        // page_count = 1
        page[8..16].copy_from_slice(&1u64.to_le_bytes());
        // node_count = 0 (bytes 16..24 already zero)
        // last_checkpointed_tx_count = 0 (bytes 24..32 already zero)
        // reserved = 0 (bytes 32..64 already zero)

        let mut file = std::fs::File::create(&db_path).unwrap();
        file.write_all(&page).unwrap();
        file.sync_all().unwrap();
    }

    // ── Open, write a fact, and checkpoint ────────────────────────────────
    {
        let db = Minigraf::open(&db_path).unwrap();
        db.execute(r#"(transact [[:alice :name "Alice"]])"#)
            .unwrap();
        db.checkpoint().unwrap();
        // Drop runs another checkpoint, but that's idempotent.
    }

    // ── Read the raw header and assert version = 7 ───────────────────────
    // Reads raw bytes: magic at 0..4, version at 4..8 (u32 LE),
    // last_checkpointed_tx_count at 24..32 (u64 LE).
    let raw = std::fs::read(&db_path).unwrap();
    assert!(
        raw.len() >= PAGE_SIZE,
        "file must be at least one page after checkpoint"
    );
    let magic = &raw[0..4];
    let version = u32::from_le_bytes(raw[4..8].try_into().unwrap());
    let last_checkpointed_tx_count = u64::from_le_bytes(raw[24..32].try_into().unwrap());
    assert_eq!(version, 7, "file must be upgraded to v7 on checkpoint");
    assert_eq!(magic, b"MGRF", "magic number must be preserved");
    assert!(
        last_checkpointed_tx_count > 0,
        "last_checkpointed_tx_count must be set after checkpoint on v2→v6 upgrade"
    );
}

/// #476: `wal_checkpoint_threshold(usize::MAX)` suppresses the close-time save
/// as well as the checkpoint. Before the fix, dropping the handle still wrote
/// every pending fact to the `.graph` file and left a fully checkpointed WAL.
#[test]
fn test_max_threshold_drop_leaves_graph_file_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("nosave.graph");
    let wal_path = wal_path_for(&db_path);
    {
        let db = Minigraf::open(&db_path).unwrap();
        db.execute("(transact [[:e0 :a0 0]])").unwrap();
    }
    assert!(!wal_path.exists(), "default close checkpoints");
    let before = std::fs::read(&db_path).unwrap();
    for sync in [minigraf::SyncMode::Full, minigraf::SyncMode::Normal] {
        let db = OpenOptions::new()
            .synchronous(sync)
            .wal_checkpoint_threshold(usize::MAX)
            .path(&db_path)
            .open()
            .unwrap();
        db.execute("(transact [[:e0 :a0 1]])").unwrap();
        db.execute("(transact [[:e0 :a0 2]])").unwrap();
        drop(db);
        assert!(
            std::fs::read(&db_path).unwrap() == before,
            ".graph file unchanged by drop"
        );
        assert!(wal_path.exists(), "WAL kept by drop");
        std::fs::remove_file(&wal_path).unwrap();
    }
    // The WAL alone carries the writes: keep one, reopen, and they replay.
    {
        let db = OpenOptions::new()
            .wal_checkpoint_threshold(usize::MAX)
            .path(&db_path)
            .open()
            .unwrap();
        db.execute("(transact [[:e0 :a0 1]])").unwrap();
    }
    let db = Minigraf::open(&db_path).unwrap();
    assert_eq!(db.current_tx_count(), 2, "WAL entry replayed on reopen");
    let r = db
        .execute("(query [:find ?v :where [:e0 :a0 ?v]])")
        .unwrap();
    assert_eq!(count_results(r), 2, "both values visible after replay");
}
