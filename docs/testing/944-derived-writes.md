# Bounded derived writes verification (#944)

Updated 2026-12-10. Assert/retract conflicts take precedence over write-cap
exhaustion, with discovery still bounded by work and memory. Template attribute
variables may hold Keywords bound from value positions. The browser UDF test
uses `js-ref?` to avoid the reserved built-in name. The transaction example
remains an executable rustdoc test.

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
| 10 | `update_work_budget_paths`, `update_rejected_candidates_and_template_attempts`, `update_stored_relation_candidates`, `update_setup_probes_are_bounded`, `update_staged_merge_examinations_are_bounded` |
| 11 | `update_write_budget`, `update_conflict_precedes_write_budget_in_either_binding_order` |
| 12 | `update_memory_budget`, `update_memory_budget_duplicate_bindings`, `update_history_run_bounded`, `update_committed_history_and_live_group_bounded`, `update_value_probe_setup_bounded` |
| 13 | `update_limit_boundaries`, `work_counter_boundaries`, `update_bind_errors_and_overrides` |
| 14 | `update_failed_statement_reusable`, `update_fault_atomicity` |
| 15 | `update_commit_rollback_reopen`, `update_wal_replay` |
| 16 | `type_predicates_ref_keyword` and its representative, reserved-name, textual/expression/imported-binder cases |
| 17 | `update_message_cascade` |
| 18 | `update_unrelated_growth`, `update_unrelated_growth_attribute_overlay`, `ref_probe_preserves_edge_representatives` |
| 19 | `staged_reads_incremental`, `staged_snapshot_keeps_its_prefix_and_defaults`, `staged_index_batches_resume_in_both_orders`; staging deviation below |
| 20 | `update_model`, `update_model_lifecycle` (forced promotions require `test-hooks`) |
| 21 | Grammar conformance, `grammar_doc_is_current`, bounded parser verifier; `KNOWN_DRIFT` remains empty |
| 22 | Native build/test/Clippy/fmt below; file/WAL formats unchanged; additive transaction API |
| 23 | Registry/reference tests cover all 11 new codes: PRS-126–129, QRY-016–020, API-028/029; no codes removed or reused |
| 24 | Distribution measurement below: gate passes with 7,040 bytes of headroom |
| 25 | Core documentation and public rustdoc; site changes applied in the docs repository worktree on `docs/944-update-statement` |

The integration tests live in `tests/update_test.rs`, `tests/update_model_test.rs`,
`tests/update_plan_test.rs` and `tests/type_predicates_test.rs`; internal discovery
and cascade tests are in `src/db/update_tests.rs` and its `cascade.rs` module.
The model uses an independent fact-state model. Growth tests include 100,000
unrelated facts and independent examination counters.

## Distribution size

`.github/workflows/binary-size.yml` installs `dtolnay/rust-toolchain@stable`
and runs `cargo build --profile dist`. The release workflow runs cargo-dist
with that profile; it inherits full LTO, `opt-level = "z"`, one codegen unit,
`panic = "abort"` and symbol stripping. No profile or gate was changed.
The stable distribution manifest dated 2026-11-27 resolves to **Rust 1.100.1**
(`20ddd0171`, 2026-11-25), LLVM 23.1.5. Both definitive builds explicitly use 1.100.1.

```sh
CARGO_BUILD_JOBS=6 cargo +1.100.1 build --profile dist
stat -c %s target/dist/minigraf
```

| Revision | Bytes | Headroom against 1,280,000 |
|---|---:|---:|
| Base `de068550d` | 1,255,120 | 24,880 |
| Feature before reduction (`f48c0187b`) | 1,283,376 | −3,376 |
| Current feature | 1,272,960 | 7,040 |
| Final feature − base | +17,840 | +17.422 KiB |

**AC24 passes.** The reduction is **10,416 bytes (10.172 KiB)**. The current
conflict-precedence change leaves that size unchanged. Both base and feature
were rebuilt on 2026-12-10 with the command above and checked against the
unchanged CI gate. The base source was a temporary `git archive` of `de068550d`,
removed afterward. Both builds used the same compiler and profile; local results
do not reproduce every library/linker detail of GitHub's Ubuntu runner.

The earlier `cargo-bloat 0.12.1` comparison used symbol-preserving diagnostic
binaries, not gate artifacts. Their `.text` grew from 888,806 to 910,166 bytes
(+21,360). It identified parser inlining and pending/staged reader
specializations as reduction candidates: `Minigraf::execute` grew from 9,243 to
16,657 bytes, and six `RunWalk::run` specializations totaled 3,992 bytes.
Inlining moves code between symbols, so those differences are not additive.

Each retained change was measured separately with the dist command above:

