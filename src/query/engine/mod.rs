//! Streaming query engine (#473): operators that pass batches of id cells
//! over one [`Snapshot`].
//!
//! Every query runs here (#551).

mod aggregate;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod aggregate_order_tests;
mod anti;
mod batch;
mod cell;
mod collect;
mod distinct;
mod filter;
mod ids;
mod join;
mod limit;
pub(crate) mod meter;
mod order;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod order_tests;
mod plan;
mod project;
mod recursive;
mod relation;
mod scan;
mod seed;
mod sort;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
mod union;
mod window;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod window_order_tests;

use crate::error::{ErrorCode, err_coded};
use crate::graph::storage::Snapshot;
use crate::graph::types::{EntityId, Value};
use crate::query::datalog::executor::QueryResult;
use crate::query::datalog::functions::FunctionRegistry;
use crate::storage::{CommittedReader, KeySource, TxBound};
use anyhow::Result;
use batch::Batch;
use ids::IdSpace;
pub(crate) use meter::Meter;
#[cfg(feature = "test-hooks")]
pub use order::InputOrderGuard;
#[cfg(feature = "test-hooks")]
pub(crate) use order::set_enabled as set_input_order;
pub(crate) use plan::{Plan, plan, plan_rules, udfs};
pub(crate) use recursive::Limits;
use std::sync::Arc;

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    /// Per-thread counts of query execution events checked by nightly tests
    /// (#863). Only test and `test-hooks` builds count these events.
    static PATH_EVENTS: std::cell::RefCell<std::collections::BTreeMap<&'static str, u64>> =
        const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
}

/// Count path event `name` on this thread (#863).
#[inline]
pub(crate) fn path_event(name: &'static str) {
    #[cfg(any(test, feature = "test-hooks"))]
    PATH_EVENTS.with(|m| *m.borrow_mut().entry(name).or_default() += 1);
    #[cfg(not(any(test, feature = "test-hooks")))]
    let _ = name;
}

#[inline]
pub(crate) fn work_event(work: Option<&crate::query::work::Work>, name: &'static str) {
    #[cfg(any(test, feature = "test-hooks"))]
    if work.is_some() {
        path_event(name);
    }
    #[cfg(not(any(test, feature = "test-hooks")))]
    let _ = (work, name);
}

#[inline]
pub(crate) fn temporary(
    work: Option<&crate::query::work::Work>,
    name: &'static str,
    entries: usize,
) {
    #[cfg(any(test, feature = "test-hooks"))]
    PATH_EVENTS.with(|m| {
        if work.is_none() {
            return;
        }
        let mut m = m.borrow_mut();
        let peak = m.entry(name).or_default();
        *peak = (*peak).max(entries as u64);
    });
    #[cfg(not(any(test, feature = "test-hooks")))]
    let _ = (work, name, entries);
}

/// Return and reset this thread's event counts (#863).
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) fn take_path_events() -> std::collections::BTreeMap<&'static str, u64> {
    PATH_EVENTS.with(|m| m.take())
}

#[cfg(test)]
thread_local! {
    /// Queries this thread ran on the engine (tests check routing with it).
    pub(crate) static RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Most rows in one internal batch (spec §5.1).
pub(crate) const BATCH_ROWS: usize = 1024;

/// What every operator of one query reads and shares, for one pull.
pub(crate) struct Ctx<'a> {
    snapshot: &'a Snapshot,
    /// Key-level reads of the committed generation; `None` for an in-memory
    /// database.
    keys: Option<&'a dyn KeySource>,
    ids: &'a mut IdSpace,
    /// Predicates for expression clauses.
    functions: &'a FunctionRegistry,
    /// In a rule query, the relations its rules derived (#548).
    derived: Option<&'a relation::Relations>,
    /// The versions the query's `:as-of` keeps (#551).
    bound: &'a TxBound,
}

impl Ctx<'_> {
    #[inline]
    fn examine(&self, kind: &'static str) -> Result<()> {
        crate::query::work::charge(self.snapshot.work.as_deref())?;
        work_event(self.snapshot.work.as_deref(), kind);
        Ok(())
    }
}

/// What one operator has done (spec §6.3): rows it read or received, rows
/// and batches it passed on, and the bytes it holds (#549).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counters {
    pub(crate) op: &'static str,
    pub(crate) rows_in: u64,
    pub(crate) rows_out: u64,
    pub(crate) batches: u64,
    pub(crate) bytes_held: u64,
}

impl Counters {
    fn new(op: &'static str) -> Self {
        Counters {
            op,
            ..Counters::default()
        }
    }

