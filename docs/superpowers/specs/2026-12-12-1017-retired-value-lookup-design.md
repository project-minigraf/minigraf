# Current reads as retired values accumulate (#1017)

**Scope** — Storage, query execution and documentation for v3.0.0 on `main` (3.x), starting at `c4a46fd51`. The v8 code path is specific to 3.x. The 2.x line receives bug fixes only.
**Repositories** — Core (`project-minigraf/minigraf`) and docs site (`project-minigraf/minigraf-docs`). No binding changes.

## 1. Problem

[Issue #1017](https://github.com/project-minigraf/minigraf/issues/1017) reports that `[E :next-vid ?v]` with one live value gets slower as the key collects retired values, both before and after a checkpoint. Pending and checkpointed data may need different fixes. Historical answers must be preserved.

- **Checkpointed data.** Remember a hot key's live values in bounded memory and update them at each checkpoint. A full lookup can warm an eligible key after open or eviction.
- **Query shapes.** Optimize point lookups for pending and checkpointed data. Optimize entity and attribute scans for pending data only.
- **Update budget.** Discovery walks and charges checkpointed history even when an ordinary lookup could use remembered values. Pending and staged discovery also retain their previous charges.
- **Size limit.** The 1,280,000-byte gate remains unchanged. The contingency in AC15 was unnecessary.

## 2. Goal

A key that holds a mutable current value (a counter, a watermark, a cursor) should cost about the same to read after 10,000 updates as after one. At the baseline, a point lookup visited retired values to find the live ones. Current point, entity and attribute reads can now skip retired pending and staged values once indexed. Repeated checkpointed point lookups can do so while the key stays remembered across ordinary checkpoints. All answers, both timelines, the file format and the public API stay as they are.

## 3. Terms

- **Key:** one `(entity, attribute)` pair. **Triple:** one `(entity, attribute, value)`.
- **Live triple:** one that survives net-assert: its newest transaction holds no retraction. Valid time is applied afterwards. A key can have many live triples.
- **Pending:** committed but not checkpointed. **Staged:** written in the open write transaction. **Checkpointed:** in the `.graph` file's indexes.
- **Current read:** a read with no `:as-of`, at any `:valid-at` setting, through a snapshot that, when opened, captured the newest pending and staged facts. A cursor keeps the state it captured, even when its first row is pulled later.
- **Point lookup:** a pattern with entity and attribute bound and any value term: `[E :a ?v]`, `[E :a 5]`, or a join's probe of one entity.
- **Entity scan** `[E ?a ?v]`; **attribute scan** `[?e :a ?v]`.
- **N:** updates to one key, each its own transaction that retracts the old value and asserts a new one.
- **Remembered key:** a key whose complete set of live checkpointed triples is held in memory for the active generation.
- **Warming lookup:** a fully consumed current point lookup of a key with a variable value, `[E :a ?v]`. A constant-value, limited or closed-early lookup need not make a key remembered.
- **Examined entry:** a stored version (pending, staged or checkpointed) that a read visits, clones or decodes, including work to find what hides a checkpointed fact.

## 4. Context & Investigation Findings

Source locations and baseline observations refer to `c4a46fd51`.

### Baseline (medians in ms, query inside an explicit write transaction)

Revision `c4a46fd51`, rustc 1.99.1, `envelope` profile, `SyncMode::Normal`, 256 cache pages, automatic checkpoints off, tmpfs. Three runs; each figure is the median of the three run medians. The baseline probe checked the returned values against the expected results outside each timed call.

| `[E :a ?v]` | N = 1,000 | 10,000 | 100,000 |
|---|---:|---:|---:|
| Pending, distinct values | 1.58 | 17.3 | 273 |
| Pending, two alternating values | 1.06 | 10.3 | – |
| Checkpointed and reopened, distinct values | 0.19 | 1.75 | 18.9 |
| Checkpointed, alternating | 0.053 | 0.054 | – |
| Control: churn on another entity, pending / checkpointed | 0.0054 / 0.0200 | 0.0055 / 0.0200 | – |

Entity and attribute scans over the hot key cost the same as the point lookup. First call after reopen: 0.24 / 2.0 / 19.6 ms.

### Why pending reads were slow at the baseline
- `src/query/engine/scan.rs:772` (`open`) clones every pending record of the key and translates each through the dictionary to find which checkpointed triples they hide. With nothing checkpointed beforehand, so no such step, the same lookup takes 6.6 ms instead of 17.3 ms. That suggests this step is the larger part; it was not measured on its own.
- `src/graph/storage.rs:726` (`pending_live`) then clones the same records again and reduces the whole run.
- `scan.rs:888` (`range`) ignores a value constant, so `[E :a 5]` reads all of the key's pending history.
- The pending indexes sort valid time and transaction before value (`src/storage/index.rs:98-127`), so one triple's records are not adjacent. The checkpointed walk's skipping cannot be copied there.
- Staged facts are a second store of the same kind (`src/graph/storage/staged.rs`).

### Why checkpointed reads were slow at the baseline
- `src/storage/reader.rs:160` (`live_walk`) must visit every value the key ever held to learn that it is retired. Its seek helps only a triple with a long history of its own. Nothing in the file says which triples are live.

### Constraints found
- **v8 is frozen** (`docs/DURABILITY.md`, "Within v3"). There is no new required feature bit or on-disk current-value index in 3.x. Warming a key after open requires at least one walk.
- **Snapshots** hold a prefix of an append-only pending store (`src/graph/storage.rs:226`). An open cursor must not see later writes through any new structure.
- **A pending retraction matters even when nothing pending is live:** it hides a checkpointed assertion.
- Pending transactions can be out of order (`first_irregular`, `src/graph/storage.rs:76`).
- Every checkpoint replaces the reader and the pending store together (`publish`, `src/graph/storage.rs:1211`). Callers: checkpoint, `rebuild_indexes`, large-transaction commit.
- `:max-work` charges dead versions (`docs/CONFIGURATION.md`, "Derived-write budgets").
- The x86_64 `dist` limit is 1,280,000 bytes. Section 7 compares builds of the base and this change with the same compiler.
- A commit or checkpoint can return an error after its facts took effect (`src/db.rs:1401-1411`, `2393-2410`): a failed automatic checkpoint, or a failed WAL delete after a large commit.
- Checkpointed scans stream 1,024 live keys at a time (`src/query/engine/scan.rs:498`), and `Limit` stops its input early.
- `examined_*` test events fire only for budgeted updates (`src/query/engine/mod.rs:72-97`), so zeros on a plain query prove nothing. `crate::incoming::enumerated` counts on ordinary paths.

## 5. Acceptance Criteria

**Work done (deterministic, in `cargo test` or `--features test-hooks`)**

1. **Pending reads.** With one live value on the hot key, a current point lookup (variable and constant value), entity scan and attribute scan each examine the same number of entries at N = 1,000 and N = 10,000, for distinct and for alternating values. Holds in memory, on a file with nothing checkpointed, and on a file where the key's first value was checkpointed. If a read first catches up on newly written facts, that work is reported apart, and it visits each written fact at most once per store.
2. **Staged reads.** The same holds when the N updates are statements of one open write transaction (borrowed and owned), below the large-transaction threshold.
3. **Read after every write.** Over a run of N updates with a current point lookup after each, total examined entries, catch-up included, grow linearly: the total at N = 10,000 is at most 12 times the total at N = 1,000. Checked with automatic checkpoints off, and with the default threshold.
4. **Checkpointed point lookups.** After one warming lookup of the hot key on an open handle, later current point lookups, with a variable or a constant value, examine the same number of entries at N = 1,000 and N = 10,000. Incomplete lookups never count as complete: constant-then-variable, limited-then-full and closed-early-then-full sequences all return every live value.
5. **Across checkpoints.** After a remembered key is updated and checkpointed (explicitly or automatically), the next point lookup on that handle still does not walk its history, and returns the new value. One new warming lookup may be needed after open, after `rebuild_indexes`, after a large transaction commits, and after the key was dropped to stay within the memory bound. Keys AC13 makes ineligible are exempt from AC4 and AC5.
6. **Instrumentation is real.** The counts cover ordinary, unbudgeted queries. A test shows the counter rising with N for an `:as-of` read of the same key after distinct-value churn, so a dead counter fails.

**Answers**

7. **Same answers as before.** A randomised test compares every read shape with an independent reference model (not `net_asserted_facts` or the new code) over interleaved writes, retractions, value recurrence, window replacement, checkpoints, reopens and `rebuild_indexes`, with remembered keys present. Temporal settings: none, `:valid-at` past/now/future, `:any-valid-time`, and `:as-of` by counter and timestamp. Keys hold zero, one and several live values of every value type. Frozen answers and every existing answer, isolation and durability test pass unchanged. Tests that pin internal counts for pending or staged history this change removes (for example `update_history_run_bounded`, `src/db/update_tests.rs:148`) may be updated, with the reason stated and an equivalent bound check kept on the new path.
8. **Time passing alone.** With no write between two reads, a window that expires drops out and a window that starts appears, for pending and for remembered checkpointed keys.
9. **Snapshots.** A cursor opened before later writes and checkpoints returns its own state, including when its first row is pulled only afterwards. This holds for remembered keys and for staged prefixes. Concurrent readers during writes and checkpoints never see partial or mixed state.
10. **Transactions and failures.** Reads inside a transaction see its accepted statements only. After rollback or a rejected statement, reads match the state without it. When a commit or checkpoint returns an error, reads with and without remembered keys agree with what was actually published, under today's documented contract (`src/db.rs:1401-1411`): a failed checkpoint loses no committed fact, and a commit that fails after its facts were applied still shows all of them. Fault tests cover a remembered key with failures before publication, in an automatic checkpoint, and in the WAL delete after a large commit. Large-transaction reads stay correct, and nothing transaction-private is remembered for other readers.
11. **Recovery.** After WAL replay, criteria 1 and 7 hold.

**Limits and compatibility**

12. **Update budgets.** For an `update`, the `:max-work` charge and outcome do not depend on what was read earlier. The charge for checkpointed history equals the base commit's, cold and warm. Charges for pending and staged facts may fall, never rise. Discovery stays bounded and fails with nothing staged. Tests run at the exact cap and one below, cold and warm.
13. **Memory.**
    - *Held:* what is remembered for the active generation is at most 1 MiB, by a documented estimate that counts strings, set bytes, key bytes and container overhead, and never less than the payload actually held. It is database memory, like the page cache, and is not charged to `:query-memory-limit`. State for older generations is released with their last snapshot.
    - *While filling:* a lookup holds at most another 1 MiB beyond what it holds today, and gives up remembering once a key passes the bound. Large live sets keep streaming. A cold `:limit 1` query or an early-closed cursor on a key with 100,000 live values examines no more entries than on the base commit. Updating remembered keys at a checkpoint stays within the same limit.
    - *Eligibility:* a key is remembered only when its walk passed over at least a fixed, documented number of dead entries, between 8 and 256.
    - *Tests:* many hot keys beyond the bound, one key with 100,000 live values, concurrent first lookups, and release of an old generation. Answers stay right when keys are dropped.
14. **No format or API change.** Same file and WAL format, no new file, no new public API, option, error code or dependency. Golden corpus, crash, fault-matrix, model and `verify` suites pass.
15. **Binary size.** The Rust 1.100.1 x86_64 `dist` binary is at most 1,280,000 bytes and the CI size gate passes. If measurement shows that is not achievable, the limit may rise to at most 1,284,096, with `.github/workflows/binary-size.yml`, `PHILOSOPHY.md` §4 and `CLAUDE.md` updated and the reason recorded. Any further increase requires separate approval.

**Measured performance (base and branch on the same machine, same build settings, at least three independent runs each on fresh files; figures compare the medians of the run medians)**

16. **Hot key.** At N = 10,000 the median current point lookup is at most 3 times the control's, for distinct and alternating values, in each state: pending, staged, checkpointed after one warming lookup, and the same with 10 further pending updates. The control is the same query on a key with one value after N updates to another entity, in the same state. Each call is timed alone inside an open write transaction, excluding begin and commit; every call's value is checked outside the timing.
17. **Nothing else gets slower.** Reported with base and branch medians: first lookup after reopen; `:as-of` on the hot key; lookups on a key with one value; checkpointed attribute scans; scans and lookups with many live values; pending insert and retract; small-transaction staging; WAL replay; checkpoint. A median regression above 5% on any of them requires explicit acceptance before release.
18. **Pending memory.** Bytes per pending fact are reported for base and branch. Growth above 20% requires explicit acceptance.

**Evidence and docs**

19. A Criterion benchmark covers hot and control keys in pending and remembered checkpointed states. Existing benchmark IDs keep their names. It is not added to the nightly routes; `docs/bench-coverage-v3.md` records that and notes that `point_query_chain_depth/churned_attr` now measures a remembered key at depths above the eligibility number.
20. `docs/BENCHMARKS.md` gives before and after tables and states what still grows with history: the first point lookup after open, checkpointed entity and attribute scans, `:as-of` reads, and `update` discovery over checkpointed history. `docs/CONFIGURATION.md` covers the memory bound and the budget rule. `CHANGELOG.md`, `docs/TEST_COVERAGE.md`, `CLAUDE.md`, `ROADMAP.md` and `README.md` agree with each other.
21. The docs site updates `content/architecture.md` and `content/performance-tuning.md`, with version annotations for v3.0.0. Its link check passes.
22. The specification lives at `docs/superpowers/specs/2026-12-12-1017-retired-value-lookup-design.md`.

## 6. Edge Cases & Boundaries

- A key is not guaranteed to have only one current value. Never stop at the newest value or the newest transaction.
- A newer assertion whose window is not valid now still replaces the older window. Do not fall back to the older one.
- A retraction in a triple's deciding transaction hides it. Several windows written by one old transaction are all kept.
- Float zeros and NaN, keyword against ref, long strings and sets keep today's identity rules, including the pending encoding's documented NaN caveat (`src/storage/index.rs:21-30`).
- A key with no history, a fully retracted key, and an unknown entity or attribute all return nothing, and a later write to them is seen at once.
- A snapshot older than the newest pending fact may cost what it costs today. Its answer must be right.
- A read or decode error must not leave a partial remembered key behind, and must return the same error code as today.
- Read-only handles, 1-page caches, v7 files opened read-only, and IndexedDB and OPFS databases all behave the same.
- Row order may change only where the language leaves it unspecified.

## 7. Key Decisions

- **In memory, not on disk.** A live index in the file would also fix the first read, but the 3.x format promise rules it out.
- **Kept across checkpoints.** Forgetting at each checkpoint would leave a full walk every 1,000 transactions, growing with history.
- **Checkpointed scans stay as they are.** Their results can be very large, and remembering them needs a different memory policy.
- **`update` discovery keeps walking checkpointed history.** This preserves the same work charge on cold and warm keys.
- **Counts and timings both bind.** Examined-entry counts give the same verdict on any machine; AC16 to AC18 catch costs that counts miss.
- **A fixed bound, no option.** The 1 MiB estimate for remembered keys equals the default page cache capacity. The two budgets are separate. A lookup can use up to another 1 MiB to build a complete entry.
- **Trade-offs.** The database stays embedded and single-file with no new configuration or dependency. Maintaining the current index adds write work. An eligible cold lookup can require a second walk. The Rust 1.100.1 x86_64 `dist` binary measured 1,271,776 bytes at `c4a46fd51`, 1,278,112 bytes with batch-based shadow setup inside `Scan::next_batch` and 1,278,240 bytes after moving that setup to `Shadow::for_batch`. The per-key rule measures 1,279,888 bytes, 112 bytes below the unchanged gate. The planner caches 64-bit sort keys for both selectivity and clause cost so the two stable sorts can share code.

## 8. Out of Scope

- Any change to the v8 or WAL format; compaction or deletion of history.
- The first read after open, checkpointed entity and attribute scans, and `:as-of` reads.
- Value-joined probes over pending facts (#721, #762). They must not get slower.
- Replacing the pending index maps (#762).
- FinBench or driver changes, and any claim about ldbc-benchmarks#156.
- v2.x, binding repositories, new nightly routes.

## 9. Implementation and measurements

- **Pending and staged.** `Current` in `src/graph/storage/current.rs` tracks each key as facts arrive. `StagedIndexes` catches up on the unindexed suffix when a transaction reads. For a multi-value key, each value records the position of its first write, the deciding transaction and the head of its live windows. The live index links positions for windows of the same triple and transaction. A snapshot checks the first write against its captured prefix to decide whether to hide a checkpointed triple. An older prefix can still use the history walk to recover its live values.
- **Overlapping ranges.** An unbudgeted current point, entity or attribute scan can probe a single row directly. For multi-row reads, `Snapshot::current_shadow` translates unambiguous singleton runs once. For the rest, `Shadow::for_batch` maps each encoded entity–attribute prefix to its UUID, attribute name and cumulative row count. Each batch adds the length of each contiguous group to that key's count. Before translating, `shadow_values` checks the sizes of both stores. A large staged run cannot cause repeated walks of the pending map or vice versa. Each decision contributes only its first write, and only if that write is in the snapshot. An ambiguous NaN or subnormal encoding permanently selects exact probes for that key in this scan. Historical and budgeted reads retain the original record walk.
- **Work bound.** Let `R` count checkpointed rows read for a key. For each store let `D` count distinct pending decisions and `L` count live window positions on that key. An exact probe normally hashes the attribute, entity and value. Translation starts only when `D ≤ L + 3R` in each store. Until then the scan probes at most once per checkpointed row per store. Each multi-value map is enumerated at most once, even if a collision forces exact probes afterwards. These maps keep first positions and never delete values, so their capacity grows with the number of distinct decisions. The counts refer to the indexed stores at the time of the scan. A snapshot still filters positions by its captured lengths. Summing over the two stores and all keys bounds the expected shadow work by `O(K + L_total + R_total)` for any distribution, where `K` counts written keys in range. This counts entries and expected hash operations, excluding index seeks, dictionary I/O and variable-sized value bytes. With a single live value and at most one checkpointed seed, the shadow work stays independent of retired history.
- **Single-row cost.** `Shadow::for_batch` stays out of line. Before the per-key change, the [15-pair comparison](../../BENCHMARKS.md#checkpointed-read-follow-up-ac17) measured the single checkpointed lookup at +5.72% with setup inside `Scan::next_batch` and +2.78% after extraction. The lookup itself skips that setup.
- **Ordered reads.** Without staging or a work budget, a pending store with one assertion per triple and no retractions can stream its ordered index directly. Repeated values or retractions disable this shortcut for the store.
- **Delayed admission.** On a cache miss, `OnDiskReader::live_point` counts dead entries and estimates live bytes across batches. It allocates no candidate buffers until the full key has been read, at least eight dead versions have been examined and the live records fit the fill budget. A single batch supplies the records directly. For more than 1,024 live values spread across batches, the first complete cold lookup of an eligible key walks it twice because earlier batches have been released. Oversized keys keep streaming without the second walk.
- **Admission at capacity.** A complete entry that fits alone displaces whole entries from the end of the sorted key array until it fits. Reads do not change eviction order. An oversized entry displaces nothing. A checkpoint drops an entry if the updated set cannot fit in the space left in the next generation. A later complete read can warm the key again.
- **Generations.** Like `SharedDictCache` in `src/storage/dict.rs`, remembered values are shared by reads of a generation. Stable entity and ident ids let `PersistentFactStorage::save` merge encoded changes into the next generation's remembered keys. `with_work` gives budgeted updates a reader with an empty cache, and discovery bypasses admission.
- **Remaining costs.** `live_walk` can still clone an assertion's key before discovering that a newer transaction decided the triple. Inserts and retractions on a multi-value key maintain the per-value map and live positions. See the [before/after tables](../../BENCHMARKS.md#before-and-after) for read and write costs, including scans that combine pending and checkpointed data.
- Related code and design references include `tests/live_reads_test.rs`, `tests/reference_model`, `tests/snapshot_atomicity_test.rs`, `src/graph/storage/deterministic.rs`, `docs/superpowers/specs/2026-11-28-924-incoming-ref-lookup-design.md`.

## Open Questions

None.
