//! Browser incoming references (#925): JS boundaries, storage parity and
//! bounded work through the same lookup used by native transactions.

use super::tests::{fresh_persistent, reopen_persistent, scratch};
use super::*;
use js_sys::{Function, Reflect};
use std::collections::BTreeSet;
use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_test::*;

#[cfg(not(minigraf_browser_worker))]
wasm_bindgen_test_configure!(run_in_browser);
#[cfg(minigraf_browser_worker)]
wasm_bindgen_test_configure!(run_in_dedicated_worker);

const TARGET: &str = "abcdef01-2345-6789-abcd-ef0123456789";
const SOURCE: &str = "abcdef02-2345-6789-abcd-ef0123456789";
const UNKNOWN: &str = "00000000-0000-0000-0000-000000000000";

fn statement(verb: &str, attr: &str) -> String {
    format!("({verb} [[#uuid \"{SOURCE}\" {attr} #uuid \"{TARGET}\"]])")
}

fn field(value: &JsValue, name: &str) -> JsValue {
    Reflect::get(value, &name.into()).unwrap()
}

fn lookup(tx: &BrowserWriteTransaction, target: &str, links: u32, records: u32) -> JsValue {
    tx.incoming_refs(target.into(), links.into(), records.into())
        .unwrap()
}

fn links(out: &JsValue) -> BTreeSet<(String, String)> {
    assert_eq!(
        field(out, "status").as_string().as_deref(),
        Some("complete")
    );
    js_sys::Array::from(&field(out, "links"))
        .iter()
        .map(|link| {
            (
                field(&link, "source").as_string().unwrap(),
                field(&link, "attribute").as_string().unwrap(),
            )
        })
        .collect()
}

fn code<T>(result: Result<T, JsValue>, expected: &str) {
    let Err(error) = result else {
        panic!("expected {expected}")
    };
    let message = error.as_string().expect("coded error string");
    assert!(message.starts_with(&format!("[{expected}]")), "{message}");
}

/// Every numeric and nonnumeric boundary goes through generated glue. In
/// particular, typed f64/u32 arguments would silently coerce some of these.
#[wasm_bindgen_test]
async fn incoming_refs_js_budgets_and_precedence() {
    let db = scratch().await;
    let tx = db.begin_write().unwrap();
    tx.execute(&statement("transact", ":a")).unwrap();
    tx.execute(&statement("transact", ":b")).unwrap();
    let before = db.inner.borrow().fact_storage.current_tx_count();
    let sequence = db.inner.flush_sequence.get();
    let tx = JsValue::from(tx);
    Function::new_with_args(
        "tx,target,unknown,source",
        r#"
        function check(ok, message) { if (!ok) throw message; }
        function error(f, code) {
            try { f(); } catch (e) {
                check(String(e).startsWith('[' + code + ']'), String(e)); return;
            }
            throw 'expected ' + code;
        }
        function complete(out, n, records) {
            check(Object.getPrototypeOf(out) === Object.prototype, 'plain object');
            check(out.status === 'complete' && out.links.length === n, 'complete');
            check(out.recordsExamined === records, 'record count');
            check(!('budget' in out), 'no budget on complete');
            for (const link of out.links) check(link.source === source, 'canonical source');
        }
        function exhausted(out, budget, records) {
            check(out.status === 'exhausted' && out.budget === budget, 'exhausted');
            check(!('links' in out), 'no partial links');
            check(out.recordsExamined === records, 'exhausted count');
        }
        complete(tx.incomingRefs(target.toUpperCase(), 2, 2), 2, 2);
        exhausted(tx.incomingRefs(target, 1, 2), 'links', 2);
        exhausted(tx.incomingRefs(target, 2, 1), 'records', 1);
        exhausted(tx.incomingRefs(target, 0, 0), 'records', 0);
        exhausted(tx.incomingRefs(target, 0, 2), 'links', 2);
        complete(tx.incomingRefs(unknown, 0, 0), 0, 0);
        complete(tx.incomingRefs(unknown, -0, -0), 0, 0);
        complete(tx.incomingRefs(target, 0xffffffff, 0xffffffff), 2, 2);
        for (const bad of [-1, -0.5, 0.5, NaN, Infinity, -Infinity,
            0x100000000, Number.MAX_SAFE_INTEGER, Number.MAX_VALUE,
            '2', '', null, undefined, true, false, 2n, {}, [], new Number(2),
            { valueOf() { throw 'must not coerce'; } }]) {
            error(() => tx.incomingRefs(target, bad, 2), 'API-017');
            error(() => tx.incomingRefs(target, 2, bad), 'API-017');
        }
        error(() => tx.incomingRefs(target), 'API-017');
        for (const bad of ['invalid', '', null, undefined, 0, {}, Symbol('target')]) {
            error(() => tx.incomingRefs(bad, 2, 2), 'API-017');
        }
        complete(tx.incomingRefs(target, 2, 2), 2, 2);
        tx.execute('(transact [[:still-open :n 1]])');
        tx.rollback();
        error(() => tx.incomingRefs('invalid', -1, NaN), 'API-018');
        error(() => tx.incomingRefs(null, 'invalid', NaN), 'API-018');
        tx.free();
    "#,
    )
    .call4(
        &JsValue::NULL,
        &tx,
        &TARGET.into(),
        &UNKNOWN.into(),
        &SOURCE.into(),
    )
    .unwrap();
    assert_eq!(db.inner.borrow().fact_storage.current_tx_count(), before);
    assert_eq!(db.inner.flush_sequence.get(), sequence);
    let tx = db.begin_write().unwrap();
    assert!(links(&lookup(&tx, TARGET, 0, 0)).is_empty());
}

