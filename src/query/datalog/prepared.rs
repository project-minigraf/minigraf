use crate::cursor::Cursor;
use crate::error::{ErrorCode, MinigrafError, bail_coded};
use crate::graph::FactStorage;
use crate::graph::storage::Snapshot;
use crate::graph::types::Value;
use crate::query::datalog::executor::{DatalogExecutor, QueryResult};
use crate::query::datalog::functions::Functions;
use crate::query::datalog::rules::RuleRegistry;
use crate::query::datalog::types::{
    AsOf, AttributeSpec, Count, DatalogCommand, DatalogQuery, DatalogUpdate, EdnValue, Expr,
    UpdateTime, ValidAt, WhereClause,
};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use uuid::Uuid;

// ─── BindValue ────────────────────────────────────────────────────────────────

/// A concrete value supplied to a named bind slot (`$name`) in a [`PreparedQuery`]
/// or transaction [`execute_with`](crate::WriteTransaction::execute_with) call.
///
/// Each variant corresponds to a different query position:
///
/// | Variant | Use in query |
/// |---------|-------------|
/// | `Entity` | entity position: `[$slot :attr ?v]`; also a value, expression or rule-argument position, as `Val(Value::Ref(uuid))` |
/// | `Val` | value position: `[?e :attr $slot]`, expressions, rule arguments; `Val(Value::Ref(uuid))` also fills an entity position |
/// | `TxCount` | `:as-of $slot` (monotonic counter) |
/// | `Timestamp` | `:as-of $slot` (wall-clock ms) or `:valid-at $slot` |
/// | `AnyValidTime` | `:valid-at $slot` — disables valid-time filter |
///
/// Updates also accept `Val(Value::Keyword(...))` in a template's attribute
/// position, `Val(Value::Integer(n))` with `n >= 0` for `:max-work` / `:max-writes`,
/// and `Timestamp` for `:valid-from` / `:valid-to`. An attribute slot in a
/// `:where` pattern is still rejected with `API-023`, for both prepared queries
/// and transaction calls. Supply binding names without `$`.
#[derive(Debug, Clone)]
pub enum BindValue {
    /// Fill an entity position `[$slot :attr ?v]` with a UUID. In a value,
    /// expression or rule-argument position it is `Val(Value::Ref(uuid))`.
    Entity(Uuid),
    /// Fill a value position `[?e :attr $slot]` or an expression literal.
    Val(Value),
    /// Fill an `:as-of $slot` with a monotonic transaction counter (the `N` in `:as-of N`).
    TxCount(u64),
    /// Fill an `:as-of $slot` (Unix ms wall-clock) or `:valid-at $slot` (Unix ms timestamp).
    Timestamp(i64),
    /// Fill a `:valid-at $slot` — disables valid-time filtering (equivalent to `:any-valid-time`).
    AnyValidTime,
}

fn bind_value_type_name(bv: &BindValue) -> &'static str {
    match bv {
        BindValue::Entity(_) => "Entity",
        BindValue::Val(_) => "Val",
        BindValue::TxCount(_) => "TxCount",
        BindValue::Timestamp(_) => "Timestamp",
        BindValue::AnyValidTime => "AnyValidTime",
    }
}

// ─── PreparedQuery ────────────────────────────────────────────────────────────

/// A parsed and validated query template with named bind slots (`$name`).
///
/// Parse once, execute many times with different values — more efficient than
/// calling [`crate::db::Minigraf::execute`] with a freshly formatted string on
/// each invocation.
///
/// Obtain via [`crate::db::Minigraf::prepare`]; execute via [`PreparedQuery::execute`].
///
/// # Example
///
/// ```
/// # use minigraf::{Minigraf, BindValue, Value};
/// # use uuid::Uuid;
/// let db = Minigraf::in_memory().unwrap();
/// db.execute(r#"(transact [[:alice :person/age 30] [:bob :person/age 25]])"#).unwrap();
///
/// let pq = db.prepare("(query [:find ?e :where [?e :person/age $age]])").unwrap();
///
/// // Re-use the same prepared query with different bindings
/// let young = pq.execute(&[("age", BindValue::Val(Value::Integer(25)))]).unwrap();
/// let older = pq.execute(&[("age", BindValue::Val(Value::Integer(30)))]).unwrap();
/// ```
///
/// A clone is an independent statement over the same database: a limit
/// setter applied to one does not change the other (#872).
#[derive(Clone)]
pub struct PreparedQuery {
    template: DatalogQuery,
    slot_names: Vec<String>,
    fact_storage: FactStorage,
    rules: Arc<RwLock<RuleRegistry>>,
    functions: Arc<Functions>,
    /// The database's `max_iterations`, `max_derived_facts` and
    /// `query_memory_limit`, or the setters' values (#870, #861).
    limits: crate::query::engine::Limits,
    /// The database's owned-transaction begin thread, for `INT-001` (#824).
    owner: Arc<crate::db::TxOwner>,
}

impl std::fmt::Debug for PreparedQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedQuery")
            .field("slot_names", &self.slot_names)
            .finish_non_exhaustive()
    }
}

impl PreparedQuery {
    /// Replace the database's
    /// [`max_derived_facts`](crate::OpenOptions::max_derived_facts) for this
    /// statement (#870). An allowed `:max-derived-facts` or `:max-results` in
    /// the query still overrides it. `usize::MAX` means no limit.
    ///
    /// Not gated by [`OpenOptions::allow_overrides`](crate::OpenOptions::allow_overrides):
    /// it is application code, not query text.
    ///
    /// ```
    /// # use minigraf::Minigraf;
    /// let db = Minigraf::in_memory().unwrap();
    /// db.execute("(transact [[:a :edge :b] [:b :edge :c]])").unwrap();
    /// db.execute("(rule [(reach ?x ?y) [?x :edge ?y]])").unwrap();
    /// let pq = db.prepare("(query [:find ?x ?y :where (reach ?x ?y)])").unwrap();
    /// let err = pq.with_max_derived_facts(1).execute(&[]).unwrap_err();
    /// assert_eq!(err.code(), "INT-020");
    /// ```
    pub fn with_max_derived_facts(mut self, n: usize) -> Self {
        self.limits.max_derived_facts = n;
        self
    }

