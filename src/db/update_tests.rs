use super::*;
use crate::storage::fault::{self, Fault};

mod cascade;

const ALL: &str = "(query [:find ?e ?a ?v :where [?e ?a ?v] :any-valid-time])";
const UPDATE: &str = "(update [:where [?e :a ?v] :retract [[?e :a ?v]] :assert [[?e :b ?v] [?e :link #uuid \"00000000-0000-0000-0000-000000000007\"]] :max-work 1000 :max-writes 5])";

#[test]
fn update_staged_catch_up_is_lazy_and_uncharged() {
    let db = Minigraf::in_memory().unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:a :unrelated 1] [:b :unrelated 2] [:c :unrelated 3]])")
        .unwrap();
    let command =
        "(update [:where [?e :missing ?v] :assert [[?e :out ?v]] :max-work 0 :max-writes 0])";
    work_events();
    tx.execute(command).unwrap();
    let events = work_events();
    assert_eq!(assert_work(&events), 0);
    assert_eq!(events.get("examined_staged_catch_up"), Some(&3));
    tx.execute(command).unwrap();
    let events = work_events();
    assert_eq!(assert_work(&events), 0);
    assert_eq!(events.get("examined_staged_catch_up"), None);
    tx.execute("(transact [[:d :unrelated 4]])").unwrap();
    work_events();
    tx.execute(command).unwrap();
    let events = work_events();
    assert_eq!(assert_work(&events), 0);
    assert_eq!(events.get("examined_staged_catch_up"), Some(&1));
    assert_eq!(
        rows(
            tx.execute("(query [:find ?v :where [?e :unrelated ?v]])")
                .unwrap()
        ),
        vec![
            vec![Value::Integer(1)],
            vec![Value::Integer(2)],
            vec![Value::Integer(3)],
            vec![Value::Integer(4)]
        ]
    );
    tx.commit().unwrap();
}

#[test]
fn update_unrelated_staged_catch_up_does_not_consume_work() {
    use std::fmt::Write;

    let mut unrelated = String::from("(transact [");
    for i in 0..100_000 {
        write!(unrelated, "[:u{i} :other {i}]").unwrap();
    }
    unrelated.push_str("])");
    let mut baseline = None;
    for source in ["staged", "absent", "committed"] {
        let dir = tempfile::tempdir_in(".").unwrap();
        let db = Minigraf::open_with_options(
            dir.path().join("catch-up.graph"),
            OpenOptions::new().transaction_chunk_facts(1_000_000),
        )
        .unwrap();
        if source == "committed" {
            db.execute(&unrelated).unwrap();
            db.checkpoint().unwrap();
        }
        let mut tx = db.begin_write().unwrap();
        if source == "staged" {
            tx.execute(&unrelated).unwrap();
        }
        tx.execute("(transact [[:t :a 1]])").unwrap();
        work_events();
        tx.execute(
            "(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work 1000 :max-writes 5])",
        )
        .unwrap();
        let events = work_events();
        let work = assert_work(&events);
        assert_eq!(work, *baseline.get_or_insert(work), "{source}");
        let caught_up = if source == "staged" { 100_001 } else { 1 };
        assert_eq!(events.get("examined_staged_catch_up"), Some(&caught_up));
        assert_eq!(
            rows(
                tx.execute("(query [:find ?e ?v :where [?e :b ?v]])")
                    .unwrap()
            ),
            vec![vec![
                Value::Ref(uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b":t")),
                Value::Integer(1),
            ]]
        );
        tx.rollback();
    }
}

#[test]
fn update_work_budget_paths() {
    for source in ["committed", "pending", "wal", "staged", "working"] {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("work.graph");
        let options = OpenOptions::new().wal_checkpoint_threshold(usize::MAX);
        let mut db = Minigraf::open_with_options(&path, options.clone()).unwrap();
        if !matches!(source, "staged" | "working") {
            db.execute("(transact [[:e :a 1] [:e :a 2]])").unwrap();
        }
        if source == "committed" {
            db.checkpoint().unwrap();
        } else if source == "wal" {
            db.kill();
            db = Minigraf::open_with_options(&path, options).unwrap();
        }
        let chunk = if source == "working" { 1 } else { 100 };
        let mut tx = db
            .begin_write_with(TxOptions::new().chunk_facts(chunk))
            .unwrap();
        if matches!(source, "staged" | "working") {
            tx.execute("(transact [[:e :a 1] [:e :a 2]])").unwrap();
        }
        let before = rows(tx.execute(ALL).unwrap());
        work_events();
        let result = tx.execute(
            "(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work 0 :max-writes 10])",
        );
        assert_eq!(assert_work(&work_events()), 0);
        assert!(result.is_err(), "zero work must stop {source} discovery");
        assert_eq!(result.unwrap_err().code(), "QRY-016");
        assert_eq!(rows(tx.execute(ALL).unwrap()), before);
        work_events();
        tx.execute(
            "(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work 1000 :max-writes 2])",
        )
        .unwrap();
        let events = work_events();
        assert_work(&events);
        assert_eq!(events.get("examined_template"), Some(&2));
        assert_temporaries(&events);
        assert_eq!(
            rows(tx.execute("(query [:find ?v :where [?e :b ?v]])").unwrap()),
            vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
        );
        tx.execute("(transact [[:later :ok true]])").unwrap();
        tx.commit().unwrap();
    }
}

