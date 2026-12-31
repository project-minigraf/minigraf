# Read and commit versions in the bindings (#1031)

Status: approved 2026-12-28. The browser API and the core lookup change land
in this repository. The other bindings and the template follow, one PR each,
pinned to that merge. The meaning of the numbers is in
[DURABILITY.md](../../DURABILITY.md#read-and-commit-versions). This document
covers only what the bindings add.

## API

| Target | Read version | Commit version |
|---|---|---|
| Browser | `snapshotVersion(): bigint` | `commitWithVersion(): Promise<bigint \| undefined>` |
| Node.js | `snapshotVersion(): bigint` | `commitWithVersion(): bigint \| null` |
| Python | `snapshot_version() -> int` | `commit_with_version() -> int \| None` |
| Kotlin (JVM, Android) | `snapshotVersion(): ULong` | `commitWithVersion(): ULong?` |
| Java | `Minigraf.snapshotVersion(cursor): BigInteger` | `Minigraf.commitWithVersion(tx): BigInteger`, null for no facts |
| Swift | `snapshotVersion() throws -> UInt64` | `commitWithVersion() throws -> UInt64?` |
| C | `minigraf_cursor_snapshot_version(cursor, uint64_t *out)` | `minigraf_tx_commit_with_version(tx, bool *has_version, uint64_t *out)` |

Existing commit methods, result types and batch encodings do not change. WASI
has no transaction handles and does not change. No conversion may pass through
a JavaScript `Number` or the UniFFI shim's saturating `from_u64`.

## Reading the version after the last row

The native bindings drop the core cursor at the end of input, which releases
its page pin. They look the version up at that point, keep the number and
always drop the cursor. A failed lookup does not fail the end of input. The
binding keeps the error instead of the cursor, and later version calls return
it. While rows remain, a failed lookup can be retried.

This adds a lookup to every drained cursor, so core makes it cheap. When the
saved counter recorded no facts, the lookup used to walk the whole transaction
history. It now looks back from that counter in doubling steps, so its cost
follows the gap. Reads of one checkpoint share the result.

Rejected:

- Keeping the core cursor until close or garbage collection. A drained cursor
  that is never closed would block page reuse for an unknown time.
- Recording the number at each checkpoint. A prototype of the binary was
  1,280,776 bytes, over the 1,280,000-byte limit.

`BrowserCursor` already keeps its core cursor until `close()` and still does.

## Closed and replaced handles

`API-018` after a cursor's explicit close, even if the number was known, and
after a database close in the bindings where that closes cursors today. A freed
C handle, a destroyed UniFFI object and a wasm-bindgen object after `free()` are
not closed handles, and calling them stays invalid.

An OPFS import already invalidates earlier cursors and prepared queries. Memory
and IndexedDB imports leave them readable, and that stays. Their versions
belong to the replaced history, so `snapshotVersion()` alone returns `API-018`.
This includes cursors opened later from a query prepared before the import, and
an import whose flush fails after replacing the data in memory.
Issue #1041 later changed this for prepared queries, which now fail with
`API-018` once an import replaces the database.

A commit number is a plain integer and cannot be invalidated. After any import,
including one that overlaps the commit, comparing it with a new cursor's
version means nothing, so callers discard it.

## Browser commits

`commit()` and `commitWithVersion()` share one path. The transaction finishes,
its facts are applied and its flush takes its place in the queue before either
returns. The number resolves only after that flush succeeds. An empty commit
still waits for earlier writes and can still reject.

## Callbacks

A user function can call the cursor whose batch is running it. In the UniFFI
and C bindings that call would wait for a lock its own thread holds, as
`next_batch` does today. Both methods check for the running thread before
locking and fail with Node's "the cursor is already reading a batch". Other
threads still wait. Transactions keep `INT-001`, checked first.

C checks a null handle, then reentry, then a finished transaction, then the
output pointers, all before it takes the transaction.