    /// Replace the database's
    /// [`query_memory_limit`](crate::OpenOptions::query_memory_limit) for this
    /// statement (#870). An allowed `:query-memory-limit` in the query still
    /// overrides it. `usize::MAX` means no limit; `0` lets only queries that
    /// hold no state run.
    ///
    /// Not gated by [`OpenOptions::allow_overrides`](crate::OpenOptions::allow_overrides).
    ///
    /// ```
    /// # use minigraf::Minigraf;
    /// let db = Minigraf::in_memory().unwrap();
    /// db.execute("(transact [[:a :v 1] [:b :v 1]])").unwrap();
    /// let pq = db.prepare("(query [:find ?v (count ?e) :where [?e :v ?v]])").unwrap();
    /// let err = pq.with_query_memory_limit(16).execute(&[]).unwrap_err();
    /// assert_eq!(err.code(), "QRY-012");
    /// ```
    pub fn with_query_memory_limit(mut self, bytes: usize) -> Self {
        self.limits.query_memory = bytes;
        self
    }

    /// Replace the database's
    /// [`max_iterations`](crate::OpenOptions::max_iterations) for this
    /// statement (#861). An allowed `:max-iterations` in the query still
    /// overrides it.
    ///
    /// Not gated by [`OpenOptions::allow_overrides`](crate::OpenOptions::allow_overrides).
    ///
    /// ```
    /// # use minigraf::Minigraf;
    /// let db = Minigraf::in_memory().unwrap();
    /// db.execute("(transact [[:a :edge :b] [:b :edge :c]])").unwrap();
    /// db.execute("(rule [(reach ?x ?y) [?x :edge ?y]])").unwrap();
    /// db.execute("(rule [(reach ?x ?y) [?x :edge ?z] (reach ?z ?y)])").unwrap();
    /// let pq = db.prepare("(query [:find ?x ?y :where (reach ?x ?y)])").unwrap();
    /// let err = pq.with_max_iterations(1).execute(&[]).unwrap_err();
    /// assert_eq!(err.code(), "INT-020");
    /// ```
    pub fn with_max_iterations(mut self, n: usize) -> Self {
        self.limits.max_iterations = n;
        self
    }

    /// Substitute bind values and execute against the current database state.
    ///
    /// Extra bindings not referenced by the query are silently ignored.
    ///
    /// # Errors
    /// - Missing bind value for a slot present in the query.
    /// - Type mismatch (e.g. `Val` supplied for an `:as-of` slot).
    pub fn execute(&self, bindings: &[(&str, BindValue)]) -> Result<QueryResult, MinigrafError> {
        self.owner.refuse_reentry()?;
        self.fact_storage
            .snapshot()
            .and_then(|snapshot| self.execute_inner(bindings, snapshot))
            .map_err(MinigrafError::from)
    }

    /// Substitute bind values and return a [`Cursor`] over the rows.
    ///
    /// The cursor's answer is fixed when this returns; see
    /// [`crate::Minigraf::query`].
    ///
    /// # Errors
    /// The same as [`PreparedQuery::execute`].
    pub fn query(&self, bindings: &[(&str, BindValue)]) -> Result<Cursor, MinigrafError> {
        self.owner.refuse_reentry()?;
        let run = || {
            let snapshot = self.fact_storage.snapshot()?;
            let (executor, command) = self.bind(bindings, snapshot.clone())?;
            Cursor::open(executor.open(command)?, snapshot)
        };
        run().map_err(MinigrafError::from)
    }

    /// Run the query with `bindings`, reading every fact from `snapshot`.
    fn execute_inner(
        &self,
        bindings: &[(&str, BindValue)],
        snapshot: Snapshot,
    ) -> Result<QueryResult> {
        let (executor, command) = self.bind(bindings, snapshot)?;
        executor.execute(command)
    }

    /// The query with `bindings`, and an executor reading from `snapshot`.
    fn bind(
        &self,
        bindings: &[(&str, BindValue)],
        snapshot: Snapshot,
    ) -> Result<(DatalogExecutor, DatalogCommand)> {
        let binding_map: HashMap<&str, &BindValue> =
            bindings.iter().map(|(name, val)| (*name, val)).collect();

        for name in &self.slot_names {
            if !binding_map.contains_key(name.as_str()) {
                bail_coded!(ErrorCode::Api022, name);
            }
        }

        let filled_query = substitute(&self.template, &binding_map)?;

        let mut executor = DatalogExecutor::new_with_rules_and_functions(
            self.fact_storage.clone(),
            self.rules.clone(),
            self.functions.clone(),
        );
        executor.set_limits(self.limits);
        executor.set_snapshot(snapshot);
        Ok((executor, DatalogCommand::Query(filled_query)))
    }
}

// ─── Internal constructor ─────────────────────────────────────────────────────

pub(crate) fn prepare_query(
    query: DatalogQuery,
    fact_storage: FactStorage,
    rules: Arc<RwLock<RuleRegistry>>,
    functions: Arc<Functions>,
    limits: crate::query::engine::Limits,
    owner: Arc<crate::db::TxOwner>,
) -> Result<PreparedQuery> {
    validate_no_attribute_slots(&query)?;
    let slot_names = collect_slot_names(&query);
    Ok(PreparedQuery {
        template: query,
        slot_names,
        fact_storage,
        rules,
        functions,
        limits,
        owner,
    })
}

// ─── Validation ───────────────────────────────────────────────────────────────

pub(crate) fn validate_no_attribute_slots(query: &DatalogQuery) -> Result<()> {
    validate_clauses_no_attr_slots(&query.where_clauses)
}

