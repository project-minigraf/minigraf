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
        let before = shapes(|q| db.execute(q).unwrap(), last, n + 1, 0);
        if !matches!(placement, Placement::Memory) {
            db.kill();
            let db = OpenOptions::new()
                .wal_checkpoint_threshold(usize::MAX)
                .path(dir.path().join("churn.graph"))
                .open()
                .unwrap();
            assert_eq!(shapes(|q| db.execute(q).unwrap(), last, n + 1, 0), before);
        }
        before
    });
}

#[test]
fn sparse_writes_do_not_probe_pending_for_each_checkpointed_row() {
    use crate::query::engine::take_path_events;

    let dir = tempfile::tempdir().unwrap();
    let db = database(&dir, Placement::CheckpointedSeed);
    let rows: String = (0..10_000)
        .map(|i| format!("[:k{i} :wide {i}][:m :tag {i}]"))
        .collect();
    db.execute(&format!("(transact [{rows}])")).unwrap();
    let pad = "x".repeat(300);
    let long: String = (0..128)
        .map(|i| format!(r#"[:s :text "{pad}{i}"]"#))
        .collect();
    db.execute(&format!("(transact [{long}])")).unwrap();
    db.checkpoint().unwrap();
    let queries = [
        "(query [:find ?v :where [?e :wide ?v]])",
        "(query [:find ?v :where [:m ?a ?v]])",
        "(query [:find ?v :where [:m :tag ?v]])",
    ];
    let check = |execute: &mut dyn FnMut(&str) -> QueryResult, first: i64| {
        let expected: Vec<_> = (first..10_000).map(Value::Integer).collect();
        for q in queries {
            take_path_events();
            let actual = values(execute(q));
            assert!(actual == expected, "{q}, first value {first}");
            assert_eq!(take_path_events().get("current_shadow_probe"), None, "{q}");
        }
    };
    let mut run = |q: &str| db.execute(q).unwrap();
    check(&mut run, 0);
    db.execute("(transact [[:z :other 1]])").unwrap();
    check(&mut run, 0);
    let mut tx = db.begin_write().unwrap();
    let dead: String = (1..=10_000).map(|i| format!("[:k0 :wide -{i}]")).collect();
    tx.execute(&format!("(retract [[:k0 :wide 0]{dead}])"))
        .unwrap();
    take_path_events();
    let actual = values(tx.execute(queries[0]).unwrap());
    assert!(actual.into_iter().eq((1..10_000).map(Value::Integer)));
    let events = take_path_events();
    assert_eq!(events.get("current_shadow_key"), Some(&1));
    assert_eq!(events.get("current_shadow_probe"), Some(&1));
    tx.rollback();

    let count = "(query [:find (count ?v) :where [:s :text ?v]])";
    take_path_events();
    assert_eq!(values(run(count)), [Value::Integer(128)]);
    assert_eq!(take_path_events().get("current_shadow_probe"), None);
    db.execute(&format!(r#"(retract [[:s :text "{pad}0"]])"#))
        .unwrap();
    assert_eq!(values(run(count)), [Value::Integer(127)]);
    assert_eq!(take_path_events().get("current_shadow_probe"), None);
    db.execute("(retract [[:k0 :wide 0] [:m :tag 0]])").unwrap();
    check(&mut run, 1);

    let mut old = db.query(queries[0]).unwrap();
    let unrelated: String = (0..100).map(|i| format!("[:z :other {i}]")).collect();
    db.execute(&format!("(transact [{unrelated}])")).unwrap();
    db.execute("(retract [[:k1 :wide 1] [:m :tag 1]])").unwrap();
    check(&mut run, 2);
    let mut tx = db.begin_write().unwrap();
    tx.execute("(retract [[:k2 :wide 2] [:m :tag 2]])").unwrap();
    check(&mut |q| tx.execute(q).unwrap(), 3);
    tx.rollback();
    check(&mut run, 2);
    let mut rows = Vec::new();
    while let Some(batch) = old.next_batch(1024).unwrap() {
        rows.extend(batch.into_rows().into_iter().flatten());
    }
    rows.sort();
    assert!(rows == (1..10_000).map(Value::Integer).collect::<Vec<_>>());

    let retract = |lo, hi| {
        let facts: String = (lo..hi).map(|i| format!("[:k{i} :wide {i}]")).collect();
        db.execute(&format!("(retract [{facts}])")).unwrap();
    };
    let wide = |first: i64, probes: u64| {
        counts();
        let actual = values(db.execute(queries[0]).unwrap());
        assert!(actual.into_iter().eq((first..10_000).map(Value::Integer)));
        let events = take_path_events();
        assert_eq!(
            events.get("current_shadow_key"),
            Some(&first.cast_unsigned())
        );
        assert_eq!(
            events.get("current_shadow_probe").copied().unwrap_or(0),
            probes
        );
        counts()
    };
    retract(2, 17);
    wide(17, 0);
    retract(17, 2_048);
    wide(2_048, 0);
    let retire = |from, to| {
        let dead: String = (from..=to).map(|i| format!("[:k0 :wide -{i}]")).collect();
        db.execute(&format!("(retract [{dead}])")).unwrap();
        wide(2_048, 1)
    };
    let thousand = retire(1, 1_000);
    assert_eq!(retire(1_001, 10_000), thousand);
    retract(2_048, 10_000);
    wide(10_000, 1);

    for n in [100, 1_000, 10_000] {
        check_tag_shadows(n, 1);
    }
    check_tag_shadows(5, 5_000);
}

fn check_tag_shadows(n: i64, entities: u64) {
    use crate::query::engine::take_path_events;

    let dir = tempfile::tempdir().unwrap();
    let db = database(&dir, Placement::CheckpointedSeed);
    let rows = |lo, hi| {
        (0..entities)
            .flat_map(|e| (lo..hi).map(move |v| format!("[:k{e} :tag {v}]")))
            .collect::<String>()
    };
    db.execute(&format!("(transact [{}])", rows(0, n))).unwrap();
    db.checkpoint().unwrap();
    for k in [3, 10, 100] {
        if k != 3 && n != 10_000 {
            continue;
        }
        let mut tx = db.begin_write().unwrap();
        tx.execute(&format!("(retract [{}])", rows(n - k, n)))
            .unwrap();
        for replace in [false, true] {
            if replace {
                tx.execute(&format!("(transact [{}])", rows(n, n + k)))
                    .unwrap();
            }
            for (query, keys) in [
                ("(query [:find ?v :where [:k0 :tag ?v]])", 1),
                ("(query [:find ?v :where [:k0 ?a ?v]])", 1),
                ("(query [:find ?v :where [?e :tag ?v]])", entities),
            ] {
                take_path_events();
                let actual = values(tx.execute(query).unwrap());
                let end = if replace { n + k } else { n };
                let expected = (0..n - k)
                    .chain(n..end)
                    .flat_map(|v| (0..keys).map(move |_| Value::Integer(v)));
                assert!(
                    actual.into_iter().eq(expected),
                    "{query}, {n}, {k}, {replace}"
                );
                let events = take_path_events();
                assert_eq!(events.get("current_shadow_key"), Some(&keys));
                assert_eq!(
                    events.get("current_shadow_probe"),
                    None,
                    "{query}, {n}, {k}"
                );
            }
        }
        tx.rollback();
    }
}

#[test]
fn shadow_work_follows_each_key_across_batches() {
    use crate::query::engine::take_path_events;

    let attr = "(query [:find ?v :where [?e :tag ?v]])";
    for (singles, keys, width, changes) in [
        (0, 1, 10_000, &[1_100_i64, 2_000, 5_000][..]),
        (1_500, 1, 10_000, &[3, 10]),
        (5_000, 1, 10_000, &[3, 10]),
        (2_000, 200, 50, &[3]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let db = database(&dir, Placement::CheckpointedSeed);
        if singles > 0 {
            let first: String = (0..singles).map(|i| format!("[:s{i} :tag -1]")).collect();
            db.execute(&format!("(transact [{first}])")).unwrap();
        }
        let tags = |lo, hi| {
            (0..keys)
                .flat_map(|i| (lo..hi).map(move |v| format!("[:b{i} :tag {v}]")))
                .collect::<String>()
        };
        db.execute(&format!("(transact [{}])", tags(0, width)))
            .unwrap();
        db.checkpoint().unwrap();
        let mut before = 0;
        for &n in changes {
            db.execute(&format!("(retract [{}])", tags(before, n)))
                .unwrap();
            before = n;
            for query in [
                attr,
                "(query [:find ?v :where [:b0 ?a ?v]])",
                "(query [:find ?v :where [:b0 :tag ?v]])",
            ] {
                let (extra, copies) = if query == attr {
                    (singles, keys)
                } else {
                    (0, 1)
                };
                take_path_events();
                let actual = values(db.execute(query).unwrap());
                let expected = std::iter::repeat_n(Value::Integer(-1), extra)
                    .chain((n..width).flat_map(|v| (0..copies).map(move |_| Value::Integer(v))));
                assert!(actual.into_iter().eq(expected));
                let events = take_path_events();
                let probes = events
                    .get("current_shadow_probe")
                    .copied()
                    .unwrap_or_default();
                let changed = copies as u64 * n.cast_unsigned();
                assert_eq!(events.get("current_shadow_value"), Some(&changed));
                assert!(
                    3 * probes < changed,
                    "{query}, {singles} singles, {n} retracted: {probes} probes"
                );
            }
        }
    }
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
    check_linear(&db);
}

#[test]
fn read_after_each_commit_is_linear_with_default_auto_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let db = OpenOptions::new()
        .synchronous(SyncMode::Normal)
        .path(dir.path().join("auto.graph"))
        .open()
        .unwrap();
    seed(&db);
    db.checkpoint().unwrap();
    check_linear(&db);
}

fn check_linear(db: &Minigraf) {
    let mut total = 0;
    let mut limit = usize::MAX;
    for i in 1..=10_000 {
        commit(db, i - 1, i);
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
        assert_eq!(
            crate::query::engine::take_path_events().get("current_shadow_probe"),
            Some(&1)
        );
        counts()
    };
    let before = examined();
    for i in 1..=20 {
        db.execute(&format!("(retract [[:e :a {i}]])")).unwrap();
    }
    assert_eq!(examined(), before);
}

fn hot(dir: &tempfile::TempDir, threshold: usize) -> Minigraf {
    let db = OpenOptions::new()
        .wal_checkpoint_threshold(threshold)
        .transaction_chunk_facts(100_000)
        .synchronous(SyncMode::Normal)
        .page_cache_size(1)
        .path(dir.path().join("hot.graph"))
        .open()
        .unwrap();
    let dead: String = (1..=32).map(|i| format!("[:e :a -{i}]")).collect();
    db.execute(&format!("(retract [{dead}])")).unwrap();
    seed(&db);
    db.checkpoint().unwrap();
    db
}

fn warm(db: &Minigraf) {
    assert_eq!(read(|| db.execute(POINT).unwrap(), 0), (33, 0));
    assert_eq!(read(|| db.execute(POINT).unwrap(), 0), (1, 0));
}

#[test]
fn read_only_handle_warms_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    drop(hot(&dir, usize::MAX));
    let db = OpenOptions::new()
        .read_only(true)
        .page_cache_size(1)
        .path(dir.path().join("hot.graph"))
        .open()
        .unwrap();
    warm(&db);
}

#[test]
fn repeated_points_skip_checkpointed_history() {
    for alternate in [false, true] {
        for n in [1_000, 10_000] {
            let dir = tempfile::tempdir().unwrap();
            let db = database(&dir, Placement::File);
            let last = churn(n, alternate, |old, new| commit(&db, old, new));
            db.checkpoint().unwrap();
            let cold = read(|| db.execute(POINT).unwrap(), last);
            let again = read(|| db.execute(POINT).unwrap(), last);
            assert!(cold.0 > again.0);
            assert_eq!(again, (1, 0));
            let q = format!(
                "(query [:find ?t :any-valid-time :where [:e :a {last}] [:e :db/tx-count ?t]])"
            );
            assert_eq!(read(|| db.execute(&q).unwrap(), n + 1), (1, 0));
        }
    }
}

#[test]
fn first_point_after_manual_or_automatic_checkpoint_stays_warm() {
    for threshold in [usize::MAX, 1] {
        let dir = tempfile::tempdir().unwrap();
        let db = hot(&dir, threshold);
        warm(&db);
        let mut cursor = db.query(POINT).unwrap();
        let old = std::sync::Arc::downgrade(db.snapshot().unwrap().committed.as_ref().unwrap());
        let before = db.generation();
        commit(&db, 0, 1);
        if threshold == usize::MAX {
            db.checkpoint().unwrap();
        }
        assert_eq!(db.generation(), before + 1);
        assert_eq!(read(|| db.execute(POINT).unwrap(), 1), (1, 0));
        assert!(old.upgrade().is_some());
        assert_eq!(
            cursor.next_batch(2).unwrap().unwrap().into_rows(),
            [[Value::Integer(0)]]
        );
        assert!(cursor.next_batch(1).unwrap().is_none());
        drop(cursor);
        assert_eq!(old.strong_count(), 0);
    }
}

fn values(result: QueryResult) -> Vec<Value> {
    let QueryResult::QueryResults { results, .. } = result else {
        panic!("expected rows")
    };
    let mut values: Vec<_> = results.into_iter().flatten().collect();
    values.sort();
    values
}

fn check_published(db: &Minigraf, want: i64) {
    read(|| db.execute(POINT).unwrap(), want);
    let full = "(query [:find ?v :where [?e ?a ?v]])";
    assert_eq!(values(db.execute(full).unwrap()), [Value::Integer(want)]);
}

#[test]
fn failed_checkpoint_keeps_the_pending_override() {
    use crate::storage::fault::{self, Fault, Site};
    for automatic in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = hot(&dir, if automatic { 2 } else { usize::MAX });
        warm(&db);
        let generation = db.generation();
        db.execute("(retract [[:e :a -99]])").unwrap();
        let mut tx = db.begin_write().unwrap();
        change(|s| tx.execute(s).unwrap(), 0, 1);
        let result = if automatic {
            fault::arm(Fault::SyncEio, 0);
            tx.commit()
        } else {
            tx.commit().unwrap();
            fault::arm(Fault::SyncEio, 0);
            db.checkpoint()
        };
        assert_eq!(fault::disarm(), Some(Site::PageSync));
        assert_eq!(result.unwrap_err().code(), "INT-000");
        assert_eq!(db.generation(), generation);
        check_published(&db, 1);
        db.kill();
        let replay = Minigraf::open(dir.path().join("hot.graph")).unwrap();
        check_published(&replay, 1);
    }
}

#[test]
fn large_commit_is_visible_even_if_wal_delete_fails() {
    use crate::storage::fault::{self, Fault, Site};
    let mut writes = u64::MAX;
    for inject in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = hot(&dir, usize::MAX);
        warm(&db);
        db.execute("(retract [[:e :a -99]])").unwrap();
        let mut tx = db
            .begin_write_with(crate::TxOptions::new().chunk_facts(1))
            .unwrap();
        change(|s| tx.execute(s).unwrap(), 0, 2);
        read(|| tx.execute(POINT).unwrap(), 2);
        fault::arm(Fault::Eio, writes);
        let result = tx.commit();
        let calls = fault::count();
        let site = fault::disarm();
        if inject {
            assert_eq!(site, Some(Site::WalRemove));
            assert_eq!(result.unwrap_err().code(), "WAL-006");
        } else {
            result.unwrap();
            writes = calls.checked_sub(1).unwrap();
        }
        check_published(&db, 2);
    }
}

fn add_live(db: &Minigraf, n: i64) {
    let facts: String = (1..=n).map(|i| format!("[:e :a {i}]")).collect();
    db.execute(&format!("(transact [{facts}])")).unwrap();
    db.checkpoint().unwrap();
}

#[test]
fn partial_points_never_publish_a_prefix() {
    for mode in ["constant", "limited", "closed", "error"] {
        use crate::storage::fault::{self, Fault, Site};
        let dir = tempfile::tempdir().unwrap();
        let db = hot(&dir, usize::MAX);
        add_live(&db, 2_048);
        match mode {
            "constant" => {
                let q = "(query [:find ?t :any-valid-time :where [:e :a 3] [:e :db/tx-count ?t]])";
                read(|| db.execute(q).unwrap(), 3);
            }
            "limited" => {
                let q = "(query [:find ?v :where [:e :a ?v] :limit 1])";
                assert_eq!(values(db.execute(q).unwrap()).len(), 1);
            }
            _ => {
                let mut cursor = db.query(POINT).unwrap();
                assert_eq!(cursor.next_batch(1).unwrap().unwrap().len(), 1);
                if mode == "error" {
                    fault::arm(Fault::ReadEio, 0);
                    let result = cursor.next_batch(3_000);
                    assert_eq!(fault::disarm(), Some(Site::PageRead));
                    let error = result.err().or_else(|| cursor.next_batch(1).err()).unwrap();
                    assert_eq!(error.code(), "INT-000");
                }
                cursor.close();
            }
        }
        let want: Vec<_> = (0..=2_048).map(Value::Integer).collect();
        assert_eq!(values(db.execute(POINT).unwrap()), want);
        counts();
        assert_eq!(values(db.execute(POINT).unwrap()), want);
        assert_eq!(counts(), (2_049, 0));
    }
}

#[test]
fn oversized_live_key_streams_without_being_remembered() {
    let dir = tempfile::tempdir().unwrap();
    let db = hot(&dir, usize::MAX);
    warm(&db);
    add_live(&db, 99_999);
    for limited in [false, true] {
        counts();
        if limited {
            let q = "(query [:find ?v :where [:e :a ?v] :limit 1])";
            assert_eq!(values(db.execute(q).unwrap()).len(), 1);
        } else {
            let mut cursor = db.query(POINT).unwrap();
            assert_eq!(cursor.next_batch(1).unwrap().unwrap().len(), 1);
            cursor.close();
        }
        assert_eq!(counts(), (32 + 1024 + 1, 0));
    }
    let want: Vec<_> = (0..100_000).map(Value::Integer).collect();
    for _ in 0..2 {
        counts();
        assert_eq!(values(db.execute(POINT).unwrap()), want);
        assert!(counts().0 >= 100_032);
    }
}

#[test]
fn update_charge_is_independent_of_prior_points() {
    let dir = tempfile::tempdir().unwrap();
    let db = hot(&dir, usize::MAX);
    let mut budget = None;
    for warmed in [false, true] {
        if warmed {
            warm(&db);
        }
        for short in [false, false, true] {
            let cap = budget.unwrap_or(1_000) - u64::from(short);
            let q = format!(
                "(update [:where [:e :a ?v] :assert [[:e :out ?v]] :max-work {cap} :max-writes 1])"
            );
            let mut tx = db.begin_write().unwrap();
            counts();
            let result = tx.execute(&q);
            let events = crate::query::engine::take_path_events();
            assert_eq!(events["examined_committed"], 33);
            let cost = events["work_charged"];
            if short {
                assert_eq!(result.unwrap_err().code(), "QRY-016");
                assert_eq!(cost, cap);
            } else {
                result.unwrap();
                assert_eq!(cost, *budget.get_or_insert(cost));
            }
            let staged = values(
                tx.execute("(query [:find ?v :where [:e :out ?v]])")
                    .unwrap(),
            );
            assert_eq!(
                staged,
                if short {
                    vec![]
                } else {
                    vec![Value::Integer(0)]
                }
            );
            tx.rollback();
        }
    }
}

fn point_in(snapshot: super::Snapshot) -> QueryResult {
    use crate::query::datalog::{executor::DatalogExecutor, parser::parse_datalog_command};
    let mut executor = DatalogExecutor::new(super::FactStorage::new());
    executor.set_snapshot(snapshot);
    executor
        .execute(parse_datalog_command(POINT).unwrap())
        .unwrap()
}

#[test]
fn time_alone_changes_pending_and_remembered_answers() {
    let dir = tempfile::tempdir().unwrap();
    let db = hot(&dir, usize::MAX);
    warm(&db);
    db.execute(
        r#"(transact [[:e :a 0 {:valid-from "1990-01-01" :valid-to "2000-01-01"}]
                             [:e :a 1 {:valid-from "2000-01-01" :valid-to "2100-01-01"}]])"#,
    )
    .unwrap();
    for checkpointed in [false, true] {
        if checkpointed {
            db.checkpoint().unwrap();
        }
        for (date, want) in [("1999-12-31", 0), ("2000-01-01", 1)] {
            let mut snapshot = db.snapshot().unwrap();
            snapshot.now = crate::temporal::parse_timestamp(date).unwrap();
            let examined = read(|| point_in(snapshot), want);
            if checkpointed {
                assert_eq!(examined, (2, 0));
            }
        }
    }
}

