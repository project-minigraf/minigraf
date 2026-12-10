# Bounded derived writes verification (#944)

Updated 2026-12-10. This is an undocumented preview. Both transaction
`execute_with` methods are hidden from rustdoc; `transaction_execute_with_example`
in `tests/update_test.rs` preserves the former executable example. README,
CONFIGURATION and ROADMAP no longer advertise derived writes. Grammar and
CHANGELOG retain the public syntax record. No documentation-site files changed.

## Acceptance mapping

| AC | Tests or verification |
|---|---|
| 1 | `update_syntax_accept_reject`, `update_syntax_errors` |
| 2 | `update_entry_points`, `update_typed_bindings`, `update_read_only_rejected`, `update_repl_rejects`, `update_execute_rejects_unbound_slots`, `transaction_execute_with_keeps_owned_reentry_guard` |
| 3 | `update_rejects_udfs`, `update_rejects_nested_udfs_before_empty_discovery`, `update_rejects_aggregate_callback` |
| 4 | `update_statement_snapshot` |
| 5 | `update_query_parity`; `update_query_parity_across_plans_and_magic_sets` with `test-hooks` |
| 6 | `update_template_validation`, `update_template_attribute_slot_and_exact_refs`, `update_template_attribute_from_keyword_value` |
| 7 | `update_duplicates_and_conflicts`, `update_conflict_precedes_write_budget_in_either_binding_order` |
| 8 | `update_valid_time`, `update_retract_history`, `update_legacy_windows` |
| 9 | `update_empty_match` |
| 10 | `update_work_budget_paths`, `update_rejected_candidates_and_template_attempts`, `update_stored_relation_candidates`, `update_setup_probes_are_bounded`, `update_staged_catch_up_is_lazy_and_charged` |
| 11 | `update_write_budget`, `update_conflict_precedes_write_budget_in_either_binding_order` |
| 12 | `update_memory_budget`, `update_memory_budget_duplicate_bindings`, `update_history_run_bounded`, `update_committed_history_and_live_group_bounded`, `update_value_probe_setup_bounded` |
| 13 | `update_limit_boundaries`, `work_counter_boundaries`, `update_bind_errors_and_overrides` |
| 14 | `update_failed_statement_reusable`, `update_fault_atomicity` |
| 15 | `update_commit_rollback_reopen`, `update_wal_replay` |
| 16 | `type_predicates_ref_keyword` and its representative, reserved-name, textual/expression/imported-binder cases |
| 17 | `update_message_cascade` |
| 18 | `update_unrelated_growth`, `update_unrelated_growth_attribute_overlay`, `ref_probe_preserves_edge_representatives` |
| 19 | `staged_reads_incremental`, `staged_snapshot_keeps_its_prefix_and_defaults`, `staged_index_batches_resume_in_both_orders`, `update_staging_keeps_cached_prefix`; medians below |
| 20 | `update_model`, `update_model_lifecycle` (forced promotions require `test-hooks`) |
| 21 | Grammar conformance, `grammar_doc_is_current`, bounded parser verifier; `KNOWN_DRIFT` remains empty |
| 22 | Native build/test/Clippy/fmt below; file/WAL formats unchanged; additive transaction API |
| 23 | Registry/reference tests cover all 11 new codes: PRS-126–129, QRY-016–020, API-028/029; no codes removed or reused |
| 24 | Distribution measurement below: gate passes with 7,920 bytes of headroom |
| 25 | Hidden API with plain maintainer comments; executable integration example; no documentation-site changes |

The integration tests live in `tests/update_test.rs`, `tests/update_model_test.rs`,
`tests/update_plan_test.rs` and `tests/type_predicates_test.rs`; internal discovery
and cascade tests are in `src/db/update_tests.rs` and its `cascade.rs` module.
The model uses an independent fact-state model. Growth tests include 100,000
unrelated facts and independent examination counters.

## Lazy staged reads and AC18/AC19

