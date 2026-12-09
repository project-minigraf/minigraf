//! Position indexes over shared staged facts, merged geometrically at acceptance.

use crate::error::{ErrorCode, err_coded};
use crate::graph::types::{EntityId, Fact};
use crate::storage::index::{AevtKey, EavtKey, encode_value};
use anyhow::Result;
use std::cmp::Ordering;
use std::ops::Bound;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct StagedStore {
    pub(super) facts: Arc<Vec<Fact>>,
    indexes: Arc<StagedIndexes>,
}

#[derive(Clone, Default)]
pub(crate) struct StagedIndexes {
    // Read positions omit same-statement duplicates without changing the write buffer.
    positions: Vec<usize>,
    segments: Vec<Segment>,
}

#[derive(Clone)]
struct Segment {
    eavt: Vec<usize>,
    aevt: Vec<usize>,
}

fn valid_from(f: &Fact) -> i64 {
    if f.asserted && f.valid_from == crate::db::VALID_FROM_USE_TX_TIME {
        f.tx_id.cast_signed()
    } else {
        f.valid_from
    }
}

fn suffix(a: &Fact, b: &Fact) -> Ordering {
    (valid_from(a), a.valid_to, a.tx_count)
        .cmp(&(valid_from(b), b.valid_to, b.tx_count))
        .then_with(|| encode_value(&a.value).cmp(&encode_value(&b.value)))
        .then_with(|| a.asserted.cmp(&b.asserted))
}

fn eavt(a: &Fact, b: &Fact) -> Ordering {
    a.entity
        .cmp(&b.entity)
        .then_with(|| a.attribute.cmp(&b.attribute))
        .then_with(|| suffix(a, b))
}

fn aevt(a: &Fact, b: &Fact) -> Ordering {
    a.attribute
        .cmp(&b.attribute)
        .then_with(|| a.entity.cmp(&b.entity))
        .then_with(|| suffix(a, b))
}

