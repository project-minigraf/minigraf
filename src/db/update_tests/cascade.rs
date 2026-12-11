use super::*;
use crate::BindValue;
use std::collections::BTreeMap;
use std::fmt::Write;

fn entity(name: &str) -> uuid::Uuid {
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, name.as_bytes())
}

fn reference(name: &str) -> String {
    format!("#uuid \"{}\"", entity(name))
}

fn fixture() -> String {
    let root = reference(":root");
    let left = reference(":left");
    let right = reference(":right");
    let shared = reference(":shared");
    let detached = reference(":detached");
    format!(
        "(transact {{:valid-from \"2000-01-01\" :valid-to \"2001-01-01\"}} [
            [:request :selected {root}]
            [:root :kind :message] [:root :text \"post\"]
            [:left :kind :message] [:left :reply-of {root}]
            [:right :kind :message] [:right :reply-of {root}]
            [:shared :kind :message] [:shared :reply-of {left}] [:shared :reply-of {right}]
            [:leaf :kind :message] [:leaf :reply-of {shared}]
            [:detached :kind :message] [:detached :reply-of {root}]
            [:kept-child :reply-of {detached}]
            [:alias-root :kind :message] [:alias-root :reply-of :root]
            [:alias-left :kind :message] [:alias-left :reply-of :left]
            [:fan :likes {root}] [:fan :likes {shared}] [:fan :name \"fan\"]
            [:tag :tags {left}] [:tag :tags {shared}] [:tag :name \"tag\"]
            [:outside :kind :message] [:outside :text \"unrelated\"]
            [:fan :likes :root] [:tag :tags :left]
        ])"
    )
}

fn rules(db: &Minigraf) {
    for rule in [
        "(rule [(reach ?p ?p) [?p :kind :message]])",
        "(rule [(reach ?p ?m) [?p :kind :message] [?c :reply-of ?edge] [(ref? ?edge)] [(= ?edge ?p)] (reach ?c ?m)])",
        "(rule [(selected-tree ?request ?m) [?request :selected ?parent] (reach ?parent ?m)])",
    ] {
        db.execute(rule).unwrap();
    }
}

fn earlier(tx: &mut WriteTransaction<'_>) {
    tx.execute(&format!(
        "(transact [[:new :kind :message] [:new :reply-of {}] [:fan :likes {}]])",
        reference(":right"),
        reference(":new")
    ))
    .unwrap();
    tx.execute(&format!(
        "(retract [[:detached :reply-of {}]])",
        reference(":root")
    ))
    .unwrap();
}

fn statement(bound_parent: bool) -> String {
    let reach = if bound_parent {
        "(selected-tree :request ?m)"
    } else {
        "(reach $root ?m)"
    };
    format!(
        "(update [:where {reach}
            (or
                (and [?m ?a ?v] [(ref? ?m)] [?e :kind :message] [(= ?e ?m)])
                (and [?e :likes ?v] [(ref? ?v)] [(= ?v ?m)] [?e ?a ?v] [(= ?a :likes)])
                (and [?e :tags ?v] [(ref? ?v)] [(= ?v ?m)] [?e ?a ?v] [(= ?a :tags)]))
            :retract [[?e ?a ?v]] :any-valid-time :max-work 10000 :max-writes 100])"
    )
}

fn expected() -> Vec<Vec<Value>> {
    let kw = |s: &str| Value::Keyword(s.into());
    let mut facts = vec![
        (":request", ":selected", Value::Ref(entity(":root"))),
        (":detached", ":kind", kw(":message")),
        (":kept-child", ":reply-of", Value::Ref(entity(":detached"))),
        (":alias-root", ":kind", kw(":message")),
        (":alias-root", ":reply-of", kw(":root")),
        (":alias-left", ":kind", kw(":message")),
        (":alias-left", ":reply-of", kw(":left")),
        (":fan", ":name", Value::String("fan".into())),
        (":tag", ":name", Value::String("tag".into())),
        (":outside", ":kind", kw(":message")),
        (":outside", ":text", Value::String("unrelated".into())),
        (":fan", ":likes", kw(":root")),
        (":tag", ":tags", kw(":left")),
    ]
    .into_iter()
    .map(|(e, a, v)| vec![Value::Ref(entity(e)), kw(a), v])
    .collect::<Vec<_>>();
    facts.sort();
    facts
}