#[test]
fn update_history_run_bounded() {
    let db = Minigraf::in_memory().unwrap();
    for _ in 0..40 {
        db.execute("(transact [[:e :a 1]])").unwrap();
        db.execute("(retract [[:e :a 1]])").unwrap();
    }
    let mut tx = db.begin_write().unwrap();
    work_events();
    let result = tx
        .execute("(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work 7 :max-writes 10000])");
    let events = work_events();
    assert_eq!(assert_work(&events), 7);
    assert!(events.get("temporary_history").copied().unwrap_or(0) > 0);
    assert!(events.get("temporary_history").copied().unwrap_or(0) <= 7);
    assert!(
        result.is_err(),
        "empty live result must still pay for history"
    );
    assert_eq!(result.unwrap_err().code(), "QRY-016");
    assert_eq!(rows(tx.execute(ALL).unwrap()), Vec::<Vec<Value>>::new());
    tx.execute("(transact [[:later :ok true]])").unwrap();
    tx.commit().unwrap();
}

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
fn update_staging_keeps_cached_prefix() {
    let db = Minigraf::in_memory().unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:e :a 1]])").unwrap();
    let mut input = String::from("(transact [");
    for i in 0..1000 {
        input.push_str(&format!("[:other{i} :unrelated {i}]"));
    }
    input.push_str("])");
    tx.execute(&input).unwrap();
    tx.execute("(query [:find ?v :where [:e :a ?v]])").unwrap();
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

fn work_events() -> std::collections::BTreeMap<&'static str, u64> {
    crate::query::engine::take_path_events()
}

fn assert_work(events: &std::collections::BTreeMap<&str, u64>) -> u64 {
    let charged = events.get("work_charged").copied().unwrap_or(0);
    let examined: u64 = events
        .iter()
        .filter(|(k, _)| k.starts_with("examined_") && **k != "examined_staged_catch_up")
        .map(|(_, n)| n)
        .sum();
    assert_eq!(
        charged, examined,
        "every discovery examination and attempt needs a charge"
    );
    charged
}

#[test]
fn update_limit_boundaries() {
    let db = Minigraf::in_memory().unwrap();
    db.execute("(transact [[:e :a 1] [:e :a 2]])").unwrap();
    let statement = |cap| {
        format!("(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work {cap} :max-writes 2])")
    };
    let mut tx = db.begin_write().unwrap();
    work_events();
    tx.execute(&statement(i64::MAX)).unwrap();
    let events = work_events();
    let b = assert_work(&events);
    assert_eq!(events.get("examined_template"), Some(&2));
    tx.rollback();
    for cap in [b, b - 1, 0] {
        let mut tx = db.begin_write().unwrap();
        work_events();
        let result = tx.execute(&statement(cap as i64));
        let events = work_events();
        assert_eq!(assert_work(&events), cap);
        if cap == b {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().code(), "QRY-016");
            assert_eq!(
                rows(tx.execute("(query [:find ?v :where [?e :b ?v]])").unwrap()),
                Vec::<Vec<Value>>::new()
            );
        }
        tx.rollback();
    }
    let mut tx = db.begin_write().unwrap();
    tx.execute_with(
        "(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work $cap :max-writes $cap])",
        &[("cap", crate::BindValue::Val(Value::Integer(i64::MAX)))],
    )
    .unwrap();
    tx.rollback();
    let mut tx = db.begin_write().unwrap();
    tx.execute("(update [:where [?e :absent ?v] :assert [[?e :b ?v]] :max-work 0 :max-writes 0])")
        .unwrap();
    tx.execute(
        "(update [:where [?e :a ?v] [(< ?v 0)] :assert [[?e :b ?v]] :max-work 1000 :max-writes 0])",
    )
    .unwrap();
    assert_eq!(
        tx.execute(
            "(update [:where [?e :a ?v] [(< ?v 0)] :assert [[?e :b ?v]] :max-work 0 :max-writes 0])"
        )
        .unwrap_err()
        .code(),
        "QRY-016"
    );
    tx.rollback();
}

