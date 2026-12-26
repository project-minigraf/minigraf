use super::*;
use crate::FactFilter;
use crate::storage::fault::{self, Fault, Site};

const QUERY: &str = r#"(query [:find ?v :valid-at "9999-12-31" :where [?e :n ?v] :order-by [?v]])"#;
const WRITE: &str = "(transact [[:item :n 2] [:item :n 3]])";
const REJECT: &str = r#"(transact [[:item :n 7 {:valid-from "2000-01-01"}]
    [:item :n 8] [:item :n 7 {:valid-from "2010-01-01"}]])"#;

fn database(chunk: usize) -> (tempfile::TempDir, Minigraf) {
    let dir = tempfile::tempdir().unwrap();
    let db = OpenOptions::new()
        .transaction_chunk_facts(chunk)
        .wal_checkpoint_threshold(3)
        .path(dir.path().join("commit.graph"))
        .open()
        .unwrap();
    db.execute("(transact [[:item :n 1]])").unwrap();
    db.execute("(transact [])").unwrap();
    assert_unchanged(&db);
    (dir, db)
}

fn assert_read(cursor: Cursor, version: u64, values: &[i64]) {
    assert_eq!(cursor.snapshot_version().unwrap(), version);
    let rows = cursor.collect::<Result<Vec<_>, _>>().unwrap();
    let expected: Vec<_> = values.iter().map(|&v| vec![Value::Integer(v)]).collect();
    assert_eq!(rows, expected);
}

fn assert_log(db: &Minigraf, expected: &[(u64, i64, bool)]) {
    let mut log: Vec<_> = db
        .fact_log(&FactFilter::new())
        .unwrap()
        .map(|r| {
            let r = r.unwrap();
            assert_eq!(
                r.entity,
                uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b":item")
            );
            assert_eq!(r.attribute, ":n");
            let Value::Integer(n) = r.value else {
                panic!("expected an integer")
            };
            (r.tx_count, n, r.asserted)
        })
        .collect();
    log.sort_unstable();
    assert_eq!(log, expected);
}

fn assert_unchanged(db: &Minigraf) {
    assert_eq!(db.current_tx_count(), 2);
    assert_read(db.query(QUERY).unwrap(), 1, &[1]);
    assert_log(db, &[(1, 1, true)]);
}

fn assert_released(db: &Minigraf) {
    assert!(!db.inner.write_lock.try_lock().unwrap().owned);
    db.begin_write().unwrap().rollback();
}

macro_rules! both_writers {
    ($chunk:expr, |$db:ident, $tx:ident| $body:block) => {{
        {
            let (_dir, $db) = database($chunk);
            let mut $tx = $db.begin_write().unwrap();
            $body
            assert_released(&$db);
        }
        {
            let (_dir, $db) = database($chunk);
            let mut $tx = $db.begin_write_owned().unwrap();
            $body
            assert_released(&$db);
        }
    }};
}

#[test]
fn rollback_and_drop_preserve_history() {
    for chunk in [1, 10] {
        for rollback in [true, false] {
            both_writers!(chunk, |db, tx| {
                tx.execute(WRITE).unwrap();
                assert_eq!(tx.state.large.is_some(), chunk == 1);
                if rollback {
                    tx.rollback();
                } else {
                    drop(tx);
                }
                assert_unchanged(&db);
            });
        }
    }
}

#[test]
fn commit_version_matches_each_record_after_another_writer() {
    for chunk in [1, 10] {
        both_writers!(chunk, |db, tx| {
            tx.execute(WRITE).unwrap();
            tx.execute("(retract [[:item :n 1]])").unwrap();
            let receipt = tx.commit_with_version();
            let cursor = db.query(QUERY).unwrap();
            let mut later = db.begin_write().unwrap();
            later.execute("(transact [[:item :n 4]])").unwrap();
            later.commit().unwrap();

            let version = receipt.unwrap().unwrap();
            assert_eq!(version, 3);
            assert_read(cursor, version, &[2, 3]);
            assert_read(db.query(QUERY).unwrap(), 4, &[2, 3, 4]);
            assert_log(
                &db,
                &[
                    (1, 1, true),
                    (version, 1, false),
                    (version, 2, true),
                    (version, 3, true),
                    (4, 4, true),
                ],
            );
        });
    }
}

