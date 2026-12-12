mod current;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod retired;
mod staged;
use crate::error::{ErrorCode, bail_coded, err_coded};
use crate::graph::types::{
    Attribute, EntityId, Fact, TransactOptions, TxId, VALID_TIME_FOREVER, Value, tx_id_now,
};
#[cfg(test)]
use crate::query::datalog::types::AsOf;
use crate::storage::TxBound;
use crate::storage::index::{Indexes, encode_value};
use crate::storage::pins::{GenerationPin, Pins};
use anyhow::Result;
pub(crate) use staged::{StagedIndexes, StagedStore};
use std::borrow::{Borrow, Cow};
use std::collections::HashSet;
use std::sync::Arc;
// Only this bounded unit-test build uses a controlled scheduler (#760).
// Normal builds, integration tests and WASM retain std synchronization.
#[cfg(all(test, minigraf_shuttle, not(target_arch = "wasm32")))]
use shuttle::sync::{
    RwLock, RwLockReadGuard,
    atomic::{AtomicU64, Ordering},
};
#[cfg(not(all(test, minigraf_shuttle, not(target_arch = "wasm32"))))]
use std::sync::{
    RwLock, RwLockReadGuard,
    atomic::{AtomicU64, Ordering},
};

#[cfg(all(test, minigraf_shuttle, not(target_arch = "wasm32")))]
mod deterministic;

/// Compact key for O(1) duplicate detection in `PendingStore::keys`.
///
/// Mirrors the equality predicate used by `load_fact`:
/// (entity, attribute, encoded_value, valid_from, valid_to, tx_count, asserted).
/// `encode_value` is used for the value field because `Value` contains `f64`
/// and therefore cannot implement `Hash` directly.
type PendingKey = (EntityId, String, Vec<u8>, i64, i64, u64, bool);

fn pending_key(f: &Fact) -> PendingKey {
    (
        f.entity,
        f.attribute.clone(),
        encode_value(&f.value),
        f.valid_from,
        f.valid_to,
        f.tx_count,
        f.asserted,
    )
}

// ============================================================================
// Datalog Fact Storage (Phase 3+)
// ============================================================================

/// The facts written since the last checkpoint, with their duplicate-check set
/// and indexes, always updated together under one lock.
///
/// Append-only while it is the active store: a checkpoint publishes a new
/// empty one ([`FactStorage::publish`]) instead of clearing it, so a reader
/// holding this one keeps its positions.
struct PendingStore {
    facts: Vec<Fact>,
    /// O(1) duplicate-detection set for `load_fact`.
    ///
    /// Maintained in sync with `facts` by every method that appends to `facts`.
    /// Replaces the O(n) linear scan that made `load_fact` O(n²) for large
    /// fact sets (e.g. 1M-fact benchmark setup).
    keys: HashSet<PendingKey>,
    indexes: Indexes,
    current: current::Current,
    incoming: crate::incoming::RefPositions,
    /// The first position whose fact's `tx_count` or `tx_id` is below the
    /// previous fact's, or whose `tx_id` differs from it within one
    /// `tx_count`; `usize::MAX` if none (#551 plan, decision 6). Before it,
    /// `tx_count` and `tx_id` rise together, so a timestamp is a counter.
    first_irregular: usize,
}

impl PendingStore {
    fn empty(capacity: usize) -> Self {
        PendingStore {
            facts: Vec::with_capacity(capacity),
            keys: HashSet::new(),
            indexes: Indexes::new(),
            current: current::Current::default(),
            incoming: crate::incoming::RefPositions::default(),
            first_irregular: usize::MAX,
        }
    }

    fn new() -> Arc<RwLock<Self>> {
        Arc::new(RwLock::new(PendingStore::empty(0)))
    }

    /// Append `fact` unless it is already here; returns whether it was added.
    fn push(&mut self, fact: Fact) -> bool {
        self.push_indexed::<true>(fact)
    }

    fn push_indexed<const INCOMING: bool>(&mut self, fact: Fact) -> bool {
        #[cfg(any(test, feature = "test-hooks"))]
        crate::incoming::enumerated_many(1);
        if !self.keys.insert(pending_key(&fact)) {
            return false;
        }
        if self.first_irregular == usize::MAX
            && self.facts.last().is_some_and(|p| out_of_order(p, &fact))
        {
            self.first_irregular = self.facts.len();
        }
        if INCOMING {
            self.incoming.insert(&fact, self.facts.len());
        }
        self.current.insert(&fact, self.facts.len());
        self.indexes.insert(&fact, self.facts.len());
        self.facts.push(fact);
        true
    }

    /// A store of `facts`, duplicates skipped: a `WriteTransaction`'s staged
    /// facts for one query (#550 spec §7).
    #[cfg(test)]
    fn of(facts: Vec<Fact>) -> Self {
        let mut store = PendingStore::empty(facts.len());
        for fact in facts {
            store.push_indexed::<false>(fact);
        }
        store
    }

    /// Append `facts` without the duplicate check (fresh writes: each has a
    /// new tx_count, so none can repeat a stored one).
    fn extend(&mut self, facts: Vec<Fact>) {
        #[cfg(any(test, feature = "test-hooks"))]
        crate::incoming::enumerated_many(facts.len());
        let base = self.facts.len();
        for (i, fact) in facts.iter().enumerate() {
            let prev = match i.checked_sub(1) {
                Some(j) => facts.get(j),
                None => self.facts.last(),
            };
            if self.first_irregular == usize::MAX && prev.is_some_and(|p| out_of_order(p, fact)) {
                self.first_irregular = base + i;
            }
            if self.keys.insert(pending_key(fact)) {
                self.current.insert(fact, base + i);
            }
            self.incoming.insert(fact, base + i);
            self.indexes.insert(fact, base + i);
        }
        self.facts.extend(facts);
    }
}

/// Whether `fact`, appended after `prev`, breaks the order in which a
/// timestamp is a counter (`PendingStore::first_irregular`).
fn out_of_order(prev: &Fact, fact: &Fact) -> bool {
    fact.tx_count < prev.tx_count
        || fact.tx_id < prev.tx_id
        || (fact.tx_count == prev.tx_count && fact.tx_id != prev.tx_id)
}

/// The state a read sees: the committed generation and the pending store
/// that follows it. A checkpoint replaces all three under this lock's write
/// side (#473 spec §4.1), so no read sees the new committed facts together
/// with the pending facts they came from.
///
/// Lock order: `FactData`, then its `pending`. Appends hold `FactData`'s read
/// side while they write `pending`, so none lands in a store being replaced.
struct FactData {
    /// Reads committed (checkpointed) facts through the on-disk covering indexes.
    /// None for in-memory databases. Set after every open, migration and checkpoint.
    committed: Option<Arc<dyn crate::storage::CommittedReader>>,
    /// Generation of `committed`; 0 while there is none.
    generation: u64,
    pending: Arc<RwLock<PendingStore>>,
}

/// In-memory storage for Datalog facts with transaction support
///
/// FactStorage maintains an append-only log of facts. Facts are never deleted,
/// only retracted (with asserted=false). This enables:
/// - Full history tracking
/// - Time travel queries (Phase 4)
/// - Audit trails
///
/// # Storage Model (Phase 3-6)
///
/// Pending facts use `Vec<Fact>`, EAVT/AEVT indexes and target-keyed positions
/// for scalar refs. `PersistentFactStorage` checkpoints them into four
/// durable covering indexes (EAVT, AEVT, AVET, VAET).
///
/// # Examples
/// ```ignore
/// use crate::graph::storage::FactStorage;
/// use crate::graph::types::Value;
/// use uuid::Uuid;
///
/// let storage = FactStorage::new();
///
/// // Add facts (automatic timestamping)
/// let alice = Uuid::new_v4();
/// storage.transact(vec![
///     (alice, ":person/name".to_string(), Value::String("Alice".to_string())),
///     (alice, ":person/age".to_string(), Value::Integer(30)),
/// ], None).unwrap();
///
/// // Query facts
/// let facts = storage.get_facts_by_entity(&alice).unwrap();
/// assert_eq!(facts.len(), 2);
/// ```
#[derive(Clone)]
pub(crate) struct FactStorage {
    /// Append-only log of all facts (assertions and retractions) plus indexes.
    data: Arc<RwLock<FactData>>,
    /// Monotonically incrementing batch counter — increments once per transact/retract call.
    tx_counter: Arc<AtomicU64>,
    /// Generations held by open snapshots, and the pages checkpoints freed
    /// that they may still read (#473 spec §4.2).
    pins: Arc<Pins>,
}

/// The database as one read sees it: a committed generation, pinned so no
/// checkpoint reuses its pages, and the first `pending_len` facts of the
/// pending store that followed it. Taken under one `FactData` lock, so it
/// never holds part of a transaction or of a checkpoint.
///
/// Clones share the pin; the generation is released when the last one drops.
#[derive(Clone)]
pub(crate) struct Snapshot {
    pub(crate) work: Option<Arc<crate::query::work::Work>>,
    pub(crate) committed: Option<Arc<dyn crate::storage::CommittedReader>>,
    /// None for in-memory databases: there are no pages to hold.
    _pin: Option<Arc<GenerationPin>>,
    pending: Arc<RwLock<PendingStore>>,
    pending_len: usize,
    /// A `WriteTransaction`'s staged facts, read after the pending facts as
    /// one store with them (#550 spec §7). Their `tx_count`s are above every
    /// pending one.
    staged: Option<StagedStore>,
    /// Wall-clock time when the snapshot was taken (Unix ms): the "now" of
    /// valid-time reads, so every fact in the snapshot was stamped by then.
    now: i64,
}

/// The pending part of a snapshot: the first `len` facts of the pending store
/// at positions `0..len`, then the staged facts at `len..`.
struct PendingView<'a> {
    work: Option<&'a crate::query::work::Work>,
    p: &'a PendingStore,
    len: usize,
    staged: Option<(RwLockReadGuard<'a, PendingStore>, usize)>,
}

impl<'a> PendingView<'a> {
    fn total(&self) -> usize {
        self.len
            .saturating_add(self.staged.as_ref().map_or(0, |(_, len)| *len))
    }

    fn fact(&self, pos: usize) -> Result<Fact> {
        crate::query::work::charge(self.work)?;
        crate::query::engine::work_event(self.work, "examined_pending");
        match pos.checked_sub(self.len) {
            None => pending_fact(self.p, pos),
            Some(i) => match &self.staged {
                Some((s, len)) if i < *len => pending_fact(s, i),
                Some(_) => Err(err_coded!(ErrorCode::Int045, pos)),
                None => Err(err_coded!(ErrorCode::Int045, pos)),
            },
        }
    }

    /// The facts at positions `from..to` (clamped), cloned onto `out`.
    fn extend(&self, from: usize, to: usize, out: &mut Vec<Fact>) -> Result<()> {
        let to = to.min(self.total());
        let first = self.p.facts.get(from.min(self.len)..to.min(self.len));
        #[cfg(any(test, feature = "test-hooks"))]
        crate::incoming::enumerated_many(first.map_or(0, <[Fact]>::len));
        out.extend_from_slice(first.unwrap_or(&[]));
        if let Some((s, len)) = &self.staged {
            let (from, to) = (from.saturating_sub(self.len), to.saturating_sub(self.len));
            for pos in from.min(to)..to.min(*len) {
                out.push(pending_fact(s, pos)?);
            }
        }
        Ok(())
    }

    /// The EAVT entries from `from` on, of both stores in key order, with
    /// their view positions.
    fn eavt<'b>(
        &'b self,
        from: std::ops::Bound<&crate::storage::index::EavtKey>,
        scan: crate::storage::Scan<'b>,
    ) -> impl Iterator<Item = Result<(Cow<'b, crate::storage::index::EavtKey>, usize)>> + 'b {
        let staged = self.staged.as_ref().map(|(s, len)| {
            pending_entries::<true, _>(
                *len,
                s.indexes
                    .eavt
                    .range((from, std::ops::Bound::Unbounded))
                    .take_while(move |(k, _)| match scan {
                        crate::storage::Scan::All => true,
                        crate::storage::Scan::Entity(e) => k.entity == *e,
                        crate::storage::Scan::EntityAttribute(e, a) => {
                            k.entity == *e && k.attribute == a
                        }
                        crate::storage::Scan::Attribute(a) => k.attribute == a,
                    }),
                self.work,
            )
            .map(|r| r.map(|(k, pos)| (k.clone(), pos)))
        });
        merged(self.len, self.pending_eavt(from, scan), staged, self.work)
    }

    #[inline]
    fn pending_eavt<'b>(
        &'b self,
        from: std::ops::Bound<&crate::storage::index::EavtKey>,
        scan: crate::storage::Scan<'b>,
    ) -> impl Iterator<Item = (&'b crate::storage::index::EavtKey, &'b usize)> + use<'a, 'b> {
        self.p
            .indexes
            .eavt
            .range((from, std::ops::Bound::Unbounded))
            .take_while(move |(k, _)| match scan {
                crate::storage::Scan::All => true,
                crate::storage::Scan::Entity(e) => k.entity == *e,
                crate::storage::Scan::EntityAttribute(e, a) => k.entity == *e && k.attribute == a,
                crate::storage::Scan::Attribute(a) => k.attribute == a,
            })
    }

    /// [`Self::eavt`] for AEVT.
    fn aevt<'b>(
        &'b self,
        from: std::ops::Bound<&crate::storage::index::AevtKey>,
        scan: crate::storage::Scan<'b>,
    ) -> impl Iterator<Item = Result<(Cow<'b, crate::storage::index::AevtKey>, usize)>> + 'b {
        let staged = self.staged.as_ref().map(|(s, len)| {
            pending_entries::<true, _>(
                *len,
                s.indexes
                    .aevt
                    .range((from, std::ops::Bound::Unbounded))
                    .take_while(move |(k, _)| match scan {
                        crate::storage::Scan::Attribute(a) => k.attribute == a,
                        _ => true,
                    }),
                self.work,
            )
            .map(|r| r.map(|(k, pos)| (k.clone(), pos)))
        });
        merged(self.len, self.pending_aevt(from, scan), staged, self.work)
    }

    #[inline]
    fn pending_aevt<'b>(
        &'b self,
        from: std::ops::Bound<&crate::storage::index::AevtKey>,
        scan: crate::storage::Scan<'b>,
    ) -> impl Iterator<Item = (&'b crate::storage::index::AevtKey, &'b usize)> + use<'a, 'b> {
        self.p
            .indexes
            .aevt
            .range((from, std::ops::Bound::Unbounded))
            .take_while(move |(k, _)| match scan {
                crate::storage::Scan::Attribute(a) => k.attribute == a,
                _ => true,
            })
    }
}

fn pending_entries<'a, const COUNTED: bool, K: 'a>(
    len: usize,
    pending: impl Iterator<Item = (&'a K, &'a usize)>,
    work: Option<&'a crate::query::work::Work>,
) -> impl Iterator<Item = Result<(&'a K, usize)>> {
    pending
        .map(move |(k, &pos)| {
            #[cfg(any(test, feature = "test-hooks"))]
            crate::incoming::enumerated_many(1);
            if COUNTED {
                crate::query::work::charge(work)?;
                crate::query::engine::work_event(work, "examined_pending_index");
            }
            Ok((k, pos))
        })
        .filter(move |r| r.as_ref().map_or(true, |(_, pos)| *pos < len))
}

