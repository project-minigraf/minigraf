//! Query optimizer: index selection and join ordering for Datalog patterns.
//!
//! `plan_seeded` and `plan_after` order the engine's clause lists (`plan`,
//! for tests, has nothing seeded). Each assigns an `IndexHint` to each
//! pattern and sorts patterns by selectivity, on every build.
//!
//! [`reorder`] says whether this build reorders: patterns, `not`/`not-join`
//! clauses and `or` branches by cost, the `or` short-circuits (#250), and the
//! engine's `HashJoin` build side. Tests turn it off per thread to check that
//! no answer depends on the plan (#596).

use crate::query::datalog::types::{AttributeSpec, EdnValue, Expr, Pattern, UnaryOp, WhereClause};

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    /// Whether queries on this thread reorder; tests only.
    static REORDER: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Whether queries reorder clauses by cost: always, except in tests while
/// this thread's switch is off ([`set_reorder`]). The `wasm` feature no
/// longer turns it off: no answer depends on the plan (#594, #596).
#[inline]
pub(crate) fn reorder() -> bool {
    #[cfg(any(test, feature = "test-hooks"))]
    return REORDER.with(std::cell::Cell::get);
    #[cfg(not(any(test, feature = "test-hooks")))]
    true
}

/// Turns reordering on or off for queries on this thread until the guard
/// drops, which restores the previous setting.
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) fn set_reorder(on: bool) -> ReorderGuard {
    ReorderGuard(REORDER.with(|r| r.replace(on)))
}

/// Restores the previous [`set_reorder`] setting on drop.
#[cfg(any(test, feature = "test-hooks"))]
#[must_use = "reordering is restored when the guard drops"]
pub struct ReorderGuard(bool);

#[cfg(any(test, feature = "test-hooks"))]
impl Drop for ReorderGuard {
    fn drop(&mut self) {
        REORDER.with(|r| r.set(self.0));
    }
}

/// How the engine runs a `not` / `not-join` body (#546): the planner's
/// choice, or one form forced by a test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "test-hooks")),
    allow(dead_code, reason = "only tests force a form")
)]
pub enum Subplans {
    /// Hashed when the body allows it and no probe is cheaper (spec §4.4).
    Choose,
    /// Hashed whenever the body allows it.
    Hash,
    /// Always correlated: run once per outer row.
    Correlated,
}

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    /// How bodies on this thread run; tests only.
    static SUBPLANS: std::cell::Cell<Subplans> = const { std::cell::Cell::new(Subplans::Choose) };
}

/// How the engine runs a negation body or an `or` branch: [`Subplans::Choose`], except in
/// tests while this thread forces a form ([`set_subplans`]). Both forms give
/// the same rows.
#[inline]
pub(crate) fn subplans() -> Subplans {
    #[cfg(any(test, feature = "test-hooks"))]
    return SUBPLANS.with(std::cell::Cell::get);
    #[cfg(not(any(test, feature = "test-hooks")))]
    Subplans::Choose
}

/// Forces how bodies run on this thread until the guard drops, which
/// restores the previous setting.
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) fn set_subplans(mode: Subplans) -> SubplansGuard {
    SubplansGuard(SUBPLANS.with(|s| s.replace(mode)))
}

/// Restores the previous [`set_subplans`] setting on drop.
#[cfg(any(test, feature = "test-hooks"))]
#[must_use = "the setting is restored when the guard drops"]
pub struct SubplansGuard(Subplans);

#[cfg(any(test, feature = "test-hooks"))]
impl Drop for SubplansGuard {
    fn drop(&mut self) {
        SUBPLANS.with(|s| s.set(self.0));
    }
}

/// Which covering index to use for a given pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexHint {
    /// EAVT: entity-first scan. Also used when nothing is bound (full scan).
    Eavt,
    /// AEVT: attribute-first scan.
    Aevt,
    /// AVET: attribute + value equality / range lookup.
    Avet,
    /// VAET: reverse reference lookup (Ref value only, no attribute).
    Vaet,
}

/// Return true if the component is a logic variable (unbound).
fn is_variable(v: &EdnValue) -> bool {
    v.is_variable()
}

/// Return true if the value component is a bound entity literal (UUID/Ref).
fn is_entity_literal(v: &EdnValue) -> bool {
    matches!(v, EdnValue::Uuid(_))
}

/// Return true if the attribute is a bound (non-variable) real attribute.
/// Pseudo-attributes are never index-bound (they are not stored attributes).
fn attr_is_index_bound(a: &AttributeSpec) -> bool {
    match a {
        AttributeSpec::Real(edn) => !is_variable(edn),
        AttributeSpec::Pseudo(_) => false,
    }
}

/// Count the components of a pattern that are constants or variables in
/// `bound`. Higher score = more selective.
fn selectivity_score(p: &Pattern, bound: &std::collections::HashSet<String>) -> u8 {
    let fixed =
        |v: &EdnValue| !is_variable(v) || v.as_variable().is_some_and(|n| bound.contains(n));
    let e = fixed(&p.entity);
    let a = match &p.attribute {
        AttributeSpec::Real(edn) => fixed(edn),
        AttributeSpec::Pseudo(_) => false,
    };
    let v = fixed(&p.value);
    (e as u8).saturating_add(a as u8).saturating_add(v as u8)
}

/// Select the most efficient index for a single pattern.
///
/// Selection table:
///   Entity bound (± anything)         → EAVT
///   Attribute + Value (any non-Var)    → AVET
///   Attribute only                     → AEVT
///   Value is entity literal, no attr   → VAET (reverse traversal)
///   Nothing bound                      → EAVT (full scan)
pub fn select_index(p: &Pattern) -> IndexHint {
    let e_bound = !is_variable(&p.entity);
    let a_bound = attr_is_index_bound(&p.attribute);
    let v_bound = !is_variable(&p.value);

    if e_bound {
        return IndexHint::Eavt;
    }
    if a_bound && v_bound {
        return IndexHint::Avet;
    }
    if a_bound {
        return IndexHint::Aevt;
    }
    if v_bound && is_entity_literal(&p.value) {
        return IndexHint::Vaet;
    }
    // Nothing bound: full scan through EAVT
    IndexHint::Eavt
}

/// Collect all logic-variable names (`?foo`) referenced in an Expr tree.
pub(crate) fn expr_vars(expr: &Expr) -> Vec<String> {
    match expr {
        Expr::Var(s) => vec![s.clone()],
        Expr::Lit(_) | Expr::Slot(_) => vec![],
        Expr::BinOp(_, l, r) => {
            let mut vars = expr_vars(l);
            vars.extend(expr_vars(r));
            vars
        }
        Expr::UnaryOp(_, inner) => expr_vars(inner),
        Expr::CollectSet { entity, .. } => vec![entity.clone()],
    }
}

