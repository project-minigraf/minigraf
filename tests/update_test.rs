#![cfg(not(target_arch = "wasm32"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use minigraf::{BindValue, Minigraf, QueryResult, Value};

const UPDATE: &str = "(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work 10 :max-writes 2])";

#[test]
fn update_entry_points() {
    let db = Minigraf::in_memory().unwrap();
    assert_eq!(db.execute(UPDATE).unwrap_err().code(), "API-028");
    assert_eq!(db.prepare(UPDATE).err().unwrap().code(), "API-028");
    assert_eq!(db.query(UPDATE).err().unwrap().code(), "API-012");
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:e :a 1]])").unwrap();
    assert!(matches!(tx.execute(UPDATE).unwrap(), QueryResult::Ok));
    match tx
        .execute("(query [:find ?a ?v :where [:e ?a ?v] :order-by [?a]])")
        .unwrap()
    {
        QueryResult::QueryResults { results, .. } => assert_eq!(
            results,
            vec![
                vec![Value::Keyword(":a".into()), Value::Integer(1)],
                vec![Value::Keyword(":b".into()), Value::Integer(1)]
            ]
        ),
        _ => panic!("expected rows"),
    }
    tx.execute("(transact [[:e :a 2]])").unwrap();
    tx.rollback();
    let mut tx = db.begin_write_owned().unwrap();
    std::thread::spawn(move || {
        assert!(matches!(tx.execute(UPDATE).unwrap(), QueryResult::Ok));
        tx.execute("(transact [[:e :a 3]])").unwrap();
        tx.commit().unwrap();
    })
    .join()
    .unwrap();
}

#[test]
fn update_read_only_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("readonly.graph");
    drop(Minigraf::open(&path).unwrap());
    let db =
        Minigraf::open_with_options(&path, minigraf::OpenOptions::new().read_only(true)).unwrap();
    assert_eq!(db.execute(UPDATE).unwrap_err().code(), "API-014");
}

#[test]
fn update_repl_rejects() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new(env!("CARGO_BIN_EXE_minigraf"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{UPDATE}").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let text =
        String::from_utf8(output.stdout).unwrap() + &String::from_utf8(output.stderr).unwrap();
    assert!(text.contains("API-028"));
}

fn rows(result: QueryResult) -> Vec<Vec<Value>> {
    match result {
        QueryResult::QueryResults { results, .. } => results,
        _ => panic!("expected query results"),
    }
}

#[test]
fn update_typed_bindings() {
    let db = Minigraf::in_memory().unwrap();
    let entity = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b":e");
    let bindings = [
        ("e", BindValue::Entity(entity)),
        ("n", BindValue::Val(Value::Integer(2))),
        ("work", BindValue::Val(Value::Integer(100))),
    ];
    let query = "(query [:find ?v :where [$e :b ?v]])";
    let update = "(update [:where [$e :a ?v] :assert [[$e :b ?v]] :max-work $work :max-writes $n])";
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:e :a 1]])").unwrap();
    assert!(matches!(
        tx.execute_with(update, &bindings).unwrap(),
        QueryResult::Ok
    ));
    assert_eq!(
        rows(tx.execute_with(query, &bindings).unwrap()),
        vec![vec![Value::Integer(1)]]
    );
    for command in [
        "(transact [[:e :c 1]])",
        "(retract [[:e :a 1]])",
        "(rule [(r ?e ?v) [?e :a ?v]])",
    ] {
        assert_eq!(tx.execute_with(command, &[]).unwrap_err().code(), "API-029");
    }
    assert_eq!(tx.execute_with(update, &[]).unwrap_err().code(), "API-022");
    tx.commit().unwrap();
    let mut tx = db.begin_write_owned().unwrap();
    std::thread::spawn(move || {
        tx.execute_with(update, &bindings).unwrap();
        assert_eq!(
            rows(tx.execute_with(query, &bindings).unwrap()),
            vec![vec![Value::Integer(1)]]
        );
        assert_eq!(
            tx.execute_with("(transact [[:e :c 1]])", &[])
                .unwrap_err()
                .code(),
            "API-029"
        );
        tx.commit().unwrap();
    })
    .join()
    .unwrap();
}

