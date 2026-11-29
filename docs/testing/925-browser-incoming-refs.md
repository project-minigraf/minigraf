# #925 core browser incoming references

PR 1 only, based on core `353bd58be48dac043fa131305f620324eacbadff`.
The [design](../superpowers/specs/2026-11-29-925-incoming-ref-parity-design.md)
is unchanged. No native public API, storage format, grammar, dependencies or
write-time index maintenance changed.

## Behavior and acceptance coverage

`BrowserWriteTransaction.incomingRefs` returns a plain JS object with the
`IncomingRefs` TypeScript discriminated union. The native and browser paths
call the same `db::incoming_refs` helper over a snapshot and borrowed staging.
It walks only the target's committed, pending and staged records, without a
staged read view or failed-flush write admission.

| Criteria | Evidence |
|---|---|
| AC1–5, AC15, AC17 | `incoming_refs_js_budgets_and_precedence`, `incoming_refs_in_memory_lifecycle`, `incoming_refs_persistent_reopen_and_lifecycle`; generated declaration check in `tests/browser/incoming_refs.ts` |
| AC18 | `transaction_reentry_through_js_is_int001`, `transaction_callback_close_is_busy_and_js_free_discards`; existing database guard and lifecycle tests |
| AC19 | `incoming_refs_after_failed_indexeddb_flush`, separate from rejected-statement coverage |
| AC20 | `incoming_refs_matches_owned_transaction`: fixed statement sequences, canonical UUID strings, exact link sets, ignored valid time, non-Ref exclusions, rejected statements, commits, rollbacks and checkpoints |
| AC21 | `incoming_refs_unrelated_growth_is_bounded`: 10,000 unrelated scalar/Keyword/other-target Ref facts; unchanged records examined and independent enumeration, allowing one committed prefix-end probe |
| AC24–25 | Native suite, browser suites, lint/build/type checks, sizes and synchronized core docs below |

The persistence helper runs IndexedDB on the main thread and OPFS in the
worker build. The failed-flush case explicitly uses IndexedDB in both builds.
All eight added tests run in both contexts; the native test inventory is unchanged.

## Test-first findings

Before changing transaction receivers, the generated-JS reentry regression
failed in Firefox with:

```text
execute: Error: recursive use of an object detected which would lead to unsafe aliasing in rust
```

After adding the per-transaction `RefCell` guard and shared receivers, the
same test advanced through `execute`, `commit` and `rollback`, then failed
because `incomingRefs` did not yet exist. Adding the lookup made all four
methods report `[INT-001]`, with the transaction still usable afterwards.
The test passes the actual JS transaction object to a `js_sys::Function`.

A subsequent boundary regression passing a non-string UUID target failed
with `Error: expected a string argument, found object` in generated glue.
All three lookup arguments now arrive as uncoerced `JsValue`s and are
validated after reentry and lifecycle checks. Their generated TypeScript
types remain `string, number, number`; `rollback(): void` also remains unchanged.

## Local verification — 2026-11-29

Builds used `CARGO_BUILD_JOBS=4` and offline Cargo resolution. Default compiler:
Rust 1.94.0; size comparison also used installed Rust 1.99.1. No release-mode
tests were run.

A second run outside the sandbox repeated `wasm-pack test --headless
--firefox --features browser` (103 passed) and the worker build with `--lib`
(136 passed), the strict browser and `wasm32-wasip1` Clippy runs, and the two
commands of the CI declaration step from an empty output directory:
`wasm-pack build --dev --target web --out-dir target/browser-types --features
browser`, then the `tsc` command below. All passed. The `wasm32-wasip1` tests
were not run locally (no Wasmtime). On a second Linux x86_64 host with Rust
1.100.0, `cargo fmt --check`, `cargo build` and `cargo test` passed (2,190
passed, 0 failed, 23 ignored), and the `dist` binary was 1,254,416 bytes both
at the base and with this change.

| Command | Result |
|---|---|
| `cargo build --offline` | Pass |
| `cargo test --offline` | 2,190 passed, 0 failed, 23 ignored, including examples and doctests |
| `cargo clippy --offline --all-targets -- -D warnings` | Pass |
| `cargo fmt --check` and `git diff --check` | Pass |
| `cargo clippy --offline --target wasm32-unknown-unknown --features browser -- -D warnings` | Pass |
| `cargo clippy --offline --target wasm32-unknown-unknown --features browser --all-targets` | Fails in the existing native-only `benches/incoming_refs_write.rs`: unavailable `criterion`, `tempfile`, file APIs and consequential type errors. The benchmark and Cargo manifest are unchanged. |
| `cargo test --offline --target wasm32-unknown-unknown --features browser --lib --no-run` | Pass |
| `RUSTFLAGS='--cfg minigraf_browser_worker' cargo build --offline --target wasm32-unknown-unknown --features browser --lib` | Pass |
| `cargo test --offline --target wasm32-unknown-unknown --features browser --lib` with the browser runner | Firefox: 103 passed, 0 failed |
| Same test command with `RUSTFLAGS='--cfg minigraf_browser_worker'` | Firefox worker: 136 passed, 0 failed |
| `tsc --strict --noEmit --target ES2020 --lib ES2020,DOM,ESNext.Disposable --moduleResolution node tests/browser/incoming_refs.ts` | Pass against generated release-library declarations, TypeScript 5.9.3 |

The runner was cached `wasm-bindgen-test-runner` 0.2.130, with geckodriver
0.36.0 and Firefox 161.0. `CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER` and
`GECKODRIVER` pointed to these binaries; `WASM_BINDGEN_USE_BROWSER=1` and
`WASM_BINDGEN_TEST_ONLY_WEB=1` selected headless browser execution. The worker
run also set `WASM_BINDGEN_TEST_TIMEOUT=180`. Running the local loopback test
server required execution outside the filesystem/network sandbox.
`wasm-pack test` itself could not install into its read-only tooling cache
in the sandbox, so the table's browser rows use the equivalent runner commands.
Chrome and Safari were not run locally; their existing CI lanes remain.

## Size comparison

Both native comparisons use `cargo build --offline --profile dist --bin minigraf`.
The Rust 1.99.1 baseline was built from a `git archive` of the base with the
same resolved Cargo lockfile; the package was rebuilt for the changed source.
Browser builds use `cargo build --offline --target wasm32-unknown-unknown
--features browser --release --lib`, then wasm-bindgen 0.2.130 `--target web`.
No wasm-opt pass or new size threshold was applied.

| Artifact | Before (bytes) | After (bytes) | Delta |
|---|---:|---:|---:|
| Native dist, Rust 1.99.1 | 1,252,144 | 1,252,144 | 0 |
| Native dist, Rust 1.94.0 | 1,289,768 | 1,289,768 | 0 |
| Browser raw `.wasm`, Rust 1.94.0 | 1,741,290 | 1,752,301 | +11,011 |
| Browser wasm-bindgen `_bg.wasm`, Rust 1.94.0 | 1,103,687 | 1,111,681 | +7,994 |

Rust 1.99.1 meets the 1,280,000-byte native gate. Rust 1.94.0 exceeds it on
both the unchanged base and this change; no native size increase was observed.