#[test]
fn update_message_cascade() {
    for bound_parent in [false, true] {
        for chunk in [1, 1_000_000] {
            let dir = tempfile::tempdir_in(".").unwrap();
            let path = dir.path().join("cascade.graph");
            let db = Minigraf::open(&path).unwrap();
            db.execute(&fixture()).unwrap();
            db.checkpoint().unwrap();
            rules(&db);
            let mut tx = db
                .begin_write_with(TxOptions::new().chunk_facts(chunk))
                .unwrap();
            earlier(&mut tx);
            work_events();
            tx.execute_with(
                &statement(bound_parent),
                &[("root", BindValue::Entity(entity(":root")))],
            )
            .unwrap();
            let events = work_events();
            assert_work(&events);
            assert!(events.get("examined_magic_seed").copied().unwrap_or(0) > 0);
            assert!(
                rows(tx.execute(ALL).unwrap()) == expected(),
                "pre-commit cascade state"
            );
            tx.commit().unwrap();
            assert!(
                rows(db.execute(ALL).unwrap()) == expected(),
                "committed cascade state"
            );
            db.kill();
            let db = Minigraf::open(&path).unwrap();
            assert!(
                rows(db.execute(ALL).unwrap()) == expected(),
                "reopened cascade state"
            );
            assert!(db.verify().unwrap().is_ok());
        }
    }
}

fn unrelated(n: usize, same_attribute: bool) -> (String, Vec<Vec<Value>>) {
    let mut command = String::from("(transact [");
    let mut expected = Vec::new();
    for i in 0..n {
        let name = format!(":unrelated{i}");
        let attribute = if same_attribute {
            [
                ":reply-of",
                ":likes",
                ":tags",
                ":kind",
                ":text",
                ":selected",
            ][i % 6]
        } else {
            ":unrelated"
        };
        let (literal, value) = if attribute == ":kind" {
            (":message".into(), Value::Keyword(":message".into()))
        } else if (i / 6) % 2 == 0 {
            (reference(":elsewhere"), Value::Ref(entity(":elsewhere")))
        } else {
            (":elsewhere".into(), Value::Keyword(":elsewhere".into()))
        };
        write!(command, "[{name} {attribute} {literal}]").unwrap();
        expected.push(vec![
            Value::Ref(entity(&name)),
            Value::Keyword(attribute.into()),
            value,
        ]);
    }
    command.push_str("])");
    (command, expected)
}

fn growth_run(
    source: &str,
    n: usize,
    same_attribute: bool,
) -> Vec<(BTreeMap<&'static str, u64>, usize)> {
    let dir = tempfile::tempdir_in(".").unwrap();
    let path = dir.path().join("growth.graph");
    let options = OpenOptions::new()
        .transaction_chunk_facts(1_000_000)
        .wal_checkpoint_threshold(usize::MAX);
    let mut db = Minigraf::open_with_options(&path, options.clone()).unwrap();
    db.execute(&fixture()).unwrap();
    let (growth, mut remaining) = unrelated(n, same_attribute);
    if !matches!(source, "staged" | "working") {
        db.execute(&growth).unwrap();
    }
    if source == "durable" {
        db.checkpoint().unwrap();
    } else if source == "wal" {
        db.kill();
        db = Minigraf::open_with_options(&path, options).unwrap();
        assert_eq!(
            db.inner.fact_storage.snapshot().unwrap().pending_len(),
            n + 29
        );
    }
    rules(&db);
    let mut tx = db.begin_write().unwrap();
    if matches!(source, "staged" | "working") {
        tx.execute(&growth).unwrap();
    }
    earlier(&mut tx);
    if source == "working" {
        tx.state
            .become_large(&mut tx.guard.ctx, Current::Small(vec![]))
            .unwrap();
        assert!(tx.state.large.is_some());
    } else {
        assert!(tx.state.large.is_none());
    }
    remaining.extend(expected());
    remaining.sort();
    let mut measurements = Vec::new();
    for repeat in 0..3 {
        if repeat != 0 {
            tx.execute(&fixture()).unwrap();
            earlier(&mut tx);
        }
        // #762: pending/staged value probes may inspect that attribute's records once per read.
        let command = if same_attribute && matches!(source, "pending" | "wal" | "staged") {
            statement(false).replace(":max-work 10000", ":max-work 100000000")
        } else {
            statement(false)
        };
        work_events();
        crate::incoming::enumeration();
        let result = tx.execute_with(&command, &[("root", BindValue::Entity(entity(":root")))]);
        let events = work_events();
        let enumerated = crate::incoming::enumeration().0;
        assert!(
            result.is_ok(),
            "source={source}, n={n}, same={same_attribute}, repeat={repeat}, events={events:?}"
        );
        assert_work(&events);
        assert!(
            rows(tx.execute(ALL).unwrap()) == remaining,
            "{source}, n={n}, repeat={repeat}"
        );
        measurements.push((events, enumerated));
    }
    tx.rollback();
    measurements
}

