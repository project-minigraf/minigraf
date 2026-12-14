use super::{
    EntityId, Fact, PendingResume, PendingStore, PendingView, Value, encode_value, pending_fact,
};
use crate::storage::Scan;
use crate::storage::index::{AevtKey, EavtKey};
use anyhow::Result;
use std::collections::HashMap;
use std::ops::Bound::{Included, Unbounded};

#[derive(Default)]
pub(super) struct Current {
    runs: HashMap<String, HashMap<EntityId, Run>>,
    collisions: HashMap<Vec<u8>, usize>,
    pub(super) has_history: bool,
}

// Pending net-assert groups NaN with one subnormal (#688). Checkpointed keys
// distinguish them, including inside sets, so shadowing needs their first positions separately.
fn collision(value: &Value) -> Option<bool> {
    const SUBNORMAL: f64 = f64::from_bits(0x8007_ffff_ffff_ffff);
    match value {
        Value::Float(f) if f.is_nan() || *f == SUBNORMAL => Some(f.is_nan()),
        Value::Set(s) if s.contains(&Value::Float(f64::NAN)) => Some(true),
        Value::Set(s) if s.contains(&Value::Float(SUBNORMAL)) => Some(false),
        _ => None,
    }
}

fn collision_key(e: &EntityId, a: &str, mut value: Vec<u8>, nan: bool) -> Vec<u8> {
    value.extend_from_slice(a.as_bytes());
    value.extend_from_slice(&a.len().to_ne_bytes());
    value.extend_from_slice(e.as_bytes());
    value.push(u8::from(nan));
    value
}

enum Run {
    One {
        value: Box<[u8]>,
        pos: usize,
        tx: u64,
        live: bool,
    },
    Many(Box<Many>),
}

#[derive(Default)]
struct Many {
    by_value: HashMap<Box<[u8]>, Decision>,
    // Each live position links to the previous window of the same triple and transaction.
    live: HashMap<usize, Option<usize>>,
}

struct Decision {
    // A snapshot prefix hides a checkpointed triple iff it includes its first pending write.
    first: usize,
    tx: u64,
    head: Option<usize>,
}

impl Many {
    fn update(&mut self, value: Box<[u8]>, pos: usize, tx: u64, asserted: bool) {
        let d = self.by_value.entry(value).or_insert_with(|| Decision {
            first: pos,
            tx: 0,
            head: None,
        });
        if tx < d.tx || (tx == d.tx && d.head.is_none()) {
            return;
        }
        if tx > d.tx || !asserted {
            while let Some(old) = d.head {
                d.head = self.live.remove(&old).flatten();
            }
            // Iteration visits empty buckets too. Bound them after mass retractions.
            if self.live.capacity() > 4 * self.live.len().max(8) {
                self.live.shrink_to_fit();
            }
            d.tx = tx;
        }
        if asserted {
            self.live.insert(pos, d.head.replace(pos));
        }
    }
}

impl Current {
    pub(super) fn insert(&mut self, f: &Fact, pos: usize) {
        use std::collections::hash_map::Entry;
        self.has_history |= !f.asserted || f.tx_count == 0;
        let value = encode_value(&f.value).into_boxed_slice();
        if let Some(nan) = collision(&f.value) {
            self.collisions
                .entry(collision_key(&f.entity, &f.attribute, value.to_vec(), nan))
                .or_insert(pos);
        }
        let runs = match self.runs.get_mut(&f.attribute) {
            Some(runs) => runs,
            None => self.runs.entry(f.attribute.clone()).or_default(),
        };
        match runs.entry(f.entity) {
            Entry::Vacant(v) => {
                v.insert(Run::One {
                    value,
                    pos,
                    tx: f.tx_count,
                    live: f.asserted && f.tx_count != 0,
                });
            }
            Entry::Occupied(mut o) => {
                let run = o.get_mut();
                if let Run::One {
                    value: previous,
                    pos,
                    tx,
                    live,
                } = run
                {
                    if !f.asserted && *previous == value {
                        // Keep the first position for snapshots predating this retraction.
                        if f.tx_count >= *tx {
                            *tx = f.tx_count;
                            *live = false;
                        }
                        return;
                    }
                    let mut many = Box::<Many>::default();
                    many.update(std::mem::take(previous), *pos, *tx, *live);
                    *run = Run::Many(many);
                }
                if let Run::Many(m) = run {
                    let before = m.by_value.len();
                    m.update(value, pos, f.tx_count, f.asserted);
                    self.has_history |= m.by_value.len() == before;
                }
            }
        }
    }

