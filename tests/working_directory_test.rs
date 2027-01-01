#![cfg(not(target_arch = "wasm32"))]
//! Alone in its file: the working directory belongs to the whole process.

use minigraf::{LogWriter, Minigraf, OpenOptions, QueryResult};
use std::path::Path;

/// A close keeps the WAL, as a crash does.
fn open(path: &Path) -> Minigraf {
    OpenOptions::new()
        .wal_checkpoint_threshold(usize::MAX)
        .path(path)
        .open()
        .unwrap()
}

fn rows(path: &Path) -> usize {
    match open(path)
        .execute("(query [:find ?a :where [:x ?a ?v]])")
        .unwrap()
    {
        QueryResult::QueryResults { results, .. } => results.len(),
        _ => panic!("expected query results"),
    }
}

#[test]
fn files_stay_in_place_after_a_directory_change() {
    let root = tempfile::tempdir().unwrap();
    let start = std::env::current_dir().unwrap();
    let (here, there) = (root.path().join("here"), root.path().join("there"));
    std::fs::create_dir(&here).unwrap();
    std::fs::create_dir(&there).unwrap();
    let wal = here.join("app.graph.wal");

    let other = there.join("app.graph");
    open(&other).execute("(transact [[:x :other 1]])").unwrap();
    let other_wal = there.join("app.graph.wal");
    let other_bytes = std::fs::read(&other_wal).unwrap();

    std::env::set_current_dir(&here).unwrap();
    let db = open(Path::new("app.graph"));
    let built = LogWriter::create("built.graph", OpenOptions::new()).unwrap();
    std::env::set_current_dir(&there).unwrap();

    std::fs::write("built.graph.partial", "other").unwrap();
    built.finish().unwrap();
    assert!(here.join("built.graph").exists());
    assert!(!there.join("built.graph").exists());
    assert_eq!(std::fs::read("built.graph.partial").unwrap(), b"other");

    db.execute("(transact [[:x :first 1]])").unwrap();
    assert!(wal.exists());
    db.checkpoint().unwrap();
    assert!(!wal.exists());
    db.execute("(transact [[:x :second 2]])").unwrap();
    drop(db);
    std::env::set_current_dir(start).unwrap();

    assert!(std::fs::read(&other_wal).unwrap() == other_bytes);
    assert_eq!(rows(&here.join("app.graph")), 2);
    assert_eq!(rows(&other), 1);
}
