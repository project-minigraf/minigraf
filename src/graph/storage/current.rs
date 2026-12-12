use super::{
    EntityId, Fact, PendingResume, PendingStore, PendingView, Value, encode_value, pending_fact,
};
use crate::storage::Scan;
use crate::storage::index::{AevtKey, EavtKey};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Default)]
pub(super) struct Current {
    runs: HashMap<String, BTreeMap<EntityId, Run>>,
    collisions: HashMap<(EntityId, String, Vec<u8>, bool), usize>,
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
    live: BTreeSet<usize>,
}

struct Decision {
    // A snapshot prefix hides a checkpointed triple iff it includes its first pending write.
    first: usize,
    tx: u64,
    windows: Vec<usize>,
}

impl Many {
    fn update(&mut self, value: Box<[u8]>, pos: usize, tx: u64, asserted: bool) {
        let d = self.by_value.entry(value).or_insert_with(|| Decision {
            first: pos,
            tx: 0,
            windows: Vec::new(),
        });
        if tx < d.tx || (tx == d.tx && d.windows.is_empty()) {
            return;
        }
        if tx > d.tx || !asserted {
            for old in d.windows.drain(..) {
                self.live.remove(&old);
            }
            d.tx = tx;
        }
        if asserted {
            d.windows.push(pos);
            self.live.insert(pos);
        }
    }
}

impl Current {
    pub(super) fn insert(&mut self, f: &Fact, pos: usize) {
        use std::collections::btree_map::Entry;
        let value = encode_value(&f.value).into_boxed_slice();
        if let Some(nan) = collision(&f.value) {
            self.collisions
                .entry((f.entity, f.attribute.clone(), value.to_vec(), nan))
                .or_insert(pos);
        }
        let runs = self.runs.entry(f.attribute.clone()).or_default();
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
                    value,
                    pos,
                    tx,
                    live,
                } = run
                {
                    let mut many = Box::<Many>::default();
                    many.update(std::mem::take(value), *pos, *tx, *live);
                    *run = Run::Many(many);
                }
                if let Run::Many(m) = run {
                    m.update(value, pos, f.tx_count, f.asserted);
                }
            }
        }
    }

    fn entities(&self, a: &str, from: EntityId) -> impl Iterator<Item = EntityId> {
        self.runs
            .get(a)
            .into_iter()
            .flat_map(move |m| m.range(from..).map(|(e, _)| *e))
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
                .get(&(*e, a.to_owned(), bytes, nan))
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
    fn next_attribute(&self, e: EntityId, from: &str) -> Option<&str> {
        let start = EavtKey::entity_attribute_start(e, from);
        let (key, _) = self.indexes.eavt.range(start..).next()?;
        crate::incoming::enumerated();
        (key.entity == e).then_some(&key.attribute)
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
            Some(Run::Many(m)) => m.live.iter().try_for_each(&mut append),
            _ => Ok(()),
        }
    }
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
                    Some(PendingResume::Eavt(k)) => k.attribute,
                    _ => String::new(),
                };
                loop {
                    let pending = self.p.next_attribute(*e, &from);
                    let staged = self
                        .staged
                        .as_ref()
                        .and_then(|(s, _)| s.next_attribute(*e, &from));
                    let Some(a) = pending.into_iter().chain(staged).min() else {
                        break;
                    };
                    self.append_run(e, a, out)?;
                    from.clear();
                    from.push_str(a);
                    // The smallest string after a, even if another attribute starts with a.
                    from.push('\0');
                    if out.len() - start >= max {
                        *resume = Some(PendingResume::Eavt(EavtKey::entity_attribute_start(
                            *e, &from,
                        )));
                        return Ok(Some(true));
                    }
                }
            }
            Scan::Attribute(a) => {
                let from = match resume.take() {
                    Some(PendingResume::Aevt(k)) => k.entity,
                    _ => EntityId::nil(),
                };
                let mut pending = self.p.current.entities(a, from).peekable();
                let mut staged = self
                    .staged
                    .iter()
                    .flat_map(|(s, _)| s.current.entities(a, from))
                    .peekable();
                while let Some(e) = pending
                    .peek()
                    .into_iter()
                    .chain(staged.peek())
                    .min()
                    .copied()
                {
                    pending.next_if_eq(&e);
                    staged.next_if_eq(&e);
                    self.append_run(&e, a, out)?;
                    if out.len() - start >= max
                        && let Some(next) = e.as_u128().checked_add(1)
                    {
                        let mut key = AevtKey::attribute_start(a);
                        key.entity = EntityId::from_u128(next);
                        *resume = Some(PendingResume::Aevt(key));
                        return Ok(Some(true));
                    }
                }
            }
        }
        Ok(Some(false))
    }
}

impl super::Snapshot {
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
