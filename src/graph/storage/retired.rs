use crate::{Minigraf, OpenOptions, QueryResult, SyncMode, Value};

const POINT: &str = "(query [:find ?v :where [:e :a ?v]])";
const FIRST: &str = "(query [:find ?v :as-of 1 :valid-at :any-valid-time :where [:e :a ?v]])";

fn seed(db: &Minigraf) {
    db.execute("(transact [[:e :a 0]])").unwrap();
}

fn change(mut execute: impl FnMut(&str) -> QueryResult, old: i64, new: i64) {
    execute(&format!("(retract [[:e :a {old}]])"));
    execute(&format!("(transact [[:e :a {new}]])"));
}

fn commit(db: &Minigraf, old: i64, new: i64) {
    let mut tx = db.begin_write().unwrap();
    change(|s| tx.execute(s).unwrap(), old, new);
    tx.commit().unwrap();
}

fn counts() -> (usize, usize) {
    let total = crate::incoming::enumeration().0;
    let catch_up = crate::query::engine::take_path_events()
        .get("examined_staged_catch_up")
        .copied()
        .unwrap_or_default() as usize;
    (total - catch_up, catch_up)
}

fn read(run: impl FnOnce() -> QueryResult, want: i64) -> (usize, usize) {
    counts();
    let QueryResult::QueryResults { results, .. } = run() else {
        panic!("expected rows");
    };
    assert_eq!(results, [[Value::Integer(want)]]);
    counts()
}

#[test]
fn unbudgeted_history_counts_versions_and_separates_staged_catch_up() {
    let db = Minigraf::in_memory().unwrap();
    seed(&db);
    for i in 1..=10 {
        commit(&db, i - 1, i);
    }
    let small = read(|| db.execute(FIRST).unwrap(), 0);
    for i in 11..=100 {
        commit(&db, i - 1, i);
    }
    let large = read(|| db.execute(FIRST).unwrap(), 0);
    assert!(large.0 > small.0 && small.0 >= 21);
    assert_eq!((small.1, large.1), (0, 0));

    let mut tx = db.begin_write().unwrap();
    change(|s| tx.execute(s).unwrap(), 100, 101);
    let first = read(|| tx.execute(FIRST).unwrap(), 0);
    assert_eq!(first.1, 2);
    assert_eq!(read(|| tx.execute(FIRST).unwrap(), 0), (first.0, 0));
}

#[derive(Debug, Clone, Copy)]
enum Placement {
    Memory,
    File,
    CheckpointedSeed,
}

fn database(dir: &tempfile::TempDir, placement: Placement) -> Minigraf {
    let db = match placement {
        Placement::Memory => Minigraf::in_memory().unwrap(),
        _ => OpenOptions::new()
            .wal_checkpoint_threshold(usize::MAX)
            .transaction_chunk_facts(65_536)
            .synchronous(SyncMode::Normal)
            .path(dir.path().join("churn.graph"))
            .open()
            .unwrap(),
    };
    seed(&db);
    if matches!(placement, Placement::CheckpointedSeed) {
        db.checkpoint().unwrap();
    }
    db
}

fn shapes(
    mut execute: impl FnMut(&str) -> QueryResult,
    value: i64,
    tx: i64,
    staged: usize,
) -> [usize; 4] {
    let constant =
        format!("(query [:find ?t :any-valid-time :where [:e :a {value}] [:e :db/tx-count ?t]])");
    [
        (POINT, value, staged),
        (&constant, tx, 0),
        ("(query [:find ?v :where [:e ?a ?v]])", value, 0),
        ("(query [:find ?v :where [?e :a ?v]])", value, 0),
    ]
    .map(|(q, want, expected)| {
        let (examined, caught_up) = read(|| execute(q), want);
        assert_eq!(caught_up, expected);
        assert!(examined >= 1);
        examined
    })
}

fn churn(n: i64, alternate: bool, mut update: impl FnMut(i64, i64)) -> i64 {
    let mut old = 0;
    for i in 1..=n {
        let next = if alternate && i < n { i % 2 } else { i };
        update(old, next);
        old = next;
    }
    old
}

fn compare(mut run: impl FnMut(Placement, bool, i64) -> [usize; 4]) {
    for placement in [
        Placement::Memory,
        Placement::File,
        Placement::CheckpointedSeed,
    ] {
        for alternate in [false, true] {
            assert_eq!(
                run(placement, alternate, 1_000),
                run(placement, alternate, 10_000),
                "{placement:?}, alternating={alternate}"
            );
        }
    }
}

#[test]
fn pending_reads_skip_retired_values() {
    compare(|placement, alternate, n| {
        let dir = tempfile::tempdir().unwrap();
        let db = database(&dir, placement);
        let last = churn(n, alternate, |old, new| commit(&db, old, new));
        shapes(|q| db.execute(q).unwrap(), last, n + 1, 0)
    });
}

