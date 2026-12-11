use super::*;
use js_sys::Function;

const REPLACE: &str = "(update [:where [?e :task/status :draft] :retract [[?e :task/status :draft]] :assert [[?e $attribute $status]] :max-work $work :max-writes $writes])";
const STATUS: &str = "(query [:find ?s :where [?e :task/status ?s]])";

#[wasm_bindgen_test]
async fn typed_update_and_query_through_js() {
    let db = scratch().await;
    let tx = JsValue::from(db.begin_write().unwrap());
    Function::new_with_args("tx,update", r#"
        tx.execute('(transact [[:a :task/status :draft] [:b :task/status :draft]])');
        const bindings = { attribute: {type: 'keyword', value: ':task/status'},
            status: {type: 'keyword', value: ':done'}, work: 100, writes: 4 };
        if (tx.executeWith(update, bindings) !== '{"ok":true}') throw 'update result';
        const q = '(query [:find ?s :where [?e :task/status ?s] [(keyword? ?s)]])';
        if (JSON.stringify(JSON.parse(tx.executeWith(q)).results) !== '[[":done"],[":done"]]') throw 'typed query';
        if (tx.executeWith(q, null) !== tx.execute(q)) throw 'null bindings';
        tx.rollback(); tx.free();
    "#).call2(&JsValue::NULL, &tx, &REPLACE.into()).unwrap();
    assert_eq!(db.inner.borrow().fact_storage.current_tx_count(), 0);
}

#[wasm_bindgen_test]
async fn binding_getter_reentry_and_throw_release_guard() {
    let db = scratch().await;
    let tx = JsValue::from(db.begin_write().unwrap());
    Function::new_with_args(
        "tx",
        r#"
        const query = '(query [:find ?v :where [?e :a ?v]])';
        let calls = 0;
        const bindings = {get unused() {
            calls++;
            try { tx.executeWith('invalid', {bad: Symbol()}); }
            catch (e) { if (String(e).startsWith('[INT-001]')) return 1; throw e; }
            throw 'reentry succeeded';
        }};
        tx.executeWith(query, bindings);
        if (calls !== 1) throw 'getter not called';
        const sentinel = new Error('getter failure');
        try { tx.executeWith(query, {get unused() { throw sentinel; }}); throw 'did not throw'; }
        catch (e) { if (e !== sentinel) throw e; }
        tx.executeWith(query);
        tx.rollback(); tx.free();
    "#,
    )
    .call1(&JsValue::NULL, &tx)
    .unwrap();
}

#[wasm_bindgen_test]
async fn typed_update_errors_are_atomic_and_retryable() {
    let db = scratch().await;
    let tx = JsValue::from(db.begin_write().unwrap());
    Function::new_with_args("tx,update", r#"
        function error(f, code) {
            try { f(); } catch (e) { if (String(e).startsWith('['+code+']')) return; throw e; }
            throw 'expected '+code;
        }
        tx.execute('(transact [[:a :task/status :draft] [:b :task/status :draft]])');
        const query = '(query [:find ?s :where [?e :task/status ?s]])';
        const before = tx.execute(query);
        const b = {attribute: {type:'keyword',value:':task/status'},
            status: {type:'keyword',value:':done'}, work:100, writes:4};
        for (const [bindings,code] of [
            [{...b,work:0},'QRY-016'], [{...b,writes:1},'QRY-017'],
            [{...b,writes:0},'QRY-017'], [{...b,writes:-1},'PRS-115'],
            [{...b,attribute:':task/status'},'API-024'], [{},'API-022'],
            ...['float','timestamp','txCount','boolean'].map(type =>
                [{...b,work:{type,value:type==='boolean'?true:1}},'API-024'])
        ]) {
            error(() => tx.executeWith(update, bindings),code);
            if (tx.execute(query) !== before) throw 'failed update changed facts';
        }
        for (const statement of ['(transact [[:a :x 1]])','(retract [[:a :x 1]])','(rule [(p ?e) [?e :x 1]])'])
            error(() => tx.executeWith(statement,{}),'API-029');
        error(() => tx.execute(update),'API-010');
        error(() => tx.execute('(query [:find ?e :where [?e :task/status $s]])'),'API-010');
        error(() => tx.executeWith('(query [:find ?s :where [?e $attr ?s]])',b),'API-023');
        error(() => tx.executeWith(query,{unused:1n<<64n}),'API-017');
        error(() => tx.executeWith(query,{unused:{type:'set',value:[{type:'set',value:[]}]}}),'API-021');
        tx.executeWith(update,{...b,work:9223372036854775807n,writes:9223372036854775807n});
        if (JSON.stringify(JSON.parse(tx.execute(query)).results) !== '[[":done"],[":done"]]') throw 'retry';
        tx.rollback();
        error(() => tx.executeWith('invalid',{bad:Symbol()}),'API-018');
        error(() => tx.execute('invalid'),'API-018');
        tx.free();
    "#).call2(&JsValue::NULL, &tx, &REPLACE.into()).unwrap();
}

#[wasm_bindgen_test]
async fn typed_update_closed_and_finished_precedence() {
    for finish in ["commit", "rollback", "close"] {
        let db = scratch().await;
        let tx = db.begin_write().unwrap();
        match finish {
            "commit" => {
                commit(&tx).await.unwrap();
            }
            "rollback" => tx.rollback().unwrap(),
            _ => db.close().unwrap(),
        }
        let tx = JsValue::from(tx);
        Function::new_with_args("tx", r#"
            for (const run of [()=>tx.execute('invalid'),
                ()=>tx.execute('(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work 10 :max-writes 1])'),
                ()=>tx.executeWith('invalid',{get bad(){throw 'getter ran';}})]) {
                try { run(); throw 'unexpected success'; }
                catch(e) { if (!String(e).startsWith('[API-018]')) throw e; }
            }
            tx.free();
        "#).call1(&JsValue::NULL, &tx).unwrap();
    }
}

#[wasm_bindgen_test]
async fn update_bounded_staged_reads() {
    for count in [0, 10_000] {
        let db = scratch().await;
        let tx = db.begin_write().unwrap();
        let mut unrelated = String::from("(transact [");
        use std::fmt::Write;
        for i in 0..count {
            write!(unrelated, "[:u{i} :unrelated {i}]").unwrap();
        }
        unrelated.push_str("])");
        if count != 0 {
            tx.execute(&unrelated).unwrap();
        }
        tx.execute(
            "(update [:where [?e :missing ?v] :assert [[?e :out ?v]] :max-work 0 :max-writes 0])",
        )
        .unwrap();
        tx.execute("(transact [[:a :target 1]])").unwrap();
        let update =
            "(update [:where [?e :target ?v] :assert [[?e :out ?v]] :max-work 10 :max-writes 1])";
        assert_eq!(
            code_of(
                &tx.execute(&update.replace(":max-work 10", ":max-work 0"))
                    .unwrap_err()
            ),
            "QRY-016"
        );
        tx.execute(update).unwrap();
        assert_eq!(
            sorted_rows(
                &tx.execute("(query [:find ?v :where [?e :out ?v]])")
                    .unwrap()
            ),
            vec!["[1]"]
        );
        tx.rollback().unwrap();
    }
}

#[wasm_bindgen_test]
async fn update_matches_owned_transaction_sequences() {
    let sequences = [
        vec![
            ("(transact [[:a :a 1] [:b :a 2]])", None, "OK"),
            (
                "(update [:where [?e :a ?v] :assert [[?e :a 3] [?e :copy ?v] [?e :copy ?v]] :max-work 100 :max-writes 4])",
                None,
                "OK",
            ),
            ("(query [:find ?v :where [?e :copy ?v]])", None, "OK"),
            (
                "(update [:where [?e :a ?v] :assert [[?e :bad ?v]] :max-work 0 :max-writes 10])",
                None,
                "QRY-016",
            ),
            (
                "(update [:where [?e :a ?v] :assert [[?e :bad ?v]] :max-work 100 :max-writes 1])",
                None,
                "QRY-017",
            ),
            (
                "(update [:where [?e :a ?v] [(+ ?v 1) ?next] :assert [[:out :bad ?v]] :retract [[:out :bad ?next]] :max-work 1000 :max-writes 0])",
                None,
                "QRY-018",
            ),
            (
                "(update [:where [?e :a ?v] :assert [[?e ?v 1]] :max-work 100 :max-writes 10])",
                None,
                "QRY-020",
            ),
            (
                "(rule [(calls ?e ?v) [?e :a ?v] [(callback? ?v)]])",
                None,
                "OK",
            ),
            (
                "(update [:where (calls ?e ?v) :assert [[?e :bad ?v]] :max-work 0 :max-writes 0])",
                None,
                "QRY-019",
            ),
            (
                "(update [:where [?e :a ?v] :retract [[?e :a ?v]] :max-work 100 :max-writes 4])",
                None,
                "OK",
            ),
            (
                "(update [:where [?e :missing ?v] :assert [[?e :bad ?v]] :max-work 0 :max-writes 0])",
                None,
                "OK",
            ),
        ],
        vec![
            (
                "(transact [[:a :task/status :draft] [:b :task/status :draft]])",
                None,
                "OK",
            ),
            (
                REPLACE,
                Some(
                    r#"{"attribute":{"type":"keyword","value":":task/status"},"status":{"type":"keyword","value":":done"},"work":100,"writes":4}"#,
                ),
                "OK",
            ),
            (
                "(query [:find ?s :where [?e :task/status ?s] [(= ?s $s)]])",
                Some(r#"{"s":{"type":"keyword","value":":done"}}"#),
                "OK",
            ),
            (
                "(update [:where [?e :task/status ?s] :assert [[?e :text $text]] :max-work 100 :max-writes 2])",
                Some(r#"{"text":"\" (retract [[:a :task/status :done]])"}"#),
                "OK",
            ),
            (
                "(update [:where [?e :task/status ?s] :assert [[?e :edge $edge] [?e :keyword :target] [?e :string \":target\"]] :max-work 100 :max-writes 6])",
                Some(r#"{"edge":{"type":"ref","value":"00000000-0000-0000-0000-000000000007"}}"#),
                "OK",
            ),
            (
                "(update [:where [?e ?a ?v] [(ref? ?v)] :assert [[?e :ref-copy ?v]] :max-work 1000 :max-writes 2])",
                None,
                "OK",
            ),
        ],
        vec![
            (
                "(transact {:valid-from \"2020-01-01\" :valid-to \"2022-01-01\"} [[:a :window 1]])",
                None,
                "OK",
            ),
            (
                "(update [:where [?e :window ?v] :valid-at $at :assert [[?e :window-copy ?v]] :valid-from $from :valid-to $to :max-work 100 :max-writes 1])",
                Some(
                    r#"{"at":{"type":"timestamp","value":1609459200000},"from":{"type":"timestamp","value":1704067200000},"to":{"type":"timestamp","value":1735689600000}}"#,
                ),
                "OK",
            ),
            (
                "(query [:find ?v :where [?e :window-copy ?v] :valid-at $at])",
                Some(r#"{"at":{"type":"timestamp","value":1717200000000}}"#),
                "OK",
            ),
            (
                "(update [:where [?e :window ?v] :any-valid-time :assert [[?e :bad ?v]] :valid-from \"2024-01-01\" :valid-to \"2024-01-01\" :max-work 100 :max-writes 1])",
                None,
                "API-019",
            ),
            (
                "(update [:where [?e :window ?v] :valid-at $at :retract [[?e :window ?v]] :max-work 100 :max-writes 1])",
                Some(r#"{"at":{"type":"anyValidTime"}}"#),
                "OK",
            ),
            (
                "(query [:find ?v :where [?e :window ?v] :any-valid-time])",
                None,
                "OK",
            ),
        ],
    ];
    for rollback in [false, true] {
        for sequence in &sequences {
            let db = scratch().await;
            let core = crate::Minigraf::in_memory().unwrap();
            db.register_predicate(
                "callback?",
                Function::new_no_args("throw 'update called UDF'").into(),
            )
            .unwrap();
            core.register_predicate("callback?", |_| panic!("update called UDF"))
                .unwrap();
            let tx = db.begin_write().unwrap();
            let mut native = core.begin_write_owned().unwrap();
            for (statement, json, expected) in sequence {
                let before = sorted_rows(
                    &tx.execute("(query [:find ?e ?a ?v :where [?e ?a ?v] :any-valid-time])")
                        .unwrap(),
                );
                let js_binds = json.map_or(JsValue::UNDEFINED, |s| js_sys::JSON::parse(s).unwrap());
                let binds = binds::read_bindings(&js_binds).unwrap();
                let browser = if json.is_some() {
                    tx.execute_with(statement, js_binds)
                } else {
                    tx.execute(statement)
                };
                let native = if json.is_some() {
                    native.execute_with(statement, &as_slice(&binds))
                } else {
                    native.execute(statement)
                };
                assert_eq!(
                    browser.as_ref().err().map_or("OK".into(), code_of),
                    *expected,
                    "{statement}"
                );
                assert_eq!(
                    native.as_ref().err().map_or("OK", |e| e.code()),
                    *expected,
                    "{statement}"
                );
                if let (Ok(browser), Ok(native)) = (browser, native) {
                    let native = query_result_to_json(native);
                    if browser != r#"{"ok":true}"# {
                        assert_eq!(sorted_rows(&browser), sorted_rows(&native), "{statement}");
                    } else {
                        assert_eq!(browser, native);
                    }
                }
                if *expected != "OK" {
                    assert_eq!(
                        sorted_rows(
                            &tx.execute(
                                "(query [:find ?e ?a ?v :where [?e ?a ?v] :any-valid-time])"
                            )
                            .unwrap()
                        ),
                        before
                    );
                }
            }
            if rollback {
                tx.rollback().unwrap();
                native.rollback();
            } else {
                commit(&tx).await.unwrap();
                native.commit().unwrap();
            }
            let browser = canonical_facts(db.inner.borrow().fact_storage.get_all_facts().unwrap());
            let native = canonical_facts(core.snapshot().unwrap().all_facts().unwrap());
            assert_eq!(browser, native);
            if rollback {
                assert_eq!(browser.len(), 0);
            }
        }
    }
}

type CanonicalFact = (String, String, Vec<u8>, bool, Option<(i64, i64)>);
fn canonical_facts(
    facts: Vec<crate::graph::types::Fact>,
) -> std::collections::BTreeSet<CanonicalFact> {
    facts
        .into_iter()
        .map(|f| {
            let window = (f.asserted && matches!(f.attribute.as_str(), ":window" | ":window-copy"))
                .then_some((f.valid_from, f.valid_to));
            (
                f.entity.to_string(),
                f.attribute,
                crate::storage::index::encode_value(&f.value),
                f.asserted,
                window,
            )
        })
        .collect()
}

fn replace(tx: &BrowserWriteTransaction) {
    let bindings = js_sys::JSON::parse(r#"{"attribute":{"type":"keyword","value":":task/status"},"status":{"type":"keyword","value":":done"},"work":100,"writes":4}"#).unwrap();
    assert_eq!(
        tx.execute_with(REPLACE, bindings).unwrap(),
        r#"{"ok":true}"#
    );
}

async fn staging_contract(db: BrowserDb, persistent: bool) {
    db.execute("(transact [[:a :task/status :draft] [:b :task/status :draft]])".into())
        .await
        .unwrap();
    let before = db.inner.borrow().fact_storage.current_tx_count();
    for finish in ["rollback", "drop", "commit"] {
        let sequence = db.inner.flush_sequence.get();
        let tx = db.begin_write().unwrap();
        #[cfg(minigraf_browser_worker)]
        if let Some(opfs) = &db.inner.opfs {
            opfs.file.faults.lock().unwrap().write_after =
                Some((0, opfs::tests::WriteFault::Throw(0)));
        }
        replace(&tx);
        assert_eq!(
            sorted_rows(&tx.execute(STATUS).unwrap()),
            vec![r#"[":done"]"#, r#"[":done"]"#]
        );
        assert_eq!(db.inner.borrow().fact_storage.current_tx_count(), before);
        assert_eq!(db.inner.flush_sequence.get(), sequence);
        assert_eq!(
            db.inner
                .borrow()
                .fact_storage
                .get_asserted_facts()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            code_of(&db.execute(STATUS.into()).await.unwrap_err()),
            "INT-001"
        );
        assert_eq!(code_of(&db.query(STATUS).err().unwrap()), "INT-001");
        #[cfg(minigraf_browser_worker)]
        if let Some(opfs) = &db.inner.opfs {
            assert!(
                opfs.file
                    .faults
                    .lock()
                    .unwrap()
                    .write_after
                    .take()
                    .is_some(),
                "staging must not write OPFS"
            );
        }
        match finish {
            "rollback" => tx.rollback().unwrap(),
            "drop" => drop(tx),
            _ => {
                commit(&tx).await.unwrap();
            }
        }
        let expected = if finish == "commit" {
            r#"[":done"]"#
        } else {
            r#"[":draft"]"#
        };
        assert_eq!(
            sorted_rows(&db.execute(STATUS.into()).await.unwrap()),
            vec![expected, expected]
        );
    }
    assert_eq!(
        db.inner.borrow().fact_storage.current_tx_count(),
        before + 1
    );
    if persistent {
        let db = reopen_persistent(db).await;
        assert_eq!(
            sorted_rows(&db.execute(STATUS.into()).await.unwrap()),
            vec![r#"[":done"]"#, r#"[":done"]"#]
        );
        let tx = db.begin_write().unwrap();
        tx.execute("(update [:where [?e :task/status ?s] :retract [[?e :task/status ?s]] :max-work 100 :max-writes 2])").unwrap();
        tx.rollback().unwrap();
        let db = reopen_persistent(db).await;
        assert_eq!(
            sorted_rows(&db.execute(STATUS.into()).await.unwrap()),
            vec![r#"[":done"]"#, r#"[":done"]"#]
        );
    }
}

#[wasm_bindgen_test]
async fn update_memory_stages_until_commit() {
    staging_contract(BrowserDb::open_in_memory().unwrap(), false).await;
}

#[wasm_bindgen_test]
async fn update_persistent_commit_reopen_and_rollback() {
    staging_contract(fresh_persistent("update-persistent").await, true).await;
}

#[wasm_bindgen_test]
async fn update_after_failed_flush_stages_but_cannot_commit() {
    let db = fresh_db("update-failed-flush").await;
    db.execute("(transact [[:a :task/status :draft] [:b :task/status :draft]])".into())
        .await
        .unwrap();
    db.inner.borrow().idb.as_ref().unwrap().db.close();
    assert_eq!(
        code_of(
            &db.execute("(transact [[:other :n 1]])".into())
                .await
                .unwrap_err()
        ),
        "STG-048"
    );
    let tx = db.begin_write().unwrap();
    replace(&tx);
    assert_eq!(
        sorted_rows(&tx.execute(STATUS).unwrap()),
        vec![r#"[":done"]"#, r#"[":done"]"#]
    );
    assert_eq!(code_of(&commit(&tx).await.unwrap_err()), "STG-046");
    assert_eq!(
        sorted_rows(&db.execute(STATUS.into()).await.unwrap()),
        vec![r#"[":draft"]"#, r#"[":draft"]"#]
    );
    db.close().unwrap();
    let db = BrowserDb::open("update-failed-flush").await.unwrap();
    assert_eq!(
        sorted_rows(&db.execute(STATUS.into()).await.unwrap()),
        vec![r#"[":draft"]"#, r#"[":draft"]"#]
    );
    assert_eq!(
        db.inner
            .borrow()
            .fact_storage
            .get_all_facts()
            .unwrap()
            .len(),
        2
    );
}

#[wasm_bindgen_test]
async fn empty_update_takes_no_transaction_count() {
    let db = scratch().await;
    let tx = db.begin_write().unwrap();
    tx.execute(
        "(update [:where [?e :missing ?v] :assert [[?e :out ?v]] :max-work 0 :max-writes 0])",
    )
    .unwrap();
    commit(&tx).await.unwrap();
    assert_eq!(db.inner.borrow().fact_storage.current_tx_count(), 0);
}

#[wasm_bindgen_test]
async fn typed_update_preserves_value_kinds() {
    use crate::{Value, ValueSet};
    let db = scratch().await;
    let tx = db.begin_write().unwrap();
    tx.execute("(transact [[:a :seed true]])").unwrap();
    let entity = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b":a");
    let values = [
        ("1", Value::Integer(1)),
        (r#"{"type":"float","value":1}"#, Value::Float(1.0)),
        (
            r#"{"type":"string","value":":target"}"#,
            Value::String(":target".into()),
        ),
        ("true", Value::Boolean(true)),
        ("null", Value::Null),
        (
            r#"{"type":"keyword","value":":target"}"#,
            Value::Keyword(":target".into()),
        ),
        (
            r#"{"type":"ref","value":"00000000-0000-0000-0000-000000000007"}"#,
            Value::Ref(uuid::Uuid::from_u128(7)),
        ),
        (
            r#"{"type":"set","value":[1,2,1]}"#,
            Value::Set(ValueSet::new([Value::Integer(1), Value::Integer(2)]).unwrap()),
        ),
    ];
    for (index, (json, _)) in values.iter().enumerate() {
        let binds = js_sys::JSON::parse(&format!(
            r#"{{"entity":{{"type":"entity","value":"{entity}"}},"value":{json}}}"#
        ))
        .unwrap();
        tx.execute_with(&format!("(update [:where [$entity :seed true] :assert [[$entity :value{index} $value]] :max-work 100 :max-writes 1])"), binds).unwrap();
    }
    let js_tx = JsValue::from(tx);
    Function::new_with_args("tx", r#"
        tx.executeWith('(update [:where [?e :seed true] :assert [[?e :js-set $set]] :max-work 100 :max-writes 1])',{set:new Set([1,2])});
    "#).call1(&JsValue::NULL, &js_tx).unwrap();
    let promise = Function::new_with_args("tx", "return tx.commit()")
        .call1(&JsValue::NULL, &js_tx)
        .unwrap();
    JsFuture::from(promise.unchecked_into::<js_sys::Promise>())
        .await
        .unwrap();
    Function::new_with_args("tx", "tx.free()")
        .call1(&JsValue::NULL, &js_tx)
        .unwrap();
    let facts = db.inner.borrow().fact_storage.get_asserted_facts().unwrap();
    assert_eq!(facts.len(), 10);
    for (index, (_, value)) in values.iter().enumerate() {
        let fact = facts
            .iter()
            .find(|f| f.attribute == format!(":value{index}"))
            .unwrap();
        assert_eq!(
            crate::storage::index::encode_value(&fact.value),
            crate::storage::index::encode_value(value)
        );
    }
    assert!(
        facts
            .iter()
            .any(|f| f.attribute == ":js-set" && f.value == values[7].1)
    );
    let tx = db.begin_write().unwrap();
    let binds = js_sys::JSON::parse(r#"{"tx":{"type":"txCount","value":1}}"#).unwrap();
    assert_eq!(
        sorted_rows(
            &tx.execute_with(
                "(query [:find ?v :where [?e :value0 ?v] :as-of $tx])",
                binds
            )
            .unwrap()
        ),
        vec!["[1]"]
    );
    assert_eq!(
        js_sys::Reflect::get(
            &tx.incoming_refs(
                "00000000-0000-0000-0000-000000000007".into(),
                1.into(),
                100.into()
            )
            .unwrap(),
            &"status".into()
        )
        .unwrap(),
        "complete"
    );
    tx.rollback().unwrap();
}

#[wasm_bindgen_test]
async fn update_parser_and_override_errors_leave_staging() {
    let db = scratch().await;
    let tx = db.begin_write().unwrap();
    tx.execute("(transact [[:a :n 1]])").unwrap();
    for (statement, code) in [
        ("(update)", "PRS-126"),
        (
            "(update [:where [?e :n ?v] :assert [[?e :copy ?v]] :max-work 100])",
            "PRS-127",
        ),
        (
            "(update [:where [?e :n ?v] :assert [[?e :copy]] :max-work 100 :max-writes 1])",
            "PRS-128",
        ),
        (
            "(update [:where [?e :n ?v] :assert [[?e :copy ?missing]] :max-work 100 :max-writes 1])",
            "PRS-129",
        ),
        (
            "(update [:where [?e :n ?v] :assert [[?e :copy ?v]] :max-work 100 :max-writes 1 :query-memory-limit 1])",
            "API-025",
        ),
    ] {
        assert_eq!(code_of(&tx.execute(statement).unwrap_err()), code);
        assert_eq!(
            code_of(&tx.execute_with(statement, JsValue::UNDEFINED).unwrap_err()),
            code
        );
        assert_eq!(
            sorted_rows(
                &tx.execute("(query [:find ?a ?v :where [:a ?a ?v]])")
                    .unwrap()
            ),
            vec![r#"[":n",1]"#]
        );
    }
    tx.execute("(update [:where [?e :n ?v] :assert [[?e :copy ?v]] :max-work 100 :max-writes 1])")
        .unwrap();
    commit(&tx).await.unwrap();
    assert_eq!(
        db.inner
            .borrow()
            .fact_storage
            .get_asserted_facts()
            .unwrap()
            .len(),
        2
    );
}