#[test]
fn no_facts_means_no_version() {
    for command in [
        None,
        Some(QUERY),
        Some("(rule [(number ?e ?v) [?e :n ?v]])"),
        Some("(update [:where [?e :missing ?v] :assert [[?e :n ?v]] :max-work 100 :max-writes 1])"),
    ] {
        both_writers!(10, |db, tx| {
            if let Some(stmt) = command {
                match tx.execute(stmt).unwrap() {
                    QueryResult::QueryResults { results, .. } if stmt == QUERY => {
                        assert_eq!(results, [vec![Value::Integer(1)]]);
                    }
                    QueryResult::Ok if stmt != QUERY => {}
                    _ => panic!("unexpected statement result"),
                }
            }
            assert_eq!(tx.commit_with_version().unwrap(), None);
            assert_unchanged(&db);
        });
    }
}

#[test]
fn absent_retraction_has_a_version() {
    both_writers!(10, |db, tx| {
        tx.execute("(retract [[:item :n 9]])").unwrap();
        assert_eq!(tx.commit_with_version().unwrap(), Some(3));
        assert_read(db.query(QUERY).unwrap(), 3, &[1]);
        assert_log(&db, &[(1, 1, true), (3, 9, false)]);
    });
}

#[test]
fn rejected_statements_alone_take_no_version() {
    for chunk in [1, 10] {
        both_writers!(chunk, |db, tx| {
            assert_eq!(tx.execute(REJECT).unwrap_err().code(), "API-011");
            assert_eq!(tx.state.large.is_some(), chunk == 1);
            assert_eq!(tx.commit_with_version().unwrap(), None);
            assert_unchanged(&db);
        });
    }
}

#[test]
fn only_retained_statements_receive_the_commit_version() {
    for chunk in [1, 10] {
        both_writers!(chunk, |db, tx| {
            tx.execute(WRITE).unwrap();
            assert_eq!(tx.execute(REJECT).unwrap_err().code(), "API-011");
            tx.execute("(retract [[:item :n 2]])").unwrap();
            assert_eq!(tx.commit_with_version().unwrap(), Some(3));
            assert_read(db.query(QUERY).unwrap(), 3, &[1, 3]);
            assert_log(&db, &[(1, 1, true), (3, 2, false), (3, 3, true)]);
        });
    }
}

#[test]
fn commit_validation_failure_releases_writer_without_allocating() {
    both_writers!(10, |db, tx| {
        tx.execute(WRITE).unwrap();
        // Expire a default-from window between staging and commit without waiting on the clock.
        tx.state.staged.pending_facts[0].valid_to = 0;
        assert_eq!(tx.commit_with_version().unwrap_err().code(), "API-019");
        assert_unchanged(&db);
    });
}

#[test]
fn commit_io_failure_releases_writer() {
    for (chunk, fault, at, site) in [
        (10, Fault::Eio, 0, Site::WalWrite),
        (10, Fault::SyncEio, 1, Site::PageSync),
        (1, Fault::SyncEio, 0, Site::PageSync),
    ] {
        both_writers!(chunk, |db, tx| {
            tx.execute(WRITE).unwrap();
            fault::arm(fault, at);
            let result = tx.commit_with_version();
            assert_eq!(fault::disarm(), Some(site));
            assert_eq!(result.unwrap_err().code(), "INT-000");
            if chunk == 10 && site == Site::PageSync {
                assert_read(db.query(QUERY).unwrap(), 3, &[1, 2, 3]);
                assert_log(&db, &[(1, 1, true), (3, 2, true), (3, 3, true)]);
            } else {
                assert_read(db.query(QUERY).unwrap(), 1, &[1]);
                assert_log(&db, &[(1, 1, true)]);
            }
        });
    }
}

#[test]
fn poisoned_owned_commit_releases_writer() {
    let (_dir, db) = database(10);
    let mut tx = db.begin_write_owned().unwrap();
    tx.execute(WRITE).unwrap();
    let poison = db.clone();
    assert!(
        std::thread::spawn(move || {
            let _guard = poison.inner.write_lock.lock().unwrap();
            panic!("poison the write lock");
        })
        .join()
        .is_err()
    );
    assert_eq!(tx.commit_with_version().unwrap_err().code(), "API-001");
    let slot = db
        .inner
        .write_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(!slot.owned);
    drop(slot);
    assert_eq!(db.begin_write_owned().unwrap_err().code(), "API-001");
    assert_unchanged(&db);
}
