//! `BrowserCursor.snapshotVersion` and `BrowserWriteTransaction.commitWithVersion`
//! (#1031). The numbers' meaning is core's (`tests/snapshot_version_test.rs`);
//! these check what the browser adds. Flush outcomes are in `flush_tests`.

use super::tests::{fresh_persistent, reopen_persistent, scratch};
use super::*;
use js_sys::{Function, Promise};
use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_test::*;

#[cfg(not(minigraf_browser_worker))]
wasm_bindgen_test_configure!(run_in_browser);
#[cfg(minigraf_browser_worker)]
wasm_bindgen_test_configure!(run_in_dedicated_worker);

const NUMBERS: &str = "(query [:find ?n :where [?e :n ?n] :order-by [?n :asc]])";

fn code<T>(result: Result<T, JsValue>, expected: &str) {
    let Err(e) = result else {
        panic!("expected {expected}")
    };
    let message = js_text(&e);
    assert!(message.starts_with(&format!("[{expected}]")), "{message}");
}

/// Run `body` as JavaScript with `x`, so the call goes through the glue.
fn js(x: &JsValue, body: &str) -> JsValue {
    Function::new_with_args("x", body)
        .call1(&JsValue::NULL, x)
        .unwrap()
}

/// `typeof` and decimal text, which no rounding can hide.
fn described(value: &JsValue) -> String {
    js(value, "return typeof x + ' ' + String(x)")
        .as_string()
        .unwrap()
}

async fn commit(tx: &BrowserWriteTransaction) -> Result<JsValue, JsValue> {
    JsFuture::from(tx.commit_with_version()).await
}

/// Commit one fact `[:e<n> :n <n>]` and return its described version.
async fn put(db: &BrowserDb, n: u32) -> String {
    let tx = db.begin_write().unwrap();
    tx.execute(&format!("(transact [[:e{n} :n {n}]])")).unwrap();
    described(&commit(&tx).await.unwrap())
}

fn drain(cursor: &mut BrowserCursor) -> String {
    let mut out = String::new();
    while let Some(batch) = cursor.next_batch(1).unwrap() {
        out.push_str(&batch);
    }
    out
}

#[wasm_bindgen_test]
async fn a_cursor_keeps_the_version_it_opened_at() {
    let db = scratch().await;
    let empty = db.query(NUMBERS).unwrap();
    let prepared = db.prepare(NUMBERS).unwrap();
    assert_eq!(put(&db, 1).await, "bigint 1");
    assert_eq!(put(&db, 2).await, "bigint 2");

    let mut direct = db.query(NUMBERS).unwrap();
    let mut late = prepared.query(JsValue::UNDEFINED).unwrap();
    assert_eq!(direct.snapshot_version().unwrap(), 2, "before any batch");
    assert_eq!(put(&db, 3).await, "bigint 3");
    assert_eq!(direct.next_batch(1).unwrap().unwrap(), "[[1]]");
    assert_eq!(direct.snapshot_version().unwrap(), 2, "between batches");
    assert_eq!(drain(&mut direct), "[[2]]", "the lookup moved nothing");
    assert_eq!(
        direct.snapshot_version().unwrap(),
        2,
        "after the last batch"
    );

    assert_eq!(drain(&mut late), "[[1]][[2]]");
    assert_eq!(
        late.snapshot_version().unwrap(),
        2,
        "first asked at the end"
    );
    let again = prepared.query(JsValue::UNDEFINED).unwrap();
    assert_eq!(again.snapshot_version().unwrap(), 3);
    assert_eq!(empty.snapshot_version().unwrap(), 0);
}

#[wasm_bindgen_test]
async fn filters_and_empty_answers_do_not_change_the_version() {
    let db = scratch().await;
    put(&db, 1).await;
    put(&db, 2).await;
    for (query, rows) in [
        ("(query [:find ?n :as-of 1 :where [?e :n ?n]])", "[[1]]"),
        (
            r#"(query [:find ?n :valid-at "2000-01-01T00:00:00Z" :where [?e :n ?n]])"#,
            "",
        ),
        ("(query [:find ?n :where [?e :absent ?n]])", ""),
    ] {
        let mut cursor = db.query(query).unwrap();
        assert_eq!(drain(&mut cursor), rows, "{query}");
        assert_eq!(cursor.snapshot_version().unwrap(), 2, "{query}");
    }
}