/// Collect the logic-variable names bound (output) by a Pattern.
/// Only Symbol values starting with `?` count — literals never bind.
pub(crate) fn pattern_bound_vars(p: &Pattern) -> Vec<String> {
    let mut vars = Vec::new();
    if is_variable(&p.entity)
        && let EdnValue::Symbol(s) = &p.entity
    {
        vars.push(s.clone());
    }
    if let AttributeSpec::Real(attr) = &p.attribute
        && is_variable(attr)
        && let EdnValue::Symbol(s) = attr
    {
        vars.push(s.clone());
    }
    if is_variable(&p.value)
        && let EdnValue::Symbol(s) = &p.value
    {
        vars.push(s.clone());
    }
    // The hidden metadata variables a source binds, or a pseudo-attribute
    // pattern reads (#594).
    vars.extend(p.hidden_vars().map(str::to_string));
    vars
}

/// Collect all logic-variable names referenced anywhere within a slice of where
/// clauses — used to determine a `Not`/`NotJoin` clause's dependency on preceding
/// bindings. Walks `Pattern` positions, `Expr` trees (+ output binding), nested
/// `Not`/`NotJoin` bodies, and `RuleInvocation` arguments.
pub(crate) fn clause_ref_vars(clauses: &[WhereClause]) -> std::collections::HashSet<String> {
    let mut vars = std::collections::HashSet::new();
    for clause in clauses {
        match clause {
            WhereClause::Pattern(p) => vars.extend(pattern_bound_vars(p)),
            WhereClause::Expr { expr, binding } => {
                vars.extend(expr_vars(expr));
                if let Some(b) = binding {
                    vars.insert(b.clone());
                }
            }
            WhereClause::Not(inner) => vars.extend(clause_ref_vars(inner)),
            WhereClause::NotJoin { clauses: inner, .. } => vars.extend(clause_ref_vars(inner)),
            WhereClause::RuleInvocation { args, .. } => {
                for a in args {
                    if let EdnValue::Symbol(s) = a
                        && s.starts_with('?')
                    {
                        vars.insert(s.clone());
                    }
                }
            }
            _ => {}
        }
    }
    vars
}

/// Plan a list of where clauses: assign index hints to Pattern entries, push Expr
/// entries to the earliest position where all their variables are bound by preceding
/// patterns, push `Not`/`NotJoin` entries to the earliest position where all their
/// required variables are bound by preceding patterns, and (non-wasm) sort patterns
/// by selectivity.
///
/// `Pattern`, `Expr`, `Not`, and `NotJoin` variants may be passed in. `Or`, `OrJoin`,
/// and top-level `RuleInvocation` are planned around this list and must not appear here.
///
/// A `Not`/`NotJoin` clause whose required variables (all body variables for `Not`;
/// `join_vars` for `NotJoin`) are never fully bound by any prefix of the planned
/// patterns is returned in the second element (`deferred`) rather than being placed —
/// it depends on a binding source outside this clause list (e.g. an `Or`/`OrJoin`
/// clause, which runs after this plan) and runs after that instead, to avoid running
/// it before its dependency is bound.
///
/// An `Expr` reading a variable that no pattern in the list and no `Expr` placed
/// before it binds is deferred the same way (#625), ahead of the deferred
/// `Not`/`NotJoin` clauses and in text order, since a deferred `not` may read what
/// it binds.
///
/// Returns `(interleaved, deferred)` where `interleaved` pairs each Pattern with
/// `Some(hint)` and each Expr/Not/NotJoin with `None`.
#[cfg(test)]
pub fn plan(
    clauses: Vec<WhereClause>,
) -> (Vec<(WhereClause, Option<IndexHint>)>, Vec<WhereClause>) {
    plan_seeded(clauses, &Default::default())
}

/// [`plan`] for a body whose variables in `seeded` come bound from the outer
/// row (#546): they count as constants for selectivity, and a clause that
/// reads only them may run before every pattern. Cost only: no answer
/// depends on the order.
pub(crate) fn plan_seeded(
    clauses: Vec<WhereClause>,
    seeded: &std::collections::HashSet<String>,
) -> (Vec<(WhereClause, Option<IndexHint>)>, Vec<WhereClause>) {
    plan_ordered(clauses, seeded, false)
}

/// [`plan_seeded`] for the clauses after a pattern that runs first, binding
/// `seeded` (a rule body's delta, #694): each next pattern shares a variable
/// with those bound before it when one does, the most selective of those as
/// the bound variables stand, so no pattern joins as a product while one
/// could join on a key. Cost only: no answer depends on the order.
pub(crate) fn plan_after(
    clauses: Vec<WhereClause>,
    seeded: &std::collections::HashSet<String>,
) -> (Vec<(WhereClause, Option<IndexHint>)>, Vec<WhereClause>) {
    plan_ordered(clauses, seeded, true)
}

fn type_predicate_vars(expr: &Expr) -> Vec<String> {
    match expr {
        Expr::UnaryOp(UnaryOp::RefQ | UnaryOp::KeywordQ, arg) => expr_vars(arg),
        Expr::UnaryOp(_, arg) => type_predicate_vars(arg),
        Expr::BinOp(_, left, right) => {
            let mut vars = type_predicate_vars(left);
            vars.extend(type_predicate_vars(right));
            vars
        }
        _ => Vec::new(),
    }
}

