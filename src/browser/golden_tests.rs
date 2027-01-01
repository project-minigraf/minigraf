use super::{BrowserDb, IndexedDbBackend};
use crate::storage::PAGE_SIZE;
use serde_json::Value as Json;
use wasm_bindgen_test::*;

async fn check_manifest(db: &BrowserDb, manifest: &Json) {
    assert_eq!(
        db.inner.borrow().fact_storage.current_tx_count(),
        manifest["tx_count"].as_u64().unwrap()
    );
    assert!(db.inner.borrow().pfs.verify().unwrap().problems.is_empty());
    for query in manifest["queries"].as_array().unwrap() {
        let result = db
            .execute(query["query"].as_str().unwrap().to_owned())
            .await
            .unwrap();
        let result: Json = serde_json::from_str(&result).unwrap();
        let mut got: Vec<String> = result["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(Json::to_string)
            .collect();
        let mut expected: Vec<String> = query["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let cells: Vec<Json> = row
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|cell| {
                        let text = cell.as_str().unwrap();
                        if text.starts_with(':') {
                            Json::String(text.to_owned())
                        } else if text == "nil" {
                            Json::Null
                        } else {
                            serde_json::from_str(text).unwrap()
                        }
                    })
                    .collect();
                Json::Array(cells).to_string()
            })
            .collect();
        got.sort();
        expected.sort();
        assert_eq!(got, expected, "{}", query["name"].as_str().unwrap());
    }
}

#[wasm_bindgen_test]
async fn golden_v7_2_0_12_indexeddb_migration_reopen() {
    let fixtures: &[(&[u8], &str)] = &[
        (
            include_bytes!("../../tests/golden/v7_2_0_12_basic.graph"),
            include_str!("../../tests/golden/v7_2_0_12_basic.json"),
        ),
        (
            include_bytes!("../../tests/golden/v7_2_0_12_multivalue.graph"),
            include_str!("../../tests/golden/v7_2_0_12_multivalue.json"),
        ),
    ];
    for (bytes, manifest) in fixtures {
        let manifest: Json = serde_json::from_str(manifest).unwrap();
        let name = format!(
            "golden-936-{}-{}-{}",
            manifest["file"].as_str().unwrap(),
            js_sys::Date::now(),
            js_sys::Math::random()
        );
        let idb = IndexedDbBackend::open(&name).await.unwrap();
        let pages = bytes
            .chunks(PAGE_SIZE)
            .enumerate()
            .map(|(i, page)| (i as u64, page.to_vec()))
            .collect();
        idb.write_pages(pages, vec![]).await.unwrap();
        let seeded = idb.load_all_pages().await.unwrap();
        assert_eq!(&seeded[&0][4..8], &7u32.to_le_bytes());

        let db = BrowserDb::open(&name).await.unwrap();
        check_manifest(&db, &manifest).await;
        db.close().unwrap();
        let migrated = idb.load_all_pages().await.unwrap();
        assert!([0, 1].iter().any(|slot| {
            migrated.get(slot).is_some_and(|page| {
                &page[..4] == b"MGRF" && page[4..8] == 8u32.to_le_bytes() && &page[8..12] == b"META"
            })
        }));
        idb.db.close();

        let db = BrowserDb::open(&name).await.unwrap();
        check_manifest(&db, &manifest).await;
        db.close().unwrap();
    }
}

/// #1055: an empty v2.x database that was never checkpointed is one page long.
#[wasm_bindgen_test]
async fn one_page_v7_file_exports_and_reopens() {
    let page = include_bytes!("../../tests/golden/v7_2_0_12_uncheckpointed.graph");
    let name = format!(
        "one-page-{}-{}",
        js_sys::Date::now(),
        js_sys::Math::random()
    );
    let idb = IndexedDbBackend::open(&name).await.unwrap();
    idb.write_pages(vec![(0, page.to_vec())], vec![])
        .await
        .unwrap();
    idb.db.close();
    for _ in 0..2 {
        let db = BrowserDb::open(&name).await.unwrap();
        assert!(db.inner.borrow().pfs.verify().unwrap().problems.is_empty());
        db.export_graph().unwrap();
        db.close().unwrap();
    }

    let db = super::tests::scratch().await;
    db.import_graph(js_sys::Uint8Array::from(&page[..]))
        .await
        .unwrap();
    db.execute("(transact [[:a :n 1]])".into()).await.unwrap();
    assert_eq!(db.inner.borrow().fact_storage.current_tx_count(), 1);
    db.export_graph().unwrap();
    db.close().unwrap();
}