#[test]
fn staged_reads_skip_retired_values() {
    for owned in [false, true] {
        compare(|placement, alternate, n| {
            let dir = tempfile::tempdir().unwrap();
            let db = database(&dir, placement);
            let run = |execute: &mut dyn FnMut(&str) -> QueryResult| {
                let last = churn(n, alternate, |old, new| change(&mut *execute, old, new));
                shapes(execute, last, 2 * n + 1, (2 * n) as usize)
            };
            if owned {
                let mut tx = db.begin_write_owned().unwrap();
                run(&mut |q| tx.execute(q).unwrap())
            } else {
                let mut tx = db.begin_write().unwrap();
                run(&mut |q| tx.execute(q).unwrap())
            }
        });
    }
}

#[test]
fn read_after_each_commit_is_linear_without_auto_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(&dir, Placement::CheckpointedSeed);
    let mut total = 0;
    let mut limit = usize::MAX;
    for i in 1..=10_000 {
        commit(&db, i - 1, i);
        let (examined, caught_up) = read(|| db.execute(POINT).unwrap(), i);
        total += examined + caught_up;
        if i == 1_000 {
            limit = 12 * total;
        }
        assert!(
            total <= limit,
            "{total} entries after {i} writes, limit {limit}"
        );
    }
}

#[test]
fn current_windows_deduplicate_repeats_and_keep_older_format_ties() {
    use super::{EntityId, Fact, FactStorage, TxBound};
    use crate::storage::Scan;

    let storage = FactStorage::new();
    let e = EntityId::nil();
    let item = (e, ":a".into(), Value::Integer(1), None);
    let (tx, count) = storage
        .transact_batch(vec![item.clone(), item], None)
        .unwrap();
    let first = Fact::with_valid_time(e, ":a".into(), Value::Integer(2), 3, 3, 1, 2);
    let second = Fact::with_valid_time(e, ":a".into(), Value::Integer(2), 3, 3, 2, 3);
    let mut retract = Fact::retract(e, ":a".into(), Value::Integer(2), 2);
    retract.tx_count = 2;
    storage
        .load_facts([second.clone(), first.clone(), retract.clone()])
        .unwrap();
    let live = || {
        let mut out = Vec::new();
        let scan = Scan::EntityAttribute(&e, ":a");
        assert!(
            !storage
                .snapshot()
                .unwrap()
                .pending_live(scan, &TxBound::All, &mut None, 10, &mut out)
                .unwrap()
        );
        out
    };
    let once = Fact::with_valid_time(
        e,
        ":a".into(),
        Value::Integer(1),
        tx,
        count,
        tx.cast_signed(),
        i64::MAX,
    );
    assert_eq!(live(), [first, second, once.clone()]);
    retract.tx_count = 3;
    storage.load_fact(retract).unwrap();
    assert_eq!(live(), [once]);
}

#[test]
fn delayed_point_cursor_keeps_both_sides_of_the_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(&dir, Placement::CheckpointedSeed);
    db.execute("(transact [[:e :a 1]])").unwrap();
    let mut cursor = db.query(POINT).unwrap();
    db.execute("(retract [[:e :a 0] [:e :a 1]])").unwrap();
    db.checkpoint().unwrap();
    let mut rows = cursor.next_batch(3).unwrap().unwrap().into_rows();
    rows.sort();
    assert_eq!(rows, [[Value::Integer(0)], [Value::Integer(1)]]);
    assert!(cursor.next_batch(1).unwrap().is_none());
}

#[test]
fn pending_subnormal_does_not_hide_checkpointed_nan_or_walk_history() {
    use crate::{FactRecord, LogWriter};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("float.graph");
    let mut writer = LogWriter::create(&path, OpenOptions::new()).unwrap();
    writer
        .append(&FactRecord {
            entity: uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b":e"),
            attribute: ":a".into(),
            value: Value::Float(f64::NAN),
            tx_count: 1,
            tx_id: 1,
            valid_from: 0,
            valid_to: i64::MAX,
            asserted: true,
        })
        .unwrap();
    writer.finish().unwrap();
    let db = Minigraf::open(path).unwrap();
    let subnormal = f64::from_bits(0x8007_ffff_ffff_ffff);
    db.execute(&format!("(retract [[:e :a {subnormal}]])"))
        .unwrap();
    let examined = || {
        counts();
        let QueryResult::QueryResults { results, .. } = db.execute(POINT).unwrap() else {
            panic!("expected rows");
        };
        assert_eq!(results.len(), 1);
        assert!(matches!(results[0].as_slice(), [Value::Float(f)] if f.is_nan()));
        counts()
    };
    let before = examined();
    for i in 1..=20 {
        db.execute(&format!("(retract [[:e :a {i}]])")).unwrap();
    }
    assert_eq!(examined(), before);
}