#[test]
fn update_rejected_candidates_and_template_attempts() {
    let db = Minigraf::in_memory().unwrap();
    let facts: String = (0..64).map(|i| format!("[:e :a {i}] ")).collect();
    db.execute(&format!("(transact [{facts} [:e :b -1]])"))
        .unwrap();
    db.execute("(rule [(r ?e ?v) [?e :a ?v]])").unwrap();
    let _order = crate::query::datalog::optimizer::set_reorder(false);
    for (clauses, event, minimum, templates) in [
        ("(r :e -1)", "examined_derived", 64, "[:target :out true]"),
        (
            "(r ?e ?v) [?e :b ?v]",
            "examined_probe",
            64,
            "[:target :out true]",
        ),
        (
            "[?e :a ?v]",
            "examined_template",
            128,
            "[:target :out true] [:target :out true]",
        ),
    ] {
        let statement = |cap| {
            format!(
                "(update [:where {clauses} :assert [{templates}] :max-work {cap} :max-writes 1])"
            )
        };
        let mut tx = db.begin_write().unwrap();
        work_events();
        tx.execute(&statement(1_000_000)).unwrap();
        let events = work_events();
        let b = assert_work(&events);
        assert!(
            events.get(event).copied().unwrap_or(0) >= minimum,
            "fixture must exercise {event}"
        );
        match event {
            "examined_derived" => {
                assert_eq!(events.get("rejected_derived"), Some(&64));
                assert_eq!(events.get("examined_recursive_insert"), Some(&64));
            }
            "examined_probe" => {
                assert_eq!(events.get("rejected_probe"), Some(&64));
                assert_eq!(events.get("cached_probe_hit"), Some(&63));
            }
            "examined_template" => assert_eq!(events.get("duplicate_template"), Some(&127)),
            _ => unreachable!(),
        }
        tx.rollback();
        let mut tx = db.begin_write().unwrap();
        work_events();
        let result = tx.execute(&statement(b - 1));
        let events = work_events();
        assert_eq!(result.unwrap_err().code(), "QRY-016");
        assert_eq!(assert_work(&events), b - 1);
        assert_eq!(
            rows(
                tx.execute("(query [:find ?v :where [:target :out ?v]])")
                    .unwrap()
            ),
            Vec::<Vec<Value>>::new()
        );
        tx.rollback();
    }
}

#[test]
fn ordinary_queries_do_not_touch_work_counter() {
    let db = Minigraf::in_memory().unwrap();
    db.execute("(transact [[:e :a 1] [:e :a 2]])").unwrap();
    db.execute("(rule [(r ?e ?v) [?e :a ?v]])").unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:f :a 3]])").unwrap();
    work_events();
    assert_eq!(
        rows(
            tx.execute("(query [:find ?v :where (r ?e ?v) (not [?e :blocked true])])")
                .unwrap()
        ),
        vec![
            vec![Value::Integer(1)],
            vec![Value::Integer(2)],
            vec![Value::Integer(3)]
        ]
    );
    let events = work_events();
    assert_eq!(events.get("work_charged"), None);
    assert_eq!(events.get("work_touched"), None);
    tx.rollback();
}

#[test]
fn update_setup_probes_are_bounded() {
    let dir = tempfile::tempdir_in(".").unwrap();
    let db = Minigraf::open(dir.path().join("setup.graph")).unwrap();
    let long = "long".repeat(32);
    db.execute(&format!("(transact [[:e :a \"{long}\"]])"))
        .unwrap();
    let mut snapshot = db.snapshot().unwrap();
    snapshot
        .set_work(Some(Arc::new(crate::query::work::Work::new(0))))
        .unwrap();
    assert!(snapshot.pending_attribute_count(":a", None, 1).is_err());
    db.checkpoint().unwrap();
    let mut snapshot = db.snapshot().unwrap();
    snapshot
        .set_work(Some(Arc::new(crate::query::work::Work::new(0))))
        .unwrap();
    let keys = snapshot.committed.as_ref().unwrap().key_source().unwrap();
    assert!(
        keys.any_key(crate::storage::keys::Index::Eavt, &[])
            .is_err()
    );
    let mut snapshot = db.snapshot().unwrap();
    snapshot
        .set_work(Some(Arc::new(crate::query::work::Work::new(0))))
        .unwrap();
    let keys = snapshot.committed.as_ref().unwrap().key_source().unwrap();
    assert!(keys.long_value_ref(&long).is_err());
}

fn assert_temporaries(events: &std::collections::BTreeMap<&str, u64>) {
    let charged = events.get("work_charged").copied().unwrap_or(0);
    for (kind, &peak) in events {
        if kind.starts_with("temporary_") {
            assert!(peak <= charged, "{kind}: {peak} entries, {charged} charged");
        }
    }
}

