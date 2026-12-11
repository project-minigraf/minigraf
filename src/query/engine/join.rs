//! `IndexNestedLoopJoin` and `HashJoin` (#473 spec §6.2): the rows so far
//! (the outer side) joined with one more pattern (the inner side).
//!
//! The inner pattern is a [`Scan`] over slots of its own. Two cells join
//! when their [`JoinKey`]s are equal (spec §5.4): floats by IEEE `==`, a
//! keyword with a ref to the entity it names. A joined row keeps the outer
//! cell of each shared variable, except where the plan says the pattern
//! gives its value (`JoinSpec::replace`).

use super::batch::Batch;
use super::cell::{Cell, JoinKey, join_eq};
use super::meter::{HASH_ENTRY_OVERHEAD, Held, Meter, growth, keys_bytes, row_bytes};
use super::plan::{JoinKind, JoinSpec, Key};
use super::scan::Scan;
use super::{BATCH_ROWS, Counters, Ctx, Operator};
use anyhow::Result;
use std::collections::HashMap;
use std::mem::size_of;
use std::sync::Arc;

type Row = Vec<Cell>;

/// A small bound on retained entity probes. A high-degree entity still uses
/// the streaming path; the cache is most useful for repeated narrow probes.
const CACHED_PROBES: usize = 64;
const CACHED_ROWS_PER_PROBE: usize = 128;

pub(crate) struct Join {
    outer: Box<dyn Operator>,
    inner: Scan,
    kind: JoinKind,
    keys: Vec<Key>,
    new: Vec<usize>,
    replace: Vec<(usize, usize)>,
    outer_width: usize,
    state: State,
    /// The build side's table (#549 spec §3.2).
    held: Held,
    /// A value probe that could not find a row's matches (#721): the rows
    /// of the outer batch from that row on, joined by a hash join instead.
    fallback: Option<Vec<Row>>,
    /// `rows_in` counts the outer rows received.
    counters: Counters,
}

enum State {
    Start,
    Probe(Probe),
    Hash(Hash),
    Done,
}

/// `IndexNestedLoopJoin`: the rows of the current outer batch, the one
/// probed, whether its inner scan is open, and the inner rows read but not
/// yet joined.
#[derive(Default)]
struct Probe {
    rows: Vec<Row>,
    at: usize,
    probing: bool,
    matches: Vec<Row>,
    next: usize,
    cached: Option<usize>,
    /// At most 64 entries, so lookup and LRU eviction stay bounded.
    cache: Vec<CachedProbe>,
    tick: u64,
}

struct CachedProbe {
    entity: u64,
    rows: Vec<Row>,
    used: u64,
    bytes: usize,
}

/// `HashJoin`: the table of the build side, the rows of the streamed side's
/// current batch, the one matched, and the next row of its bucket.
struct Hash {
    table: Table,
    rows: Vec<Row>,
    at: usize,
    bucket: Option<usize>,
    next: usize,
}

/// The build side of a `HashJoin`: its rows grouped by key.
#[derive(Default)]
struct Table {
    by_key: HashMap<Vec<JoinKey>, usize>,
    buckets: Vec<Vec<Row>>,
}

/// Which side a row comes from.
#[derive(Clone, Copy)]
enum Side {
    Outer,
    Inner,
}

impl Join {
    pub(crate) fn new(outer: Box<dyn Operator>, spec: JoinSpec, meter: &Arc<Meter>) -> Self {
        let op = match spec.kind {
            JoinKind::Probe(_) | JoinKind::ProbeValue { .. } => "IndexNestedLoopJoin",
            JoinKind::Hash { .. } => "HashJoin",
        };
        Join {
            outer,
            inner: Scan::new(spec.inner),
            kind: spec.kind,
            keys: spec.keys,
            new: spec.new,
            replace: spec.replace,
            outer_width: spec.outer_width,
            state: State::Start,
            held: Held::new(meter, op),
            fallback: None,
            counters: Counters::new(op),
        }
    }

    /// The key of `row`, from `side`, or `None` when a cell equals nothing.
    fn key(&self, row: &[Cell], side: Side, ctx: &mut Ctx<'_>) -> Result<Option<Vec<JoinKey>>> {
        let mut key = Vec::with_capacity(self.keys.len());
        for k in &self.keys {
            let slot = match side {
                Side::Outer => k.outer,
                Side::Inner => k.inner,
            };
            let Some(cell) = row.get(slot) else {
                return Ok(None);
            };
            match JoinKey::of(cell, k.normalise, ctx)? {
                Some(j) => key.push(j),
                None => return Ok(None),
            }
        }
        Ok(Some(key))
    }