    fn run(&self, e: &EntityId, a: &str) -> Option<&Run> {
        self.runs.get(a)?.get(e)
    }

    fn first(&self, e: &EntityId, a: &str, value: &[u8]) -> Option<usize> {
        match self.run(e, a) {
            Some(Run::One { value: k, pos, .. }) if k.as_ref() == value => Some(*pos),
            Some(Run::Many(m)) => m.by_value.get(value).map(|d| d.first),
            _ => None,
        }
    }

    fn shadows(&self, e: &EntityId, a: &str, value: &Value, len: usize) -> bool {
        let bytes = encode_value(value);
        let first = match collision(value) {
            Some(nan) => self
                .collisions
                .get(&collision_key(e, a, bytes, nan))
                .copied(),
            None => self.first(e, a, &bytes),
        };
        first.is_some_and(|pos| {
            crate::incoming::enumerated();
            pos < len
        })
    }
}

impl PendingStore {
    fn next_attribute(&self, from: &EavtKey) -> Option<&str> {
        let (key, _) = self
            .indexes
            .eavt
            .range((Included(from), Unbounded))
            .next()?;
        crate::incoming::enumerated();
        (key.entity == from.entity).then_some(&key.attribute)
    }

    fn next_entity(&self, from: &AevtKey) -> Option<EntityId> {
        let (key, _) = self
            .indexes
            .aevt
            .range((Included(from), Unbounded))
            .next()?;
        crate::incoming::enumerated();
        (key.attribute == from.attribute).then_some(key.entity)
    }

    fn append_live(
        &self,
        e: &EntityId,
        a: &str,
        staged: Option<&PendingStore>,
        out: &mut Vec<Fact>,
    ) -> Result<()> {
        let mut append = |&pos: &usize| {
            let f = pending_fact(self, pos)?;
            if !staged.is_some_and(|s| {
                s.current
                    .first(e, a, &encode_value(&f.value))
                    .inspect(|_| crate::incoming::enumerated())
                    .is_some()
            }) {
                out.push(f);
            }
            Ok(())
        };
        match self.current.run(e, a) {
            Some(Run::One {
                pos, live: true, ..
            }) => append(pos),
            Some(Run::Many(m)) => m.live.keys().try_for_each(&mut append),
            _ => Ok(()),
        }
    }
}

fn after_attribute(from: &mut EavtKey, a: &str) {
    from.attribute.clear();
    from.attribute.push_str(a);
    // The smallest string after a, even if another attribute starts with a.
    from.attribute.push('\0');
}

impl PendingView<'_> {
    fn append_run(&self, e: &EntityId, a: &str, out: &mut Vec<Fact>) -> Result<()> {
        let start = out.len();
        let staged = self.staged.as_ref().map(|(s, _)| &**s);
        self.p.append_live(e, a, staged, out)?;
        if let Some(s) = staged {
            s.append_live(e, a, None, out)?;
        }
        if let Some(run) = out.get_mut(start..) {
            run.sort_by_cached_key(EavtKey::from_fact);
        }
        Ok(())
    }

    pub(super) fn current_live(
        &self,
        scan: Scan<'_>,
        resume: &mut Option<PendingResume>,
        max: usize,
        out: &mut Vec<Fact>,
    ) -> Result<Option<bool>> {
        if self.len != self.p.facts.len()
            || self
                .staged
                .as_ref()
                .is_some_and(|(s, len)| *len != s.facts.len())
        {
            return Ok(None);
        }
        let start = out.len();
        match scan {
            Scan::All => return Ok(None),
            Scan::EntityAttribute(e, a) => self.append_run(e, a, out)?,
            Scan::Entity(e) => {
                let mut from = match resume.take() {
                    Some(PendingResume::Eavt(k)) => k,
                    _ => EavtKey::entity_start(*e),
                };
                loop {
                    let pending = self.p.next_attribute(&from);
                    let staged = self
                        .staged
                        .as_ref()
                        .and_then(|(s, _)| s.next_attribute(&from));
                    let Some(a) = pending.into_iter().chain(staged).min() else {
                        break;
                    };
                    self.append_run(e, a, out)?;
                    after_attribute(&mut from, a);
                    if out.len() - start >= max {
                        *resume = Some(PendingResume::Eavt(from));
                        return Ok(Some(true));
                    }
                }
            }
            Scan::Attribute(a) => {
                let mut from = match resume.take() {
                    Some(PendingResume::Aevt(k)) => k,
                    _ => AevtKey::attribute_start(a),
                };
                loop {
                    let pending = self.p.next_entity(&from);
                    let staged = self.staged.as_ref().and_then(|(s, _)| s.next_entity(&from));
                    let Some(e) = pending.into_iter().chain(staged).min() else {
                        break;
                    };
                    self.append_run(&e, a, out)?;
                    let Some(next) = e.as_u128().checked_add(1) else {
                        break;
                    };
                    from.entity = EntityId::from_u128(next);
                    if out.len() - start >= max {
                        *resume = Some(PendingResume::Aevt(from));
                        return Ok(Some(true));
                    }
                }
            }
        }
        Ok(Some(false))
    }
}

