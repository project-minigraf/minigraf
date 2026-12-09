#![cfg(not(target_arch = "wasm32"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use minigraf::{Minigraf, OpenOptions, QueryResult, TxOptions, Value};
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use std::collections::BTreeMap;
use uuid::Uuid;

type Triple = (u8, u8, u8);
type State = BTreeMap<Triple, Window>;

fn entity(e: u8) -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, format!(":e{e}").as_bytes())
}

fn values() -> Vec<Value> {
    vec![
        Value::Null,
        Value::Integer(-1),
        Value::Integer(2),
        Value::Float(-0.0),
        Value::Float(0.0),
        Value::Float(1.5),
        Value::Boolean(false),
        Value::String("text".into()),
        Value::Keyword(":e0".into()),
        Value::Ref(entity(0)),
        Value::Ref(entity(1)),
        Value::Set(
            minigraf::ValueSet::new([Value::Integer(2), Value::Keyword(":e0".into())]).unwrap(),
        ),
    ]
}

fn literal(v: u8) -> String {
    match v {
        0 => "nil".into(),
        1 => "-1".into(),
        2 => "2".into(),
        3 => "-0.0".into(),
        4 => "0.0".into(),
        5 => "1.5".into(),
        6 => "false".into(),
        7 => "\"text\"".into(),
        8 => ":e0".into(),
        9 => format!("#uuid \"{}\"", entity(0)),
        10 => format!("#uuid \"{}\"", entity(1)),
        11 => "#{2 :e0}".into(),
        _ => panic!("value outside the model universe"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Window {
    Default,
    Early,
    Late,
    Invalid,
}

impl Window {
    fn sections(self) -> &'static str {
        match self {
            Self::Default => "",
            Self::Early => ":valid-from \"2000-01-01\" :valid-to \"2002-01-01\"",
            Self::Late => ":valid-from \"2001-01-01\" :valid-to \"3000-01-01\"",
            Self::Invalid => ":valid-from \"2002-01-01\" :valid-to \"2001-01-01\"",
        }
    }

    fn visible(self, at: u8) -> bool {
        matches!(
            (self, at),
            (_, 0) | (Self::Early, 1 | 2) | (Self::Late, 2 | 3)
        )
    }
}

fn selection(at: u8) -> &'static str {
    match at {
        0 => ":any-valid-time",
        1 => ":valid-at \"2000-01-01\"",
        2 => ":valid-at \"2001-01-01\"",
        3 => ":valid-at \"2002-01-01\"",
        _ => panic!("time outside the model grid"),
    }
}

#[derive(Clone, Debug)]
enum Statement {
    Literal {
        triple: Triple,
        retract: bool,
        window: Window,
    },
    Update {
        from: u8,
        to: u8,
        kind: u8,
        mode: u8,
        cap: usize,
        duplicate: bool,
        at: u8,
        window: Window,
    },
    NoWork,
}

impl Statement {
    fn text(&self) -> String {
        match self {
            Self::Literal { triple: (e, a, v), retract, window } => {
                let fact = format!("[:e{e} :a{a} {}]", literal(*v));
                if *retract {
                    format!("(retract [{fact}])")
                } else {
                    format!("(transact {{{}}} [{fact}])", window.sections())
                }
            }
            Self::Update { from, to, kind, mode, cap, duplicate, at, window } => {
                let predicate = match kind { 1 => "[(ref? ?v)]", 2 => "[(keyword? ?v)]", _ => "" };
                let template = format!("[?e :a{to} ?v]");
                let templates = if *duplicate { format!("{template} {template}") } else { template };
                let delta = match mode {
                    0 => format!(":assert [{templates}]"),
                    1 => format!(":retract [{templates}]"),
                    2 => format!(":assert [{templates}] :retract [[?e :a{from} ?v]]"),
                    _ => format!(":assert [{templates}] :retract [{templates}]"),
                };
                format!("(update [:where [?e :a{from} ?v] {predicate} {} {delta} {} :max-work 1000000 :max-writes {cap}])", selection(*at), window.sections())
            }
            Self::NoWork => "(update [:where [:seed :present true] :assert [[:seed :present true]] :max-work 0 :max-writes 1])".into(),
        }
    }

    fn delta(&self, state: &State) -> Result<BTreeMap<Triple, Option<Window>>, &'static str> {
        let mut delta = BTreeMap::new();
        match *self {
            Self::NoWork => return Err("QRY-016"),
            Self::Literal {
                triple,
                retract,
                window,
            } => {
                if !retract && window == Window::Invalid {
                    return Err("API-019");
                }
                delta.insert(triple, (!retract).then_some(window));
            }
            Self::Update {
                from,
                to,
                kind,
                mode,
                cap,
                at,
                window,
                ..
            } => {
                let matched: Vec<_> = state
                    .iter()
                    .filter(|((_, a, v), w)| {
                        *a == from
                            && w.visible(at)
                            && match kind {
                                1 => matches!(v, 9 | 10),
                                2 => *v == 8,
                                _ => true,
                            }
                    })
                    .map(|(k, _)| *k)
                    .collect();
                if !matched.is_empty() && (mode == 3 || (mode == 2 && from == to)) {
                    return Err("QRY-018");
                }
                for (e, _, v) in matched {
                    delta.insert((e, to, v), (mode != 1).then_some(window));
                    if mode == 2 {
                        delta.insert((e, from, v), None);
                    }
                }
                if delta.len() > cap {
                    return Err("QRY-017");
                }
                if mode != 1 && !delta.is_empty() && window == Window::Invalid {
                    return Err("API-019");
                }
            }
        }
        Ok(delta)
    }
}

