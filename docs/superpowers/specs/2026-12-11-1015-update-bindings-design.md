# Bounded update and typed transaction execution across bindings (#1015)

**Mission Type:** mixed (code in core's browser module and seven binding repositories, plus docs).

**Base branches:** `main` (3.x) in every repository: core `project-minigraf/minigraf` at or after `043d6edc7` (#1016); `minigraf-{java,python,android,swift,node,c,wasm}` and `minigraf-binding-template` `main`; `minigraf-docs` `main`. **No v2.x backport** (new feature). Start every worktree from `origin/main`: several local checkouts are stale (e.g. local binding `main`s still show the pre-alpha git pin `38b10383`, while `origin/main` pins the registry crate `=3.0.0-alpha`).

**Release:** the next 3.0.0-line tag, together with #1014 (user, 2026-12-11). #1015 moves from milestone v3.next to v3.0.0. Docs-site content uses `@since v3.0.0` (if another prerelease is cut first, that release's doc sync moves the boundary, as for #1014).

**Deliverables (PRs, ten):**
1. **Core** (`minigraf`): `BrowserWriteTransaction` runs updates (`execute`) and gains `executeWith`; wasm-bindgen tests; core docs/rustdoc/ERROR_REFERENCE; spec copy at `docs/superpowers/specs/2026-12-11-1015-update-bindings-design.md`.
2. **minigraf-java**, 3. **minigraf-python**, 4. **minigraf-android**, 5. **minigraf-swift**, 6. **minigraf-binding-template**: UniFFI `execute_with`, language conveniences, core pin, tests, consumer tests, README.
7. **minigraf-node**: `executeWith`, declarations, tests, consumer test, README.
8. **minigraf-c**: `minigraf_tx_execute_with`, regenerated header, compiled C tests, consumer test, README.
9. **minigraf-wasm**: core pin containing PR 1, typings, browser consumer tests (main thread + OPFS worker), WASI README note + WASI consumer check.
10. **minigraf-docs**: per-binding and browser examples; remove "Rust only" statements.

Native binding PRs (2–8) need only core `043d6edc7` or later and may start immediately; PR 9 needs PR 1 merged. Every final pin is a commit on core `main` (never a PR-branch-only commit). Using PR 1's merge commit for all of PRs 2–9 is allowed and simplest to audit.

## 1. User Intent

> /tandemkit:planner #1015

#1015 (verbatim body): "#944 (PR #1013) added the bounded `(update [...])` statement and `execute_with(input, bindings)` to the core Rust write transactions only (`WriteTransaction`, `OwnedWriteTransaction`). The bindings don't expose them yet. In the browser, `BrowserWriteTransaction.execute` rejects `update` with API-028. The new `ref?` / `keyword?` predicates already work everywhere, because they are ordinary query predicates. Blocked by #1014: bindings should expose the API once core makes it public.

Scope: Expose `update` and typed `execute_with` on the write-transaction object of each binding (Python, Java, Android, Swift, Node, C, browser `BrowserWriteTransaction`, WASI where a write transaction exists) and binding-template. Follow the core contract: both budgets required; QRY-016 (work exhausted), QRY-017 (write cap), QRY-018 (assert/retract conflict), QRY-019/020 (template validation) surface with their codes; bindings reuse each binding's existing bind-value forms (#181) for `$slot` values; bind mistakes stay API-022..024; nothing is staged when an update fails; finished transaction API-018, callback reentry INT-001, as for `incomingRefs` (#925). Each binding pins a core revision that includes #944 and adds consumer tests, as #925 did."

> [Asked whether #1015 ships with #1014 in the next 3.0.0-line tag] Next 3.0.0 tag — move #1015 to v3.0.0; bindings ship update alongside the public Rust API; docs `@since v3.0.0`.

Note on the issue text: QRY-019 is "update cannot call user-defined functions", not template validation; QRY-020 is an invalid instantiated template; malformed template syntax is PRS-128 and an unbound template variable PRS-129 (`docs/ERROR_REFERENCE.md:2640-2650`). This spec uses the registered meanings.

## 2. Goal

Every write transaction a Minigraf user can reach from a language binding, including the browser's `BrowserWriteTransaction`, runs bounded `update` statements and offers typed `execute_with` (queries and updates with `$slot` bindings), with exactly the core contract of #944/#1014: same syntax, budgets, atomicity, value types and error codes. Literal updates go through the transaction's existing `execute`; typed statements through the new method, using each binding's existing #181 bind-value forms and its existing JSON result format. The WASI package stays the auto-commit REPL and documents that `update` is unavailable there.

## 3. Context & Investigation Findings

Sources: Claude-01, Codex-01. Paths refer to `origin/main` of each repository.

### Core contract (no change)
- `src/db.rs:2059-2147`: transaction `execute` dispatches literal updates (unfilled slots `API-010`); `execute_with` accepts `query`/`update` only, else `API-029` even with empty bindings. `execute_update` (`:2161-2214`): override check, slot substitution, per-statement work counter, callback rejection (QRY-019), discovery over the pre-statement view, window checks, staging (native: chunked/large-transaction promotion). Success is `QueryResult::Ok`.
- Public contract and full semantics: rustdoc of `WriteTransaction::execute_with` (`src/db.rs:~2458-2600`), owned variant `:2983`; design `docs/superpowers/specs/2026-12-11-1014-public-update-design.md` AC2 and §5; `docs/CONFIGURATION.md#derived-write-budgets`. **This mission does not change them.**
- Slots (`src/query/datalog/prepared.rs:477-533`): template entity/value/attribute positions (attribute needs `Val(Keyword)`), `:max-work`/`:max-writes` need `Val(Integer >= 0)` (negative → PRS-115, wrong kind → API-024), `:valid-from`/`:valid-to` need `Timestamp`; `:where` attribute slots stay API-023. Nonnegative caps above `usize::MAX` **saturate** on 32-bit targets (`prepared.rs:681-698`), unlike #925's incoming-ref budgets (API-017). Bindings must not import #925's range policy here.
- Core tests already prove the semantics (`tests/update_test.rs`, `src/db/update_tests/`, property/model tests). Bindings prove forwarding, marshalling, errors and lifecycle; the browser gets wider coverage because its dispatcher is separate code.

### Native bindings
- Every binding's transaction `execute` already forwards to `OwnedWriteTransaction::execute`, so a **literal** update works as soon as the pin includes #944. Typed execution needs a new method in each binding.
- **Pins:** every binding and the template pin registry `minigraf = "=3.0.0-alpha"` (Python/Java/Android/Swift/C/template `Cargo.toml` ~l.17-20, Node l.14, wasm l.16 with `features = ["browser"]`). The alpha predates #944, so each moves to a git rev on core `main` (the 3.x pre-release convention; the binding release workflow converts it to the exact registry pin at release, TK 010/#960).
- **UniFFI** (Java, Python, Android, Swift, template): shared `src/lib.rs`; bind enum `MiniGrafBindValue` + `core_bindings` (`~:465-515`); transaction with INT-001-before-lock `refuse_own_statement`, `Running` guard and finished API-018 (`~:1093-1200`). Copies differ today only in doc-comment wording and the template header. Language conveniences for #181 forms: Python `minigraf/__init__.py:103-207` (plain values, out-of-i64 → API-017 from `_plain_value`, `bindings=None, /, **kwargs`); JVM `java/.../Minigraf.kt:87-162` (Java facade `Minigraf.execute(prepared, map)`, Kotlin `MiniGrafPreparedQuery.execute(vararg Pair)`); Android `android/.../Prepared.kt` (same Kotlin package, `uniffi.toml:1-6`); Swift `Sources/MinigrafKit/MinigrafKit+Prepared.swift` (`MinigrafBindable`, `execute(_: [String: (any MinigrafBindable)?])`).
- **Python precedence hazard:** the prepared wrapper converts bindings before calling the generated method, so a naive copy would raise API-017/TypeError before API-018/INT-001.
- **Node:** `WriteTransaction` `src/lib.rs:970-1060` (`lock_tx` try-lock → INT-001, finished → API-018; `incoming_refs_with` defers JS conversion past lifecycle checks); prepared bindings `read_bindings` `:1219-1300` (plain JS values and `{type, value}` forms; unsupported shapes `TypeError`); `index.d.ts` generated, `minigraf.d.ts` hand-written; `package.json` lists test files explicitly.
- **C:** `minigraf_tx_execute` returns JSON or NULL + `minigraf_tx_last_error` (`include/minigraf.h:340-374`); prepared bindings are a JSON object of existing typed forms, NULL = `{}` (`:161-174`, `src/lib.rs:852-933`). CI diffs the header against cbindgen 0.29.2 and compiles `tests/c/etl_smoke.c`.

### Browser (core `src/browser/mod.rs`)
- `BrowserWriteTransaction` (`:975-1120`): `RefCell<Option<Staged>>`, `borrow_staged()` → INT-001 on reentry through the JS glue, `admit()` (closed/importing), finished API-018. `tx_execute` (`:1200-1235`) is a separate dispatcher: transact/retract staged directly, queries over `staged.read_view(None)` (the lazy cache), **`Update` → API-028** (`:1225`). No `executeWith`. Bind forms for JS exist in `src/browser/binds.rs` (used by `BrowserPreparedQuery.execute(bindings)`). Browser overrides are `Overridable::DEFAULTS`.
- Native update discovery is private (`src/db/update.rs`); the wasm branch of `TxState::read_snapshot` already reduces to `snapshot.with_staged(staged.read_view(work))`, so sharing is plausible; organization is the Generator's choice.
- Failed IndexedDB flush: browser `transact` staging is allowed after a failed flush; `commit` refuses (STG-046). Updates follow the same rule.
- `src/browser/tx_tests.rs:564 update_entry_points_reject` asserts transaction update → API-028; that expectation changes; `BrowserDb.execute`/`prepare` (API-028) and `BrowserDb.query` (API-012) stay.
- `minigraf-wasm/src/lib.rs` re-exports core. Its WASI packaging resolves an immutable core SHA (`package.yml:67-84`, `.github/wasm_release.py:160-205`) — mission 009's mutable `core-ref` concern no longer applies; keep that provenance.

### WASI
- The npm WASI package is the auto-commit REPL with no transaction handle (`wasi-pkg/README.md:27-39`, `wasi-pkg/index.d.ts:22-47`); the REPL's `Minigraf::execute(update)` already gives API-028. Same treatment as #925: documentation, no API.

### Docs that say "Rust only" / "bindings follow (#1015)" today
- Core: `src/db.rs:~2468-2472` rustdoc ("browser APIs reject updates"; "Language bindings do not expose updates yet"), `README.md:39`, `ROADMAP.md:163`, `CHANGELOG.md:12`, `docs/CONFIGURATION.md:~128-134`, `CLAUDE.md:42`, `docs/ERROR_REFERENCE.md` API-028 resolution (`~:3819-3823`, "browser entry points cannot execute updates") and API-022's prepared-only wording (`~:3751`).
- Docs site: `content/datalog-reference.md:~292-298` (bindings excluded) and typed execution `~:1875-1918`; `content/cookbook-application-workflows.md:~704` (cascade recipe "Rust only"); `use-cases.md`, `architecture.md` where they describe binding/browser transactions.

### Size
- Native gate 1,280,000 bytes (`.github/workflows/binary-size.yml:17`); #1016 dist size 1,272,080. Browser work is `browser`-feature code, but sharing update logic may touch native code. No wasm size gate exists.

## 4. Acceptance Criteria

"Binding" = Java, Python, Android, Swift, template, Node, C. "Browser" = `BrowserWriteTransaction`. "The method" = each binding's typed execution method (AC1). Test names are suggestions.

**Common to every binding and the browser**

1. **Surface.** The existing write-transaction object gains one typed method; no database-level method is added:
   - UniFFI Rust: `execute_with(datalog, bindings)` with `bindings` a map of slot name (no `$`) → `MiniGrafBindValue`; generated as `execute_with` (Python), `executeWith` (Kotlin JVM/Android, Swift). The five UniFFI shims export the same signature.
   - Node and browser: `executeWith(datalog: string, bindings?: object)`; `undefined`/`null` bindings mean none.
   - C: `char *minigraf_tx_execute_with(MiniGrafTx *tx, const char *datalog, const char *bindings_json)`; NULL bindings mean `{}`.
   It returns exactly what the transaction's `execute` returns for the same core result: `{"ok":true}` for an update, the ordinary query JSON for a query. Browser `execute`/`executeWith` stay synchronous; commit keeps its Promise.
2. **Literal updates.** The existing transaction `execute` runs an update without slots in every binding and the browser, with the same result and errors as core.
3. **Command boundary.** The method accepts `query` and `update` only; `transact`/`retract`/`rule` → API-029 even with empty bindings. A slotted query or update through `execute` → API-010. Database-level entry points keep their core codes: `execute`/`prepare` of an update → API-028, `query` → API-012 (browser `BrowserDb` included); read-only autocommit → API-014 where the binding exposes read-only open.
4. **Bind values.** The method accepts the binding's existing #181 bind forms with the same meanings as prepared queries: plain values, typed values (Integer, Float, String, Boolean, Null, Keyword, Ref, sets), Entity, TxCount, Timestamp, AnyValidTime. Where a binding has plain-value conveniences for prepared queries, the transaction gets the matching convenience (Python `bindings=None, /, **kwargs`; Kotlin vararg `Pair`s and the Java facade; Swift `MinigrafBindable` dictionary). **Kotlin source compatibility:** every Kotlin call form provided for transactions compiles and runs unchanged against both the JVM jar and the Android AAR. Tests assert stored types or type-sensitive query results, not only JSON text: a template attribute slot bound to a Keyword form works, a plain string `":status"` there is API-024; a String containing quotes or Datalog text binds as data; Ref vs Keyword vs String stay distinct.
5. **Errors surface with codes** through each binding's normal error interface (UniFFI error variant by category with `[CODE]` message; Node/browser thrown error message starting `[CODE]`; C NULL + last error): PRS-126..129, PRS-115 (negative cap), PRS-127 (missing budget), QRY-016, QRY-017, QRY-018 (wins over QRY-017 when discovery completes), QRY-019 (a registered UDF reached by an update, including through a rule; the UDF is not invoked), QRY-020, API-022, API-023, API-024, API-025 (native `allow_overrides`; browser `DEFAULTS`), API-019, QRY-012. Each binding tests at least QRY-016, QRY-017, QRY-018, QRY-019, QRY-020, API-022, API-024, API-029, PRS-115. Existing conversion errors (API-017, API-021, Node/Python `TypeError` for unsupported host values) keep their #181 behavior and are not remapped.
6. **Budgets follow core.** Both budgets are required; zero is a real cap (`:max-writes 0` with a non-empty delta → QRY-017; `:max-work 0` on a statement with no charged discovery succeeds). Caps given as literals or integer slots behave as core, including saturation on 32-bit targets (Android armv7, wasm32). No binding adds a range check, default or "unlimited" sentinel for caps.
7. **Statement atomicity and reuse.** After any rejected update (bind, parse, work, write, conflict, template, callback, window), queries in the same transaction show no fact effect of that statement; earlier statements stay; the transaction stays open; a corrected retry succeeds; commit contains exactly the successful statements. At least one test fails a statement **after** discovery has processed candidates (e.g. QRY-017 or QRY-018 with several matches), not only an immediate validation failure. Storage failures keep their existing failed-handle contracts and are not claimed to leave the handle usable.
8. **Snapshot semantics through the binding.** An update sees earlier statements of the transaction, not its own writes; a later typed query (and `incomingRefs`, where present) sees the update's effects before commit. File-backed native bindings: commit → close → reopen shows the effects; rollback (and scope exit without commit: Python `with`, Kotlin `use`, Swift `withWriteTransaction`) leaves the pre-transaction state. An empty match stages nothing and an otherwise empty transaction takes no transaction count.
9. **Lifecycle precedence.** For the method and for literal updates through `execute`: callback reentry → INT-001 first (before locking, parsing or bind conversion), then finished/closed → API-018, then bind conversion, parsing and core validation. Tests combine them: invalid bindings and invalid Datalog on a finished transaction → API-018; from a reentrant callback → INT-001. Python covers an out-of-i64 plain integer binding (API-017 when open; API-018 when finished). Node/C/browser: after the database's `close()`, the method → API-018. Arguments that violate a generated FFI signature's declared host type (e.g. a non-map to a UniFFI method) may keep the language's own error.
10. **Callback reentry.** A query through the method may call registered user functions (UDFs are rejected only in updates). A UDF that calls the same transaction's `execute`, the method, `incomingRefs`/`incoming_refs`, `commit` or `rollback` gets INT-001 without a hang, deadlock, panic, wasm trap or wasm-bindgen borrow error; afterwards the transaction is open and usable. Tested through both `execute` and the method in each binding that can register user functions (and through generated JS in the browser).
11. **Native transaction guarantees unchanged.** Explicit commit, scope-form rollback, drop/free, thread serialization (UniFFI, C), `TxOptions`, and large/chunked transaction behavior are unchanged; at least one native binding test runs an update after earlier staging in a file transaction with a small `chunk_facts` so the statement promotes, then commits and reopens.
12. **Two-level tests.** Each binding, the template included, has (a) Rust crate tests for the shim (forwarding, bind conversion, AC3, AC5, AC7, AC9, AC10). Each of the six language bindings (Java, Python, Android, Swift, Node, C; not the template, whose package-level obligation is AC17) also has (b) language-level tests in its existing test suite plus its installed-package consumer test covering: literal update, typed update with a Keyword attribute slot and integer budget slots, typed query, QRY-016 and QRY-017 then a successful retry, stored-type assertion, commit → reopen (file), rollback, finished API-018, and reentry INT-001 where the language can register a UDF. Java includes an actual Java caller (interop test or consumer); Android runs on the emulator lane; Swift in `Tests/swift/main.swift` and the packaged `ContractTests.swift`. New test files are wired into the existing runners.
13. **Pins and CI.** Each binding's final `Cargo.toml` and `Cargo.lock` agree on one immutable core `main` commit that contains #944 and #1014 (wasm: also PR 1). Every existing CI job of each repository is green (build, tests, package, consumer tests, cbindgen drift, Android emulator, Swift, browser lanes, WASI), and the release-preparation checks that read the dependency (git → registry conversion) still pass where they run on PRs. Anything the pin move breaks is fixed in the same PR and named in its description.
14. **READMEs** of each binding document the method's signature, that `update` runs only inside an explicit write transaction (database-level `execute` → API-028), required budgets, bind forms for template attribute (Keyword) and cap slots (integer), atomicity ("nothing staged on failure; earlier statements stay"), the error codes of AC5, and link the core reference. Any `readme_sync` check passes with the new example.

**UniFFI-specific**

15. **One UniFFI contract.** Java, Python, Android, Swift and the template export the same `execute_with` signature and behavior. No existing exported API changes. Keeping the shared `src/lib.rs` identical across the five (as the template header asks) is recommended (§8), not an acceptance criterion.
16. **Python** exposes the method on the object `begin_write()` returns, inside and outside `with`, with the prepared-query convenience forms (mapping plus keyword arguments, keyword overriding mapping), and keeps AC9's precedence through the public wrapper.
17. **Template**: same Rust surface and tests as the other shims; `consumer-test/run.sh` checks the new exported symbol; its customisation header/README mentions the method. No language SDK is invented.

**Node and browser**

18. **JS surface.** `executeWith` returns a JSON string as `execute` does. TypeScript declarations (Node `index.d.ts`/`minigraf.d.ts`; browser generated typings, augmented if needed) declare the method with a bindings parameter typed as the package's existing bind-value object type where one exists; a type-checked consumer snippet (or `tsc --noEmit`) compiles in each package's consumer test. Reentry via a JS getter on the bindings object that calls back into the transaction gives INT-001 (or the getter's own error), never a borrow error, trap or deadlock.

**C-specific**

19. **C ABI.** The header declares `minigraf_tx_execute_with`, documented like `minigraf_tx_execute` (ownership: free the returned string with `minigraf_string_free`; NULL + `minigraf_tx_last_error` on failure; a later success clears the last error). NULL `tx` follows the existing `minigraf_tx_*` convention. NULL `bindings_json` is an empty binding map (as `minigraf_prepared_execute`): a slot-free query or update succeeds with it, and a statement with an unbound slot gives API-022, not API-017. NULL `datalog`, invalid UTF-8 in a non-NULL `datalog` or `bindings_json`, and malformed bind JSON are API-017 (bindings that are valid JSON but not bind values follow `minigraf_prepared_execute`'s rules). INT-001 and API-018 take precedence over argument decoding (AC9). `include/minigraf.h` matches cbindgen in CI. `tests/c/etl_smoke.c` (or a new compiled C test run by CI) and `consumer-test/contract.c` call the function.

**Browser-specific (core PR 1, minigraf-wasm PR 9)**

20. **Browser surface.** `db.beginWrite()` transactions accept literal updates in `execute` and typed statements in `executeWith(datalog, bindings)` using the bind forms of `BrowserPreparedQuery.execute` (`src/browser/binds.rs`), on in-memory, IndexedDB and OPFS (worker) databases. An accepted update stays staged until `commit()`; it starts no flush or OPFS write; rollback/free discards it; commit persists it (reopen shows it for IndexedDB and OPFS). After a failed IndexedDB flush, update staging behaves as `transact` staging does (allowed; commit refuses with STG-046). `BrowserDb.execute`/`prepare` of an update stay API-028 and `BrowserDb.query` API-012. While a transaction is open, the `BrowserDb` reads and writes that are guarded against overlap today stay INT-001; existing lifecycle exceptions are unchanged: `close()` with an idle open transaction is still allowed, and the transaction's `execute`/`executeWith` afterwards give API-018.
21. **Browser equals native.** A wasm-bindgen differential test runs a fixed list of statement sequences through `BrowserWriteTransaction` and through an in-memory core `OwnedWriteTransaction`, and gets the same success/error code per statement and the same final fact sets (asserted and retracted triples with values and value types, valid-time windows where set explicitly). The list covers: literal and typed updates; earlier-statement visibility; own-writes invisibility; dedup; mixed assert/retract conflict (QRY-018) and its precedence over QRY-017; QRY-016; QRY-019 through a rule; QRY-020; Keyword/Ref/String distinctions and a `ref?`-guarded edge; whole-triple retraction; explicit `:valid-from`/`:valid-to` and `:valid-at`/`:any-valid-time` selection; empty match; a rejected statement followed by a retry; commit and rollback.
22. **Browser boundedness.** The browser update path uses core's work accounting and lazy staged reads: a cap that is too small gives QRY-016 and a sufficient one succeeds on the same data; the lazy staged-read catch-up is not charged (`:max-work 0` succeeds for a statement whose discovery charges nothing, after ≥10,000 staged facts); adding ≥10,000 unrelated facts on other attributes does not change the outcome of a fixed update at a fixed sufficient cap. No absolute time/CPU/memory claim; #762's same-attribute behavior is unchanged. The test may run natively against the same code path the browser uses if wasm timing makes the sizes impractical.
23. **wasm package.** minigraf-wasm pins a core `main` commit containing PR 1. `consumer-test/browser/contract.js` (main thread) and the OPFS worker consumer, run against the packed package in the existing browser lanes, cover literal update, typed update, typed query, QRY-016, a retry, commit → reopen, rollback and finished API-018; the type check of AC18 passes.

**WASI**

24. **No WASI API.** The REPL gets no transaction commands and the package no transaction handle. `wasi-pkg/README.md` says `update` is unavailable in the auto-commit REPL (API-028) and points to Rust compiled for WASI or a transaction-capable binding. The WASI consumer test checks that an `update` in the REPL reports API-028 and that facts transacted before it remain. The WASI artifact's core SHA provenance stays recorded as today.

**Core, compatibility, size, docs, record**

25. **No regressions.** No file-format, WAL, grammar, Datalog semantics, native public API or error-code change; no existing binding API changes. Core: all native tests, doctests, clippy (including the wasm32 browser job), fmt, grammar/error-registry checks, browser main-thread and dedicated-worker suites, and WASI build/tests pass. Native dist size ≤ 1,280,000 bytes with before/after bytes in PR 1; browser `.wasm` size before/after recorded in PR 1 or 9.
26. **Docs in sync.**
   - Core: rustdoc on `WriteTransaction::execute_with`/`execute` and the owned variants no longer says browser/bindings reject or lack updates; `docs/ERROR_REFERENCE.md` API-028 resolution names browser transactions as supported and only database/autocommit/prepared entry points as rejecting (API-022 wording covers transaction `execute_with`); `CHANGELOG.md` (Unreleased: browser `executeWith`/update, binding parity, `tx_tests.rs` expectation change); `README.md`, `ROADMAP.md` (#1015 in the v3.0.0 section), `docs/CONFIGURATION.md`, `CLAUDE.md` (status, browser module note, test counts), `docs/TEST_COVERAGE.md` (native count and browser inventory); the spec copy.
   - Each binding's README (AC14); template header/README.
   - Docs site, inside `@since v3.0.0` blocks: `content/datalog-reference.md` (replace the bindings-excluded statement; Python, Kotlin, Swift, Node, C and browser typed-update examples), `content/cookbook-application-workflows.md` (cascade recipe no longer "Rust only"; at least one binding variant), and `use-cases.md`/`architecture.md` where they describe binding or browser transactions; WASI note. v2.x and v3.0.0-alpha pages are unchanged; `site.toml` unchanged; the docs repo's build and link checks pass.
   - Every example added to READMEs or the docs site runs in a binding test, consumer test or a recorded manual run and produces the shown result.
27. **Issue record.** At spec approval #1015 moves to milestone v3.0.0 and gets a comment recording the decisions (release placement; browser included; WASI excluded; caps follow core saturation; bind forms reused). After the last PR merges, #1015 gets a closing comment listing the ten PRs and each repository's pinned core commit, and is closed by hand.

## 5. Edge Cases & Boundaries

- **"Typed" is input, not output.** No new result type, counts or variants; C keeps JSON results (unlike #925's typed incoming-ref result).
- **Missing vs malformed.** Unbound slot → API-022; supplied bind value of the wrong kind for the position → API-024; a host value the binding cannot convert keeps its #181 error (API-017/API-021/`TypeError`). A missing budget section is PRS-127, not API-022.
- **Numeric kinds.** Float(1.0), Boolean, Timestamp(1) and TxCount(1) do not satisfy an integer cap slot (API-024). Integer(-1) → PRS-115. Out-of-i64 host integers fail in conversion. Caps above `usize::MAX` on 32-bit saturate (core).
- **Template attribute.** Keyword-bound slot accepted; plain String → API-024; a variable resolving to a non-Keyword or pseudo-attribute → QRY-020 only when a row instantiates it.
- **Empty discovery may cost work.** An empty match can exhaust `:max-work`; a successful empty update takes no transaction count on its own.
- **Reentry fixtures.** Updates reject UDFs (QRY-019) before running them, so reentry tests use a UDF in a query run through `execute` or the method, not inside an update.
- **JS getters run user code** during bind conversion; reentry from them must be refused cleanly (AC18).
- **Read caches are not fact effects.** A failed statement may advance the lazy staged-read cache; tests assert visible facts and commits, not internal state.
- **Durability failures are not budget failures.** Native failed handles and browser failed flushes keep their contracts.
- **Slot names.** Without `$`; unused valid bindings ignored; unsupported values in unused bindings may still fail conversion; duplicate names follow the binding's container rules (Python keyword args override the mapping).
- **Browser has no WAL and no large-transaction promotion.** Don't copy native promotion requirements onto it.
- **Test availability.** Android emulator, Swift/iOS, macOS Safari/WebKit and OPFS lanes run in existing CI; a missing local SDK is not grounds to skip or to claim a pass.

## 6. Key Decisions

| Decision | Rationale |
|---|---|
| Ship in the next 3.0.0-line tag; #1015 → v3.0.0 (user, 2026-12-11) | Bindings release with every core release; public Rust API ships in that tag. |
| Typed method on the existing transaction object only | Core's contract is transaction-only; no database-level update or prepared update. |
| Method runs queries and updates (not update-only) | Matches core `execute_with`; keeps UDF/reentry behavior. |
| Reuse #181 bind forms and existing JSON results | No new bind or result design; C keeps its tagged-JSON bind form. |
| Java gets a PR (ten PRs total) | Unlike #925, no binding has the feature yet. |
| Browser support lands in core; wasm package pins it | minigraf-wasm only re-exports core. |
| Caps follow core (saturation on 32-bit), no binding range checks | #925's API-017 range policy applies to incoming-ref budgets, not update caps; copying it would diverge from core. |
| Lifecycle codes precede conversion of supported bind forms; FFI declared-type violations may keep host errors | Same precedence as #925 without redesigning generated wrappers. |
| Browser update staging after a failed flush follows browser `transact` | Consistent browser rule; commit already refuses with STG-046. |
| WASI excluded, documented | #824 decision: REPL auto-commit only. |
| Base `main`, no backport | New feature on the 3.x line. |

## 7. Out of Scope

- Autocommit/REPL/prepared updates, `Minigraf::execute_with`, transaction cursors for `execute_with`, update builders, result counts/statistics.
- WASI REPL transaction commands or host transaction exports.
- Any change to update syntax, metering, budgets, `ref?`/`keyword?`, Keyword/Ref equality, error codes, file/WAL format, or #762.
- Release tagging/publishing; `site.toml` version entries.
- Rewriting #944/#1014 historical evidence; byte-identical UniFFI shims as a requirement; unrelated binding cleanup.

## 8. Possible Directions & Ideas (non-binding)

- `tests/update_test.rs` (typed execution, snapshot, conflict priority, template checks, reusable failure, bind/override errors, Ref idiom, callback queries) and `src/db/update_tests/` give compact fixtures to adapt per binding; a shared scenario (stage draft data → typed status replacement via retract+assert templates → typed query → over-cap failure → retry → commit/reopen) keeps READMEs, consumers and docs aligned.
- For the browser, a crate-internal helper that runs an update over a snapshot plus a `&mut Staged` could serve both `TxState` (wasm branch) and `BrowserWriteTransaction`, making AC21 mostly follow from core's suites. Settle AC18's JS-getter reentry early.
- Python: convert bindings inside a call path that has already checked reentry/finished (the `_incoming_budget` precedent shows lifecycle-first ordering), or check lifecycle first in the wrapper.
- Applying the same `src/lib.rs` change to all five UniFFI shims keeps the template's "keep identical" convention.
- Order: PR 1 in parallel with PRs 2–8; PR 9 after PR 1 merges; PR 10 last. Heavy builds on the bench machine.
- `test-driven-development` and `verification-before-completion` are worth considering for the boundary tests and multi-repo CI claims.

## Open Questions

None. Round 1 questions resolved: release placement (user: next 3.0.0 tag); lifecycle vs host-type errors (AC9 boundary, Codex recommendation adopted); browser failed-flush rule (follows browser `transact`, researched). Round 2 (Codex-02) corrections applied: C NULL bindings mean `{}` (AC19); template exempt from AC12(b) (AC17 covers it); browser `close()` with an idle transaction stays allowed (AC20).