impl super::Snapshot {
    pub(crate) fn current_shadow(
        &self,
        scan: Scan<'_>,
        triples: &mut Vec<Fact>,
        probes: &mut Vec<(EntityId, String, Option<usize>)>,
    ) -> Result<()> {
        let p = self.read_pending()?;
        let view = self.view(&p)?;
        let staged = view.staged.as_ref().map(|(s, len)| (&**s, *len));
        for (store, len) in std::iter::once((view.p, view.len)).chain(staged) {
            let mut visit = |e: &EntityId, a: &str, run: &Run| -> Result<()> {
                crate::query::engine::path_event("current_shadow_key");
                if let Run::One { pos, .. } = run {
                    if *pos >= len {
                        return Ok(());
                    }
                    let f = pending_fact(store, *pos)?;
                    if collision(&f.value).is_none() {
                        triples.push(f);
                        return Ok(());
                    }
                }
                probes.push((*e, a.to_owned(), Some(0)));
                Ok(())
            };
            match scan {
                Scan::Attribute(a) => {
                    if let Some(runs) = store.current.runs.get(a) {
                        for (e, run) in runs {
                            visit(e, a, run)?;
                        }
                    }
                }
                Scan::Entity(e) => {
                    let mut from = EavtKey::entity_start(*e);
                    while let Some(a) = store.next_attribute(&from) {
                        if let Some(run) = store.current.run(e, a) {
                            visit(e, a, run)?;
                        }
                        after_attribute(&mut from, a);
                    }
                }
                Scan::EntityAttribute(e, a) => {
                    if let Some(run) = store.current.run(e, a) {
                        visit(e, a, run)?;
                    }
                }
                Scan::All => unreachable!(),
            }
        }
        Ok(())
    }

    /// Check both lengths before visiting either map. A large staged run
    /// must not cause repeated walks of a smaller pending run or vice versa.
    pub(crate) fn shadow_values(
        &self,
        e: &EntityId,
        a: &str,
        rows: &mut Option<usize>,
        count: usize,
        out: &mut Vec<Fact>,
    ) -> Result<bool> {
        let Some(seen) = rows else { return Ok(false) };
        *seen += count;
        // An exact probe hashes the attribute, entity and value in each store.
        let lookups = 3 * *seen;
        let p = self.read_pending()?;
        let view = self.view(&p)?;
        let staged = view.staged.as_ref().map(|(s, len)| (&**s, *len));
        let stores = std::iter::once((view.p, view.len)).chain(staged);
        for (store, _) in stores.clone() {
            if let Some(Run::Many(m)) = store.current.run(e, a)
                && m.by_value.len() > m.live.len() + lookups
            {
                return Ok(false);
            }
        }
        for (store, len) in stores {
            let mut add = |pos| -> Result<()> {
                if pos < len {
                    crate::query::engine::path_event("current_shadow_value");
                    out.push(pending_fact(store, pos)?);
                }
                Ok(())
            };
            match store.current.run(e, a) {
                Some(Run::One { pos, .. }) => add(*pos)?,
                Some(Run::Many(m)) => {
                    for d in m.by_value.values() {
                        add(d.first)?;
                    }
                }
                None => {}
            }
        }
        if out.iter().any(|f| collision(&f.value).is_some()) {
            *rows = None;
            return Ok(false);
        }
        Ok(true)
    }

    pub(crate) fn pending_decides(&self, e: &EntityId, a: &str, value: &Value) -> Result<bool> {
        let p = self.read_pending()?;
        let view = self.view(&p)?;
        Ok(p.current.shadows(e, a, value, view.len)
            || view
                .staged
                .as_ref()
                .is_some_and(|(s, len)| s.current.shadows(e, a, value, *len)))
    }
}
