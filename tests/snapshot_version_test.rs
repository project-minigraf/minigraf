#![cfg(not(target_arch = "wasm32"))]
#![cfg(test)]

use minigraf::{Cursor, FactFilter, FactRecord, LogWriter, Minigraf, OpenOptions, Value};
use uuid::Uuid;

const VALUES: &str =
    "(query [:find ?v :valid-at :any-valid-time :where [?e :n ?v] :order-by [?v]])";

fn assert_read(cursor: Cursor, version: u64, values: &[i64]) {
    assert_eq!(cursor.snapshot_version().unwrap(), version);
    let rows = cursor.collect::<Result<Vec<_>, _>>().unwrap();
    let expected: Vec<_> = values.iter().map(|&v| vec![Value::Integer(v)]).collect();
    assert_eq!(rows, expected);
}

fn assert_history(db: &Minigraf, transactions: &[u64], values: &[i64]) {
    let log: Vec<_> = db
        .fact_log(&FactFilter::new())
        .unwrap()
        .map(|r| r.unwrap().tx_count)
        .collect();
    assert_eq!(log, transactions);
    let version = log.last().copied().unwrap_or(0);
    assert_read(db.query(VALUES).unwrap(), version, values);
    assert_read(
        db.prepare(VALUES).unwrap().query(&[]).unwrap(),
        version,
        values,
    );
}

#[test]
fn cursors_follow_recorded_transactions() {
    let dir = tempfile::tempdir().unwrap();
    let file = OpenOptions::new()
        .transaction_chunk_facts(2)
        .path(dir.path().join("writes.graph"))
        .open()
        .unwrap();
    for db in [Minigraf::in_memory().unwrap(), file] {
        assert_history(&db, &[], &[]);
        db.execute("(transact [[:a :n 1]])").unwrap();
        assert_history(&db, &[1], &[1]);
        db.checkpoint().unwrap();
        assert_history(&db, &[1], &[1]);

        let mut tx = db.begin_write().unwrap();
        tx.execute("(transact [[:b :n 2]])").unwrap();
        tx.commit().unwrap();
        assert_history(&db, &[1, 2], &[1, 2]);

        let mut tx = db.begin_write_owned().unwrap();
        tx.execute("(update [:where [?e :n 2] :assert [[?e :n 3]] :max-work 100 :max-writes 1])")
            .unwrap();
        tx.commit().unwrap();
        assert_history(&db, &[1, 2, 3], &[1, 2, 3]);

        db.execute("(transact [[:d :n 4] [:e :n 5] [:f :n 6]])")
            .unwrap();
        assert_history(&db, &[1, 2, 3, 4, 4, 4], &[1, 2, 3, 4, 5, 6]);
        db.checkpoint().unwrap();
        assert_history(&db, &[1, 2, 3, 4, 4, 4], &[1, 2, 3, 4, 5, 6]);
    }
}