fn observed(result: QueryResult) -> (Vec<Triple>, usize) {
    let QueryResult::QueryResults { results, .. } = result else {
        panic!("expected rows");
    };
    let pool = values();
    let mut out = Vec::new();
    let mut seeds = 0;
    for row in results {
        let [Value::Ref(e), Value::Keyword(a), v] = row.as_slice() else {
            panic!("expected triple");
        };
        if a == ":present" {
            seeds += 1;
            assert!(
                *e == Uuid::new_v5(&Uuid::NAMESPACE_OID, b":seed") && *v == Value::Boolean(true)
            );
            continue;
        }
        let e = (0..4).find(|i| entity(*i) == *e).expect("known entity");
        let a = (0..3)
            .find(|i| format!(":a{i}") == *a)
            .expect("known attribute");
        let v = pool
            .iter()
            .position(|candidate| match (candidate, v) {
                (Value::Float(x), Value::Float(y)) => x.to_bits() == y.to_bits(),
                _ => candidate == v,
            })
            .expect("known typed value");
        out.push((e, a, u8::try_from(v).unwrap()));
    }
    out.sort();
    (out, seeds)
}

fn check(
    execute: &mut dyn FnMut(&str) -> QueryResult,
    state: &State,
    as_of: Option<usize>,
) -> Result<(), TestCaseError> {
    for at in 0..4 {
        let temporal = as_of.map_or(String::new(), |n| format!(":as-of {n}"));
        let query = format!(
            "(query [:find ?e ?a ?v :where [?e ?a ?v] {} {temporal}])",
            selection(at)
        );
        let (actual, seeds) = observed(execute(&query));
        prop_assert_eq!(seeds, usize::from(at == 0 && as_of != Some(0)));
        let expected: Vec<_> = state
            .iter()
            .filter(|(_, w)| w.visible(at))
            .map(|(k, _)| *k)
            .collect();
        prop_assert_eq!(actual, expected, "at={}, as-of={:?}", at, as_of);
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct Step {
    statements: Vec<Statement>,
    commit: bool,
    maintenance: u8,
    promote: bool,
    history: usize,
}

fn arb_window() -> impl Strategy<Value = Window> {
    prop_oneof![
        Just(Window::Default),
        Just(Window::Early),
        Just(Window::Late),
        Just(Window::Invalid)
    ]
}

fn arb_statement() -> impl Strategy<Value = Statement> {
    prop_oneof![
        4 => ((0u8..4, 0u8..3, 0u8..12), any::<bool>(), arb_window())
            .prop_map(|(triple, retract, window)| Statement::Literal { triple, retract, window }),
        6 => (0u8..3, 0u8..3, 0u8..3, 0u8..4, prop_oneof![Just(0usize), Just(1), Just(512)], any::<bool>(), 0u8..4, arb_window())
            .prop_map(|(from, to, kind, mode, mut cap, duplicate, at, window)| {
                // Isolate conflict precedence from write exhaustion.
                if mode == 3 || (mode == 2 && from == to) { cap = 512; }
                Statement::Update { from, to, kind, mode, cap, duplicate, at, window }
            }),
        1 => Just(Statement::NoWork),
    ]
}

fn run(steps: Vec<Step>) -> Result<(), TestCaseError> {
    let dir = tempfile::tempdir_in(".").unwrap();
    let path = dir.path().join("model.graph");
    let options = OpenOptions::new()
        .wal_checkpoint_threshold(usize::MAX)
        .transaction_chunk_facts(1_000_000);
    let mut db = Minigraf::open_with_options(&path, options.clone()).unwrap();
    db.execute("(transact [[:seed :present true]])").unwrap();
    let mut initial = String::from("(transact {");
    initial.push_str(Window::Early.sections());
    initial.push_str("} [");
    let mut state = State::new();
    for v in 0..12 {
        initial.push_str(&format!("[:e0 :a0 {}]", literal(v)));
        state.insert((0, 0, v), Window::Early);
    }
    initial.push_str("])");
    db.execute(&initial).unwrap();
    let mut history = vec![State::new(), State::new(), state.clone()];
    for step in steps {
        #[cfg(feature = "test-hooks")]
        let _chunk = minigraf::__tx_chunk_facts(step.promote.then_some(2));
        let chunk = if step.promote { 2 } else { 1_000_000 };
        let mut tx = db
            .begin_write_with(TxOptions::new().chunk_facts(chunk))
            .unwrap();
        let mut staged = state.clone();
        let mut wrote = false;
        for statement in step.statements {
            let expected = statement.delta(&staged);
            let result = tx.execute(&statement.text());
            match expected {
                Err(code) => {
                    prop_assert!(result.is_err(), "expected {} for {:?}", code, statement);
                    prop_assert_eq!(
                        result.unwrap_err().code(),
                        code,
                        "statement={:?}",
                        statement
                    );
                }
                Ok(delta) => {
                    prop_assert!(
                        result.is_ok(),
                        "statement={:?}, error={}",
                        statement,
                        result.err().map_or(String::new(), |e| e.to_string())
                    );
                    wrote |= !delta.is_empty();
                    for (key, window) in delta {
                        if let Some(window) = window {
                            staged.insert(key, window);
                        } else {
                            staged.remove(&key);
                        }
                    }
                }
            }
            check(&mut |q| tx.execute(q).unwrap(), &staged, None)?;
            let as_of = step.history % history.len();
            check(
                &mut |q| tx.execute(q).unwrap(),
                &history[as_of],
                Some(as_of),
            )?;
        }
        if step.commit {
            tx.commit().unwrap();
            if wrote {
                state = staged;
                history.push(state.clone());
            }
        } else {
            tx.rollback();
        }
        prop_assert_eq!(
            db.current_tx_count(),
            u64::try_from(history.len() - 1).unwrap()
        );
        if step.maintenance == 1 {
            db.checkpoint().unwrap();
        }
        if step.maintenance >= 2 {
            if step.maintenance == 3 {
                db.checkpoint().unwrap();
            }
            drop(db);
            db = Minigraf::open_with_options(&path, options.clone()).unwrap();
        }
        check(&mut |q| db.execute(q).unwrap(), &state, None)?;
        for (as_of, past) in history.iter().enumerate() {
            check(&mut |q| db.execute(q).unwrap(), past, Some(as_of))?;
        }
    }
    prop_assert!(db.verify().unwrap().is_ok());
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(std::env::var("PROPTEST_CASES").ok().and_then(|s| s.parse().ok()).unwrap_or(16)))]
    #[test]
    fn update_model(steps in prop::collection::vec(
        (prop::collection::vec(arb_statement(), 1..7), any::<bool>(), 0u8..4, any::<bool>(), any::<usize>())
            .prop_map(|(statements, commit, maintenance, promote, history)| Step { statements, commit, maintenance, promote, history }),
        1..17,
    )) {
        run(steps)?;
    }
}