fn validate_clauses_no_attr_slots(clauses: &[WhereClause]) -> Result<()> {
    for clause in clauses {
        match clause {
            WhereClause::Pattern(p) => {
                if let AttributeSpec::Real(EdnValue::BindSlot(name)) = &p.attribute {
                    bail_coded!(ErrorCode::Api023, name);
                }
            }
            WhereClause::Not(inner) => validate_clauses_no_attr_slots(inner)?,
            WhereClause::NotJoin { clauses: inner, .. } => validate_clauses_no_attr_slots(inner)?,
            WhereClause::Or(branches) => {
                for b in branches {
                    validate_clauses_no_attr_slots(b)?;
                }
            }
            WhereClause::OrJoin { branches, .. } => {
                for b in branches {
                    validate_clauses_no_attr_slots(b)?;
                }
            }
            WhereClause::Expr { .. } | WhereClause::RuleInvocation { .. } => {}
        }
    }
    Ok(())
}

// ─── Slot collection ──────────────────────────────────────────────────────────

/// Reject a query that still contains `$name` bind slots.
///
/// Called on the `execute()` path, where there are no bind values to substitute.
/// Without this check the query would fail deep in the executor with an internal
/// error, or quietly match nothing.
pub(crate) fn reject_unbound_slots(query: &DatalogQuery) -> Result<()> {
    reject_slots(collect_slot_names(query))
}

pub(crate) fn reject_unbound_update_slots(update: &DatalogUpdate) -> Result<()> {
    let mut names = collect_slot_names(&update.query);
    for count in [&update.max_work, &update.max_writes] {
        if let Count::Slot(name) = count {
            names.push(name.clone());
        }
    }
    for time in [&update.valid_from, &update.valid_to] {
        if let Some(UpdateTime::Slot(name)) = time {
            names.push(name.clone());
        }
    }
    for term in update
        .assertions
        .iter()
        .chain(&update.retractions)
        .flatten()
    {
        if let EdnValue::BindSlot(name) = term {
            names.push(name.clone());
        }
    }
    names.sort_unstable();
    names.dedup();
    reject_slots(names)
}

fn reject_slots(names: Vec<String>) -> Result<()> {
    if !names.is_empty() {
        let list = names
            .iter()
            .map(|n| format!("${n}"))
            .collect::<Vec<_>>()
            .join(", ");
        bail_coded!(ErrorCode::Api010, list);
    }
    Ok(())
}

fn collect_slot_names(query: &DatalogQuery) -> Vec<String> {
    let mut names: HashSet<String> = HashSet::new();
    if let Some(AsOf::Slot(name)) = &query.as_of {
        names.insert(name.clone());
    }
    if let Some(ValidAt::Slot(name)) = &query.valid_at {
        names.insert(name.clone());
    }
    for count in [
        &query.limit,
        &query.offset,
        &query.max_derived_facts,
        &query.max_results,
        &query.query_memory_limit,
        &query.max_iterations,
    ] {
        if let Some(Count::Slot(name)) = count {
            names.insert(name.clone());
        }
    }
    collect_slots_from_clauses(&query.where_clauses, &mut names);
    let mut result: Vec<String> = names.into_iter().collect();
    result.sort_unstable();
    result
}

fn collect_slots_from_clauses(clauses: &[WhereClause], names: &mut HashSet<String>) {
    for clause in clauses {
        match clause {
            WhereClause::Pattern(p) => {
                if let EdnValue::BindSlot(name) = &p.entity {
                    names.insert(name.clone());
                }
                // `prepare()` rejects attribute slots before collecting, so this
                // only matters for `reject_unbound_slots`.
                if let AttributeSpec::Real(EdnValue::BindSlot(name)) = &p.attribute {
                    names.insert(name.clone());
                }
                if let EdnValue::BindSlot(name) = &p.value {
                    names.insert(name.clone());
                }
            }
            WhereClause::Not(inner) => collect_slots_from_clauses(inner, names),
            WhereClause::NotJoin { clauses: inner, .. } => collect_slots_from_clauses(inner, names),
            WhereClause::Or(branches) => {
                for b in branches {
                    collect_slots_from_clauses(b, names);
                }
            }
            WhereClause::OrJoin { branches, .. } => {
                for b in branches {
                    collect_slots_from_clauses(b, names);
                }
            }
            WhereClause::Expr { expr, .. } => collect_slots_from_expr(expr, names),
            WhereClause::RuleInvocation { args, .. } => {
                for arg in args {
                    if let EdnValue::BindSlot(name) = arg {
                        names.insert(name.clone());
                    }
                }
            }
        }
    }
}

fn collect_slots_from_expr(expr: &Expr, names: &mut HashSet<String>) {
    match expr {
        Expr::Slot(name) => {
            names.insert(name.clone());
        }
        Expr::BinOp(_, l, r) => {
            collect_slots_from_expr(l, names);
            collect_slots_from_expr(r, names);
        }
        Expr::UnaryOp(_, arg) => collect_slots_from_expr(arg, names),
        Expr::Var(_) | Expr::Lit(_) | Expr::CollectSet { .. } => {}
    }
}

// ─── Substitution ─────────────────────────────────────────────────────────────

pub(crate) fn substitute(
    template: &DatalogQuery,
    bindings: &HashMap<&str, &BindValue>,
) -> Result<DatalogQuery> {
    let mut query = template.clone();

    // Only a slot is replaced; a literal `:as-of` / `:valid-at` is kept (#603).
    if let Some(AsOf::Slot(name)) = &query.as_of {
        query.as_of = Some(resolve_as_of_slot(name, bindings)?);
    }

    if let Some(ValidAt::Slot(name)) = &query.valid_at {
        query.valid_at = Some(resolve_valid_at_slot(name, bindings)?);
    }

    if let Some(Count::Slot(name)) = &query.limit {
        query.limit = Some(resolve_count_slot(name, ":limit", bindings)?);
    }

    if let Some(Count::Slot(name)) = &query.offset {
        query.offset = Some(resolve_count_slot(name, ":offset", bindings)?);
    }

    // The limit keywords (#870): the literal form's range and codes.
    for (target, option, min) in [
        (&mut query.max_derived_facts, ":max-derived-facts", 1),
        (&mut query.max_results, ":max-results", 1),
        (&mut query.query_memory_limit, ":query-memory-limit", 0),
        (&mut query.max_iterations, ":max-iterations", 1),
    ] {
        if let Some(Count::Slot(name)) = target {
            *target = Some(resolve_limit_slot(name, option, min, bindings)?);
        }
    }

    for clause in &mut query.where_clauses {
        substitute_where_clause(clause, bindings)?;
    }

    Ok(query)
}