async fn lifecycle(db: BrowserDb, persistent: bool) {
    let tx = db.begin_write().unwrap();
    tx.execute(&statement("transact", ":a")).unwrap();
    assert_eq!(links(&lookup(&tx, TARGET, 1, 1)).len(), 1);
    code(db.query("(query [:find ?e :where [?e :a _]])"), "INT-001");
    let pending = tx.commit();
    code(
        tx.incoming_refs("invalid".into(), (-1).into(), f64::NAN.into()),
        "API-018",
    );
    JsFuture::from(pending).await.unwrap();
    code(
        tx.incoming_refs(TARGET.into(), 1.into(), 1.into()),
        "API-018",
    );
    let db = if persistent {
        reopen_persistent(db).await
    } else {
        db
    };
    let tx = db.begin_write().unwrap();
    assert_eq!(
        links(&lookup(&tx, TARGET, 1, 10)),
        BTreeSet::from([(SOURCE.into(), ":a".into())])
    );
    tx.execute(&statement("retract", ":a")).unwrap();
    assert!(links(&lookup(&tx, TARGET, 0, 10)).is_empty());
    tx.rollback().unwrap();
    code(
        tx.incoming_refs("invalid".into(), (-1).into(), f64::NAN.into()),
        "API-018",
    );
    let tx = db.begin_write().unwrap();
    assert_eq!(links(&lookup(&tx, TARGET, 1, 10)).len(), 1);
    db.close().unwrap();
    code(
        tx.incoming_refs("invalid".into(), (-1).into(), f64::NAN.into()),
        "API-018",
    );
    tx.rollback().unwrap();
}

#[wasm_bindgen_test]
async fn incoming_refs_in_memory_lifecycle() {
    lifecycle(BrowserDb::open_in_memory().unwrap(), false).await;
}

/// IndexedDB on the main thread, OPFS in the worker build.
#[wasm_bindgen_test]
async fn incoming_refs_persistent_reopen_and_lifecycle() {
    lifecycle(fresh_persistent("incoming-925-lifecycle").await, true).await;
}