#[test]
fn update_statement_snapshot() {
    let db = Minigraf::in_memory().unwrap();
    db.execute("(transact [[:e :a 1] [:gone :a 4]])").unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:e :a 2]])").unwrap();
    tx.execute("(retract [[:gone :a 4]])").unwrap();
    tx.execute("(update [:where [?e :a ?v] [(+ ?v 1) ?next] :retract [[?e :a ?v]] :assert [[?e :a ?next]] :max-work 1000 :max-writes 4])").unwrap_err();
    // The overlap at 2 rejects the entire statement.
    assert_eq!(
        rows(
            tx.execute("(query [:find ?v :where [?e :a ?v] :order-by [?v]])")
                .unwrap()
        ),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    tx.execute("(update [:where [?e :a ?v] [(+ ?v 10) ?next] :retract [[?e :a ?v]] :assert [[?e :a ?next]] :max-work 1000 :max-writes 4])").unwrap();
    assert_eq!(
        rows(
            tx.execute("(query [:find ?v :where [?e :a ?v] :order-by [?v]])")
                .unwrap()
        ),
        vec![vec![Value::Integer(11)], vec![Value::Integer(12)]]
    );
    tx.commit().unwrap();
}

#[test]
fn update_duplicates_and_conflicts() {
    let db = Minigraf::in_memory().unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:e :a 1] [:e :a 2]])").unwrap();
    tx.execute(
        "(update [:where [?e :a ?v] :assert [[?e :b 1] [?e :b 1]] :max-work 1000 :max-writes 1])",
    )
    .unwrap();
    for templates in [
        ":assert [[?e :b 2]] :retract [[?e :b 2]]",
        ":retract [[?e :b 2]] :assert [[?e :b 2]]",
    ] {
        let error = tx
            .execute(&format!(
                "(update [:where [?e :a ?v] {templates} :max-work 1000 :max-writes 10])"
            ))
            .unwrap_err();
        assert_eq!(error.code(), "QRY-018");
    }
    assert_eq!(
        rows(tx.execute("(query [:find ?v :where [:e :b ?v]])").unwrap()),
        vec![vec![Value::Integer(1)]]
    );
    tx.execute("(update [:where [?e :b ?v] :retract [[?e :b ?v]] :max-work 1000 :max-writes 1])")
        .unwrap();
    tx.execute("(transact [[:e :b 1]])").unwrap();
    tx.commit().unwrap();
    assert_eq!(
        rows(db.execute("(query [:find ?v :where [:e :b ?v]])").unwrap()),
        vec![vec![Value::Integer(1)]]
    );
}

#[test]
fn update_conflict_precedes_write_budget_in_either_binding_order() {
    for (first, second) in [(":a", ":b"), (":b", ":a")] {
        let db = Minigraf::in_memory().unwrap();
        let mut tx = db.begin_write().unwrap();
        tx.execute(&format!("(transact [[{first} :a 1] [{second} :a 2]])"))
            .unwrap();
        let query = "(query [:find ?e ?a ?v :where [?e ?a ?v] :order-by [?e ?a ?v]])";
        let before = rows(tx.execute(query).unwrap());
        assert_eq!(before.len(), 2);
        for cap in [2, 1, 0] {
            let error = tx
                .execute(&format!(
                    "(update [:where [?e :a ?v] [(+ ?v 1) ?next]
                              :assert [[:out :b ?v]] :retract [[:out :b ?next]]
                              :max-work 1000 :max-writes {cap}])"
                ))
                .unwrap_err();
            assert_eq!(error.code(), "QRY-018");
            assert_eq!(rows(tx.execute(query).unwrap()), before);
        }
        tx.execute("(transact [[:out :b 4]])").unwrap();
        tx.commit().unwrap();
        assert_eq!(
            rows(
                db.execute("(query [:find ?v :where [:out :b ?v]])")
                    .unwrap()
            ),
            vec![vec![Value::Integer(4)]]
        );
    }
}