fn plan_ordered(
    clauses: Vec<WhereClause>,
    seeded: &std::collections::HashSet<String>,
    connected: bool,
) -> (Vec<(WhereClause, Option<IndexHint>)>, Vec<WhereClause>) {
    let type_binders: std::collections::HashMap<_, _> = clauses
        .iter()
        .flat_map(|clause| match clause {
            WhereClause::Expr { expr, .. } => type_predicate_vars(expr),
            _ => Vec::new(),
        })
        .filter_map(|var| {
            clauses.iter().find_map(|clause| match clause {
                WhereClause::Pattern(p) if pattern_bound_vars(p).contains(&var) => {
                    Some((var.clone(), p.clone()))
                }
                _ => None,
            })
        })
        .collect();
    // Separate into patterns (with hints), exprs, and not/not-join clauses.
    let mut patterns: Vec<(WhereClause, IndexHint)> = Vec::new();
    let mut pseudos: Vec<WhereClause> = Vec::new();
    let mut exprs: Vec<WhereClause> = Vec::new();
    let mut not_clauses: Vec<WhereClause> = Vec::new();

    for clause in clauses {
        match &clause {
            WhereClause::Pattern(p) if matches!(&p.attribute, AttributeSpec::Pseudo(a) if a.is_per_fact()) => {
                pseudos.push(clause)
            }
            WhereClause::Pattern(p) => {
                let hint = select_index(p);
                patterns.push((clause, hint));
            }
            WhereClause::Expr { .. } => exprs.push(clause),
            WhereClause::Not(_) | WhereClause::NotJoin { .. } => not_clauses.push(clause),
            // Other variants must not be passed to plan(); silently skip.
            _ => {}
        }
    }

    // Stable sort patterns by selectivity descending (when reordering).
    // Preserves original order for ties, ensuring deterministic output.
    if reorder() {
        patterns.sort_by_key(|(clause, _)| {
            if let WhereClause::Pattern(p) = clause {
                std::cmp::Reverse(selectivity_score(p, seeded))
            } else {
                std::cmp::Reverse(0u8)
            }
        });
    }

    if connected && reorder() {
        patterns = connect(patterns, seeded);
    }

    // Start with sorted patterns only.
    let mut result: Vec<(WhereClause, Option<IndexHint>)> = patterns
        .into_iter()
        .map(|(clause, hint)| (clause, Some(hint)))
        .collect();

    // Place each per-fact pseudo-attribute pattern (#594) after the pattern
    // that binds the metadata it reads (its source) and, when another pattern
    // binds its value variable, after that one too, so that it checks rather
    // than binds. It scans nothing, so selectivity does not order it.
    let pattern_vars: std::collections::HashSet<String> = result
        .iter()
        .filter_map(|(c, _)| match c {
            WhereClause::Pattern(p) => Some(pattern_bound_vars(p)),
            _ => None,
        })
        .flatten()
        .collect();
    for clause in pseudos {
        let WhereClause::Pattern(p) = &clause else {
            continue;
        };
        let mut required: std::collections::HashSet<String> =
            p.hidden_vars().map(str::to_string).collect();
        if let EdnValue::Symbol(v) = &p.value
            && pattern_vars.contains(v)
        {
            required.insert(v.clone());
        }
        let hint = select_index(p);
        let mut bound = seeded.clone();
        let mut insert_pos = result.len();
        for (pos, (c, _)) in result.iter().enumerate() {
            if required.is_subset(&bound) {
                insert_pos = pos;
                break;
            }
            if let WhereClause::Pattern(q) = c {
                bound.extend(pattern_bound_vars(q));
                if required.is_subset(&bound) {
                    insert_pos = pos + 1;
                    break;
                }
            }
        }
        result.insert(insert_pos, (clause, Some(hint)));
    }

    // Push each Expr to the earliest position where all its variables are bound.
    // An Expr reading a variable that no pattern here and no Expr placed before
    // it binds depends on a source outside this list (an Or/OrJoin, #625): it is
    // deferred, ahead of the deferred nots, which may read what it binds.
    let mut deferred: Vec<WhereClause> = Vec::new();
    let mut placeable: std::collections::HashSet<String> = seeded.clone();
    placeable.extend(result.iter().flat_map(|(c, _)| match c {
        WhereClause::Pattern(p) => pattern_bound_vars(p),
        _ => Vec::new(),
    }));
    for expr_clause in exprs {
        let (vars, out): (std::collections::HashSet<String>, Option<String>) =
            if let WhereClause::Expr { expr, binding } = &expr_clause {
                (expr_vars(expr).into_iter().collect(), binding.clone())
            } else {
                Default::default()
            };
        if !vars.is_subset(&placeable) {
            deferred.push(expr_clause);
            continue;
        }
        placeable.extend(out);

        let mut bound = seeded.clone();
        // Default: append at end (covers no-var Exprs and Exprs reading what an
        // Expr placed earlier binds).
        let mut insert_pos = result.len();

        if !vars.is_empty() && vars.is_subset(&bound) {
            insert_pos = 0;
        } else if !vars.is_empty() {
            for (pos, (clause, _)) in result.iter().enumerate() {
                if let WhereClause::Pattern(p) = clause {
                    bound.extend(pattern_bound_vars(p));
                    if vars.is_subset(&bound) {
                        insert_pos = pos + 1;
                        break;
                    }
                }
            }
        }

        // Type predicates need the representative from query text, not an earlier probe.
        if let WhereClause::Expr { expr, .. } = &expr_clause {
            for var in type_predicate_vars(expr) {
                if let Some(binder) = type_binders.get(&var)
                    && let Some(pos) = result.iter().position(
                        |(clause, _)| matches!(clause, WhereClause::Pattern(p) if p == binder),
                    )
                {
                    insert_pos = insert_pos.max(pos + 1);
                }
            }
        }
        result.insert(insert_pos, (expr_clause, None));
    }

    // Sort not/not-join clauses most-expensive-first: each `result.insert(pos, ..)`
    // below shifts an already-inserted clause at the same `pos` one slot later, so
    // processing in descending cost order lands the cheapest clause at `pos` last —
    // i.e. final relative order at any shared insertion point comes out ascending
    // (cheapest first), mirroring the executor's previous post-filter ordering.
    if reorder() {
        sort_by_cost(&mut not_clauses, true);
    }

    for nc in not_clauses {
        let required: std::collections::HashSet<String> = match &nc {
            // `?_`-prefixed vars are the wildcard idiom (e.g. `(not [?e :attr ?_x])`)
            // and never need to be bound by an outer clause — same convention the
            // NotJoin arm below already applies to `join_vars`, and that
            // `check_not_join_safety`/`outer_vars_from_clause` (parser.rs) apply.
            WhereClause::Not(body) => clause_ref_vars(body)
                .into_iter()
                .filter(|v| !v.starts_with("?_"))
                .collect(),
            WhereClause::NotJoin { join_vars, .. } => join_vars
                .iter()
                .filter(|v| !v.starts_with("?_"))
                .cloned()
                .collect(),
            // Unreachable: only Not/NotJoin are pushed into not_clauses above.
            _ => Default::default(),
        };

        if required.is_empty() {
            // No dependency on any binding — safe to run before everything else.
            result.insert(0, (nc, None));
            continue;
        }

        let mut bound = seeded.clone();
        let mut insert_pos: Option<usize> = required.is_subset(&bound).then_some(0);
        for (pos, (clause, _)) in result.iter().enumerate() {
            if insert_pos.is_some() {
                break;
            }
            if let WhereClause::Pattern(p) = clause {
                bound.extend(pattern_bound_vars(p));
                if required.is_subset(&bound) {
                    insert_pos = Some(pos + 1);
                    break;
                }
            }
        }

        match insert_pos {
            Some(pos) => result.insert(pos, (nc, None)),
            // Required variables are never fully bound by these patterns alone — the
            // clause depends on a binding source outside this plan (e.g. Or/OrJoin).
            // Defer to the executor's post-filter, which runs after that dependency.
            None => deferred.push(nc),
        }
    }

    (result, deferred)
}

/// Reorder `patterns` (sorted by selectivity) so that each shares a variable
/// with `seeded` or a pattern before it, when any remaining one does: the
/// highest [`selectivity_score`] given the variables bound so far, the
/// earliest on a tie. A pattern sharing none comes next only when no
/// remaining pattern shares one. `?_` wildcards join nothing.
fn connect(
    mut patterns: Vec<(WhereClause, IndexHint)>,
    seeded: &std::collections::HashSet<String>,
) -> Vec<(WhereClause, IndexHint)> {
    let vars = |c: &WhereClause| match c {
        WhereClause::Pattern(p) => pattern_bound_vars(p)
            .into_iter()
            .filter(|v| !v.starts_with("?_"))
            .collect(),
        _ => Vec::new(),
    };
    let mut bound = seeded.clone();
    let mut out = Vec::with_capacity(patterns.len());
    while !patterns.is_empty() {
        let mut best: Option<(usize, u8)> = None;
        for (i, (c, _)) in patterns.iter().enumerate() {
            let WhereClause::Pattern(p) = c else { continue };
            if !vars(c).iter().any(|v| bound.contains(v)) {
                continue;
            }
            let score = selectivity_score(p, &bound);
            if best.is_none_or(|(_, b)| score > b) {
                best = Some((i, score));
            }
        }
        let next = patterns.remove(best.map_or(0, |(i, _)| i));
        bound.extend(vars(&next.0));
        out.push(next);
    }
    out
}

