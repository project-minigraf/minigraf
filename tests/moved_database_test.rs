#![cfg(all(unix, not(target_arch = "wasm32")))]
//! The database file is moved, and another takes its path, while it is open.

use minigraf::{Minigraf, MinigrafError, OpenOptions, QueryResult};
use std::path::{Path, PathBuf};

/// A close keeps the WAL, as a crash does.
fn open(path: &Path) -> Minigraf {
    OpenOptions::new()
        .wal_checkpoint_threshold(usize::MAX)
        .path(path)
        .open()
        .unwrap()
}

fn attributes(path: &Path) -> usize {
    count(&open(path))
}

fn count(db: &Minigraf) -> usize {
    match db.execute("(query [:find ?a :where [:x ?a ?v]])").unwrap() {
        QueryResult::QueryResults { results, .. } => results.len(),
        _ => panic!("expected query results"),
    }
}

fn code<T>(result: Result<T, MinigrafError>) -> String {
    match result {
        Ok(_) => "accepted".to_string(),
        Err(e) => e.code().to_string(),
    }
}

struct Dirs {
    _root: tempfile::TempDir,
    current: PathBuf,
    previous: PathBuf,
    next: PathBuf,
    next_wal: Vec<u8>,
}

impl Dirs {
    /// `next` holds a database whose only transaction is in its WAL.
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let [current, previous, next] =
            ["current", "previous", "next"].map(|name| root.path().join(name));
        std::fs::create_dir(&current).unwrap();
        std::fs::create_dir(&next).unwrap();
        open(&next.join("app.graph"))
            .execute("(transact [[:x :next 1]])")
            .unwrap();
        let next_wal = std::fs::read(next.join("app.graph.wal")).unwrap();
        Dirs {
            _root: root,
            current,
            previous,
            next,
            next_wal,
        }
    }

    fn swap(&self) {
        std::fs::rename(&self.current, &self.previous).unwrap();
        std::fs::rename(&self.next, &self.current).unwrap();
    }

    fn assert_next_is_intact(&self) {
        let wal = std::fs::read(self.current.join("app.graph.wal")).unwrap();
        assert!(wal == self.next_wal, "the other database's WAL changed");
        assert_eq!(attributes(&self.current.join("app.graph")), 1);
    }
}

#[test]
fn checkpoint_keeps_the_wal_of_a_database_that_took_the_path() {
    let dirs = Dirs::new();
    let db = open(&dirs.current.join("app.graph"));
    dirs.swap();

    assert_eq!(code(db.checkpoint()), "WAL-008");
    drop(db);
    dirs.assert_next_is_intact();
}

#[test]
fn first_write_is_refused_until_the_file_is_back() {
    let dirs = Dirs::new();
    let db = open(&dirs.current.join("app.graph"));
    dirs.swap();

    assert_eq!(code(db.execute("(transact [[:x :a 1]])")), "WAL-008");
    dirs.assert_next_is_intact();

    std::fs::rename(&dirs.current, &dirs.next).unwrap();
    assert_eq!(code(db.execute("(transact [[:x :a 1]])")), "WAL-008");
    std::fs::rename(&dirs.previous, &dirs.current).unwrap();
    db.execute("(transact [[:x :b 2]])").unwrap();
    db.checkpoint().unwrap();
    drop(db);
    assert_eq!(attributes(&dirs.current.join("app.graph")), 1);
}

#[test]
fn an_open_wal_keeps_taking_writes_after_the_move() {
    let dirs = Dirs::new();
    let db = open(&dirs.current.join("app.graph"));
    db.execute("(transact [[:x :a 1]])").unwrap();
    dirs.swap();

    db.execute("(transact [[:x :b 2]])").unwrap();
    assert_eq!(code(db.checkpoint()), "WAL-008");
    db.execute("(transact [[:x :c 3]])").unwrap();
    drop(db);
    dirs.assert_next_is_intact();
    assert_eq!(attributes(&dirs.previous.join("app.graph")), 3);
}

#[test]
fn checkpoint_keeps_the_wal_behind_a_retargeted_symlink() {
    let dirs = Dirs::new();
    let link = dirs.current.with_file_name("link");
    std::os::unix::fs::symlink(&dirs.current, &link).unwrap();
    let db = open(&link.join("app.graph"));
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&dirs.next, &link).unwrap();

    assert_eq!(code(db.checkpoint()), "WAL-008");
    drop(db);
    let wal = std::fs::read(dirs.next.join("app.graph.wal")).unwrap();
    assert!(wal == dirs.next_wal, "the other database's WAL changed");
    assert_eq!(attributes(&dirs.next.join("app.graph")), 1);
}

#[test]
fn a_write_is_committed_if_its_automatic_checkpoint_is_refused() {
    let dirs = Dirs::new();
    let db = OpenOptions::new()
        .wal_checkpoint_threshold(2)
        .path(dirs.current.join("app.graph"))
        .open()
        .unwrap();
    db.execute("(transact [[:x :a 1]])").unwrap();
    dirs.swap();

    assert_eq!(code(db.execute("(transact [[:x :b 2]])")), "WAL-008");
    assert_eq!(count(&db), 2);
    drop(db);
    dirs.assert_next_is_intact();
    assert_eq!(attributes(&dirs.previous.join("app.graph")), 2);
}

#[test]
fn a_large_transaction_is_refused_before_it_touches_the_other_wal() {
    let dirs = Dirs::new();
    let db = OpenOptions::new()
        .transaction_chunk_facts(2)
        .path(dirs.current.join("app.graph"))
        .open()
        .unwrap();
    dirs.swap();

    let write = db.execute("(transact [[:x :a 1] [:x :b 2] [:x :c 3]])");
    assert_eq!(code(write), "WAL-008");
    drop(db);
    dirs.assert_next_is_intact();
    assert_eq!(attributes(&dirs.previous.join("app.graph")), 0);
}

#[test]
fn a_large_transaction_is_committed_if_its_wal_cannot_be_deleted() {
    let dirs = Dirs::new();
    let db = OpenOptions::new()
        .transaction_chunk_facts(2)
        .path(dirs.current.join("app.graph"))
        .open()
        .unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:x :a 1] [:x :b 2] [:x :c 3]])")
        .unwrap();
    dirs.swap();

    assert_eq!(code(tx.commit()), "WAL-008");
    assert_eq!(count(&db), 3);
    drop(db);
    dirs.assert_next_is_intact();
    assert_eq!(attributes(&dirs.previous.join("app.graph")), 3);
}
