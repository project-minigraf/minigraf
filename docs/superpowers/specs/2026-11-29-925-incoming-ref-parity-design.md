# Spec — 009-incoming-ref-parity (#925): the #924 incoming-ref lookup in every remaining binding and the browser

**Mission Type:** code (bindings + a small core browser addition) plus docs, across nine repositories.

**Base branches:** `project-minigraf/minigraf` **`v3`**; `minigraf-python`, `minigraf-android`, `minigraf-swift`, `minigraf-node`, `minigraf-c`, `minigraf-wasm`, `minigraf-binding-template` **`v3`**; `minigraf-docs` **`main`**. No `main` (v2.x) backport: this is a new feature. minigraf-java needs no PR; it is the reference (`origin/v3` `364ca6c`, PR #29).

**Deliverables (PRs):**
1. **Core v3**: `BrowserWriteTransaction.incomingRefs`, its wasm-bindgen tests, core docs, and a copy of this spec at `docs/superpowers/specs/2026-11-29-925-incoming-ref-parity-design.md`.
2. **minigraf-python**, 3. **minigraf-android**, 4. **minigraf-swift**, 5. **minigraf-binding-template**: UniFFI lookup, core pin, language surface, tests, README.
6. **minigraf-node**: napi lookup, TypeScript declarations, tests, README.
7. **minigraf-c**: typed C lookup API, regenerated header, tests, README.
8. **minigraf-wasm**: core pin containing PR 1, browser typings, browser consumer test, README, WASI README note.
9. **minigraf-docs**: per-binding and browser examples, WASI note.

Native binding PRs (2–7) do not depend on PR 1 and may start against core `353bd58b`. PR 8 depends on PR 1's merge. Every PR's final pin is a commit on core `v3` (never a PR-branch-only commit; #824 rule G1). Using one common pin, PR 1's merge commit, for all of PRs 2–8 is allowed and simplest to audit.

## 1. User Intent

> /tandemkit:planner #925

#925 (v3.0.0): "Expose the #924 incoming-ref lookup in every remaining binding": Python, Android, Swift, Node, C, wasm/WASI where a write transaction exists, and binding-template. Keep the #924 contract: typed target, two explicit budgets, typed complete/exhausted outcome with no partial links and no message parsing needed, and the existing error codes API-017/API-018/INT-001. Each binding pins a core v3 revision containing #924, adds tests with its consumer test, and updates its README. The docs site gets per-binding examples. "Decide here whether [BrowserDb] gets the lookup and in what form. Record the decision in this issue."

> [Asked whether `BrowserWriteTransaction` gets `incomingRefs` in this mission] Include it.

Why (from #925): Android shares the JVM Kotlin package from v3.0.0, so Kotlin code calling `incomingRefs` must compile against both artifacts. Python is Tier 1. Every earlier binding feature (#180, #181, #824, #872) shipped to all bindings. Browser WASM is also Tier 1 from v3.0.0 (`PHILOSOPHY.md` on v3, the tier table).

## 2. Goal

Every transaction surface a Minigraf user can reach from a language binding offers the same bounded, exact-typed incoming-reference lookup that core and minigraf-java ship. The browser's `BrowserWriteTransaction` is included. The lookup has the #924 semantics: the current write view, scalar Ref only, valid time ignored, two mandatory budgets, and complete or exhausted with no partial list. Callers branch on a typed outcome in their own language. The WASI package stays the auto-commit REPL with no lookup, and says so.

## 3. Context & Investigation Findings

Sources: Claude-01, Codex-01. References are `origin/v3` of each repository unless noted. Several local `v3` branches are stale (core local `v3` is `33b4b165c`, before #924), so start every worktree from `origin/v3`.

### The contract being exposed (core `353bd58be`)
- `src/incoming.rs:6-77`: public `#[non_exhaustive]` `IncomingRefLimits` (two `usize` caps), `IncomingRef {source, attribute}`, `IncomingRefBudget {Links, Records}`, and `IncomingRefs::{Complete{links, records_examined}, Exhausted{budget, records_examined}}`. All are exported at `src/lib.rs:117`.
- `src/db.rs:2394` (`WriteTransaction`) and `:2711` (`OwnedWriteTransaction`) expose `incoming_refs`. `TxState::incoming_refs` (`src/db.rs:2115-2162`) reads three target-local layers in order: committed reader (`incoming_ref_records`, `src/storage/reader.rs:483`), pending (`Snapshot::incoming_pending`, `src/graph/storage.rs:488`) and staged (`Staged.incoming`, maintained at `src/db.rs:2482-2523`). It never builds `Staged::read_view` (`src/db.rs:2528-2544`), which clones every staged fact.
- The full semantics are in `TandemKit/008-incoming-ref-lookup/Spec.md` §4-§5 and in `docs/superpowers/specs/2026-11-28-924-incoming-ref-lookup-design.md`: the definitions of *live link* and *examined record*, AC2-AC15, and the edge cases. **This mission does not change them.** Core already has the semantic, model-based, failed-handle and unrelated-growth tests (`src/db/incoming_tests.rs`). Bindings test marshalling and boundaries, not the whole semantic matrix again.

### Reference binding: minigraf-java (`364ca6c`, pin `353bd58b`)
- `src/lib.rs:1003-1073`: UniFFI `IncomingRef` record (`source`: canonical lowercase UUID string, `attribute`: string), `IncomingRefBudget` enum, and `IncomingRefs` enum with `records_examined: i64`. Unknown future core variants become an `INT-000` error, never a success-shaped result.
- `src/lib.rs:1165-1179` `incoming_refs(target: String, max_links: i64, max_records: i64)`. **Error precedence:** callback reentry (INT-001, before locking), then finished (API-018), then UUID and budget validation (API-017). Budgets go through `to_usize` (`:79-108`): exact caps, negative or unrepresentable → API-017. **Not** the `to_limit` "huge means unlimited" helper.
- Tests: Rust `src/lib.rs:3126+`, `java/src/test/kotlin/.../TransactionTest.kt`, `java/src/test/java/.../JavaInteropTest.java:181`, `consumer-test/src/test/java/ContractTest.java:181`. README sections: `README.md:41-71`, `java/README.md:320-357`.

### UniFFI bindings: Python, Android, Swift, template (all pin `32d71ce0`)
- Python, Android and Swift `src/lib.rs` are **byte-identical** to minigraf-java's `src/lib.rs` before #29 (`364ca6c^1`). The template's `src/lib.rs` is identical apart from its 24-line header comment, which says to keep it identical to the others. Their transaction code is at `src/lib.rs:978-1100` (template `:1002-1121`).
- The pin move from `32d71ce0` brings in every core change since. Java went through the same move in #29.
- Python: `minigraf/__init__.py` re-exports from `.minigraf_ffi`, with `__all__` at `:289-327` and the context-manager transaction at `:209-237,280-287`. Tests: `tests/test_transactions.py`, `consumer-test/contract.py`, `consumer-test/readme_sync.py`. CI: `.github/workflows/ci.yml:54-58`. Python integers are unbounded, so values outside `i64` reach UniFFI's lowering before any Rust check.
- Android: `uniffi.toml:6` uses the same Kotlin package as Java (`../minigraf-java/uniffi.toml:4`). `android/.../Transactions.kt` holds the options overload. Installed-AAR test: `consumer-test/tests/contract.kt:165`, run on an emulator in CI. Android ships 32-bit ABIs, so `usize` is 32 bits there.
- Swift: `Sources/MinigrafKit/MinigrafKit+Transactions.swift` has `withWriteTransaction`. Tests: `Tests/swift/main.swift` and `consumer-test/App/Tests/ConsumerTests/ContractTests.swift:118`. CI generates and compiles the Swift bindings (`ci.yml:69-83`).
- Template: language-neutral. `consumer-test/run.sh:45-65` checks exported symbols of the packaged artifact; there is no runnable language SDK.

### Node (`minigraf-node`, napi-rs, pin `32d71ce0`)
- `src/lib.rs:825-898`: `WriteTransaction { slot: Arc<Mutex<Option<OwnedWriteTransaction>>> }`. Reentry is detected with `try_lock` WouldBlock → INT-001 (`:883-896`); finished → `tx_finished()` (API-018); database `close()` finishes registered transactions.
- `to_limit` (`:25-31`) maps numbers at or above `MAX_SAFE_INTEGER` to `usize::MAX`. That is right for query limits but **wrong** for #924 budgets.
- `index.d.ts` is napi-generated and checked in (`WriteTransaction` at `:260`); `minigraf.d.ts` is hand-written and re-exports and augments it (`package.json` `types`). `package.json` `test` lists the test files explicitly. Tests: `test/transactions.test.mjs`, `consumer-test/contract.cjs:73`.

### C (`minigraf-c`, cbindgen, pin `32d71ce0`)
- `include/minigraf.h:300-338`: opaque `MiniGrafTx`; `minigraf_tx_execute` returns JSON or NULL plus `minigraf_tx_last_error`; `minigraf_tx_free`; INT-001 on reentry from a user function. `src/lib.rs:1733-1810,1888-1967` has the reentry-before-lock helper and per-transaction last error; `minigraf_close` rolls back registered transactions.
- `ci.yml:36-71` compiles a C smoke test against the header (`tests/c/etl_smoke.c`) and **diffs the header against cbindgen 0.29.2** output. Packaged test: `consumer-test/contract.c:192`.

### Browser (core `src/browser/mod.rs`) and wasm packaging
- **The issue's premise is stale.** #824 added `BrowserDb.beginWrite()` → `BrowserWriteTransaction` (`:716-728`, `:963-1050`): synchronous `execute(&mut self)`, Promise `commit()`, synchronous `rollback()`. It holds a `crate::db::Staged`, so the #924 staged target index is already maintained. That field is private to `db.rs` (`src/db.rs:2486`), so a small core integration is needed.
- Browser state is `Rc<Db>` / `RefCell<BrowserDbInner>`, not `Minigraf` (`:56-81,288-305`). Even `openInMemory` uses `PersistentFactStorage<BrowserBackend>` (`:360-368`); OPFS uses the shared committed reader over a worker file backend (`:402-417`). So all three modes have committed, pending and staged layers like native ones, but no WAL and no large-transaction promotion.
- The transaction's query path (`tx_execute`, `:1057-1091`) uses `read_view`. Reusing it would break the bounded-work contract.
- `:109-144` separates admission (closed/busy) from the failed-flush write refusal (`refuse_failed_flush`). While a transaction is open, other `BrowserDb` calls give INT-001 (`:306-316`).
- **Main technical risk:** `execute` takes `&mut self`. If a user function inside a transaction statement calls the *same* transaction object, wasm-bindgen's borrow tracking may throw its own recursive-borrow error before any Rust guard runs. Existing reentry tests (`src/browser/tx_tests.rs:435-475`) call the database, not the transaction. `tx_open` cannot be the guard, since it is true during every legitimate lookup. Codex derived this from the source; nobody has run it yet. The Generator must settle it early through the exported JS.
- `minigraf-wasm/src/lib.rs` is a 4-line re-export of core, so the method must land in **core**. minigraf-wasm pins core `df7e8170`. Browser consumer tests cover Chromium, Firefox and WebKit on Linux and macOS, including OPFS workers (`consumer-test/browser/contract.js`, `opfs-worker.js`; `ci.yml:39-58`).
- WASI: the npm package runs the REPL binary (`wasi-pkg/README.md:27-34`). The #824 maintainer decision (2026-11-10) is auto-commit only, with no transaction commands. WASI packaging checks out `inputs.core-ref` separately (`package.yml:80-88`), which defaults to mutable `v3` (`ci.yml:33`). So the Cargo pin alone does not prove which core the WASI artifact was built from.

### Docs
- Docs site `content/cookbook-application-workflows.md:318-325` says the lookup is core/JVM only, and the examples are at `:439-477`, inside a v3 `@since` block. Also review `content/architecture.md:224` (browser), `content/use-cases.md`, `content/database-tools.md`, and `content/comparison.md` if it has a transactions or bindings matrix.
- Core `ROADMAP.md:76` still lists the JVM and docs as pending #924 deliverables, though both are merged.

### Size
- Core gate on v3: 1,280,000 bytes (1,250 KiB), `.github/workflows/binary-size.yml:17`. The browser addition is `browser`-feature only, so the native gate binary should not change; the PR reports it anyway. No wasm size gate exists, so record the browser `.wasm` size before and after without inventing a threshold.

## 4. Acceptance Criteria

Test names are suggestions. "Binding" means python, android, swift, template, node or c. "Browser" means `BrowserWriteTransaction`. Lowercase *complete*/*exhausted* refer to the #924 outcomes.

**Common to every binding and the browser**

1. **Surface.** The existing transaction object gets the lookup: target entity UUID plus two mandatory budgets (links, records). It returns a typed complete outcome (links, each a canonical lowercase UUID string `source` plus an `attribute` string, and records examined) or a typed exhausted outcome (budget = links or records, records examined, and **no** link list). Callers tell complete, complete-empty, exhausted(links), exhausted(records) and an error apart without parsing JSON or message text. The database object gets no new method.
2. **Semantics equal core.** Each surface returns the core #924 link set for the same statements; the binding converts core's outcome and never re-derives it. Core's own suites already prove the semantic matrix (`src/db/incoming_tests.rs`, model-based, failed-handle), so binding tests prove the marshalling. Tests in each native binding's Rust crate cover at least what minigraf-java's crate tests cover (`incoming_refs_typed_outcomes_and_retry`, `incoming_refs_commit_reopen_and_rollback`, `incoming_refs_invalid_arguments`): two attributes from one source; a Keyword with the same spelling, a UUID-looking String and a `Value::Set` holding the target (all excluded); a staged retraction over committed data (hidden); an unknown target (complete-empty); and canonical lowercase source UUIDs from an uppercase target input. The browser covers the wider list (self-reference, future/expired windows, retract-then-reassert, rejected statement) through AC20's differential test, because the browser path is new core code. Sets are compared, not order.
3. **Budgets are exact caps.** Both are required and non-negative; zero is a real limit; neither has an "unlimited" sentinel or default. With N live links and a sufficient `maxRecords`: `maxLinks = N` → complete; `N-1` → exhausted(links). (With an insufficient `maxRecords`, core returns exhausted(records) first, per #924 AC15; bindings do not change that.) `0,0` on an unknown target → complete-empty with 0 records; `0` records on a target with a link → exhausted(records). Retry with larger budgets gives complete. Records examined never exceeds the records budget. The largest accepted value on a tiny dataset works without proportional allocation. Accepted ranges:
   - UniFFI (Python, Android, Swift, template): signed 64-bit arguments, as minigraf-java. Accepted values are 0 through `min(i64::MAX, usize::MAX)`, so 2^63-1 on 64-bit targets and 2^32-1 on 32-bit targets (Android armv7). Negative or above that → API-017.
   - C: signed `int64_t` budget arguments with the same accepted range and the same API-017 rule, so a negative value is detectable.
   - Node: finite integer `number`s 0 through `Number.MAX_SAFE_INTEGER`. Browser: finite integer `number`s 0 through 2^32-1 (wasm32 `usize`). Fractions, NaN, ±Infinity, negatives and out-of-range values → API-017; `-0` counts as 0. Never truncated, wrapped or saturated. Values at or above `MAX_SAFE_INTEGER` are **not** unlimited (unlike `to_limit`).
   - Python: a public-API test passes `2**63` and `-1` and gets API-017 (`MiniGrafError` carrying `[API-017]`), not an `OverflowError` or a silently coerced value. Wrong Python types (e.g. a `str` budget) may keep Python's ordinary `TypeError`.
4. **Errors and precedence.** Invalid UUID → API-017. A finished transaction → API-018, reported before argument validation. A callback from a user function of one of the transaction's own statements → INT-001, before locking or validation, without blocking, deadlocking or panicking. Tests combine them: invalid arguments (including Python's `2**63`) on a finished transaction give API-018, and from a reentrant callback give INT-001. Node/C: after the database's `close()`, the lookup gives API-018. Read, decode and lock errors stay errors; they never become complete-empty or exhausted. An unknown future core outcome or budget variant becomes an error (as Java's INT-000), never a success-shaped result.
5. **Read-only and lifecycle.** Complete, exhausted and API-017 calls leave the transaction open and usable. The lookup stages nothing, takes no `tx_count`, writes no WAL entry, and (browser) starts no flush. Later statements, commit, rollback, scope-form exit (Python `with`, Kotlin `use`, Swift `withWriteTransaction`) and drop/free behave as they did without the lookup. A transaction used from another thread (UniFFI, C) serializes with other calls without deadlock.
6. **Storage paths through the binding** (native bindings): in-memory staging, and file commit → close → reopen, plus rollback leaving the pre-transaction set. Promotion to a large transaction, WAL recovery, failed handles and the model-based check are core paths the binding only forwards; core's suites cover them and keep passing at the chosen pin. They are not repeated in each binding.
7. **Two-level tests.** Each binding has (a) Rust crate tests for AC2-AC6, including the reentry and finished cases (the Java crate's incoming-ref tests and its reentry UDF `CallsItsTx` are the pattern), and (b) language-level tests through the built package or consumer test: complete, complete-empty, both exhaustion reasons, Keyword exclusion, retry, commit → reopen (file), rollback, and finished error. Plus reentry where the language can register a user function. New test files are run by the existing runners (Node's `package.json` `test` lists files explicitly).
8. **Pins and CI.** The final `Cargo.toml` pin is a core `v3` commit containing #924 (and PR 1, for wasm). Every existing CI job of the repository (`ci.yml`, `package.yml`, consumer tests, cbindgen drift, Android emulator, Swift, browser lanes) is green. Anything the pin move breaks is fixed in the same PR and listed in its description.
9. **READMEs** document the signature, accepted budget ranges, outcome branching, scalar-Ref-only and Keyword exclusion, valid time ignored, "require complete before deleting; retry or abandon on exhausted", the error codes, and that exhaustion does not undo earlier staged writes. Any `readme_sync` check passes with the new example.

**UniFFI-specific**

10. **Same UniFFI contract as Java.** Python, Android, Swift and the template export the same method, record, enums, field names, argument types, outcome semantics and error precedence as minigraf-java v3. No existing exported API of these bindings changes. (Keeping the shared `src/lib.rs` identical across the five UniFFI repositories, as the template's header asks, is the project convention and is recommended; see §8. It is not an acceptance criterion, and a Java PR is not required to restore it.)
11. **Python** exports the outcome, link and budget types from `minigraf` and lists them in `__all__`. The lookup is callable on the object `begin_write()` returns, inside and outside `with`.
12. **Android** source compatibility: the Kotlin call and outcome branching from minigraf-java's README or consumer test (`tx.incomingRefs(target, maxLinks, maxRecords)`, `IncomingRefs.Complete`/`.Exhausted`, `IncomingRefBudget.LINKS`/`.RECORDS`, `recordsExamined`) compiles and runs unchanged against the AAR in `consumer-test/tests/contract.kt`.
13. **Swift**: the generated enum and record are usable with Swift pattern matching, directly and inside `withWriteTransaction`, in `Tests/swift/main.swift` and the packaged `ContractTests.swift`.
14. **Template**: same Rust surface and tests as the other shims; `consumer-test/run.sh` checks the new exported symbols. No language SDK is invented.

**Node and browser (shared JS shape)**

15. **One JS result shape** for Node and the browser: `{ status: 'complete', links: Array<{ source: string, attribute: string }>, recordsExamined: number }` or `{ status: 'exhausted', budget: 'links' | 'records', recordsExamined: number }`. It is a plain object, not a JSON string. The TypeScript declarations (Node `index.d.ts`/`minigraf.d.ts`; the browser's generated typings, augmented if needed) are a discriminated union, so a type-checked consumer narrows on `status`, and reading `links` on the exhausted branch fails to type-check. Each package's consumer test includes a TypeScript-checked snippet, or the equivalent `tsc --noEmit` check over it.

**C-specific**

16. **Typed C result, not JSON.** The header offers a lookup on `MiniGrafTx*` that yields a result object or struct the caller reads with typed accessors or fields: outcome kind, budget, records examined, link count, and each link's source UUID and attribute as NUL-terminated strings. The result owns its strings until one documented disposal function frees it; the result stays readable after the transaction is committed, rolled back or freed. Failure returns a distinguishable value (e.g. NULL or -1) with the message in `minigraf_tx_last_error`; a later successful call clears it. NULL handle, NULL target and invalid UTF-8 target are defined (an error, or a documented no-op for NULL handle, following the existing `minigraf_tx_*` convention). Disposal of NULL does nothing. The regenerated `include/minigraf.h` matches cbindgen in CI. `tests/c/etl_smoke.c` (or a new compiled C test run by CI) and `consumer-test/contract.c` exercise complete-empty, complete with links, both exhaustion reasons, invalid UUID, finished, reentry from a user function, and disposal. Callers never free result-owned strings with `minigraf_string_free`.

**Browser-specific (core PR 1, minigraf-wasm PR 8)**

17. **Browser surface.** `db.beginWrite().incomingRefs(target, maxLinks, maxRecords)` is synchronous and returns AC15's shape. It sees the transaction's earlier statements and works on in-memory, IndexedDB and OPFS databases, including committed-then-reopened data. A finished transaction or a closed database → `[API-018]`. Existing guards are unchanged: other `BrowserDb` calls during the transaction still give `[INT-001]`; commit durability is still the commit Promise; rollback and free still discard.
18. **Browser reentry through the exported JS.** A JS user function, registered on the `BrowserDb` and running inside one of the transaction's own statements, that calls `incomingRefs`, `execute`, `commit` or `rollback` on the **same** `BrowserWriteTransaction` gets an error whose message starts with `[INT-001]`, without a wasm trap, a wasm-bindgen recursive-borrow error or a hang. The transaction stays open and usable afterwards. Tested in the browser test suite through the generated JS bindings, not only by direct Rust calls. If the existing `execute`/`commit`/`rollback` currently surface a different error here, this mission makes them INT-001 too, since it touches the same guard. The PR names that behaviour change in CHANGELOG.
19. **Failed flush.** After an IndexedDB flush failure (the STG-046 state), a lookup on a new transaction over readable state still answers. It does not go through the failed-flush write refusal (a lookup is a read, as #924 AC8a). Closed stays closed. Tested separately from a rejected statement (`tx_tests.rs` / `flush_tests.rs` patterns).
20. **Browser equals native.** For a fixed list of statement sequences (asserts, retracts, Keyword aliases, sets, future/expired windows, a self-reference, retract-then-reassert, a rejected statement, commits, rollbacks, checkpoints — including every browser case AC2 names), the browser lookup returns the same link sets as an in-memory core `OwnedWriteTransaction::incoming_refs` over the same sequence. Tested with a wasm-bindgen differential test, following the #824 B3 pattern.
21. **Browser boundedness.** At fixed target data and budgets, adding ≥10,000 unrelated facts (scalar facts, Keyword values, and refs to other targets) leaves `recordsExamined` unchanged for staged and for committed browser data. Test-only instrumentation of records enumerated and copied during setup (core's existing #924 instrumentation, or equivalent) is also unchanged, with #924's fixed prefix-end-probe allowance. Lookup setup enumerates, copies or indexes no unrelated facts and does no work proportional to the whole staged set (today's `Staged::read_view` does both, `src/db.rs:2528-2540`). The test may run natively against the same browser code path where wasm timing makes 10,000 facts impractical, as long as the code path is the one `BrowserWriteTransaction` uses.
22. **wasm package.** minigraf-wasm pins a core `v3` commit containing PR 1. `consumer-test/browser/contract.js`, run against the packed package in the existing browser lanes (main thread and OPFS worker), covers complete, both exhaustion reasons, Keyword exclusion, retry, commit → reopen, rollback and finished. The browser TypeScript declarations narrow per AC15.

**WASI**

23. **No WASI API.** The REPL gets no new command and no transaction handle. `wasi-pkg/README.md` says the incoming-ref lookup is not available from the REPL (auto-commit, no transactions, #824). It points to Rust compiled for WASI (which has `incoming_refs`) or a transaction-capable binding. Existing WASI tests pass. The PR records the core revision the WASI artifact was built from in validation (because `core-ref` defaults to mutable `v3`), without changing release-tag behaviour.

**Core, compatibility, size, docs**

24. **No regressions.** No file-format, WAL, grammar, Datalog, native-API or error-code change. No existing binding API changes, except AC18 if it applies. Core: all tests, clippy and fmt pass, including the wasm32 browser clippy job. Binary size ≤ 1,280,000 bytes, with before/after bytes in PR 1; browser `.wasm` size before/after is recorded in PR 1 or 8. If PR 1 changes native staging or index maintenance (it should not), #924's write-path measurement and its >5% user-acceptance rule apply.
25. **Docs in sync.**
   - Core: `CHANGELOG.md` (v3 Unreleased: browser lookup; binding parity note); `CLAUDE.md` (test count; browser module note); `docs/TEST_COVERAGE.md`; `ROADMAP.md` (fix the stale #924 line; add #925); `README.md` if it lists browser transaction methods; rustdoc on the browser method; the spec copy.
   - Each binding's README (AC9).
   - Docs site: `content/cookbook-application-workflows.md` gets a Python, Kotlin (Android shares the JVM example), Swift, Node, C and browser example in the existing v3 `@since` block, replaces the "core/JVM only" sentence, and adds the WASI note. Check `content/architecture.md`, `use-cases.md`, `database-tools.md` and `comparison.md` and update where they describe binding or browser transactions. The link check passes.
   - `docs/ERROR_REFERENCE.md` changes only if an error's meaning changes.
26. **Issue record.** #925 gets a comment recording the decisions: BrowserDb included on `BrowserWriteTransaction` (user, 2026-11-29); WASI excluded (REPL auto-commit, #824); shapes per AC15/AC16. After the last PR merges, #925 gets a closing comment listing all the mission's PRs (nine unless the Generator adds an optional Java PR, §8) and each repository's pinned core commit, and is closed by hand.

## 5. Edge Cases & Boundaries

- **Zero records ≠ empty.** An unknown target (absent from every layer) completes with 0 records under `maxRecords = 0`. A target with only dead history may exhaust(records) at 0.
- **Layers cancel.** Committed assertion + staged retraction = no link. Exhausted(links) only after N+1 live links are established in the current view (#924 AC15). Bindings convert core's outcome and never re-derive it.
- **Counts depend on representation.** Checkpoint, promotion and browser flush can change `recordsExamined` for the same links. Cross-binding tests compare sets and the "≤ budget" rule, not exact counts across differently prepared fixtures, except where a single fixture pins them (as Java's test does).
- **Exhaustion keeps earlier writes.** It is not a rollback; scope forms still roll back unless committed. README examples run discovery before staging deletes.
- **32-bit targets.** Android 32-bit ABIs and wasm32 accept at most 2^32-1. A 64-bit-only test value must not be assumed valid everywhere.
- **Python integers** beyond i64 reach UniFFI's lowering first (AC3).
- **C ownership.** A zero-length link list is not failure. Result lifetime is independent of the transaction. Detecting double-free or dangling pointers is not required.
- **Browser has no WAL and no promotion.** Don't copy native WAL or large-transaction requirements onto it. IndexedDB and OPFS keep their distinct persistence rules.
- **Browser during an in-flight commit.** After `commit()` is called the transaction is finished, so the lookup gives `[API-018]`.
- **Test availability.** Android emulator, iOS/macOS Swift, macOS Safari and OPFS lanes run in existing CI runners. A missing local SDK is not a reason to skip a requirement or to claim it passed.

## 6. Key Decisions

| Decision | Rationale |
|---|---|
| Include `BrowserWriteTransaction.incomingRefs` (user, 2026-11-29) | The transaction exists since #824 and shares `Staged`'s target index; browser is Tier 1 from v3.0.0. A database-level lookup would lose discover-then-write. |
| WASI excluded, documented | #824 maintainer decision: REPL auto-commit only. Rust on WASI already has the method. |
| Keep minigraf-java's UniFFI contract unchanged; no Java PR required | Android source compatibility; Java is merged and tested. An optional Java PR only if the Generator chooses to keep the shared shim identical after changing it (§8). |
| UniFFI/C budget range = `0..=min(i64::MAX, usize::MAX)` | Signed 64-bit ABI as Java; detects negatives; 32-bit targets are bounded by `usize`. |
| Bindings test marshalling; core proves semantics | Core's suites already cover the semantic matrix; the browser path is new core code, so it gets the wider differential test. |
| Exact caps; no unlimited sentinel in any binding | #924 budgets are explicit; Java uses `to_usize`. Node/browser `to_limit`-style saturation would change meaning. |
| One JS shape for Node and browser, `status` discriminant | Direct JS use plus TypeScript narrowing, no JSON. `number` suffices: counts never exceed the accepted budget. No BigInt overload. |
| C gets a typed owned result, not JSON | #925 requires a typed outcome with no parsing; JSON would need a parser in C. Representation (opaque + accessors, or tagged struct) is the Generator's choice; lifetime and errors are specified. |
| No new error codes | API-017/018, INT-001 and the existing read errors cover everything (#925). |
| Base `v3`, no backport | New v3.0.0 feature. |

## 7. Out of Scope

- Cascading delete, referential integrity, DEL7/benchmark pins.
- Any change to #924 semantics, core native API, Datalog, grammar, file format or WAL.
- A database-level lookup on any binding; WASI REPL commands; WASI host exports.
- BigInt budget overloads; multi-target lookup, cursors, `:as-of`/valid-time variants, refs inside sets.
- Shared-shim infrastructure, binding deduplication or unrelated numeric-helper cleanup (beyond AC18 if needed).
- Release tagging and publishing.

## 8. Possible Directions & Ideas (non-binding)

- The Java diff (`git -C ../minigraf-java diff 364ca6c^1 364ca6c`) is the model for the UniFFI shims and their tests. Applying its `src/lib.rs` part as-is satisfies AC2's Rust-crate coverage and keeps the five shared shims identical (the project convention). Language-specific checks, such as Python's out-of-i64 budgets, can live in the language wrapper (`minigraf/__init__.py` already adds Python behaviour at `:212-237,278-287`), which keeps the shim shared. If the Generator does change the shared shim, applying the same change to minigraf-java in an extra PR keeps the convention.
- For the browser, a core helper that runs the three-layer walk given the database snapshot and a `&Staged` would let `TxState::incoming_refs` and `BrowserWriteTransaction` share one code path. That would make AC20/AC21 largely follow from core's existing tests. The Generator decides.
- Settle AC18 (the exported-JS reentry behaviour) first: it is the one technical unknown. One option is to check reentry through `Db`'s running state before wasm-bindgen's `&mut` borrow, for example by taking `&self` plus interior mutability for `staged`.
- For C, an opaque `MiniGrafIncomingRefs*` with accessor functions keeps the ABI free to evolve; a tagged struct is also acceptable.
- Order: PR 1 (browser) can run in parallel with PRs 2-7; PR 8 after PR 1 merges; PR 9 last. Use the bench machine for heavy builds (Android/iOS CI runs remotely anyway).
- `test-driven-development` fits the boundary tests; `verification-before-completion` fits the multi-repo CI claims.

## Open Questions

None. Codex approved in round 3; planning rounds: Claude-01/Codex-01, Claude-02/Codex-02, Claude-03/Codex-03.