| Change, cumulative | Dist bytes | Saving from preceding retained build |
|---|---:|---:|
| Shared cold `coded_error` wrapper, including `anyhow::Error::new` | 1,275,984 | 7,392 |
| Outline `parse_whole_command` | 1,275,264 | 720 |
| Vector for the small set of update section names | 1,274,064 | 1,200 |
| Format section errors without an intermediate `String` | 1,274,000 | 64 |
| Share run-walker iterator interfaces; counted pending keys use borrowed `Cow` | 1,272,960 | 1,040 |

The run walker retains its counted/uncounted compile-time distinction. Counted
pending and staged input now have the same key representation, and iterator
types no longer specialize the walk body. The record/candidate charges and
independent test instrumentation are unchanged. Fact-data maps retain standard
`RandomState`; only the parser's bounded list of section names changed container.

Experiments that saved no bytes or increased size were reverted: outlining the
optional charge helper or operator examination helper (no saving), dynamic
predicate inspection alone (+64), sharing the staged merge loop (+928),
outlining `parse_update` (+176), outlining public error conversion (no saving),
and allocation-free type-predicate inspection (+48). These deltas are against
the retained build at the time, not against the initial feature binary.

## Ordinary-query latency

These measurements precede the conflict-precedence change; they were not rerun.

The existing four-query harness was rebuilt with Rust 1.100.1, `opt-level = 3`,
full LTO and one codegen unit for base, the unchanged starting feature, and the
final feature. It checks exact row counts (1/100/1/16) for a point query,
a two-pattern join, a sum aggregate and a recursive reachability query over
1,000 entities plus a 16-edge chain. Both in-memory pending data and checkpointed
file data are measured. Each process warms for 200 ms; 15 process groups take
40 interleaved samples per binary/query/storage case, alternating binary order. A sample targets 15 ms of query execution. Compilation and tests finish
before sampling starts.

The local-only harness is `target/944-ordinary-harness/src/main.rs`; the local-only
comparison driver and raw samples are `target/944-size-queries.py` and
`target/944-size-queries.csv`. These files are not repository artifacts.
Builds use `cargo build --release --manifest-path
target/944-ordinary-harness/Cargo.toml` with separate targets; the base harness
points to the temporary base sources. These are application-style optimized
builds, not release-mode tests or replacements for the dist size artifact.

| Storage/query | Base (µs) | Before reduction (µs) | Final (µs) | Final vs before | Final vs base |
|---|---:|---:|---:|---:|---:|
| memory/point | 3.613 | 3.503 | 3.518 | +0.41% | -2.64% |
| memory/join | 262.021 | 146.341 | 145.496 | -0.58% | -44.47% |
| memory/aggregate | 369.316 | 271.971 | 273.559 | +0.58% | -25.93% |
| memory/recursive | 436.236 | 442.645 | 437.715 | -1.11% | +0.34% |
| file/point | 10.571 | 10.720 | 10.524 | -1.82% | -0.44% |
| file/join | 790.535 | 788.965 | 784.728 | -0.54% | -0.73% |
| file/aggregate | 174.175 | 175.944 | 173.292 | -1.51% | -0.51% |
| file/recursive | 3014.202 | 3031.330 | 3002.200 | -0.96% | -0.40% |

All eight cases pass the 2% regression limit against both comparisons. The
largest increase is 0.58% against the starting feature and
0.34% against base. These are local medians, not guarantees for
other queries, CPUs or storage configurations.

## Staging cost

These measurements precede the conflict-precedence change; they were not rerun.

The same optimized harness was built against base and feature with Rust 1.100.1,
`opt-level = 3`, using one literal fact per statement, scalar/Ref values, memory
and file databases, auto-checkpoint disabled and a 1,000,000-fact promotion
threshold. Inputs were constructed before timing. The local-only harness was built with `cargo +1.100.1 build --release --manifest-path
target/944-bench/Cargo.toml`, using separate base/feature `CARGO_TARGET_DIR`s.
Staging and commit were timed
separately with `Instant`; database close was excluded. Fifteen process pairs
per case alternated execution order. These are local medians, not CI guarantees.

| Statements | Storage/value | Stage base → feature (ms) | Change | Commit base → feature (ms) | Change |
|---:|---|---:|---:|---:|---:|
| 1,000 | memory/scalar | 0.838 → 1.067 | +27.37% | 0.764 → 0.755 | -1.15% |
| 1,000 | memory/ref | 1.156 → 1.396 | +20.68% | 0.919 → 0.848 | -7.67% |
| 1,000 | file/scalar | 0.762 → 0.970 | +27.34% | 2.436 → 2.453 | +0.68% |
| 1,000 | file/ref | 1.107 → 1.349 | +21.87% | 2.510 → 2.432 | -3.08% |
| 10,000 | memory/scalar | 7.865 → 10.892 | +38.49% | 10.125 → 10.062 | -0.62% |
| 10,000 | memory/ref | 10.792 → 15.357 | +42.30% | 11.671 → 11.367 | -2.60% |
| 10,000 | file/scalar | 8.054 → 11.119 | +38.05% | 13.796 → 14.031 | +1.70% |
| 10,000 | file/ref | 11.237 → 15.510 | +38.03% | 15.677 → 15.281 | -2.53% |
| 50,000 | memory/scalar | 42.128 → 63.827 | +51.51% | 74.522 → 72.993 | -2.05% |
| 50,000 | memory/ref | 61.210 → 96.623 | +57.85% | 87.720 → 89.841 | +2.42% |
| 50,000 | file/scalar | 41.269 → 65.639 | +59.05% | 87.548 → 86.375 | -1.34% |
| 50,000 | file/ref | 63.152 → 93.479 | +48.02% | 108.247 → 122.232 | +12.92% |