#[test]
fn staged_prefix_over_a_remembered_key_survives_later_changes() {
    use super::{Fact, StagedIndexes};
    let dir = tempfile::tempdir().unwrap();
    let db = hot(&dir, usize::MAX);
    warm(&db);
    let e = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b":e");
    let mut retract = Fact::retract(e, ":a".into(), Value::Integer(0), 3);
    retract.tx_count = 3;
    let mut facts = vec![
        retract,
        Fact::with_valid_time(e, ":a".into(), Value::Integer(1), 3, 3, 0, i64::MAX),
    ];
    let mut indexes = StagedIndexes::default();
    let snap = db
        .snapshot()
        .unwrap()
        .with_staged(indexes.snapshot(&facts, None).unwrap());
    facts.push(Fact::with_valid_time(
        e,
        ":a".into(),
        Value::Integer(2),
        4,
        4,
        0,
        i64::MAX,
    ));
    indexes.snapshot(&facts, None).unwrap();
    commit(&db, 0, 3);
    db.checkpoint().unwrap();
    read(|| point_in(snap), 1);
    check_published(&db, 3);
}

#[test]
fn rejected_statement_rollback_and_failed_append_leave_no_private_values() {
    use crate::storage::fault::{self, Fault, Site};
    let dir = tempfile::tempdir().unwrap();
    let db = hot(&dir, usize::MAX);
    warm(&db);
    db.execute("(retract [[:e :a -99]])").unwrap();
    for fail in [false, true] {
        let mut tx = db.begin_write().unwrap();
        change(|s| tx.execute(s).unwrap(), 0, 1);
        let err = tx
            .execute(r#"(transact [[:e :a 2 {:valid-from "2001-01-01" :valid-to "2000-01-01"}]])"#)
            .unwrap_err();
        assert_eq!(err.code(), "API-019");
        read(|| tx.execute(POINT).unwrap(), 1);
        if fail {
            fault::arm(Fault::Eio, 0);
            let result = tx.commit();
            assert_eq!(fault::disarm(), Some(Site::WalWrite));
            assert_eq!(result.unwrap_err().code(), "INT-000");
        } else {
            tx.rollback();
        }
        check_published(&db, 0);
    }
}

#[test]
fn concurrent_first_points_and_checkpoints_return_whole_transactions() {
    let dir = tempfile::tempdir().unwrap();
    let db = hot(&dir, usize::MAX);
    db.execute("(transact [[:e :b 0]])").unwrap();
    let start = std::sync::Barrier::new(5);
    let query = "(query [:find ?v :where [:e :a ?v] [:e :b ?v]])";
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                start.wait();
                let first = db.execute(POINT);
                start.wait();
                read(|| first.unwrap(), 0);
                for _ in 0..100 {
                    assert!(matches!(
                        values(db.execute(query).unwrap()).as_slice(),
                        [Value::Integer(0..=20)]
                    ));
                }
            });
        }
        start.wait();
        start.wait();
        for n in 1..=20 {
            let mut tx = db.begin_write().unwrap();
            tx.execute(&format!("(retract [[:e :a {0}] [:e :b {0}]])", n - 1))
                .unwrap();
            tx.execute(&format!("(transact [[:e :a {n}] [:e :b {n}]])"))
                .unwrap();
            tx.commit().unwrap();
            db.checkpoint().unwrap();
        }
    });
    assert_eq!(read(|| db.execute(POINT).unwrap(), 20), (1, 0));
    read(|| db.execute(query).unwrap(), 20);
}