#[test]
fn update_template_validation() {
    let db = Minigraf::in_memory().unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:e :a 1] [:e :a :keyword] [:e :a #{1 2}] [:e :a -0.0]])")
        .unwrap();
    for template in ["[?v :b 1]", "[?e ?v 1]", "[?e :db/valid-from 1]"] {
        let error = tx
            .execute(&format!(
                "(update [:where [?e :a ?v] :assert [{template}] :max-work 1000 :max-writes 100])"
            ))
            .unwrap_err();
        assert_eq!(error.code(), "QRY-020");
    }
    assert_eq!(tx.execute("(update [:where [?e :missing ?v] :assert [[?e :b ?unbound]] :max-work 1000 :max-writes 100])").unwrap_err().code(), "PRS-129");
    tx.execute(
        "(update [:where [?e ?a ?v] :assert [[?e :copy ?v]] :max-work 1000 :max-writes 100])",
    )
    .unwrap();
    let values = rows(
        tx.execute("(query [:find ?v :where [:e :copy ?v]])")
            .unwrap(),
    );
    assert_eq!(values.len(), 4);
    assert!(values.contains(&vec![Value::Integer(1)]));
    assert!(values.contains(&vec![Value::Keyword(":keyword".into())]));
    assert!(values.contains(&vec![Value::Set(
        minigraf::ValueSet::new([Value::Integer(1), Value::Integer(2)]).unwrap()
    )]));
    assert!(
        values.iter().any(
            |r| matches!(r.first(), Some(Value::Float(f)) if f.to_bits() == (-0.0f64).to_bits())
        )
    );
    tx.rollback();
}

#[test]
fn update_template_attribute_from_keyword_value() {
    let db = Minigraf::in_memory().unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:e :destination :copied]])")
        .unwrap();
    tx.execute(
        "(update [:where [?e :destination ?attribute]
                  :assert [[?e ?attribute 7]] :max-work 100 :max-writes 1])",
    )
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        rows(
            db.execute("(query [:find ?a ?v :where [:e ?a ?v] :order-by [?a ?v]])")
                .unwrap()
        ),
        vec![
            vec![Value::Keyword(":copied".into()), Value::Integer(7)],
            vec![
                Value::Keyword(":destination".into()),
                Value::Keyword(":copied".into())
            ]
        ]
    );
}

#[test]
fn update_write_budget() {
    let db = Minigraf::in_memory().unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:e :a 1] [:e :a 2]])").unwrap();
    for cap in [0, 1] {
        assert_eq!(tx.execute(&format!("(update [:where [?e :a ?v] :retract [[?e :absent ?v]] :max-work 1000 :max-writes {cap}])")).unwrap_err().code(), "QRY-017");
    }
    tx.execute("(update [:where [?e :a ?v] :retract [[?e :absent ?v]] :max-work 9223372036854775807 :max-writes 2])").unwrap();
    tx.commit().unwrap();
}

#[test]
fn update_empty_match() {
    let db = Minigraf::in_memory().unwrap();
    let before = db.current_tx_count();
    let mut tx = db.begin_write().unwrap();
    tx.execute("(update [:where [?e :absent ?v] :assert [[?e :b ?v]] :max-work 0 :max-writes 0])")
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(db.current_tx_count(), before);
}

#[test]
fn update_rejects_udfs() {
    let db = Minigraf::in_memory().unwrap();
    db.register_predicate("callback?", |_| panic!("update called a UDF"))
        .unwrap();
    db.execute("(rule [(r ?e ?v) [?e :a ?v] [(callback? ?v)]])")
        .unwrap();
    db.execute("(rule [(s ?e ?v) (r ?e ?v)])").unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:e :a 1]])").unwrap();
    for clauses in [
        "[?e :a ?v] [(callback? ?v)]",
        "(s ?e ?v)",
        "[?e :a ?v] (not [(callback? ?v)])",
    ] {
        assert_eq!(
            tx.execute(&format!(
                "(update [:where {clauses} :assert [[?e :b ?v]] :max-work 0 :max-writes 0])"
            ))
            .unwrap_err()
            .code(),
            "QRY-019"
        );
    }
    tx.execute(UPDATE).unwrap();
    tx.rollback();
}

