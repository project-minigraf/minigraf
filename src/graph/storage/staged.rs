//! Append-only read cache, extended from the transaction's unindexed suffix.

use super::{PendingStore, RwLock, RwLockReadGuard};
use crate::error::{ErrorCode, err_coded};
use crate::graph::types::Fact;
use anyhow::Result;
use std::sync::Arc;

pub(crate) struct StagedIndexes {
    store: Arc<RwLock<PendingStore>>,
    indexed: usize,
}

impl Default for StagedIndexes {
    fn default() -> Self {
        Self {
            store: PendingStore::new(),
            indexed: 0,
        }
    }
}

impl StagedIndexes {
    pub(crate) fn snapshot(
        &mut self,
        facts: &[Fact],
        work: Option<&crate::query::work::Work>,
    ) -> Result<StagedStore> {
        let mut store = self
            .store
            .write()
            .map_err(|_| err_coded!(ErrorCode::Int050, "staged"))?;
        for fact in facts
            .get(self.indexed..)
            .ok_or_else(|| err_coded!(ErrorCode::Int045, self.indexed))?
        {
            crate::query::work::charge(work)?;
            crate::query::engine::work_event(work, "examined_staged_catch_up");
            let mut fact = fact.clone();
            if fact.asserted && fact.valid_from == crate::db::VALID_FROM_USE_TX_TIME {
                fact.valid_from = fact.tx_id.cast_signed();
            }
            store.push_indexed::<false>(fact);
            self.indexed += 1;
        }
        Ok(StagedStore {
            store: self.store.clone(),
            len: store.facts.len(),
            now: store.facts.last().map(|f| f.tx_id.cast_signed()),
        })
    }
}

#[derive(Clone)]
pub(crate) struct StagedStore {
    store: Arc<RwLock<PendingStore>>,
    pub(super) len: usize,
    pub(super) now: Option<i64>,
}

impl StagedStore {
    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn read(&self) -> Result<RwLockReadGuard<'_, PendingStore>> {
        self.store
            .read()
            .map_err(|_| err_coded!(ErrorCode::Int050, "staged"))
    }

    #[cfg(test)]
    pub(super) fn of(facts: Vec<Fact>) -> Self {
        StagedIndexes::default().snapshot(&facts, None).unwrap()
    }
}