    /// Count `batch` as passed on.
    fn out(&mut self, batch: &Batch) {
        self.rows_out += batch.len as u64;
        self.batches += 1;
    }
}

/// One operator of a query (spec §6). `next_batch` never returns an empty
/// batch; after `close`, it returns `None` and reads nothing.
pub(crate) trait Operator: Send {
    fn next_batch(&mut self, ctx: &mut Ctx<'_>) -> Result<Option<Batch>>;
    /// Start again from the beginning, reopening a closed operator, with
    /// `seed` as the row of the plan's [`seed::Seed`], if it has one (#546).
    /// Only a correlated body's plan is rewound.
    fn rewind(&mut self, seed: &[cell::Cell]);
    /// Stop: release what the operator holds and close its children.
    fn close(&mut self);
    /// This operator's counters, then its children's.
    fn counters(&self, out: &mut Vec<Counters>);
}

/// A query on the engine: its operator tree over one snapshot, pulled one
/// batch at a time. Owned, so a cursor can hold it.
pub(crate) struct Stream {
    snapshot: Snapshot,
    ids: IdSpace,
    /// The functions the query opened with (#180): no lock is held while a
    /// user function runs, and a function registered later is not seen.
    functions: Arc<FunctionRegistry>,
    root: Box<dyn Operator>,
    meter: Arc<Meter>,
    /// The column of each `:find` element in the root's rows.
    find: Vec<usize>,
    vars: Vec<String>,
    project: Counters,
    /// Full-input windows retain DICT lookups until the stream ends (#547).
    /// Certified partition windows instead evict at internal input/result
    /// boundaries and outer pulls; ids stay valid under the pin (#641).
    hold_ids: bool,
    /// In a rule query, the relations its rules derived (#548).
    relations: Option<relation::Relations>,
    /// The versions the query's `:as-of` keeps, and the bytes its ranges
    /// hold (#551).
    bound: TxBound,
    bound_held: meter::Held,
    closed: bool,
}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stream")
            .field("vars", &self.vars)
            .field("closed", &self.closed)
            .field("counters", &self.counters())
            .finish_non_exhaustive()
    }
}

/// The key-level reads of `snapshot`'s committed generation, if it has one.
fn keys(snapshot: &Snapshot) -> Result<Option<&dyn KeySource>> {
    match &snapshot.committed {
        Some(reader) => match reader.key_source() {
            Some(k) => Ok(Some(k)),
            // Only a test reader has none (#551 plan, decision 12).
            None => Err(err_coded!(
                ErrorCode::Int049,
                "a committed reader without keys"
            )),
        },
        None => Ok(None),
    }
}

/// Open `plan` over `snapshot`, holding at most `memory_limit` bytes.
pub(crate) fn open(
    snapshot: Snapshot,
    mut plan: Plan,
    functions: Arc<FunctionRegistry>,
    memory_limit: usize,
) -> Result<Stream> {
    let keys = keys(&snapshot)?;
    let meter = Meter::new(memory_limit);
    let bound = resolve(&snapshot, plan.as_of, &meter)?;
    order::resolve(&snapshot, keys, &functions, &mut plan);
    if let Some(work) = &snapshot.work {
        work.check()?;
    }
    let ids = IdSpace::new(keys, &meter);
    Ok(stream(snapshot, ids, plan, functions, None, meter, bound))
}

/// The versions `as_of` keeps in `snapshot`, and its ranges charged to
/// `meter` (#551 plan, decision 6).
fn resolve(
    snapshot: &Snapshot,
    as_of: plan::AsOfSpec,
    meter: &Arc<Meter>,
) -> Result<(TxBound, meter::Held)> {
    let mut held = meter::Held::new(meter, "AsOf");
    let bound = match as_of {
        plan::AsOfSpec::None => TxBound::All,
        plan::AsOfSpec::Counter(n) => TxBound::Upto(n),
        plan::AsOfSpec::Timestamp(t) => snapshot.tx_bound(t)?,
    };
    if let TxBound::Timestamp { committed, .. } = &bound {
        held.charge(std::mem::size_of_val::<[(u64, u64)]>(committed))?;
    }
    Ok((bound, held))
}