#[wasm_bindgen_test]
async fn incoming_refs_after_failed_indexeddb_flush() {
    let name = "incoming-925-failed-flush";
    drop(super::tests::empty_store(name).await);
    let db = BrowserDb::open(name).await.unwrap();
    db.execute(statement("transact", ":a")).await.unwrap();
    db.inner.borrow().idb.as_ref().unwrap().db.close();
    code(db.execute(statement("transact", ":b")).await, "STG-048");
    assert!(db.inner.failed_flush.get().is_some());
    let tx = db.begin_write().unwrap();
    let sequence = db.inner.flush_sequence.get();
    let count = db.inner.borrow().fact_storage.current_tx_count();
    assert_eq!(links(&lookup(&tx, TARGET, 2, 10)).len(), 2);
    tx.execute(&statement("retract", ":a")).unwrap();
    assert_eq!(
        links(&lookup(&tx, TARGET, 1, 10)),
        BTreeSet::from([(SOURCE.into(), ":b".into())])
    );
    assert_eq!(db.inner.flush_sequence.get(), sequence);
    assert_eq!(db.inner.borrow().fact_storage.current_tx_count(), count);
    code(JsFuture::from(tx.commit()).await, "STG-046");
    code(
        tx.incoming_refs(TARGET.into(), 2.into(), 10.into()),
        "API-018",
    );
    db.close().unwrap();
    let db = BrowserDb::open(name).await.unwrap();
    let tx = db.begin_write().unwrap();
    assert_eq!(
        links(&lookup(&tx, TARGET, 1, 10)),
        BTreeSet::from([(SOURCE.into(), ":a".into())])
    );
}

fn compare(
    browser: &BrowserWriteTransaction,
    native: &mut crate::OwnedWriteTransaction,
    target: uuid::Uuid,
) {
    for (max_links, max_records) in [(0, 0), (0, 100), (1, 100), (100, 100)] {
        let b = lookup(
            browser,
            &target.to_string().to_uppercase(),
            max_links,
            max_records,
        );
        let n = native
            .incoming_refs(
                target,
                crate::IncomingRefLimits::new(max_links as usize, max_records as usize),
            )
            .unwrap();
        assert!(field(&b, "recordsExamined").as_f64().unwrap() <= f64::from(max_records));
        match n {
            crate::IncomingRefs::Complete {
                links: expected, ..
            } => {
                let expected = expected
                    .into_iter()
                    .map(|l| (l.source.to_string(), l.attribute))
                    .collect();
                assert_eq!(links(&b), expected);
            }
            crate::IncomingRefs::Exhausted { budget, .. } => {
                assert_eq!(
                    field(&b, "status").as_string().as_deref(),
                    Some("exhausted")
                );
                let expected = match budget {
                    crate::IncomingRefBudget::Links => "links",
                    crate::IncomingRefBudget::Records => "records",
                };
                assert_eq!(field(&b, "budget").as_string().as_deref(), Some(expected));
                assert!(!Reflect::has(&b, &"links".into()).unwrap());
            }
        }
    }
}