#[wasm_bindgen_test]
async fn only_commits_that_record_facts_have_a_version() {
    let db = scratch().await;
    assert_eq!(put(&db, 1).await, "bigint 1");

    let empty = db.begin_write().unwrap();
    assert!(commit(&empty).await.unwrap().is_undefined());
    let reads = db.begin_write().unwrap();
    reads.execute(NUMBERS).unwrap();
    assert!(commit(&reads).await.unwrap().is_undefined());
    code(commit(&reads).await, "API-018");

    let absent = db.begin_write().unwrap();
    absent.execute("(retract [[:nobody :n 9]])").unwrap();
    assert_eq!(described(&commit(&absent).await.unwrap()), "bigint 2");
    assert_eq!(db.query(NUMBERS).unwrap().snapshot_version().unwrap(), 2);

    let plain = db.begin_write().unwrap();
    plain.execute("(transact [[:e3 :n 3]])").unwrap();
    let resolved = JsFuture::from(plain.commit()).await.unwrap();
    assert!(
        resolved.is_undefined(),
        "commit() still resolves to nothing"
    );
}

#[wasm_bindgen_test]
async fn a_refused_commit_has_no_version_and_publishes_nothing() {
    let db = scratch().await;
    put(&db, 1).await;
    let tx = db.begin_write().unwrap();
    tx.execute("(transact [[:e2 :n 2]])").unwrap();
    let soon = crate::graph::types::tx_id_now().saturating_add(20);
    for f in &mut tx.staged.borrow_mut().as_mut().unwrap().pending_facts {
        f.valid_to = soon.cast_signed();
    }
    while crate::graph::types::tx_id_now() <= soon {}
    code(commit(&tx).await, "API-019");
    assert_eq!(db.query(NUMBERS).unwrap().snapshot_version().unwrap(), 1);
}

#[wasm_bindgen_test]
async fn versions_keep_all_64_bits_in_javascript() {
    let db = scratch().await;
    let zero = JsValue::from(db.query(NUMBERS).unwrap());
    let version = "return x.snapshotVersion()";
    assert_eq!(described(&js(&zero, version)), "bigint 0");
    for (n, want) in [
        ((1u64 << 53) + 1, "bigint 9007199254740993"),
        ((1u64 << 63) + 1, "bigint 9223372036854775809"),
        (u64::MAX, "bigint 18446744073709551615"),
    ] {
        db.inner
            .borrow()
            .fact_storage
            .restore_tx_counter_from(n - 1);
        let tx = db.begin_write().unwrap();
        tx.execute("(transact [[:e1 :n 1]])").unwrap();
        let promise = js(&JsValue::from(tx), "return x.commitWithVersion()");
        let committed = JsFuture::from(promise.unchecked_into::<Promise>())
            .await
            .unwrap();
        assert_eq!(described(&committed), want);
        let cursor = JsValue::from(db.query(NUMBERS).unwrap());
        assert_eq!(described(&js(&cursor, version)), want);
    }
}

#[wasm_bindgen_test]
async fn writes_after_the_last_version_are_refused() {
    let db = scratch().await;
    put(&db, 1).await;
    db.inner
        .borrow()
        .fact_storage
        .restore_tx_counter_from(u64::MAX);
    let write = "(transact [[:e2 :n 2]])";
    code(db.execute(write.to_string()).await, "INT-048");
    let tx = db.begin_write().unwrap();
    tx.execute(write).unwrap();
    code(commit(&tx).await, "INT-048");
    db.begin_write().unwrap().rollback().unwrap();
    assert_eq!(db.inner.borrow().fact_storage.current_tx_count(), u64::MAX);
    let mut cursor = db.query(NUMBERS).unwrap();
    assert_eq!(cursor.snapshot_version().unwrap(), 1);
    assert_eq!(drain(&mut cursor), "[[1]]");
}

#[wasm_bindgen_test]
async fn numbers_that_recorded_nothing_are_skipped() {
    let db = fresh_persistent("minigraf-test-version-gap").await;
    put(&db, 1).await;
    db.inner.borrow().fact_storage.allocate_tx_count().unwrap();
    assert_eq!(db.query(NUMBERS).unwrap().snapshot_version().unwrap(), 1);
    assert_eq!(put(&db, 3).await, "bigint 3");
    db.inner.borrow().fact_storage.allocate_tx_count().unwrap();
    {
        let mut inner = db.inner.borrow_mut();
        inner.pfs.mark_dirty();
        inner.pfs.save().unwrap();
    }
    db.checkpoint().await.unwrap();
    let db = reopen_persistent(db).await;
    assert_eq!(db.inner.borrow().fact_storage.current_tx_count(), 4);
    assert_eq!(db.query(NUMBERS).unwrap().snapshot_version().unwrap(), 3);
}

