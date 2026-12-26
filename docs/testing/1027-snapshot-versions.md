# Read and commit version verification (#1027)

The Rust methods target the next 3.0.0-line release. See [Read and commit
versions](../DURABILITY.md#read-and-commit-versions) for comparison scope.

## Coverage

| Behavior | Evidence |
|---|---|
| Direct and prepared reads, filters, retractions, batches and gaps | `tests/snapshot_version_test.rs` checks rows with versions across writes, checkpoints, rebuilds, WAL replay, read-only opens and `LogWriter` imports. |
| Lookup failures and migration | `src/cursor.rs` injects page-read errors with and without a counter gap. A v7 copy with header counter 9 and last transaction 3 gives version 3 read-only and after migration. |
| Borrowed and owned commits | `src/db/commit_version_tests.rs` checks versions against the fact log, empty and rejected statements, rollback, drop and writer release on success and failure. |
| Concurrent reads | `src/db/version_races.rs` pauses ordinary and large writers around publication, and readers around snapshot selection. It also checks competing writers and a delayed lookup on the first of two cursors. |
| Recovery | `fault_matrix::versions` compares both commit methods on both writer types. Each fault checks the site, error and subsequent write behavior. A separate run checks rows, version and every log record before and after reopening without a close-time save. |

With `SyncMode::Full` and a synced starting history, a failed or torn WAL
append leaves the old history. A failed WAL sync or final large-commit
meta sync leaves the old history on the handle, but reopening finds the
new history if the complete entry or meta page survived. Earlier large
commit failures leave the old history in both places. Automatic checkpoint
page failures and WAL removal failures leave the new history in both.
WAL append failure blocks later writes with `WAL-007`, page write or sync
failure with `STG-046`. A failed WAL removal (`WAL-006`) alone blocks none.

At seed 760, the [deterministic suite](deterministic-schedules.md) detected
each of the three mutations in [`tests/dst-mutations/`](../../tests/dst-mutations/).
Replaying each failing schedule reproduced the failure 10/10 times.
Without the mutations, each workload passed 1,000 schedules at each of
seeds 760, 761 and 762.

## I/O comparison

On x86_64 Linux with Rust 1.100.1, fresh `git archive` trees of `845c8aaa2e`
and `6122333682` used the same `Cargo.lock` and a temporary native unit test
run with `cargo test --offline --locked --lib io_probe::compare -- --exact --nocapture`.
The base created one file with `[:item :n 1]` checkpointed and one synced
WAL entry for `[:item :n 2]`. Each run used fresh copies of those bytes,
omitting the WAL for checkpointed-only opens and queries. All commits
started with the pending WAL. All runs used
`SyncMode::Full` and `page_cache_size(0)`.

The query was `(query [:find ?n :valid-at "9999-12-31" :where [?e :n ?n] :order-by [?n]])`.
Both cursors were drained without asking for a version. Preparation was
outside the count. Each transaction staged `(transact [[:item :n 3] [:item :n 4]])`.
The chunk size was 10 for ordinary writes and 1 for large writes. The WAL
threshold was 1,000 except for the automatic checkpoint (2).

Each operation ran three times with `storage::fault::arm` at `u64::MAX`
for `ReadEio`, `Eio` and `SyncEio`. The test tallied each matching site
in `fault::on`, checked the sum against `fault::count()` and confirmed no
fault fired. Armed writes can read old pages to simulate lost syncs.
These reads count on both revisions. Counts exclude close and verification.

Each triple is **page reads / writes / syncs**. The two writer types gave
identical counts. Base and HEAD (`6122333682`) use `commit()` for writes.
The third measurement uses `commit_with_version()` on HEAD. The last two columns
apply to all measured variants.

| Operation | Base | HEAD | HEAD with version | WAL writes / syncs / removals | Directory syncs |
|---|---:|---:|---:|---:|---:|
| Open checkpointed only | 2/0/0 | 2/0/0 | — | 0/0/0 | 0 |
| Open with WAL | 2/0/0 | 2/0/0 | — | 0/0/0 | 0 |
| Direct query, checkpointed only | 10/0/0 | 10/0/0 | — | 0/0/0 | 0 |
| Direct query, with WAL | 4/0/0 | 4/0/0 | — | 0/0/0 | 0 |
| Prepared query, checkpointed only | 10/0/0 | 10/0/0 | — | 0/0/0 | 0 |
| Prepared query, with WAL | 4/0/0 | 4/0/0 | — | 0/0/0 | 0 |
| Ordinary commit | 0/0/0 | 0/0/0 | 0/0/0 | 1/1/0 | 0 |
| Automatic checkpoint commit | 9/6/2 | 9/6/2 | 9/6/2 | 1/1/1 | 1 |
| Large commit alone | 1/2/2 | 1/2/2 | 1/2/2 | 0/0/1 | 1 |
| Large transaction including staging | 23/13/2 | 23/13/2 | 23/13/2 | 0/0/1 | 1 |

Ordinary staging added no I/O. No WAL truncation occurred. The counter
does not observe WAL reads. Review of `git diff 845c8aaa2e 6122333682`
showed no changes to `src/wal.rs` or the WAL open and replay calls in
`src/db.rs`. Opening reads the header and replays entries through
`WalReader`. `WalWriter::open_or_create_at` validates and scans the existing
WAL before appending. The measured commits reuse that open writer.
Queries read the snapshot, with replayed facts already in memory.

Separately, `snapshot_version_bounds_page_reads` measured **2 and 2**
page reads for the first lookup on freshly opened checkpointed files of
1,024 and 65,536 single-fact transactions with the page cache disabled.

## Build and tests

- `cargo test` passed 2,333 tests with 23 ignored. `cargo test --features test-hooks`
  passed 2,373 with 32 ignored. The three new rustdoc examples ran.
- `cargo build --profile dist` on Rust 1.100.1 x86_64 Linux produced
  1,279,872 bytes at `845c8aaa2e` and **1,279,912 bytes** with the new
  methods (+40 bytes, 88 below the 1,280,000-byte limit).
- Chrome, Safari, macOS, Windows, coverage gates, docs.rs, semver checks
  and Kani were not run locally.