    /// Append the join of `outer` and `inner` to `out`.
    fn emit(&self, outer: &[Cell], inner: &[Cell], out: &mut Batch) {
        let cells = outer
            .iter()
            .take(self.outer_width)
            .enumerate()
            .map(|(slot, cell)| {
                self.replace
                    .iter()
                    .find(|(_, o)| *o == slot)
                    .and_then(|(i, _)| inner.get(*i))
                    .unwrap_or(cell)
            })
            .chain(self.new.iter().filter_map(|i| inner.get(*i)));
        for (col, cell) in out.cols.iter_mut().zip(cells) {
            col.push(cell.clone());
        }
        out.len += 1;
    }

    /// The next rows of `side`, or `None` once it has ended.
    fn pull(&mut self, side: Side, ctx: &mut Ctx<'_>) -> Result<Option<Vec<Row>>> {
        let batch = match side {
            Side::Outer => self.outer.next_batch(ctx)?,
            Side::Inner => self.inner.next_batch(ctx)?,
        };
        batch
            .map(|b| {
                if let Side::Outer = side {
                    self.counters.rows_in += b.len as u64;
                }
                rows(&b, ctx)
            })
            .transpose()
    }

    /// Read `first`, then all of `side`, into a table.
    fn build(&mut self, side: Side, first: Vec<Row>, ctx: &mut Ctx<'_>) -> Result<Table> {
        let mut table = Table::default();
        let mut first = Some(first);
        while let Some(rows) = match first.take() {
            Some(rows) => Some(rows),
            None => self.pull(side, ctx)?,
        } {
            for row in rows {
                ctx.examine("examined_hash_build")?;
                let Some(key) = self.key(&row, side, ctx)? else {
                    continue;
                };
                let found = table.by_key.get(&key).copied();
                // A new key's bucket: the key, its index, the bucket's
                // header; then the row's cells.
                let bucket_bytes = keys_bytes(&key)
                    + size_of::<usize>()
                    + size_of::<Vec<Row>>()
                    + HASH_ENTRY_OVERHEAD;
                let n = row_bytes(&row) + if found.is_none() { bucket_bytes } else { 0 };
                self.held.charge(n)?;
                let b = match found {
                    Some(b) => b,
                    None => {
                        let refused = growth(table.by_key.capacity(), bucket_bytes);
                        let reserved = table
                            .by_key
                            .try_reserve(1)
                            .and_then(|()| table.buckets.try_reserve(1));
                        self.held.reserve(reserved, n, refused)?;
                        let next = table.buckets.len();
                        table.by_key.insert(key, next);
                        table.buckets.push(Vec::new());
                        next
                    }
                };
                if let Some(bucket) = table.buckets.get_mut(b) {
                    let refused = growth(bucket.capacity(), size_of::<Row>());
                    self.held.reserve(bucket.try_reserve(1), n, refused)?;
                    bucket.push(row);
                }
            }
        }
        Ok(table)
    }

    /// The entity of an outer row to probe: its UUID and DICT id, or `None`
    /// when the cell is no entity (a scalar never equals one).
    fn probe_of(
        &self,
        row: &[Cell],
        k: usize,
        ctx: &mut Ctx<'_>,
    ) -> Result<Option<(u64, crate::graph::types::EntityId, Option<u64>)>> {
        let Some(key) = self.keys.get(k) else {
            return Ok(None);
        };
        let Some(cell) = row.get(key.outer) else {
            return Ok(None);
        };
        let Some(JoinKey::Eid(e)) = JoinKey::of(cell, true, ctx)? else {
            return Ok(None);
        };
        let uuid = ctx.ids.uuid(ctx.keys, e)?;
        Ok(Some((e, uuid, ctx.ids.dict_eid(e))))
    }

