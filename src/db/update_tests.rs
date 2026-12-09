use super::*;
use crate::storage::fault::{self, Fault};

const ALL: &str = "(query [:find ?e ?a ?v :where [?e ?a ?v] :any-valid-time])";
const UPDATE: &str = "(update [:where [?e :a ?v] :retract [[?e :a ?v]] :assert [[?e :b ?v] [?e :link #uuid \"00000000-0000-0000-0000-000000000007\"]] :max-work 1000 :max-writes 5])";

fn rows(result: QueryResult) -> Vec<Vec<Value>> {
    let QueryResult::QueryResults { mut results, .. } = result else {
        panic!("expected rows");
    };
    results.sort();
    results
}

fn fault_run(chunk: usize, fault_kind: Fault, at: u64, reusable: bool) -> u64 {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("update-fault.graph");
    let db = Minigraf::open_with_options(&path, OpenOptions::new().page_cache_size(0)).unwrap();
    db.execute("(transact [[:e :a 1] [:e :a 2]])").unwrap();
    db.checkpoint().unwrap();
    let committed = rows(db.execute(ALL).unwrap());
    let mut tx = db
        .begin_write_with(TxOptions::new().chunk_facts(chunk))
        .unwrap();
    tx.execute("(transact [[:prior :mark 9] [:prior :mark 10]])")
        .unwrap();
    tx.execute("(retract [[:prior :mark 9]])").unwrap();
    let before = rows(tx.execute(ALL).unwrap());
    fault::arm(fault_kind, at);
    let result = tx.execute(UPDATE);
    let calls = fault::count();
    let site = fault::disarm();
    if at == u64::MAX {
        result.unwrap();
        tx.rollback();
        return calls;
    }
    assert!(result.is_err(), "injected fault must fail the statement");
    assert!(site.is_some(), "fault must fire");
    assert!(
        rows(tx.execute(ALL).unwrap()) == before,
        "completed view: chunk={chunk}, fault={fault_kind:?}, at={at}, calls={calls}"
    );
    assert!(
        matches!(tx.incoming_refs(uuid::Uuid::from_u128(7), crate::IncomingRefLimits::new(100, 1000)).unwrap(), crate::IncomingRefs::Complete { links, .. } if links.is_empty())
    );
    let reusable = reusable || site == Some(fault::Site::WalWrite);
    if reusable {
        tx.execute("(transact [[:later :ok true]])").unwrap();
        tx.commit().unwrap();
    } else {
        let committed = tx.commit();
        assert!(
            committed.is_err(),
            "failed handle: chunk={chunk}, fault={fault_kind:?}, at={at}, calls={calls}"
        );
        assert_eq!(committed.unwrap_err().code(), "STG-046");
    }
    db.kill();
    let db = Minigraf::open(&path).unwrap();
    db.verify().unwrap();
    if reusable {
        let mut expected = before;
        expected.push(vec![
            Value::Ref(uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b":later")),
            Value::Keyword(":ok".into()),
            Value::Boolean(true),
        ]);
        expected.sort();
        assert_eq!(rows(db.execute(ALL).unwrap()), expected);
    } else {
        assert_eq!(rows(db.execute(ALL).unwrap()), committed);
    }
    calls
}

#[test]
fn update_fault_atomicity() {
    for chunk in [100, 4, 1] {
        fault_run(chunk, Fault::ReadEio, 0, true);
    }
    for chunk in [4, 1] {
        let reads = fault_run(chunk, Fault::ReadEio, u64::MAX, false);
        assert!(reads > 1);
        // With the page cache disabled, the final read releases the claims tree.
        fault_run(chunk, Fault::ReadEio, reads - 1, false);
        let writes = fault_run(chunk, Fault::Eio, u64::MAX, false);
        assert!(writes > 1);
        for at in 0..writes {
            fault_run(chunk, Fault::Eio, at, false);
        }
    }
}

#[test]
fn update_wal_replay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("update-wal.graph");
    let options = OpenOptions::new().wal_checkpoint_threshold(usize::MAX);
    let db = Minigraf::open_with_options(&path, options.clone()).unwrap();
    db.execute("(transact [[:e :a 1] [:e :a 2]])").unwrap();
    db.kill();
    let db = Minigraf::open_with_options(&path, options).unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute(UPDATE).unwrap();
    tx.commit().unwrap();
    assert!(db.wal_synced().is_some());
    db.kill();
    let db = Minigraf::open(&path).unwrap();
    let e = Value::Ref(uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b":e"));
    assert_eq!(
        rows(db.execute(ALL).unwrap()),
        vec![
            vec![e.clone(), Value::Keyword(":b".into()), Value::Integer(1)],
            vec![e.clone(), Value::Keyword(":b".into()), Value::Integer(2)],
            vec![
                e,
                Value::Keyword(":link".into()),
                Value::Ref(uuid::Uuid::from_u128(7))
            ],
        ]
    );
    db.verify().unwrap();
}

#[test]
fn update_legacy_windows() {
    for retract in [false, true] {
        let db = Minigraf::in_memory().unwrap();
        let entity = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b":e");
        db.inner
            .fact_storage
            .load_facts([
                Fact::with_valid_time(entity, ":a".into(), Value::Integer(1), 1, 1, 0, 100),
                Fact::with_valid_time(entity, ":a".into(), Value::Integer(1), 1, 1, 200, 300),
            ])
            .unwrap();
        db.inner.fact_storage.restore_tx_counter().unwrap();
        let mut tx = db.begin_write().unwrap();
        let op = if retract { ":retract" } else { ":assert" };
        tx.execute(&format!("(update [:where [?e :a ?v] :any-valid-time {op} [[?e :a ?v]] :valid-from \"2020-01-01\" :max-work 100 :max-writes 1])")).unwrap();
        tx.commit().unwrap();
        let expected = if retract {
            vec![]
        } else {
            vec![vec![
                Value::Ref(entity),
                Value::Keyword(":a".into()),
                Value::Integer(1),
            ]]
        };
        assert_eq!(rows(db.execute(ALL).unwrap()), expected);
    }
}

#[test]
fn update_releases_statement_snapshot_before_staging() {
    let db = Minigraf::in_memory().unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:e :a 1]])").unwrap();
    let mut input = String::from("(transact [");
    for i in 0..1000 {
        input.push_str(&format!("[:other{i} :unrelated {i}]"));
    }
    input.push_str("])");
    tx.execute(&input).unwrap();
    crate::incoming::enumeration();
    tx.execute("(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work 100 :max-writes 1])")
        .unwrap();
    assert!(
        crate::incoming::enumeration().0 < 1000,
        "staging must not clone the retained snapshot's facts"
    );
    assert_eq!(
        rows(tx.execute("(query [:find ?v :where [:e :b ?v]])").unwrap()),
        vec![vec![Value::Integer(1)]]
    );
    tx.rollback();
}