Staging uses the base `Vec<Fact>` and scalar-Ref `RefPositions` path. It performs
no staged query-index maintenance. The first query or update lazily extends a
separate append-only `PendingStore` cache, using its existing EAVT/AEVT indexes
and duplicate handling. A source-position cursor advances once per staged
record, including duplicates. Catch-up never walks already-indexed source facts.
No geometric merge or tiny-statement index-maintenance path remains.

The transaction extends the cache under its write lock before taking a snapshot.
Snapshots share the cache and capture their own fact-prefix length. Read guards
protect each traversal; later extensions cannot change the captured prefix.
The original fact buffer remains owned by the transaction, so retained snapshots
do not cause staging to clone prior facts. Promotion replaces the cache; retained
snapshots continue to hold the old one. No unsafe code or new dependency is used.

Catch-up is discovery work: an update charges one `:max-work` unit before copying
or indexing each source record. Exhaustion stops before the next record and
stages no delta. Successfully cached progress survives, so a later read resumes
at the first unindexed source position. Subsequent scans charge their ordinary
record/candidate costs separately. The cache is retained transaction storage,
excluded from `:query-memory-limit`; its newly copied entries are bounded by
charged catch-up work. Other discovery temporaries remain bounded in entries,
not bytes; the memory meter estimates retained query state, not total memory.
Ordinary queries use the same cache without a work cap. Incoming-reference
lookup uses `RefPositions` and does not trigger query-cache catch-up.