/// Open the rule query `plan` over `snapshot`: derive its relations, with
/// the magic seeds `seeds` as rows, then open its body (#548). An error from
/// the rules fails the query here. `keywords` are the keyword constants the
/// query's rule calls name as entities: value probes find their facts from
/// the entity (#721).
pub(crate) fn open_rules(
    snapshot: Snapshot,
    plan: plan::RulesPlan,
    seeds: &[(EntityId, String, Value)],
    keywords: &[String],
    functions: Arc<FunctionRegistry>,
    limits: recursive::Limits,
) -> Result<Stream> {
    let meter = Meter::new(limits.query_memory);
    let bound = resolve(&snapshot, plan.as_of, &meter)?;
    let (ids, relations) = {
        let keys = keys(&snapshot)?;
        let mut ids = IdSpace::new(keys, &meter);
        let iids = plan
            .evaluated
            .attrs
            .iter()
            .map(|a| ids.iid(keys, a))
            .collect::<Result<Vec<u64>>>()?;
        for k in keywords {
            let e = crate::query::datalog::matcher::edn_to_entity_id(
                &crate::query::datalog::types::EdnValue::Keyword(k.clone()),
            )
            .map_err(|e| err_coded!(ErrorCode::Int049, format!("query engine: {e}")))?;
            let (e, i) = (ids.eid(keys, &e)?, ids.iid(keys, k)?);
            ids.probes_mut().note(e, i)?;
        }
        let mut rels = relation::Relations::new(iids, &meter);
        for (e, a, v) in seeds {
            crate::query::work::charge(snapshot.work.as_deref())?;
            work_event(snapshot.work.as_deref(), "examined_magic_seed");
            if let Some(&rel) = plan.evaluated.by_attr.get(a) {
                let row = [
                    cell::Cell::Eid(ids.eid(keys, e)?),
                    cell::Cell::of_value(&mut ids, keys, v)?,
                ];
                rels.add(rel, row)?;
            }
        }
        rels.end_round();
        let reads = recursive::Reads {
            snapshot: &snapshot,
            keys,
            functions: &functions,
            bound: &bound.0,
        };
        recursive::evaluate(&plan, &mut rels, &reads, &mut ids, limits, &meter)?;
        (ids, rels)
    };
    Ok(stream(
        snapshot,
        ids,
        plan.body,
        functions,
        Some(relations),
        meter,
        bound,
    ))
}

/// The stream of `plan` over `snapshot`.
fn stream(
    snapshot: Snapshot,
    ids: IdSpace,
    plan: Plan,
    functions: Arc<FunctionRegistry>,
    relations: Option<relation::Relations>,
    meter: Arc<Meter>,
    (bound, bound_held): (TxBound, meter::Held),
) -> Stream {
    let Plan {
        source,
        steps,
        find,
        vars,
        as_of: _,
    } = plan;
    let hold_ids = steps.iter().any(|s| {
        matches!(s, plan::Step::Window { mode, .. } if !matches!(mode, plan::WindowMode::Partitioned { .. }))
    });
    let root = build(source, steps, &meter);
    Stream {
        snapshot,
        ids,
        functions,
        root,
        meter,
        find,
        vars,
        project: Counters::new("Project"),
        hold_ids,
        relations,
        bound,
        bound_held,
        closed: false,
    }
}

/// The operator tree of a plan's source and steps, its holders counting on
/// `meter`.
pub(crate) fn build(
    source: plan::Source,
    steps: Vec<plan::Step>,
    meter: &Arc<Meter>,
) -> Box<dyn Operator> {
    let mut root: Box<dyn Operator> = match source {
        plan::Source::Scan(spec) => Box::new(scan::Scan::new(spec)),
        plan::Source::Seed => Box::new(seed::Seed::new()),
    };
    for step in steps {
        root = match step {
            plan::Step::Join(spec) => Box::new(join::Join::new(root, spec, meter)),
            plan::Step::CollectSet(spec) => Box::new(collect::CollectSet::new(root, spec, meter)),
            plan::Step::Anti(body) => Box::new(anti::AntiJoin::new(root, body, meter)),
            plan::Step::Union(branches) => Box::new(union::Union::new(root, branches, meter)),
            plan::Step::Distinct(slots) => Box::new(distinct::Distinct::new(root, slots, meter)),
            plan::Step::DistinctFind(slots) => {
                Box::new(distinct::Distinct::projected(root, slots, meter))
            }
            plan::Step::Aggregate {
                groups,
                aggs,
                zero_row,
                grouping,
                ..
            } => Box::new(aggregate::Aggregate::new(
                root,
                groups,
                aggs,
                zero_row,
                grouping == plan::Grouping::Ordered,
                meter,
            )),
            plan::Step::Window {
                find,
                named,
                keep,
                mode,
            } => {
                let partition = match mode {
                    plan::WindowMode::Partitioned { slot, order } => Some((slot, order)),
                    plan::WindowMode::Full | plan::WindowMode::Candidate(_) => None,
                };
                Box::new(window::Window::new(
                    root, find, named, keep, partition, meter,
                ))
            }
            plan::Step::Sort { cols, order, keep } => {
                Box::new(sort::Sort::new(root, cols, order, keep, meter))
            }
            plan::Step::Limit { offset, limit } => Box::new(limit::Limit::new(root, offset, limit)),
            step => Box::new(filter::Apply::new(root, step)),
        };
    }
    root
}