#[test]
fn update_unrelated_growth() {
    for source in ["durable", "pending", "wal", "staged", "working"] {
        let baseline = growth_run(source, 0, false);
        let grown = growth_run(source, 100_000, false);
        for (repeat, ((before, enumerated_before), (after, enumerated_after))) in
            baseline.iter().zip(&grown).enumerate()
        {
            assert_eq!(
                after.get("work_charged"),
                before.get("work_charged"),
                "{source}: other attributes"
            );
            let catch_up = if source == "staged" && repeat == 0 {
                100_000
            } else {
                0
            };
            let mut before = before.clone();
            let mut after = after.clone();
            assert_eq!(
                after.remove("examined_staged_catch_up").unwrap_or(0),
                before.remove("examined_staged_catch_up").unwrap_or(0) + catch_up,
                "{source}: only the first read indexes unrelated staged facts"
            );
            assert_eq!(
                *enumerated_after,
                *enumerated_before + catch_up as usize,
                "{source}: unrelated enumeration/copy/index"
            );
            assert_eq!(after, before, "{source}: independent discovery events");
        }
        if matches!(source, "durable" | "working") {
            let grown = growth_run(source, 100_000, true);
            for ((before, enumerated_before), (after, enumerated_after)) in
                baseline.iter().zip(&grown)
            {
                assert_eq!(
                    after.get("work_charged"),
                    before.get("work_charged"),
                    "{source}: same attributes"
                );
                assert_eq!(
                    enumerated_after, enumerated_before,
                    "{source}: unrelated enumeration/copy/index"
                );
                assert_eq!(after, before, "{source}: independent discovery events");
            }
        }
    }
}

#[test]
fn update_unrelated_growth_attribute_overlay() {
    for source in ["pending", "wal", "staged"] {
        let baseline = growth_run(source, 0, true);
        let small = growth_run(source, 1_000, true);
        let large = growth_run(source, 100_000, true);
        for (((base, base_enumerated), (small, small_enumerated)), (large, large_enumerated)) in
            baseline.iter().zip(&small).zip(&large)
        {
            let work =
                |events: &BTreeMap<&str, u64>| events.get("work_charged").copied().unwrap_or(0);
            // Allow batch-boundary lookahead when comparing the two growth scales.
            assert!(
                work(large) - work(base) <= 101 * (work(small) - work(base)),
                "{source}: attribute work must grow proportionally"
            );
            assert!(
                large_enumerated - base_enumerated <= 101 * (small_enumerated - base_enumerated),
                "{source}: attribute enumeration must grow at most linearly"
            );
        }
    }
}

#[test]
fn ref_probe_preserves_edge_representatives() {
    for durable in [false, true] {
        let dir = tempfile::tempdir_in(".").unwrap();
        let db = Minigraf::open(dir.path().join("typed.graph")).unwrap();
        db.execute(&fixture()).unwrap();
        db.execute(&format!(
            "(transact [[:seed :parent :root] [:seed :parent {}] [:seed :parent 1]])",
            reference(":root")
        ))
        .unwrap();
        if durable {
            db.checkpoint().unwrap();
        }
        for equality in ["(= ?edge ?p)", "(= ?p ?edge)"] {
            let query = format!(
                "(query [:find ?e ?edge :where [:seed :parent ?p] [?e :reply-of ?edge] [(ref? ?edge)] [{equality}] :any-valid-time])"
            );
            let mut expected = Vec::new();
            for name in [":left", ":right", ":detached"] {
                for _ in 0..2 {
                    expected.push(vec![Value::Ref(entity(name)), Value::Ref(entity(":root"))]);
                }
            }
            expected.sort();
            assert!(rows(db.execute(&query).unwrap()) == expected);
        }
        for equality in ["(= ?e ?p)", "(= ?p ?e)"] {
            let query = format!(
                "(query [:find ?e :where [:seed :parent ?p] [?e :kind :message] [{equality}] [(ref? ?e)] :any-valid-time])"
            );
            assert!(
                rows(db.execute(&query).unwrap()) == vec![vec![Value::Ref(entity(":root"))]; 2]
            );
        }
        let query = "(query [:find ?e :where [:seed :parent ?p] [(ref? ?p)] [?e :reply-of ?p] :any-valid-time])";
        let mut expected: Vec<_> = [":left", ":right", ":detached", ":alias-root"]
            .into_iter()
            .map(|n| vec![Value::Ref(entity(n))])
            .collect();
        expected.sort();
        assert!(
            rows(db.execute(query).unwrap()) == expected,
            "a shared parent's Ref does not prove the edge stored one"
        );
    }
}