#[test]
fn update_memory_budget() {
    for value in [
        format!("\"{}\"", "x".repeat(20_000)),
        format!("#{{\"{}\" 1}}", "x".repeat(20_000)),
    ] {
        let db = Minigraf::in_memory_with_options(
            minigraf::OpenOptions::new().query_memory_limit(10_000),
        )
        .unwrap();
        let mut tx = db.begin_write().unwrap();
        tx.execute("(transact [[:e :a 1]])").unwrap();
        assert_eq!(tx.execute(&format!("(update [:where [?e :a ?v] :assert [[?e :b {value}]] :max-work 1000 :max-writes 100])")).unwrap_err().code(), "QRY-012");
        assert_eq!(
            rows(tx.execute("(query [:find ?v :where [?e :b ?v]])").unwrap()),
            Vec::<Vec<Value>>::new()
        );
        tx.execute(UPDATE).unwrap();
        tx.commit().unwrap();
    }
}

#[test]
fn update_rejects_nested_udfs_before_empty_discovery() {
    let db = Minigraf::in_memory().unwrap();
    db.register_predicate("callback?", |_| panic!("update called a nested UDF"))
        .unwrap();
    db.execute("(rule [(nested ?e ?v) [?e :a ?v] [(= (callback? ?v) true)]])")
        .unwrap();
    let mut tx = db.begin_write().unwrap();
    for clauses in ["[?e :a ?v] [(= (callback? ?v) true)]", "(nested ?e ?v)"] {
        assert_eq!(
            tx.execute(&format!(
                "(update [:where {clauses} :assert [[?e :b ?v]] :max-work 0 :max-writes 0])"
            ))
            .unwrap_err()
            .code(),
            "QRY-019"
        );
    }
    tx.rollback();
}

#[test]
fn update_query_parity() {
    let db = Minigraf::in_memory().unwrap();
    db.execute("(rule [(r ?e ?v) [?e :a ?v]])").unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:e :a 1] [:e :a 2] [:f :a 3] [:f :blocked true]])")
        .unwrap();
    let cases = [
        "[?e :a ?v] [(> ?v $n)]",
        "[?e :a ?v] (not [?e :blocked true])",
        "[?e :a ?v] (not-join [?e] [?e :blocked true])",
        "(or [?e :a 1] [?e :a 3]) [?e :a ?v]",
        "[?e :a ?v] (or-join [?e] [?e :a 1] [?e :blocked true])",
        "(r ?e ?v)",
        "[?e :a ?x] [(collect-set ?e :a) ?v]",
    ];
    for (i, clauses) in cases.iter().enumerate() {
        let bindings = [("n", BindValue::Val(Value::Integer(1)))];
        let mut expected = rows(
            tx.execute_with(
                &format!("(query [:find ?e ?v :where {clauses}])"),
                &bindings,
            )
            .unwrap(),
        );
        expected.sort();
        expected.dedup();
        tx.execute_with(&format!("(update [:where {clauses} :assert [[?e :copy{i} ?v]] :max-work 10000 :max-writes 100])"), &bindings).unwrap();
        let mut actual = rows(
            tx.execute(&format!("(query [:find ?e ?v :where [?e :copy{i} ?v]])"))
                .unwrap(),
        );
        actual.sort();
        assert_eq!(actual, expected);
    }
    tx.rollback();
}