/// Static 4-tier cardinality estimate for a single pattern.
///
/// Derived from selectivity_score but returns u64 cost (lower = cheaper) rather
/// than a selectivity score.
fn pattern_cost(p: &Pattern) -> u64 {
    let e = !is_variable(&p.entity);
    let a = attr_is_index_bound(&p.attribute);
    let v = !is_variable(&p.value);
    match (e as u8) + (a as u8) + (v as u8) {
        3 => 1,
        2 => 10,
        1 => 100,
        _ => 10_000,
    }
}

/// Estimated size of the join of a slice's patterns when nothing joins them:
/// the product of their `pattern_cost`s, saturating; 0 for no pattern. The
/// engine builds a keyless hash join on its inner pattern when that pattern
/// costs no more than this of the outer patterns (#549 spec §6.1).
pub(crate) fn product_cost(branch: &[WhereClause]) -> u64 {
    let mut costs = branch.iter().filter_map(|c| match c {
        WhereClause::Pattern(p) => Some(pattern_cost(p)),
        _ => None,
    });
    let Some(first) = costs.next() else {
        return 0;
    };
    costs.fold(first, u64::saturating_mul)
}

/// Estimated cost for a body/branch slice — the minimum `pattern_cost` across all
/// Pattern clauses, or 0 if the body contains no patterns (expr-only bodies are
/// cheap pure computation).
///
/// Rationale for `min`: In a multi-pattern join the most selective pattern dominates —
/// the join cannot produce more rows than the smallest input.
pub fn branch_cost(branch: &[WhereClause]) -> u64 {
    branch
        .iter()
        .filter_map(|c| {
            if let WhereClause::Pattern(p) = c {
                Some(pattern_cost(p))
            } else {
                None
            }
        })
        .min()
        .unwrap_or(0)
}

/// Estimated evaluation cost for any `WhereClause`.
///
/// | Clause type        | Cost |
/// |--------------------|------|
/// | `Pattern`          | `pattern_cost(p)` |
/// | `Expr`             | 0 (pure computation) |
/// | `Not(body)`        | `branch_cost(body)` |
/// | `NotJoin{clauses}` | `branch_cost(clauses)` |
/// | `Or(branches)`     | sum of `branch_cost` per branch |
/// | `OrJoin{branches}` | sum of `branch_cost` per branch |
/// | other              | `u64::MAX` (defensive; not expected in practice) |
pub fn clause_cost(clause: &WhereClause) -> u64 {
    match clause {
        WhereClause::Pattern(p) => pattern_cost(p),
        WhereClause::Expr { .. } => 0,
        WhereClause::Not(body) => branch_cost(body),
        WhereClause::NotJoin { clauses, .. } => branch_cost(clauses),
        WhereClause::Or(branches) => branches.iter().map(|b| branch_cost(b)).sum(),
        WhereClause::OrJoin { branches, .. } => branches.iter().map(|b| branch_cost(b)).sum(),
        _ => u64::MAX,
    }
}