pub(crate) fn substitute_update(
    template: &DatalogUpdate,
    bindings: &[(&str, BindValue)],
) -> Result<DatalogUpdate> {
    let bindings: HashMap<_, _> = bindings
        .iter()
        .map(|(name, value)| (*name, value))
        .collect();
    validate_clauses_no_attr_slots(&template.query.where_clauses)?;
    let mut update = template.clone();
    update.query = substitute(&template.query, &bindings)?;
    for (count, option) in [
        (&mut update.max_work, ":max-work"),
        (&mut update.max_writes, ":max-writes"),
    ] {
        if let Count::Slot(name) = count {
            *count = resolve_count_slot(name, option, &bindings)?;
        }
    }
    for (time, option) in [
        (&mut update.valid_from, ":valid-from"),
        (&mut update.valid_to, ":valid-to"),
    ] {
        if let Some(UpdateTime::Slot(name)) = time {
            *time = Some(UpdateTime::Timestamp(match bindings.get(name.as_str()) {
                Some(BindValue::Timestamp(t)) => *t,
                Some(other) => bail_coded!(
                    ErrorCode::Api024,
                    name,
                    option,
                    "Timestamp",
                    bind_value_type_name(other)
                ),
                None => bail_coded!(ErrorCode::Api022, name),
            }));
        }
    }
    for [entity, attribute, value] in update.assertions.iter_mut().chain(&mut update.retractions) {
        if let EdnValue::BindSlot(name) = entity {
            *entity = resolve_entity_slot(name, &bindings)?;
        }
        if let EdnValue::BindSlot(name) = attribute {
            *attribute = match bindings.get(name.as_str()) {
                Some(BindValue::Val(Value::Keyword(k))) => EdnValue::Keyword(k.clone()),
                Some(other) => bail_coded!(
                    ErrorCode::Api024,
                    name,
                    "attribute",
                    "Val(Keyword)",
                    bind_value_type_name(other)
                ),
                None => bail_coded!(ErrorCode::Api022, name),
            };
        }
        substitute_edn_value(value, &bindings)?;
    }
    Ok(update)
}

fn substitute_where_clause(
    clause: &mut WhereClause,
    bindings: &HashMap<&str, &BindValue>,
) -> Result<()> {
    match clause {
        WhereClause::Pattern(p) => substitute_pattern(p, bindings),
        WhereClause::Not(clauses) => {
            for c in clauses {
                substitute_where_clause(c, bindings)?;
            }
            Ok(())
        }
        WhereClause::NotJoin { clauses, .. } => {
            for c in clauses {
                substitute_where_clause(c, bindings)?;
            }
            Ok(())
        }
        WhereClause::Or(branches) => {
            for branch in branches {
                for c in branch {
                    substitute_where_clause(c, bindings)?;
                }
            }
            Ok(())
        }
        WhereClause::OrJoin { branches, .. } => {
            for branch in branches {
                for c in branch {
                    substitute_where_clause(c, bindings)?;
                }
            }
            Ok(())
        }
        WhereClause::Expr { expr, .. } => substitute_expr(expr, bindings),
        WhereClause::RuleInvocation { args, .. } => {
            for arg in args {
                substitute_edn_value(arg, bindings)?;
            }
            Ok(())
        }
    }
}

fn substitute_pattern(
    p: &mut crate::query::datalog::types::Pattern,
    bindings: &HashMap<&str, &BindValue>,
) -> Result<()> {
    if let EdnValue::BindSlot(name) = &p.entity {
        let name = name.clone();
        p.entity = resolve_entity_slot(&name, bindings)?;
    }
    if let EdnValue::BindSlot(name) = &p.value {
        let name = name.clone();
        p.value = resolve_value_slot(&name, bindings)?;
    }
    Ok(())
}

fn substitute_expr(expr: &mut Expr, bindings: &HashMap<&str, &BindValue>) -> Result<()> {
    match expr {
        Expr::Slot(name) => {
            let name = name.clone();
            *expr = Expr::Lit(resolve_val_slot(&name, bindings)?);
            Ok(())
        }
        Expr::BinOp(_, lhs, rhs) => {
            substitute_expr(lhs, bindings)?;
            substitute_expr(rhs, bindings)
        }
        Expr::UnaryOp(_, arg) => substitute_expr(arg, bindings),
        Expr::Var(_) | Expr::Lit(_) | Expr::CollectSet { .. } => Ok(()),
    }
}

fn substitute_edn_value(val: &mut EdnValue, bindings: &HashMap<&str, &BindValue>) -> Result<()> {
    if let EdnValue::BindSlot(name) = val {
        let name = name.clone();
        *val = resolve_value_slot(&name, bindings)?;
    }
    Ok(())
}

// ─── Slot resolvers ───────────────────────────────────────────────────────────

fn resolve_entity_slot(name: &str, bindings: &HashMap<&str, &BindValue>) -> Result<EdnValue> {
    match bindings.get(name) {
        Some(BindValue::Entity(u) | BindValue::Val(Value::Ref(u))) => Ok(EdnValue::Uuid(*u)),
        Some(other) => bail_coded!(
            ErrorCode::Api024,
            name,
            "entity",
            "Entity or Val(Ref)",
            bind_value_type_name(other)
        ),
        None => bail_coded!(ErrorCode::Api022, name),
    }
}

fn resolve_value_slot(name: &str, bindings: &HashMap<&str, &BindValue>) -> Result<EdnValue> {
    match bindings.get(name) {
        Some(BindValue::Val(v)) => Ok(value_to_edn(v)),
        Some(BindValue::Entity(u)) => Ok(EdnValue::Uuid(*u)),
        Some(other) => bail_coded!(
            ErrorCode::Api024,
            name,
            "value",
            "Val or Entity",
            bind_value_type_name(other)
        ),
        None => bail_coded!(ErrorCode::Api022, name),
    }
}