#[test]
fn update_valid_time() {
    let db = Minigraf::in_memory().unwrap();
    db.execute("(transact {:valid-from \"2020-01-01\" :valid-to \"2022-01-01\"} [[:e :a 1]])")
        .unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute(UPDATE).unwrap();
    assert_eq!(
        rows(
            tx.execute("(query [:find ?v :where [:e :b ?v] :any-valid-time])")
                .unwrap()
        ),
        Vec::<Vec<Value>>::new()
    );
    tx.execute_with("(update [:where [?e :a ?v] :valid-at $at :assert [[?e :b ?v]] :valid-from $from :valid-to $to :max-work 100 :max-writes 1])", &[
        ("at", BindValue::Timestamp(1_609_459_200_000)),
        ("from", BindValue::Timestamp(1_704_067_200_000)),
        ("to", BindValue::Timestamp(1_735_689_600_000)),
    ]).unwrap();
    assert_eq!(
        rows(
            tx.execute("(query [:find ?v :where [:e :b ?v] :valid-at \"2024-06-01\"])")
                .unwrap()
        ),
        vec![vec![Value::Integer(1)]]
    );
    assert_eq!(
        rows(
            tx.execute("(query [:find ?v :where [:e :b ?v] :valid-at \"2025-01-01\"])")
                .unwrap()
        ),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(tx.execute("(update [:where [?e :a ?v] :any-valid-time :assert [[?e :b ?v]] :valid-from \"2024-01-01\" :valid-to \"2024-01-01\" :max-work 100 :max-writes 1])").unwrap_err().code(), "API-019");
    tx.commit().unwrap();
    assert_eq!(
        rows(
            db.execute("(query [:find ?v :where [:e :b ?v] :valid-at \"2024-06-01\"])")
                .unwrap()
        ),
        vec![vec![Value::Integer(1)]]
    );
}

#[test]
fn update_retract_history() {
    let db = Minigraf::in_memory().unwrap();
    db.execute("(transact {:valid-from \"2020-01-01\" :valid-to \"2022-01-01\"} [[:e :a 1]])")
        .unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("(update [:where [?e :a ?v] :any-valid-time :retract [[?e :a ?v]] :max-work 100 :max-writes 1])").unwrap();
    tx.commit().unwrap();
    assert_eq!(
        rows(
            db.execute("(query [:find ?v :where [:e :a ?v] :any-valid-time])")
                .unwrap()
        ),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        rows(
            db.execute("(query [:find ?v :where [:e :a ?v] :as-of 1 :valid-at \"2021-01-01\"])")
                .unwrap()
        ),
        vec![vec![Value::Integer(1)]]
    );
}

const ALL: &str = "(query [:find ?e ?a ?v :where [?e ?a ?v] :any-valid-time])";

#[test]
fn update_failed_statement_reusable() {
    for chunk in [100, 3, 1] {
        let dir = tempfile::tempdir().unwrap();
        let db = Minigraf::open_with_options(
            dir.path().join("atomic.graph"),
            minigraf::OpenOptions::new().allow_overrides([minigraf::Overridable::QueryMemoryLimit]),
        )
        .unwrap();
        let mut tx = db
            .begin_write_with(minigraf::TxOptions::new().chunk_facts(chunk))
            .unwrap();
        tx.execute("(transact [[:e :a 1] [:e :a 2]])").unwrap();
        let mut before = rows(tx.execute(ALL).unwrap());
        before.sort();
        for (tail, code) in [
            (":assert [[?e :b ?v]] :max-writes 1", "QRY-017"),
            (
                ":assert [[?e :b ?v]] :retract [[?e :b ?v]] :max-writes 100",
                "QRY-018",
            ),
            (":assert [[?v :b ?v]] :max-writes 100", "QRY-020"),
            (
                ":assert [[?e :b ?v]] :valid-to \"2000-01-01\" :max-writes 100",
                "API-019",
            ),
            (":assert [[?e :b ?missing]] :max-writes 100", "PRS-129"),
            (
                ":assert [[?e :b ?v]] :max-writes 100 :query-memory-limit 1",
                "QRY-012",
            ),
        ] {
            assert_eq!(
                tx.execute(&format!(
                    "(update [:where [?e :a ?v] :max-work 100 {tail}])"
                ))
                .unwrap_err()
                .code(),
                code
            );
            let mut after = rows(tx.execute(ALL).unwrap());
            after.sort();
            assert_eq!(after, before);
        }
        tx.execute("(update [:where [?e :a ?v] :assert [[?e :b ?v] [?e :c ?v]] :max-work 100 :max-writes 4])").unwrap();
        tx.commit().unwrap();
        assert_eq!(rows(db.execute(ALL).unwrap()).len(), 6);
        db.verify().unwrap();
    }
}

#[test]
fn update_commit_rollback_reopen() {
    for chunk in [100, 3, 1] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lifecycle.graph");
        let db = Minigraf::open_with_options(
            &path,
            minigraf::OpenOptions::new().wal_checkpoint_threshold(usize::MAX),
        )
        .unwrap();
        db.execute("(transact [[:e :a 1] [:e :a 2]])").unwrap();
        let update = "(update [:where [?e :a ?v] :retract [[?e :a ?v]] :assert [[?e :b ?v]] :max-work 100 :max-writes 4])";
        for commit in [false, true] {
            let mut tx = db
                .begin_write_with(minigraf::TxOptions::new().chunk_facts(chunk))
                .unwrap();
            tx.execute(update).unwrap();
            if commit {
                tx.commit().unwrap();
            } else {
                tx.rollback();
            }
            let attr = if commit { ":b" } else { ":a" };
            assert_eq!(
                rows(
                    db.execute(&format!(
                        "(query [:find ?v :where [:e {attr} ?v] :order-by [?v]])"
                    ))
                    .unwrap()
                ),
                vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
            );
        }
        {
            let mut tx = db
                .begin_write_with(minigraf::TxOptions::new().chunk_facts(chunk))
                .unwrap();
            tx.execute("(update [:where [?e :b ?v] :assert [[?e :dropped ?v]] :max-work 100 :max-writes 2])").unwrap();
        }
        drop(db);
        let db = Minigraf::open(&path).unwrap();
        let e = Value::Ref(uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b":e"));
        let mut actual = rows(db.execute(ALL).unwrap());
        actual.sort();
        assert_eq!(
            actual,
            vec![
                vec![e.clone(), Value::Keyword(":b".into()), Value::Integer(1)],
                vec![e, Value::Keyword(":b".into()), Value::Integer(2)]
            ]
        );
        db.verify().unwrap();
    }
}