#[cfg(test)]
thread_local! {
    static MERGED_POSITIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn merge(
    old: &mut Vec<usize>,
    new: Vec<usize>,
    facts: &[Fact],
    positions: &[usize],
    cmp: impl Fn(&Fact, &Fact) -> Ordering,
) {
    #[cfg(test)]
    MERGED_POSITIONS.with(|n| n.set(n.get() + old.len() + new.len()));
    if old.is_empty() {
        *old = new;
        return;
    }
    let mut merged = Vec::with_capacity(old.len() + new.len());
    let mut a = old.iter().copied().peekable();
    let mut b = new.into_iter().peekable();
    while let (Some(&left), Some(&right)) = (a.peek(), b.peek()) {
        let fact = |pos| positions.get(pos).and_then(|&i| facts.get(i));
        let order = match (fact(left), fact(right)) {
            (Some(left), Some(right)) => cmp(left, right),
            _ => left.cmp(&right),
        };
        merged.extend(if order.is_le() { a.next() } else { b.next() });
    }
    merged.extend(a);
    merged.extend(b);
    *old = merged;
}

fn insert(
    index: &mut Vec<usize>,
    pos: usize,
    fact: &Fact,
    facts: &[Fact],
    positions: &[usize],
    cmp: impl Fn(&Fact, &Fact) -> Ordering,
) {
    let at = index.partition_point(|&p| {
        positions
            .get(p)
            .and_then(|&i| facts.get(i))
            .is_some_and(|f| cmp(f, fact).is_le())
    });
    #[cfg(test)]
    MERGED_POSITIONS.with(|n| n.set(n.get() + index.len() - at + 1));
    index.insert(at, pos);
}

impl StagedIndexes {
    pub(crate) fn stage(&mut self, facts: &[Fact], base: usize) {
        if facts.len() - base == 1 {
            self.stage_one(facts, base);
            return;
        }
        let mut batch: Vec<_> = facts
            .iter()
            .enumerate()
            .skip(base)
            .map(|(i, f)| (f.entity, f, i))
            .collect();
        batch.sort_unstable_by(|(ae, a, ai), (be, b, bi)| {
            ae.cmp(be).then_with(|| eavt(a, b)).then_with(|| ai.cmp(bi))
        });
        batch.dedup_by(|(ae, a, _), (be, b, _)| ae == be && eavt(a, b).is_eq());
        let first = self.positions.len();
        let offsets = if batch.len() == facts.len() - base {
            self.positions.extend(base..facts.len());
            None
        } else {
            let mut positions: Vec<_> = batch.iter().map(|&(_, _, pos)| pos).collect();
            positions.sort_unstable();
            let mut offsets = vec![0; facts.len() - base];
            for (i, &pos) in positions.iter().enumerate() {
                if let Some(slot) = offsets.get_mut(pos - base) {
                    *slot = first + i;
                }
            }
            self.positions.extend(positions);
            Some(offsets)
        };
        let index = |batch: &[(EntityId, &Fact, usize)]| {
            batch
                .iter()
                .map(|&(_, _, pos)| {
                    offsets
                        .as_ref()
                        .and_then(|offsets| offsets.get(pos - base))
                        .copied()
                        .unwrap_or(first + pos - base)
                })
                .collect()
        };
        let by_entity = index(&batch);
        batch.sort_by(|(_, a, _), (_, b, _)| a.attribute.cmp(&b.attribute));
        let by_attribute = index(&batch);
        self.add_segment(
            Segment {
                eavt: by_entity,
                aevt: by_attribute,
            },
            facts,
        );
    }

    fn stage_one(&mut self, facts: &[Fact], base: usize) {
        let pos = self.positions.len();
        self.positions.push(base);
        let Some(fact) = facts.get(base) else {
            return;
        };
        if let Some(tail) = self.segments.last_mut().filter(|s| s.eavt.len() < 32) {
            insert(&mut tail.eavt, pos, fact, facts, &self.positions, eavt);
            insert(&mut tail.aevt, pos, fact, facts, &self.positions, aevt);
            if tail.eavt.len() < 32 {
                return;
            }
            if let Some(tail) = self.segments.pop() {
                self.add_segment(tail, facts);
            }
        } else {
            self.segments.push(Segment {
                eavt: vec![pos],
                aevt: vec![pos],
            });
        }
    }

    fn add_segment(&mut self, mut segment: Segment, facts: &[Fact]) {
        while self
            .segments
            .last()
            .is_some_and(|s| s.eavt.len() <= segment.eavt.len())
        {
            if let Some(mut old) = self.segments.pop() {
                merge(&mut old.eavt, segment.eavt, facts, &self.positions, eavt);
                merge(&mut old.aevt, segment.aevt, facts, &self.positions, aevt);
                segment = old;
            }
        }
        self.segments.push(segment);
    }
}

impl StagedStore {
    pub(crate) fn new(facts: Arc<Vec<Fact>>, indexes: Arc<StagedIndexes>) -> Self {
        Self { facts, indexes }
    }

    pub(super) fn len(&self) -> usize {
        self.indexes.positions.len()
    }

    fn fact(&self, pos: usize) -> Option<&Fact> {
        self.indexes
            .positions
            .get(pos)
            .and_then(|&i| self.facts.get(i))
    }

    pub(super) fn read(&self, pos: usize) -> Result<Fact> {
        #[cfg(any(test, feature = "test-hooks"))]
        crate::incoming::enumerated_many(1);
        let mut fact = self
            .fact(pos)
            .ok_or_else(|| err_coded!(ErrorCode::Int045, pos))?
            .clone();
        fact.valid_from = valid_from(&fact);
        Ok(fact)
    }

    #[cfg(test)]
    pub(super) fn of(facts: Vec<Fact>) -> Self {
        let mut indexes = StagedIndexes::default();
        indexes.stage(&facts, 0);
        Self::new(Arc::new(facts), Arc::new(indexes))
    }

    pub(super) fn eavt<'a>(
        &'a self,
        from: Bound<&EavtKey>,
        scan: crate::storage::Scan<'a>,
        work: Option<&'a crate::query::work::Work>,
    ) -> impl Iterator<Item = Result<(EavtKey, usize)>> + use<'a> {
        self.ordered(
            from,
            scan,
            work,
            |s| &s.eavt,
            |f| {
                let mut key = EavtKey::from_fact(f);
                key.valid_from = valid_from(f);
                key
            },
            eavt,
        )
    }

    pub(super) fn aevt<'a>(
        &'a self,
        from: Bound<&AevtKey>,
        scan: crate::storage::Scan<'a>,
        work: Option<&'a crate::query::work::Work>,
    ) -> impl Iterator<Item = Result<(AevtKey, usize)>> + use<'a> {
        self.ordered(
            from,
            scan,
            work,
            |s| &s.aevt,
            |f| {
                let mut key = AevtKey::from_fact(f);
                key.valid_from = valid_from(f);
                key
            },
            aevt,
        )
    }

    fn ordered<'a, K: Ord + 'a>(
        &'a self,
        from: Bound<&K>,
        scan: crate::storage::Scan<'a>,
        work: Option<&'a crate::query::work::Work>,
        index: fn(&Segment) -> &[usize],
        key: fn(&Fact) -> K,
        cmp: fn(&Fact, &Fact) -> Ordering,
    ) -> impl Iterator<Item = Result<(K, usize)>> + use<'a, K> {
        let in_range = move |f: &Fact| match scan {
            crate::storage::Scan::All => true,
            crate::storage::Scan::Entity(e) => f.entity == *e,
            crate::storage::Scan::EntityAttribute(e, a) => f.entity == *e && f.attribute == a,
            crate::storage::Scan::Attribute(a) => f.attribute == a,
        };
        let mut runs: Vec<_> = self
            .indexes
            .segments
            .iter()
            .map(|s| {
                let positions = index(s);
                let start = positions.partition_point(|&pos| {
                    self.fact(pos)
                        .is_some_and(|f| before(from, |k| key(f).cmp(k)))
                });
                positions
                    .iter()
                    .skip(start)
                    .copied()
                    .take_while(move |&pos| self.fact(pos).is_some_and(in_range))
                    .peekable()
            })
            .collect();
        std::iter::from_fn(move || {
            let mut best = None;
            for (i, run) in runs.iter_mut().enumerate() {
                if let Some(&pos) = run.peek() {
                    if let Err(error) = crate::query::work::charge(work) {
                        return Some(Err(error));
                    }
                    crate::query::engine::work_event(work, "examined_staged_merge");
                    let f = self.fact(pos)?;
                    if best.is_none_or(|(_, _, previous)| cmp(f, previous).is_lt()) {
                        best = Some((i, pos, f));
                    }
                }
            }
            let (i, pos, f) = best?;
            runs.get_mut(i)?.next();
            Some(Ok((key(f), pos)))
        })
    }

    pub(super) fn attribute_count(
        &self,
        attribute: &str,
        entity: Option<&EntityId>,
        cap: usize,
        work: Option<&crate::query::work::Work>,
    ) -> Result<usize> {
        let mut count = 0;
        for segment in &self.indexes.segments {
            let start = segment.aevt.partition_point(|&pos| {
                self.fact(pos).is_some_and(|f| {
                    f.attribute.as_str() < attribute
                        || (f.attribute == attribute && entity.is_some_and(|e| f.entity < *e))
                })
            });
            count += segment
                .aevt
                .iter()
                .skip(start)
                .take(cap - count)
                .take_while(|&&pos| {
                    #[cfg(any(test, feature = "test-hooks"))]
                    crate::incoming::enumerated_many(1);
                    self.fact(pos).is_some_and(|f| {
                        f.attribute == attribute && entity.is_none_or(|e| f.entity == *e)
                    })
                })
                .try_fold(0, |n, _| -> Result<usize> {
                    crate::query::work::charge(work)?;
                    crate::query::engine::work_event(work, "examined_staged_cost");
                    Ok(n + 1)
                })?;
            if count == cap {
                break;
            }
        }
        Ok(count)
    }
}