/// Merge one index of the pending store (positions below `len` only) and of
/// the staged facts (positions offset by `len`) in key order.
fn merged<'a, K: Ord + Clone + 'a>(
    len: usize,
    pending: impl Iterator<Item = (&'a K, &'a usize)>,
    staged: Option<impl Iterator<Item = Result<(K, usize)>>>,
    work: Option<&'a crate::query::work::Work>,
) -> impl Iterator<Item = Result<(Cow<'a, K>, usize)>> {
    let mut a = pending_entries::<true, _>(len, pending, work)
        .map(|entry| entry.map(|(k, pos)| (Cow::Borrowed(k), pos)))
        .peekable();
    let mut b = staged
        .into_iter()
        .flatten()
        .map(move |entry| {
            let (k, pos) = entry?;
            #[cfg(any(test, feature = "test-hooks"))]
            crate::incoming::enumerated_many(1);
            Ok((Cow::Owned(k), pos.saturating_add(len)))
        })
        .peekable();
    std::iter::from_fn(move || {
        if a.peek().is_some_and(Result::is_err) {
            return a.next();
        }
        match (a.peek(), b.peek()) {
            (_, Some(Err(_))) => b.next(),
            (Some(Ok((ka, _))), Some(Ok((kb, _)))) if kb < ka => b.next(),
            (Some(_), _) => a.next(),
            (None, _) => b.next(),
        }
    })
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot")
            .field("pending_len", &self.pending_len)
            .field("now", &self.now)
            .finish_non_exhaustive()
    }
}

impl Snapshot {
    pub(crate) fn set_work(&mut self, work: Option<Arc<crate::query::work::Work>>) -> Result<()> {
        if let Some(work) = &work
            && let Some(reader) = &self.committed
        {
            self.committed = Some(reader.with_work(work.clone())?);
        }
        self.work = work;
        Ok(())
    }

    /// The number of pending facts in the snapshot, staged ones included.
    pub(crate) fn pending_len(&self) -> usize {
        self.pending_len
            .saturating_add(self.staged.as_ref().map_or(0, |s| s.len()))
    }

    /// Any pending/staged record of this attribute (and optional entity) in
    /// the captured snapshot, even a retraction or excluded version (#641).
    pub(crate) fn has_pending(&self, attribute: &str, entity: Option<&EntityId>) -> Result<bool> {
        Ok(self.pending_attribute_count(attribute, entity, 1)? != 0)
    }

    /// A capped record count for join costing (#723). Walk index keys only,
    /// stopping at `cap`; include staged facts and exclude later writes.
    /// History counts too: building a value map must read it before filtering.
    pub(crate) fn pending_attribute_count(
        &self,
        attribute: &str,
        entity: Option<&EntityId>,
        cap: usize,
    ) -> Result<usize> {
        use crate::storage::index::AevtKey;
        if self.pending_len() == 0 || cap == 0 {
            return Ok(0);
        }
        let pending = self.read_pending()?;
        let mut start = AevtKey::attribute_start(attribute);
        if let Some(e) = entity {
            start.entity = *e;
        }
        let count = |store: &PendingStore, len: usize, cap: usize| -> Result<usize> {
            store
                .indexes
                .aevt
                .range(&start..)
                .inspect(|_| {
                    #[cfg(any(test, feature = "test-hooks"))]
                    crate::incoming::enumerated_many(1);
                })
                .take_while(|(k, _)| {
                    k.attribute == attribute && entity.is_none_or(|e| k.entity == *e)
                })
                .map(|(_, pos)| {
                    crate::query::work::charge(self.work.as_deref())?;
                    crate::query::engine::work_event(self.work.as_deref(), "examined_pending_cost");
                    Ok(*pos < len)
                })
                .filter(|r| !matches!(r, Ok(false)))
                .take(cap)
                .try_fold(0, |n, r: Result<bool>| r.map(|_| n + 1))
        };
        let n = count(&pending, self.pending_len, cap)?;
        Ok(n + self
            .staged
            .as_ref()
            .map_or(Ok(0), |s| count(&*s.read()?, s.len, cap - n))?)
    }

    /// Attach a prefix of the lazily extended staged read cache.
    pub(crate) fn with_staged(mut self, staged: StagedStore) -> Self {
        if let Some(now) = staged.now {
            self.now = self.now.max(now);
            self.staged = Some(staged);
        }
        self
    }

    /// This snapshot with `reader` as its committed facts and no pending ones:
    /// a large transaction's working trees, which hold the pending store's
    /// facts too (#550 spec §7).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn with_committed(
        mut self,
        reader: Arc<dyn crate::storage::CommittedReader>,
    ) -> Self {
        self.committed = Some(reader);
        self.pending_len = 0;
        self.staged = None;
        self
    }

    fn view<'a>(&'a self, p: &'a PendingStore) -> Result<PendingView<'a>> {
        Ok(PendingView {
            work: self.work.as_deref(),
            p,
            len: self.pending_len.min(p.facts.len()),
            staged: self
                .staged
                .as_ref()
                .map(|s| s.read().map(|p| (p, s.len)))
                .transpose()?,
        })
    }

    /// The versions `:as-of t` keeps in this snapshot (#551 plan, decision
    /// 6): a counter bound when `tx_id` rises with `tx_count` over its
    /// committed, pending and staged transactions, else a `tx_id` filter.
    pub(crate) fn tx_bound(&self, t: i64) -> Result<TxBound> {
        let Ok(t) = u64::try_from(t) else {
            // Before every transaction, as `filter_facts_as_of` reads it.
            return Ok(TxBound::Upto(0));
        };
        let keys =
            match &self.committed {
                Some(reader) => Some(reader.key_source().ok_or_else(|| {
                    err_coded!(ErrorCode::Int049, "a committed reader without keys")
                })?),
                None => None,
            };
        let p = self.read_pending()?;
        let len = self.view(&p)?.len;
        let pending = p.facts.get(..len).unwrap_or(&[]);
        let staged = self.staged.as_ref().map(|s| s.read()).transpose()?;
        let parts = [
            (pending, len <= p.first_irregular),
            match (&staged, &self.staged) {
                (Some(s), Some(prefix)) => (
                    s.facts
                        .get(..prefix.len)
                        .ok_or_else(|| err_coded!(ErrorCode::Int045, prefix.len))?,
                    true,
                ),
                _ => (&[][..], true),
            },
        ];
        let (mut monotonic, mut last) = match keys {
            Some(k) => {
                let order = k.tx_order()?;
                (order.monotonic, order.last.map(|(_, tx_id)| tx_id))
            }
            None => (true, None),
        };
        for (facts, regular) in parts {
            if let Some(first) = facts.first() {
                monotonic &= regular && last.is_none_or(|l| first.tx_id >= l);
                last = facts.last().map(|f| f.tx_id);
            }
        }
        if monotonic {
            let mut c = match keys {
                Some(k) => k.last_tx_at(t)?,
                None => 0,
            };
            for (facts, _) in parts {
                let n = facts.partition_point(|f| f.tx_id <= t);
                if let Some(f) = n.checked_sub(1).and_then(|i| facts.get(i)) {
                    c = c.max(f.tx_count);
                }
            }
            return Ok(TxBound::Upto(c));
        }
        let mut committed = Vec::new();
        if let Some(k) = keys {
            k.tx_runs(t, &mut committed)?;
        }
        Ok(TxBound::Timestamp {
            t,
            committed: committed.into(),
        })
    }

    /// Wall-clock time when the snapshot was taken (Unix ms).
    pub(crate) fn now(&self) -> i64 {
        self.now
    }

    pub(crate) fn incoming_pending(
        &self,
        target: EntityId,
        lookup: &mut crate::incoming::Lookup,
    ) -> Result<bool> {
        let pending = self.read_pending()?;
        let facts = pending
            .facts
            .get(..self.pending_len)
            .unwrap_or(&pending.facts);
        Ok(pending.incoming.visit(target, facts, lookup))
    }

    fn read_pending(&self) -> Result<RwLockReadGuard<'_, PendingStore>> {
        self.pending
            .read()
            .map_err(|_| err_coded!(ErrorCode::Int050, "pending"))
    }

    /// Clones of the snapshot's pending facts at positions `from..to`
    /// (clamped). The store is append-only and never cleared, so these are
    /// the facts that were there when the snapshot was taken.
    pub(crate) fn pending_range(&self, from: usize, to: usize) -> Result<Vec<Fact>> {
        let mut facts = Vec::new();
        self.extend_with_pending(from, to, &mut facts)?;
        Ok(facts)
    }

    /// [`Self::pending_range`] cloned straight onto the end of `facts`, with
    /// no intermediate vector: the pending store can hold millions of facts.
    fn extend_with_pending(&self, from: usize, to: usize, facts: &mut Vec<Fact>) -> Result<()> {
        let p = self.read_pending()?;
        self.view(&p)?.extend(from, to, facts)
    }

    /// Every record of the snapshot (assertions and retractions): committed
    /// facts first, in EAVT order, then the pending facts in append order.
    #[cfg(test)]
    pub(crate) fn all_facts(&self) -> Result<Vec<Fact>> {
        let mut all = match &self.committed {
            Some(reader) => reader.all_facts()?,
            None => Vec::new(),
        };
        self.extend_with_pending(0, usize::MAX, &mut all)?;
        Ok(all)
    }

    /// The records of the snapshot visible as of `as_of`.
    #[cfg(test)]
    pub(crate) fn facts_as_of(&self, as_of: &AsOf) -> Result<Vec<Fact>> {
        Ok(filter_facts_as_of(self.all_facts()?, as_of))
    }

    /// Facts for a query's net-assert step, for each of `scans`: the
    /// snapshot's pending facts of the scan with `tx_count <= as_of` (all when
    /// `None`), then the committed facts of the scan that survive net-assert
    /// at `as_of` (#379). Concatenated in `scans` order, not deduplicated.
    ///
    /// `net_asserted_facts` over one scan's facts equals `net_asserted_facts`
    /// over every record of the scan up to `as_of` (see
    /// [`CommittedReader::live_facts`](crate::storage::CommittedReader::live_facts)),
    /// but committed history is not translated into facts.
    #[cfg(test)]
    pub(crate) fn live_facts_of_scans(
        &self,
        scans: &[crate::storage::Scan<'_>],
        as_of: Option<u64>,
    ) -> Result<Vec<Fact>> {
        let p = self.read_pending()?;
        let view = self.view(&p)?;
        let mut facts = Vec::new();
        let bound = TxBound::of(as_of);
        for &scan in scans {
            pending_facts_of_scan(&view, scan, &bound, &mut facts)?;
            if let Some(reader) = &self.committed {
                facts.extend(reader.live_facts(scan, as_of)?);
            }
        }
        Ok(facts)
    }
}

/// A boundary between whole runs. A cursor can switch to the historical
/// walk after a write, so both walks must resume strictly after this key.
#[derive(Debug, Clone)]
pub(crate) enum PendingResume {
    Eavt(crate::storage::index::EavtKey),
    Aevt(crate::storage::index::AevtKey),
}

impl Snapshot {
    /// The pending records of `scan` in the snapshot that `bound` keeps,
    /// assertions and retractions, in no set order.
    pub(crate) fn pending_records(
        &self,
        scan: crate::storage::Scan<'_>,
        bound: &TxBound,
    ) -> Result<Vec<Fact>> {
        if self.pending_len() == 0 {
            return Ok(Vec::new());
        }
        let p = self.read_pending()?;
        let mut facts = Vec::new();
        pending_facts_of_scan(&self.view(&p)?, scan, bound, &mut facts)?;
        Ok(facts)
    }

    /// The pending facts of `scan` in the snapshot that survive net-assert
    /// among the pending records `bound` keeps, appended to `out` in pending index
    /// order (EAVT, or AEVT for [`Scan::Attribute`](crate::storage::Scan)).
    ///
    /// Reads whole `(entity, attribute)` runs, so every record of a triple is
    /// decided together, and stops after the run that brings the facts out to
    /// `max` or more. Starts after `resume` and sets it to where the next call
    /// starts; returns false once the range is done. Holds the pending read
    /// lock for one call only.
    pub(crate) fn pending_live(
        &self,
        scan: crate::storage::Scan<'_>,
        bound: &TxBound,
        resume: &mut Option<PendingResume>,
        max: usize,
        out: &mut Vec<Fact>,
    ) -> Result<bool> {
        use crate::storage::Scan;
        use crate::storage::index::{AevtKey, EavtKey};
        use std::ops::Bound::{Excluded, Included};
        if self.pending_len() == 0 {
            *resume = None;
            return Ok(false);
        }
        let p = self.read_pending()?;
        let view = self.view(&p)?;
        if matches!(bound, TxBound::All)
            && self.work.is_none()
            && let Some(more) = view.current_live(scan, resume, max, out)?
        {
            return Ok(more);
        }
        let walk = RunWalk {
            view: &view,
            bound,
            max,
        };
        let stopped = match scan {
            Scan::Attribute(attribute) => {
                let from = match resume.take() {
                    Some(PendingResume::Aevt(k)) => Excluded(k),
                    _ => Included(AevtKey::attribute_start(attribute)),
                };
                fn run_of(k: &AevtKey) -> (&EntityId, &str) {
                    (&k.entity, k.attribute.as_str())
                }
                let stopped = if view.staged.is_none() {
                    walk.pending(view.pending_aevt(from.as_ref(), scan), run_of, out)?
                } else {
                    walk.run::<true, _, _>(&mut view.aevt(from.as_ref(), scan), run_of, out)?
                };
                stopped.map(PendingResume::Aevt)
            }
            Scan::All | Scan::Entity(_) | Scan::EntityAttribute(..) => {
                let start = match scan {
                    Scan::Entity(e) => EavtKey::entity_start(*e),
                    Scan::EntityAttribute(e, a) => EavtKey::entity_attribute_start(*e, a),
                    _ => EavtKey::entity_start(EntityId::nil()),
                };
                let from = match resume.take() {
                    Some(PendingResume::Eavt(k)) => Excluded(k),
                    _ => Included(start),
                };
                fn run_of(k: &EavtKey) -> (&EntityId, &str) {
                    (&k.entity, k.attribute.as_str())
                }
                let stopped = if view.staged.is_none() {
                    walk.pending(view.pending_eavt(from.as_ref(), scan), run_of, out)?
                } else {
                    walk.run::<true, _, _>(&mut view.eavt(from.as_ref(), scan), run_of, out)?
                };
                stopped.map(PendingResume::Eavt)
            }
        };
        let more = stopped.is_some();
        *resume = stopped;
        Ok(more)
    }
}

/// One call of [`Snapshot::pending_live`] over one pending index.
struct RunWalk<'a> {
    view: &'a PendingView<'a>,
    bound: &'a TxBound,
    max: usize,
}