#[test]
fn update_bind_errors_and_overrides() {
    let db = Minigraf::in_memory().unwrap();
    let mut tx = db.begin_write().unwrap();
    for section in [":max-work $n :max-writes 1", ":max-work 1 :max-writes $n"] {
        let input = format!("(update [:where [?e :a ?v] :assert [[?e :b ?v]] {section}])");
        for (bindings, code) in [
            (vec![], "API-022"),
            (vec![("n", BindValue::Val(Value::Integer(-1)))], "PRS-115"),
            (vec![("n", BindValue::Timestamp(1))], "API-024"),
        ] {
            assert_eq!(tx.execute_with(&input, &bindings).unwrap_err().code(), code);
        }
        tx.execute_with(&input, &[("n", BindValue::Val(Value::Integer(i64::MAX)))])
            .unwrap();
    }
    for position in ["$n :a ?v", "?e $n ?v"] {
        let input = format!("(query [:find ?v :where [{position}]])");
        assert_eq!(
            tx.execute_with(&input, &[("n", BindValue::Val(Value::Integer(1)))])
                .unwrap_err()
                .code(),
            if position.starts_with('$') {
                "API-024"
            } else {
                "API-023"
            }
        );
    }
    assert_eq!(tx.execute("(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work 1 :max-writes 1 :query-memory-limit 1000])").unwrap_err().code(), "API-025");
    tx.rollback();
}

#[test]
fn update_memory_budget_duplicate_bindings() {
    let db =
        Minigraf::in_memory_with_options(minigraf::OpenOptions::new().query_memory_limit(10_000))
            .unwrap();
    let mut tx = db.begin_write().unwrap();
    let mut input = String::from("(transact [");
    for n in 0..400 {
        input.push_str(&format!("[:e :a {n}]"));
    }
    input.push_str("])");
    tx.execute(&input).unwrap();
    assert_eq!(
        rows(tx.execute("(query [:find ?e :where [?e :a ?v]])").unwrap()).len(),
        400
    );
    assert_eq!(
        tx.execute(
            "(update [:where [?e :a ?v] :assert [[?e :b 1]] :max-work 10000 :max-writes 1])"
        )
        .unwrap_err()
        .code(),
        "QRY-012"
    );
    assert_eq!(
        rows(tx.execute("(query [:find ?v :where [?e :b ?v]])").unwrap()),
        Vec::<Vec<Value>>::new()
    );
    tx.rollback();
}

