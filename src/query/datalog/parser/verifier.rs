//! Bounded-exhaustive check of the parser against `tests/grammar/grammar.pest` (#643).
//!
//! For every generated input `s` (design:
//! `docs/superpowers/specs/2026-10-20-grammar-drift-verifier-design.md`):
//!
//! 1. pest rejects `s` ⇒ the parser rejects `s`;
//! 2. pest accepts `s` ⇒ the parser accepts `s`, or rejects it with a code in [`SEMANTIC`].
//!
//! Two levels generate the inputs, both deterministically:
//!
//! - lexical: every string of 1 to 3 characters over [`alphabet`], pest's
//!   `edn_value_only` against [`parse_edn`];
//! - structural: every balanced sequence of up to `k` [`TOKENS`] in the hole of each of
//!   [`TEMPLATES`], pest's `command` against [`parse_datalog_command`]. `k` is
//!   `MINIGRAF_GRAMMAR_BOUND` (default [`DEFAULT_BOUND`]).
//!
//! Drift that exists today is listed in [`KNOWN_DRIFT`]. Each failing input is put down
//! to its first cause in text order ([`lexical_cause`], [`structural_cause`]), so it
//! matches at most one entry. A failure with no known cause fails the test, and so does
//! an entry that no failure matches once `k` reaches its `min_k`: a fix removes its entry.

use super::{parse_datalog_command, parse_edn};
use crate::error::MinigrafError;
use pest::Parser as _;
use std::fmt::Write as _;

#[derive(pest_derive::Parser)]
#[grammar = "tests/grammar/grammar.pest"]
struct G;

const DEFAULT_BOUND: usize = 3;

/// Fillers of up to this many tokens are also joined with no separators, including at
/// both template boundaries (`parse_edn` and pest each read `:find?e` as one keyword,
/// so the lexical level cannot see how glued tokens split).
const GLUE_BOUND: usize = 3;