impl<'a> RunWalk<'a> {
    fn pending<K: Clone + 'a>(
        &self,
        entries: impl Iterator<Item = (&'a K, &'a usize)>,
        run_of: impl Fn(&K) -> (&EntityId, &str),
        out: &mut Vec<Fact>,
    ) -> Result<Option<K>> {
        if self.view.work.is_some() {
            self.run::<true, _, _>(
                &mut pending_entries::<true, _>(self.view.len, entries, self.view.work)
                    .map(|entry| entry.map(|(k, pos)| (Cow::Borrowed(k), pos))),
                run_of,
                out,
            )
        } else {
            self.run::<false, _, _>(
                &mut pending_entries::<false, _>(self.view.len, entries, None),
                run_of,
                out,
            )
        }
    }

    /// Walk the range's `entries`, deciding each `(entity, attribute)` run
    /// (`run_of`) with [`net_asserted_facts`]. Returns the last key of the
    /// last run when it stopped early, `None` when the range is done.
    #[inline(never)]
    fn run<const COUNTED: bool, K: Clone + 'a, E: Borrow<K> + Clone>(
        &self,
        entries: &mut dyn Iterator<Item = Result<(E, usize)>>,
        run_of: impl Fn(&K) -> (&EntityId, &str),
        out: &mut Vec<Fact>,
    ) -> Result<Option<K>> {
        debug_assert!(COUNTED || (self.view.staged.is_none() && self.view.work.is_none()));
        let mut run: Vec<Fact> = Vec::new();
        let mut first: Option<E> = None;
        let mut last: Option<E> = None;
        let mut emitted = 0usize;
        for entry in entries {
            let (k, pos) = entry?;
            if let (Some(f), Some(l)) = (first.as_ref(), last.as_ref())
                && run_of(f.borrow()) != run_of(k.borrow())
            {
                emitted += flush_run(&mut run, out);
                if emitted >= self.max {
                    return Ok(Some(l.borrow().clone()));
                }
                first = None;
            }
            first.get_or_insert_with(|| k.clone());
            last = Some(k);
            let f = if COUNTED {
                self.view.fact(pos)?
            } else {
                pending_fact(self.view.p, pos)?
            };
            if self.bound.keeps_fact(&f) {
                run.push(f);
                if COUNTED {
                    crate::query::engine::temporary(self.view.work, "temporary_history", run.len());
                }
            }
        }
        flush_run(&mut run, out);
        Ok(None)
    }
}

/// Move the net-asserted facts of `run` onto `out`; returns how many.
fn flush_run(run: &mut Vec<Fact>, out: &mut Vec<Fact>) -> usize {
    let live = net_asserted_facts(std::mem::take(run));
    let n = live.len();
    out.extend(live);
    n
}

impl Default for FactStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl FactStorage {
    /// Create a new empty fact storage
    pub(crate) fn new() -> Self {
        FactStorage {
            data: Arc::new(RwLock::new(FactData {
                committed: None,
                generation: 0,
                pending: PendingStore::new(),
            })),
            tx_counter: Arc::new(AtomicU64::new(0)),
            pins: Pins::new(),
        }
    }

    /// Transact a batch of facts with automatic timestamping
    ///
    /// All facts in a single transaction get the same timestamp (TxId) and the same
    /// `tx_count`. The `tx_count` increments once per call (not per fact), so all
    /// facts in a batch share the same counter value.
    ///
    /// # Arguments
    /// * `fact_tuples` - Vec of (EntityId, Attribute, Value) tuples to assert
    /// * `opts` - Optional TransactOptions to override valid_from / valid_to
    ///
    /// # Returns
    /// The TxId (timestamp) assigned to these facts
    ///
    /// Test-only since rules stopped transacting derived facts (#548);
    /// writes go through `transact_batch`.
    #[cfg(test)]
    pub(crate) fn transact(
        &self,
        fact_tuples: Vec<(EntityId, Attribute, Value)>,
        opts: Option<TransactOptions>,
    ) -> Result<TxId> {
        let tx_id = tx_id_now();
        let opts = opts.unwrap_or_default();

        let mut facts: Vec<Fact> = fact_tuples
            .into_iter()
            .map(|(entity, attribute, value)| {
                let valid_from = opts
                    .valid_from
                    .unwrap_or_else(|| i64::try_from(tx_id).unwrap_or(i64::MAX));
                let valid_to = opts.valid_to.unwrap_or(VALID_TIME_FOREVER);
                Fact::with_valid_time(entity, attribute, value, tx_id, 0, valid_from, valid_to)
            })
            .collect();
        // Before allocating: a rejected transaction takes no tx_count.
        check_valid_windows(&facts, tx_id)?;
        check_one_window_per_triple(&facts)?;
        let tx_count = self
            .tx_counter
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        for fact in &mut facts {
            fact.tx_count = tx_count;
        }

        self.write_pending(|p| p.extend(facts))?;

        Ok(tx_id)
    }

    /// Transact a batch of facts where each fact may carry its own valid-time opts.
    ///
    /// All facts share **one** `tx_count` (incremented once for the whole batch),
    /// matching the semantics of a single user-level `(transact [...])` command.
    /// Per-fact opts override `default_opts` for that individual fact only.
    ///
    /// # Arguments
    /// * `fact_tuples` - Vec of `(entity, attribute, value, per_fact_opts)`
    /// * `default_opts` - Transaction-level valid-time opts applied when a fact
    ///   has no per-fact override
    ///
    /// # Returns
    /// `(tx_id, tx_count)` — the Unix-ms timestamp and the monotonic counter
    /// assigned to all facts in this batch.
    pub(crate) fn transact_batch(
        &self,
        fact_tuples: Vec<(EntityId, Attribute, Value, Option<TransactOptions>)>,
        default_opts: Option<TransactOptions>,
    ) -> Result<(TxId, u64)> {
        let tx_id = tx_id_now();
        let default_opts = default_opts.unwrap_or_default();

        let mut facts: Vec<Fact> = fact_tuples
            .into_iter()
            .map(|(entity, attribute, value, per_fact_opts)| {
                let opts = per_fact_opts.unwrap_or_else(|| default_opts.clone());
                let valid_from = opts
                    .valid_from
                    .unwrap_or_else(|| i64::try_from(tx_id).unwrap_or(i64::MAX));
                let valid_to = opts.valid_to.unwrap_or(VALID_TIME_FOREVER);
                Fact::with_valid_time(entity, attribute, value, tx_id, 0, valid_from, valid_to)
            })
            .collect();
        // Before allocating: a rejected transaction takes no tx_count.
        check_valid_windows(&facts, tx_id)?;
        check_one_window_per_triple(&facts)?;
        let tx_count = self
            .tx_counter
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        for fact in &mut facts {
            fact.tx_count = tx_count;
        }

        self.write_pending(|p| p.extend(facts))?;

        Ok((tx_id, tx_count))
    }

    /// Retract a batch of facts with automatic timestamping
    ///
    /// Retractions are new facts with asserted=false. The original facts remain
    /// in the log for history tracking.
    ///
    /// # Arguments
    /// * `fact_tuples` - Vec of (EntityId, Attribute, Value) tuples to retract
    ///
    /// # Returns
    /// `(tx_id, tx_count)` — the Unix-ms timestamp and the monotonic counter
    /// assigned to these retractions.
    pub(crate) fn retract(
        &self,
        fact_tuples: Vec<(EntityId, Attribute, Value)>,
    ) -> Result<(TxId, u64)> {
        let tx_id = tx_id_now();
        let tx_count = self
            .tx_counter
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);

        let retractions: Vec<Fact> = fact_tuples
            .into_iter()
            .map(|(entity, attribute, value)| {
                let mut f = Fact::retract(entity, attribute, value, tx_id);
                f.tx_count = tx_count;
                f
            })
            .collect();

        self.write_pending(|p| p.extend(retractions))?;

        Ok((tx_id, tx_count))
    }

    /// Insert a fact with its original tx_id and tx_count preserved.
    ///
    /// Used by the load and migration paths only — bypasses tx_counter entirely.
    /// After loading all facts, call `restore_tx_counter()` to re-synchronise the
    /// counter so subsequent `transact()` calls get correct tx_count values.
    ///
    /// Checks for duplicate facts before loading (based on entity, attribute, value,
    /// valid_from, valid_to, tx_count, and asserted).
    #[cfg(any(test, not(target_arch = "wasm32")))]
    pub(crate) fn load_fact(&self, fact: Fact) -> Result<bool> {
        self.write_pending(|p| p.push(fact))
    }

    /// Insert facts with their tx_id and tx_count preserved, all under one
    /// write lock, so a query sees either none of them or all of them (#554).
    ///
    /// Commits and WAL replay use this for a whole transaction. Duplicates are
    /// skipped as in [`Self::load_fact`]. Returns how many facts were loaded.
    pub(crate) fn load_facts(&self, facts: impl IntoIterator<Item = Fact>) -> Result<usize> {
        self.write_pending(|p| {
            facts.into_iter().fold(
                0usize,
                |n, fact| if p.push(fact) { n.saturating_add(1) } else { n },
            )
        })
    }

    /// Run `f` on the active pending store under its write lock, with
    /// `FactData`'s read lock held so no checkpoint replaces the store meanwhile.
    fn write_pending<R>(&self, f: impl FnOnce(&mut PendingStore) -> R) -> Result<R> {
        let d = self
            .data
            .read()
            .map_err(|_| err_coded!(ErrorCode::Int050, "data"))?;
        let mut p = d
            .pending
            .write()
            .map_err(|_| err_coded!(ErrorCode::Int050, "pending"))?;
        Ok(f(&mut p))
    }

    /// Raise tx_counter to max(tx_count) across all loaded facts.
    ///
    /// Must be called after all `load_fact()` calls complete so that the next
    /// `transact()` call picks up from the right sequence number. The counter
    /// never moves backwards: it may already hold the file's checkpointed count,
    /// and when WAL replay loads no facts that count must survive (#447).
    #[cfg(any(test, not(target_arch = "wasm32")))]
    pub(crate) fn restore_tx_counter(&self) -> Result<()> {
        let d = self
            .data
            .read()
            .map_err(|_| err_coded!(ErrorCode::Int050, "data"))?;
        let p = d
            .pending
            .read()
            .map_err(|_| err_coded!(ErrorCode::Int050, "pending"))?;
        let max = p.facts.iter().map(|f| f.tx_count).max().unwrap_or(0);
        self.tx_counter.fetch_max(max, Ordering::SeqCst);
        Ok(())
    }

    /// Return the current value of the monotonic tx counter.
    ///
    /// Useful for persisting `last_checkpointed_tx_count` into the file header.
    pub(crate) fn current_tx_count(&self) -> u64 {
        self.tx_counter.load(Ordering::SeqCst)
    }

    /// Atomically increment the tx counter and return the new value.
    ///
    /// Used by explicit transactions to claim a tx_count at commit time,
    /// without creating any facts in FactStorage.
    pub(crate) fn allocate_tx_count(&self) -> u64 {
        self.tx_counter
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1)
    }

    /// Get all facts (including retractions)
    ///
    /// Returns the complete append-only log. For current state, filter by
    /// asserted=true and take the most recent fact for each (E, A) pair.
    /// Includes both committed (on-disk) facts and pending (in-memory) facts.
    #[cfg(test)]
    pub(crate) fn get_all_facts(&self) -> Result<Vec<Fact>> {
        self.snapshot()?.all_facts()
    }

    /// Return all facts visible as of the given transaction point.
    ///
    /// * `AsOf::Counter(n)` — include facts whose `tx_count <= n`
    /// * `AsOf::Timestamp(t)` — include facts whose `tx_id <= t as u64`
    #[cfg(test)]
    pub(crate) fn get_facts_as_of(&self, as_of: &AsOf) -> Result<Vec<Fact>> {
        self.snapshot()?.facts_as_of(as_of)
    }

    /// Get all asserted facts (filters out retractions)
    ///
    /// Returns only facts where asserted=true. This gives you the currently
    /// valid facts, but includes all historical versions.
    #[cfg(test)]
    pub(crate) fn get_asserted_facts(&self) -> Result<Vec<Fact>> {
        let all = self.get_all_facts()?;
        Ok(all.into_iter().filter(|f| f.is_asserted()).collect())
    }

    /// Return the pending (uncommitted) facts held in memory.
    pub(crate) fn get_pending_facts(&self) -> Vec<Fact> {
        let d = self.data.read().unwrap_or_else(|e| e.into_inner());
        let p = d.pending.read().unwrap_or_else(|e| e.into_inner());
        #[cfg(any(test, feature = "test-hooks"))]
        crate::incoming::enumerated_many(p.facts.len());
        p.facts.clone()
    }

    /// Take a [`Snapshot`] of the current state: the committed reader, pinned,
    /// and the pending store with its length, all under `FactData`'s lock.
    pub(crate) fn snapshot(&self) -> Result<Snapshot> {
        let d = self
            .data
            .read()
            .map_err(|_| err_coded!(ErrorCode::Int050, "data"))?;
        let (pending_len, now) = {
            let p = d
                .pending
                .read()
                .map_err(|_| err_coded!(ErrorCode::Int050, "pending"))?;
            // Read with the cutoff, under the lock no append can hold: every
            // fact in the snapshot was stamped by then, and none appended
            // after it. A transaction stamped earlier but appended later is
            // left out, as it is from any read in that interval.
            (p.facts.len(), tx_id_now().cast_signed())
        };
        Ok(Snapshot {
            work: None,
            committed: d.committed.clone(),
            _pin: d
                .committed
                .as_ref()
                .map(|_| Arc::new(self.pins.pin(d.generation))),
            pending: Arc::clone(&d.pending),
            pending_len,
            staged: None,
            now,
        })
    }

    /// Ids freed by checkpoints that an open snapshot may still read. A
    /// checkpoint must not hand any of them out.
    pub(crate) fn pages_in_force(&self) -> HashSet<u64> {
        self.pins.in_force()
    }

    /// Set the tx_counter to `max` (used on load to restore from persisted state).
    pub(crate) fn restore_tx_counter_from(&self, max: u64) {
        self.tx_counter.store(max, Ordering::SeqCst);
    }

    /// Set the committed reader of generation `generation`, keeping the
    /// pending store. Called by `PersistentFactStorage` after open and
    /// migration, where the pending facts are not in `reader`.
    pub(crate) fn set_committed(
        &self,
        reader: Arc<dyn crate::storage::CommittedReader>,
        generation: u64,
    ) {
        let mut d = self.data.write().unwrap_or_else(|e| e.into_inner());
        d.committed = Some(reader);
        d.generation = generation;
    }

    /// Publish a checkpoint: `reader` (generation `generation`) now holds the
    /// first `checkpointed` pending facts, and a new pending store replaces the
    /// old one, all under one write lock, so no read sees a checkpointed fact
    /// twice (#473 spec §4.1). The old store is left intact for readers that
    /// hold it. `freed` (pages the previous generation referenced and this one
    /// does not) stays in quarantine while an older generation is pinned.
    ///
    /// Facts appended after the checkpoint read the pending store (positions
    /// `checkpointed..`) move to the new store, so none is lost. The database's
    /// write lock keeps that range empty today; this does not depend on it.
    pub(crate) fn publish(
        &self,
        reader: Arc<dyn crate::storage::CommittedReader>,
        generation: u64,
        checkpointed: usize,
        freed: Vec<u64>,
    ) {
        let mut d = self.data.write().unwrap_or_else(|e| e.into_inner());
        self.pins.record(generation, freed);
        let pending = PendingStore::new();
        {
            let old = d.pending.read().unwrap_or_else(|e| e.into_inner());
            let mut new = pending.write().unwrap_or_else(|e| e.into_inner());
            for fact in old.facts.get(checkpointed..).unwrap_or(&[]) {
                new.push(fact.clone());
            }
        }
        d.committed = Some(reader);
        d.generation = generation;
        d.pending = pending;
    }

    /// Generation of the committed reader; 0 while there is none.
    #[cfg(test)]
    pub(crate) fn generation(&self) -> u64 {
        self.data
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    /// Returns (eavt_len, aevt_len) for the pending indexes (tests).
    #[cfg(test)]
    pub(crate) fn pending_index_counts(&self) -> (usize, usize) {
        let d = self.data.read().unwrap_or_else(|e| e.into_inner());
        let p = d.pending.read().unwrap_or_else(|e| e.into_inner());
        (p.indexes.eavt.len(), p.indexes.aevt.len())
    }
}

