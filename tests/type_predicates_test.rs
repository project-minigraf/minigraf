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