#[test]
fn version_precedes_query_filters() {
    let db = Minigraf::in_memory().unwrap();
    db.execute(r#"(transact [[:a :n 1 {:valid-from "2000-01-01"}]])"#)
        .unwrap();
    db.execute(r#"(transact [[:b :n 2 {:valid-from "2010-01-01"}]])"#)
        .unwrap();
    assert_read(db.query(VALUES).unwrap(), 2, &[1, 2]);
    db.execute("(transact [[:c :other 3]])").unwrap();
    db.execute("(rule [(number ?e ?v) [?e :n ?v]])").unwrap();
    for (query, values) in [
        (VALUES, &[1, 2][..]),
        ("(query [:find ?v :where [?e :missing ?v]])", &[]),
        ("(query [:find (count ?v) :where [?e :n ?v]])", &[2]),
        (
            "(query [:find ?v :where (number ?e ?v) :order-by [?v]])",
            &[1, 2],
        ),
        ("(query [:find ?v :as-of 1 :where [?e :n ?v]])", &[1]),
        (
            r#"(query [:find ?v :valid-at "2005-01-01" :where [?e :n ?v]])"#,
            &[1],
        ),
    ] {
        assert_read(db.query(query).unwrap(), 3, values);
    }
}

#[test]
fn retractions_alone_advance_the_version() {
    let dir = tempfile::tempdir().unwrap();
    let db = Minigraf::open(dir.path().join("retract.graph")).unwrap();
    db.execute("(retract [[:a :n 1]])").unwrap();
    assert_history(&db, &[1], &[]);
    db.checkpoint().unwrap();
    assert_history(&db, &[1], &[]);
}

#[test]
fn cursor_keeps_its_prefix_across_batches_and_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let db = Minigraf::open(dir.path().join("prefix.graph")).unwrap();
    let prepared = db.prepare(VALUES).unwrap();
    db.execute("(transact [[:a :n 1] [:b :n 2]])").unwrap();
    db.checkpoint().unwrap();
    let checkpointed = db.query(VALUES).unwrap();
    db.execute("(transact [[:c :n 3]])").unwrap();
    let mut cursor = prepared.query(&[]).unwrap();
    let late = db.query(VALUES).unwrap();
    let after_save = prepared.query(&[]).unwrap();
    assert_eq!(cursor.snapshot_version().unwrap(), 2);
    assert_eq!(
        cursor.next_batch(1).unwrap().unwrap().rows(),
        &[vec![Value::Integer(1)]]
    );
    db.execute("(transact [[:d :n 4]])").unwrap();
    assert_eq!(cursor.snapshot_version().unwrap(), 2);
    assert_read(late, 2, &[1, 2, 3]);
    assert_read(prepared.query(&[]).unwrap(), 3, &[1, 2, 3, 4]);
    db.checkpoint().unwrap();
    assert_read(checkpointed, 1, &[1, 2]);
    assert_read(after_save, 2, &[1, 2, 3]);
    assert_eq!(
        cursor.next_batch(2).unwrap().unwrap().rows(),
        &[vec![Value::Integer(2)], vec![Value::Integer(3)]]
    );
    assert_eq!(cursor.next_batch(1).unwrap(), None);
    assert_eq!(cursor.snapshot_version().unwrap(), 2);
    assert_read(prepared.query(&[]).unwrap(), 3, &[1, 2, 3, 4]);
    assert_read(db.query(VALUES).unwrap(), 3, &[1, 2, 3, 4]);
}

#[test]
fn checkpoint_and_rebuild_preserve_trailing_gaps() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gaps.graph");
    let db = Minigraf::open(&path).unwrap();
    db.execute("(transact [[:a :n 1]])").unwrap();
    db.execute("(transact [])").unwrap();
    assert_eq!(db.current_tx_count(), 2);
    assert_history(&db, &[1], &[1]);
    db.checkpoint().unwrap();
    assert_history(&db, &[1], &[1]);

    db.execute("(transact [[:b :n 2]])").unwrap();
    db.execute("(transact [])").unwrap();
    assert_eq!(db.current_tx_count(), 4);
    assert_history(&db, &[1, 3], &[1, 2]);
    db.rebuild_indexes().unwrap();
    assert_history(&db, &[1, 3], &[1, 2]);
    drop(db);
    for read_only in [true, false] {
        let db = OpenOptions::new()
            .read_only(read_only)
            .path(&path)
            .open()
            .unwrap();
        assert_eq!(db.current_tx_count(), 4);
        assert_history(&db, &[1, 3], &[1, 2]);
    }
}

#[test]
fn reopen_with_pending_and_checkpointed_wal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("replay.graph");
    let wal = path.with_extension("graph.wal");
    let db = OpenOptions::new()
        .wal_checkpoint_threshold(usize::MAX)
        .path(&path)
        .open()
        .unwrap();
    db.execute("(transact [[:a :n 1]])").unwrap();
    assert_history(&db, &[1], &[1]);
    drop(db);
    let bytes = std::fs::read(&wal).unwrap();
    let db = Minigraf::open(&path).unwrap();
    assert_history(&db, &[1], &[1]);
    db.checkpoint().unwrap();
    drop(db);
    std::fs::write(&wal, bytes).unwrap();
    let db = Minigraf::open(&path).unwrap();
    assert_history(&db, &[1], &[1]);
}

#[test]
fn log_writer_gaps_do_not_label_reads_or_reuse_numbers() {
    for (records, counter, next) in [(&[2, 5][..], 9, 10), (&[], 5, 6)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("import.graph");
        let mut writer = LogWriter::create(&path, OpenOptions::new()).unwrap();
        let mut values = Vec::new();
        for &tx_count in records {
            let n = i64::try_from(tx_count).unwrap();
            values.push(n);
            writer
                .append(&FactRecord {
                    entity: Uuid::nil(),
                    attribute: ":n".into(),
                    value: Value::Integer(n),
                    tx_count,
                    tx_id: tx_count,
                    valid_from: 0,
                    valid_to: i64::MAX,
                    asserted: true,
                })
                .unwrap();
        }
        writer.advance_tx_count(counter).unwrap();
        writer.finish().unwrap();
        let db = Minigraf::open(path).unwrap();
        assert_eq!(db.current_tx_count(), counter);
        assert_history(&db, records, &values);
        let mut tx = db.begin_write().unwrap();
        tx.execute("(transact [[:b :n 11]])").unwrap();
        tx.commit().unwrap();
        let mut history = records.to_vec();
        history.push(next);
        values.push(11);
        assert_history(&db, &history, &values);
    }
}