fn resolve_val_slot(name: &str, bindings: &HashMap<&str, &BindValue>) -> Result<Value> {
    match bindings.get(name) {
        Some(BindValue::Val(v)) => Ok(v.clone()),
        Some(BindValue::Entity(u)) => Ok(Value::Ref(*u)),
        Some(other) => bail_coded!(
            ErrorCode::Api024,
            name,
            "expression",
            "Val or Entity",
            bind_value_type_name(other)
        ),
        None => bail_coded!(ErrorCode::Api022, name),
    }
}

fn resolve_as_of_slot(name: &str, bindings: &HashMap<&str, &BindValue>) -> Result<AsOf> {
    match bindings.get(name) {
        Some(BindValue::TxCount(n)) => Ok(AsOf::Counter(*n)),
        Some(BindValue::Timestamp(t)) => Ok(AsOf::Timestamp(*t)),
        Some(other) => bail_coded!(
            ErrorCode::Api024,
            name,
            ":as-of",
            "TxCount or Timestamp",
            bind_value_type_name(other)
        ),
        None => bail_coded!(ErrorCode::Api022, name),
    }
}

/// A `:limit` or `:offset` slot (#306): `Val(Integer(n))` with `n >= 0`.
fn resolve_count_slot(
    name: &str,
    option: &str,
    bindings: &HashMap<&str, &BindValue>,
) -> Result<Count> {
    match bindings.get(name) {
        Some(BindValue::Val(Value::Integer(n))) if *n >= 0 => {
            Ok(Count::Literal(usize::try_from(*n).unwrap_or(usize::MAX)))
        }
        Some(BindValue::Val(Value::Integer(n))) => bail_coded!(ErrorCode::Prs115, option, n),
        Some(other) => bail_coded!(
            ErrorCode::Api024,
            name,
            option,
            "Val(Integer)",
            bind_value_type_name(other)
        ),
        None => bail_coded!(ErrorCode::Api022, name),
    }
}

/// A limit keyword's slot (#870): `Val(Integer(n))` with `n >= min`; below
/// it, INT-014 (`min` 1) or INT-015 (`min` 0), as for a literal.
fn resolve_limit_slot(
    name: &str,
    option: &str,
    min: i64,
    bindings: &HashMap<&str, &BindValue>,
) -> Result<Count> {
    match bindings.get(name) {
        Some(BindValue::Val(Value::Integer(n))) if *n >= min => {
            Ok(Count::Literal(usize::try_from(*n).unwrap_or(usize::MAX)))
        }
        Some(BindValue::Val(Value::Integer(_))) if min == 1 => {
            bail_coded!(ErrorCode::Int014, option)
        }
        Some(BindValue::Val(Value::Integer(_))) => bail_coded!(ErrorCode::Int015, option),
        Some(other) => bail_coded!(
            ErrorCode::Api024,
            name,
            option,
            "Val(Integer)",
            bind_value_type_name(other)
        ),
        None => bail_coded!(ErrorCode::Api022, name),
    }
}

fn resolve_valid_at_slot(name: &str, bindings: &HashMap<&str, &BindValue>) -> Result<ValidAt> {
    match bindings.get(name) {
        Some(BindValue::Timestamp(t)) => Ok(ValidAt::Timestamp(*t)),
        Some(BindValue::AnyValidTime) => Ok(ValidAt::AnyValidTime),
        Some(other) => bail_coded!(
            ErrorCode::Api024,
            name,
            ":valid-at",
            "Timestamp or AnyValidTime",
            bind_value_type_name(other)
        ),
        None => bail_coded!(ErrorCode::Api022, name),
    }
}