- **AC18:** `update_unrelated_growth` compares fixed-budget cascade discovery
  after the staged prefix has been indexed once. Adding 100,000 other-attribute
  facts changes neither the delta nor the work/enumeration counts of the update
  or its repeats. Durable and working-tree same-attribute growth stays local.
  Pending/staged same-attribute probes may examine that attribute's records
  (#762), checked by `update_unrelated_growth_attribute_overlay`.
- **AC19:** `staged_reads_incremental` checks memory/file and borrowed/owned
  transactions with 100,000 unrelated staged facts. The first read enumerates
  the unindexed prefix once; repeats pay no catch-up. After two new facts,
  catch-up enumerates exactly two additional source records.
  `update_staged_catch_up_is_lazy_and_charged` independently checks charged
  catch-up, a partial-budget stop, continuation without rescanning, repeats,
  and one later staged record.
- `staged_snapshot_keeps_its_prefix_and_defaults` checks same-statement duplicate
  reduction, synthetic default times, and a retained snapshot traversed on
  another thread while staging and cache extension proceed. The old snapshot
  sees only its assertion; the later snapshot also sees the retraction.
  `update_staging_keeps_cached_prefix` checks that applying an update does not
  copy unrelated cached facts.

## Distribution size

CI's `.github/workflows/binary-size.yml` runs `cargo build --profile dist` with
stable Rust. Both builds here use Rust 1.100.1, the same dist profile, and the
unchanged 1,280,000-byte gate. The profile uses size optimization, full LTO,
one codegen unit, symbol stripping and aborting panics.

| Revision | Bytes | Headroom |
|---|---:|---:|
| Base `de068550d` | 1,255,120 | 24,880 |
| Lazy staged cache | 1,272,080 | 7,920 |
| Feature − base | +16,960 | |

The base was rebuilt from a disposable source archive; its sources and build
artifacts were removed after measurement. These builds use the
same compiler and profile; they do not reproduce every CI linker detail.

## Staging cost

Both earlier harnesses are rebuilt against `de068550d` and the changed code.
Inputs are constructed before timing. Staging and commit are timed separately;
close/checkpoint-on-drop is excluded. File databases disable auto-checkpoint,
and the transaction promotion threshold is 1,000,000 facts. No reads occur
between staging and commit, so the lazy query cache is never populated.

Many one-fact statements use 45 alternating base/feature process pairs per
case, scalar/Ref values, memory/file storage and `opt-level = 3`. Single large
statements use the earlier owned-transaction harness with full LTO and one
codegen unit, 31 alternating pairs per case and one untimed warmup transaction
per process. Compilation and tests finish before sampling. All Cargo builds
use Rust 1.100.1 and `CARGO_BUILD_JOBS=6`.

An initial 15-pair sample put the 1,000-statement memory/scalar staging case
at +5.30%; extending every many-statement case to 45 pairs reduced that case
to +0.82%. After the checked-access changes, both binaries were rebuilt and the
entire matrix was sampled again. The final-code table below uses 45 fresh pairs
for each many-statement case and 31 for each large-statement case, with no
samples discarded. All 24 staging/commit cases meet the ≤5% regression limit:
the largest staging increase is **+2.50%**, and the largest commit increase is
**+4.16%**. These results apply to these fixtures, not every workload.

### Many one-fact statements

| Facts | Storage/value | Stage base → feature (ms) | Change | Commit base → feature (ms) | Change |
|---:|---|---:|---:|---:|---:|
| 1,000 | memory/scalar | 0.917 → 0.929 | +1.38% | 0.919 → 0.920 | +0.11% |
| 1,000 | memory/ref | 1.386 → 1.391 | +0.41% | 1.078 → 1.030 | -4.44% |
| 1,000 | file/scalar | 0.942 → 0.931 | -1.21% | 2.449 → 2.430 | -0.80% |
| 1,000 | file/ref | 1.374 → 1.380 | +0.46% | 2.598 → 2.569 | -1.15% |
| 10,000 | memory/scalar | 9.391 → 9.349 | -0.46% | 11.305 → 11.221 | -0.75% |
| 10,000 | memory/ref | 12.693 → 12.817 | +0.97% | 12.116 → 12.090 | -0.21% |
| 10,000 | file/scalar | 9.393 → 9.376 | -0.18% | 14.896 → 14.658 | -1.60% |
| 10,000 | file/ref | 11.210 → 11.173 | -0.34% | 14.089 → 13.769 | -2.27% |
| 50,000 | memory/scalar | 41.461 → 41.456 | -0.01% | 59.170 → 57.819 | -2.28% |
| 50,000 | memory/ref | 56.385 → 57.722 | +2.37% | 66.614 → 67.218 | +0.91% |
| 50,000 | file/scalar | 41.138 → 40.625 | -1.25% | 70.489 → 69.828 | -0.94% |
| 50,000 | file/ref | 59.130 → 60.607 | +2.50% | 80.470 → 82.019 | +1.93% |

### Single large statements

| Facts | Storage/value | Stage base → feature (ms) | Change | Commit base → feature (ms) | Change |
|---:|---|---:|---:|---:|---:|
| 1,000 | memory/scalar | 0.566 → 0.509 | -9.97% | 0.585 → 0.575 | -1.69% |
| 1,000 | memory/ref | 0.782 → 0.738 | -5.66% | 0.632 → 0.619 | -2.02% |
| 1,000 | file/scalar | 0.536 → 0.484 | -9.72% | 2.197 → 2.168 | -1.35% |
| 1,000 | file/ref | 0.747 → 0.697 | -6.65% | 2.193 → 2.218 | +1.13% |
| 10,000 | memory/scalar | 5.303 → 4.847 | -8.59% | 6.880 → 6.788 | -1.34% |
| 10,000 | memory/ref | 8.468 → 8.103 | -4.31% | 7.957 → 7.821 | -1.71% |
| 10,000 | file/scalar | 5.161 → 4.842 | -6.19% | 9.930 → 9.792 | -1.38% |
| 10,000 | file/ref | 8.246 → 7.852 | -4.77% | 11.638 → 11.449 | -1.62% |
| 100,000 | memory/scalar | 63.686 → 57.651 | -9.48% | 116.822 → 115.793 | -0.88% |
| 100,000 | memory/ref | 95.282 → 90.846 | -4.66% | 124.713 → 122.134 | -2.07% |
| 100,000 | file/scalar | 65.088 → 59.381 | -8.77% | 139.971 → 139.684 | -0.20% |
| 100,000 | file/ref | 91.434 → 89.186 | -2.46% | 195.593 → 203.729 | +4.16% |


## Verification procedure

All native and cross-target checks use Rust 1.100.1 and `CARGO_BUILD_JOBS=6`.
Full suites use `RUST_TEST_THREADS=6`. No release-profile tests are run.
The bound-4 structural verifier uses `CARGO_PROFILE_TEST_OPT_LEVEL=2` and
`CARGO_PROFILE_TEST_DEBUG_ASSERTIONS=true`, with a separate test target directory.
This preserves test-profile assertions while accelerating exhaustive enumeration.
The ordinary suite and default-bound verifier retain the default test profile.

The new catch-up test failed first against eager staging: a two-unit budget
incorrectly succeeded because indexing had already happened outside discovery.
After lazy catch-up, it verifies two charged records before failure, one on
resumption, none on a repeat and one after another statement. Existing tests
that explicitly constructed an uncached read view were updated to account for
that first read; they continue to check unchanged lookup results and cached
repeats. Two direct slices introduced during implementation were rejected by
bounds-safety Clippy and replaced with checked accesses.

## Commands and results

Commands below use `cargo +1.100.1`; the environment is described above.

| Command | Result |
|---|---|
| `cargo build` | Passed |
| `cargo test` | 2,251 passed, 23 ignored, 0 failed; 2,274 total |
| `cargo test --features test-hooks` | 2,291 passed, 32 ignored, 0 failed; 2,323 total |
| `cargo test --lib incoming` | 15 passed |
| `cargo clippy --all-targets -- -D warnings` | Passed |
| `cargo fmt --check` | Passed |
| `cargo clippy --target wasm32-unknown-unknown --features browser -- -D warnings` | Passed |
| `cargo test --test grammar_doc` | 10 passed; generated grammar is current |
| `cargo test --test grammar_conformance` | 3 passed |
| `cargo test --lib verifier` | 4 passed at the default bound |
| `MINIGRAF_GRAMMAR_BOUND=4 cargo test --lib verifier` | 4 passed with test optimization and debug assertions retained; 344.69 seconds |
| `cargo doc --no-deps` | Passed; both binding methods absent from rendered public method lists |
| `cargo build --target wasm32-wasip1 --release --bin minigraf` | Passed |
| `cargo build --profile dist` | Base and feature passed; measured sizes above |
| `cargo build --release --manifest-path <harness manifest>` | Both earlier harnesses built against base and feature |

`KNOWN_DRIFT` is empty. All semantic-only witnesses pass; this change adds no
syntax or new semantic-only rejection. Parser, grammar source and generated
grammar remain in sync. Error codes were neither added, removed nor recycled;
QRY-016's reference now covers lazy catch-up and links to the current evidence.

The initial unoptimized bound-4 enumeration was stopped for runtime and replaced
by the completed optimized test-profile run above. The only persistent Cargo
warning is that the bench profile's `panic` setting is ignored. Browser and WASI
runtime tests were not run; their build/lint results are listed above. Ordinary
query latency was not remeasured. The performance claim is limited to the
specified staging/commit fixtures without intervening reads.

No commit, push, branch switch or documentation-site change was made.

## Changed files

- `src/graph/storage/staged.rs`, `src/graph/storage.rs`: lazy append-only read
  cache, captured prefixes and locked readers; geometric merging removed.
- `src/db.rs`, `src/db/update.rs`, `src/query/datalog/executor.rs`,
  `src/browser/mod.rs`: base staging path, charged catch-up before snapshots,
  callback rejection before catch-up, and hidden native binding methods.
- `src/db/update_tests.rs`, `src/db/update_tests/cascade.rs`,
  `src/db/incoming_tests.rs`, `src/query/engine/order_tests.rs`,
  `tests/update_test.rs`, plus tests in `src/db.rs`: catch-up accounting,
  retained/concurrent prefixes, growth assertions and the moved API example.
- `CHANGELOG.md`, `CLAUDE.md`, `docs/TEST_COVERAGE.md`,
  `docs/ERROR_REFERENCE.md`, this report and
  `docs/superpowers/specs/2026-12-09-944-derived-writes-design.md`: current
  behavior, acceptance criteria, accounting, counts and evidence.
- `README.md`, `ROADMAP.md`, `docs/CONFIGURATION.md`: derived-write advertising
  removed for the undocumented preview.