#[test]
fn update_rejects_aggregate_callback() {
    let db = Minigraf::in_memory().unwrap();
    db.register_aggregate(
        "custom",
        || (),
        |_, _| panic!("aggregate step"),
        |_, _| panic!("aggregate finalizer"),
    )
    .unwrap();
    let mut tx = db.begin_write().unwrap();
    assert_eq!(tx.execute("(update [:where [?e :a ?v] [(custom ?v)] :assert [[?e :b ?v]] :max-work 0 :max-writes 0])").unwrap_err().code(), "QRY-019");
    tx.rollback();
}

#[test]
fn update_template_attribute_slot_and_exact_refs() {
    let db = Minigraf::in_memory().unwrap();
    let target = uuid::Uuid::from_u128(7);
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:e :a #uuid \"00000000-0000-0000-0000-000000000007\"] [:e :a :00000000-0000-0000-0000-000000000007]])").unwrap();
    tx.execute_with(
        "(update [:where [?e :a ?v] :assert [[?e $attr ?v]] :max-work 100 :max-writes 2])",
        &[("attr", BindValue::Val(Value::Keyword(":b".into())))],
    )
    .unwrap();
    let mut actual = rows(tx.execute("(query [:find ?v :where [:e :b ?v]])").unwrap());
    actual.sort();
    let mut expected = vec![
        vec![Value::Ref(target)],
        vec![Value::Keyword(
            ":00000000-0000-0000-0000-000000000007".into(),
        )],
    ];
    expected.sort();
    assert_eq!(actual, expected);
    tx.execute("(update [:where [:e ?a ?v] :assert [[:copy ?a ?v]] :max-work 100 :max-writes 4])")
        .unwrap();
    assert_eq!(
        rows(
            tx.execute("(query [:find ?a ?v :where [:copy ?a ?v]])")
                .unwrap()
        )
        .len(),
        4
    );
    tx.commit().unwrap();
}

#[test]
fn transaction_execute_with_keeps_owned_reentry_guard() {
    let db = Minigraf::in_memory().unwrap();
    let callback_db = db.clone();
    db.register_predicate("reentry?", move |_| {
        assert_eq!(
            callback_db
                .execute("(query [:find ?v :where [:e :a ?v]])")
                .unwrap_err()
                .code(),
            "INT-001"
        );
        true
    })
    .unwrap();
    let mut tx = db.begin_write_owned().unwrap();
    std::thread::spawn(move || {
        tx.execute("(transact [[:e :a 1]])").unwrap();
        assert_eq!(
            rows(
                tx.execute_with(
                    "(query [:find ?v :where [?e :a ?v] [(= ?v $v)] [(reentry? ?v)]])",
                    &[("v", BindValue::Val(Value::Integer(1)))]
                )
                .unwrap()
            ),
            vec![vec![Value::Integer(1)]]
        );
        tx.rollback();
    })
    .join()
    .unwrap();
}

#[test]
fn update_execute_rejects_unbound_slots() {
    let db = Minigraf::in_memory().unwrap();
    let inputs = [
        "(update [:where [?e :a $v] :assert [[?e :b 1]] :max-work 10 :max-writes 1])",
        "(update [:where [?e :a ?v] :assert [[?e :b $v]] :max-work 10 :max-writes 1])",
        "(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work $n :max-writes 1])",
        "(update [:where [?e :a ?v] :assert [[?e :b ?v]] :valid-from $t :max-work 10 :max-writes 1])",
    ];
    let mut tx = db.begin_write().unwrap();
    for input in inputs {
        assert_eq!(tx.execute(input).unwrap_err().code(), "API-010");
    }
    tx.rollback();
    let mut tx = db.begin_write_owned().unwrap();
    for input in inputs {
        assert_eq!(tx.execute(input).unwrap_err().code(), "API-010");
    }
    tx.rollback();
}