fn value_to_edn(v: &Value) -> EdnValue {
    match v {
        Value::String(s) => EdnValue::String(s.clone()),
        Value::Integer(i) => EdnValue::Integer(*i),
        Value::Float(f) => EdnValue::Float(*f),
        Value::Boolean(b) => EdnValue::Boolean(*b),
        Value::Keyword(k) => EdnValue::Keyword(k.clone()),
        Value::Ref(u) => EdnValue::Uuid(*u),
        Value::Null => EdnValue::Nil,
        Value::Set(s) => EdnValue::Set(s.iter().map(value_to_edn).collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::datalog::types::{BinOp, FindSpec, Pattern};

    fn make_query_entity_slot() -> DatalogQuery {
        DatalogQuery::new(
            vec![FindSpec::Variable("?name".to_string())],
            vec![WhereClause::Pattern(Pattern::new(
                EdnValue::BindSlot("entity".to_string()),
                EdnValue::Keyword(":person/name".to_string()),
                EdnValue::Symbol("?name".to_string()),
            ))],
        )
    }

    fn make_query_value_slot() -> DatalogQuery {
        DatalogQuery::new(
            vec![FindSpec::Variable("?e".to_string())],
            vec![WhereClause::Pattern(Pattern::new(
                EdnValue::Symbol("?e".to_string()),
                EdnValue::Keyword(":person/name".to_string()),
                EdnValue::BindSlot("name".to_string()),
            ))],
        )
    }

    fn make_query_attr_slot() -> DatalogQuery {
        DatalogQuery::new(
            vec![FindSpec::Variable("?v".to_string())],
            vec![WhereClause::Pattern(Pattern::new(
                EdnValue::Symbol("?e".to_string()),
                EdnValue::BindSlot("attr".to_string()),
                EdnValue::Symbol("?v".to_string()),
            ))],
        )
    }

    fn make_query_as_of_slot() -> DatalogQuery {
        let mut q = DatalogQuery::new(
            vec![FindSpec::Variable("?v".to_string())],
            vec![WhereClause::Pattern(Pattern::new(
                EdnValue::Symbol("?e".to_string()),
                EdnValue::Keyword(":score".to_string()),
                EdnValue::Symbol("?v".to_string()),
            ))],
        );
        q.as_of = Some(AsOf::Slot("tx".to_string()));
        q
    }

    fn make_query_valid_at_slot() -> DatalogQuery {
        let mut q = DatalogQuery::new(
            vec![FindSpec::Variable("?v".to_string())],
            vec![WhereClause::Pattern(Pattern::new(
                EdnValue::Symbol("?e".to_string()),
                EdnValue::Keyword(":score".to_string()),
                EdnValue::Symbol("?v".to_string()),
            ))],
        );
        q.valid_at = Some(ValidAt::Slot("date".to_string()));
        q
    }

    fn make_query_expr_slot() -> DatalogQuery {
        DatalogQuery::new(
            vec![FindSpec::Variable("?v".to_string())],
            vec![
                WhereClause::Pattern(Pattern::new(
                    EdnValue::Symbol("?e".to_string()),
                    EdnValue::Keyword(":score".to_string()),
                    EdnValue::Symbol("?v".to_string()),
                )),
                WhereClause::Expr {
                    expr: Expr::BinOp(
                        BinOp::Gte,
                        Box::new(Expr::Var("?v".to_string())),
                        Box::new(Expr::Slot("threshold".to_string())),
                    ),
                    binding: None,
                },
            ],
        )
    }

    #[test]
    fn test_validate_rejects_attribute_slot() {
        let q = make_query_attr_slot();
        let result = validate_no_attribute_slots(&q);
        assert!(result.is_err(), "expected error for attribute slot");
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("attribute position")
        );
    }

    #[test]
    fn test_validate_accepts_entity_slot() {
        let q = make_query_entity_slot();
        assert!(validate_no_attribute_slots(&q).is_ok());
    }

    #[test]
    fn test_validate_accepts_value_slot() {
        let q = make_query_value_slot();
        assert!(validate_no_attribute_slots(&q).is_ok());
    }

    #[test]
    fn test_collect_entity_slot_name() {
        let q = make_query_entity_slot();
        let names = collect_slot_names(&q);
        assert_eq!(names, vec!["entity"]);
    }

    #[test]
    fn test_collect_value_slot_name() {
        let q = make_query_value_slot();
        let names = collect_slot_names(&q);
        assert_eq!(names, vec!["name"]);
    }

    #[test]
    fn test_collect_as_of_slot_name() {
        let q = make_query_as_of_slot();
        let names = collect_slot_names(&q);
        assert!(names.contains(&"tx".to_string()));
    }

    #[test]
    fn test_collect_valid_at_slot_name() {
        let q = make_query_valid_at_slot();
        let names = collect_slot_names(&q);
        assert!(names.contains(&"date".to_string()));
    }

    #[test]
    fn test_collect_expr_slot_name() {
        let q = make_query_expr_slot();
        let names = collect_slot_names(&q);
        assert!(names.contains(&"threshold".to_string()));
    }

    #[test]
    fn test_collect_deduplicates() {
        let q = DatalogQuery::new(
            vec![
                FindSpec::Variable("?name".to_string()),
                FindSpec::Variable("?age".to_string()),
            ],
            vec![
                WhereClause::Pattern(Pattern::new(
                    EdnValue::BindSlot("entity".to_string()),
                    EdnValue::Keyword(":person/name".to_string()),
                    EdnValue::Symbol("?name".to_string()),
                )),
                WhereClause::Pattern(Pattern::new(
                    EdnValue::BindSlot("entity".to_string()),
                    EdnValue::Keyword(":person/age".to_string()),
                    EdnValue::Symbol("?age".to_string()),
                )),
            ],
        );
        let names = collect_slot_names(&q);
        assert_eq!(names.len(), 1);
        assert_eq!(names[0], "entity");
    }

    #[test]
    fn test_substitute_entity_slot() {
        let q = make_query_entity_slot();
        let uuid = Uuid::new_v4();
        let bv = BindValue::Entity(uuid);
        let bindings: HashMap<&str, &BindValue> = [("entity", &bv)].into();
        let filled = substitute(&q, &bindings).unwrap();
        match &filled.where_clauses[0] {
            WhereClause::Pattern(p) => {
                assert_eq!(p.entity, EdnValue::Uuid(uuid));
            }
            _ => panic!("expected Pattern"),
        }
    }

    #[test]
    fn test_substitute_value_slot() {
        let q = make_query_value_slot();
        let bv = BindValue::Val(Value::String("Alice".to_string()));
        let bindings: HashMap<&str, &BindValue> = [("name", &bv)].into();
        let filled = substitute(&q, &bindings).unwrap();
        match &filled.where_clauses[0] {
            WhereClause::Pattern(p) => {
                assert_eq!(p.value, EdnValue::String("Alice".to_string()));
            }
            _ => panic!("expected Pattern"),
        }
    }

    fn make_query_limit_slot() -> DatalogQuery {
        let mut q = make_query_as_of_slot();
        q.as_of = None;
        q.limit = Some(Count::Slot("n".to_string()));
        q
    }

    fn limit_code(bv: Option<BindValue>) -> &'static str {
        let q = make_query_limit_slot();
        let bindings: HashMap<&str, &BindValue> = bv.iter().map(|b| ("n", b)).collect();
        let e = substitute(&q, &bindings).expect_err("should be rejected");
        crate::MinigrafError::from(e).code()
    }

    #[test]
    fn limit_slot_is_collected_and_rejected_unbound() {
        let q = make_query_limit_slot();
        assert_eq!(collect_slot_names(&q), vec!["n".to_string()]);
        let e = reject_unbound_slots(&q).expect_err("unbound");
        assert_eq!(crate::MinigrafError::from(e).code(), "API-010");
    }

    #[test]
    fn limit_slot_takes_a_non_negative_integer() {
        let q = make_query_limit_slot();
        for n in [0, 1, 7] {
            let bv = BindValue::Val(Value::Integer(n));
            let bindings: HashMap<&str, &BindValue> = [("n", &bv)].into();
            let filled = substitute(&q, &bindings).unwrap();
            assert_eq!(filled.limit, Some(Count::Literal(n as usize)));
        }
        // A literal is kept.
        let mut lit = make_query_limit_slot();
        lit.limit = Some(Count::Literal(4));
        let filled = substitute(&lit, &HashMap::new()).unwrap();
        assert_eq!(filled.limit, Some(Count::Literal(4)));
    }

    #[test]
    fn limit_slot_errors() {
        assert_eq!(
            limit_code(Some(BindValue::Val(Value::Integer(-1)))),
            "PRS-115"
        );
        assert_eq!(
            limit_code(Some(BindValue::Val(Value::Float(1.0)))),
            "API-024"
        );
        assert_eq!(limit_code(Some(BindValue::TxCount(3))), "API-024");
        assert_eq!(limit_code(None), "API-022");
    }

    #[test]
    fn offset_slot_is_collected_and_resolved() {
        let mut q = make_query_limit_slot();
        q.offset = Some(Count::Slot("o".to_string()));
        assert_eq!(
            collect_slot_names(&q),
            vec!["n".to_string(), "o".to_string()]
        );
        let (n, o) = (
            BindValue::Val(Value::Integer(2)),
            BindValue::Val(Value::Integer(5)),
        );
        let bindings: HashMap<&str, &BindValue> = [("n", &n), ("o", &o)].into();
        let filled = substitute(&q, &bindings).unwrap();
        assert_eq!(filled.offset, Some(Count::Literal(5)));
        assert_eq!(filled.limit, Some(Count::Literal(2)));
        let code = |bv: Option<BindValue>| {
            let bindings: HashMap<&str, &BindValue> = std::iter::once(("n", &n))
                .chain(bv.iter().map(|b| ("o", b)))
                .collect();
            crate::MinigrafError::from(substitute(&q, &bindings).expect_err("rejected")).code()
        };
        assert_eq!(code(Some(BindValue::Val(Value::Integer(-1)))), "PRS-115");
        assert_eq!(code(Some(BindValue::Val(Value::Float(1.0)))), "API-024");
        assert_eq!(code(None), "API-022");
        // One slot for both.
        let mut both = make_query_limit_slot();
        both.offset = Some(Count::Slot("n".to_string()));
        assert_eq!(collect_slot_names(&both), vec!["n".to_string()]);
        let bindings: HashMap<&str, &BindValue> = [("n", &o)].into();
        let filled = substitute(&both, &bindings).unwrap();
        assert_eq!(
            (filled.limit, filled.offset),
            (Some(Count::Literal(5)), Some(Count::Literal(5)))
        );
    }

    #[test]
    fn test_substitute_as_of_counter() {
        let q = make_query_as_of_slot();
        let bv = BindValue::TxCount(42);
        let bindings: HashMap<&str, &BindValue> = [("tx", &bv)].into();
        let filled = substitute(&q, &bindings).unwrap();
        assert!(matches!(filled.as_of, Some(AsOf::Counter(42))));
    }

    #[test]
    fn test_substitute_as_of_timestamp() {
        let q = make_query_as_of_slot();
        let bv = BindValue::Timestamp(1_685_577_600_000);
        let bindings: HashMap<&str, &BindValue> = [("tx", &bv)].into();
        let filled = substitute(&q, &bindings).unwrap();
        assert!(matches!(
            filled.as_of,
            Some(AsOf::Timestamp(1_685_577_600_000))
        ));
    }

    #[test]
    fn test_substitute_valid_at_timestamp() {
        let q = make_query_valid_at_slot();
        let bv = BindValue::Timestamp(1_685_577_600_000);
        let bindings: HashMap<&str, &BindValue> = [("date", &bv)].into();
        let filled = substitute(&q, &bindings).unwrap();
        assert!(matches!(
            filled.valid_at,
            Some(ValidAt::Timestamp(1_685_577_600_000))
        ));
    }

    #[test]
    fn test_substitute_keeps_literal_as_of_and_valid_at() {
        // #603: only a slot is replaced.
        let mut q = make_query_entity_slot();
        q.as_of = Some(AsOf::Counter(3));
        q.valid_at = Some(ValidAt::AnyValidTime);
        let bv = BindValue::Entity(uuid::Uuid::nil());
        let bindings: HashMap<&str, &BindValue> = [("entity", &bv)].into();
        let filled = substitute(&q, &bindings).unwrap();
        assert!(matches!(filled.as_of, Some(AsOf::Counter(3))));
        assert!(matches!(filled.valid_at, Some(ValidAt::AnyValidTime)));
        q.as_of = Some(AsOf::Timestamp(5));
        q.valid_at = Some(ValidAt::Timestamp(7));
        let filled = substitute(&q, &bindings).unwrap();
        assert!(matches!(filled.as_of, Some(AsOf::Timestamp(5))));
        assert!(matches!(filled.valid_at, Some(ValidAt::Timestamp(7))));
    }

    #[test]
    fn test_substitute_valid_at_any() {
        let q = make_query_valid_at_slot();
        let bv = BindValue::AnyValidTime;
        let bindings: HashMap<&str, &BindValue> = [("date", &bv)].into();
        let filled = substitute(&q, &bindings).unwrap();
        assert!(matches!(filled.valid_at, Some(ValidAt::AnyValidTime)));
    }

    #[test]
    fn test_substitute_expr_slot() {
        let q = make_query_expr_slot();
        let bv = BindValue::Val(Value::Integer(50));
        let bindings: HashMap<&str, &BindValue> = [("threshold", &bv)].into();
        let filled = substitute(&q, &bindings).unwrap();
        match &filled.where_clauses[1] {
            WhereClause::Expr {
                expr: Expr::BinOp(_, _, rhs),
                ..
            } => {
                assert!(matches!(rhs.as_ref(), Expr::Lit(Value::Integer(50))));
            }
            _ => panic!("expected BinOp Expr clause"),
        }
    }

    #[test]
    fn test_substitute_type_mismatch_entity_gets_val() {
        let q = make_query_entity_slot();
        let bv = BindValue::Val(Value::String("Alice".to_string()));
        let bindings: HashMap<&str, &BindValue> = [("entity", &bv)].into();
        let result = substitute(&q, &bindings);
        assert!(result.is_err(), "expected type mismatch error");
        assert!(result.unwrap_err().to_string().contains("entity position"));
    }

    #[test]
    fn test_substitute_type_mismatch_as_of_gets_val() {
        let q = make_query_as_of_slot();
        let bv = BindValue::Val(Value::Integer(42));
        let bindings: HashMap<&str, &BindValue> = [("tx", &bv)].into();
        let result = substitute(&q, &bindings);
        assert!(result.is_err(), "expected type mismatch error");
        assert!(result.unwrap_err().to_string().contains(":as-of position"));
    }

    #[test]
    fn test_substitute_type_mismatch_valid_at_gets_tx_count() {
        let q = make_query_valid_at_slot();
        let bv = BindValue::TxCount(5);
        let bindings: HashMap<&str, &BindValue> = [("date", &bv)].into();
        let result = substitute(&q, &bindings);
        assert!(result.is_err(), "expected type mismatch error");
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains(":valid-at position")
        );
    }
}

