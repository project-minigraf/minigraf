#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use minigraf::{BindValue, Minigraf, QueryResult, Value};

fn rows(result: QueryResult) -> Vec<Vec<Value>> {
    match result {
        QueryResult::QueryResults { results, .. } => results,
        _ => panic!("expected query rows"),
    }
}

#[test]
fn type_predicates_ref_keyword() {
    let db = Minigraf::in_memory().unwrap();
    db.execute(
        r#"(transact [[:root :name "root"]
        [:ref :edge #uuid "00000000-0000-0000-0000-000000000001"]
        [:keyword :edge :root] [:set :edge #{:root}] [:number :edge 1]])"#,
    )
    .unwrap();
    db.execute("(rule [(edges ?e ?v) [?e :edge ?v]])").unwrap();
    for (predicate, expected) in [
        ("ref?", vec![vec![Value::Ref(uuid::Uuid::from_u128(1))]]),
        ("keyword?", vec![vec![Value::Keyword(":root".into())]]),
    ] {
        let query = format!("(query [:find ?v :where [?e :edge ?v] [({predicate} ?v)]])");
        assert_eq!(rows(db.execute(&query).unwrap()), expected);
        db.execute(&format!(
            "(rule [(typed-{predicate} ?e ?v) [?e :edge ?v] [({predicate} ?v)]])"
        ))
        .unwrap();
        assert_eq!(
            rows(
                db.execute(&format!(
                    "(query [:find ?v :where (typed-{predicate} ?e ?v)])"
                ))
                .unwrap()
            ),
            expected
        );
        assert_eq!(
            rows(
                db.execute(&format!(
                    "(query [:find ?v :where (edges ?e ?v) [({predicate} ?v)]])"
                ))
                .unwrap()
            ),
            expected
        );
        let prepared = db
            .prepare(&format!(
                "(query [:find ?v :where [?e :edge ?v] [({predicate} $value)]])"
            ))
            .unwrap();
        for (value, count) in [
            (
                Value::Ref(uuid::Uuid::from_u128(1)),
                usize::from(predicate == "ref?") * 4,
            ),
            (
                Value::Keyword(":root".into()),
                usize::from(predicate == "keyword?") * 4,
            ),
            (Value::Set(Default::default()), 0),
        ] {
            assert_eq!(
                rows(
                    prepared
                        .execute(&[("value", BindValue::Val(value))])
                        .unwrap()
                )
                .len(),
                count
            );
        }
    }
}

#[test]
fn type_predicates_ref_keyword_representative() {
    let db = Minigraf::in_memory().unwrap();
    db.execute(r#"(transact [[:root :name "root"] [:alias :edge :root]])"#)
        .unwrap();
    let root = rows(
        db.execute("(query [:find ?p :where [?p :name \"root\"]])")
            .unwrap(),
    );
    assert_eq!(root.len(), 1);
    assert!(matches!(
        root.first().and_then(|r| r.first()),
        Some(Value::Ref(_))
    ));
    assert_eq!(
        rows(
            db.execute("(query [:find ?p :where [?p :name \"root\"] [?c :edge ?p] [(ref? ?p)]])")
                .unwrap()
        ),
        root
    );
    assert_eq!(
        rows(
            db.execute(
                "(query [:find ?p :where [?c :edge ?p] [?p :name \"root\"] [(keyword? ?p)]])"
            )
            .unwrap()
        ),
        vec![vec![Value::Keyword(":root".into())]]
    );
    assert_eq!(rows(db.execute("(query [:find ?v :where [?p :name \"root\"] [?c :edge ?v] [(ref? ?v)] [(= ?v ?p)]])").unwrap()), Vec::<Vec<Value>>::new());
}

#[test]
fn type_predicates_ref_keyword_reserved_names() {
    let db = Minigraf::in_memory().unwrap();
    for name in ["ref?", "keyword?"] {
        assert_eq!(
            db.register_predicate(name, |_| true).unwrap_err().code(),
            "INT-040"
        );
    }
}

#[test]
fn type_predicates_ref_keyword_textual_binders() {
    let db = Minigraf::in_memory().unwrap();
    db.execute("(transact [[:root :name \"root\"] [:alias :edge :root]])")
        .unwrap();
    db.execute("(rule [(edges ?e ?v) [?e :edge ?v]])").unwrap();
    let binders = [
        "[?e :edge ?v]",
        "(edges ?e ?v)",
        "(or [?e :edge ?v] [?e :edge ?v])",
    ];
    for reorder in [false, true] {
        #[cfg(feature = "test-hooks")]
        let _guard = minigraf::__reorder(reorder);
        for (i, binder) in binders.iter().enumerate() {
            let body = format!("{binder} [?v :name \"root\"]");
            for (predicate, count) in [("keyword?", 1), ("ref?", 0)] {
                let typed = format!("{body} [({predicate} ?v)]");
                for (scope, query, expected) in [
                    ("query", format!("(query [:find ?v :where {typed}])"), count),
                    (
                        "or",
                        format!("(query [:find ?v :where (or (and {typed}) (and {typed}))])"),
                        count,
                    ),
                    (
                        "not",
                        format!("(query [:find ?x :where [:root :name ?x] (not-join [] {typed})])"),
                        1 - count,
                    ),
                ] {
                    if scope == "not" && binder.starts_with("(or") {
                        continue;
                    }
                    let result = rows(db.execute(&query).unwrap());
                    assert_eq!(
                        result.len(),
                        expected,
                        "binder {i}, {scope}, {predicate}, reorder {reorder}"
                    );
                    if expected == 1 && scope != "not" {
                        assert_eq!(result, vec![vec![Value::Keyword(":root".into())]]);
                    }
                }
                db.execute(&format!("(rule [(typed-{i}-{predicate} ?e ?v) {typed}])"))
                    .unwrap();
                assert_eq!(
                    rows(
                        db.execute(&format!(
                            "(query [:find ?v :where (typed-{i}-{predicate} ?e ?v)])"
                        ))
                        .unwrap()
                    )
                    .len(),
                    count,
                    "rule binder {i}, {predicate}, reorder {reorder}"
                );
            }
        }
    }
}

#[test]
fn type_predicates_ref_keyword_expression_binders() {
    let db = Minigraf::in_memory().unwrap();
    db.execute("(transact [[:root :flag true] [:root :edge :root]])")
        .unwrap();
    for reorder in [false, true] {
        #[cfg(feature = "test-hooks")]
        let _guard = minigraf::__reorder(reorder);
        let body = "[(= 1 1) ?v] [:root :flag ?v] [(ref? ?v) ?r] [(keyword? ?v) ?k]";
        assert_eq!(
            rows(
                db.execute(&format!("(query [:find ?v ?r ?k :where {body}])"))
                    .unwrap()
            ),
            vec![vec![
                Value::Boolean(true),
                Value::Boolean(false),
                Value::Boolean(false)
            ]],
            "reorder {reorder}"
        );
        assert_eq!(rows(db.execute("(query [:find ?typed :where (or [?e :edge ?v] [?e :edge ?v]) [?v :flag true] [(keyword? ?v) ?typed]])").unwrap()), vec![vec![Value::Boolean(true)]], "reorder {reorder}");
    }
}

#[cfg(feature = "test-hooks")]
#[test]
fn type_predicates_ref_keyword_imported_representative() {
    let db = Minigraf::in_memory().unwrap();
    db.execute("(transact [[:root :flag true] [:alias :edge :root]])")
        .unwrap();
    for reorder in [false, true] {
        let _order = minigraf::__reorder(reorder);
        for mode in [minigraf::Subplans::Hash, minigraf::Subplans::Correlated] {
            let _mode = minigraf::__subplans(mode);
            for (predicate, count) in [("ref?", 1), ("keyword?", 0)] {
                for (scope, body, expected) in [
                    (
                        "or",
                        format!(
                            "(or (and [?e :edge ?v] [({predicate} ?v)]) (and [?e :edge ?v] [({predicate} ?v)]))"
                        ),
                        count,
                    ),
                    (
                        "not",
                        format!("(not-join [?v] [?e :edge ?v] [({predicate} ?v)])"),
                        1 - count,
                    ),
                    (
                        "plain not",
                        format!("(not [:alias :edge ?v] [({predicate} ?v)])"),
                        1 - count,
                    ),
                ] {
                    let query = format!("(query [:find ?v :where [?v :flag true] {body}])");
                    assert_eq!(
                        rows(db.execute(&query).unwrap()).len(),
                        expected,
                        "{scope}, {predicate}, reorder {reorder}, mode {mode:?}"
                    );
                }
            }
        }
    }
}
