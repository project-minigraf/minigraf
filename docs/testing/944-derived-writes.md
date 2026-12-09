# Bounded derived writes verification (#944)

Measured on Linux x86_64, 2026-12-09. No runtime behavior changes were retained
in this documentation/measurement update. Public rustdoc now covers both
transaction binding methods, `DatalogUpdate`, the command variant and the two
predicate variants. The transaction example is an executable rustdoc test.

## Acceptance mapping

| AC | Tests or verification |
|---|---|
| 1 | `update_syntax_accept_reject`, `update_syntax_errors` |
| 2 | `update_entry_points`, `update_typed_bindings`, `update_read_only_rejected`, `update_repl_rejects`, `update_execute_rejects_unbound_slots`, `transaction_execute_with_keeps_owned_reentry_guard` |
| 3 | `update_rejects_udfs`, `update_rejects_nested_udfs_before_empty_discovery`, `update_rejects_aggregate_callback` |
| 4 | `update_statement_snapshot` |
| 5 | `update_query_parity`; `update_query_parity_across_plans_and_magic_sets` with `test-hooks` |
| 6 | `update_template_validation`, `update_template_attribute_slot_and_exact_refs` |
| 7 | `update_duplicates_and_conflicts` |
| 8 | `update_valid_time`, `update_retract_history`, `update_legacy_windows` |
| 9 | `update_empty_match` |
| 10 | `update_work_budget_paths`, `update_rejected_candidates_and_template_attempts`, `update_stored_relation_candidates`, `update_setup_probes_are_bounded`, `update_staged_merge_examinations_are_bounded` |
| 11 | `update_write_budget` |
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
| 22 | Native build/test/Clippy/fmt below; no file/WAL or API behavior changes in this update |
| 23 | Existing error registry/reference tests; no error codes added or changed in this update |
| 24 | Distribution measurement below: gate fails |
| 25 | Core documentation and public rustdoc review; site validation below, requested destination blocked by filesystem permissions |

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
(`20ddd0171`, 2026-11-25), LLVM 23.1.5. The installed `stable` alias was stale
(1.99.1), so both definitive builds explicitly used 1.100.1.

```sh
CARGO_BUILD_JOBS=6 cargo +1.100.1 build --profile dist
stat -c %s target/dist/minigraf
```

| Revision | Bytes | Headroom against 1,280,000 |
|---|---:|---:|
| Base `de068550d` | 1,255,120 | 24,880 |
| Feature | 1,283,376 | −3,376 |
| Delta | +28,256 | +27.594 KiB |

**AC24 is not met.** A temporary local shared clone and detached base worktree
were used because the original repository's Git metadata is read-only in this
session. Base sources and targets were under `/home/aditya/tk011`, not `/tmp`;
they were removed after measurement. The feature target stayed in this worktree.
Toolchain and target were the same; a local build does not reproduce every
library/linker detail of GitHub's Ubuntu runner.

`cargo-bloat 0.12.1` was installed in the worktree and run on both revisions
with `--profile dist -n 0 --message-format json` and separate diagnostic targets.
Its symbol-preserving binaries are diagnostic, not gate artifacts. `.text`
grew from 888,806 to 910,166 bytes (**+21,360**). Symbol sizes include compiler
inlining decisions; movement between symbols is not independently additive:

| Symbol | Base bytes | Feature bytes |
|---|---:|---:|
| `Minigraf::execute` | 9,243 | 16,657 |
| `Join::next_batch` | 9,011 | 10,309 |
| `Snapshot::pending_attribute_count` | 338 | 1,522 |
| `engine::plan::clauses` | 1,088 | 2,206 |

`parse_whole_command` was an 11,353-byte symbol in base and was inlined in the
feature; `parse_query` became a separate 8,438-byte symbol. New `RunWalk::run`
specializations total 3,992 bytes across counted/un-counted EAVT/AEVT and
merged staged iterators. These identify parser inlining and pending/staged
reader specialization as concrete reduction targets, not a proven saving.