    /// Start an entity probe, retaining its rows only when the scan is small.
    /// Cached rows belong to this join instance, whose snapshot and derived
    /// relation are fixed until it is rewound.
    #[inline(never)]
    fn start_entity_probe(
        &mut self,
        p: &mut Probe,
        entity: u64,
        uuid: crate::graph::types::EntityId,
        eid: Option<u64>,
        ctx: &mut Ctx<'_>,
    ) -> Result<()> {
        p.next = 0;
        p.matches.clear();
        if ctx.derived.is_some() {
            p.tick = p.tick.wrapping_add(1);
            if let Some((at, entry)) = p
                .cache
                .iter_mut()
                .enumerate()
                .find(|(_, entry)| entry.entity == entity)
            {
                super::work_event(ctx.snapshot.work.as_deref(), "cached_probe_hit");
                entry.used = p.tick;
                p.cached = Some(at);
                p.probing = false;
                return Ok(());
            }
        }

        self.inner.probe(uuid, eid);
        p.probing = true;
        // Reuse is for rule queries. Ordinary joins keep their original
        // streaming probe path, including many-distinct-entity joins.
        if ctx.derived.is_none() {
            return Ok(());
        }
        while p.matches.len() <= CACHED_ROWS_PER_PROBE {
            match self.inner.next_batch(ctx)? {
                Some(batch) => {
                    p.matches.extend(rows(&batch, ctx)?);
                    if p.matches.len() > CACHED_ROWS_PER_PROBE {
                        return Ok(());
                    }
                }
                None => break,
            }
        }

        // Vec's geometric growth uses at most four slots per live entry,
        // including its four-slot minimum allocation.
        let bytes = 4 * size_of::<CachedProbe>()
            + p.matches.iter().map(|row| row_bytes(row)).sum::<usize>()
            + (p.matches.capacity() - p.matches.len()) * size_of::<Row>();
        // A cache is optional: a tight query memory limit still takes the
        // streaming path. Scan is fused after Done, so it advances the outer
        // row once the already-read matches drain.
        if self.held.charge(bytes).is_err() {
            return Ok(());
        }
        if p.cache.len() == CACHED_PROBES
            && let Some((oldest, _)) = p
                .cache
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.used)
        {
            let entry = p.cache.swap_remove(oldest);
            self.held.uncharge(entry.bytes);
        }
        p.cache.push(CachedProbe {
            entity,
            rows: std::mem::take(&mut p.matches),
            used: p.tick,
            bytes,
        });
        p.cached = Some(p.cache.len() - 1);
        p.probing = false;
        Ok(())
    }

    /// Whether `outer` and `inner` agree on every key but the probed one,
    /// `None` for every key.
    fn agree(
        &self,
        outer: &[Cell],
        inner: &[Cell],
        probed: Option<usize>,
        ctx: &mut Ctx<'_>,
    ) -> Result<bool> {
        for (n, k) in self.keys.iter().enumerate() {
            if Some(n) == probed {
                continue;
            }
            let (Some(o), Some(i)) = (outer.get(k.outer), inner.get(k.inner)) else {
                return Ok(false);
            };
            if !join_eq(o, i, k.normalise, ctx)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Join outer rows into `out` until it is full; `false` once the outer
    /// side has ended. The probe is by entity, or by value (#721), whose
    /// ranges may hold values the key does not equal, so its key is checked.
    fn next_probe(
        &mut self,
        p: &mut Probe,
        probed: usize,
        by_value: bool,
        out: &mut Batch,
        ctx: &mut Ctx<'_>,
    ) -> Result<bool> {
        let skip = (!by_value).then_some(probed);
        let ref_only = matches!(self.kind, JoinKind::ProbeValue { ref_only: true, .. });
        while out.len < BATCH_ROWS {
            if let Some(o) = p.rows.get(p.at) {
                let matched = p
                    .cached
                    .and_then(|at| p.cache.get(at))
                    .and_then(|entry| entry.rows.get(p.next))
                    .or_else(|| p.matches.get(p.next));
                if let Some(m) = matched {
                    ctx.examine("examined_probe")?;
                    p.next += 1;
                    if self.agree(o, m, skip, ctx)? {
                        self.emit(o, m, out);
                    } else {
                        super::work_event(ctx.snapshot.work.as_deref(), "rejected_probe");
                    }
                } else if p.cached.take().is_some() {
                    p.at += 1;
                } else if p.probing {
                    match self.inner.next_batch(ctx)? {
                        Some(b) => p.matches = rows(&b, ctx)?,
                        None => {
                            p.matches.clear();
                            p.probing = false;
                            p.at += 1;
                        }
                    }
                    p.next = 0;
                } else if by_value {
                    match self.keys.get(probed).and_then(|k| o.get(k.outer)) {
                        Some(cell) => {
                            if !self.inner.probe_value(cell, ref_only, ctx)? {
                                self.fallback = Some(p.rows.split_off(p.at));
                                return Ok(true);
                            }
                            p.probing = true;
                        }
                        None => p.at += 1,
                    }
                } else {
                    match self.probe_of(o, probed, ctx)? {
                        Some((entity, uuid, eid)) => {
                            self.start_entity_probe(p, entity, uuid, eid, ctx)?
                        }
                        None => p.at += 1,
                    }
                }
                continue;
            }
            match self.pull(Side::Outer, ctx)? {
                Some(r) => {
                    p.rows = r;
                    p.at = 0;
                }
                None => return Ok(false),
            }
        }
        Ok(true)
    }

    /// Join streamed rows into `out` until it is full; `false` once the
    /// streamed side has ended.
    fn next_hash(
        &mut self,
        h: &mut Hash,
        build_inner: bool,
        out: &mut Batch,
        ctx: &mut Ctx<'_>,
    ) -> Result<bool> {
        let streamed = if build_inner {
            Side::Outer
        } else {
            Side::Inner
        };
        while out.len < BATCH_ROWS {
            if let Some(s) = h.rows.get(h.at) {
                let matched = h
                    .bucket
                    .and_then(|b| h.table.buckets.get(b))
                    .and_then(|r| r.get(h.next));
                if let Some(m) = matched {
                    ctx.examine("examined_hash_pair")?;
                    h.next += 1;
                    if build_inner {
                        self.emit(s, m, out);
                    } else {
                        self.emit(m, s, out);
                    }
                } else if h.bucket.is_some() {
                    h.bucket = None;
                    h.at += 1;
                } else {
                    ctx.examine("examined_hash_lookup")?;
                    let key = self.key(s, streamed, ctx)?;
                    match key.and_then(|k| h.table.by_key.get(&k).copied()) {
                        Some(b) => {
                            h.bucket = Some(b);
                            h.next = 0;
                        }
                        None => h.at += 1,
                    }
                }
                continue;
            }
            match self.pull(streamed, ctx)? {
                Some(r) => {
                    h.rows = r;
                    h.at = 0;
                }
                None => return Ok(false),
            }
        }
        Ok(true)
    }
}

impl Operator for Join {
    fn next_batch(&mut self, ctx: &mut Ctx<'_>) -> Result<Option<Batch>> {
        let mut out = Batch::new(self.outer_width + self.new.len());
        if let State::Start = self.state {
            self.state = match self.kind {
                JoinKind::Probe(_) | JoinKind::ProbeValue { .. } => State::Probe(Probe::default()),
                JoinKind::Hash { build_inner } => {
                    let built = if build_inner {
                        Side::Inner
                    } else {
                        Side::Outer
                    };
                    let table = self.build(built, Vec::new(), ctx)?;
                    if table.buckets.is_empty() {
                        State::Done
                    } else {
                        State::Hash(Hash {
                            table,
                            rows: Vec::new(),
                            at: 0,
                            bucket: None,
                            next: 0,
                        })
                    }
                }
            };
        }
        // Taken out while it runs; an error leaves the join done.
        let more = match (std::mem::replace(&mut self.state, State::Done), self.kind) {
            (State::Probe(mut p), JoinKind::Probe(k) | JoinKind::ProbeValue { key: k, .. }) => {
                let by_value = matches!(self.kind, JoinKind::ProbeValue { .. });
                let more = self.next_probe(&mut p, k, by_value, &mut out, ctx)?;
                self.state = State::Probe(p);
                match self.fallback.take() {
                    // For this row and the rest, the hash join the planner
                    // chose before #721, built on the side it named. It
                    // stays one for this operator.
                    Some(rows) => {
                        let build_inner = match self.kind {
                            JoinKind::ProbeValue { build_inner, .. } => build_inner,
                            _ => true,
                        };
                        self.inner.rewind(&[]);
                        let (table, rows) = if build_inner {
                            (self.build(Side::Inner, Vec::new(), ctx)?, rows)
                        } else {
                            (self.build(Side::Outer, rows, ctx)?, Vec::new())
                        };
                        self.kind = JoinKind::Hash { build_inner };
                        let mut h = Hash {
                            table,
                            rows,
                            at: 0,
                            bucket: None,
                            next: 0,
                        };
                        let more = self.next_hash(&mut h, build_inner, &mut out, ctx)?;
                        self.state = State::Hash(h);
                        more
                    }
                    None => more,
                }
            }
            (State::Hash(mut h), JoinKind::Hash { build_inner }) => {
                let more = self.next_hash(&mut h, build_inner, &mut out, ctx)?;
                self.state = State::Hash(h);
                more
            }
            _ => false,
        };
        if !more {
            self.close();
        }
        if out.len == 0 {
            return Ok(None);
        }
        self.counters.out(&out);
        Ok(Some(out))
    }

    fn rewind(&mut self, seed: &[Cell]) {
        self.state = State::Start;
        self.held.release();
        self.outer.rewind(seed);
        self.inner.rewind(&[]);
    }

    fn close(&mut self) {
        self.state = State::Done;
        self.held.release();
        self.outer.close();
        self.inner.close();
    }

    fn counters(&self, out: &mut Vec<Counters>) {
        out.push(Counters {
            bytes_held: self.held.bytes() as u64,
            ..self.counters
        });
        self.inner.counters(out);
        self.outer.counters(out);
    }
}

/// The rows of `batch`.
fn rows(batch: &Batch, ctx: &Ctx<'_>) -> Result<Vec<Row>> {
    let row = |i| {
        batch
            .cols
            .iter()
            .filter_map(|c| c.get(i).cloned())
            .collect()
    };
    if ctx.snapshot.work.is_none() {
        Ok((0..batch.len).map(row).collect())
    } else {
        (0..batch.len)
            .map(|i| {
                ctx.examine("examined_join_input")?;
                Ok(row(i))
            })
            .collect()
    }
}