/// Apply transaction-time snapshot semantics to a batch of facts.
///
/// Used by `Snapshot::facts_as_of`.
#[cfg(test)]
pub(crate) fn filter_facts_as_of(facts: Vec<Fact>, as_of: &AsOf) -> Vec<Fact> {
    facts
        .into_iter()
        .filter(|f| match as_of {
            AsOf::Counter(n) => f.tx_count <= *n,
            AsOf::Timestamp(t) => f.tx_id <= u64::try_from(*t).unwrap_or(0),
            AsOf::Slot(_) => false,
        })
        .collect()
}

/// Compute the net-asserted view of a fact set.
///
/// For each unique `(entity, attribute, value)` triple (#435):
/// 1. Find its latest assertion by `tx_count` and its latest retraction.
/// 2. If the assertion is newer than the retraction, keep that transaction's
///    assertion of the triple; otherwise keep nothing.
///
/// At a given transaction time a triple has exactly one current valid-time
/// window: a later assertion replaces the window of an earlier one, which stays
/// visible through `:as-of` of the earlier transaction. Closing, extending or
/// reopening a window is a `transact` of the same triple with the new bounds;
/// a retraction withdraws the triple.
///
/// Writes reject two windows of one triple in one transaction
/// ([`check_one_window_per_triple`]). Records written before that check may
/// still hold them; all of that transaction's windows are kept then, once each.
///
/// Uses [`encode_value`] for the value key to handle floating-point edge cases
/// (NaN canonicalisation, ±0.0 disambiguation) consistently with the rest of
/// the storage layer.
///
/// Pending scans in the engine and fact-level reads in tests use these
/// retraction rules. For pending scans, committed keys determine whether
/// their facts are net assertions (#379).
///
/// # Implementation note
///
/// Hot path for a query's pending facts (#323). Each value is encoded once;
/// the group maps borrow `(entity, attribute, value_bytes)` from the input
/// instead of cloning them. They keep std's randomly keyed hasher on purpose:
/// values are often untrusted text (agent memory), and a fixed-seed fast hash
/// would let crafted colliding values make every query quadratic. `latest`
/// stores the index and `tx_count` of the first latest assertion per triple,
/// and whether another assertion ties with it; only tied triples take a second
/// pass. Survivors are moved out of `facts` at the end, preserving input order.
///
/// Idempotent under duplicated input records (a duplicate assertion is kept
/// once per window; a duplicate retraction leaves the max unchanged).
pub(crate) fn net_asserted_facts(facts: Vec<Fact>) -> Vec<Fact> {
    use std::collections::{HashMap, HashSet};

    if facts.len() <= 1 {
        return facts
            .into_iter()
            .filter(|f| f.asserted && f.tx_count > 0)
            .collect();
    }

    type EavKey<'a> = (&'a EntityId, &'a str, &'a [u8]);
    type WindowKey<'a> = (&'a EntityId, &'a str, &'a [u8], i64, i64);

    /// The first latest assertion of a triple.
    struct Latest {
        idx: usize,
        tx_count: u64,
        tied: bool,
    }

    let encoded: Vec<Vec<u8>> = facts.iter().map(|f| encode_value(&f.value)).collect();
    let mut keep = vec![false; facts.len()];

    {
        let mut max_retract_tx: HashMap<EavKey<'_>, u64> = HashMap::new();
        let mut latest: HashMap<EavKey<'_>, Latest> = HashMap::new();

        for (idx, (fact, value_bytes)) in facts.iter().zip(encoded.iter()).enumerate() {
            let key = (
                &fact.entity,
                fact.attribute.as_str(),
                value_bytes.as_slice(),
            );
            if fact.asserted {
                latest
                    .entry(key)
                    .and_modify(|winner| {
                        if fact.tx_count > winner.tx_count {
                            *winner = Latest {
                                idx,
                                tx_count: fact.tx_count,
                                tied: false,
                            };
                        } else if fact.tx_count == winner.tx_count {
                            winner.tied = true;
                        }
                    })
                    .or_insert(Latest {
                        idx,
                        tx_count: fact.tx_count,
                        tied: false,
                    });
            } else {
                max_retract_tx
                    .entry(key)
                    .and_modify(|max_tx| *max_tx = (*max_tx).max(fact.tx_count))
                    .or_insert(fact.tx_count);
            }
        }

        let mut any_tied = false;
        latest.retain(|key, winner| {
            let retract_tx = max_retract_tx.get(key).copied().unwrap_or(0);
            if winner.tx_count <= retract_tx {
                return false;
            }
            if winner.tied {
                any_tied = true;
                return true;
            }
            if let Some(slot) = keep.get_mut(winner.idx) {
                *slot = true;
            }
            false
        });

        // Tied triples (several records of the latest transaction): keep each
        // window of that transaction once.
        if any_tied {
            let mut seen: HashSet<WindowKey<'_>> = HashSet::new();
            for (idx, (fact, value_bytes)) in facts.iter().zip(encoded.iter()).enumerate() {
                let key = (
                    &fact.entity,
                    fact.attribute.as_str(),
                    value_bytes.as_slice(),
                );
                if fact.asserted
                    && latest
                        .get(&key)
                        .is_some_and(|winner| winner.tx_count == fact.tx_count)
                    && seen.insert((key.0, key.1, key.2, fact.valid_from, fact.valid_to))
                    && let Some(slot) = keep.get_mut(idx)
                {
                    *slot = true;
                }
            }
        }
    }

    facts
        .into_iter()
        .zip(keep)
        .filter_map(|(fact, kept)| kept.then_some(fact))
        .collect()
}

/// Reject a transaction's facts if they assert one `(entity, attribute, value)`
/// with two different valid-time windows (API-011, #435): that transaction
/// would hold no single latest window for the triple. Run on stamped facts,
/// before anything is written. Identical repeats are allowed.
pub(crate) fn check_one_window_per_triple(facts: &[Fact]) -> Result<()> {
    use std::collections::HashMap;
    let mut windows: HashMap<(&EntityId, &str, Vec<u8>), (i64, i64)> =
        HashMap::with_capacity(facts.iter().filter(|f| f.asserted).count());
    for fact in facts.iter().filter(|f| f.asserted) {
        let window = (fact.valid_from, fact.valid_to);
        let key = (
            &fact.entity,
            fact.attribute.as_str(),
            encode_value(&fact.value),
        );
        if windows
            .insert(key, window)
            .is_some_and(|prev| prev != window)
        {
            bail_coded!(ErrorCode::Api011, fact.attribute);
        }
    }
    Ok(())
}

/// Reject a transaction's facts if an assertion's valid-time window ends at or
/// before it starts (API-019, #436). A `valid_from` still holding
/// `VALID_FROM_USE_TX_TIME` is checked as `tx_id`, the transaction time it
/// will be stamped with. Run before anything is written.
pub(crate) fn check_valid_windows(facts: &[Fact], tx_id: TxId) -> Result<()> {
    let tx_time = i64::try_from(tx_id).unwrap_or(i64::MAX);
    for fact in facts.iter().filter(|f| f.asserted) {
        let valid_from = if fact.valid_from == crate::db::VALID_FROM_USE_TX_TIME {
            tx_time
        } else {
            fact.valid_from
        };
        if fact.valid_to <= valid_from {
            bail_coded!(ErrorCode::Api019, fact.attribute);
        }
    }
    Ok(())
}

/// The pending fact at `pos`, as indexed by `PendingStore::indexes`.
fn pending_fact(p: &PendingStore, pos: usize) -> Result<Fact> {
    #[cfg(any(test, feature = "test-hooks"))]
    crate::incoming::enumerated_many(1);
    p.facts
        .get(pos)
        .cloned()
        .ok_or_else(|| err_coded!(ErrorCode::Int045, pos))
}

impl FactStorage {
    /// [`Snapshot::live_facts_of_scans`] for one scan of a new snapshot (tests).
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn get_live_facts(
        &self,
        scan: crate::storage::Scan<'_>,
        as_of: Option<u64>,
    ) -> Result<Vec<Fact>> {
        self.snapshot()?.live_facts_of_scans(&[scan], as_of)
    }
}

/// The pending facts of `scan` in `view` that `bound` keeps, appended to
/// `facts`.
fn pending_facts_of_scan(
    view: &PendingView<'_>,
    scan: crate::storage::Scan<'_>,
    bound: &TxBound,
    facts: &mut Vec<Fact>,
) -> Result<()> {
    use crate::storage::Scan;
    use crate::storage::index::{AevtKey, EavtKey};
    use std::ops::Bound::Included;
    let mut push = |pos: usize| -> Result<()> {
        let f = view.fact(pos)?;
        if bound.keeps_fact(&f) {
            facts.push(f);
            crate::query::engine::temporary(view.work, "temporary_records", facts.len());
        }
        Ok(())
    };
    match scan {
        Scan::All => {
            for pos in 0..view.total() {
                push(pos)?;
            }
        }
        Scan::Entity(entity) => {
            for entry in view.eavt(Included(&EavtKey::entity_start(*entity)), scan) {
                let (_, pos) = entry?;
                push(pos)?;
            }
        }
        Scan::EntityAttribute(entity, attribute) => {
            let start = EavtKey::entity_attribute_start(*entity, attribute);
            for entry in view.eavt(Included(&start), scan) {
                let (_, pos) = entry?;
                push(pos)?;
            }
        }
        Scan::Attribute(attribute) => {
            for entry in view.aevt(Included(&AevtKey::attribute_start(attribute)), scan) {
                let (_, pos) = entry?;
                push(pos)?;
            }
        }
    }
    Ok(())
}

impl FactStorage {
    /// History read (every record); tests compare it with live reads and models.
    #[cfg(test)]
    /// Get all facts for a specific entity (index-driven).
    pub(crate) fn get_facts_by_entity(&self, entity_id: &EntityId) -> Result<Vec<Fact>> {
        use crate::storage::index::EavtKey;
        let d = self.data.read().unwrap_or_else(|e| e.into_inner());
        let p = d.pending.read().unwrap_or_else(|e| e.into_inner());
        let mut facts = Vec::new();
        for (key, &pos) in p.indexes.eavt.range(EavtKey::entity_start(*entity_id)..) {
            if key.entity != *entity_id {
                break;
            }
            facts.push(pending_fact(&p, pos)?);
        }
        if let Some(reader) = &d.committed {
            facts.extend(reader.facts_for_entity(entity_id)?);
        }
        Ok(facts)
    }

    /// History read (every record); tests compare it with live reads and models.
    #[cfg(test)]
    /// Get every stored record for one `(entity, attribute)` pair (index-driven, #323).
    ///
    /// Reads only that pair's EAVT range, so other attributes of the same entity
    /// (including prefix siblings such as `:ab` for `:a`) and their version
    /// history are never read.
    pub(crate) fn get_facts_by_entity_attribute_indexed(
        &self,
        entity_id: &EntityId,
        attribute: &Attribute,
    ) -> Result<Vec<Fact>> {
        use crate::storage::index::EavtKey;
        let d = self.data.read().unwrap_or_else(|e| e.into_inner());
        let p = d.pending.read().unwrap_or_else(|e| e.into_inner());
        let start = EavtKey::entity_attribute_start(*entity_id, attribute);
        let mut facts = Vec::new();
        for (key, &pos) in p.indexes.eavt.range(start..) {
            if key.entity != *entity_id || key.attribute != *attribute {
                break;
            }
            facts.push(pending_fact(&p, pos)?);
        }
        if let Some(reader) = &d.committed {
            facts.extend(reader.facts_for_entity_attribute(entity_id, attribute)?);
        }
        Ok(facts)
    }

    /// History read (every record); tests compare it with live reads and models.
    #[cfg(test)]
    /// Get all facts for a specific attribute (index-driven).
    pub(crate) fn get_facts_by_attribute(&self, attribute: &Attribute) -> Result<Vec<Fact>> {
        use crate::storage::index::AevtKey;
        let d = self.data.read().unwrap_or_else(|e| e.into_inner());
        let p = d.pending.read().unwrap_or_else(|e| e.into_inner());
        let mut facts = Vec::new();
        for (key, &pos) in p.indexes.aevt.range(AevtKey::attribute_start(attribute)..) {
            if key.attribute != *attribute {
                break;
            }
            facts.push(pending_fact(&p, pos)?);
        }
        if let Some(reader) = &d.committed {
            facts.extend(reader.facts_for_attribute(attribute)?);
        }
        Ok(facts)
    }
}

/// Test-only helpers on FactStorage: for use in tests, not the production query path.
#[cfg(test)]
impl FactStorage {
    /// Get all facts for a specific entity and attribute.
    ///
    /// Note: uses a full scan via `get_all_facts()` rather than an index-driven range scan.
    /// For index-driven lookups, use `get_facts_by_entity` and filter by attribute in the caller.
    pub(crate) fn get_facts_by_entity_attribute(
        &self,
        entity_id: &EntityId,
        attribute: &Attribute,
    ) -> Result<Vec<Fact>> {
        let all = self.get_all_facts()?;
        Ok(all
            .into_iter()
            .filter(|f| &f.entity == entity_id && &f.attribute == attribute)
            .collect())
    }
    /// Return all asserted facts valid at the given timestamp.
    ///
    /// A fact is valid at `ts` when `valid_from <= ts < valid_to` and it is asserted.
    pub(crate) fn get_facts_valid_at(&self, ts: i64) -> Result<Vec<Fact>> {
        let all = self.get_all_facts()?;
        let filtered = all
            .into_iter()
            .filter(|f| f.is_asserted() && f.valid_from <= ts && ts < f.valid_to)
            .collect();
        Ok(filtered)
    }

    /// Get the current value for an entity-attribute pair (test use only).
    pub(crate) fn get_current_value(
        &self,
        entity_id: &EntityId,
        attribute: &Attribute,
    ) -> Result<Option<Value>> {
        let relevant_facts = self.get_facts_by_entity_attribute(entity_id, attribute)?;
        let mut net = net_asserted_facts(relevant_facts);
        net.sort_by_key(|f| std::cmp::Reverse(f.tx_count));
        Ok(net.first().map(|f| f.value.clone()))
    }