#[cfg(test)]
mod update_tests {
    use super::*;
    use crate::query::datalog::parser::parse_datalog_command;
    use crate::query::datalog::types::{DatalogUpdate, UpdateTime};

    fn update(sections: &str) -> DatalogUpdate {
        let input = format!("(update [:where [?e :a ?v] :assert [[?e :b ?v]] {sections}])");
        match parse_datalog_command(&input).unwrap() {
            DatalogCommand::Update(update) => *update,
            _ => panic!("expected update"),
        }
    }

    #[test]
    fn update_budget_slots() {
        for option in [":max-work", ":max-writes"] {
            let other = if option == ":max-work" {
                ":max-writes"
            } else {
                ":max-work"
            };
            let template = update(&format!("{option} $n {other} 0"));
            for (bindings, code) in [
                (vec![], "API-022"),
                (vec![("n", BindValue::Val(Value::Integer(-1)))], "PRS-115"),
                (vec![("n", BindValue::Timestamp(1))], "API-024"),
                (vec![("n", BindValue::Val(Value::Float(1.0)))], "API-024"),
            ] {
                assert_eq!(
                    crate::MinigrafError::from(
                        substitute_update(&template, &bindings).unwrap_err()
                    )
                    .code(),
                    code
                );
            }
            for n in [0, i64::MAX] {
                let filled =
                    substitute_update(&template, &[("n", BindValue::Val(Value::Integer(n)))])
                        .unwrap();
                let cap = if option == ":max-work" {
                    filled.max_work
                } else {
                    filled.max_writes
                };
                assert_eq!(
                    cap,
                    Count::Literal(usize::try_from(n).unwrap_or(usize::MAX))
                );
            }
        }
    }