#[test]
fn transaction_execute_with_example() -> Result<(), minigraf::MinigrafError> {
    for typed in [false, true] {
        let db = Minigraf::in_memory()?;
        let mut tx = db.begin_write()?;
        tx.execute("(transact [[:task :status :draft]])")?;
        let result = if typed {
            tx.execute_with(
                "(update [:where [?e :status :draft]
                          :retract [[?e :status :draft]] :assert [[?e :status $next]]
                          :max-work 100 :max-writes 2])",
                &[("next", BindValue::Val(Value::Keyword(":ready".into())))],
            )?
        } else {
            tx.execute(
                "(update [:where [?e :status :draft]
                          :retract [[?e :status :draft]] :assert [[?e :status :ready]]
                          :max-work 100 :max-writes 2])",
            )?
        };
        assert!(matches!(result, QueryResult::Ok));
        assert_eq!(
            rows(tx.execute_with(
                "(query [:find ?status :where [?e :status ?status] [(= ?status $wanted)]])",
                &[("wanted", BindValue::Val(Value::Keyword(":ready".into())))],
            )?),
            vec![vec![Value::Keyword(":ready".into())]]
        );
        tx.commit()?;
        assert_eq!(
            rows(db.execute("(query [:find ?status :where [:task :status ?status]])")?),
            vec![vec![Value::Keyword(":ready".into())]]
        );
    }
    Ok(())
}

#[test]
fn transaction_update_cascade_example() -> Result<(), Box<dyn std::error::Error>> {
    use uuid::Uuid;

    let db = Minigraf::in_memory()?;
    let root = Uuid::new_v5(&Uuid::NAMESPACE_OID, b":root");
    let child = Uuid::new_v5(&Uuid::NAMESPACE_OID, b":child");
    db.execute(&format!(
        r#"(transact {{:valid-from "2000-01-01" :valid-to "2001-01-01"}} [
            [:root :kind :message] [:root :text "post"]
            [:child :kind :message] [:child :reply-of #uuid "{root}"]
            [:leaf :kind :message] [:leaf :reply-of #uuid "{child}"]
            [:alias :kind :message] [:alias :reply-of :root]
            [:fan :likes #uuid "{root}"] [:fan :likes :root]
            [:tag :tags #uuid "{child}"] [:tag :tags :child]
            [:outside :text "unrelated"]
            [:audit :mentions #uuid "{root}"]])"#
    ))?;
    db.execute("(rule [(reach ?p ?p) [?p :kind :message]])")?;
    db.execute(
        "(rule [(reach ?p ?m) [?p :kind :message]
                [?c :reply-of ?edge] [(ref? ?edge)] [(= ?edge ?p)]
                (reach ?c ?m)])",
    )?;
    let mut tx = db.begin_write()?;
    tx.execute_with(
        "(update [:where (reach $root ?m)
            (or
                (and [?m ?a ?v] [(ref? ?m)] [?e :kind :message] [(= ?e ?m)])
                (and [?e :likes ?v] [(ref? ?v)] [(= ?v ?m)]
                     [?e ?a ?v] [(= ?a :likes)])
                (and [?e :tags ?v] [(ref? ?v)] [(= ?v ?m)]
                     [?e ?a ?v] [(= ?a :tags)]))
            :retract [[?e ?a ?v]] :any-valid-time
            :max-work 10000 :max-writes 100])",
        &[("root", BindValue::Entity(root))],
    )?;
    tx.commit()?;
    let QueryResult::QueryResults { mut results, .. } =
        db.execute("(query [:find ?e ?a ?v :where [?e ?a ?v] :any-valid-time])")?
    else {
        panic!("expected query results");
    };
    let mut expected: Vec<_> = [
        (":alias", ":kind", Value::Keyword(":message".into())),
        (":alias", ":reply-of", Value::Keyword(":root".into())),
        (":fan", ":likes", Value::Keyword(":root".into())),
        (":tag", ":tags", Value::Keyword(":child".into())),
        (":outside", ":text", Value::String("unrelated".into())),
        (":audit", ":mentions", Value::Ref(root)),
    ]
    .into_iter()
    .map(|(e, a, v)| {
        vec![
            Value::Ref(Uuid::new_v5(&Uuid::NAMESPACE_OID, e.as_bytes())),
            Value::Keyword(a.into()),
            v,
        ]
    })
    .collect();
    results.sort();
    expected.sort();
    assert!(
        results == expected,
        "cascade must preserve exactly the six listed facts"
    );
    Ok(())
}