#[test]
fn update_committed_history_and_live_group_bounded() {
    for windows in [false, true] {
        let dir = tempfile::tempdir_in(".").unwrap();
        let db = Minigraf::open(dir.path().join("history.graph")).unwrap();
        if windows {
            let entity = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b":e");
            let mut facts: Vec<_> = (0..80)
                .map(|i| {
                    Fact::with_valid_time(entity, ":a".into(), Value::Integer(1), 1, 1, i, i + 1)
                })
                .collect();
            let mut retract = Fact::retract(entity, ":a".into(), Value::Integer(1), 1);
            retract.tx_count = 1;
            facts.push(retract);
            db.inner.fact_storage.load_facts(facts).unwrap();
            db.inner.fact_storage.restore_tx_counter().unwrap();
            let mut ctx = db.inner.lock_write().unwrap();
            if let WriteContext::File { pfs, .. } = &mut ctx.ctx {
                pfs.mark_dirty();
            }
        } else {
            for _ in 0..40 {
                db.execute("(transact [[:e :a 1]])").unwrap();
                db.execute("(retract [[:e :a 1]])").unwrap();
            }
        }
        db.checkpoint().unwrap();
        let mut tx = db.begin_write().unwrap();
        assert_eq!(rows(tx.execute(ALL).unwrap()), Vec::<Vec<Value>>::new());
        work_events();
        let result = tx.execute("(update [:where [?e :a ?v] :any-valid-time :assert [[?e :out ?v]] :max-work 7 :max-writes 1000])");
        let events = work_events();
        assert_eq!(result.unwrap_err().code(), "QRY-016");
        assert_eq!(assert_work(&events), 7);
        assert_eq!(events.get("examined_committed"), Some(&7));
        if windows {
            assert_eq!(events.get("temporary_live_group"), Some(&6));
        }
        assert_temporaries(&events);
        assert_eq!(rows(tx.execute(ALL).unwrap()), Vec::<Vec<Value>>::new());
        tx.execute("(transact [[:later :ok true]])").unwrap();
        tx.commit().unwrap();
    }
}

#[test]
fn update_value_probe_setup_bounded() {
    let dir = tempfile::tempdir_in(".").unwrap();
    let db = Minigraf::open(dir.path().join("probes.graph")).unwrap();
    let named = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b":named");
    db.execute(&format!(
        "(transact [[:needle :target #uuid \"{named}\"] [:e :a :named] [:old :a 0]])"
    ))
    .unwrap();
    db.checkpoint().unwrap();
    db.execute("(transact [[:old :a 1] [:pending :a 2]])")
        .unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:staged :a 3]])").unwrap();
    let _order = crate::query::datalog::optimizer::set_reorder(false);
    work_events();
    tx.execute("(update [:where [:needle :target ?v] [?e :a ?v] :assert [[?e :out true]] :max-work 10000 :max-writes 3])").unwrap();
    let events = work_events();
    let b = assert_work(&events);
    assert_temporaries(&events);
    assert_eq!(events.get("keyword_probe"), Some(&1));
    assert_eq!(events.get("temporary_value_map"), Some(&3));
    assert_eq!(events.get("temporary_shadow"), Some(&1));
    assert_eq!(
        rows(
            tx.execute("(query [:find ?v :where [?e :out ?v]])")
                .unwrap()
        ),
        vec![vec![Value::Boolean(true)]]
    );
    tx.rollback();
    for cap in 0..b {
        let mut tx = db.begin_write().unwrap();
        tx.execute("(transact [[:staged :a 3]])").unwrap();
        work_events();
        let result = tx.execute(&format!("(update [:where [:needle :target ?v] [?e :a ?v] :assert [[?e :out true]] :max-work {cap} :max-writes 3])"));
        let events = work_events();
        assert_eq!(result.unwrap_err().code(), "QRY-016");
        assert_eq!(assert_work(&events), cap);
        assert_temporaries(&events);
        assert_eq!(
            rows(
                tx.execute("(query [:find ?v :where [?e :out ?v]])")
                    .unwrap()
            ),
            Vec::<Vec<Value>>::new()
        );
        tx.rollback();
    }
}

#[test]
fn update_stored_relation_candidates() {
    let db = Minigraf::in_memory().unwrap();
    db.execute("(transact [[:e :r 1] [:e :a 2]])").unwrap();
    db.execute("(rule [(r ?e ?v) [?e :a ?v]])").unwrap();
    let mut tx = db.begin_write().unwrap();
    work_events();
    tx.execute(
        "(update [:where (r ?e ?v) :assert [[:target :out ?v]] :max-work 1000 :max-writes 2])",
    )
    .unwrap();
    let events = work_events();
    assert_work(&events);
    assert_eq!(events.get("examined_stored_relation_insert"), Some(&1));
    assert_eq!(
        rows(
            tx.execute("(query [:find ?v :where [:target :out ?v]])")
                .unwrap()
        ),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    tx.rollback();
}