The staging deviation is reported under AC19; it exceeds 5%. It justifies the
known-cost note in CHANGELOG and configuration docs. It does not establish
performance for batched statements, promotion or every storage/device layout.
Local-only raw samples and the harness remain in `target/944-final-staging.csv`,
`target/944-final-compare.py` and `target/944-bench/src/main.rs`; they are not
repository artifacts.

## Documentation site

The fetched site base was `a66ec3808a785b0e09061fbe12f5cdbd5aef8841`
(`origin/main`). The changes extend `content/datalog-reference.md`,
`content/cookbook-application-workflows.md` and `content/architecture.md`, all
inside `@since v3.1.0` blocks. `site.toml` adds an unreleased `v3.1.0` entry
with `git_ref = "origin/main"`, following the existing development-preview
convention and keeping the published alpha and unreleased 3.0.0 entries.
The cookbook uses the acceptance cascade's rule/statement structure, including
the edge-local `ref?` guards that exclude Keyword aliases at every level.

The changes are applied in the docs repository's own worktree on branch
`docs/944-update-statement`.

Existing site validation: `cargo test` passed **33 tests**; `cargo run -- build`
and its integrated link checks passed for **16 versions, 454 pages**. Rendered
heading checks confirmed the added sections appear in v3.1.0 and not v3.0.0.
These checks were not rerun for the core changes. Site browser end-to-end tests
were not run; no site runtime code changed.

## Commands and final checks

All Cargo commands used `CARGO_BUILD_JOBS=6` and Rust 1.100.1.

| Command | Result |
|---|---|
| `cargo build` | Passed |
| `cargo test` | 2,252 passed, 0 failed, 23 ignored; 2,275 total |
| `cargo test --test update_test` | 25 passed; the new conflict test first failed with QRY-017, then passed with QRY-018 |
| `cargo clippy --all-targets -- -D warnings` | Passed |
| `cargo fmt --check` | Passed |
| `cargo clippy --target wasm32-unknown-unknown --features browser -- -D warnings` | Passed |
| `cargo doc --no-deps` | Passed; no rustdoc warnings |
| `cargo build --profile dist` | Passed for base and feature; feature 1,272,960 bytes, below 1,280,000 |
| `cargo test --target wasm32-unknown-unknown --features browser --no-run` | Browser test compilation passed |
| `RUSTFLAGS="--cfg minigraf_browser_worker" WASM_BINDGEN_TEST_TIMEOUT=180 cargo test --target wasm32-unknown-unknown --features browser --lib --no-run` | Worker test compilation passed |
| `cargo build --target wasm32-wasip1 --release --bin minigraf` | Passed |
| `cargo test --features test-hooks --test update_plan_test --test update_model_test --test type_predicates_test` | 9 passed; plan permutations, forced-promotion model and predicate representatives |

`wasm-pack --version` reports command not found. `firefox --version` fails because
the Snap launcher cannot create its required directories in the sandbox.
Browser runtime tests therefore remain unverified. When those tools are
available, the CI commands are:

```sh
CARGO_BUILD_JOBS=6 wasm-pack test --headless --firefox --features browser
CARGO_BUILD_JOBS=6 RUSTFLAGS="--cfg minigraf_browser_worker" WASM_BINDGEN_TEST_TIMEOUT=180 wasm-pack test --headless --firefox --features browser --lib
```

The browser test `a_ref_reaches_javascript_as_its_uuid` still checks the Ref's
JavaScript type and UUID representation, using `js-ref?`. The only remaining
registrations of `ref?`/`keyword?` deliberately assert INT-040 in
`type_predicates_ref_keyword_reserved_names` (AC16).

Cargo prints the manifest warning that the bench profile's `panic` setting is
ignored. Browser test compilation reports nine unused-import/dead-code warnings;
the required native and browser Clippy commands pass with `-D warnings`.
No release-mode tests or WASI runtime tests were run. The optional uncharged-read
denial hook was not added; the existing independent work-accounting tests remain
in place. The known staging deviation above remains open. Site and performance
measurements were not rerun. No commit, push or branch switch was performed.
