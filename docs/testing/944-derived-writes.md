# Bounded derived writes verification (#944)

**2026-12-11:** #1014 made `update` and transaction `execute_with` public Rust APIs for the next 3.0.0-line release. See the [public API design](../superpowers/specs/2026-12-11-1014-public-update-design.md); the original #944 status and evidence below are retained.

Updated 2026-12-11. This is an undocumented preview. Both transaction
`execute_with` methods are hidden from rustdoc; `transaction_execute_with_example`
in `tests/update_test.rs` covers the binding API. Grammar and CHANGELOG
record the syntax; README, CONFIGURATION, ROADMAP and the documentation site
do not document the preview.

## Acceptance mapping

| AC | Tests or verification |
|---|---|
| 1 | `update_syntax_accept_reject`, `update_syntax_errors` |
| 2 | `update_entry_points`, `update_typed_bindings`, `update_read_only_rejected`, `update_repl_rejects`, `update_execute_rejects_unbound_slots`, `transaction_execute_with_keeps_owned_reentry_guard`, browser `update_entry_points_reject` |
| 3 | `update_rejects_udfs`, `update_rejects_nested_udfs_before_empty_discovery`, `update_rejects_aggregate_callback` |
| 4 | `update_statement_snapshot` |
| 5 | `update_query_parity`; `update_query_parity_across_plans_and_magic_sets` with `test-hooks` |
| 6 | `update_template_validation`, `update_template_attribute_slot_and_exact_refs`, `update_template_attribute_from_keyword_value` |
| 7 | `update_duplicates_and_conflicts`, `update_conflict_precedes_write_budget_in_either_binding_order` |
| 8 | `update_valid_time`, `update_retract_history`, `update_legacy_windows` |
| 9 | `update_empty_match` |
| 10 | `update_work_budget_paths`, `update_rejected_candidates_and_template_attempts`, `update_stored_relation_candidates`, `update_setup_probes_are_bounded`, `update_staged_catch_up_is_lazy_and_uncharged` |
| 11 | `update_write_budget`, `update_conflict_precedes_write_budget_in_either_binding_order` |
| 12 | `update_memory_budget`, `update_memory_budget_duplicate_bindings`, `update_history_run_bounded`, `update_committed_history_and_live_group_bounded`, `update_value_probe_setup_bounded` |
| 13 | `update_limit_boundaries`, `work_counter_boundaries`, `update_bind_errors_and_overrides` |
| 14 | `update_failed_statement_reusable`, `update_fault_atomicity` |
| 15 | `update_commit_rollback_reopen`, `update_wal_replay`, `rollback_resets_staged_read_cache` |
| 16 | `type_predicates_ref_keyword` and its representative, reserved-name, textual/expression/imported-binder cases |
| 17 | `update_message_cascade` |
| 18 | `update_unrelated_staged_catch_up_does_not_consume_work`, `update_unrelated_growth`, `update_unrelated_growth_attribute_overlay`, `ref_probe_preserves_edge_representatives` |
| 19 | `staged_reads_incremental`, `staged_snapshot_keeps_its_prefix_and_defaults`, `staged_index_batches_resume_in_both_orders`, `update_staging_keeps_cached_prefix`; medians below |
| 20 | `update_model`, `update_model_lifecycle` (forced promotions require `test-hooks`) |
| 21 | Grammar conformance, `grammar_doc_is_current`, bounded parser verifier; `KNOWN_DRIFT` remains empty |
| 22 | Native build/test/Clippy/fmt below; file/WAL formats unchanged; additive transaction API |
| 23 | Registry/reference tests cover all 11 new codes: PRS-126–129, QRY-016–020, API-028/029; no codes removed or reused |
| 24 | Distribution binary at the final revision: gate passes with 7,920 bytes of headroom |
| 25 | Partial: hidden API with plain maintainer comments and an executable integration example; public rustdoc and documentation-site coverage are absent for the preview |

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

The transaction extends the cache under its write lock before taking a snapshot.
Snapshots share the cache and capture their own fact-prefix length. Read guards
protect each traversal; later extensions cannot change the captured prefix.
The original fact buffer remains owned by the transaction, so retained snapshots
do not cause staging to clone prior facts. Promotion and rollback replace the
cache; retained snapshots continue to hold the old one.

Catch-up is uncharged transaction maintenance, as for ordinary queries. It
indexes already-accepted data at most once per source record, so unrelated
staged volume does not consume an update's `:max-work`. One update may make
one unbudgeted pass over facts staged since the last read. Subsequent discovery
scans charge their ordinary record/candidate costs. The cache is retained
transaction storage, excluded from both `:max-work` and `:query-memory-limit`;
its newly copied entries are not bounded by either budget. Discovery temporaries
remain bounded in entries, not bytes; the memory meter estimates retained query
state, not total memory. Incoming-reference lookup uses `RefPositions` and does not trigger query-cache catch-up.