#[wasm_bindgen_test]
async fn incoming_refs_matches_owned_transaction() {
    let target = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b":target");
    let sequences = [
        vec![format!(
            r#"(transact [[#uuid "{SOURCE}" :a #uuid "{target}"]
            [#uuid "{SOURCE}" :b #uuid "{target}"]
            [:alias :a :target] [:string :a "{target}"] [:set :a #{{#uuid "{target}"}}]
            [#uuid "{target}" :self #uuid "{target}"]
            [:future :a #uuid "{target}" {{:valid-from "2090-01-01T00:00:00Z"}}]
            [:expired :a #uuid "{target}" {{:valid-from "2000-01-01T00:00:00Z" :valid-to "2001-01-01T00:00:00Z"}}]])"#
        )],
        vec![
            format!(r#"(retract [[#uuid "{SOURCE}" :a #uuid "{target}"]])"#),
            format!(r#"(transact [[#uuid "{SOURCE}" :a #uuid "{target}"]])"#),
            format!(
                r#"(transact [[:rejected :a #uuid "{target}" {{:valid-from "2020-01-01T00:00:00Z"}}]
                [:rejected :a #uuid "{target}" {{:valid-from "2021-01-01T00:00:00Z"}}]])"#
            ),
            format!(r#"(retract [[#uuid "{SOURCE}" :b #uuid "{target}"]])"#),
        ],
        vec![format!(
            r#"(transact [[:rolled-back :a #uuid "{target}"]])"#
        )],
        vec![],
    ];
    let browser = scratch().await;
    let native = crate::Minigraf::in_memory().unwrap();
    for (i, statements) in sequences.iter().enumerate() {
        let b = browser.begin_write().unwrap();
        let mut n = native.begin_write_owned().unwrap();
        compare(&b, &mut n, target);
        for stmt in statements {
            let br = b.execute(stmt);
            let nr = n.execute(stmt);
            assert_eq!(br.is_ok(), nr.is_ok());
            if let Err(e) = nr {
                code(br, e.code());
            }
            compare(&b, &mut n, target);
            compare(&b, &mut n, uuid::Uuid::nil());
        }
        if i == 2 {
            b.rollback().unwrap();
            n.rollback();
        } else {
            JsFuture::from(b.commit()).await.unwrap();
            n.commit().unwrap();
        }
        browser.checkpoint().await.unwrap();
        native.checkpoint().unwrap();
        let b = browser.begin_write().unwrap();
        let mut n = native.begin_write_owned().unwrap();
        compare(&b, &mut n, target);
    }
}

#[wasm_bindgen_test]
async fn incoming_refs_unrelated_growth_is_bounded() {
    use std::fmt::Write;
    for committed in [false, true] {
        let mut baseline = None;
        for unrelated in [0, 10_000] {
            let db = scratch().await;
            let tx = db.begin_write().unwrap();
            tx.execute(&statement("transact", ":a")).unwrap();
            tx.execute(&statement("transact", ":b")).unwrap();
            if unrelated > 0 {
                let mut stmt = String::from("(transact [");
                for i in 0..unrelated {
                    let value = match i % 3 {
                        0 => i.to_string(),
                        1 => ":other".into(),
                        _ => format!("#uuid \"{UNKNOWN}\""),
                    };
                    write!(stmt, "[:e{i} :unrelated {value}]").unwrap();
                }
                stmt.push_str("])");
                tx.execute(&stmt).unwrap();
            }
            let tx = if committed {
                JsFuture::from(tx.commit()).await.unwrap();
                db.checkpoint().await.unwrap();
                db.begin_write().unwrap()
            } else {
                tx
            };
            // Reset after fixture writes; the first lookup may not build an index.
            for _ in 0..2 {
                crate::incoming::enumeration();
                let out = lookup(&tx, TARGET, 2, 2);
                let (enumerated, ends) = crate::incoming::enumeration();
                assert_eq!(links(&out).len(), 2);
                let records = field(&out, "recordsExamined").as_f64().unwrap();
                assert_eq!(
                    (records, enumerated),
                    *baseline.get_or_insert((records, enumerated))
                );
                assert_eq!(enumerated, 2);
                // The committed prefix may touch one following nonmatching key.
                assert!(ends <= usize::from(committed));
            }
            for cap in 0..2 {
                crate::incoming::enumeration();
                let out = lookup(&tx, TARGET, 2, cap);
                let (enumerated, ends) = crate::incoming::enumeration();
                assert_eq!(
                    field(&out, "budget").as_string().as_deref(),
                    Some("records")
                );
                assert_eq!(
                    field(&out, "recordsExamined").as_f64(),
                    Some(f64::from(cap))
                );
                assert_eq!(enumerated, cap as usize);
                assert!(ends <= usize::from(committed));
            }
        }
    }
}
