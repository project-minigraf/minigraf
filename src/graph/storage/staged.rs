//! Position indexes over shared staged facts, merged at statement acceptance.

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

fn merge(
    old: &mut Vec<usize>,
    new: Vec<usize>,
    facts: &[Fact],
    positions: &[usize],
    cmp: fn(&Fact, &Fact) -> Ordering,
) {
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

impl StagedIndexes {
    pub(crate) fn stage(&mut self, facts: &[Fact], base: usize) {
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
        merge(&mut self.eavt, by_entity, facts, &self.positions, eavt);
        merge(&mut self.aevt, by_attribute, facts, &self.positions, aevt);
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
    ) -> impl Iterator<Item = (EavtKey, usize)> + use<'a> {
        let start = self.indexes.eavt.partition_point(|&pos| {
            self.fact(pos).is_some_and(|f| {
                before(from, |k| {
                    f.entity
                        .cmp(&k.entity)
                        .then_with(|| f.attribute.cmp(&k.attribute))
                        .then_with(|| {
                            (valid_from(f), f.valid_to, f.tx_count).cmp(&(
                                k.valid_from,
                                k.valid_to,
                                k.tx_count,
                            ))
                        })
                        .then_with(|| encode_value(&f.value).cmp(&k.value_bytes))
                        .then_with(|| f.asserted.cmp(&k.asserted))
                })
            })
        });
        self.indexes.eavt.iter().skip(start).filter_map(|&pos| {
            let f = self.fact(pos)?;
            let mut key = EavtKey::from_fact(f);
            key.valid_from = valid_from(f);
            Some((key, pos))
        })
    }

    pub(super) fn aevt<'a>(
        &'a self,
        from: Bound<&AevtKey>,
    ) -> impl Iterator<Item = (AevtKey, usize)> + use<'a> {
        let start = self.indexes.aevt.partition_point(|&pos| {
            self.fact(pos).is_some_and(|f| {
                before(from, |k| {
                    f.attribute
                        .cmp(&k.attribute)
                        .then_with(|| f.entity.cmp(&k.entity))
                        .then_with(|| {
                            (valid_from(f), f.valid_to, f.tx_count).cmp(&(
                                k.valid_from,
                                k.valid_to,
                                k.tx_count,
                            ))
                        })
                        .then_with(|| encode_value(&f.value).cmp(&k.value_bytes))
                        .then_with(|| f.asserted.cmp(&k.asserted))
                })
            })
        });
        self.indexes.aevt.iter().skip(start).filter_map(|&pos| {
            let f = self.fact(pos)?;
            let mut key = AevtKey::from_fact(f);
            key.valid_from = valid_from(f);
            Some((key, pos))
        })
    }

    pub(super) fn attribute_count(
        &self,
        attribute: &str,
        entity: Option<&EntityId>,
        cap: usize,
    ) -> usize {
        let start = self.indexes.aevt.partition_point(|&pos| {
            self.fact(pos).is_some_and(|f| {
                f.attribute.as_str() < attribute
                    || (f.attribute == attribute && entity.is_some_and(|e| f.entity < *e))
            })
        });
        self.indexes
            .aevt
            .iter()
            .skip(start)
            .take(cap)
            .take_while(|&&pos| {
                #[cfg(any(test, feature = "test-hooks"))]
                crate::incoming::enumerated_many(1);
                self.fact(pos).is_some_and(|f| {
                    f.attribute == attribute && entity.is_none_or(|e| f.entity == *e)
                })
            })
            .count()
    }
}

fn before<K>(bound: Bound<&K>, cmp: impl FnOnce(&K) -> Ordering) -> bool {
    match bound {
        Bound::Included(k) => cmp(k).is_lt(),
        Bound::Excluded(k) => cmp(k).is_le(),
        Bound::Unbounded => false,
    }
}
