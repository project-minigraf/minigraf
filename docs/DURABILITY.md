# Durability, Recovery and Operations

This guide is for teams that run Minigraf where losing or corrupting data matters. It covers what survives a crash, what happens when a database is opened after one, where a database can live, how to back it up and restore it, how to check and repair a file, how to upgrade, and what to do about each storage error.

It describes v3.0.0 (file format v8). For v2.x, see the [known issues](https://github.com/project-minigraf/minigraf/issues/421): v2.x checkpoints are not crash-atomic (#374), so some of what follows does not hold there.

## Files and commits

A file-backed database is two files in one directory:

| File | Holds | Lifetime |
|---|---|---|
| `app.graph` | Every checkpointed fact: four indexes, a dictionary, long strings, a free list, and two meta pages | Permanent |
| `app.graph.wal` | Every transaction committed since the last checkpoint, one CRC32-protected entry each | Created by the first write after a checkpoint, deleted by the next checkpoint |

A successful `transact` or `retract` through `Minigraf::execute`, or a successful `commit()` or `commit_with_version()` on a borrowed or owned write transaction, confirms the commit. [Some errors come after publication](#failures-while-running). On the ordinary path, where staged facts stay at or below `transaction_chunk_facts`, a transaction with facts to record writes one WAL entry and applies the facts in memory. A checkpoint may then move them into `app.graph`. After a crash the transaction is there in full or absent entirely. Rolling back or dropping an ordinary transaction before commit writes nothing. [Large transactions](#large-transactions) write working pages before commit and commit directly to `app.graph`.

A **checkpoint** copies the committed transactions from memory into `app.graph` and deletes the WAL. It runs:

- after every `wal_checkpoint_threshold` WAL entries (default 1,000), inside the write that reaches the threshold;
- when `checkpoint()` is called;
- when the last clone of the handle is dropped (a clean close).

`wal_checkpoint_threshold(usize::MAX)` turns off the first and the last: for ordinary transactions at or below `transaction_chunk_facts`, only `checkpoint()` writes their facts to `app.graph`, and the WAL holds everything else. [Large transactions](#large-transactions) still write `app.graph` and commit as checkpoints regardless of this setting.

A checkpoint is copy-on-write. It writes new pages only where the current meta page does not point, syncs them, then writes the other meta page and syncs again. That meta page is the only commit point. A crash at any moment leaves the previous checkpoint intact, and transactions already in the WAL can be replayed. Every page carries a CRC32, its own page id and the checkpoint generation that wrote it, checked on every read.

Rules (`(rule ...)`) and registered aggregates and predicates live in memory, not in the file. Register them again after every open (rule persistence is #241).

## Read and commit versions

In the next 3.0.0-line release, Rust and browser callers can compare two versions to tell whether a concurrent read included a write.

- `commit_with_version()?` on a `WriteTransaction` or `OwnedWriteTransaction` gives `Some(v)` for the `tx_count` stamped on all its assertions and retractions. Even retracting an absent fact records a retraction. `None` means the commit succeeded with nothing to record and used no number. An error carries no version.
- `Cursor::snapshot_version()?` gives the newest recorded `tx_count` in the fact history selected by `Minigraf::query` or `PreparedQuery::query`, or 0 for an empty history. Later commits do not change it, even if you first ask after reading the last batch. The lookup can fail while reading the file without moving the cursor. A successful lookup does not guarantee delivery of later batches.
- In the browser, `BrowserCursor.snapshotVersion()` returns a `bigint`. `BrowserWriteTransaction.commitWithVersion()` returns a promise of a `bigint`, or of `undefined` when there was nothing to record. It resolves after the IndexedDB flush, so a rejected commit has no number even if reads already show its facts. An `importGraph()` replaces the history. Earlier cursors then fail with `API-018` when asked for their version, but a commit number you already hold cannot fail: discard it when you call `importGraph()`, even if the import rejects or the commit is still pending.

**Within one open database**, and in the browser with no `importGraph()` between them, the read's version is at least `v` exactly when its history includes that commit, even if `:as-of`, `:valid-at` or other filters hide its facts. This covers the handle, its clones and their cursors, prepared queries and transactions, until the `u64` counter runs out. `LogWriter::advance_tx_count(u64::MAX)` can exhaust it. Checkpoints and index rebuilds create no version. Empty or failed writes can leave gaps, and a concurrent writer can advance `current_tx_count()` before publishing its facts.

Equal versions mean equal fact history within that scope. Answers can differ because rules, registered functions and the current time used by default for valid time are outside the version. Queries inside a write transaction can see staged facts and have no public version.

**Neither number verifies durability.** A read can include a commit whose call has yet to return or returned an error. A successful commit has the guarantees of its [sync mode](#what-survives-a-crash). A power loss or a later failed sync can lose unsynced `Normal` commits.

Reopening the same history preserves its number, but the file has no identity that lets you compare versions across opens. A restore, copy or import can put a different history behind the same number. After reopening, a later commit can reuse the number of a lost `Normal` commit or a failed write.

## What survives a crash

| Event | `SyncMode::Full` (default) | `SyncMode::Normal` |
|---|---|---|
| Process crash, `kill -9`, panic with `panic = "abort"`, `std::process::exit` | Every committed transaction | Every committed transaction |
| Operating-system crash or power loss | Every committed transaction | Every transaction up to the last checkpoint, plus whichever later WAL entries reached the disk, in order |
| `Minigraf::in_memory()` | Nothing | Nothing |

A crash during a checkpoint is no different: the file keeps the previous checkpoint, and the WAL is replayed.

For ordinary transactions at or below `transaction_chunk_facts`, **`SyncMode::Full`** calls `fdatasync` on the WAL after every entry before the write returns. When it creates the WAL, it syncs the header and the parent directory, so the new file's name survives a power loss too (#389). A committed transaction survives a power loss.

On that ordinary path, **`SyncMode::Normal`** writes the WAL entry with no sync. The entry is in the operating system's page cache, which survives the process but not the machine. It reaches the disk at the next checkpoint, which syncs `app.graph` in both modes. After a power loss, replay stops at the first damaged or missing entry, so what comes back is a prefix of the committed transactions, never a transaction in part and never a later one without an earlier one. Use it for bulk loads that can be re-run from a known point, and call `checkpoint()` at the points you would re-run from. With `SyncMode::Normal` and `wal_checkpoint_threshold(usize::MAX)`, ordinary transaction entries are not synced unless a later `Full` commit syncs the WAL or a checkpoint makes the facts durable in `app.graph`. Creating the WAL still syncs its header and parent directory; [large transactions](#large-transactions) still commit durably in either mode.

Batching is the other lever: `begin_write()`, several `execute()` calls and one `commit()` write one WAL entry while the staged facts stay at or below `transaction_chunk_facts`, with one entry sync in `Full` mode and none in `Normal`. Crossing that threshold takes the [large-transaction path](#large-transactions).

### Per-transaction mode

`Minigraf::begin_write_with(TxOptions::new().synchronous(mode))` chooses the mode of one `WriteTransaction`'s commit, whatever the database's mode (#871); `begin_write()` and `execute()` use the database's. The mode is not kept: the next transaction uses the database's again. So one WAL can hold entries committed both ways:

- A **process crash** keeps every committed transaction, in either mode.
- A **power loss** keeps a prefix of the commit order, never a transaction in part and never a later one without an earlier one. The prefix includes every transaction up to the last `Full` commit, the last checkpoint, or whichever is later: a `Full` commit syncs the whole WAL file, so the `Normal` entries before it become durable with it. Entries committed with `Normal` after the last `Full` commit may be lost.
- A `Normal` commit never weakens a transaction committed before it.
- A [large transaction](#large-transactions) commits as a checkpoint, so it is durable in both modes. The per-transaction mode has no effect on it.

For example, a database opened `Full` can run a bulk load as `Normal` transactions and end it with one `Full` transaction (or a `checkpoint()`), which makes the whole load durable at once.

### Large transactions

On a file-backed database, a transaction becomes **large** when its staged facts would exceed `transaction_chunk_facts` (default 65,536, or the `TxOptions::chunk_facts` override for a `WriteTransaction`). It builds new trees by copying pages as needed in `app.graph`. It writes any committed facts still pending in memory into those trees first, then writes the large transaction's facts in chunks. Commit syncs the pages, writes the next meta page, syncs again, then deletes the WAL. It writes no WAL entry for the large transaction and is durable in either sync mode, regardless of `wal_checkpoint_threshold`.

Before writing the first page, the transaction makes sure a WAL exists. If a crash interrupts the transaction before commit, the WAL header identifies the base generation to reopen; it does not contain the large transaction's writes. If it creates the WAL, it writes and syncs the header and syncs the parent directory, even in `Normal` mode; an existing WAL retains its earlier entries.

A large transaction rolled back or dropped before commit may therefore have created that WAL and written index and dictionary pages, long-value pages, and temporary claims-tree pages used to track triples replaced by a statement. These writes may include copies of earlier committed, uncheckpointed facts as well as the transaction's own facts. Rollback publishes no meta page and leaves the committed state unchanged: the written pages are free in the active generation or beyond its page count. It does not erase those bytes or delete the WAL. The handle is marked dirty so the next checkpoint writes a meta page before removing the WAL. A crash before the large transaction's commit point likewise leaves its facts uncommitted; only earlier transactions in the WAL are replayed.

**What durability assumes.** A sync is only as good as the storage under it. Minigraf assumes that when `fdatasync`/`fsync` (`FlushFileBuffers` on Windows) returns, the data is on stable storage. Disks or controllers with a volatile write cache that ignore flushes, virtual machines with an "unsafe" disk cache mode, and some network or FUSE filesystems break that assumption, and a power loss there can lose committed transactions or tear a page. A torn or rotted page is detected by its checksum on the next read (`STG-029`); it is not silently read.

**Browser IndexedDB (`BrowserDb.open`).** There is no WAL. Each `transact` and `retract` is a checkpoint whose pages, meta page and freed page keys are written in one IndexedDB `readwrite` transaction, and the returned promise resolves after that transaction completes. Closing the tab before then loses that write, whole. How durable a completed IndexedDB transaction is on a power loss is up to the browser.

**WASI.** The `wasm32-wasip1` build has no file backend: its databases are in memory and end with the process.

## Browser storage modes

From v3.0.0 `BrowserDb.openOpfs(name)` is an explicit second persistent mode,
starting at Tier 2 inside the Tier 1 browser binding. It requires a dedicated
worker in a secure context (HTTPS or localhost). `BrowserDb.open(name)` keeps
its IndexedDB mode, now also available in workers; `openInMemory()` is transient.
The same name in the two persistent modes identifies separate databases. There
is no automatic fallback or migration. Move data explicitly with `exportGraph()`
and `importGraph()`; exported v8 bytes open natively without a WAL, and OPFS can
import supported v7 files through migration.

OPFS maps the name exactly to `<name>.graph` in the origin's root directory.
Empty names, `.`, `..`, slash/backslash and NUL are API-017. No suffix is
reserved: every database entry ends in `.graph`; an import staging entry is
`<name>.graph-import`, which no database name maps to.
The exclusive sync access handle is the lock: another open in the same worker,
another worker or tab fails with STG-026. `close()` releases it immediately;
worker termination also releases it. A refused open releases any handle it took.
Unsupported contexts or denied origin directory access are API-026, with no
fallback. Other storage failures are STG-048, naming the operation and browser
exception (or short transfer).

Every OPFS transaction commits directly through v8 copy-on-write: write data
pages, `flush()`, write the alternate meta, `flush()`. Its Promise resolves after
both flushes; there is no WAL or separate asynchronous persistence step. On
interruption, reopen selects the complete previous or new commit, retaining
acknowledged commits subject to the browser's storage guarantees. Worker kills
exercise process interruption, not power loss. Browser `flush()` only attempts
to transfer cached changes to underlying storage; it is not a power-loss promise.

With exactly one valid meta page, OPFS opens at it regardless of later-generation
pages or damage in the other slot. This recovers an interrupted WAL-less commit.
It also gives up native STG-033's protection against silently losing a completed
checkpoint when its newest meta later rots. Native recovery is unchanged.
With two valid slots the higher generation wins; other integrity checks remain.

A rejected commit is **unconfirmed**, not necessarily absent: a short/failed meta
write may still have installed a complete valid meta. Later writes/checkpoints
fail with STG-046 until close/reopen. Reads may include the attempted transaction.
`close()` saves nothing and does not retry the failed commit. Reopen and inspect
before retrying the transaction.

`close()` is synchronous and idempotent in every mode. It discards open staged
transactions and invalidates earlier dependents (API-018), even while they remain
referenced. Reentrant close inside a running query's UDF or close during OPFS
import is API-027 and leaves the database open. Disposal operations remain valid.
Deferred execute/checkpoint/import bodies that start after close are API-018.
An already applied OPFS/in-memory transaction commit resolves after close; an
IndexedDB commit whose flush has not been submitted rejects with API-018 and
never submits it. An already submitted IndexedDB flush settles by its own result.

OPFS import admits an empty blob; a nonempty v8 image with a selectable meta
and complete, verified contents (including an empty v8 image); or a supported v7
image that migrates completely. Nonempty torn or zero-filled initial Minigraf
images are rejected even if opening those bytes as a file could recover an
interrupted creation.
A meta counting pages beyond the input is STG-044. Exports normalize a missing
second meta slot after interrupted creation, while failed reads of existing
pages remain errors. Import stages the verified image in
`<name>.graph-import`. Publication makes the new image recoverable before copying
it over the main file; interruption and reopen finish with the complete old or
new image. A pre-publication failure preserves the old database and dependents;
a publication failure closes the handle because the outcome is unknown. Success
invalidates earlier cursors/prepared queries. Cleanup failure after publication
does not reject the import; a later open finishes it. The main file stays locked
during staging, publication and recovery. Calls admitted while importing are
API-027; API-018 takes precedence, and busy takes precedence over INT-001.

OPFS reads healthy v8 pages on demand through a 256-page cache. The storage bound
excludes query working state, results/export blobs, import input, v7 migration,
transaction facts, pages and quarantine metadata held for long-open cursors,
and recovery scans. [The measurement record](benchmarks/441-opfs/README.md)
records the completed Chromium and Firefox memory checks: both used 1,245,184
bytes of wasm memory for each OPFS size (zero growth between 4 MiB and 40 MiB).
WebKit remains unrun because its browser binary is unavailable.

Both persistent modes use browser-managed origin quota and eviction. Applications
may request `navigator.storage.persist()` themselves; Minigraf never requests it.
Quota errors during OPFS commit are STG-048 and follow the failed-handle rule.
Private-browsing behavior is engine/policy dependent. Actual checks recorded
Chromium incognito opening OPFS and querying `[[42]]`, and Firefox private mode
rejecting with API-026 / SecurityError. WebKit private mode remains unrun; see
the measurement record for the exact engines and harness limitations.

## Opening after a crash

Opening a file-backed database:

1. Takes the file lock (see [Where a database can live](#where-a-database-can-live)). A lock held by a crashed process is released by the kernel when it dies, so there is never a stale lock to clean up.
2. Reads both meta pages and opens at the valid one with the higher generation. If only one is valid, the WAL's recorded base generation and the pages in the file are checked to make sure the damaged one did not hold a newer completed checkpoint; if it did, the open fails with `STG-033` instead of silently going back. If the WAL was created at a later generation than the newest meta page, it belongs to a later state of the file and the open fails with `STG-047` (#535).
3. Checks the meta page against the file: unknown feature bits are `STG-034`, a file shorter than the meta page says is `STG-044`.
4. Replays the WAL into memory, skipping entries at or below the file's checkpointed transaction count, and stopping at the first truncated or damaged entry. If the WAL cannot be read because of an I/O error, the open fails and leaves the WAL unchanged, so a later open can still replay it.
5. For a read-write open, cuts the WAL back to the end of its last valid entry and syncs it, so the next commit lands where replay will find it (#513).

Opening never rebuilds an index and never scans the file. A format v7 file (from v2.x) is upgraded the first time it is opened read-write; see [Upgrading](#upgrading).

| Step | Cost | Measured |
|---|---|---|
| Open a checkpointed file | Constant: two meta pages are read, the rest is paged in on demand | 0.12–0.14 ms and 3 MiB of RSS at 100K, 1M and 10M facts ([BENCHMARKS.md](BENCHMARKS.md#performance-envelope-v300-394)) |
| WAL replay | Linear in the WAL's facts; they are held in memory until the next checkpoint | Bounded by `wal_checkpoint_threshold` (1,000 transactions by default) unless that is raised |
| First open of a v7 file | Linear in the file: every fact is read, re-indexed and written once | One time only |

After a crash, the first checkpoint writes the replayed transactions to `app.graph` and deletes the WAL. That happens at the next automatic checkpoint, at `checkpoint()`, or at a clean close.

A read-only open (`OpenOptions::read_only(true)`) applies the WAL in memory but never writes or deletes it, so a reader sees what a crashed writer committed without changing anything on disk.

## Failures while running

A write can return an I/O error before or after its facts become visible. This applies to autocommit `execute` and to both `commit()` and `commit_with_version()`.

- **Appending or syncing a WAL entry fails.** The handle does not show the transaction. If a complete entry survives until reopen, recovery replays it. Reads keep working. Later fact writes through this handle fail with `WAL-007` until reopen or a successful checkpoint.
- **A checkpoint page write or sync fails** (automatic, explicit, at close, or in `rebuild_indexes()`). An automatic checkpoint runs after publication, so the handle already shows the write. Reopening reads the newest complete checkpoint and replays the surviving WAL entries.
- **A large commit fails while writing or syncing pages.** The handle does not show the transaction. If the new meta page was never written, the earlier checkpoint and WAL still govern recovery. If the final sync failed, the whole transaction may be present after reopening, depending on whether the new meta page survived.
- **WAL removal fails after a checkpoint or large commit** (`WAL-006` if deletion fails, `WAL-008` if the database was moved while open, or `INT-000` if Minigraf cannot tell whether the WAL exists or, on Unix, if the parent directory sync after the deletion fails). The save succeeded and the facts are visible. This failure alone does not block later writes. Replay skips entries the checkpoint already includes.

After a page write or sync failure in a checkpoint or large commit, later writes, checkpoints and index rebuilds through that handle fail with `STG-046`. Queries keep working. Minigraf does not retry the save, even at close, because a failed sync can leave the kernel treating discarded pages as clean.

**If the outcome is uncertain, stop writing.** Keep `app.graph` and its WAL together. Do not delete or repair either file. To preserve the exact files, take an [atomic filesystem or volume snapshot](#backups) **before closing**. Dropping the last handle normally runs a best-effort checkpoint. After a failed WAL append it can save just the facts visible in memory and remove the WAL, discarding even a complete entry for the uncertain write.

Fix the underlying problem (for example, free disk space or check the device and kernel log), drop every clone and reopen. Compare the data with the expected change before retrying. Check the fact log if the current answer alone cannot tell you whether the write took effect.

## Where a database can live

| Setup | Status |
|---|---|
| Linux on ext4 or xfs, macOS on APFS, Windows on NTFS, local disk | Tier 1: tested on every change |
| NFSv4 with working locks | Supported with caveats: network filesystems add latency and failure modes local disks do not have |
| NFSv3 without `lockd`, FUSE filesystems that cannot lock | `open()` fails with `STG-027`. `OpenOptions::allow_unlocked(true)` opens anyway; use it only when nothing else can open the file |
| NFSv3 mounted with `-o nolock` | Unsupported for more than one host: the client grants locks locally, so two hosts can both "hold" the lock and corrupt the file. Minigraf cannot detect this |
| Folders synced by Dropbox, iCloud Drive, OneDrive and similar | Avoid: they copy `app.graph` and `app.graph.wal` independently and at any moment |

**Locking.** The lock is a kernel lock on `app.graph` itself (`flock` on Unix, `LockFileEx` on Windows); there is no lock file. A read-write open is exclusive: a second one fails with `STG-025` in the same process and `STG-026` in another (after retrying for about 375 ms). Read-only opens share the file with each other but not with a read-write open. Inside one process, open the file once and clone the handle: clones are cheap and share one database.

**Containers.** Kernel locks work across containers that share a volume on one Linux host, and a crashed container's lock is released when its process dies, whatever its PID namespace (#317). For a rolling update, the new container's `open()` fails with `STG-026` until the old one exits: either stop the old one first (a "recreate" strategy) or retry the open. Two hosts writing one network volume follow the NFS rows above.

**Windows.** The lock is mandatory: while a database is open, no other handle can read `app.graph`, including backup tools, antivirus scanners and a second handle in the same process (os error 33). Close the database before copying it.

## Backups

The WAL is part of the database. A copy of `app.graph` without `app.graph.wal` loses every transaction since the last checkpoint.

**Offline copy (simplest).** Close every handle in every process, then copy the directory's `app.graph`, and `app.graph.wal` if there is one. After a clean close the WAL is normally gone, unless the handle was opened with `wal_checkpoint_threshold(usize::MAX)` or a checkpoint failed.

**Filesystem or volume snapshot.** An atomic snapshot of the volume holding both files (ZFS, btrfs, LVM, a cloud disk snapshot) is crash-consistent: restoring it is the same as recovering from a power loss at that instant, and the [table above](#what-survives-a-crash) applies. A copy made file by file is not a snapshot.

**Online copy from the running process.** A process that has the database open can copy it to a new file without stopping writers, with `fact_log` and `LogWriter`:

```rust
use minigraf::{FactFilter, LogWriter, OpenOptions};

// `db` is the application's open handle; the target must not exist.
let log = db.fact_log(&FactFilter::new())?;
let tx_count = db.current_tx_count();
let mut out = LogWriter::create("backup/app.graph", OpenOptions::new())?;
for record in log {
    out.append(&record?)?;
}
out.advance_tx_count(tx_count)?;
out.finish()?;
```

- The log reads the database as it was when it opened, uncheckpointed transactions included. Writes and checkpoints go on meanwhile. The log pins the committed generation it opened on, so checkpoints do not reuse the pages it reads: on a database taking many writes, the file grows by the pages checkpoints replace until the log is dropped, and later checkpoints reuse them. A query cursor (`Minigraf::query`) pins the same way until it is closed or dropped.
- Read the transaction count after opening the log, so it covers every logged transaction. The copy keeps every fact version with its `tx_count`, `tx_id` and valid-time window, so `:as-of` and `:valid-at` answer the same; internal ids and page layout are new.
- The copy is built at `backup/app.graph.partial` and renamed into place by `finish()`, so an interrupted backup never leaves a partial file under the final name.

A process that does not have the database open can do the same through a read-only open, but only while no read-write handle is open anywhere.

**Do not** copy `app.graph` while a read-write handle is open: a checkpoint can run during the copy, the copy misses the WAL, and on Windows the read fails.

### Restoring

1. Stop every process that uses the database.
2. Move the current `app.graph` and `app.graph.wal` aside rather than deleting them.
3. **Make sure no `app.graph.wal` is left in the directory**, then copy in the backup's `app.graph`, and its `app.graph.wal` if the backup has one. A WAL from a later state of the database, next to an older `app.graph`, would leave a gap in the history; open refuses it with `STG-047` (#535). v2.x cannot detect it and replays it.
4. Open the database and run `verify()` (below).

## Checking and repairing a file

Every page read checks the page's checksum, id and generation, so a torn or rotted page is an error on the read that reaches it (`STG-029`, `STG-030`, `STG-031`). `verify()` finds damage those checks cannot see:

```rust
let report = db.verify()?;
if !report.is_ok() {
    for problem in &report.problems {
        eprintln!("{problem}");
    }
}
```

It walks every committed page (O(file) time, O(pages) memory) and reports index trees that disagree with EAVT (`STG-038`), keys out of order or pages reached twice (`STG-039`), dictionary problems (`STG-036`, `STG-040`), free-list problems (`STG-035`) and page read errors, one structured error each. It holds the write lock, so writes wait while queries go on; a read-only handle can run it too. Uncheckpointed transactions are not checked: they are in memory and in the WAL, whose entries carry their own CRC. Run it after a restore, after a crash on storage you do not fully trust, and on a schedule if the data is critical.

If `verify()` reports problems:

- **Index or free-list damage** (`STG-038`, `STG-039` or a page error inside an index tree, `STG-035`): call `rebuild_indexes()`. It rebuilds all four indexes from one that is intact and agrees with another (or the only intact one), derives the free list again, and commits like a checkpoint, uncheckpointed writes included. It takes O(facts) time and memory, and a crash during it leaves the previous checkpoint. Run `verify()` again afterwards.
- **`rebuild_indexes()` fails with `STG-041`**, or the dictionary or a value page is damaged: no index can serve as the source. The file is not modified. Restore from a backup.

Copy the damaged `app.graph` and `app.graph.wal` somewhere safe before repairing or restoring, so the damage can be examined later.

## Upgrading

### From v2.x (format v7) to v3

v3 upgrades a v7 file to v8 the first time it opens it read-write. The upgrade re-indexes every fact, is crash-safe (the next open finishes or repeats an interrupted upgrade), and is one way: v2.x cannot open a v8 file (`STG-006`). A WAL left by v2.x is replayed after the upgrade.

1. Stop the application so the database is closed cleanly.
2. Back up `app.graph`, and `app.graph.wal` if there is one. v7 fact pages have no checksums, so keep this copy until the upgraded file has passed `verify()` and your own checks.
3. Optional dry run: open the file with `OpenOptions::read_only(true)` under v3. It reads the v7 file into memory without upgrading it (memory grows with the file), so you can run your queries against v3 first.
4. Open it read-write under v3. The first open takes time proportional to the file.
5. Run `verify()`.

Some query results change in v3 for existing data; check them against [Upgrading to v3](https://project-minigraf.github.io/minigraf-docs/v3.0.0/upgrading-to-v3/).

**Rolling back to v2.x** means restoring the backup from step 2: transactions committed under v3 are not in it. There is no v8-to-v7 writer. To carry later data back, re-apply it through v2.x `transact`: valid time can be kept with `:valid-from`/`:valid-to`, transaction time cannot.

### Within v3

The v8 format is frozen from 3.0.0-alpha: every 3.x release reads and writes files every other 3.x release can read. Under [PHILOSOPHY §7](../PHILOSOPHY.md#7-stability--backwards-compatibility), a format change never ships in a minor or patch release; a future major that changes the format bumps the version in the file header. `STG-034` is a defensive check for unknown bits in the meta page's `required_features`, which a released 3.x should never hit. No 3.x minor or patch may introduce a new required bit. Formats v1–v6 are not readable by v3 (`STG-028`): open them once with v2.x first.

## Errors: retry, reopen, or restore

Every error has a code (`MinigrafError::code()`); the [error reference](https://project-minigraf.github.io/minigraf-docs/v3.0.0/error-reference/) describes each one. For the storage and WAL errors:

| What to do | Codes |
|---|---|
| **Retry later.** Nothing is wrong with the file | `STG-026` (another process holds the database: wait for it to exit) |
| **Fix the setup.** The file is fine | `STG-025` (this process already has the file open: reuse that handle), `STG-027` (the filesystem cannot lock), `STG-042` (no file at the path, read-only open), `STG-043` (the log writer's target exists), `WAL-006` (the WAL could not be deleted after a checkpoint, usually directory permissions; nothing is lost), `WAL-008` (the file, its directory or a symbolic link to it was moved while open: put it back, or close and reopen at the new path) |
| **Reopen.** The handle refuses further fact writes for the three codes listed here. Other I/O errors may also block writes. [Check the data before retrying a write](#failures-while-running). | `STG-046`, `WAL-007` (a successful checkpoint can also clear this refusal), `API-001` (a thread panicked while holding the write lock), or an I/O error from a write or checkpoint (fix the cause first) |
| **Use another library version.** The file is not modified | `STG-006` (format newer than this library), `STG-028` (format older than v7: open with v2.x first), `WAL-002` (WAL from another version: open with that version and `checkpoint()`) |
| **Check the file's origin.** The file is not modified | `STG-034` (unknown `required_features` bits: a defensive check that a released 3.x should never hit; see [Within v3](#within-v3)) |
| **Repair.** Found by `verify()` | `STG-035`, `STG-038`, `STG-039` → `rebuild_indexes()`. `STG-036`, `STG-040` → restore |
| **Restore from backup.** The file is damaged or is not this database; a failed open leaves it unmodified | `STG-029`, `STG-030`, `STG-031` (a damaged page; inside an index, try `rebuild_indexes()` first), `STG-032`, `STG-033`, `STG-041`, `STG-044`, `STG-045`, `STG-002` (not a Minigraf file: check the path) |
| **Restore, or accept losing the WAL** | `WAL-001` (the `.wal` file is not a WAL), `STG-047` (the `.wal` is from a later state than `app.graph`, usually a restore that left the current WAL in place: move the WAL aside, or restore the `app.graph` it belongs to). Copy both files first. Deleting the `.wal` opens the database without the transactions since the last checkpoint |

A write that returns an I/O error may still have committed (see [Failures while running](#failures-while-running)); check before writing it again.

## Known limitations

- **A damaged WAL entry ends replay.** Replay stops at the first entry whose CRC fails, and a read-write open then cuts the WAL there, so a bit flip in the middle of the WAL loses that entry and every later one without an error. With `SyncMode::Full` this needs damage after the sync; a torn entry from a crash is always the last one.
- **One writing process at a time.** A database is single-writer; a second process gets `STG-026`. Share one handle inside a process, or put one process in front of the database.
- **No online backup from another process.** A read-only open needs every read-write handle closed. Copy from inside the writing process (see [Backups](#backups)), or use a volume snapshot.
- **Rules and registered functions are not stored** in the file (#241). Register them after every open.
- **Uncheckpointed transactions are held in memory.** A very large `wal_checkpoint_threshold` grows memory and WAL replay time with the pending transactions. A fact log or cursor left open keeps the transactions that were uncheckpointed when it opened in memory, and the pages later checkpoints replace in the file, until it is dropped; a crash or reopen frees those pages.

Open bugs that affect stored data or recovery carry the [`data-integrity`](https://github.com/project-minigraf/minigraf/issues?q=is%3Aopen+label%3Adata-integrity) and [`durability`](https://github.com/project-minigraf/minigraf/issues?q=is%3Aopen+label%3Adurability) labels; a fix for a published line stays open until its patch release ships, while a fix on a branch with no release yet closes when it merges. Bugs in the current published release, with workarounds and fix versions, are listed in [#421](https://github.com/project-minigraf/minigraf/issues/421).