const LEXICAL_MAX_LEN: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Outcome {
    Accept,
    Reject(&'static str),
}

fn outcome<T>(r: anyhow::Result<T>) -> Outcome {
    match r {
        Ok(_) => Outcome::Accept,
        Err(e) => Outcome::Reject(MinigrafError::from(e).code()),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Level {
    Lexical,
    Structural,
}

// ── Inputs ────────────────────────────────────────────────────────────────

/// Printable ASCII, then `\t \n \r`, then non-ASCII stand-ins: a letter, a CJK
/// character, an Arabic-Indic digit and a no-break space.
fn alphabet() -> Vec<char> {
    let mut a: Vec<char> = (0x20u8..=0x7E).map(char::from).collect();
    a.extend(['\t', '\n', '\r', 'é', '名', '٣', '\u{00A0}']);
    a
}

const TOKENS: [&str; 50] = [
    "(",
    ")",
    "[",
    "]",
    "{",
    "}",
    "update",
    ":assert",
    ":retract",
    ":max-work",
    ":max-writes",
    ":valid-to",
    "ref?",
    "keyword?",
    "query",
    "transact",
    "rule",
    "not",
    "not-join",
    "or",
    "and",
    ":find",
    ":where",
    ":with",
    ":as-of",
    ":valid-at",
    ":any-valid-time",
    ":over",
    ":order-by",
    ":limit",
    ":offset",
    ":query-memory-limit",
    ":max-iterations",
    ":distinct",
    ":asc",
    ":desc",
    ":rows",
    "preceding",
    ":valid-from",
    ":foo",
    "?x",
    "?y",
    "foo",
    "1",
    "1.5",
    "\"2024-01-01T00:00:00Z\"",
    "<",
    "$s",
    "#uuid \"550e8400-e29b-41d4-a716-446655440000\"",
    "#{",
];

/// Bracket token → `(kind, opens)`.
fn bracket(t: u8) -> Option<(u8, bool)> {
    (t < 6).then_some((t / 2, t.is_multiple_of(2)))
}

/// `(prefix, suffix)`: the hole sits between them. Each puts the hole where a short
/// filler can complete a clause.
const TEMPLATES: [(&str, &str); 22] = [
    ("(update [", "])"),
    (
        "(update [:where [?x :a ?y] :assert [[?x :b ?y]] :max-work 1 :max-writes 1 ",
        "])",
    ),
    (
        "(update [:where [?x :a ?y] :assert [",
        "] :max-work 1 :max-writes 1])",
    ),
    (
        "(update [:where [?x :a ?y] :assert [[?x :b ?y]] :max-work ",
        " :max-writes 1])",
    ),
    (
        "(update [:where [?x :a ?y] :assert [[?x :b ?y]] :max-work 1 :max-writes 1 :valid-from ",
        "])",
    ),
    ("(query [", "])"),
    ("(query [:find", ":where [?x :a ?y]])"),
    ("(query [:find ?x :where [?x :a ?y]", "])"),
    ("(query [:find ?x :where [?x :a ?y] (not", ")])"),
    ("(query [:find ?x :where [?x :a ?y] (not-join [?x]", ")])"),
    ("(query [:find ?x :where [?x :a ?y] (or", ")])"),
    ("(query [:find ?x :where [?x :a ?y] (or-join [?x]", ")])"),
    ("(query [:find ?x :where [?x :a ?y] (or (and", "))])"),
    ("(query [:find ?x (sum ?y :over (", ")) :where [?x :a ?y]])"),
    (
        "(query [:find ?x (sum ?y :over (:order-by ?y ",
        ")) :where [?x :a ?y]])",
    ),
    ("(query [:find ?x :where [?x :a ?y] :order-by [", "]])"),
    ("(transact [", "])"),
    ("(transact [[:a :b 1", "]])"),
    ("(transact {", "} [[:a :b 1]])"),
    ("(retract [", "])"),
    ("(rule [(", ") [?x :a 1]])"),
    ("(rule [(foo ?x)", "])"),
];

/// Calls `f` on every balanced filler of exactly `len` tokens, in token-index order.
fn each_filler(len: usize, f: &mut impl FnMut(&[u8])) {
    fn go(buf: &mut Vec<u8>, stack: &mut Vec<u8>, len: usize, f: &mut impl FnMut(&[u8])) {
        let left = len - buf.len();
        if left == 0 {
            if stack.is_empty() {
                f(buf);
            }
            return;
        }
        for t in 0..TOKENS.len() as u8 {
            match bracket(t) {
                // Every open bracket needs a closer in the tokens left after this one.
                Some((kind, true)) if stack.len() < left - 1 => {
                    stack.push(kind);
                    buf.push(t);
                    go(buf, stack, len, f);
                    buf.pop();
                    stack.pop();
                }
                Some((kind, false)) if stack.last() == Some(&kind) => {
                    stack.pop();
                    buf.push(t);
                    go(buf, stack, len, f);
                    buf.pop();
                    stack.push(kind);
                }
                None if stack.len() < left => {
                    buf.push(t);
                    go(buf, stack, len, f);
                    buf.pop();
                }
                _ => {}
            }
        }
    }
    go(&mut Vec::new(), &mut Vec::new(), len, f);
}

fn bound() -> usize {
    std::env::var("MINIGRAF_GRAMMAR_BOUND")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_BOUND)
}

// ── Semantic codes ────────────────────────────────────────────────────────

/// A code that an input `grammar.pest` accepts can raise, with such an input. Every
/// site that raises a listed code must be semantic; the comment above each entry
/// gives the sites (`parser.rs`) and why.
struct Semantic {
    code: &'static str,
    witness: &'static str,
}

const SEMANTIC: &[Semantic] = &[
    // update_section* permits missing required sections and repeated sections.
    Semantic {
        code: "PRS-127",
        witness: "(update [:where [?x :a ?y] :assert [[?x :a ?y]] :max-work 1])",
    },
    // Template variables must be bound in the outer :where scope.
    Semantic {
        code: "PRS-129",
        witness: "(update [:where [?x :a ?y] :assert [[?x :a ?z]] :max-work 1 :max-writes 1])",
    },
    // parse_query: `:with` without an aggregate in `:find` (the reference's Semantic
    // Constraints).
    Semantic {
        code: "PRS-021",
        witness: "(query [:find ?x :with ?y :where [?x :a ?y]])",
    },
    // parse_query: a `:with` variable no `:where` clause binds.
    Semantic {
        code: "PRS-022",
        witness: "(query [:find (count ?x) :with ?z :where [?x :a ?y]])",
    },
    // parse_query, two sites: a `:find` variable, or a window's variable, that no
    // `:where` clause binds (#406).
    Semantic {
        code: "PRS-080",
        witness: "(query [:find ?z :where [?x :a ?y]])",
    },
    // parse_window: a window's `:over` without `:order-by` (`over_option*` allows none).
    Semantic {
        code: "PRS-084",
        witness: "(query [:find ?x (sum ?y :over ()) :where [?x :a ?y]])",
    },
    // parse_window: the syntax is valid, but a position function has no
    // aggregate frame to bound.
    Semantic {
        code: "PRS-125",
        witness: "(query [:find (rank :over (:order-by ?y :rows 1 preceding)) :where [?x :a ?y]])",
    },
    // parse_query: a query option given twice (`query_section+` allows any repeat);
    // `:limit 1 :limit 1` is a 4-token filler (#306).
    Semantic {
        code: "INT-012",
        witness: "(query [:find ?x :where [?x :a ?y] :limit 1 :limit 1])",
    },
    // parse_query: a negative `:limit` (`integer_lit` takes a sign, #306).
    Semantic {
        code: "PRS-115",
        witness: "(query [:find ?x :where [?x :a ?y] :limit -1])",
    },
    // parse_query: a negative `:query-memory-limit` (`integer_lit` takes a
    // sign, #870).
    Semantic {
        code: "INT-015",
        witness: "(query [:find ?x :where [?x :a ?y] :query-memory-limit -1])",
    },
    // parse_query: `:offset` without `:order-by` (#306).
    Semantic {
        code: "PRS-116",
        witness: "(query [:find ?x :where [?x :a ?y] :offset 1])",
    },
    // parse_query: an `:order-by` entry no `:find` element equals, such as a
    // variable bound only in `:where`, or a list that is no aggregate (#306).
    Semantic {
        code: "PRS-117",
        witness: "(query [:find ?x :where [?x :a ?y] :order-by [?y]])",
    },
    // parse_query: an `:order-by` entry given twice (`order_entry+` allows a
    // repeat, #306).
    Semantic {
        code: "PRS-118",
        witness: "(query [:find ?x :where [?x :a ?y] :order-by [?x ?x]])",
    },
    // parse_rule: a rule body with no pattern or rule call (`rule_vector` allows
    // `where_clause*`).
    Semantic {
        code: "PRS-107",
        witness: "(rule [(foo ?x)])",
    },
];

fn is_semantic(code: &str) -> bool {
    SEMANTIC.iter().any(|s| s.code == code)
}

// ── Known drift ───────────────────────────────────────────────────────────

/// The cause a failing input is put down to. No drift is known today (#649, #650 and
/// #651 fixed the last); a new cause gets a variant, an entry in [`KNOWN_DRIFT`] and an
/// arm in [`lexical_cause`] or [`structural_cause`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cause {}

impl Cause {
    fn level(self) -> Level {
        match self {}
    }
}

struct Drift {
    cause: Cause,
    issue: u32,
    /// The smallest structural bound whose inputs show it (unused at the lexical level).
    min_k: usize,
}

const KNOWN_DRIFT: &[Drift] = &[];

/// The first cause, in text order, of a lexical failure.
fn lexical_cause(_text: &str) -> Option<Cause> {
    None
}

/// The first cause, in text order, of a structural failure, read from the parser's EDN
/// tree of the input ([`parse_edn`]), which splits glued tokens as the parser does.
fn structural_cause(_text: &str) -> Option<Cause> {
    None
}

// ── The check ─────────────────────────────────────────────────────────────

/// Which clause of the property an input breaks, if any.
fn failure(pest_ok: bool, parser: Outcome) -> Option<String> {
    match (pest_ok, parser) {
        (false, Outcome::Accept) => Some("pest rejects, parser accepts".to_string()),
        (true, Outcome::Reject(code)) if !is_semantic(code) => Some(format!(
            "pest accepts, parser rejects with syntax code {code}"
        )),
        _ => None,
    }
}

/// How many failures an entry matched, and the first.
#[derive(Default, Clone)]
struct Hits {
    count: u64,
    first: Option<String>,
}

impl Hits {
    fn add(&mut self, shown: &str) {
        self.count += 1;
        if self.first.is_none() {
            self.first = Some(shown.to_string());
        }
    }

    fn merge(&mut self, other: Hits) {
        self.count += other.count;
        if self.first.is_none() {
            self.first = other.first;
        }
    }
}

const SHOWN: usize = 20;

#[derive(Default)]
struct Report {
    inputs: u64,
    /// One per [`KNOWN_DRIFT`] entry.
    known: Vec<Hits>,
    /// Failures with no known cause, by reason.
    unknown: Vec<(String, Hits)>,
    /// The first [`SHOWN`] failures with no known cause.
    unknown_shown: Vec<String>,
}

impl Report {
    fn new() -> Self {
        Report {
            known: vec![Hits::default(); KNOWN_DRIFT.len()],
            ..Report::default()
        }
    }

    fn check(&mut self, level: Level, text: &str, pest_ok: bool, parser: Outcome) {
        self.inputs += 1;
        let Some(why) = failure(pest_ok, parser) else {
            return;
        };
        let cause = match level {
            Level::Lexical => lexical_cause(text),
            Level::Structural => structural_cause(text),
        };
        let shown = format!("{text:?} ({why})");
        match KNOWN_DRIFT.iter().position(|d| Some(d.cause) == cause) {
            Some(i) => self.known[i].add(&shown),
            None => {
                if self.unknown_shown.len() < SHOWN {
                    self.unknown_shown.push(shown.clone());
                }
                match self.unknown.iter_mut().find(|(w, _)| *w == why) {
                    Some((_, hits)) => hits.add(&shown),
                    None => {
                        let mut hits = Hits::default();
                        hits.add(&shown);
                        self.unknown.push((why, hits));
                    }
                }
            }
        }
    }

    /// Adds `other`, whose inputs come after this report's.
    fn merge(&mut self, other: Report) {
        self.inputs += other.inputs;
        for (h, o) in self.known.iter_mut().zip(other.known) {
            h.merge(o);
        }
        for (why, o) in other.unknown {
            match self.unknown.iter_mut().find(|(w, _)| *w == why) {
                Some((_, hits)) => hits.merge(o),
                None => self.unknown.push((why, o)),
            }
        }
        let room = SHOWN - self.unknown_shown.len();
        self.unknown_shown
            .extend(other.unknown_shown.into_iter().take(room));
    }

    /// Prints the entries' matches and fails on any failure with no known cause, or
    /// on an entry of `level` that matched nothing although `k` reaches it.
    fn finish(self, level: Level, k: usize) {
        let mut out = String::new();
        let mut stale = false;
        for (d, h) in KNOWN_DRIFT.iter().zip(&self.known) {
            if d.cause.level() != level {
                continue;
            }
            match &h.first {
                Some(first) => {
                    let _ = writeln!(
                        out,
                        "  known {:?} (#{}): {} inputs, first {first}",
                        d.cause, d.issue, h.count
                    );
                }
                None if level == Level::Lexical || k >= d.min_k => {
                    stale = true;
                    let _ = writeln!(
                        out,
                        "  STALE {:?} (#{}): matched no failing input; remove the entry",
                        d.cause, d.issue
                    );
                }
                None => {}
            }
        }
        let summary = format!("{level:?} level, k = {k}, {} inputs:\n{out}", self.inputs);
        if self.unknown.is_empty() && !stale {
            eprintln!("{summary}");
            return;
        }
        let mut msg = summary;
        if !self.unknown.is_empty() {
            msg.push_str("failures with no known cause, by reason:\n");
            for (why, h) in &self.unknown {
                let first = h.first.as_deref().unwrap_or("");
                let _ = writeln!(msg, "  {} x {why}; first {first}", h.count);
            }
            msg.push_str("the first of them:\n");
            for u in &self.unknown_shown {
                let _ = writeln!(msg, "  {u}");
            }
        }
        panic!("grammar drift:\n{msg}");
    }
}

/// Checks every string of `len` characters whose first character is in `first`.
fn check_lexical(chars: &[char], len: usize, first: std::ops::Range<usize>) -> Report {
    let mut report = Report::new();
    let mut digits = vec![0usize; len];
    digits[0] = first.start;
    let mut text = String::new();
    loop {
        text.clear();
        text.extend(digits.iter().map(|&d| chars[d]));
        let pest_ok = G::parse(Rule::edn_value_only, &text).is_ok();
        report.check(Level::Lexical, &text, pest_ok, outcome(parse_edn(&text)));
        // Odometer step: the last digit turns fastest.
        let mut i = len - 1;
        loop {
            digits[i] += 1;
            if digits[i] < if i == 0 { first.end } else { chars.len() } {
                break;
            }
            if i == 0 {
                return report;
            }
            digits[i] = 0;
            i -= 1;
        }
    }
}

fn check_template(template: usize, k: usize) -> Report {
    let (prefix, suffix) = TEMPLATES[template];
    let mut report = Report::new();
    let mut text = String::new();
    for len in 0..=k {
        each_filler(len, &mut |filler| {
            for sep in [" ", ""] {
                if sep.is_empty() && len > GLUE_BOUND {
                    continue;
                }
                text.clear();
                text.push_str(prefix);
                for &t in filler {
                    text.push_str(sep);
                    text.push_str(TOKENS[usize::from(t)]);
                }
                text.push_str(sep);
                text.push_str(suffix);
                let pest_ok = G::parse(Rule::command, &text).is_ok();
                let parser = outcome(parse_datalog_command(&text));
                report.check(Level::Structural, &text, pest_ok, parser);
            }
        });
    }
    report
}

/// Runs `jobs` on scoped threads and merges their reports in job order.
fn run<J: Send>(jobs: Vec<J>, f: impl Fn(J) -> Report + Sync) -> Report {
    let f = &f;
    std::thread::scope(|s| {
        let handles: Vec<_> = jobs.into_iter().map(|j| s.spawn(move || f(j))).collect();
        let mut total = Report::new();
        for h in handles {
            total.merge(h.join().expect("verifier worker panicked"));
        }
        total
    })
}

#[test]
fn lexical_level() {
    let chars = alphabet();
    assert_eq!(chars.len(), 102, "alphabet size");
    let n = chars.len();
    let parts = std::thread::available_parallelism().map_or(4, |p| p.get().min(n));
    // One job per (length, range of first characters), in input order.
    let jobs: Vec<_> = (1..=LEXICAL_MAX_LEN)
        .flat_map(|len| (0..parts).map(move |p| (len, p * n / parts..(p + 1) * n / parts)))
        .collect();
    run(jobs, |(len, first)| check_lexical(&chars, len, first)).finish(Level::Lexical, 0);
}

#[test]
fn structural_level() {
    let k = bound();
    run((0..TEMPLATES.len()).collect(), |t| check_template(t, k)).finish(Level::Structural, k);
}

#[test]
fn filler_counts_match_the_spec() {
    let count = |k: usize| {
        let mut n = 0u64;
        for len in 0..=k {
            each_filler(len, &mut |_| n += 1);
        }
        n
    };
    // 44 non-bracket tokens and three bracket kinds.
    assert_eq!(count(3), 87_564);
    assert_eq!(count(4), 3_870_526);
}

#[test]
fn semantic_witnesses_raise_their_code() {
    for s in SEMANTIC {
        assert!(
            G::parse(Rule::command, s.witness).is_ok(),
            "pest rejects the witness of {}",
            s.code
        );
        assert_eq!(
            outcome(parse_datalog_command(s.witness)),
            Outcome::Reject(s.code),
            "witness of {}",
            s.code
        );
    }
}