    #[test]
    fn update_time_slots() {
        for option in [":valid-from", ":valid-to"] {
            let template = update(&format!(":max-work 1 :max-writes 1 {option} $t"));
            for value in [
                BindValue::AnyValidTime,
                BindValue::Val(Value::Integer(1)),
                BindValue::TxCount(1),
            ] {
                assert_eq!(
                    crate::MinigrafError::from(
                        substitute_update(&template, &[("t", value)]).unwrap_err()
                    )
                    .code(),
                    "API-024"
                );
            }
            assert_eq!(
                crate::MinigrafError::from(substitute_update(&template, &[]).unwrap_err()).code(),
                "API-022"
            );
            let filled = substitute_update(&template, &[("t", BindValue::Timestamp(42))]).unwrap();
            let time = if option == ":valid-from" {
                filled.valid_from
            } else {
                filled.valid_to
            };
            assert_eq!(time, Some(UpdateTime::Timestamp(42)));
        }
        let template = update(":max-work $s :max-writes 1 :valid-from $s");
        for value in [BindValue::Timestamp(1), BindValue::Val(Value::Integer(1))] {
            assert_eq!(
                crate::MinigrafError::from(
                    substitute_update(&template, &[("s", value)]).unwrap_err()
                )
                .code(),
                "API-024"
            );
        }
    }

    #[test]
    fn update_template_and_query_slots() {
        let DatalogCommand::Update(template) = parse_datalog_command("(update [:where [$e :a $v] :assert [[$e $a $v]] :max-work $n :max-writes $n :valid-at $t :query-memory-limit $m :max-derived-facts $d :max-iterations $i])").unwrap() else { panic!("update"); };
        let filled = substitute_update(
            &template,
            &[
                ("e", BindValue::Entity(uuid::Uuid::from_u128(1))),
                ("a", BindValue::Val(Value::Keyword(":copy".into()))),
                ("v", BindValue::Val(Value::Keyword(":value".into()))),
                ("n", BindValue::Val(Value::Integer(10))),
                ("t", BindValue::AnyValidTime),
                ("m", BindValue::Val(Value::Integer(0))),
                ("d", BindValue::Val(Value::Integer(3))),
                ("i", BindValue::Val(Value::Integer(4))),
            ],
        )
        .unwrap();
        assert_eq!(
            filled.assertions,
            vec![[
                EdnValue::Uuid(uuid::Uuid::from_u128(1)),
                EdnValue::Keyword(":copy".into()),
                EdnValue::Keyword(":value".into())
            ]]
        );
        assert_eq!(filled.query.valid_at, Some(ValidAt::AnyValidTime));
        assert_eq!(filled.query.query_memory_limit, Some(Count::Literal(0)));
        assert_eq!(filled.query.max_derived_facts, Some(Count::Literal(3)));
        assert_eq!(filled.query.max_iterations, Some(Count::Literal(4)));
        reject_unbound_slots(&filled.query).unwrap();
        let template = update(":max-work 1 :max-writes 1 :max-iterations $s");
        assert_eq!(
            crate::MinigrafError::from(
                substitute_update(&template, &[("s", BindValue::Val(Value::Integer(0)))])
                    .unwrap_err()
            )
            .code(),
            "INT-014"
        );
    }
}