- **AC18:** `update_unrelated_growth` compares fixed-budget cascade discovery
  with no staged warm-up read. Adding 100,000 other-attribute facts changes
  neither the delta nor charged work on the first update or its repeats.
  Independent events count the first update's 100,000 additional catch-up
  records; discovery events and enumeration excluding catch-up stay unchanged.
  Durable and working-tree same-attribute growth stays local.
  `update_unrelated_staged_catch_up_does_not_consume_work` stages 100,000
  `[:uN :other N]` facts, then `[:t :a 1]`, and derives `[:t :b 1]` with
  `:max-work 1000` and `:max-writes 5` before any read. Charged work equals
  the runs where unrelated facts are absent or committed.
  Pending/staged same-attribute probes may examine that attribute's records
  (#762), checked by `update_unrelated_growth_attribute_overlay`.
- **AC19:** `staged_reads_incremental` checks memory/file and borrowed/owned
  transactions with 100,000 unrelated staged facts. The first read enumerates
  the unindexed prefix once; repeats pay no catch-up. After two new facts,
  catch-up enumerates exactly two additional source records.
  `update_staged_catch_up_is_lazy_and_uncharged` independently checks full
  catch-up with a zero work cap, zero catch-up on repeats, and only the new
  suffix after another statement.
- `staged_snapshot_keeps_its_prefix_and_defaults` checks same-statement duplicate
  reduction, synthetic default times, and a retained snapshot traversed on
  another thread while staging and cache extension proceed. The old snapshot
  sees only its assertion; the later snapshot also sees the retraction.
  `update_staging_keeps_cached_prefix` checks that applying an update does not
  copy unrelated cached facts.
  `rollback_resets_staged_read_cache` checks that a read after internal rollback
  is empty and later staging exposes only the new facts (AC15).

## Distribution size

CI's `.github/workflows/binary-size.yml` runs `cargo build --profile dist` with
stable Rust. Both builds here use Rust 1.100.1, the same dist profile, and the
unchanged 1,280,000-byte gate. The profile uses size optimization, full LTO,
one codegen unit, symbol stripping and aborting panics.

| Revision | Bytes | Headroom |
|---|---:|---:|
| Base `de068550d` | 1,255,120 | 24,880 |
| Final revision (lazy staged cache, uncharged catch-up) | 1,272,080 | 7,920 |
| Feature − base | +16,960 | |

The base build uses a source archive of `de068550d`. Both measurements use
the same compiler and profile; they do not reproduce every CI linker detail.

## Staging cost

The measurements compare `de068550d` with the lazy staged cache before the
rollback reset.
Inputs are constructed before timing. Staging and commit are timed separately;
close/checkpoint-on-drop is excluded. File databases disable auto-checkpoint,
and the transaction promotion threshold is 1,000,000 facts. No reads occur
between staging and commit, so the lazy query cache is never populated.

Many one-fact statements use 45 alternating base/feature process pairs per
case, scalar/Ref values, memory/file storage and `opt-level = 3`. Single large
statements use an owned-transaction harness with full LTO and one
codegen unit, 31 alternating pairs per case and one untimed warmup transaction
per process. All Cargo builds use Rust 1.100.1 and `CARGO_BUILD_JOBS=6`.

The tables use 45 pairs for each many-statement case and 31 for each
large-statement case, with no samples discarded. All 24 staging/commit cases
meet the ≤5% regression limit:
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


## Verification environment

The uncharged catch-up checks use Rust 1.100.0 for full suites and Rust 1.89
for focused `catch_up`/`update_unrelated_growth` runs, with `CARGO_BUILD_JOBS=6`.
Earlier measurements and checks below use Rust 1.100.1. Full suites use
`RUST_TEST_THREADS=6` and the test profile. The browser build uses an isolated
Rust 1.100.0 toolchain and target directory under the worktree.
The bound-4 structural verifier uses `CARGO_PROFILE_TEST_OPT_LEVEL=2` and
`CARGO_PROFILE_TEST_DEBUG_ASSERTIONS=true`, with a separate test target directory.
This preserves test-profile assertions while accelerating exhaustive enumeration.
The ordinary suite and default-bound verifier retain the default test profile.

## Commands and results

Commands use the toolchain named for each run; the environment is described above.

2026-12-11, per-module coverage follow-up (four additional storage unit tests):

Coverage uses `nightly-2026-10-01` with `llvm-tools-preview` and
`cargo-llvm-cov 0.9.1`, matching `.github/workflows/coverage-gates.yml`.
All builds use `CARGO_BUILD_JOBS=6`. Coverage uses
`CARGO_TARGET_DIR=target/coverage-944`; both test runs use
`MINIGRAF_PID_NS_HELPER=/tmp/minigraf-lock-test-examples/debug/examples/pid_ns_helper`.
The nightly was installed with `RUSTUP_HOME=/tmp/minigraf-944-rustup` because
the normal Rustup directory is outside the writable workspace. Normal tests, Clippy and
formatting use Rust 1.100.0.

| Command | Result |
|---|---|
| `cargo +nightly-2026-10-01 build --examples --target-dir /tmp/minigraf-lock-test-examples` | Passed |
| `cargo +nightly-2026-10-01 llvm-cov --branch --no-report` | Passed: 2,234 tests, 19 ignored, 0 failed; this command excludes doctests |
| `cargo +nightly-2026-10-01 llvm-cov report --branch --json --summary-only --output-path /tmp/minigraf-944-after.json` | Passed |
| `cargo +nightly-2026-10-01 llvm-cov report --branch --text` | Inspected storage branch outcomes before and after |
| `python3 scripts/coverage_gates.py coverage-thresholds.toml /tmp/minigraf-944-after.json` | All gates pass; storage branches 92.07%, lines 97.66% |
| `cargo +1.100.0 test --lib graph::storage::tests::` | 55 passed, 0 failed |
| `cargo +1.100.0 test` | 2,257 passed, 23 ignored, 0 failed; 2,280 total |
| `cargo +1.100.0 clippy --all-targets -- -D warnings` | Passed; no code warnings |
| `cargo +1.100.0 fmt --check` | Passed |

The unchanged HEAD `372b5a969` reproduced **88.10% (148/168)** storage branch
coverage; storage was the only failing gate. The final result is
**92.07% (151/164)**, 1.07 percentage points above the unchanged 91% floor.
The four tests in `src/graph/storage.rs` exercise:

- `staged_snapshot_scans_and_ranges_keep_the_captured_prefix`: range reads
  crossing into staged facts, all scan kinds, exact entity/attribute boundaries,
  and resumed live scans after pending and staged stores grow.
- `pending_and_staged_reads_propagate_work_exhaustion`: metering without a
  committed reader, pending/staged index and fact-read exhaustion (`QRY-016`),
  sufficient budgets, and zero-cap attribute counting.
- `staged_fact_lookup_rejects_positions_beyond_its_prefix`: `INT-045` for a
  position present in the enlarged cache but outside the captured prefix,
  and for missing staged storage.
- `staged_timestamp_bounds_keep_the_captured_prefix_when_time_moves_backwards`:
  counter and timestamp filtering over captured staged prefixes, including
  nonmonotonic time without a committed reader.

Three checks in `pending_facts_of_scan` had four unreachable branch outcomes:
entity mismatch, entity/attribute mismatch, and attribute mismatch. Both pending
and staged EAVT/AEVT iterators already stop at those same boundaries before
merging. Removing the duplicate checks preserves behavior. The scan tests passed
before and after their removal. No API, dependency or coverage floor changed.
Cargo retains its existing warning that the bench profile ignores `panic`.

2026-12-11, with uncharged staged catch-up, before the coverage follow-up (Rust 1.100.0):

| Command | Result |
|---|---|
| `cargo build` | Passed |
| `cargo test` | 2,253 passed, 23 ignored, 0 failed; 2,276 total |
| `cargo test --features test-hooks` | 2,293 passed, 32 ignored, 0 failed; 2,325 total |
| `cargo clippy --all-targets -- -D warnings` | Passed |
| `cargo fmt --check` | Passed |
| `cargo build --tests --target wasm32-unknown-unknown --features browser` | Passed; no code warnings |

Focused checks: `cargo test --lib catch_up` (2 passed), and
`cargo test --lib update_unrelated_growth` (2 passed). The QRY-016 registry/reference check passes
in the full suite. The manifest still warns that the bench profile's `panic`
setting is ignored.

Staging/commit benchmarks were not repeated for this change: production code
removes one catch-up charge call and updates the QRY-016 text. The distribution
binary was re-measured at the final revision with Rust 1.100.1: 1,272,080 bytes,
unchanged.

2026-12-10, before the rollback cache reset:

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

`KNOWN_DRIFT` is empty. All semantic-only witnesses pass. Parser, grammar
source and generated grammar are in sync. The lazy-cache revision added no
error codes; the 11 codes added by #944 are listed under AC23. QRY-016's
reference covers lazy catch-up.

The Cargo warning is that the bench profile's `panic` setting is ignored.
Runtime verification on the lazy-cache revision also passed:

| Runtime | Passed | Failed | Ignored |
|---|---:|---:|---:|
| Firefox headless, main thread | 105 | 0 | 0 |
| Firefox headless, dedicated worker (`RUSTFLAGS=--cfg minigraf_browser_worker`, `--lib`) | 138 | 0 | 0 |
| WASI (`wasm32-wasip1`, Wasmtime) | 1,245 | 0 | 7 |

Chrome and Safari runtime verification is left to CI. Ordinary query latency
was not remeasured. The performance claim is limited to the specified staging/commit
fixtures without intervening reads.