#[test]
fn admission_requires_eight_dead_entries_and_makes_room_at_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(&dir, Placement::File);
    let mut dead = String::new();
    let mut live = String::new();
    for k in 0..128 {
        for v in 1..=if k == 0 { 7 } else { 8 } {
            dead.push_str(&format!("[:k{k} :a -{v}]"));
        }
        for v in 0..128 {
            live.push_str(&format!("[:k{k} :a {v}]"));
        }
    }
    db.execute(&format!("(retract [{dead}])")).unwrap();
    db.execute(&format!("(transact [{live}])")).unwrap();
    db.checkpoint().unwrap();
    let want: Vec<_> = (0..128).map(Value::Integer).collect();
    let point = |k| {
        counts();
        let q = format!("(query [:find ?v :where [:k{k} :a ?v]])");
        assert_eq!(values(db.execute(&q).unwrap()), want);
        counts().0
    };
    assert_eq!(point(0), 135);
    for k in 1..128 {
        assert_eq!(point(k), 136);
        assert_eq!(point(k), 128);
    }
    assert_eq!(point(0), 135);
    db.execute("(retract [[:k127 :a 0]])").unwrap();
    db.checkpoint().unwrap();
    let last = "(query [:find ?v :where [:k127 :a ?v]])";
    counts();
    assert_eq!(values(db.execute(last).unwrap()), &want[1..]);
    assert_eq!(counts(), (127, 0));
    let mut evicted = false;
    for k in 1..127 {
        let first = point(k);
        assert!(matches!(first, 128 | 136));
        evicted |= first == 136;
        assert_eq!(point(k), 128);
    }
    assert!(evicted);
}