fn before<K>(bound: Bound<&K>, cmp: impl FnOnce(&K) -> Ordering) -> bool {
    match bound {
        Bound::Included(k) => cmp(k).is_lt(),
        Bound::Excluded(k) => cmp(k).is_le(),
        Bound::Unbounded => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Value;

    #[test]
    fn update_staged_merge_examinations_are_bounded() {
        let mut indexes = StagedIndexes::default();
        let mut facts = Vec::new();
        for n in [64, 32, 16] {
            let base = facts.len();
            for i in base..base + n {
                facts.push(Fact::with_valid_time(
                    EntityId::from_u128(1),
                    ":a".into(),
                    Value::Integer(i as i64),
                    1,
                    1,
                    0,
                    i64::MAX,
                ));
            }
            indexes.stage(&facts, base);
        }
        let store = StagedStore::new(Arc::new(facts), Arc::new(indexes));
        crate::query::engine::take_path_events();
        let work = crate::query::work::Work::new(1000);
        let output = store
            .aevt(Bound::Unbounded, crate::storage::Scan::All, Some(&work))
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(output.len(), 112);
        let events = crate::query::engine::take_path_events();
        assert_eq!(events.get("examined_staged_merge"), Some(&272));
        let work = crate::query::work::Work::new(1);
        let result = store
            .aevt(Bound::Unbounded, crate::storage::Scan::All, Some(&work))
            .next()
            .unwrap();
        assert_eq!(
            crate::MinigrafError::from(result.unwrap_err()).code(),
            "QRY-016"
        );
        let events = crate::query::engine::take_path_events();
        assert_eq!(events.get("work_charged"), Some(&1));
        assert_eq!(events.get("examined_staged_merge"), Some(&1));
    }

    #[test]
    fn tiny_statements_index_maintenance_is_amortized() {
        let mut indexes = StagedIndexes::default();
        let mut facts = Vec::new();
        const N: usize = 4096;
        MERGED_POSITIONS.with(|n| n.set(0));
        for i in 0..N {
            facts.push(Fact {
                entity: EntityId::from_u128((N - i) as u128),
                attribute: ":a".into(),
                value: Value::Integer(1),
                tx_id: 1,
                tx_count: i as u64 + 1,
                valid_from: 0,
                valid_to: i64::MAX,
                asserted: true,
            });
            indexes.stage(&facts, i);
        }
        let operations = MERGED_POSITIONS.with(|n| n.get());
        assert!(operations <= 64 * N, "index positions moved: {operations}");
        let store = StagedStore::new(Arc::new(facts), Arc::new(indexes));
        assert_eq!(
            store
                .eavt(Bound::Unbounded, crate::storage::Scan::All, None)
                .collect::<Result<Vec<_>>>()
                .unwrap()
                .len(),
            N
        );
        assert_eq!(
            store
                .aevt(Bound::Unbounded, crate::storage::Scan::All, None)
                .collect::<Result<Vec<_>>>()
                .unwrap()
                .len(),
            N
        );
    }
}
