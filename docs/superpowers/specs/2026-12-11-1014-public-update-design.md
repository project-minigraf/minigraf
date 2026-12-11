# Public bounded updates (#1014): `update` statements and transaction `execute_with`

Public Rust API documentation, executable rustdoc examples, repository guides and versioned documentation-site content. No runtime behavior change.
**Base branch:** `main` (3.x), at or after `12c326e38` (#1013). **No v2.x backport.**
**Release:** public from the next tag cut from `main` on the 3.0.0 line (user decision, §1). **Milestone:** #1014 moves from v3.next to v3.0.0 (subject to approval before changing the GitHub milestone).
**Repositories:** core (`project-minigraf/minigraf`) and docs site (`project-minigraf/minigraf-docs`, clone at `../minigraf-docs`). No binding repositories (#1015).

## 1. User Intent

> #1014

GitHub issue #1014, "Make the bounded update statement and execute_with public" (verbatim scope):

> Decide whether the preview API is stable enough to make public, then:
> - remove `#[doc(hidden)]` from both `execute_with` methods and turn the maintainer comments into rustdoc, with a tested example (today's example lives in an integration test);
> - document `update` syntax, the required `:max-work` / `:max-writes` budgets, what counts as work (discovery only; staged read catch-up is not charged), atomicity and error codes PRS-126..129, QRY-016..020, API-028, API-029;
> - restore the trimmed guide sections (CONFIGURATION, README, ROADMAP) as needed;
> - update minigraf-docs: `content/datalog-reference.md` (syntax, `ref?` / `keyword?`), `content/architecture.md` (lazy staged read cache, work counter), wrapped in `@since` for the release that makes it public.
>
> Not in scope: binding support (separate issue).

Approved decisions (2026-12-11):

> Release: **Next 3.0.0 tag** — merge now; docs use `@since v3.0.0`; if another prerelease is cut first, that release's doc sync moves the boundary to it. The API joins the 3.0.0 stability commitment.

> Cookbook: **Include** a Message-style cascade-delete entry with `update` next to the existing `incoming_refs` cascading-delete section.

Background: #944 shipped the feature as an *undocumented preview* by the user's decision ("keep the API undocumented for now"); #1014 is the planned reversal of that decision.

## 2. Goal

Turn the #944 preview into a documented, supported public Rust API without changing its behavior: both transaction `execute_with` methods appear in rustdoc with accurate, structured documentation and an executable example; the `update` statement, its budgets, its work-unit definition, its atomicity guarantee, `ref?`/`keyword?` and the eleven update error codes are documented in the repository guides and on the docs site (versioned so v2.x and v3.0.0-alpha pages stay correct); and every document stops calling the feature a preview. Two interface reviews found no reason to change a signature, name, return type, syntax or error code before committing to it.

## 3. Context & Investigation Findings

The following findings refer to code and tests at `12c326e38`.

### Stability review (outcome: publish as is)

| Surface | Finding |
|---|---|
| `WriteTransaction::execute_with` (`src/db.rs:2456-2518`, hidden at 2509) | `pub`, `&mut self, input: &str, bindings: &[(&str, BindValue)] -> Result<QueryResult, MinigrafError>`; same binding convention as `PreparedQuery::execute` (`prepared.rs:178`). Keep. |
| `OwnedWriteTransaction::execute_with` (`src/db.rs:2887-2908`, hidden at 2893) | Same signature; any thread; `RunningHere` reentry guard; API-001 on poisoned lock. Keep. |
| Name | Covers queries and updates; `update_with` would mislabel query support. Keep. |
| Return | `QueryResult` is exhaustive (`executor.rs:145-164`); update returns `QueryResult::Ok`, like literal writes in a transaction. Counts later need a separate API (additive). Keep. |
| Accepted commands | `query` and `update` only; transact/retract/rule → API-029 even with `&[]` (`db.rs:2123-2147`). Widening later is compatible. Keep. |
| Parsing | Each call parses and substitutes; not a prepared statement. `Minigraf::prepare(update)` stays API-028. |
| Parameters | Names without `$`; unused bindings ignored; duplicate names → last wins (as prepared queries, `prepared.rs:470-525`). Do not change. |
| Syntax / grammar | `parser/update.rs`, `grammar.pest:146-159`, corpus, verifier in sync; `KNOWN_DRIFT` empty. No change. |
| Errors | PRS-126..129, QRY-016..020, API-028/029 registered and documented (`docs/ERROR_REFERENCE.md:149-152,168-172,255-256`, details 2347-2369, 2622-2650, ~3819-3829). No change. |
| Open issues | Only #1015 (bindings, blocked by #1014) and #762 (documented same-attribute limit). No update-specific bug. |

### Code and docs that state "preview" or are stale today
- `src/db.rs:2456-2508`: ~45-line `//` maintainer comment (the content source for rustdoc); `2887-2892` owned variant.
- `src/db.rs:2437-2453`: `WriteTransaction::execute` rustdoc lists writes as "transact / retract" only; the owned variant (`2860-2868`) already says transact/retract/update.
- `src/query/datalog/prepared.rs:20-43`: `BindValue` docs describe only `PreparedQuery` positions; transaction `execute_with` positions (template attribute slot takes `Val(Keyword)`, cap slots `Val(Integer ≥ 0)`, `:valid-from`/`:valid-to` slots `Timestamp`) are undocumented there.
- `src/query/datalog/types.rs:836-843`: `DatalogUpdate` doc links to `execute_with` (type is crate-private in practice; link must still resolve).
- `tests/update_test.rs:761-774` `transaction_execute_with_example`: draft→ready example; asserts only `QueryResult::Ok` and commit, not the resulting data.
- `CHANGELOG.md:10-14` (Unreleased, "an undocumented preview"); `CLAUDE.md:42,174` ("undocumented preview", "`#[doc(hidden)]` `execute_with` preview"); `docs/TEST_COVERAGE.md:6`; `docs/testing/944-derived-writes.md:3,7,37` (AC25 "Partial"); `docs/superpowers/specs/2026-12-09-944-derived-writes-design.md:3,110` (decision 25: undocumented preview).
- Trimmed guide sections are recoverable from `origin/feat/944-derived-writes`: `git diff cb3db80a7 a12c57487 -- README.md ROADMAP.md docs/CONFIGURATION.md`. **They are stale**: CONFIGURATION says "Staged reads use incrementally maintained indexes" and reports a 38–42% staging regression (both superseded by the lazy cache); README and ROADMAP say "planned for v3.1.0". Use them as a starting point only.
- Natural homes: README "What's new in v3" (`README.md:33`) and Quick Start (~176, after `:distinct`); ROADMAP's v3.0.0 section (`ROADMAP.md:159-235`); a new `docs/CONFIGURATION.md` section.

### Docs site
- `site.toml:64-71`: released `v3.0.0-alpha`; unreleased `v3.0.0` (`released = false`, `git_ref = "origin/main"`). A version entry for a nonexistent tag fails the build. Per `DESIGN.md:55-110`, `@since v3.0.0` shows content in the v3.0.0 preview and excludes v3.0.0-alpha; at the next prerelease, its doc sync moves the boundary (as the alpha rollout did). `docs/GRAMMAR.md` and `docs/ERROR_REFERENCE.md` are snapshot pages read from the core repo per version, so they already carry `update` for v3.0.0.
- `content/datalog-reference.md`: "Formal Grammar" 12-122 — from v3.0.0-alpha the page links the generated [Grammar](grammar) snapshot (`docs/GRAMMAR.md`, which already contains `update` and `ref?`/`keyword?`: `grammar.pest:109,146-159,222`, `docs/GRAMMAR.md:138-139`); the handwritten EBNF (21-122) is inside `<!-- @until v3.0.0-alpha -->`, i.e. historical v2 content that must stay as is. "Bind slots in attribute position" 244-248, "Commands" 254-264 ("All interaction goes through `db.execute(string)` or the REPL" — would contradict a transaction-only command), type predicates 1359/1433-1446, prepared queries ~1616-1637, "Explicit Transactions (Rust API)" 1697-1713.
- `content/architecture.md`: incoming-reference access 221-262 (staged `RefPositions`), large transactions 421-429 ("Queries inside a WriteTransaction read … staged facts"), streaming engine 475-496, thread safety 551-591.
- `content/cookbook-application-workflows.md:320-510`: cascading delete with `incoming_refs` (Rust + Python).

### Considerations explored
- **Hold for v3.1.0** (the initial reading of the v3.next milestone): would require holding the merge until v3.0.0 final, since public rustdoc on `main` is public in the next cut. User chose the next 3.0.0 tag.
- **Restoring #944 deliverables mechanically**: rejected; its eager-index/charged-catch-up text is obsolete.
- **API tweaks (rename, options object, counts)**: rejected; no observed problem, and each creates binding migration work.

## 4. Acceptance Criteria

"No behavior change" means no production code path changes: only attributes, comments/rustdoc, tests and docs. Reviewers can confirm with `git diff --stat` and by reviewing `src/` hunks.

### Rust API and rustdoc
1. **Visible API.** Neither `execute_with` method carries `#[doc(hidden)]`; both appear in `cargo doc` output for `WriteTransaction` and `OwnedWriteTransaction` with unchanged signatures, return types and ownership/thread behavior. `cargo semver-checks` (informational on `main`) reports only additions.
2. **Borrowed-method rustdoc** (`WriteTransaction::execute_with`) is real `///` documentation, organized with headings (at least a summary, semantics, budgets, `# Errors`, `# Examples`), and states, consistently with the code and tests:
   - accepted commands (`query`, `update`; anything else API-029, even with no bindings) and that `execute` accepts unslotted updates; that the call parses each time (not a prepared statement); slot names without `$`; unused bindings ignored;
   - explicit native write transactions only (autocommit `Minigraf::execute`, `prepare`, REPL and browser APIs reject `update`; codes per §5);
   - one pre-statement view including earlier statements, never the statement's own writes; staged-not-durable until `commit()`;
   - templates exactly `[E A V]`, stored value types preserved, attribute resolution (constant, slot bound to `Val(Keyword)`, or variable bound to a Keyword incl. from a value position; pseudo-attributes rejected, QRY-020);
   - dedup by exact triple; assert/retract conflict QRY-018, which takes precedence over QRY-017; no implicit replacement (replace a value with explicit retract + assert templates);
   - whole-triple retraction; assertion windows from `:valid-from`/`:valid-to` (defaults: transaction time, forever); `:valid-at`/`:any-valid-time` select matched data only; empty match stages nothing and an otherwise empty transaction takes no transaction count;
   - `:max-work` units (inspected stored versions incl. dead versions, lookahead, setup/cost probes; examined intermediate candidates incl. rejected and repeated probes; dictionary enumeration; template attempts before dedup), one counter across operators, rewound subplans and recursive rounds; **not** charged: index routing, exact dictionary lookups, fixed prefix-end probes, applying the accepted delta, promotion, commit, and lazy staged-read catch-up (one unbudgeted pass over facts staged since the last read, also outside the byte meter); counts can differ by plan, representation and release; it is not a time, CPU or I/O limit;
   - `:max-writes` counts distinct assertions plus retractions after dedup, including absent retractions, checked after discovery;
   - `:query-memory-limit` (else the database limit, unlimited by default) is an estimate over retained state, not a total memory ceiling; discovery temporaries are bounded in entries by charged work, not bytes;
   - pending/staged same-attribute value probes may inspect all of that attribute's pending/staged facts (#762 link); durable and large working-tree probes stay target-local;
   - optional `:query-memory-limit`/`:max-derived-facts`/`:max-iterations` obey `OpenOptions::allow_overrides`; the two required budgets are not overrides;
   - registered UDFs (incl. via rules) rejected in updates (QRY-019) but not in queries through `execute_with`;
   - Keyword/Ref matching unchanged; `ref?`/`keyword?` test the representative value; the exact-Ref-edge idiom binds the edge value to its own variable, guards it with `ref?`, then compares;
   - errors: API-022/023/024, PRS-115 (negative cap), API-029, QRY-012, QRY-016..020, PRS-126..129 (parse), API-019 (window), and storage failures during application/promotion/finalization keeping failed-handle semantics.
3. **Owned-method rustdoc** states any-thread use, the reentry rule (callbacks get INT-001), API-001 on a poisoned lock, and links to the borrowed method for the shared contract rather than duplicating it.
4. **`WriteTransaction::execute` rustdoc** names `update` among staged writes and points to `execute_with` for slots, consistent with the owned variant.
5. **`BindValue` rustdoc** mentions transaction `execute_with` and the update-specific slot positions (template attribute → `Val(Keyword)`; `:max-work`/`:max-writes` → `Val(Integer ≥ 0)`; `:valid-from`/`:valid-to` → `Timestamp`) without contradicting the prepared-query rules (a `:where` attribute slot is still API-023).
6. **Executable examples.** At least one doctest runs a typed `update` through `execute_with` in a transaction and asserts the resulting data (not only `QueryResult::Ok`), and shows a slotted query through `execute_with`. The owned method has a runnable doctest or a link to one plus named integration coverage (`update_typed_bindings`, owned thread). No example is `ignore`/`no_run`. `cargo test --doc` passes. The disposition of `transaction_execute_with_example` (kept, strengthened or removed) is an implementation choice and is reflected in test counts.
7. **Rustdoc builds clean.** `cargo doc --no-deps` produces no warnings from the changed items (broken intra-doc links included), and the `docs-check` job in `.github/workflows/rust.yml` (cargo-docs-rs) passes.

### Repository docs
8. **No "preview" left.** In `README.md`, `ROADMAP.md`, `CHANGELOG.md`, `CLAUDE.md`, `docs/CONFIGURATION.md` and `docs/TEST_COVERAGE.md`, no text describes the update/`execute_with` feature as a preview, undocumented, `doc(hidden)`, planned for v3.1.0, or backed by incrementally maintained (eager) staged indexes; a case-insensitive search for "preview", "doc(hidden)", "v3.1.0" and "incrementally maintained" finds no such statement about this feature. Historical documents (`docs/testing/944-derived-writes.md`, `docs/superpowers/specs/2026-12-09-944-derived-writes-design.md`) keep their history and gain a short dated note that #1014 made the API public, linking the new spec copy.
9. **CHANGELOG** (Unreleased) describes `update`, `execute_with`, `ref?`/`keyword?` and the lazy staged read cache as public Rust features of the next release, linking #944 and #1014, and still says bindings follow separately (#1015).
10. **CONFIGURATION** gains a "Derived-write budgets" section (or equivalent) accurate to the current code: units, exclusions incl. uncharged catch-up, `:max-writes`, memory estimate, override gate, slot types, atomicity classes, #762. No stale eager-index or staging-regression claim.
11. **README** has a short discoverable "Derived writes" item (What's new in v3 and/or Quick Start) linking the CONFIGURATION section and rustdoc; **ROADMAP** lists #944/#1014 in the v3.0.0 section (not a v3.1.0 section) and leaves #1015 as follow-up.
12. **CLAUDE.md, TEST_COVERAGE** updated: module notes no longer say `#[doc(hidden)]`/preview; test totals (`2280 tests (2257 active, 23 ignored)` today) match the actual count after doctest changes, stated in the same places as now.
13. **Spec copy.** The approved spec is copied to `docs/superpowers/specs/2026-12-11-1014-public-update-design.md`.
14. **Consistency.** No two repository documents contradict each other on status, budgets, catch-up charging, entry points or error codes (cross-check the changed docs, rustdoc and `docs/ERROR_REFERENCE.md`).

### Docs site (one PR to `project-minigraf/minigraf-docs`)
15. **Reference.** The historical handwritten EBNF (inside `@until v3.0.0-alpha`) is unchanged, and no new handwritten formal grammar is added; the 3.x page keeps linking the generated Grammar snapshot, which already contains `update` and both predicates (a short illustrative syntax synopsis in the Update section is fine). `content/datalog-reference.md` documents, inside `<!-- @since v3.0.0 -->` blocks: `update` in the Commands list; `ref?`/`keyword?` in the type-predicate inventory (with the representative-value caveat and edge-variable idiom); an "Update" section covering syntax and accepted/rejected sections, required budgets and work units, write counting, memory, valid time, dedup/conflict, empty match, explicit-transaction rule, atomicity classes, error codes (linking the error-reference snapshot), and a mixed assert/retract example plus a typed `execute_with` example in the transaction section. The "All interaction goes through `db.execute`" sentence and the attribute-slot guidance are versioned or qualified so they do not contradict the transaction-only command or template attribute slots. Text shown for v2.x and v3.0.0-alpha is unchanged.
16. **Architecture.** `content/architecture.md` describes, under `@since v3.0.0`: the lazy append-only staged read cache (first read indexes only the suffix staged since the last read; snapshots keep their captured prefix; rollback resets it; staging stays a push), its separation from incoming-reference `RefPositions`, and the update work counter (attached to discovery only; ordinary queries carry no counter).
17. **Cookbook.** `content/cookbook-application-workflows.md` gains, under `@since v3.0.0`, a cascade-delete recipe with `update`: a recursive rule over a reply-style edge, `ref?` guarding the edge's own value variable, retracting reached messages and inbound links, with budgets. The recipe states its deletion scope explicitly — which inbound attributes it handles (e.g. likes and tags, each value variable guarded with `ref?`), its valid-time selection (e.g. `:any-valid-time`), and that unrelated facts and same-spelling Keyword aliases stay intact — and contrasts this with `incoming_refs`, which finds Ref links on every attribute regardless of valid time. It covers handling QRY-016/QRY-017 (retry with larger budgets or abandon) and is positioned relative to the `incoming_refs` recipe (when to use which). Rust only; it says bindings do not expose `update` yet.
18. **Examples are correct.** Every Datalog/Rust example added to rustdoc, repository guides or the site is executed against core at the PR commit (doctest, integration test or a recorded manual run) and produces the shown result. No example is presented as runnable in the browser console or REPL.
19. **Site checks.** The docs repo's `cargo test` and `cargo run -- build --source-repo <core checkout>` pass; the rendered v3.0.0 pages show the new content and the v3.0.0-alpha and a v2.x page do not; every new link resolves in each version where shown. `site.toml` is unchanged.

### Compatibility
20. Full native test suite, clippy, fmt, grammar conformance/doc/verifier, wasm32 (browser) and WASI builds pass; binary size gate passes and the dist size equals the `12c326e38` size (rustdoc-only change), measured with the CI toolchain or explained if different. No file/WAL format, error-code, grammar or public-signature change.

## 5. Edge Cases & Boundaries

- Entry-point codes are not uniform: autocommit `db.execute(update)` and `db.prepare(update)` → API-028; `db.query(update)` → API-012; read-only autocommit → API-014; browser → API-028 (`tests/update_test.rs:9-67`). Docs must not promise one code for every invalid context.
- "Nothing staged" means no fact effects; the lazy cache may have caught up. Do not claim internal state is untouched.
- Do not write "every error leaves the transaction usable": storage failures during application/promotion/finalization keep failed-handle semantics (commit refused, rollback available, no partial statement committed).
- `:max-work 0` can succeed (zero discovery work, even after a large catch-up); an empty match can exhaust work. `:max-writes 0` means no writes, not unlimited.
- `:max-writes` is checked after discovery: it is not a memory or early-stop bound.
- A retraction of an absent triple counts as a write; asserting an existing triple creates history as `transact` does.
- `:where` attribute slots remain API-023 while template attribute slots work.
- `execute_with(update, &[])` works only when the statement has no slots; plain `execute` never fills slots (API-010 for slotted queries).
- `:valid-at` selects matched data; it does not set assertion windows or close windows.
- Version annotations wrap whole Markdown blocks; never add an ungated update-only row to a shared table.
- `ref?`/`keyword?` are ordinary predicates; do not imply bindings support `update` because they support the predicates.

## 6. Key Decisions

| Decision | Rationale |
|---|---|
| Publish as is (no rename, no options object, no counts) | Both reviews found no defect; changes would create migration work in bindings (#1015). |
| Public from the next 3.0.0-line tag; `@since v3.0.0`, boundary moved at a prerelease's doc sync | User decision. Code is already on `main`; merging public docs now is consistent with the next cut. |
| Milestone #1014 → v3.0.0 | Follows the release decision; changing GitHub requires approval. |
| Keep work counts implementation-dependent | Freezing counts would block planner/index improvements; the contract is what is charged and the exhaustion semantics. |
| Historical #944 docs get pointer notes, not rewrites | Preserve evidence of what shipped when. |
| Cookbook cascade recipe included | User decision; the motivating use case. |
| Restore guide sections from the #944 branch only as a starting point | They describe the superseded eager index and charged catch-up. |

## 7. Out of Scope

- Bindings, `BrowserDb`/`BrowserWriteTransaction` update support (#1015).
- Autocommit/REPL/prepared updates, `Minigraf::execute_with`, slotted literal writes.
- Public work/write statistics, new `QueryResult` variants.
- Any engine, parser, grammar, error-code, format or budget change; #762.
- `site.toml` version entries, tagging or releasing.
- Rewriting history in #944 evidence documents.

## 8. Possible Directions & Ideas (non-binding)

- Keep the full contract on the borrowed method and the reference page; link from the owned method, `BindValue`, CONFIGURATION and README to avoid drift.
- An entry-point table (`execute`, `execute_with`, `prepare`, `query`, browser) makes the differences obvious, in rustdoc or the reference.
- The draft→ready example (`tests/update_test.rs:761`) is a good first doctest once it asserts the resulting status; the cascade belongs in the cookbook, not the first example.
- `tests/update_test.rs`, `src/db/update_tests/cascade.rs` and `tests/type_predicates_test.rs` show tested patterns for the cascade recipe and the `ref?` idiom.
- Docs-site authoring rules: `../minigraf-docs/DESIGN.md:55-110`, `README.md:43-70`.
- `verification-before-completion` is worth considering before claiming doc examples or site builds pass.

## Open Questions

None.