fn model_db(path: &std::path::Path) -> Minigraf {
    use crate::{FactRecord, LogWriter};
    let mut writer = LogWriter::create(path, OpenOptions::new()).unwrap();
    let id = |s: &[u8]| uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, s);
    let mut fact = FactRecord {
        entity: id(b":other"),
        attribute: ":target".into(),
        value: Value::Ref(id(b":e")),
        tx_id: 1,
        tx_count: 1,
        valid_from: 0,
        valid_to: i64::MAX,
        asserted: true,
    };
    writer.append(&fact).unwrap();
    fact.entity = id(b":e");
    fact.attribute = ":a".into();
    for v in -32..=0 {
        fact.value = Value::Integer(v);
        fact.asserted = v == 0;
        writer.append(&fact).unwrap();
    }
    writer.finish().unwrap();
    Minigraf::open(path).unwrap()
}

fn model_order(a: &Value, b: &Value) -> std::cmp::Ordering {
    match (a, b) {
        (Value::Float(a), Value::Float(b)) => a.total_cmp(b),
        _ => a.cmp(b),
    }
}

fn check_model(
    mut execute: impl FnMut(&str, &[(&str, crate::BindValue)]) -> QueryResult,
    pool: &[(&str, Value)],
    log: &[(usize, usize)],
) {
    let n = log.len();
    let past = n.div_ceil(2);
    let counter = format!(":as-of {past} :any-valid-time");
    for (time, cutoff, window) in [
        ("", n, 1),
        (r#":valid-at "1999-01-01""#, n, 2),
        (r#":valid-at "2026-01-01""#, n, 1),
        (r#":valid-at "2100-01-01""#, n, 3),
        (":any-valid-time", n, 0),
        (&counter, past, 0),
        (r#":as-of "2000-01-01" :any-valid-time"#, 1, 0),
    ] {
        let mut expected = Vec::new();
        for (i, (_, value)) in pool.iter().enumerate() {
            if let Some(&(_, w)) = log[..cutoff].iter().rev().find(|(v, _)| *v == i)
                && w != 0
                && (window == 0 || w == 1 || w == window)
            {
                expected.push(value.clone());
            }
        }
        expected.sort_by(model_order);
        let mut check = |pattern: &str, copies: usize| {
            let q = format!("(query [:find ?v {time} :where {pattern}])");
            let nan = [("nan", crate::BindValue::Val(Value::Float(f64::NAN)))];
            let bindings = if pattern.contains("$nan") {
                &nan[..]
            } else {
                &[]
            };
            let mut actual = values(execute(&q, bindings));
            actual.sort_by(model_order);
            let want = expected.iter().flat_map(|v| std::iter::repeat_n(v, copies));
            assert_eq!(
                actual.len(),
                expected.len() * copies,
                "step {n} {time} {pattern}"
            );
            assert!(
                actual
                    .iter()
                    .zip(want)
                    .all(|(a, b)| model_order(a, b).is_eq()),
                "step {n} {time} {pattern}"
            );
        };
        for pattern in [
            "[:e :a ?v]",
            "[:e ?a ?v]",
            "[?e :a ?v]",
            "[:other :target ?e] [?e :a ?v]",
        ] {
            check(pattern, 1);
        }
        let (literal, value) = &pool[log[n - 1].0];
        // The two zero triples match either constant. NaN matches neither itself nor a zero.
        let copies = expected.iter().filter(|v| *v == value).count();
        check(&format!("[:e :a {literal}] [:e :a ?v]"), copies);
    }
}

fn check_committed(db: &Minigraf, pool: &[(&str, Value)], log: &[(usize, usize)]) {
    check_model(
        |q, bindings| {
            if bindings.is_empty() {
                db.execute(q).unwrap()
            } else {
                db.prepare(q).unwrap().execute(bindings).unwrap()
            }
        },
        pool,
        log,
    );
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config { cases: 5, failure_persistence: None, ..Default::default() })]
    #[test]
    fn remembered_points_match_an_independent_event_log(
        moves in proptest::collection::vec((0usize..11, 0usize..4), 12..24)
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model.graph");
        let mut db = model_db(&path);
        warm(&db);
        let long = "x".repeat(300);
        let pool = [
            ("0", Value::Integer(0)),
            ("nil", Value::Null),
            ("true", Value::Boolean(true)),
            ("-0.0", Value::Float(-0.0)),
            ("0.0", Value::Float(0.0)),
            ("$nan", Value::Float(f64::NAN)),
            (":red", Value::Keyword(":red".into())),
            (r#"#uuid "00000000-0000-0000-0000-000000000001""#, Value::Ref(uuid::Uuid::from_u128(1))),
            (r#""abc""#, Value::String("abc".into())),
            (&format!(r#""{long}""#), Value::String(long.clone())),
            (&format!(r#"#{{1 "{long}"}}"#), Value::Set(crate::ValueSet::new([Value::Integer(1), Value::String(long)]).unwrap())),
        ];
        let mut log = vec![(0, 1)];
        let setup = [(0, 0)].into_iter()
            .chain((0..pool.len()).map(|i| (i, 1)))
            .chain([(0, 2), (0, 3), (3, 0), (5, 0), (5, 1)]);
        for (step, (i, w)) in setup.chain(moves).enumerate() {
            let window = match w {
                0 => "",
                1 => r#":valid-from "1990-01-01""#,
                2 => r#":valid-from "1990-01-01" :valid-to "2000-01-01""#,
                _ => r#":valid-from "2090-01-01""#,
            };
            let mut tx = db.begin_write().unwrap();
            let (literal, value) = &pool[i];
            if *literal == "$nan" {
                let op = if w == 0 { ":retract" } else { ":assert" };
                let stmt = format!(
                    "(update [:where [:other :target ?e] {op} [[?e :a $nan]] {window}
                              :max-work 100 :max-writes 1])"
                );
                tx.execute_with(&stmt, &[("nan", crate::BindValue::Val(value.clone()))]).unwrap();
            } else {
                let op = if w == 0 { "retract" } else { "transact" };
                let opts = if w == 0 { String::new() } else { format!("{{{window}}}") };
                tx.execute(&format!("({op} [[:e :a {literal} {opts}]])")).unwrap();
            }
            log.push((i, w));
            check_model(|q, b| tx.execute_with(q, b).unwrap(), &pool, &log);
            tx.commit().unwrap();
            check_committed(&db, &pool, &log);
            match step % 8 {
                0 | 2 | 5 => db.checkpoint().unwrap(),
                3 => {
                    db.kill();
                    db = Minigraf::open(&path).unwrap();
                }
                6 => db.rebuild_indexes().unwrap(),
                _ => continue,
            }
            check_committed(&db, &pool, &log);
        }
    }
}
