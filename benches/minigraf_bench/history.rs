use criterion::{BenchmarkId, Criterion};
use std::hint::black_box;

// ── point_query_chain_depth (Issue #323) ─────────────────────────────────────
//
// One entity whose :hash is retracted/reasserted `depth` times (exactly one live
// value), plus an unchanged :other fact on the same entity. The file is checkpointed.

pub(super) fn bench_point_query_chain_depth(c: &mut Criterion) {
    const DEPTHS: &[usize] = &[1, 500, 2000];
    const QUERIES: &[(&str, &str)] = &[
        (
            "churned_attr",
            "(query [:find ?v :where [:e/hot :hash ?v]])",
        ),
        (
            "sibling_attr",
            "(query [:find ?v :where [:e/hot :other ?v]])",
        ),
        ("attr_scan", "(query [:find ?v :where [?e :hash ?v]])"),
        // tx 2002 asserted h0: an :as-of point query on committed history (#379).
        (
            "churned_attr_as_of",
            "(query [:find ?v :as-of 2002 :valid-at :any-valid-time :where [:e/hot :hash ?v]])",
        ),
    ];
    for &(name, q) in QUERIES {
        let mut group = c.benchmark_group(format!("point_query_chain_depth/{name}"));
        group.sample_size(20);
        for &depth in DEPTHS {
            let fixture = std::sync::OnceLock::new();
            group.bench_with_input(BenchmarkId::from_parameter(depth), &depth, |b, _| {
                // Skip unselected IDs and reuse one fixture across Criterion's
                // warmup and sample callbacks. No fixture work is timed.
                let (db, _dir) = fixture.get_or_init(|| {
                    let dir = tempfile::tempdir().unwrap();
                    let db = minigraf::Minigraf::open(dir.path().join("b.graph")).unwrap();
                    for i in 0..2000 {
                        db.execute(&format!("(transact [[:f/{i} :x {i}]])"))
                            .unwrap();
                    }
                    db.execute("(transact [[:e/hot :other \"o\"]])").unwrap();
                    db.execute("(transact {:valid-from \"2020-01-01T00:00:00Z\"} [[:e/hot :hash \"h0\"]])")
                        .unwrap();
                    for i in 1..depth {
                        db.execute(&format!("(retract [[:e/hot :hash \"h{}\"]])", i - 1))
                            .unwrap();
                        db.execute(&format!(
                            "(transact {{:valid-from \"2020-01-01T00:00:00Z\"}} [[:e/hot :hash \"h{i}\"]])"
                        ))
                        .unwrap();
                    }
                    db.checkpoint().unwrap();
                    let minigraf::QueryResult::QueryResults { results, .. } = db.execute(q).unwrap()
                    else {
                        panic!("expected history query rows");
                    };
                    assert_eq!(results.len(), 1, "history query must return one row");
                    let expected = match name {
                        "sibling_attr" => "o".to_owned(),
                        "churned_attr_as_of" => "h0".to_owned(),
                        _ => format!("h{}", depth - 1),
                    };
                    assert!(
                        matches!(results.first().and_then(|row| row.first()), Some(minigraf::Value::String(value)) if value == &expected),
                        "history query must read the intended version"
                    );
                    // Close the handle before removing its temporary directory.
                    (db, dir)
                });
                b.iter(|| black_box(db.execute(q).unwrap()));
            });
        }
        group.finish();
    }
}

pub(super) fn bench_retired_value_lookup(c: &mut Criterion) {
    use minigraf::{OpenOptions, QueryResult, SyncMode, Value};
    use std::time::{Duration, Instant};

    for state in ["pending", "checkpointed"] {
        let mut group = c.benchmark_group(format!("retired_value_lookup/{state}"));
        for n in [1_000_i64, 10_000] {
            let fixture = std::sync::OnceLock::new();
            for key in ["hot", "control"] {
                let query = format!("(query [:find ?v :where [:{key} :next-vid ?v]])");
                group.bench_function(BenchmarkId::new(key, n), |b| {
                    let (db, _dir) = fixture.get_or_init(|| {
                        let dir = tempfile::tempdir().unwrap();
                        let db = OpenOptions::new()
                            .synchronous(SyncMode::Normal)
                            .wal_checkpoint_threshold(usize::MAX)
                            .path(dir.path().join("churn.graph"))
                            .open()
                            .unwrap();
                        db.execute(&format!(
                            "(transact [[:hot :next-vid 0] [:control :next-vid {n}]])"
                        ))
                        .unwrap();
                        db.checkpoint().unwrap();
                        for v in 1..=n {
                            let mut tx = db.begin_write().unwrap();
                            tx.execute(&format!("(retract [[:hot :next-vid {}]])", v - 1))
                                .unwrap();
                            tx.execute(&format!("(transact [[:hot :next-vid {v}]])"))
                                .unwrap();
                            tx.commit().unwrap();
                        }
                        if state == "checkpointed" {
                            db.checkpoint().unwrap();
                        }
                        (db, dir)
                    });
                    let check = |answer| {
                        let QueryResult::QueryResults { results, .. } = answer else {
                            panic!("expected point query rows");
                        };
                        assert_eq!(results, [[Value::Integer(n)]]);
                    };
                    let mut tx = db.begin_write().unwrap();
                    check(tx.execute(&query).unwrap());
                    b.iter_custom(|iterations| {
                        let mut elapsed = Duration::ZERO;
                        for _ in 0..iterations {
                            let start = Instant::now();
                            let answer = tx.execute(&query).unwrap();
                            elapsed += start.elapsed();
                            check(answer);
                        }
                        elapsed
                    });
                    tx.rollback();
                });
            }
        }
    }

    let mut group = c.benchmark_group("retired_value_lookup/attribute_scan");
    let query = "(query [:find ?v :where [?e :a ?v]])";
    for (state, pending, count) in [
        ("clean", "", 10_000),
        ("unrelated", "(transact [[:new :other 1]])", 10_000),
        ("one_pending", "(transact [[:new :a 10000]])", 10_001),
        (
            "few_pending",
            "(retract [[:k9997 :a 9997] [:k9998 :a 9998] [:k9999 :a 9999]])",
            9_997,
        ),
    ] {
        let fixture = std::sync::OnceLock::new();
        group.bench_function(BenchmarkId::new(state, 10_000), |b| {
            let (db, _dir) = fixture.get_or_init(|| {
                let dir = tempfile::tempdir().unwrap();
                let db = OpenOptions::new()
                    .synchronous(SyncMode::Normal)
                    .wal_checkpoint_threshold(usize::MAX)
                    .path(dir.path().join("scan.graph"))
                    .open()
                    .unwrap();
                let rows: String = (0..10_000).map(|i| format!("[:k{i} :a {i}]")).collect();
                db.execute(&format!("(transact [{rows}])")).unwrap();
                db.checkpoint().unwrap();
                if !pending.is_empty() {
                    db.execute(pending).unwrap();
                }
                (db, dir)
            });
            let QueryResult::QueryResults { mut results, .. } = db.execute(query).unwrap() else {
                panic!("expected scan rows");
            };
            results.sort_unstable();
            let expected = (0..count).map(|i| [Value::Integer(i)]);
            assert!(results.into_iter().eq(expected));
            b.iter(|| black_box(db.execute(query).unwrap()));
        });
    }
    group.finish();
}
