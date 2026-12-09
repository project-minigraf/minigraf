#![cfg(all(not(target_arch = "wasm32"), feature = "test-hooks"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use minigraf::{Minigraf, QueryResult, Subplans, Value};

fn rows(result: QueryResult) -> Vec<Vec<Value>> {
    let QueryResult::QueryResults { mut results, .. } = result else {
        panic!("rows");
    };
    results.sort();
    results.dedup();
    results
}

#[test]
fn update_query_parity_across_plans_and_magic_sets() {
    let db = Minigraf::in_memory().unwrap();
    db.execute("(transact [[:root :next :a] [:a :next :b] [:a :score 1] [:a :score 2] [:b :score 3] [:b :blocked true]])").unwrap();
    db.execute("(rule [(reach ?x ?y) [?x :next ?y]])").unwrap();
    db.execute("(rule [(reach ?x ?z) [?x :next ?y] (reach ?y ?z)])")
        .unwrap();
    for reorder in [false, true] {
        let _reorder = minigraf::__reorder(reorder);
        for subplans in [Subplans::Choose, Subplans::Hash, Subplans::Correlated] {
            let _subplans = minigraf::__subplans(subplans);
            for input_order in [false, true] {
                let _input_order = minigraf::__input_order(input_order);
                for clauses in [
                    "[?e :score ?v] [(> ?v 1)]",
                    "[?e :score ?v] (not [?e :blocked true])",
                    "[?e :score ?v] (not-join [?e] [?e :blocked true])",
                    "(or [?e :score 1] [?e :score 3]) [?e :score ?v]",
                    "[?e :score ?v] (or-join [?e] [?e :score 1] [?e :blocked true])",
                    "[?e :score ?n] [(collect-set ?e :score) ?v]",
                    "(reach :root ?e) [?e :score ?v]",
                    "[?root :next :a] (reach ?root ?e) [?e :score ?v]",
                ] {
                    let mut tx = db.begin_write().unwrap();
                    tx.execute("(transact [[:c :score 4]])").unwrap();
                    let expected = rows(
                        tx.execute(&format!("(query [:find ?v :where {clauses}])"))
                            .unwrap(),
                    );
                    let statement = |cap| {
                        format!(
                            "(update [:where {clauses} :assert [[:target :out ?v]] :max-work {cap} :max-writes 10])"
                        )
                    };
                    minigraf::__path_events();
                    tx.execute(&statement(1_000_000)).unwrap();
                    let b = *minigraf::__path_events().get("work_charged").unwrap();
                    assert_eq!(
                        rows(
                            tx.execute("(query [:find ?v :where [:target :out ?v]])")
                                .unwrap()
                        ),
                        expected
                    );
                    tx.rollback();
                    let mut tx = db.begin_write().unwrap();
                    tx.execute("(transact [[:c :score 4]])").unwrap();
                    assert_eq!(tx.execute(&statement(b - 1)).unwrap_err().code(), "QRY-016");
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
        }
    }
}