impl Stream {
    /// A stream of `root`'s batches, projecting slot 0 as `?x`.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn for_test(snapshot: Snapshot, root: Box<dyn Operator>) -> Self {
        let meter = Meter::unlimited();
        let bound_held = meter::Held::new(&meter, "AsOf");
        Stream {
            snapshot,
            ids: IdSpace::new(None, &meter),
            functions: Arc::new(FunctionRegistry::with_builtins()),
            root,
            meter,
            find: vec![0],
            vars: vec!["?x".to_string()],
            project: Counters::new("Project"),
            hold_ids: false,
            relations: None,
            bound: TxBound::All,
            bound_held,
            closed: false,
        }
    }

    /// The rows of the next batch, as values, or `None` once every row has
    /// been returned. Never an empty batch. After an error, or `close`, it
    /// returns `None`.
    pub(crate) fn next_rows(&mut self) -> Result<Option<Vec<Vec<Value>>>> {
        if self.closed {
            return Ok(None);
        }
        let rows = self.pull();
        let more = matches!(rows, Ok(Some(_)));
        if !self.hold_ids || !more {
            self.ids.end_pull();
        }
        if !more {
            self.close();
        }
        rows
    }

    fn pull(&mut self) -> Result<Option<Vec<Vec<Value>>>> {
        let mut ctx = Ctx {
            snapshot: &self.snapshot,
            keys: self
                .snapshot
                .committed
                .as_deref()
                .and_then(CommittedReader::key_source),
            ids: &mut self.ids,
            functions: &self.functions,
            derived: self.relations.as_ref(),
            bound: &self.bound,
        };
        let Some(batch) = self.root.next_batch(&mut ctx)? else {
            return Ok(None);
        };
        self.project.rows_in += batch.len as u64;
        let rows = project::project(&batch, &self.find, &mut ctx)?;
        self.project.out(&batch);
        Ok(Some(rows))
    }

    /// Stop every operator and release what the query holds. Idempotent;
    /// dropping the stream does the same.
    pub(crate) fn close(&mut self) {
        if !self.closed {
            self.closed = true;
            self.root.close();
            // Drop the tree, which releases what every operator holds (a
            // hashed body keeps its table across a close, for its next
            // rewind), and keep its counters.
            let mut counters = Vec::new();
            self.root.counters(&mut counters);
            self.root = Box::new(Closed(counters));
            self.ids.release();
            self.relations = None;
            self.bound = TxBound::All;
            self.bound_held.release();
        }
    }

    /// The query's meter.
    pub(crate) fn meter(&self) -> &Arc<Meter> {
        &self.meter
    }

    /// The most bytes the query's holders counted at once, in total or for
    /// one tracked op (`Window`, `Aggregate`, `IdSpace`) (#863).
    #[cfg(any(all(test, not(target_arch = "wasm32")), feature = "test-hooks"))]
    pub(crate) fn memory_peak(&self, op: Option<&str>) -> usize {
        match op {
            Some(op) => self.meter.peak_for(op),
            None => self.meter.peak(),
        }
    }

    pub(crate) fn vars(&self) -> &[String] {
        &self.vars
    }

    /// The counters of every operator, from `Project` down to the scan.
    pub(crate) fn counters(&self) -> Vec<Counters> {
        let mut out = vec![self.project];
        self.root.counters(&mut out);
        out
    }

    /// Every row, as one result.
    pub(crate) fn collect(mut self) -> Result<QueryResult> {
        let mut results = Vec::new();
        while let Some(rows) = self.next_rows()? {
            results.extend(rows);
        }
        Ok(QueryResult::QueryResults {
            vars: std::mem::take(&mut self.vars),
            results,
        })
    }
}

/// What is left of a closed stream's operators: their counters.
struct Closed(Vec<Counters>);

impl Operator for Closed {
    fn next_batch(&mut self, _: &mut Ctx<'_>) -> Result<Option<Batch>> {
        Ok(None)
    }

    fn rewind(&mut self, _: &[cell::Cell]) {}

    fn close(&mut self) {}

    fn counters(&self, out: &mut Vec<Counters>) {
        out.extend_from_slice(&self.0);
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.close();
    }
}