/// Share a stable cost sort between deferred clauses and negation placement.
/// Equal-cost clauses retain their input order in either direction.
#[inline(never)]
pub(crate) fn sort_by_cost(clauses: &mut [WhereClause], descending: bool) {
    clauses.sort_by(|a, b| {
        let order = clause_cost(a).cmp(&clause_cost(b));
        if descending { order.reverse() } else { order }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::types::Value;
    use crate::query::datalog::types::{BinOp, EdnValue, Expr, Pattern, WhereClause};
    use uuid::Uuid;

    use crate::query::datalog::types::PseudoAttr;

    fn make_pattern(entity: EdnValue, attribute: EdnValue, value: EdnValue) -> Pattern {
        Pattern::new(entity, attribute, value)
    }

    fn var(s: &str) -> EdnValue {
        EdnValue::Symbol(format!("?{s}"))
    }
    fn kw(s: &str) -> EdnValue {
        EdnValue::Keyword(s.to_string())
    }
    fn str_val(s: &str) -> EdnValue {
        EdnValue::String(s.to_string())
    }
    fn entity_lit() -> EdnValue {
        EdnValue::Uuid(Uuid::new_v4())
    }

    #[test]
    fn plan_seeded_counts_seeded_variables_as_bound() {
        let body = vec![
            WhereClause::Pattern(make_pattern(var("x"), kw(":a"), var("y"))),
            WhereClause::Pattern(make_pattern(var("e"), kw(":b"), var("x"))),
            WhereClause::Expr {
                expr: Expr::BinOp(
                    crate::query::datalog::types::BinOp::Gt,
                    Box::new(Expr::Var("?e".to_string())),
                    Box::new(Expr::Lit(crate::graph::types::Value::Integer(1))),
                ),
                binding: None,
            },
        ];
        let first = |planned: &[(WhereClause, Option<IndexHint>)]| -> Vec<String> {
            planned
                .iter()
                .map(|(c, _)| match c {
                    WhereClause::Pattern(p) => p.entity.as_variable().unwrap_or("").to_string(),
                    _ => "expr".to_string(),
                })
                .collect()
        };
        let (plain, _) = plan(body.clone());
        assert_eq!(first(&plain)[0], "?x");
        let seeded: std::collections::HashSet<String> = ["?e".to_string()].into();
        let (planned, _) = plan_seeded(body.clone(), &seeded);
        // The expression reads only the seed; the imported entity sorts first.
        assert_eq!(first(&planned)[0], "expr");
        assert_eq!(first(&planned)[1], "?e");
        let _off = set_reorder(false);
        let (planned, _) = plan_seeded(body, &seeded);
        assert_eq!(first(&planned)[1], "?x", "text order");
    }

    /// #694: after a first pattern binding `seeded`, each next pattern
    /// shares a variable with those bound before it when any does.
    #[test]
    fn plan_after_joins_each_pattern_on_a_bound_variable() {
        // The magic-sets body of `reach` after its `(reach ?mid ?to)` delta:
        // `magic` alone is the more selective, but shares nothing yet.
        let body = vec![
            WhereClause::Pattern(make_pattern(
                var("from"),
                kw(":magic"),
                EdnValue::Boolean(true),
            )),
            WhereClause::Pattern(make_pattern(var("from"), kw(":next"), var("mid"))),
        ];
        let attrs = |planned: &[(WhereClause, Option<IndexHint>)]| -> Vec<String> {
            planned
                .iter()
                .map(|(c, _)| match c {
                    WhereClause::Pattern(p) => format!("{:?}", p.attribute),
                    _ => "other".to_string(),
                })
                .collect()
        };
        let seeded: std::collections::HashSet<String> =
            ["?mid".to_string(), "?to".to_string()].into();
        let (before, _) = plan_seeded(body.clone(), &seeded);
        assert!(attrs(&before)[0].contains(":magic"), "selectivity alone");
        let (after, _) = plan_after(body.clone(), &seeded);
        assert!(attrs(&after)[0].contains(":next"));
        assert!(attrs(&after)[1].contains(":magic"));

        // A chain: each step joins the one before it, not the selective
        // `:root` that shares nothing until `?w` is bound.
        let chain = vec![
            WhereClause::Pattern(make_pattern(var("w"), kw(":root"), EdnValue::Boolean(true))),
            WhereClause::Pattern(make_pattern(var("w"), kw(":b"), var("x"))),
            WhereClause::Pattern(make_pattern(var("x"), kw(":c"), var("z"))),
        ];
        let seeded: std::collections::HashSet<String> = ["?z".to_string()].into();
        let (after, _) = plan_after(chain.clone(), &seeded);
        let order = attrs(&after);
        assert!(order[0].contains(":c") && order[1].contains(":b") && order[2].contains(":root"));

        // No pattern shares a variable: selectivity order.
        let seeded: std::collections::HashSet<String> = ["?q".to_string()].into();
        let (after, _) = plan_after(chain.clone(), &seeded);
        assert!(attrs(&after)[0].contains(":root"));

        let _off = set_reorder(false);
        let (after, _) = plan_after(body, &["?mid".to_string()].into());
        assert!(attrs(&after)[0].contains(":magic"), "text order");
    }

    #[test]
    fn subplans_switch_is_per_thread_and_restored() {
        assert_eq!(subplans(), Subplans::Choose);
        {
            let _h = set_subplans(Subplans::Hash);
            assert_eq!(subplans(), Subplans::Hash);
            // WASI has no threads.
            #[cfg(not(target_arch = "wasm32"))]
            std::thread::spawn(|| assert_eq!(subplans(), Subplans::Choose))
                .join()
                .unwrap();
            let _c = set_subplans(Subplans::Correlated);
            assert_eq!(subplans(), Subplans::Correlated);
        }
        assert_eq!(subplans(), Subplans::Choose);
    }

    #[test]
    fn test_entity_bound_selects_eavt() {
        let p = make_pattern(entity_lit(), var("a"), var("v"));
        assert_eq!(select_index(&p), IndexHint::Eavt);
    }

    #[test]
    fn test_entity_and_attr_bound_selects_eavt() {
        let p = make_pattern(entity_lit(), kw(":name"), var("v"));
        assert_eq!(select_index(&p), IndexHint::Eavt);
    }

    #[test]
    fn test_attr_and_value_bound_selects_avet() {
        let p = make_pattern(var("e"), kw(":name"), str_val("Alice"));
        assert_eq!(select_index(&p), IndexHint::Avet);
    }

    #[test]
    fn test_attr_and_ref_bound_selects_avet() {
        // A UUID value with a bound attribute → AVET (not VAET, because attr is bound)
        let p = make_pattern(var("e"), kw(":friend"), entity_lit());
        assert_eq!(select_index(&p), IndexHint::Avet);
    }

    #[test]
    fn test_attr_only_selects_aevt() {
        let p = make_pattern(var("e"), kw(":name"), var("v"));
        assert_eq!(select_index(&p), IndexHint::Aevt);
    }

    #[test]
    fn test_ref_only_selects_vaet() {
        // UUID value but no bound attribute → VAET
        let p = make_pattern(var("e"), var("a"), entity_lit());
        assert_eq!(select_index(&p), IndexHint::Vaet);
    }

    #[test]
    fn test_nothing_bound_selects_eavt_full_scan() {
        let p = make_pattern(var("e"), var("a"), var("v"));
        assert_eq!(select_index(&p), IndexHint::Eavt);
    }
    #[test]
    fn test_join_ordering_moves_selective_pattern_first() {
        let p1 = make_pattern(var("e"), kw(":age"), var("a")); // selectivity 1 (attr only)
        let p2 = make_pattern(entity_lit(), kw(":name"), var("v")); // selectivity 2 (entity + attr)
        let p1_attr = p1.attribute.clone();
        let p2_attr = p2.attribute.clone();
        let (planned, _deferred) = plan(vec![WhereClause::Pattern(p1), WhereClause::Pattern(p2)]);
        let first_attr = match &planned[0].0 {
            WhereClause::Pattern(p) => p.attribute.clone(),
            _ => panic!("expected Pattern at index 0"),
        };
        let second_attr = match &planned[1].0 {
            WhereClause::Pattern(p) => p.attribute.clone(),
            _ => panic!("expected Pattern at index 1"),
        };
        assert_ne!(
            first_attr, p1_attr,
            "Lower-selectivity pattern must not be first"
        );
        assert_eq!(
            first_attr, p2_attr,
            "Higher-selectivity pattern must be first"
        );
        assert_eq!(
            second_attr, p1_attr,
            "Lower-selectivity pattern must be second"
        );
    }

    #[test]
    fn test_pseudo_attribute_runs_after_its_source() {
        // [?e :age ?a] (source) [?e :db/tx-count ?t] [:p :score ?t]: the
        // pseudo-attribute waits for its source and for the pattern that
        // binds ?t, whatever the selectivity order (#594).
        let mut source = make_pattern(var("e"), kw(":age"), var("a"));
        source.meta = vec![(PseudoAttr::TxCount, "?#0.tx-count".to_string())];
        let mut pseudo = Pattern::pseudo(var("e"), PseudoAttr::TxCount, var("t"));
        pseudo.pseudo_source = Some(EdnValue::Symbol("?#0.tx-count".to_string()));
        let score = make_pattern(entity_lit(), kw(":score"), var("t"));
        let (planned, _) = plan(vec![
            WhereClause::Pattern(source.clone()),
            WhereClause::Pattern(pseudo.clone()),
            WhereClause::Pattern(score.clone()),
        ]);
        let at = |p: &Pattern| {
            planned
                .iter()
                .position(|(c, _)| matches!(c, WhereClause::Pattern(q) if q == p))
                .unwrap()
        };
        assert!(at(&pseudo) > at(&source));
        assert!(at(&pseudo) > at(&score));
        // A `not` whose body reads the source waits for it too.
        let mut in_not = pseudo.clone();
        in_not.value = EdnValue::Integer(1);
        let (planned, _) = plan(vec![
            WhereClause::Pattern(source.clone()),
            WhereClause::Not(vec![WhereClause::Pattern(in_not)]),
        ]);
        assert!(matches!(planned[1].0, WhereClause::Not(_)));
    }

    #[test]
    fn test_reorder_off_keeps_source_order() {
        let p1 = make_pattern(var("e"), kw(":age"), var("a"));
        let p2 = make_pattern(entity_lit(), kw(":name"), var("v"));
        let _off = set_reorder(false);
        assert!(!reorder());
        let (planned, _deferred) = plan(vec![
            WhereClause::Pattern(p1.clone()),
            WhereClause::Pattern(p2.clone()),
        ]);
        let order: Vec<&Pattern> = planned
            .iter()
            .filter_map(|(c, _)| match c {
                WhereClause::Pattern(p) => Some(p),
                _ => None,
            })
            .collect();
        assert!(order == vec![&p1, &p2], "source order kept");
    }

    #[test]
    fn test_reorder_switch_is_per_thread_and_restored() {
        {
            let _off = set_reorder(false);
            assert!(!reorder());
            // wasm32 test runners have no threads.
            #[cfg(not(target_arch = "wasm32"))]
            {
                let other = std::thread::spawn(reorder).join().unwrap();
                assert!(other, "other thread unaffected");
            }
            {
                let _on = set_reorder(true);
                assert!(reorder());
            }
            assert!(!reorder(), "inner guard restores off");
        }
        assert!(reorder(), "restored on drop");
    }

    // ── expr_vars() ──────────────────────────────────────────────────────────

    #[test]
    fn test_expr_vars_var() {
        let e = Expr::Var("?age".to_string());
        assert_eq!(expr_vars(&e), vec!["?age".to_string()]);
    }

    #[test]
    fn test_expr_vars_lit_is_empty() {
        let e = Expr::Lit(Value::Integer(42));
        assert!(expr_vars(&e).is_empty());
    }

    #[test]
    fn test_expr_vars_binop() {
        let e = Expr::BinOp(
            BinOp::Gt,
            Box::new(Expr::Var("?age".to_string())),
            Box::new(Expr::Lit(Value::Integer(30))),
        );
        assert_eq!(expr_vars(&e), vec!["?age".to_string()]);
    }

    #[test]
    fn test_expr_vars_nested_binop_collects_all() {
        // (> (+ ?a ?b) ?c)
        let e = Expr::BinOp(
            BinOp::Gt,
            Box::new(Expr::BinOp(
                BinOp::Add,
                Box::new(Expr::Var("?a".to_string())),
                Box::new(Expr::Var("?b".to_string())),
            )),
            Box::new(Expr::Var("?c".to_string())),
        );
        let vars = expr_vars(&e);
        assert!(vars.contains(&"?a".to_string()));
        assert!(vars.contains(&"?b".to_string()));
        assert!(vars.contains(&"?c".to_string()));
        assert_eq!(vars.len(), 3);
    }

    #[test]
    fn test_expr_vars_unary_op() {
        use crate::query::datalog::types::UnaryOp;
        let e = Expr::UnaryOp(UnaryOp::IntegerQ, Box::new(Expr::Var("?v".to_string())));
        assert_eq!(expr_vars(&e), vec!["?v".to_string()]);
    }

    // ── plan() — new signature and push-down ─────────────────────────────────

    #[test]
    fn test_plan_pattern_carries_some_hint() {
        {
            let p = WhereClause::Pattern(make_pattern(var("e"), kw(":val"), var("v")));
            let (planned, _deferred) = plan(vec![p]);
            assert!(
                planned[0].1.is_some(),
                "Pattern entry must carry Some(IndexHint)"
            );
        }
    }

    #[test]
    fn test_plan_expr_carries_none_hint() {
        {
            let p = WhereClause::Pattern(make_pattern(var("e"), kw(":val"), var("v")));
            let expr = WhereClause::Expr {
                expr: Expr::Lit(Value::Boolean(true)),
                binding: None,
            };
            let (planned, _deferred) = plan(vec![p, expr]);
            let expr_entry = planned
                .iter()
                .find(|(c, _)| matches!(c, WhereClause::Expr { .. }));
            assert!(expr_entry.is_some());
            assert!(
                expr_entry.unwrap().1.is_none(),
                "Expr entry must carry None hint"
            );
        }
    }
    #[test]
    fn test_expr_pushed_after_binding_pattern() {
        // Three patterns with equal selectivity (1 attr bound each) — stable sort preserves
        // original order: [p1, p2, p3]. Expr needs ?v, bound by p2 (pos 1).
        // Expected output: [p1, p2, expr, p3].
        let p1 = WhereClause::Pattern(make_pattern(var("e"), kw(":name"), var("n")));
        let p2 = WhereClause::Pattern(make_pattern(var("e"), kw(":val"), var("v")));
        let p3 = WhereClause::Pattern(make_pattern(var("e"), kw(":dept"), var("d")));
        let expr = WhereClause::Expr {
            expr: Expr::BinOp(
                BinOp::Gt,
                Box::new(Expr::Var("?v".to_string())),
                Box::new(Expr::Lit(Value::Integer(30))),
            ),
            binding: None,
        };
        let (planned, _deferred) = plan(vec![p1, p2, p3, expr]);
        assert_eq!(planned.len(), 4);
        // Item at index 2 must be the Expr (pushed after p2 which binds ?v at index 1).
        assert!(
            matches!(planned[2].0, WhereClause::Expr { .. }),
            "Expr must be at index 2"
        );
        // Item at index 3 must be a Pattern (p3).
        assert!(
            matches!(planned[3].0, WhereClause::Pattern(_)),
            "p3 must be at index 3"
        );
    }
    #[test]
    fn test_expr_no_vars_goes_to_end() {
        let p1 = WhereClause::Pattern(make_pattern(var("e"), kw(":val"), var("v")));
        let expr = WhereClause::Expr {
            expr: Expr::Lit(Value::Boolean(true)),
            binding: None,
        };
        let (planned, _deferred) = plan(vec![p1, expr]);
        assert_eq!(planned.len(), 2);
        assert!(
            matches!(planned[1].0, WhereClause::Expr { .. }),
            "no-var Expr must be last"
        );
    }
    fn gt(v: &str, n: i64, binding: Option<&str>) -> WhereClause {
        WhereClause::Expr {
            expr: Expr::BinOp(
                BinOp::Gt,
                Box::new(Expr::Var(v.to_string())),
                Box::new(Expr::Lit(Value::Integer(n))),
            ),
            binding: binding.map(str::to_string),
        }
    }
    #[test]
    fn test_expr_unbound_var_is_deferred() {
        // ?x is never bound by any pattern: an Or binds it, after the plan (#625).
        let p1 = WhereClause::Pattern(make_pattern(var("e"), kw(":val"), var("v")));
        let expr = gt("?x", 0, None);
        let (planned, deferred) = plan(vec![p1, expr.clone()]);
        assert_eq!(planned.len(), 1, "the Expr must not be planned");
        assert_eq!(deferred, vec![expr]);
    }
    #[test]
    fn test_expr_reading_placed_expr_output_is_planned() {
        // ?y comes from an Expr whose input a pattern binds: both are planned.
        let p1 = WhereClause::Pattern(make_pattern(var("e"), kw(":val"), var("v")));
        let (bind, read) = (gt("?v", 0, Some("?y")), gt("?y", 0, None));
        let (planned, deferred) = plan(vec![p1, bind, read]);
        assert!(deferred.is_empty());
        assert_eq!(planned.len(), 3);
    }
    #[test]
    fn test_deferred_exprs_come_before_deferred_nots_in_text_order() {
        let p1 = WhereClause::Pattern(make_pattern(var("e"), kw(":val"), var("v")));
        let not_clause = WhereClause::Not(vec![gt("?y", 0, None)]);
        let (bind, read) = (gt("?x", 0, Some("?y")), gt("?y", 0, None));
        let (planned, deferred) = plan(vec![p1, not_clause.clone(), bind.clone(), read.clone()]);
        assert_eq!(planned.len(), 1);
        assert_eq!(deferred, vec![bind, read, not_clause]);
    }

    // ── Not/NotJoin push-down (#248) ─────────────────────────────────────
    #[test]
    fn test_not_pushed_after_binding_pattern() {
        // p1 binds ?e/?n, p2 binds ?e/?v. Not body needs ?v, bound at p2 (pos 1).
        // Expected: [p1, p2, not, p3].
        let p1 = WhereClause::Pattern(make_pattern(var("e"), kw(":name"), var("n")));
        let p2 = WhereClause::Pattern(make_pattern(var("e"), kw(":val"), var("v")));
        let p3 = WhereClause::Pattern(make_pattern(var("e"), kw(":dept"), var("d")));
        let not_clause = WhereClause::Not(vec![WhereClause::Pattern(make_pattern(
            var("v"),
            kw(":flag"),
            EdnValue::Boolean(true),
        ))]);
        let (planned, deferred) = plan(vec![p1, p2, p3, not_clause]);
        assert_eq!(planned.len(), 4);
        assert!(deferred.is_empty(), "not clause must be placeable");
        assert!(
            matches!(planned[2].0, WhereClause::Not(_)),
            "Not must be at index 2, right after the pattern binding ?v"
        );
        assert!(
            matches!(planned[3].0, WhereClause::Pattern(_)),
            "p3 must be pushed after the not clause"
        );
    }
    #[test]
    fn test_not_with_unbound_var_is_deferred() {
        // Not body references ?z, which no pattern in this list ever binds
        // (e.g. it's bound only by an Or clause the executor applies afterward).
        let p1 = WhereClause::Pattern(make_pattern(var("e"), kw(":name"), var("n")));
        let not_clause = WhereClause::Not(vec![WhereClause::Pattern(make_pattern(
            var("z"),
            kw(":flag"),
            EdnValue::Boolean(true),
        ))]);
        let (planned, deferred) = plan(vec![p1, not_clause.clone()]);
        assert_eq!(
            planned.len(),
            1,
            "unplaceable not clause must not appear in planned list"
        );
        assert_eq!(deferred.len(), 1, "unplaceable not clause must be deferred");
        assert_eq!(deferred[0], not_clause);
    }
    #[test]
    fn test_not_join_pushed_to_correct_position() {
        // not-join requires only ?e bound (join_vars), which p1 binds at pos 0.
        // A local existential ?x inside the body is NOT required from the outer scope.
        let p1 = WhereClause::Pattern(make_pattern(var("e"), kw(":name"), var("n")));
        let p2 = WhereClause::Pattern(make_pattern(var("e"), kw(":val"), var("v")));
        let nj = WhereClause::NotJoin {
            join_vars: vec!["?e".to_string()],
            clauses: vec![WhereClause::Pattern(make_pattern(
                var("e"),
                kw(":blocked-by"),
                var("x"),
            ))],
        };
        let (planned, deferred) = plan(vec![p1, p2, nj]);
        assert_eq!(planned.len(), 3);
        assert!(deferred.is_empty());
        assert!(
            matches!(planned[1].0, WhereClause::NotJoin { .. }),
            "NotJoin must be placed right after the pattern binding ?e (index 0)"
        );
    }
    #[test]
    fn test_not_join_unbound_join_var_is_deferred() {
        let p1 = WhereClause::Pattern(make_pattern(var("e"), kw(":name"), var("n")));
        let nj = WhereClause::NotJoin {
            join_vars: vec!["?missing".to_string()],
            clauses: vec![WhereClause::Pattern(make_pattern(
                var("missing"),
                kw(":blocked-by"),
                var("x"),
            ))],
        };
        let (planned, deferred) = plan(vec![p1, nj]);
        assert_eq!(planned.len(), 1);
        assert_eq!(
            deferred.len(),
            1,
            "not-join with unbound join var must be deferred"
        );
    }
    #[test]
    fn test_not_with_no_required_vars_goes_first() {
        // Not body is fully self-contained (no outer vars referenced) — safe to run
        // before every pattern.
        let p1 = WhereClause::Pattern(make_pattern(var("e"), kw(":name"), var("n")));
        let not_clause = WhereClause::Not(vec![WhereClause::Pattern(make_pattern(
            entity_lit(),
            kw(":flag"),
            EdnValue::Boolean(true),
        ))]);
        let (planned, deferred) = plan(vec![p1, not_clause]);
        assert_eq!(planned.len(), 2);
        assert!(deferred.is_empty());
        assert!(
            matches!(planned[0].0, WhereClause::Not(_)),
            "Not clause with no required vars must be placed first"
        );
    }
    #[test]
    fn test_not_wildcard_var_does_not_block_placement() {
        // `?_x` is the wildcard idiom — it must not count as an outer dependency,
        // matching the parser's own treatment of `?_`-prefixed vars (and the
        // NotJoin arm's `join_vars` filter below).
        let p1 = WhereClause::Pattern(make_pattern(var("e"), kw(":val"), var("v")));
        let p2 = WhereClause::Pattern(make_pattern(var("e"), kw(":other"), var("o")));
        let not_clause = WhereClause::Not(vec![WhereClause::Pattern(make_pattern(
            var("e"),
            kw(":name"),
            var("_x"),
        ))]);
        let (planned, deferred) = plan(vec![p1, p2, not_clause]);
        assert_eq!(planned.len(), 3);
        assert!(
            deferred.is_empty(),
            "a Not body referencing only ?e (bound) and ?_x (wildcard) must be placeable"
        );
        assert!(
            matches!(planned[1].0, WhereClause::Not(_)),
            "Not must be pushed right after the pattern binding ?e, not deferred to the end"
        );
    }
    #[test]
    fn test_multiple_not_clauses_at_same_position_stay_cheapest_first() {
        // Both Not bodies need only ?e (bound by p1) and land at the same insertion
        // point. The cheaper one (fully-bound pattern, cost 1) must end up before
        // the more expensive one (2-bound pattern, cost 10) in the final plan.
        let p1 = WhereClause::Pattern(make_pattern(var("e"), kw(":val"), var("v")));
        let expensive_not = WhereClause::Not(vec![WhereClause::Pattern(make_pattern(
            var("e"),
            kw(":flag"),
            EdnValue::Boolean(true),
        ))]);
        // Two patterns so `branch_cost`'s min-over-patterns is dragged down to 1 by
        // the fully-bound (unrelated) second pattern, while `clause_ref_vars` still
        // only requires ?e (the unrelated pattern references no variables).
        let cheap_not = WhereClause::Not(vec![
            WhereClause::Pattern(make_pattern(
                var("e"),
                kw(":other-flag"),
                EdnValue::Boolean(true),
            )),
            WhereClause::Pattern(make_pattern(entity_lit(), kw(":marker"), str_val("x"))),
        ]);
        // Declared expensive-first, so a naive "preserve input order" bug wouldn't
        // be masked by already-correct declaration order.
        let (planned, deferred) = plan(vec![p1, expensive_not.clone(), cheap_not.clone()]);
        assert_eq!(planned.len(), 3);
        assert!(deferred.is_empty());
        let cheap_pos = planned
            .iter()
            .position(|(c, _)| c == &cheap_not)
            .expect("cheap not must be placed");
        let expensive_pos = planned
            .iter()
            .position(|(c, _)| c == &expensive_not)
            .expect("expensive not must be placed");
        assert!(
            cheap_pos < expensive_pos,
            "cheaper Not clause must run before the more expensive one when both \
             land at the same insertion point"
        );
    }

    // ── cost model tests ──────────────────────────────────────────────────
    // These tests call pattern_cost / branch_cost / clause_cost which are
    // unconditional (available on all targets).

    #[test]
    fn test_pattern_cost_fully_bound() {
        // entity bound (UUID), attribute real keyword, value bound literal — 3 bound → cost 1
        let p = Pattern::new(
            EdnValue::Uuid(Uuid::new_v4()),
            EdnValue::Keyword(":person/name".to_string()),
            EdnValue::String("Alice".to_string()),
        );
        assert_eq!(pattern_cost(&p), 1);
    }

    #[test]
    fn test_pattern_cost_two_bound() {
        // attribute + value bound, entity variable — 2 bound → cost 10
        let p = Pattern::new(
            EdnValue::Symbol("?e".to_string()),
            EdnValue::Keyword(":person/name".to_string()),
            EdnValue::String("Alice".to_string()),
        );
        assert_eq!(pattern_cost(&p), 10);
    }

    #[test]
    fn test_pattern_cost_one_bound() {
        // only attribute bound — 1 bound → cost 100
        let p = Pattern::new(
            EdnValue::Symbol("?e".to_string()),
            EdnValue::Keyword(":person/name".to_string()),
            EdnValue::Symbol("?v".to_string()),
        );
        assert_eq!(pattern_cost(&p), 100);
    }

    #[test]
    fn test_pattern_cost_unbound() {
        // all variables — 0 bound → cost 10_000
        let p = Pattern::new(
            EdnValue::Symbol("?e".to_string()),
            EdnValue::Symbol("?a".to_string()),
            EdnValue::Symbol("?v".to_string()),
        );
        assert_eq!(pattern_cost(&p), 10_000);
    }

    #[test]
    fn test_clause_cost_pattern_two_bound() {
        // clause_cost delegates to pattern_cost for Pattern variant
        // attr + value bound = 2 → cost 10
        let p = Pattern::new(
            EdnValue::Symbol("?e".to_string()),
            EdnValue::Keyword(":person/name".to_string()),
            EdnValue::String("Alice".to_string()),
        );
        assert_eq!(clause_cost(&WhereClause::Pattern(p)), 10);
    }

    #[test]
    fn test_clause_cost_expr_is_zero() {
        // Expr is pure computation — cost 0
        let clause = WhereClause::Expr {
            expr: Expr::Lit(Value::Integer(42)),
            binding: None,
        };
        assert_eq!(clause_cost(&clause), 0);
    }

    #[test]
    fn test_clause_cost_not_body_uses_min() {
        // Not body: one cost-10 pattern + one cost-10_000 pattern → min = 10
        let selective = Pattern::new(
            EdnValue::Symbol("?e".to_string()),
            EdnValue::Keyword(":person/name".to_string()),
            EdnValue::String("Alice".to_string()),
        );
        let full_scan = Pattern::new(
            EdnValue::Symbol("?x".to_string()),
            EdnValue::Symbol("?a".to_string()),
            EdnValue::Symbol("?v".to_string()),
        );
        let clause = WhereClause::Not(vec![
            WhereClause::Pattern(selective),
            WhereClause::Pattern(full_scan),
        ]);
        assert_eq!(clause_cost(&clause), 10);
    }

    #[test]
    fn test_clause_cost_not_body_expr_only_is_zero() {
        // Not body with no patterns (expr only) → cost 0
        let clause = WhereClause::Not(vec![WhereClause::Expr {
            expr: Expr::Lit(Value::Integer(1)),
            binding: None,
        }]);
        assert_eq!(clause_cost(&clause), 0);
    }

    #[test]
    fn test_branch_cost_empty_branch() {
        // Empty branch → 0
        assert_eq!(branch_cost(&[]), 0);
    }

    #[test]
    fn test_branch_cost_expr_only_is_zero() {
        // Branch with only Expr clauses → 0
        let branch = vec![WhereClause::Expr {
            expr: Expr::Lit(Value::Integer(99)),
            binding: None,
        }];
        assert_eq!(branch_cost(&branch), 0);
    }

    #[test]
    fn test_clause_cost_or_sums_branch_costs() {
        // Or with two branches:
        // branch 1: one pattern with cost 10 (attr+value bound)
        // branch 2: one pattern with cost 100 (attr only bound)
        // clause_cost(Or) = sum = 110
        let b1 = vec![WhereClause::Pattern(Pattern::new(
            EdnValue::Symbol("?e".to_string()),
            EdnValue::Keyword(":person/name".to_string()),
            EdnValue::String("Alice".to_string()),
        ))];
        let b2 = vec![WhereClause::Pattern(Pattern::new(
            EdnValue::Symbol("?e".to_string()),
            EdnValue::Keyword(":person/age".to_string()),
            EdnValue::Symbol("?v".to_string()),
        ))];
        let clause = WhereClause::Or(vec![b1, b2]);
        assert_eq!(clause_cost(&clause), 110); // 10 + 100
    }

    #[test]
    fn test_clause_cost_not_join_uses_branch_cost() {
        // NotJoin with one selective pattern (cost 10) → cost 10
        let p = Pattern::new(
            EdnValue::Symbol("?e".to_string()),
            EdnValue::Keyword(":person/name".to_string()),
            EdnValue::String("Alice".to_string()),
        );
        let clause = WhereClause::NotJoin {
            join_vars: vec!["?e".to_string()],
            clauses: vec![WhereClause::Pattern(p)],
        };
        assert_eq!(clause_cost(&clause), 10);
    }

    #[test]
    fn test_clause_cost_or_join_sums_branch_costs() {
        // OrJoin with two branches: cost 10 + cost 100 = 110
        let b1 = vec![WhereClause::Pattern(Pattern::new(
            EdnValue::Symbol("?e".to_string()),
            EdnValue::Keyword(":person/name".to_string()),
            EdnValue::String("Alice".to_string()),
        ))];
        let b2 = vec![WhereClause::Pattern(Pattern::new(
            EdnValue::Symbol("?e".to_string()),
            EdnValue::Keyword(":person/age".to_string()),
            EdnValue::Symbol("?v".to_string()),
        ))];
        let clause = WhereClause::OrJoin {
            join_vars: vec!["?e".to_string()],
            branches: vec![b1, b2],
        };
        assert_eq!(clause_cost(&clause), 110);
    }

    #[test]
    fn test_clause_cost_not_body_fully_bound_min_is_one() {
        // Not body: one fully-bound pattern (cost 1) + one full-scan (cost 10_000)
        // clause_cost → min = 1
        let fully_bound = Pattern::new(
            EdnValue::Uuid(Uuid::new_v4()),
            EdnValue::Keyword(":person/name".to_string()),
            EdnValue::String("Alice".to_string()),
        );
        let full_scan = Pattern::new(
            EdnValue::Symbol("?x".to_string()),
            EdnValue::Symbol("?a".to_string()),
            EdnValue::Symbol("?v".to_string()),
        );
        let clause = WhereClause::Not(vec![
            WhereClause::Pattern(full_scan),
            WhereClause::Pattern(fully_bound),
        ]);
        assert_eq!(clause_cost(&clause), 1);
    }
}