    /// Get the count of all facts in storage (committed + pending). Test use only.
    pub(crate) fn fact_count(&self) -> usize {
        let d = self.data.read().unwrap();
        let committed_count = d
            .committed
            .as_ref()
            .and_then(|r| r.all_facts().ok())
            .map(|v| v.len())
            .unwrap_or(0);
        committed_count + d.pending.read().unwrap().facts.len()
    }

    /// Get the count of currently asserted facts. Test use only.
    pub(crate) fn asserted_fact_count(&self) -> usize {
        self.get_asserted_facts().map(|v| v.len()).unwrap_or(0)
    }

    /// Returns (eavt_len, aevt_len). Test use only.
    pub(crate) fn index_counts(&self) -> (usize, usize) {
        self.pending_index_counts()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn incoming_refs_query_snapshot_skips_target_index() {
        let target = EntityId::from_u128(9);
        let facts = vec![Fact::new(
            EntityId::from_u128(1),
            ":a".into(),
            Value::Ref(target),
            1,
        )];
        let storage = FactStorage::new();
        let snapshot = storage
            .snapshot()
            .unwrap()
            .with_staged(StagedStore::of(facts));
        assert_eq!(snapshot.pending_len(), 1);
        assert_eq!(snapshot.pending_attribute_count(":a", None, 10).unwrap(), 1);
    }

    #[test]
    fn incoming_refs_pending_extend_work_is_counted() {
        let facts = vec![Fact::new(
            EntityId::from_u128(1),
            ":n".into(),
            Value::Integer(1),
            1,
        )];
        let mut store = PendingStore::empty(0);
        crate::incoming::enumeration();
        store.extend(facts);
        assert!(
            crate::incoming::enumeration().0 >= 1,
            "non-ref indexing is work too"
        );
    }

    use super::*;

    fn fact_at(i: u128, tx_count: u64, tx_id: u64) -> Fact {
        Fact {
            entity: uuid::Uuid::from_u128(i + 1),
            attribute: ":t/n".to_string(),
            value: Value::Integer(i as i64),
            tx_id,
            tx_count,
            valid_from: 0,
            valid_to: VALID_TIME_FOREVER,
            asserted: true,
        }
    }

    /// `first_irregular` is the first fact whose `tx_count` or `tx_id` falls,
    /// or whose `tx_id` differs within one `tx_count` (#551), under `push`,
    /// `extend` and `of`; a skipped duplicate does not count.
    #[test]
    fn first_irregular_marks_the_first_out_of_order_fact() {
        let regular = [(1, 100), (1, 100), (2, 100), (3, 300), (5, 400)];
        let cases: [(&[(u64, u64)], usize); 6] = [
            (&regular, usize::MAX),
            (&[(1, 100), (2, 90)], 1),
            (&[(1, 100), (2, 200), (1, 200)], 2),
            // Two `tx_id`s in one `tx_count`: a read-only v7 open.
            (&[(1, 100), (2, 200), (2, 210), (3, 300)], 2),
            (&[(2, 200), (2, 200), (3, 150), (1, 50)], 2),
            (&[], usize::MAX),
        ];
        for (txs, want) in cases {
            let facts: Vec<Fact> = txs
                .iter()
                .enumerate()
                .map(|(i, &(c, t))| fact_at(i as u128, c, t))
                .collect();
            let mut pushed = PendingStore::empty(0);
            for f in facts.clone() {
                pushed.push(f);
            }
            assert_eq!(pushed.first_irregular, want, "push");
            assert_eq!(PendingStore::of(facts.clone()).first_irregular, want, "of");
            for split in 0..=facts.len() {
                let mut extended = PendingStore::empty(0);
                extended.extend(facts[..split].to_vec());
                extended.extend(facts[split..].to_vec());
                assert_eq!(extended.first_irregular, want, "extend");
            }
        }
        // A duplicate is not appended, so it breaks nothing.
        let mut store = PendingStore::empty(0);
        assert!(store.push(fact_at(0, 2, 200)));
        assert!(!store.push(fact_at(0, 2, 200)));
        assert!(store.push(fact_at(1, 3, 300)));
        assert_eq!(store.first_irregular, usize::MAX);
        // Once marked, it stays at the first break.
        assert!(store.push(fact_at(2, 1, 100)));
        assert!(store.push(fact_at(3, 0, 0)));
        assert_eq!(store.first_irregular, 2);
    }

    #[test]
    fn test_fact_storage_transact() {
        use uuid::Uuid;

        let storage = FactStorage::new();
        let alice = Uuid::new_v4();

        // Transact facts
        let tx_id = storage
            .transact(
                vec![
                    (
                        alice,
                        ":person/name".to_string(),
                        Value::String("Alice".to_string()),
                    ),
                    (alice, ":person/age".to_string(), Value::Integer(30)),
                ],
                None,
            )
            .unwrap();

        // Verify facts were stored
        assert_eq!(storage.fact_count(), 2);
        assert_eq!(storage.asserted_fact_count(), 2);

        // Verify all facts have same tx_id
        let facts = storage.get_facts_by_entity(&alice).unwrap();
        assert_eq!(facts.len(), 2);
        assert!(facts.iter().all(|f| f.tx_id == tx_id));
        assert!(facts.iter().all(|f| f.is_asserted()));
    }

    #[test]
    fn test_fact_storage_retract() {
        use uuid::Uuid;

        let storage = FactStorage::new();
        let alice = Uuid::new_v4();

        // Assert a fact
        let _tx1 = storage
            .transact(
                vec![(
                    alice,
                    ":person/name".to_string(),
                    Value::String("Alice".to_string()),
                )],
                None,
            )
            .unwrap();

        std::thread::sleep(std::time::Duration::from_millis(2));

        // Retract the fact
        let (tx2, _) = storage
            .retract(vec![(
                alice,
                ":person/name".to_string(),
                Value::String("Alice".to_string()),
            )])
            .unwrap();

        // Both facts exist in storage (assertion + retraction)
        assert_eq!(storage.fact_count(), 2);
        // But only 1 is asserted
        assert_eq!(storage.asserted_fact_count(), 1);

        let facts = storage.get_facts_by_entity(&alice).unwrap();
        assert_eq!(facts.len(), 2);

        // Find the retraction
        let retraction = facts.iter().find(|f| f.tx_id == tx2).unwrap();
        assert!(retraction.is_retracted());
    }

    #[test]
    fn test_fact_storage_get_by_entity() {
        use uuid::Uuid;

        let storage = FactStorage::new();
        let alice = Uuid::new_v4();
        let bob = Uuid::new_v4();

        storage
            .transact(
                vec![
                    (
                        alice,
                        ":person/name".to_string(),
                        Value::String("Alice".to_string()),
                    ),
                    (
                        bob,
                        ":person/name".to_string(),
                        Value::String("Bob".to_string()),
                    ),
                ],
                None,
            )
            .unwrap();

        let alice_facts = storage.get_facts_by_entity(&alice).unwrap();
        assert_eq!(alice_facts.len(), 1);
        assert_eq!(alice_facts[0].value, Value::String("Alice".to_string()));

        let bob_facts = storage.get_facts_by_entity(&bob).unwrap();
        assert_eq!(bob_facts.len(), 1);
        assert_eq!(bob_facts[0].value, Value::String("Bob".to_string()));
    }

    #[test]
    fn test_fact_storage_get_by_attribute() {
        use uuid::Uuid;

        let storage = FactStorage::new();
        let alice = Uuid::new_v4();
        let bob = Uuid::new_v4();

        storage
            .transact(
                vec![
                    (
                        alice,
                        ":person/name".to_string(),
                        Value::String("Alice".to_string()),
                    ),
                    (alice, ":person/age".to_string(), Value::Integer(30)),
                    (
                        bob,
                        ":person/name".to_string(),
                        Value::String("Bob".to_string()),
                    ),
                ],
                None,
            )
            .unwrap();

        // Get all :person/name facts
        let name_facts = storage
            .get_facts_by_attribute(&":person/name".to_string())
            .unwrap();
        assert_eq!(name_facts.len(), 2);

        // Get all :person/age facts
        let age_facts = storage
            .get_facts_by_attribute(&":person/age".to_string())
            .unwrap();
        assert_eq!(age_facts.len(), 1);
    }

    #[test]
    fn test_fact_storage_get_current_value() {
        use uuid::Uuid;

        let storage = FactStorage::new();
        let alice = Uuid::new_v4();

        // Set initial value
        storage
            .transact(
                vec![(
                    alice,
                    ":person/name".to_string(),
                    Value::String("Alice".to_string()),
                )],
                None,
            )
            .unwrap();

        // Update value
        storage
            .transact(
                vec![(
                    alice,
                    ":person/name".to_string(),
                    Value::String("Alice Smith".to_string()),
                )],
                None,
            )
            .unwrap();

        // Current value should be the most recent
        let current = storage
            .get_current_value(&alice, &":person/name".to_string())
            .unwrap();
        assert_eq!(current, Some(Value::String("Alice Smith".to_string())));

        // Retract "Alice Smith" specifically
        storage
            .retract(vec![(
                alice,
                ":person/name".to_string(),
                Value::String("Alice Smith".to_string()),
            )])
            .unwrap();

        // "Alice Smith" was retracted, but "Alice" is still asserted (value-level
        // retraction semantics: each distinct value is tracked independently).
        // get_current_value returns the highest-tx_count surviving asserted fact.
        let current = storage
            .get_current_value(&alice, &":person/name".to_string())
            .unwrap();
        assert_eq!(current, Some(Value::String("Alice".to_string())));

        // Now retract "Alice" as well — the attribute should have no asserted value.
        storage
            .retract(vec![(
                alice,
                ":person/name".to_string(),
                Value::String("Alice".to_string()),
            )])
            .unwrap();

        let current = storage
            .get_current_value(&alice, &":person/name".to_string())
            .unwrap();
        assert_eq!(current, None);
    }

    #[test]
    fn test_fact_storage_entity_references() {
        use uuid::Uuid;

        let storage = FactStorage::new();
        let alice = Uuid::new_v4();
        let bob = Uuid::new_v4();

        // Alice is friends with Bob (using Ref)
        storage
            .transact(
                vec![
                    (
                        alice,
                        ":person/name".to_string(),
                        Value::String("Alice".to_string()),
                    ),
                    (alice, ":friend".to_string(), Value::Ref(bob)),
                    (
                        bob,
                        ":person/name".to_string(),
                        Value::String("Bob".to_string()),
                    ),
                ],
                None,
            )
            .unwrap();

        // Get friendship
        let friendship_facts = storage
            .get_facts_by_entity_attribute(&alice, &":friend".to_string())
            .unwrap();
        assert_eq!(friendship_facts.len(), 1);
        assert_eq!(friendship_facts[0].value.as_ref(), Some(bob));
    }

    #[test]
    fn test_fact_storage_history_tracking() {
        use uuid::Uuid;

        let storage = FactStorage::new();
        let alice = Uuid::new_v4();

        // Create multiple versions over time
        let tx1 = storage
            .transact(
                vec![(alice, ":person/age".to_string(), Value::Integer(30))],
                None,
            )
            .unwrap();

        std::thread::sleep(std::time::Duration::from_millis(2));

        let tx2 = storage
            .transact(
                vec![(alice, ":person/age".to_string(), Value::Integer(31))],
                None,
            )
            .unwrap();

        std::thread::sleep(std::time::Duration::from_millis(2));

        let tx3 = storage
            .transact(
                vec![(alice, ":person/age".to_string(), Value::Integer(32))],
                None,
            )
            .unwrap();

        // All versions are in history
        let history = storage
            .get_facts_by_entity_attribute(&alice, &":person/age".to_string())
            .unwrap();
        assert_eq!(history.len(), 3);

        // TxIds should be increasing (chronological)
        assert!(tx1 < tx2);
        assert!(tx2 < tx3);

        // Current value should be most recent
        let current = storage
            .get_current_value(&alice, &":person/age".to_string())
            .unwrap();
        assert_eq!(current, Some(Value::Integer(32)));
    }

    #[test]
    fn test_fact_storage_batch_transact() {
        use uuid::Uuid;

        let storage = FactStorage::new();
        let alice = Uuid::new_v4();

        // Transact multiple facts at once
        let tx_id = storage
            .transact(
                vec![
                    (
                        alice,
                        ":person/name".to_string(),
                        Value::String("Alice".to_string()),
                    ),
                    (alice, ":person/age".to_string(), Value::Integer(30)),
                    (
                        alice,
                        ":person/email".to_string(),
                        Value::String("alice@example.com".to_string()),
                    ),
                ],
                None,
            )
            .unwrap();

        // All facts should have same tx_id (atomic batch)
        let facts = storage.get_facts_by_entity(&alice).unwrap();
        assert_eq!(facts.len(), 3);
        assert!(facts.iter().all(|f| f.tx_id == tx_id));
    }

    // =========================================================================
    // Phase 4: tx_counter, load_fact, temporal query tests
    // =========================================================================

    #[test]
    fn test_tx_count_increments_per_call() {
        use uuid::Uuid;

        let storage = FactStorage::new();
        let alice = Uuid::new_v4();

        storage
            .transact(
                vec![(
                    alice,
                    ":person/name".to_string(),
                    Value::String("Alice".to_string()),
                )],
                None,
            )
            .unwrap();

        std::thread::sleep(std::time::Duration::from_millis(2));

        storage
            .transact(
                vec![(alice, ":person/age".to_string(), Value::Integer(30))],
                None,
            )
            .unwrap();

        let facts = storage.get_all_facts().unwrap();
        let name_fact = facts
            .iter()
            .find(|f| f.attribute == ":person/name")
            .unwrap();
        let age_fact = facts.iter().find(|f| f.attribute == ":person/age").unwrap();

        assert_eq!(name_fact.tx_count, 1);
        assert_eq!(age_fact.tx_count, 2);
    }

    #[test]
    fn test_batch_facts_share_tx_count() {
        use uuid::Uuid;

        let storage = FactStorage::new();
        let alice = Uuid::new_v4();

        storage
            .transact(
                vec![
                    (
                        alice,
                        ":person/name".to_string(),
                        Value::String("Alice".to_string()),
                    ),
                    (alice, ":person/age".to_string(), Value::Integer(30)),
                ],
                None,
            )
            .unwrap();

        let facts = storage.get_all_facts().unwrap();
        assert!(facts.iter().all(|f| f.tx_count == 1));
    }

    #[test]
    fn test_load_fact_preserves_tx_id_and_tx_count() {
        use uuid::Uuid;

        let storage = FactStorage::new();
        let entity = Uuid::new_v4();

        let original_fact = Fact::with_valid_time(
            entity,
            ":person/name".to_string(),
            Value::String("Alice".to_string()),
            12345_u64, // original tx_id
            7,         // original tx_count
            12345_i64,
            VALID_TIME_FOREVER,
        );

        storage.load_fact(original_fact.clone()).unwrap();

        let facts = storage.get_all_facts().unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].tx_id, 12345);
        assert_eq!(facts[0].tx_count, 7);
    }

    #[test]
    fn test_get_facts_as_of_counter() {
        use crate::query::datalog::types::AsOf;
        use uuid::Uuid;

        let storage = FactStorage::new();
        let alice = Uuid::new_v4();

        // tx_count = 1
        storage
            .transact(
                vec![(
                    alice,
                    ":person/name".to_string(),
                    Value::String("Alice".to_string()),
                )],
                None,
            )
            .unwrap();

        std::thread::sleep(std::time::Duration::from_millis(2));

        // tx_count = 2
        storage
            .transact(
                vec![(alice, ":person/age".to_string(), Value::Integer(30))],
                None,
            )
            .unwrap();

        // as-of tx 1: only name fact visible
        let snapshot = storage.get_facts_as_of(&AsOf::Counter(1)).unwrap();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].attribute, ":person/name");
    }

    #[test]
    fn test_get_facts_valid_at() {
        use uuid::Uuid;

        let storage = FactStorage::new();
        let alice = Uuid::new_v4();

        let opts = TransactOptions::new(
            Some(1672531200000_i64), // 2023-01-01
            Some(1685577600000_i64), // 2023-06-01
        );

        storage
            .transact(
                vec![(
                    alice,
                    ":employment/status".to_string(),
                    Value::Keyword(":active".to_string()),
                )],
                Some(opts),
            )
            .unwrap();

        // Valid on 2023-03-01 (inside range)
        let inside = storage.get_facts_valid_at(1677628800000_i64).unwrap();
        assert_eq!(inside.len(), 1);

        // Valid on 2024-01-01 (outside range)
        let outside = storage.get_facts_valid_at(1704067200000_i64).unwrap();
        assert_eq!(outside.len(), 0);
    }

    #[test]
    fn test_tx_counter_restored_after_load_fact() {
        use uuid::Uuid;

        let storage = FactStorage::new();
        let entity = Uuid::new_v4();

        // Load a fact with tx_count = 5 (simulating migration/load)
        let fact = Fact::with_valid_time(
            entity,
            ":a".to_string(),
            Value::Integer(1),
            1000,
            5,
            1000_i64,
            VALID_TIME_FOREVER,
        );
        storage.load_fact(fact).unwrap();
        storage.restore_tx_counter().unwrap();

        // Next transact should get tx_count = 6
        storage
            .transact(vec![(entity, ":b".to_string(), Value::Integer(2))], None)
            .unwrap();

        let facts = storage.get_all_facts().unwrap();
        let b_fact = facts.iter().find(|f| f.attribute == ":b").unwrap();
        assert_eq!(b_fact.tx_count, 6);
    }

    // =========================================================================
    // Phase 5: current_tx_count, allocate_tx_count helpers
    // =========================================================================

    #[test]
    fn test_current_tx_count_starts_at_zero() {
        let storage = FactStorage::new();
        assert_eq!(storage.current_tx_count(), 0);
    }

    #[test]
    fn test_current_tx_count_reflects_transacts() {
        use uuid::Uuid;

        let storage = FactStorage::new();
        let alice = Uuid::new_v4();
        storage
            .transact(
                vec![(
                    alice,
                    ":name".to_string(),
                    Value::String("Alice".to_string()),
                )],
                None,
            )
            .unwrap();
        assert_eq!(storage.current_tx_count(), 1);
        storage
            .transact(vec![(alice, ":age".to_string(), Value::Integer(30))], None)
            .unwrap();
        assert_eq!(storage.current_tx_count(), 2);
    }

    #[test]
    fn test_allocate_tx_count_increments() {
        let storage = FactStorage::new();
        let c1 = storage.allocate_tx_count();
        let c2 = storage.allocate_tx_count();
        assert_eq!(c1, 1);
        assert_eq!(c2, 2);
        assert_eq!(storage.current_tx_count(), 2);
    }

    // =========================================================================
    // Phase 6.1: index population tests
    // =========================================================================

    #[test]
    fn test_indexes_populated_on_transact() {
        use uuid::Uuid;

        let storage = FactStorage::new();
        let alice = Uuid::new_v4();
        let bob = Uuid::new_v4();
        storage
            .transact(
                vec![
                    (
                        alice,
                        ":name".to_string(),
                        Value::String("Alice".to_string()),
                    ),
                    (alice, ":friend".to_string(), Value::Ref(bob)),
                ],
                None,
            )
            .unwrap();
        let (eavt, aevt) = storage.index_counts();
        assert_eq!(eavt, 2);
        assert_eq!(aevt, 2);
    }

    #[test]
    fn test_load_fact_populates_indexes() {
        use uuid::Uuid;

        let storage = FactStorage::new();
        let e = Uuid::new_v4();
        let fact = crate::graph::types::Fact::with_valid_time(
            e,
            ":name".to_string(),
            Value::String("Test".to_string()),
            0,
            1,
            0,
            crate::graph::types::VALID_TIME_FOREVER,
        );
        storage.load_fact(fact).unwrap();
        storage.restore_tx_counter().unwrap();
        let (eavt, _) = storage.index_counts();
        assert_eq!(eavt, 1);
    }

    // =========================================================================
    // Committed reader integration
    // =========================================================================

    /// A committed reader over a fixed fact list, answering by filtering.
    struct MockReader(Vec<Fact>);

    impl crate::storage::CommittedReader for MockReader {
        fn all_facts(&self) -> anyhow::Result<Vec<Fact>> {
            Ok(self.0.clone())
        }
        fn facts_for_entity(&self, e: &EntityId) -> anyhow::Result<Vec<Fact>> {
            Ok(self.0.iter().filter(|f| f.entity == *e).cloned().collect())
        }
        fn facts_for_entity_attribute(&self, e: &EntityId, a: &str) -> anyhow::Result<Vec<Fact>> {
            Ok(self
                .0
                .iter()
                .filter(|f| f.entity == *e && f.attribute == a)
                .cloned()
                .collect())
        }
        fn facts_for_attribute(&self, a: &str) -> anyhow::Result<Vec<Fact>> {
            Ok(self
                .0
                .iter()
                .filter(|f| f.attribute == a)
                .cloned()
                .collect())
        }
    }

    #[test]
    fn incoming_refs_default_reader_returns_int019_without_visiting() {
        use crate::storage::CommittedReader;

        let reader = MockReader(Vec::new());
        let mut visited = false;
        let err = reader
            .incoming_ref_records(uuid::Uuid::from_u128(1), 1, &mut |_, _, _, _| {
                visited = true;
            })
            .unwrap_err();

        assert_eq!(crate::error::MinigrafError::from(err).code(), "INT-019");
        assert!(!visited, "unsupported reader must not call the visitor");
    }

    #[test]
    fn committed_and_pending_facts_combine_in_every_lookup() {
        let (e, other) = (uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2));
        let committed = vec![
            Fact::with_valid_time(
                e,
                ":a".into(),
                Value::Integer(1),
                10,
                1,
                0,
                crate::graph::types::VALID_TIME_FOREVER,
            ),
            Fact::with_valid_time(
                e,
                ":b".into(),
                Value::Integer(2),
                10,
                1,
                0,
                crate::graph::types::VALID_TIME_FOREVER,
            ),
            Fact::with_valid_time(
                other,
                ":a".into(),
                Value::Integer(3),
                10,
                1,
                0,
                crate::graph::types::VALID_TIME_FOREVER,
            ),
        ];
        let storage = FactStorage::new();
        storage.set_committed(std::sync::Arc::new(MockReader(committed)), 1);
        storage
            .transact(vec![(e, ":a".to_string(), Value::Integer(4))], None)
            .unwrap();
        assert_eq!(storage.get_all_facts().unwrap().len(), 4);
        assert_eq!(storage.get_facts_by_entity(&e).unwrap().len(), 3);
        let ea = storage
            .get_facts_by_entity_attribute_indexed(&e, &":a".to_string())
            .unwrap();
        assert_eq!(ea.len(), 2, "one committed and one pending :a for e");
        assert!(ea.iter().all(|f| f.entity == e && f.attribute == ":a"));
        assert_eq!(
            storage
                .get_facts_by_attribute(&":a".to_string())
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            storage
                .get_facts_by_entity(&uuid::Uuid::from_u128(9))
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn publish_replaces_pending_store_and_reader_together() {
        use uuid::Uuid;
        let storage = FactStorage::new();
        let e = Uuid::new_v4();
        storage
            .transact(
                vec![(e, ":name".to_string(), Value::String("Alice".to_string()))],
                None,
            )
            .unwrap();
        assert_eq!(
            storage.pending_index_counts().0,
            1,
            "one pending EAVT entry"
        );
        let checkpointed = storage.get_pending_facts();

        let n = checkpointed.len();
        storage.publish(
            std::sync::Arc::new(MockReader(checkpointed)),
            2,
            n,
            Vec::new(),
        );
        assert_eq!(storage.generation(), 2);
        assert_eq!(
            storage.pending_index_counts(),
            (0, 0),
            "new pending indexes"
        );
        assert!(storage.get_pending_facts().is_empty(), "new pending store");
        assert_eq!(storage.get_all_facts().unwrap().len(), 1, "fact read once");

        // Appends after the publish land in the new store.
        storage
            .transact(vec![(e, ":age".to_string(), Value::Integer(30))], None)
            .unwrap();
        assert_eq!(storage.get_pending_facts().len(), 1);
        assert_eq!(storage.get_all_facts().unwrap().len(), 2);
    }

    #[test]
    fn publish_keeps_facts_appended_after_the_checkpoint_read() {
        use uuid::Uuid;
        let storage = FactStorage::new();
        let e = Uuid::new_v4();
        storage
            .transact(vec![(e, ":a".to_string(), Value::Integer(1))], None)
            .unwrap();
        let checkpointed = storage.get_pending_facts();
        // A write lands after the checkpoint read the pending facts.
        storage
            .transact(vec![(e, ":a".to_string(), Value::Integer(2))], None)
            .unwrap();

        let n = checkpointed.len();
        storage.publish(
            std::sync::Arc::new(MockReader(checkpointed)),
            2,
            n,
            Vec::new(),
        );
        let pending = storage.get_pending_facts();
        assert_eq!(pending.len(), 1, "late fact carried over");
        assert_eq!(pending[0].value, Value::Integer(2));
        assert_eq!(storage.pending_index_counts(), (1, 1), "and indexed");
        assert_eq!(storage.get_all_facts().unwrap().len(), 2, "each fact once");
    }

    #[test]
    fn set_committed_keeps_pending_store() {
        use uuid::Uuid;
        let storage = FactStorage::new();
        assert_eq!(storage.generation(), 0, "no committed reader yet");
        storage
            .transact(
                vec![(Uuid::new_v4(), ":a".to_string(), Value::Integer(1))],
                None,
            )
            .unwrap();
        storage.set_committed(std::sync::Arc::new(MockReader(Vec::new())), 1);
        assert_eq!(storage.generation(), 1);
        assert_eq!(storage.get_pending_facts().len(), 1, "pending kept");
    }

    #[test]
    fn test_load_fact_prevents_duplicates() {
        use crate::graph::types::Value;

        let storage = FactStorage::new();

        let entity = uuid::Uuid::new_v4();
        let attr = ":test/attr".to_string();
        let value = Value::Integer(42);

        let fact1 = Fact::new(entity, attr.clone(), value.clone(), 1);
        let fact1_key = (entity, attr.clone(), value.clone());

        let fact2 = Fact::new(uuid::Uuid::new_v4(), attr.clone(), value.clone(), 1);

        // Different entities - should load both
        assert!(storage.load_fact(fact1).unwrap());
        assert!(storage.load_fact(fact2).unwrap());

        let count = storage.fact_count();
        assert_eq!(count, 2);

        // Try loading the exact same fact again - should be rejected as duplicate
        let fact1_dup = Fact::new(fact1_key.0, fact1_key.1, fact1_key.2, 1);
        assert!(!storage.load_fact(fact1_dup).unwrap());

        // Count should remain the same
        assert_eq!(storage.fact_count(), 2);
    }

    #[test]
    fn live_facts_of_scans_concatenates_each_scan_in_order() {
        use crate::storage::Scan;
        let storage = FactStorage::new();
        let e = uuid::Uuid::new_v4();
        let x = Fact::new(e, ":t/x".to_string(), Value::Integer(1), 1);
        let y = Fact::new(e, ":t/y".to_string(), Value::Integer(2), 1);
        storage.load_facts(vec![x, y]).unwrap();
        let scans = [
            Scan::Attribute(":t/y"),
            Scan::Attribute(":t/x"),
            Scan::Entity(&e),
        ];
        let attrs: Vec<String> = storage
            .snapshot()
            .unwrap()
            .live_facts_of_scans(&scans, None)
            .unwrap()
            .into_iter()
            .map(|f| f.attribute)
            .collect();
        assert_eq!(attrs, [":t/y", ":t/x", ":t/x", ":t/y"]);
    }

    #[test]
    fn pending_attribute_cost_uses_the_captured_and_staged_prefixes() {
        let storage = FactStorage::new();
        let e = uuid::Uuid::new_v4();
        storage
            .load_facts(vec![
                Fact::new(e, ":a".into(), Value::Integer(1), 1),
                Fact::new(e, ":ab".into(), Value::Integer(2), 1),
            ])
            .unwrap();
        let snap = storage.snapshot().unwrap();
        storage
            .load_facts(vec![Fact::new(e, ":a".into(), Value::Integer(3), 2)])
            .unwrap();
        assert_eq!(snap.pending_attribute_count(":a", None, 10).unwrap(), 1);
        assert_eq!(
            snap.pending_attribute_count(":absent", None, 10).unwrap(),
            0
        );
        let snap = snap.with_staged(StagedStore::of(vec![
            Fact::new(e, ":a".into(), Value::Integer(4), 3),
            Fact::new(e, ":ab".into(), Value::Integer(5), 3),
        ]));
        for (cap, expected) in [(0, 0), (1, 1), (2, 2), (10, 2)] {
            assert_eq!(
                snap.pending_attribute_count(":a", None, cap).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn staged_snapshot_scans_and_ranges_keep_the_captured_prefix() {
        use crate::storage::Scan;

        let storage = FactStorage::new();
        let (e, other) = (EntityId::from_u128(1), EntityId::from_u128(2));
        let a = make_assert(e, ":a", Value::Integer(1), 1, 0, VALID_TIME_FOREVER);
        let b = make_assert(e, ":b", Value::Integer(2), 1, 0, VALID_TIME_FOREVER);
        storage.load_facts(vec![a.clone(), b.clone()]).unwrap();
        let c = make_assert(e, ":a", Value::Integer(3), 2, 0, VALID_TIME_FOREVER);
        let d = make_assert(other, ":a", Value::Integer(4), 2, 0, VALID_TIME_FOREVER);
        let mut staged = vec![c.clone(), d.clone()];
        let mut indexes = StagedIndexes::default();
        let snap = storage
            .snapshot()
            .unwrap()
            .with_staged(indexes.snapshot(&staged, None).unwrap());
        storage.load_fact(fact_at(9, 3, 3)).unwrap();
        staged.push(make_retract(e, ":a", Value::Integer(3), 3));
        indexes.snapshot(&staged, None).unwrap();

        for (from, to, expected) in [
            (
                0,
                usize::MAX,
                vec![a.clone(), b.clone(), c.clone(), d.clone()],
            ),
            (1, 3, vec![b.clone(), c.clone()]),
            (2, 4, vec![c.clone(), d.clone()]),
            (3, usize::MAX, vec![d.clone()]),
            (4, usize::MAX, vec![]),
            (3, 1, vec![]),
        ] {
            assert_eq!(snap.pending_range(from, to).unwrap(), expected);
        }
        for (scan, expected) in [
            (Scan::All, vec![a.clone(), b.clone(), c.clone(), d.clone()]),
            (Scan::Entity(&e), vec![a.clone(), b.clone(), c.clone()]),
            (Scan::EntityAttribute(&e, ":a"), vec![a.clone(), c.clone()]),
            (Scan::Attribute(":a"), vec![a, c, d]),
            (Scan::EntityAttribute(&other, ":b"), vec![]),
            (Scan::Attribute(":absent"), vec![]),
        ] {
            let mut records = snap.pending_records(scan, &TxBound::All).unwrap();
            let mut expected = expected;
            records.sort_by_key(|f| encode_value(&f.value));
            expected.sort_by_key(|f| encode_value(&f.value));
            assert_eq!(records, expected);
            let mut resume = None;
            let mut live = Vec::new();
            while snap
                .pending_live(scan, &TxBound::All, &mut resume, 1, &mut live)
                .unwrap()
            {}
            live.sort_by_key(|f| encode_value(&f.value));
            assert_eq!(live, expected);
            assert!(resume.is_none());
        }
    }

    #[test]
    fn pending_and_staged_reads_propagate_work_exhaustion() {
        use crate::query::work::Work;
        use crate::storage::Scan;

        let f = fact_at(0, 1, 100);
        for staged in [false, true] {
            let storage = FactStorage::new();
            let snap = if staged {
                storage
                    .snapshot()
                    .unwrap()
                    .with_staged(StagedStore::of(vec![f.clone()]))
            } else {
                storage.load_fact(f.clone()).unwrap();
                storage.snapshot().unwrap()
            };
            for scan in [
                Scan::All,
                Scan::Entity(&f.entity),
                Scan::EntityAttribute(&f.entity, &f.attribute),
                Scan::Attribute(&f.attribute),
            ] {
                for cap in [0, 1] {
                    let mut metered = snap.clone();
                    metered.set_work(Some(Arc::new(Work::new(cap)))).unwrap();
                    let mut resume = None;
                    let mut out = Vec::new();
                    let err = metered
                        .pending_live(scan, &TxBound::All, &mut resume, 1, &mut out)
                        .unwrap_err();
                    assert_eq!(crate::MinigrafError::from(err).code(), "QRY-016");
                    assert_eq!(out, Vec::<Fact>::new());
                }
                let mut metered = snap.clone();
                metered.set_work(Some(Arc::new(Work::new(0)))).unwrap();
                let err = metered.pending_records(scan, &TxBound::All).unwrap_err();
                assert_eq!(crate::MinigrafError::from(err).code(), "QRY-016");
                metered.set_work(Some(Arc::new(Work::new(2)))).unwrap();
                assert_eq!(
                    metered.pending_records(scan, &TxBound::All).unwrap(),
                    vec![f.clone()]
                );
            }
            let mut metered = snap;
            metered.set_work(Some(Arc::new(Work::new(0)))).unwrap();
            assert_eq!(
                metered
                    .pending_attribute_count(&f.attribute, None, 0)
                    .unwrap(),
                0
            );
            let err = metered
                .pending_attribute_count(&f.attribute, None, 1)
                .unwrap_err();
            assert_eq!(crate::MinigrafError::from(err).code(), "QRY-016");
        }
    }

    #[test]
    fn staged_fact_lookup_rejects_positions_beyond_its_prefix() {
        let storage = FactStorage::new();
        let pending = fact_at(0, 1, 100);
        let staged = fact_at(1, 2, 200);
        storage.load_fact(pending.clone()).unwrap();
        let snap = storage.snapshot().unwrap();
        let mut indexes = StagedIndexes::default();
        let with_staged = snap.clone().with_staged(
            indexes
                .snapshot(std::slice::from_ref(&staged), None)
                .unwrap(),
        );
        indexes
            .snapshot(&[staged.clone(), fact_at(2, 3, 300)], None)
            .unwrap();
        let p = snap.read_pending().unwrap();
        let view = with_staged.view(&p).unwrap();
        assert_eq!(view.fact(0).unwrap(), pending);
        assert_eq!(view.fact(1).unwrap(), staged);
        for pos in [2, usize::MAX] {
            assert_eq!(
                crate::MinigrafError::from(view.fact(pos).unwrap_err()).code(),
                "INT-045"
            );
        }
        assert_eq!(
            crate::MinigrafError::from(snap.view(&p).unwrap().fact(1).unwrap_err()).code(),
            "INT-045"
        );
    }

    #[test]
    fn staged_timestamp_bounds_keep_the_captured_prefix_when_time_moves_backwards() {
        use crate::storage::Scan;

        for (pending_time, cases) in [
            (
                100,
                [
                    (99, vec![]),
                    (100, vec![1]),
                    (200, vec![1, 2]),
                    (400, vec![1, 2]),
                ],
            ),
            (
                300,
                [
                    (99, vec![]),
                    (200, vec![2]),
                    (300, vec![1, 2]),
                    (400, vec![1, 2]),
                ],
            ),
        ] {
            let storage = FactStorage::new();
            storage.load_fact(fact_at(0, 1, pending_time)).unwrap();
            let mut staged = vec![fact_at(1, 2, 200)];
            let mut indexes = StagedIndexes::default();
            let snap = storage
                .snapshot()
                .unwrap()
                .with_staged(indexes.snapshot(&staged, None).unwrap());
            staged.push(fact_at(2, 3, 400));
            indexes.snapshot(&staged, None).unwrap();
            for (timestamp, expected) in cases {
                let bound = snap.tx_bound(timestamp).unwrap();
                let counts: Vec<_> = snap
                    .pending_records(Scan::All, &bound)
                    .unwrap()
                    .into_iter()
                    .map(|f| f.tx_count)
                    .collect();
                assert_eq!(counts, expected);
            }
        }
    }

    #[test]
    fn snapshot_reads_leave_out_later_appends() {
        use crate::storage::Scan;
        let storage = FactStorage::new();
        let e = uuid::Uuid::new_v4();
        storage
            .load_facts(vec![Fact::new(e, ":t/x".to_string(), Value::Integer(1), 1)])
            .unwrap();
        let snap = storage.snapshot().unwrap();
        storage
            .load_facts(vec![
                Fact::new(e, ":t/x".to_string(), Value::Integer(2), 2),
                Fact::new(e, ":t/y".to_string(), Value::Integer(3), 2),
            ])
            .unwrap();
        for scan in [
            Scan::All,
            Scan::Entity(&e),
            Scan::EntityAttribute(&e, ":t/x"),
            Scan::Attribute(":t/x"),
        ] {
            assert_eq!(snap.live_facts_of_scans(&[scan], None).unwrap().len(), 1);
        }
        assert!(
            snap.live_facts_of_scans(&[Scan::Attribute(":t/y")], None)
                .unwrap()
                .is_empty()
        );
        assert_eq!(snap.all_facts().unwrap().len(), 1);
        assert_eq!(snap.facts_as_of(&AsOf::Counter(5)).unwrap().len(), 1);
        assert_eq!(storage.get_all_facts().unwrap().len(), 3);
        // Clones share one state.
        assert_eq!(snap.clone().all_facts().unwrap().len(), 1);
        assert!(snap.now() > 0);
    }

    #[test]
    fn load_facts_appends_a_batch_and_skips_duplicates() {
        let storage = FactStorage::new();
        let a = Fact::new(
            uuid::Uuid::new_v4(),
            ":t/a".to_string(),
            Value::Integer(1),
            1,
        );
        let b = Fact::new(
            uuid::Uuid::new_v4(),
            ":t/a".to_string(),
            Value::Integer(2),
            1,
        );
        assert_eq!(
            storage
                .load_facts(vec![a.clone(), b.clone(), a.clone()])
                .unwrap(),
            2
        );
        assert_eq!(storage.fact_count(), 2);
        assert_eq!(storage.load_facts(vec![b]).unwrap(), 0);
        assert_eq!(storage.fact_count(), 2);
    }

    #[test]
    fn test_load_fact_duplicate_detection_includes_asserted() {
        let storage = FactStorage::new();
        let entity = uuid::Uuid::new_v4();
        let attr = ":test/attr".to_string();
        let value = Value::Integer(42);

        // Load an asserted fact
        let mut fact1 = Fact::new(entity, attr.clone(), value.clone(), 1);
        fact1.asserted = true;
        assert!(storage.load_fact(fact1).unwrap());

        // Load a retraction for the same entity/attr/value/tx_count but different asserted
        let mut fact2 = Fact::new(entity, attr.clone(), value.clone(), 1);
        fact2.asserted = false;
        // Should NOT be deduplicated - different asserted values should both survive
        assert!(storage.load_fact(fact2).unwrap());

        // Both facts should be present
        assert_eq!(storage.fact_count(), 2);
    }

    // -------------------------------------------------------------------------
    // Unit tests for net_asserted_facts directly
    // -------------------------------------------------------------------------

    /// Helper: build an asserted fact with explicit tx_count and valid window.
    fn make_assert(
        entity: uuid::Uuid,
        attr: &str,
        value: Value,
        tx_count: u64,
        valid_from: i64,
        valid_to: i64,
    ) -> Fact {
        Fact {
            entity,
            attribute: attr.to_string(),
            value,
            tx_id: tx_count,
            tx_count,
            valid_from,
            valid_to,
            asserted: true,
        }
    }

    /// Helper: build a retraction with explicit tx_count and default valid window.
    fn make_retract(entity: uuid::Uuid, attr: &str, value: Value, tx_count: u64) -> Fact {
        Fact {
            entity,
            attribute: attr.to_string(),
            value,
            tx_id: tx_count,
            tx_count,
            valid_from: 0,
            valid_to: VALID_TIME_FOREVER,
            asserted: false,
        }
    }

    /// Multiple retractions of the same EAV: `max_retract_tx` must be the
    /// global maximum, not just the first retraction seen.
    ///
    /// Timeline:
    ///   tx=1  assert W1        (should be wiped by retraction at tx=5)
    ///   tx=3  retract          (max_retract so far = 3)
    ///   tx=4  assert W1        (should survive — tx 4 > 3, BUT a later retraction at tx=5 wipes it)
    ///   tx=5  retract          (max_retract = 5, wipes tx=4 assertion)
    ///   tx=6  assert W1        (should survive — tx 6 > 5)
    #[test]
    fn test_net_asserted_multiple_retractions_max_wins() {
        let entity = uuid::Uuid::new_v4();
        let attr = ":salary";
        let value = Value::Integer(100_000);
        let w = (1_000_i64, VALID_TIME_FOREVER);

        let facts = vec![
            make_assert(entity, attr, value.clone(), 1, w.0, w.1),
            make_retract(entity, attr, value.clone(), 3),
            make_assert(entity, attr, value.clone(), 4, w.0, w.1),
            make_retract(entity, attr, value.clone(), 5),
            make_assert(entity, attr, value.clone(), 6, w.0, w.1),
        ];

        let result = net_asserted_facts(facts);
        assert_eq!(
            result.len(),
            1,
            "only the post-retraction assertion should survive"
        );
        assert_eq!(result[0].tx_count, 6);
    }

    /// A retraction withdraws the triple whatever window its latest
    /// assertion had.
    ///
    /// Timeline:
    ///   tx=1  assert W1 (2020–2022)
    ///   tx=2  assert W2 (2024–)   → replaces W1
    ///   tx=3  retract             → nothing live
    #[test]
    fn test_net_asserted_retraction_withdraws_triple() {
        let entity = uuid::Uuid::new_v4();
        let attr = ":salary";
        let value = Value::Integer(100_000);

        let facts = vec![
            make_assert(
                entity,
                attr,
                value.clone(),
                1,
                1_577_836_800_000,
                1_640_995_200_000,
            ),
            make_assert(
                entity,
                attr,
                value.clone(),
                2,
                1_704_067_200_000,
                VALID_TIME_FOREVER,
            ),
            make_retract(entity, attr, value.clone(), 3),
        ];

        let result = net_asserted_facts(facts);
        assert_eq!(result.len(), 0, "retraction withdraws the triple");
    }

    /// A later assertion replaces the window of an earlier one (#435).
    #[test]
    fn test_net_asserted_later_window_replaces_earlier() {
        let entity = uuid::Uuid::new_v4();
        let value = Value::Integer(1);
        let facts = vec![
            make_assert(entity, ":a", value.clone(), 1, 1_000, 2_000),
            make_assert(entity, ":a", value.clone(), 2, 5_000, VALID_TIME_FOREVER),
        ];
        let result = net_asserted_facts(facts);
        assert_eq!(result.len(), 1, "one window per triple");
        assert_eq!(result[0].tx_count, 2);
        assert_eq!(result[0].valid_from, 5_000);
    }

    /// Closing an open window: `[vf, ∞)` then `[vf, D)` leaves only the
    /// bounded window live (#435).
    #[test]
    fn test_net_asserted_closing_window() {
        let entity = uuid::Uuid::new_v4();
        let value = Value::Integer(1);
        let facts = vec![
            make_assert(entity, ":a", value.clone(), 1, 1_000, VALID_TIME_FOREVER),
            make_assert(entity, ":a", value.clone(), 2, 1_000, 3_000),
        ];
        let result = net_asserted_facts(facts);
        assert_eq!(result.len(), 1, "one window per triple");
        assert_eq!(result[0].valid_to, 3_000);
    }

    /// Records written before API-011 can hold two windows of one triple in
    /// one transaction; both stay live, once each, in input order.
    #[test]
    fn test_net_asserted_legacy_same_tx_windows_kept() {
        let entity = uuid::Uuid::new_v4();
        let value = Value::Integer(1);
        let older = make_assert(entity, ":a", value.clone(), 1, 0, VALID_TIME_FOREVER);
        let w1 = make_assert(entity, ":a", value.clone(), 2, 1_000, 2_000);
        let w2 = make_assert(entity, ":a", value.clone(), 2, 5_000, 6_000);
        let facts = vec![older, w1.clone(), w2.clone(), w1.clone()];
        let result = net_asserted_facts(facts);
        assert_eq!(result.len(), 2, "both windows of tx 2, once each");
        assert_eq!(result[0].valid_from, 1_000);
        assert_eq!(result[1].valid_from, 5_000);
    }

    /// A retraction in the triple's latest transaction hides that
    /// transaction's assertion too.
    #[test]
    fn test_net_asserted_same_tx_retraction_hides() {
        let entity = uuid::Uuid::new_v4();
        let value = Value::Integer(1);
        let facts = vec![
            make_assert(entity, ":a", value.clone(), 1, 0, VALID_TIME_FOREVER),
            make_assert(entity, ":a", value.clone(), 2, 0, VALID_TIME_FOREVER),
            make_retract(entity, ":a", value.clone(), 2),
        ];
        assert!(net_asserted_facts(facts).is_empty(), "retracted in tx 2");
    }

    #[test]
    fn check_one_window_per_triple_rejects_two_windows() {
        let entity = uuid::Uuid::new_v4();
        let value = Value::Integer(1);
        let w1 = make_assert(entity, ":a", value.clone(), 1, 1_000, 2_000);
        let w2 = make_assert(entity, ":a", value.clone(), 1, 5_000, 6_000);
        let other_value = make_assert(entity, ":a", Value::Integer(2), 1, 5_000, 6_000);
        let retraction = make_retract(entity, ":a", value.clone(), 1);

        check_one_window_per_triple(&[w1.clone(), w1.clone()]).expect("identical repeat");
        check_one_window_per_triple(&[w1.clone(), other_value]).expect("other value");
        check_one_window_per_triple(&[w1.clone(), retraction]).expect("retraction");
        let err = check_one_window_per_triple(&[w1, w2]).expect_err("two windows");
        assert_eq!(crate::error::MinigrafError::from(err).code(), "API-011");
    }

    #[test]
    fn check_valid_windows_rejects_empty_and_inverted_windows() {
        let entity = uuid::Uuid::new_v4();
        let value = Value::Integer(1);
        let window = |vf: i64, vt: i64| make_assert(entity, ":a", value.clone(), 1, vf, vt);
        let code = |r: Result<()>| crate::error::MinigrafError::from(r.unwrap_err()).code();
        let tx_time = crate::db::VALID_FROM_USE_TX_TIME;

        check_valid_windows(&[window(1_000, 2_000)], 5_000).expect("past window");
        check_valid_windows(&[window(1_000, VALID_TIME_FOREVER)], 5_000).expect("forever");
        check_valid_windows(&[window(tx_time, 5_001)], 5_000).expect("tx time to later");
        check_valid_windows(&[window(tx_time, VALID_TIME_FOREVER)], 5_000).expect("default");
        let mut retraction = make_retract(entity, ":a", value.clone(), 1);
        retraction.valid_from = 9_000;
        retraction.valid_to = 1_000;
        check_valid_windows(&[retraction], 5_000).expect("retractions are not checked");

        assert_eq!(
            code(check_valid_windows(&[window(2_000, 1_000)], 5_000)),
            "API-019"
        );
        assert_eq!(
            code(check_valid_windows(&[window(2_000, 2_000)], 5_000)),
            "API-019"
        );
        assert_eq!(
            code(check_valid_windows(&[window(tx_time, 5_000)], 5_000)),
            "API-019"
        );
        assert_eq!(
            code(check_valid_windows(&[window(tx_time, 1_000)], 5_000)),
            "API-019"
        );
        assert_eq!(
            code(check_valid_windows(&[window(0, 9), window(9, 9)], 5_000)),
            "API-019",
            "any fact of the batch"
        );
    }

    #[test]
    fn transact_batch_rejects_inverted_window_without_taking_a_tx() {
        let storage = FactStorage::new();
        let entity = uuid::Uuid::new_v4();
        let opts = TransactOptions::new(Some(2_000), Some(1_000));
        let err = storage.transact_batch(
            vec![(entity, ":a".to_string(), Value::Integer(1), Some(opts))],
            None,
        );
        assert!(err.is_err(), "inverted window rejected");
        assert_eq!(storage.current_tx_count(), 0, "no tx_count taken");
    }

    #[test]
    fn transact_batch_rejects_two_windows_without_taking_a_tx() {
        let storage = FactStorage::new();
        let e = uuid::Uuid::from_u128(1);
        let opts = |vf, vt| {
            Some(TransactOptions {
                valid_from: Some(vf),
                valid_to: Some(vt),
            })
        };
        let err = storage.transact_batch(
            vec![
                (e, ":a".to_string(), Value::Integer(1), opts(1_000, 2_000)),
                (e, ":a".to_string(), Value::Integer(1), opts(5_000, 6_000)),
            ],
            None,
        );
        assert!(err.is_err(), "two windows rejected");
        assert_eq!(storage.current_tx_count(), 0, "no tx_count taken");
        assert_eq!(storage.fact_count(), 0, "nothing written");
    }

    /// Per-triple model, written for clarity: group each triple's records,
    /// find its newest assertion and newest retraction, keep the newest
    /// transaction's assertions (one per window) if they are newer (#435).
    fn net_asserted_facts_reference(facts: Vec<Fact>) -> Vec<Fact> {
        use std::collections::BTreeMap;

        type EavKey = (EntityId, Attribute, Vec<u8>);
        let mut by_triple: BTreeMap<EavKey, Vec<Fact>> = BTreeMap::new();
        for fact in facts {
            let key = (
                fact.entity,
                fact.attribute.clone(),
                encode_value(&fact.value),
            );
            by_triple.entry(key).or_default().push(fact);
        }

        let mut out = Vec::new();
        for records in by_triple.into_values() {
            let newest_assert = records
                .iter()
                .filter(|f| f.asserted)
                .map(|f| f.tx_count)
                .max();
            let newest_retract = records
                .iter()
                .filter(|f| !f.asserted)
                .map(|f| f.tx_count)
                .max()
                .unwrap_or(0);
            let Some(tx) = newest_assert.filter(|tx| *tx > newest_retract) else {
                continue;
            };
            let mut windows = Vec::new();
            for f in records
                .into_iter()
                .filter(|f| f.asserted && f.tx_count == tx)
            {
                if !windows.contains(&(f.valid_from, f.valid_to)) {
                    windows.push((f.valid_from, f.valid_to));
                    out.push(f);
                }
            }
        }
        out
    }

    /// Order-independent comparison key for a fact set.
    fn sorted_keys(facts: &[Fact]) -> Vec<String> {
        let mut v: Vec<String> = facts
            .iter()
            .map(|f| {
                format!(
                    "{}|{}|{:?}|{}|{}|{}|{}",
                    f.entity,
                    f.attribute,
                    f.value,
                    f.tx_count,
                    f.valid_from,
                    f.valid_to,
                    f.asserted
                )
            })
            .collect();
        v.sort();
        v
    }

    /// Deterministic xorshift so the test needs no RNG dependency.
    struct XorShift(u64);
    impl XorShift {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    #[test]
    fn net_asserted_matches_reference_on_random_histories() {
        let entities = [uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2)];
        let attrs = [":a", ":ab", ":b"];
        let windows = [
            (0_i64, VALID_TIME_FOREVER),
            (1_000, 2_000),
            (1_500, VALID_TIME_FOREVER),
        ];
        let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
        for _case in 0..500 {
            let n = rng.below(40) + 1;
            let mut facts = Vec::new();
            let mut tx = 0_u64;
            for _ in 0..n {
                // ~25% of records share the previous tx_count (same-transaction batches).
                if rng.below(4) != 0 {
                    tx += 1;
                }
                let e = entities[rng.below(2) as usize];
                let a = attrs[rng.below(3) as usize];
                let v = Value::Integer(i64::try_from(rng.below(3)).unwrap());
                if rng.below(3) == 0 {
                    facts.push(make_retract(e, a, v, tx));
                } else {
                    let (vf, vt) = windows[rng.below(3) as usize];
                    facts.push(make_assert(e, a, v, tx, vf, vt));
                }
            }
            let expected = sorted_keys(&net_asserted_facts_reference(facts.clone()));
            let actual = sorted_keys(&net_asserted_facts(facts));
            assert_eq!(
                actual, expected,
                "net_asserted_facts diverged from the per-triple model"
            );
        }
    }

    /// The executor's selective fetch no longer dedups (#323); it relies on
    /// net_asserted_facts collapsing duplicated input records.
    #[test]
    fn net_asserted_idempotent_under_duplicates() {
        let e = uuid::Uuid::from_u128(7);
        let facts = vec![
            make_assert(
                e,
                ":hash",
                Value::String("h0".into()),
                1,
                0,
                VALID_TIME_FOREVER,
            ),
            make_retract(e, ":hash", Value::String("h0".into()), 2),
            make_assert(
                e,
                ":hash",
                Value::String("h1".into()),
                3,
                0,
                VALID_TIME_FOREVER,
            ),
            make_assert(
                e,
                ":other",
                Value::String("o".into()),
                3,
                0,
                VALID_TIME_FOREVER,
            ),
        ];
        let mut doubled = facts.clone();
        doubled.extend(facts.clone());
        let once = sorted_keys(&net_asserted_facts(facts));
        let twice = sorted_keys(&net_asserted_facts(doubled));
        assert_eq!(once.len(), 2, "h1 and o are live");
        assert_eq!(twice, once, "duplicated records must not change the result");
    }

    #[test]
    fn net_asserted_preserves_input_order() {
        let e = uuid::Uuid::from_u128(9);
        let facts = vec![
            make_assert(e, ":z", Value::Integer(1), 1, 0, VALID_TIME_FOREVER),
            make_assert(e, ":a", Value::Integer(2), 2, 0, VALID_TIME_FOREVER),
            make_assert(e, ":m", Value::Integer(3), 3, 0, VALID_TIME_FOREVER),
        ];
        let out = net_asserted_facts(facts);
        let attrs: Vec<&str> = out.iter().map(|f| f.attribute.as_str()).collect();
        assert_eq!(attrs, vec![":z", ":a", ":m"]);
    }

    #[test]
    fn entity_attribute_indexed_pending_only() {
        let storage = FactStorage::new();
        let e = uuid::Uuid::from_u128(1);
        let other = uuid::Uuid::from_u128(2);
        storage
            .transact(
                vec![
                    (e, ":hash".to_string(), Value::String("h0".into())),
                    (e, ":other".to_string(), Value::String("o".into())),
                    (other, ":hash".to_string(), Value::String("x".into())),
                ],
                None,
            )
            .unwrap();
        storage
            .retract(vec![(e, ":hash".to_string(), Value::String("h0".into()))])
            .unwrap();
        let facts = storage
            .get_facts_by_entity_attribute_indexed(&e, &":hash".to_string())
            .unwrap();
        assert_eq!(facts.len(), 2, "assert + retract of :hash for e only");
        assert!(
            facts
                .iter()
                .all(|f| f.entity == e && f.attribute == ":hash")
        );
    }

    #[test]
    fn entity_attribute_indexed_excludes_prefix_sibling() {
        let storage = FactStorage::new();
        let e = uuid::Uuid::from_u128(1);
        storage
            .transact(
                vec![
                    (e, ":a".to_string(), Value::Integer(1)),
                    (e, ":ab".to_string(), Value::Integer(2)),
                    (e, ":a/b".to_string(), Value::Integer(3)),
                ],
                None,
            )
            .unwrap();
        let facts = storage
            .get_facts_by_entity_attribute_indexed(&e, &":a".to_string())
            .unwrap();
        assert_eq!(facts.len(), 1, "only :a, not :ab or :a/b");
        assert_eq!(facts[0].value, Value::Integer(1));
    }

    /// #323 review: the committed EAVT range must end at the exact successor of
    /// `(e, a)` for every attribute — including ones whose last UTF-8 byte is 0xBF
    /// (e.g. `:丿`), where incrementing the last byte is not valid UTF-8 and the scan
    /// used to run unbounded to the end of the index.
    #[test]
    fn attribute_scan_excludes_prefix_siblings_and_non_ascii_neighbours() {
        let storage = FactStorage::new();
        let e = uuid::Uuid::from_u128(7);
        for attr in [
            ":a",
            ":ab",
            ":a/b",
            ":\u{4e3f}",
            ":\u{4e40}",
            ":\u{bf}",
            ":\u{c0}",
        ] {
            storage
                .transact(
                    vec![(e, attr.to_string(), Value::String(attr.to_string()))],
                    None,
                )
                .unwrap();
        }
        for attr in [":a", ":\u{4e3f}", ":\u{bf}"] {
            let facts = storage.get_facts_by_attribute(&attr.to_string()).unwrap();
            assert_eq!(facts.len(), 1, "exactly one fact for the attribute");
            assert!(
                facts.iter().all(|f| f.attribute == attr),
                "no sibling facts"
            );
        }
    }

    /// #447: restoring the counter after loading facts never lowers it.
    #[test]
    fn restore_tx_counter_never_moves_backwards() {
        let storage = FactStorage::new();
        storage.restore_tx_counter_from(5);
        storage.restore_tx_counter().unwrap();
        assert_eq!(storage.current_tx_count(), 5, "no loaded facts: keep 5");
        let mut f = Fact::new(
            uuid::Uuid::from_u128(1),
            ":a".to_string(),
            Value::Integer(1),
            1,
        );
        f.tx_count = 9;
        storage.load_fact(f).unwrap();
        storage.restore_tx_counter().unwrap();
        assert_eq!(storage.current_tx_count(), 9, "a higher loaded count wins");
    }

    /// #445: more than 65,535 pending facts must each resolve to their own fact
    /// through the EAVT (entity) and AEVT (attribute) paths, for every write path.
    #[test]
    fn pending_facts_past_u16_resolve_to_themselves() {
        const N: u32 = 70_000;
        let entity = |i: u32| uuid::Uuid::from_u128(u128::from(i) + 1);

        let storage = FactStorage::new();
        storage
            .transact_batch(
                (0..N)
                    .map(|i| {
                        (
                            entity(i),
                            ":n".to_string(),
                            Value::Integer(i64::from(i)),
                            None,
                        )
                    })
                    .collect(),
                None,
            )
            .unwrap();
        // One fact each through transact, retract and load_fact, all past slot 65,535.
        storage
            .transact(
                vec![(entity(N), ":n".to_string(), Value::Integer(-1))],
                None,
            )
            .unwrap();
        storage
            .retract(vec![(entity(N), ":n".to_string(), Value::Integer(-1))])
            .unwrap();
        let mut loaded = Fact::new(entity(N + 1), ":n".to_string(), Value::Integer(-2), 1);
        loaded.tx_count = 99;
        assert!(storage.load_fact(loaded).unwrap());

        for i in [0, 65_534, 65_535, 65_536, N - 1] {
            let facts = storage.get_facts_by_entity(&entity(i)).unwrap();
            assert_eq!(facts.len(), 1, "one fact per entity");
            assert_eq!(
                facts[0].value,
                Value::Integer(i64::from(i)),
                "entity's own value"
            );
            let facts = storage
                .get_facts_by_entity_attribute_indexed(&entity(i), &":n".to_string())
                .unwrap();
            assert_eq!(facts.len(), 1, "one fact per (entity, attribute)");
            assert_eq!(
                facts[0].value,
                Value::Integer(i64::from(i)),
                "entity's own value"
            );
        }
        let retract_pair = storage.get_facts_by_entity(&entity(N)).unwrap();
        assert_eq!(retract_pair.len(), 2, "assert and retract");
        assert_eq!(
            retract_pair.iter().filter(|f| !f.asserted).count(),
            1,
            "one retraction"
        );
        let loaded = storage.get_facts_by_entity(&entity(N + 1)).unwrap();
        assert_eq!(loaded.len(), 1, "loaded fact");
        assert_eq!(loaded[0].value, Value::Integer(-2), "loaded fact's value");

        let by_attr = storage.get_facts_by_attribute(&":n".to_string()).unwrap();
        assert_eq!(by_attr.len(), N as usize + 3, "every fact once");
        let distinct: HashSet<PendingKey> = by_attr.iter().map(pending_key).collect();
        assert_eq!(distinct.len(), N as usize + 3, "no fact returned twice");
    }
}