#[wasm_bindgen_test]
async fn closed_cursors_have_no_version() {
    let db = scratch().await;
    put(&db, 1).await;
    let mut closed = db.query(NUMBERS).unwrap();
    assert_eq!(closed.snapshot_version().unwrap(), 1);
    closed.close();
    code(closed.snapshot_version(), "API-018");
    assert!(closed.next_batch(1).unwrap().is_none(), "as before");

    let open = db.query(NUMBERS).unwrap();
    let tx = db.begin_write().unwrap();
    assert_eq!(
        open.snapshot_version().unwrap(),
        1,
        "earlier cursors stay readable during a transaction"
    );
    tx.rollback().unwrap();
    db.close().unwrap();
    code(open.snapshot_version(), "API-018");
}

/// Memory and IndexedDB imports leave earlier cursors readable, but their
/// numbers belong to the replaced history.
#[wasm_bindgen_test]
async fn an_import_ends_the_versions_of_earlier_cursors() {
    let other = BrowserDb::open_in_memory().unwrap();
    for n in 10..15 {
        put(&other, n).await;
    }
    let image = other.export_graph().unwrap();

    let name = format!("version-{}-{}", js_sys::Date::now(), js_sys::Math::random());
    let indexeddb = BrowserDb::open(&name).await.unwrap();
    for db in [BrowserDb::open_in_memory().unwrap(), indexeddb] {
        put(&db, 1).await;
        let mut resolved = db.query(NUMBERS).unwrap();
        let mut unresolved = db.query(NUMBERS).unwrap();
        assert_eq!(resolved.snapshot_version().unwrap(), 1);

        assert!(
            db.import_graph(js_sys::Uint8Array::new_with_length(1))
                .await
                .is_err()
        );
        assert_eq!(
            resolved.snapshot_version().unwrap(),
            1,
            "a refused import replaces nothing"
        );

        db.import_graph(image.clone()).await.unwrap();
        for cursor in [&mut resolved, &mut unresolved] {
            code(cursor.snapshot_version(), "API-018");
            assert_eq!(drain(cursor), "[[1]]", "rows stay readable");
        }
        assert_eq!(db.query(NUMBERS).unwrap().snapshot_version().unwrap(), 5);
        let fresh = db.prepare(NUMBERS).unwrap();
        let cursor = fresh.query(JsValue::UNDEFINED).unwrap();
        assert_eq!(cursor.snapshot_version().unwrap(), 5);
    }
}

#[wasm_bindgen_test]
async fn a_failed_lookup_leaves_the_rows_and_can_be_retried() {
    let db = BrowserDb::open_in_memory().unwrap();
    put(&db, 1).await;
    put(&db, 2).await;
    let mut cursor = db.query(NUMBERS).unwrap();
    assert_eq!(cursor.next_batch(1).unwrap().unwrap(), "[[1]]");

    let pages: Vec<(u64, Vec<u8>)> = db.inner.borrow().pfs.with_backend(|b| {
        buffer_page_ids(b)
            .map(|id| (id, b.read_page(id).unwrap()))
            .collect()
    });
    db.inner.borrow_mut().pfs.with_backend_mut(|b| {
        b.release(pages.iter().map(|(id, _)| *id).collect::<Vec<_>>());
    });
    code(cursor.snapshot_version(), "INT-052");
    db.inner.borrow_mut().pfs.with_backend_mut(|b| {
        for (id, page) in &pages {
            b.write_page(*id, page).unwrap();
        }
    });
    assert_eq!(cursor.snapshot_version().unwrap(), 2);
    assert_eq!(drain(&mut cursor), "[[2]]");
}

#[wasm_bindgen_test]
async fn a_function_asking_its_own_running_cursor_fails_the_query() {
    let db = scratch().await;
    put(&db, 1).await;
    let state = JsValue::from(js_sys::Object::new());
    let asks = js(
        &state,
        "return () => { x.cursor.snapshotVersion(); return true; }",
    );
    db.register_predicate("asks?", asks.unchecked_into())
        .unwrap();
    let cursor = db
        .query("(query [:find ?n :where [?e :n ?n] [(asks? ?n)]])")
        .unwrap();
    js_sys::Reflect::set(&state, &"cursor".into(), &cursor.into()).unwrap();
    let error = js(
        &state,
        "try { x.cursor.nextBatch(1); return 'no error'; } catch (e) { return String(e); }",
    );
    let error = error.as_string().unwrap();
    assert!(error.starts_with("[QRY-014]"), "{error}");
    let version = js(&state, "return x.cursor.snapshotVersion()");
    assert_eq!(described(&version), "bigint 1", "usable afterwards");
}