#[test]
fn update_model_lifecycle() {
    for promote in [false, true] {
        let update = |mode, cap, window| Statement::Update {
            from: 0,
            to: 1,
            kind: 0,
            mode,
            cap,
            duplicate: true,
            at: 0,
            window,
        };
        run(vec![
            Step {
                statements: vec![
                    update(0, 1, Window::Late),
                    update(3, 512, Window::Late),
                    update(0, 512, Window::Invalid),
                    Statement::NoWork,
                    update(0, 512, Window::Late),
                    Statement::Literal {
                        triple: (0, 1, 9),
                        retract: true,
                        window: Window::Default,
                    },
                ],
                commit: true,
                maintenance: 2,
                promote,
                history: 2,
            },
            Step {
                statements: vec![update(2, 512, Window::Early)],
                commit: false,
                maintenance: 1,
                promote,
                history: 3,
            },
            Step {
                statements: vec![update(2, 512, Window::Early)],
                commit: true,
                maintenance: 3,
                promote,
                history: 2,
            },
            Step {
                statements: vec![Statement::Update {
                    from: 1,
                    to: 1,
                    kind: 1,
                    mode: 1,
                    cap: 512,
                    duplicate: true,
                    at: 2,
                    window: Window::Default,
                }],
                commit: true,
                maintenance: 2,
                promote,
                history: 3,
            },
        ])
        .unwrap();
    }
}