Two isolated code-generation experiments were measured and reverted:
`#[inline(never)]` on `parse_update` produced 1,283,008 bytes (−368), and on
`parse_whole_command` produced 1,282,624 bytes (−752). Neither passed the gate.
Proposed next reduction: share the counted pending/staged run-walking body
across iterator representations, retaining the specialized ordinary uncounted
path. Recheck exact examination counts, frozen query answers and ordinary-query
latency as well as size; dynamic dispatch may trade throughput for code size.
This structural change was not made in a documentation-only update. Hot-path
fact maps continue using standard `RandomState`.

## Staging cost

The same optimized harness was built against base and feature with Rust 1.100.1,
`opt-level = 3`, using one literal fact per statement, scalar/Ref values, memory
and file databases, auto-checkpoint disabled and a 1,000,000-fact promotion
threshold. Inputs were constructed before timing. The harness was built with `cargo +1.100.1 build --release --manifest-path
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
Raw samples and the harness remain in `target/944-final-staging.csv`,
`target/944-final-compare.py` and `target/944-bench/src/main.rs` in this workspace.

## Documentation site

The fetched site base was `a66ec3808a785b0e09061fbe12f5cdbd5aef8841`
(`origin/main`). The changes extend `content/datalog-reference.md`,
`content/cookbook-application-workflows.md` and `content/architecture.md`, all
inside `@since v3.1.0` blocks. `site.toml` adds an unreleased `v3.1.0` entry
with `git_ref = "origin/main"`, following the existing development-preview
convention and keeping the published alpha and unreleased 3.0.0 entries.
The cookbook uses the acceptance cascade's rule/statement structure, including
the edge-local `ref?` guards that exclude Keyword aliases at every level.

The supplied site clone and its `.worktrees` are outside the writable sandbox.
The uncommitted branch `docs/944-update-statement` therefore lives in a temporary
local clone's worktree at `target/944-docs-site` under the core worktree, **not**
the requested sibling-repository path. A patch is at `target/944-docs-site.patch`.
Moving/applying it in the supplied clone remains necessary.

Site `cargo test`: **33 passed**. `cargo run -- build` and its integrated link
checks: **16 versions, 454 pages**, exit 0. A temporary empty `[workspace]` was
needed only because this validation checkout is nested inside the core Cargo
workspace; it was removed afterward and is excluded from the patch. Snapshot
pages were read from existing Git refs, not uncommitted core documentation.
Browser end-to-end tests were not run; no site runtime code changed.

## Commands and final checks

All Cargo builds used `CARGO_BUILD_JOBS=6`. The definitive compiler was selected
through the worktree-local `RUSTUP_HOME=target/944-rustup` and
`RUSTUP_TOOLCHAIN=1.100.1`; the exact native commands are listed below.

| Command | Result |
|---|---|
| `cargo build` | Passed |
| `cargo test` | 2,250 passed, 0 failed, 23 ignored; 2,273 total |
| `cargo clippy --all-targets -- -D warnings` | Passed |
| `cargo fmt --check` | Passed |
| `cargo doc --no-deps` | Passed; no rustdoc warnings |
| `cargo test --features test-hooks --test update_plan_test --test update_model_test --test type_predicates_test` | 9 passed; plan permutations, forced-promotion model and predicate representatives |

Cargo 1.100.1 prints the existing manifest warning that the bench profile's
`panic` setting is ignored. There are no Rust compiler, Clippy or rustdoc
warnings in the final checks. No release-mode tests were run. Browser/WASI
builds and browser runtime tests were not rerun for documentation-only changes.

The site commands were `cargo test --manifest-path target/944-docs-site/Cargo.toml`
and `cargo run --manifest-path target/944-docs-site/Cargo.toml -- build --root
target/944-docs-site --out target/944-site-dist --source-repo <core-worktree>`.
Rendered heading checks additionally prove the three added sections exist in
v3.1.0 and are absent from v3.0.0. Core local-file links and `git diff --check`
pass. No commit, push or core branch switch was performed.
