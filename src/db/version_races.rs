use super::*;
use std::cell::RefCell;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Point {
    Waiting,
    Ready,
    Allocated,
    Synced,
    Published,
    Selecting,
    Selected,
}
use Point::*;

const TIMEOUT: Duration = Duration::from_secs(15);

struct Hook {
    reached: Sender<Point>,
    resume: Receiver<()>,
}

thread_local! {
    static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

pub(crate) fn pause(point: Point) {
    HOOK.with_borrow(|hook| {
        if let Some(hook) = hook {
            hook.reached.send(point).unwrap();
            hook.resume.recv_timeout(TIMEOUT).unwrap();
        }
    });
}

struct Worker<T> {
    reached: Receiver<Point>,
    resume: Sender<()>,
    thread: JoinHandle<T>,
}

impl<T: Send + 'static> Worker<T> {
    fn start(db: &Minigraf, run: impl FnOnce(Minigraf) -> T + Send + 'static) -> Self {
        let db = db.clone();
        let (notify, reached) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        let thread = thread::spawn(move || {
            HOOK.set(Some(Hook {
                reached: notify,
                resume: wait,
            }));
            run(db)
        });
        Self {
            reached,
            resume,
            thread,
        }
    }

    fn expect(&self, point: Point) {
        assert_eq!(self.reached.recv_timeout(TIMEOUT).unwrap(), point);
    }

    fn resume(&self) {
        self.resume.send(()).unwrap();
    }

    fn finish(self) -> T {
        self.resume();
        self.thread.join().unwrap()
    }
}

const QUERY: &str = r#"(query [:find ?v :valid-at "9999-12-31" :where [?e :n ?v] :order-by [?v]])"#;
const WRITE: &str = "(transact [[:item :n 2] [:item :n 3]])";

fn read(cursor: Cursor) -> (u64, Vec<i64>) {
    let version = cursor.snapshot_version().unwrap();
    let values = cursor
        .map(|row| match row.unwrap().as_slice() {
            [Value::Integer(n)] => *n,
            _ => panic!("expected one integer"),
        })
        .collect();
    (version, values)
}

fn query(db: &Minigraf) -> (u64, Vec<i64>) {
    read(db.query(QUERY).unwrap())
}

fn commit(db: &Minigraf) -> u64 {
    let mut tx = db.begin_write().unwrap();
    tx.execute(WRITE).unwrap();
    tx.commit_with_version().unwrap().unwrap()
}

fn publication(chunk: usize) {
    let dir = tempfile::tempdir().unwrap();
    let db = OpenOptions::new()
        .synchronous(SyncMode::Full)
        .transaction_chunk_facts(chunk)
        .path(dir.path().join("publication.graph"))
        .open()
        .unwrap();
    db.execute("(transact [[:item :n 1]])").unwrap();
    let writer = Worker::start(&db, |db| commit(&db));
    writer.expect(if chunk == 1 { Synced } else { Allocated });
    assert_eq!(db.current_tx_count(), 2);
    assert_eq!(query(&db), (1, vec![1]));
    writer.resume();
    writer.expect(Published);
    let published = query(&db);
    assert_eq!(published, (2, vec![1, 2, 3]));
    assert_eq!(writer.finish(), published.0);
}

#[test]
fn ordinary_publication_precedes_return() {
    publication(10);
}

#[test]
fn large_publication_follows_final_sync() {
    publication(1);
}

fn seeded() -> Minigraf {
    let db = Minigraf::in_memory().unwrap();
    db.execute("(transact [[:item :n 1]])").unwrap();
    db
}

#[test]
fn published_before_selection() {
    let db = seeded();
    let reader = Worker::start(&db, |db| query(&db));
    reader.expect(Selecting);
    assert_eq!(commit(&db), 2);
    reader.resume();
    reader.expect(Selected);
    assert_eq!(reader.finish(), (2, vec![1, 2, 3]));
}

fn published_after_selection(older_first: bool) {
    let db = seeded();
    let reader = Worker::start(&db, |db| query(&db));
    reader.expect(Selecting);
    reader.resume();
    reader.expect(Selected);
    assert_eq!(commit(&db), 2);
    let newer = Worker::start(&db, |db| query(&db));
    newer.expect(Selecting);
    newer.resume();
    newer.expect(Selected);
    let (old, new) = if older_first {
        (reader.finish(), newer.finish())
    } else {
        let new = newer.finish();
        (reader.finish(), new)
    };
    assert_eq!(old, (1, vec![1]));
    assert_eq!(new, (2, vec![1, 2, 3]));
}

#[test]
fn older_read_finishes_first() {
    published_after_selection(true);
}

#[test]
fn older_read_finishes_last() {
    published_after_selection(false);
}

#[test]
fn contending_writers_markers_match_receipts() {
    let db = Minigraf::in_memory().unwrap();
    let owned = Worker::start(&db, |db| {
        let mut tx = db.begin_write_owned().unwrap();
        tx.execute("(transact [[:item :n 1]])").unwrap();
        pause(Ready);
        tx.commit_with_version().unwrap().unwrap()
    });
    owned.expect(Ready);
    let borrowed = Worker::start(&db, |db| {
        let mut tx = db.begin_write().unwrap();
        tx.execute("(transact [[:item :n 2]])").unwrap();
        pause(Ready);
        tx.commit_with_version().unwrap().unwrap()
    });
    borrowed.expect(Waiting);
    borrowed.resume();
    let before = query(&db);
    let finish = |writer: Worker<u64>| {
        writer.resume();
        writer.expect(Allocated);
        writer.resume();
        writer.expect(Published);
        writer.finish()
    };
    let first = finish(owned);
    borrowed.expect(Ready);
    let between = query(&db);
    let second = finish(borrowed);
    let after = query(&db);
    assert_eq!((first, second), (1, 2));
    assert_eq!(before, (0, vec![]));
    assert_eq!(between, (1, vec![1]));
    assert_eq!(after, (2, vec![1, 2]));
    for (version, rows) in [before, between, after] {
        assert_eq!(rows.contains(&1), version >= first);
        assert_eq!(rows.contains(&2), version >= second);
    }
}

#[test]
fn two_queries_in_one_operation() {
    for delayed in [false, true] {
        let db = seeded();
        let inner = Arc::downgrade(&db.inner);
        db.register_predicate("compare?", move |_| {
            let db = Minigraf {
                inner: inner.upgrade().unwrap(),
            };
            let first = db.query(QUERY).unwrap();
            if !delayed {
                assert_eq!(first.snapshot_version().unwrap(), 1);
            }
            assert_eq!(commit(&db), 2);
            assert_eq!(query(&db), (2, vec![1, 2, 3]));
            assert_eq!(read(first), (1, vec![1]));
            true
        })
        .unwrap();
        let outer = db
            .query(r#"(query [:find ?n :valid-at "9999-12-31" :where [?e :n ?n] [(compare? ?n)]])"#)
            .unwrap();
        assert_eq!(read(outer), (1, vec![1]));
        assert_eq!(query(&db), (2, vec![1, 2, 3]));
    }
}
