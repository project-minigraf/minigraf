//! Write-Ahead Log (WAL) for Minigraf.
//!
//! The WAL sidecar file (`<db>.wal`) stores committed transaction entries as
//! CRC32-protected binary records. Facts go to the WAL before the main file,
//! ensuring crash safety.
//!
//! # File layout
//!
//! ```text
//! WAL header (32 bytes):
//!   magic:    [u8; 4]  = b"MWAL"
//!   version:  u32 LE   = 1
//!   reserved: [u8; 24]
//!
//! WAL entries (variable length, sequential):
//!   checksum:  u32 LE  CRC32 of everything after this field in this entry
//!   tx_count:  u64 LE  monotonic counter from FactStorage
//!   num_facts: u64 LE
//!   facts:     for each fact: fact_len: u32 LE | fact_bytes: [u8; fact_len]
//! ```

use crate::db::SyncMode;
use crate::error::{ErrorCode, bail_coded, err_coded};
use crate::graph::types::Fact;
use crate::storage::dir_sync::sync_parent_dir;
use crate::storage::packed_pages::MAX_FACT_BYTES;
use anyhow::Result;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

const WAL_MAGIC: [u8; 4] = *b"MWAL";
const WAL_VERSION: u32 = 1;
const WAL_HEADER_SIZE: usize = 32;

// ─── WAL Header ─────────────────────────────────────────────────────────────

fn write_wal_header(file: &mut File) -> Result<()> {
    let mut buf = [0u8; WAL_HEADER_SIZE];
    buf[0..4].copy_from_slice(&WAL_MAGIC);
    buf[4..8].copy_from_slice(&WAL_VERSION.to_le_bytes());
    // bytes 8..32 are reserved zeros
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&buf)?;
    file.sync_all()?;
    Ok(())
}

fn validate_wal_header(file: &mut File) -> Result<()> {
    let mut buf = [0u8; WAL_HEADER_SIZE];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut buf)?;

    if buf[0..4] != WAL_MAGIC {
        bail_coded!(ErrorCode::Wal001);
    }
    let version = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if version != WAL_VERSION {
        bail_coded!(ErrorCode::Wal002, version, WAL_VERSION);
    }
    Ok(())
}

/// Whether an existing WAL file's header is intact, or too short to
/// contain one at all.
enum WalHeaderState {
    /// At least `WAL_HEADER_SIZE` bytes present; validated by
    /// `validate_wal_header` (magic/version checked separately).
    Present,
    /// A new WAL, or one whose header write a crash interrupted: it cannot hold
    /// an entry yet (#308).
    Absent,
}

/// Distinguishes a too-short WAL file from one long enough to validate.
/// Does not itself validate magic/version -- callers still run
/// `validate_wal_header` on the `Present` case.
fn check_wal_header_length(file: &mut File) -> Result<WalHeaderState> {
    let len = file.metadata()?.len();
    if len < WAL_HEADER_SIZE as u64 {
        Ok(WalHeaderState::Absent)
    } else {
        Ok(WalHeaderState::Present)
    }
}

// ─── Entry serialization ────────────────────────────────────────────────────

fn serialize_entry(tx_count: u64, facts: &[Fact]) -> Result<Vec<u8>> {
    // Build payload (everything covered by the checksum)
    let mut payload: Vec<u8> = Vec::new();
    payload.extend_from_slice(&tx_count.to_le_bytes());
    payload.extend_from_slice(&(facts.len() as u64).to_le_bytes());
    for fact in facts {
        let fact_bytes = postcard::to_allocvec(fact)?;
        if fact_bytes.len() > MAX_FACT_BYTES {
            bail_coded!(ErrorCode::Wal003, fact_bytes.len(), MAX_FACT_BYTES);
        }
        let fact_len = u32::try_from(fact_bytes.len())
            .map_err(|_| err_coded!(ErrorCode::Wal004, fact_bytes.len()))?;
        payload.extend_from_slice(&fact_len.to_le_bytes());
        payload.extend_from_slice(&fact_bytes);
    }

    let checksum = crc32fast::hash(&payload);

    let mut entry = Vec::with_capacity(payload.len().saturating_add(4));
    entry.extend_from_slice(&checksum.to_le_bytes());
    entry.extend_from_slice(&payload);
    Ok(entry)
}

// ─── Public types ───────────────────────────────────────────────────────────

/// A single committed transaction entry read from the WAL.
#[derive(Debug)]
pub struct WalEntry {
    pub tx_count: u64,
    pub facts: Vec<Fact>,
}

// ─── WalWriter ──────────────────────────────────────────────────────────────

/// Appends committed transaction entries to the WAL sidecar file.
///
/// Created by `Minigraf::open()` for file-backed databases.
/// Not used for in-memory databases.
pub struct WalWriter {
    file: Option<File>,
    sync_mode: SyncMode,
    /// An append failed, so the file may end in a partial entry. Later
    /// appends would land after it, where replay never reaches (#513).
    failed: bool,
}

impl WalWriter {
    pub(crate) fn closed(sync_mode: SyncMode) -> Self {
        Self {
            file: None,
            sync_mode,
            failed: false,
        }
    }

    pub(crate) fn needs_open(&self) -> bool {
        self.file.is_none() && !self.failed
    }

    /// Open an existing WAL or create a new one.
    ///
    /// If creating, writes the WAL header.
    /// If opening, validates the header and seeks to the end for appending.
    pub fn open_or_create(path: &Path, sync_mode: SyncMode) -> Result<Self> {
        // Try atomic create-new first (no TOCTOU window)
        let (mut file, header) = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(file) => (file, WalHeaderState::Absent),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let mut file = OpenOptions::new().read(true).write(true).open(path)?;
                let header = check_wal_header_length(&mut file)?;
                (file, header)
            }
            Err(e) => return Err(e.into()),
        };

        match header {
            WalHeaderState::Present => {
                validate_wal_header(&mut file)?;
                // A crash during an append can leave a partial entry at the
                // end. Replay stops there, so an entry appended after it
                // would be lost: cut it off before appending (#513).
                let (_, valid_end) = scan_entries(&mut file)?;
                if file.metadata()?.len() > valid_end {
                    file.set_len(valid_end)?;
                    file.sync_all()?;
                }
            }
            WalHeaderState::Absent => write_wal_header(&mut file)?,
        }
        let end = file.seek(SeekFrom::End(0))?;
        // Without this sync a power loss can lose the whole file (#389). Only a
        // complete entry proves that it succeeded before.
        if end == WAL_HEADER_SIZE as u64 {
            sync_parent_dir(path)?;
        }
        Ok(WalWriter {
            file: Some(file),
            sync_mode,
            failed: false,
        })
    }

    /// The `SyncMode` this writer was opened with. Used only in tests, to
    /// verify that `SyncMode` reaches `WalWriter` from every call site.
    #[cfg(test)]
    pub(crate) fn sync_mode(&self) -> Option<SyncMode> {
        self.file.is_some().then_some(self.sync_mode)
    }

    /// Serialize `facts` as a WAL entry and append it to the file.
    ///
    /// The entry is written atomically from the caller's perspective:
    /// a partial write produces a bad CRC32, which the reader discards.
    /// Then flushes to disk, unless `sync_mode` is `SyncMode::Normal` — see [`SyncMode`].
    ///
    /// After a failed write or sync, every later append fails with WAL-007:
    /// the file may end in a partial entry, and replay stops there (#513). A
    /// new writer (after a checkpoint deletes the WAL, or on reopen) starts
    /// clean. Whether the failed entry itself is durable is unknown: it is
    /// replayed on reopen if it reached the disk whole, and lost otherwise.
    pub fn append_entry(&mut self, tx_count: u64, facts: &[Fact]) -> Result<()> {
        if self.failed {
            bail_coded!(ErrorCode::Wal007);
        }
        let entry_bytes = serialize_entry(tx_count, facts)?;
        let written = self.write_entry(&entry_bytes);
        if written.is_err() {
            self.failed = true;
        }
        written
    }

    fn write_entry(&mut self, entry_bytes: &[u8]) -> Result<()> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| err_coded!(ErrorCode::Api009))?;
        #[cfg(test)]
        if let Some(n) = TEAR_NEXT_APPEND.take() {
            file.write_all(&entry_bytes[..n.min(entry_bytes.len())])?;
            return Err(io::Error::other("test: torn WAL append").into());
        }
        file.write_all(entry_bytes)?;
        match self.sync_mode {
            SyncMode::Full => file.sync_data()?,
            SyncMode::Normal => {}
        }
        Ok(())
    }

    /// Delete the WAL file. A failed writer stays failed if this fails (#1052).
    pub(crate) fn delete(&mut self, path: &Path) -> Result<()> {
        let exists = wal_exists(path)?;
        // Windows cannot delete an open file.
        self.file = None;
        if exists {
            Self::delete_file(path)?;
        }
        self.failed = false;
        Ok(())
    }

    /// Delete the WAL file at `path`. Called after a successful checkpoint.
    ///
    /// Fsyncs the parent directory after the remove, so a power loss cannot
    /// bring the deleted WAL back (#389).
    ///
    /// Uses a short retry loop to tolerate Windows races where the OS file handle
    /// is not immediately released after the file is closed.
    pub fn delete_file(path: &Path) -> Result<()> {
        #[cfg(test)]
        if FAIL_NEXT_DELETE.take() {
            bail_coded!(ErrorCode::Wal006, path.display(), "test: delete failed");
        }
        // Retry up to ~500 ms on Windows where handle release can lag drop().
        let retries: u32 = if cfg!(windows) { 10 } else { 1 };
        let mut last_err = None;
        for i in 0..retries {
            match std::fs::remove_file(path) {
                Ok(()) => {
                    sync_parent_dir(path)?;
                    return Ok(());
                }
                Err(e) => {
                    last_err = Some(e);
                    if i.saturating_add(1) < retries {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
            }
        }
        Err(err_coded!(
            ErrorCode::Wal006,
            path.display(),
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown error".to_string())
        ))
    }
}

// Test-only: the next append on this thread writes only the first `n` bytes
// of its entry, then fails, as a short write or a full disk would.
#[cfg(test)]
thread_local! {
    static TEAR_NEXT_APPEND: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    static FAIL_NEXT_DELETE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn fail_next_delete() {
    FAIL_NEXT_DELETE.set(true);
}

/// Make the next WAL append on this thread write `n` bytes and fail.
#[cfg(test)]
pub(crate) fn tear_next_append(n: usize) {
    TEAR_NEXT_APPEND.set(Some(n));
}

// ─── WalReader ──────────────────────────────────────────────────────────────

/// Reads and validates WAL entries for crash recovery.
pub struct WalReader {
    file: File,
}

impl WalReader {
    /// Open the WAL at `path` for reading.
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        match check_wal_header_length(&mut file)? {
            WalHeaderState::Present => validate_wal_header(&mut file)?,
            // Too short to contain a header, which can only mean a crash
            // landed before any entry was ever appended (see
            // `WalHeaderState::Absent`). `read_entries` already treats
            // hitting EOF while reading an entry as "no more entries", so
            // leaving the file as-is and letting that seek-past-end happen
            // naturally is correct -- there is nothing here to replay.
            WalHeaderState::Absent => {}
        }
        Ok(WalReader { file })
    }

    /// Read all valid entries from the WAL.
    ///
    /// Reads sequentially from after the header. Stops at the first entry
    /// with an invalid CRC32 (partial write) or at EOF. Earlier entries are
    /// unaffected by a bad entry.
    pub fn read_entries(&mut self) -> Result<Vec<WalEntry>> {
        Ok(scan_entries(&mut self.file)?.0)
    }
}

#[cfg(test)]
thread_local! {
    static FAIL_WAL_READ: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Fail the WAL read or existence check on this thread that comes after the
/// next `n`. `None` cancels it. Returns what was left of the last countdown.
#[cfg(test)]
pub(crate) fn fail_wal_read(n: Option<u64>) -> Option<u64> {
    FAIL_WAL_READ.replace(n)
}

#[cfg(test)]
fn with_fault<T>(result: io::Result<T>) -> io::Result<T> {
    match FAIL_WAL_READ.take() {
        Some(0) => Err(io::Error::other("test: failed WAL read")),
        left => {
            FAIL_WAL_READ.set(left.map(|n| n - 1));
            result
        }
    }
}

/// Whether a WAL exists at `path`. `Path::exists` would also say no when it
/// cannot tell, and an open would then skip committed entries (#1047).
pub(crate) fn wal_exists(path: &Path) -> Result<bool> {
    let found = path.try_exists();
    #[cfg(test)]
    let found = with_fault(found);
    Ok(found?)
}

/// Fill `buf`, or return `false` if the file ends first. Other errors are not
/// a torn tail: stopping the scan there would drop committed entries (#1047).
fn read_full(file: &mut File, buf: &mut [u8]) -> Result<bool> {
    let read = file.read_exact(buf);
    #[cfg(test)]
    let read = with_fault(read);
    match read {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Read every valid entry after the header, stopping at the first truncated
/// or corrupt one or at EOF. Also returns the offset where the valid entries
/// end: the end of the header if there are none.
fn scan_entries(file: &mut File) -> Result<(Vec<WalEntry>, u64)> {
    // Without the length, a corrupt count still ends at EOF, only later.
    let file_len = file.metadata().map_or(u64::MAX, |m| m.len());
    file.seek(SeekFrom::Start(WAL_HEADER_SIZE as u64))?;
    let mut entries = Vec::new();
    let mut valid_end = WAL_HEADER_SIZE as u64;

    loop {
        // Read checksum (4 bytes); EOF here means no more entries
        let mut csum_buf = [0u8; 4];
        if !read_full(file, &mut csum_buf)? {
            break;
        }
        let expected_csum = u32::from_le_bytes(csum_buf);

        // Read tx_count (8 bytes)
        let mut tx_count_buf = [0u8; 8];
        if !read_full(file, &mut tx_count_buf)? {
            break; // truncated
        }
        let tx_count = u64::from_le_bytes(tx_count_buf);

        // Read num_facts (8 bytes)
        let mut num_facts_buf = [0u8; 8];
        if !read_full(file, &mut num_facts_buf)? {
            break; // truncated
        }
        // Every fact takes at least its 4-byte length, so a count the bytes
        // left cannot hold is damage. Entries have no count limit (#686).
        let num_facts = u64::from_le_bytes(num_facts_buf);
        // The entry starts at `valid_end`; its facts after 20 header bytes.
        let left = file_len.saturating_sub(valid_end.saturating_add(20));
        if num_facts > left / 4 {
            break; // treat as corrupt entry
        }
        let num_facts = usize::try_from(num_facts).map_err(|_| err_coded!(ErrorCode::Wal005))?;

        // Maximum fact size to prevent memory exhaustion from large facts
        const MAX_FACT_SIZE: usize = 10 * 1024 * 1024; // 10MB

        // Build payload for CRC32 verification
        let mut payload = Vec::new();
        payload.extend_from_slice(&tx_count_buf);
        payload.extend_from_slice(&num_facts_buf);

        // Read each fact
        let mut facts = Vec::new(); // grow dynamically instead of pre-allocating
        let mut truncated = false;
        for _ in 0..num_facts {
            let mut len_buf = [0u8; 4];
            if !read_full(file, &mut len_buf)? {
                truncated = true;
                break;
            }
            let fact_len = u32::from_le_bytes(len_buf) as usize;
            if fact_len > MAX_FACT_SIZE {
                truncated = true;
                break;
            }
            payload.extend_from_slice(&len_buf);

            let mut fact_bytes = vec![0u8; fact_len];
            if !read_full(file, &mut fact_bytes)? {
                truncated = true;
                break;
            }
            payload.extend_from_slice(&fact_bytes);

            match postcard::from_bytes::<Fact>(&fact_bytes) {
                Ok(f) => facts.push(f),
                Err(_) => {
                    truncated = true;
                    break;
                }
            }
        }

        if truncated {
            break;
        }

        // Verify CRC32 over the full payload
        let actual_csum = crc32fast::hash(&payload);
        if expected_csum != actual_csum {
            break; // corrupted entry — stop here
        }

        entries.push(WalEntry { tx_count, facts });
        valid_end = file.stream_position()?;
    }

    Ok((entries, valid_end))
}

// ─── Unit tests ─────────────────────────────────────────────────────────────

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::graph::types::{VALID_TIME_FOREVER, Value};
    use uuid::Uuid;

    fn make_fact(entity: Uuid, attr: &str, value: Value, tx_count: u64) -> Fact {
        Fact::with_valid_time(
            entity,
            attr.to_string(),
            value,
            1000,
            tx_count,
            0,
            VALID_TIME_FOREVER,
        )
    }

    #[test]
    fn test_wal_empty_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");

        let _writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();

        let mut reader = WalReader::open(&path).unwrap();
        let entries = reader.read_entries().unwrap();
        assert!(entries.is_empty(), "new WAL should have no entries");
    }

    #[test]
    fn test_wal_single_fact_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");

        let alice = Uuid::new_v4();
        let fact = make_fact(alice, ":name", Value::String("Alice".to_string()), 1);

        let mut writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
        writer.append_entry(1, std::slice::from_ref(&fact)).unwrap();

        let mut reader = WalReader::open(&path).unwrap();
        let entries = reader.read_entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].tx_count, 1);
        assert_eq!(entries[0].facts.len(), 1);
        assert_eq!(entries[0].facts[0].entity, fact.entity);
        assert_eq!(entries[0].facts[0].attribute, fact.attribute);
        assert_eq!(entries[0].facts[0].value, fact.value);
    }

    #[test]
    fn test_wal_normal_mode_write_and_replay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");

        let alice = Uuid::new_v4();
        let fact = make_fact(alice, ":name", Value::String("Alice".to_string()), 1);

        // Normal mode skips the per-write flush; the entry must still be
        // durable-within-process (write_all()'d) and correctly replayable.
        let mut writer = WalWriter::open_or_create(&path, SyncMode::Normal).unwrap();
        writer.append_entry(1, std::slice::from_ref(&fact)).unwrap();

        let mut reader = WalReader::open(&path).unwrap();
        let entries = reader.read_entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].tx_count, 1);
        assert_eq!(entries[0].facts.len(), 1);
        assert_eq!(entries[0].facts[0].entity, fact.entity);
    }

    #[test]
    fn test_wal_multi_fact_entry_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");

        let alice = Uuid::new_v4();
        let facts = vec![
            make_fact(alice, ":name", Value::String("Alice".to_string()), 1),
            make_fact(alice, ":age", Value::Integer(30), 1),
        ];

        let mut writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
        writer.append_entry(1, &facts).unwrap();

        let mut reader = WalReader::open(&path).unwrap();
        let entries = reader.read_entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].facts.len(), 2);
        assert_eq!(entries[0].facts[0].entity, facts[0].entity);
        assert_eq!(entries[0].facts[0].attribute, facts[0].attribute);
        assert_eq!(entries[0].facts[0].value, facts[0].value);
        assert_eq!(entries[0].facts[1].entity, facts[1].entity);
        assert_eq!(entries[0].facts[1].attribute, facts[1].attribute);
        assert_eq!(entries[0].facts[1].value, facts[1].value);
    }

    #[test]
    fn test_wal_multiple_entries_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");

        let alice = Uuid::new_v4();
        let bob = Uuid::new_v4();

        let mut writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
        writer
            .append_entry(
                1,
                &[make_fact(
                    alice,
                    ":name",
                    Value::String("Alice".to_string()),
                    1,
                )],
            )
            .unwrap();
        writer
            .append_entry(
                2,
                &[make_fact(bob, ":name", Value::String("Bob".to_string()), 2)],
            )
            .unwrap();

        let mut reader = WalReader::open(&path).unwrap();
        let entries = reader.read_entries().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].tx_count, 1);
        assert_eq!(entries[1].tx_count, 2);
    }

    #[test]
    fn test_wal_reopen_and_append() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");

        let alice = Uuid::new_v4();
        let bob = Uuid::new_v4();

        // First open: create WAL and write entry with tx_count=1
        let mut writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
        writer
            .append_entry(
                1,
                &[make_fact(
                    alice,
                    ":name",
                    Value::String("Alice".to_string()),
                    1,
                )],
            )
            .unwrap();
        drop(writer);

        // Second open: exercises the fallback branch (file already exists)
        let mut writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
        writer
            .append_entry(
                2,
                &[make_fact(bob, ":name", Value::String("Bob".to_string()), 2)],
            )
            .unwrap();
        drop(writer);

        // Read back and verify both entries are present with correct tx_count values
        let mut reader = WalReader::open(&path).unwrap();
        let entries = reader.read_entries().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].tx_count, 1);
        assert_eq!(entries[1].tx_count, 2);
    }

    #[test]
    fn test_wal_bad_magic_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.wal");

        // Write garbage header
        std::fs::write(&path, b"XXXX\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00").unwrap();

        let result = WalReader::open(&path);
        assert!(result.is_err(), "bad magic should be rejected");
    }

    /// #308-class fix: a crash between `create_new` and the header write
    /// finishing in `open_or_create` leaves a WAL file shorter than
    /// `WAL_HEADER_SIZE`. No entry could ever have been appended at that
    /// point (that requires a fully-open `WalWriter`), so this must be
    /// treated as an empty WAL rather than a hard read error.
    #[test]
    fn test_wal_reader_tolerates_header_shorter_than_wal_header_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("short.wal");

        // Simulates a kill mid-write_wal_header: only the magic made it out.
        std::fs::write(&path, b"MWAL").unwrap();

        let mut reader = WalReader::open(&path).unwrap();
        let entries = reader.read_entries().unwrap();
        assert!(
            entries.is_empty(),
            "a too-short WAL header must read back as empty, not error"
        );
    }

    /// As above, but for the writer side: re-opening a WAL left too short
    /// by a prior crash must re-initialize it with a fresh header instead
    /// of failing `open_or_create`, and the WAL must be fully usable
    /// afterward.
    #[test]
    fn test_wal_writer_reinitializes_header_shorter_than_wal_header_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("short.wal");

        std::fs::write(&path, b"MW").unwrap();

        let mut writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
        let alice = Uuid::new_v4();
        let fact = make_fact(alice, ":name", Value::String("Alice".to_string()), 1);
        writer.append_entry(1, std::slice::from_ref(&fact)).unwrap();
        drop(writer);

        let mut reader = WalReader::open(&path).unwrap();
        let entries = reader.read_entries().unwrap();
        assert_eq!(entries.len(), 1, "re-initialized WAL must accept entries");
    }

    /// A completely empty (0-byte) WAL file -- the earliest possible point
    /// in the crash window, right after `create_new` -- must be tolerated
    /// the same way.
    #[test]
    fn test_wal_reader_tolerates_zero_byte_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.wal");
        std::fs::write(&path, []).unwrap();

        let mut reader = WalReader::open(&path).unwrap();
        let entries = reader.read_entries().unwrap();
        assert!(entries.is_empty(), "a 0-byte WAL must read back as empty");
    }

    #[test]
    fn test_wal_truncated_entry_stops_replay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");

        let alice = Uuid::new_v4();
        let fact = make_fact(alice, ":name", Value::String("Alice".to_string()), 1);

        // Write a valid entry
        let mut writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
        writer.append_entry(1, &[fact]).unwrap();
        drop(writer);

        // Append garbage bytes after the valid entry to simulate a partial second write
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&[0xFF, 0xFF, 0xFF, 0xFF, 0x01]).unwrap(); // bad checksum prefix
        drop(file);

        let mut reader = WalReader::open(&path).unwrap();
        let entries = reader.read_entries().unwrap();
        // Only the valid first entry should be returned
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].tx_count, 1);
    }

    // ── #513: torn tail and failed appends ─────────────────────────────────

    /// The bytes of a WAL holding entries `1..=n`.
    fn wal_with_entries(path: &Path, n: u64) -> Vec<u8> {
        let mut writer = WalWriter::open_or_create(path, SyncMode::Full).unwrap();
        for tx in 1..=n {
            let fact = make_fact(Uuid::new_v4(), ":name", Value::Integer(tx as i64), tx);
            writer.append_entry(tx, &[fact]).unwrap();
        }
        drop(writer);
        std::fs::read(path).unwrap()
    }

    fn tx_counts(path: &Path) -> Vec<u64> {
        let mut reader = WalReader::open(path).unwrap();
        let entries = reader.read_entries().unwrap();
        entries.iter().map(|e| e.tx_count).collect()
    }

    #[test]
    fn test_wal_writer_cuts_off_torn_tail_before_appending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");
        let two = wal_with_entries(&path, 2);
        let one_len = {
            let p = dir.path().join("one.wal");
            wal_with_entries(&p, 1).len()
        };
        let second = two.len() - one_len;
        for cut in [1, 4, 12, 20, second - 1] {
            std::fs::write(&path, &two[..one_len + cut]).unwrap();
            let mut writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
            assert_eq!(
                std::fs::metadata(&path).unwrap().len(),
                one_len as u64,
                "the partial entry is cut off on open"
            );
            let fact = make_fact(Uuid::new_v4(), ":name", Value::Integer(7), 7);
            writer.append_entry(7, &[fact]).unwrap();
            drop(writer);
            assert_eq!(tx_counts(&path), [1, 7], "the new entry is reachable");
        }
    }

    #[test]
    fn test_wal_writer_cuts_off_entry_with_bad_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");
        let mut bytes = wal_with_entries(&path, 3);
        let one_len = {
            let p = dir.path().join("one.wal");
            wal_with_entries(&p, 1).len()
        };
        // Damage entry 2; entry 3 after it is unreachable and goes too.
        bytes[one_len] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();
        let writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
        drop(writer);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), one_len as u64);
        assert_eq!(tx_counts(&path), [1]);
    }

    #[test]
    fn test_wal_writer_keeps_an_intact_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");
        let bytes = wal_with_entries(&path, 3);
        let writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
        drop(writer);
        assert!(std::fs::read(&path).unwrap() == bytes, "nothing to cut");
    }

    #[test]
    fn test_wal_failed_append_refuses_later_appends_with_wal_007() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");
        let mut writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
        let fact = |tx: u64| make_fact(Uuid::new_v4(), ":name", Value::Integer(1), tx);
        writer.append_entry(1, &[fact(1)]).unwrap();

        tear_next_append(10);
        writer
            .append_entry(2, &[fact(2)])
            .expect_err("the torn append fails");
        let err: crate::error::MinigrafError = writer
            .append_entry(3, &[fact(3)])
            .expect_err("later appends are refused")
            .into();
        assert_eq!(err.code(), "WAL-007");
        drop(writer);
        assert_eq!(tx_counts(&path), [1], "nothing after the torn entry");

        // A new writer cuts off the partial entry and appends normally.
        let mut writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
        writer.append_entry(4, &[fact(4)]).unwrap();
        drop(writer);
        assert_eq!(tx_counts(&path), [1, 4]);
    }

    #[test]
    fn test_wal_rejected_entry_does_not_poison_the_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");
        let mut writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
        let huge = make_fact(
            Uuid::new_v4(),
            ":name",
            Value::String("x".repeat(MAX_FACT_BYTES + 1)),
            1,
        );
        writer
            .append_entry(1, &[huge])
            .expect_err("WAL-003, before anything is written");
        let fact = make_fact(Uuid::new_v4(), ":name", Value::Integer(1), 2);
        writer.append_entry(2, &[fact]).unwrap();
        drop(writer);
        assert_eq!(tx_counts(&path), [2]);
    }

    #[test]
    fn test_wal_delete_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");
        WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
        assert!(path.exists());
        WalWriter::delete_file(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn test_wal_fact_size_limit() {
        use crate::graph::types::{Fact, Value};
        use uuid::Uuid;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");

        let mut writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();

        let entity = Uuid::new_v4();
        let fact = Fact::new(
            entity,
            ":test".to_string(),
            Value::String("x".to_string()),
            1,
        );

        // Write an entry with one fact
        writer.append_entry(1, &[fact]).unwrap();
        writer.file.as_ref().unwrap().sync_all().unwrap();

        // Overwrite the first fact's length, after the entry's checksum,
        // tx_count and num_facts, with one just over MAX_FACT_SIZE.
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(std::io::SeekFrom::Start(WAL_HEADER_SIZE as u64 + 20))
            .unwrap();
        let huge_len: u32 = (10 * 1024 * 1024 + 1) as u32;
        file.write_all(&huge_len.to_le_bytes()).unwrap();

        drop(file);

        // Replay stops at the entry instead of allocating 10 MB.
        let mut reader = WalReader::open(&path).unwrap();
        assert!(reader.read_entries().unwrap().is_empty());
    }

    /// A `num_facts` too large for the bytes after it (each fact has at least
    /// its 4-byte length) is damage: replay ends at that entry.
    #[test]
    fn test_wal_entry_with_more_facts_than_bytes_left_ends_replay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");
        let bytes = wal_with_entries(&path, 2);
        let one_len = {
            let p = dir.path().join("one.wal");
            wal_with_entries(&p, 1).len()
        };
        // Entry 2's num_facts, after its checksum and tx_count.
        let count_at = one_len as u64 + 12;
        let left = bytes.len() as u64 - (count_at + 8);
        for num_facts in [left / 4 + 1, u64::MAX] {
            let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.seek(std::io::SeekFrom::Start(count_at)).unwrap();
            file.write_all(&num_facts.to_le_bytes()).unwrap();
            drop(file);
            assert_eq!(tx_counts(&path), [1]);
        }

        // Reopening the writer cuts the WAL off at that entry.
        drop(WalWriter::open_or_create(&path, SyncMode::Full).unwrap());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), one_len as u64);
        assert_eq!(tx_counts(&path), [1]);
    }

    /// A count the bytes after it could hold, whose facts are cut short, ends
    /// replay at that entry: at a fact's length or inside its bytes.
    #[test]
    fn test_wal_entry_with_facts_cut_short_ends_replay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");
        let one_len = {
            let p = dir.path().join("one.wal");
            wal_with_entries(&p, 1).len() as u64
        };

        // Entry 2 claims a second fact; the file ends where its length would be.
        let bytes = wal_with_entries(&path, 2);
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(std::io::SeekFrom::Start(one_len + 12)).unwrap();
        file.write_all(&2u64.to_le_bytes()).unwrap();
        drop(file);
        assert_eq!(tx_counts(&path), [1]);

        // Entry 2's only fact loses its last bytes.
        std::fs::write(&path, &bytes[..bytes.len() - 3]).unwrap();
        assert_eq!(tx_counts(&path), [1]);
    }

    /// An entry of more than 1,000,000 facts replays, and so do the entries
    /// after it; the writer's tail cut at open keeps them (#686).
    #[test]
    fn test_wal_entry_of_more_than_a_million_facts_replays() {
        const N: usize = 1_000_001;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");
        let mut writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
        let fact = make_fact(Uuid::new_v4(), ":n", Value::Integer(1), 1);
        writer.append_entry(1, &vec![fact; N]).unwrap();
        let fact = make_fact(Uuid::new_v4(), ":n", Value::Integer(2), 2);
        writer.append_entry(2, &[fact]).unwrap();
        drop(writer);
        let len = std::fs::metadata(&path).unwrap().len();

        // Reopening cuts off nothing, and an append lands after both.
        let mut writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), len);
        let fact = make_fact(Uuid::new_v4(), ":n", Value::Integer(3), 3);
        writer.append_entry(3, &[fact]).unwrap();
        drop(writer);

        let entries = WalReader::open(&path).unwrap().read_entries().unwrap();
        let counts: Vec<u64> = entries.iter().map(|e| e.tx_count).collect();
        assert_eq!(counts, [1, 2, 3]);
        assert_eq!(entries[0].facts.len(), N);
    }

    #[test]
    fn test_wal_writer_open_fails_in_a_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing").join("test.wal");
        assert!(WalWriter::open_or_create(&path, SyncMode::Full).is_err());
    }

    // ── #360: WAL-0xx error code regression tests ──────────────────────────
    //
    // These assert the exact code carried by `MinigrafError::from(err)` for
    // each migrated call site, complementing `tests/error_codes_wal_test.rs`
    // (which exercises the same WAL-001/002/003 paths through the public
    // `Minigraf` API). WAL-004 and WAL-005 are documented as "practically
    // unreachable" (WAL-004 needs a ~4 GB single fact; WAL-005 can never
    // fail on a 64-bit target, where `usize` and `u64` are the same width)
    // and have no dedicated trigger test here for that reason — they are
    // still covered by `error::tests::registry_is_a_subset_of_error_reference_doc`
    // and `error::tests::every_error_code_variant_has_a_registry_entry`.

    #[test]
    fn test_wal_bad_magic_error_code_is_wal_001() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.wal");
        std::fs::write(&path, b"XXXX\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00").unwrap();

        let result = WalReader::open(&path);
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("bad magic should be rejected"),
        };
        let minigraf_err: crate::error::MinigrafError = err.into();
        assert_eq!(minigraf_err.code(), "WAL-001");
    }

    #[test]
    fn test_wal_bad_version_error_code_is_wal_002() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("badversion.wal");

        let mut header = [0u8; WAL_HEADER_SIZE];
        header[0..4].copy_from_slice(&WAL_MAGIC);
        header[4..8].copy_from_slice(&99u32.to_le_bytes());
        std::fs::write(&path, header).unwrap();

        let result = WalReader::open(&path);
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("bad version should be rejected"),
        };
        let minigraf_err: crate::error::MinigrafError = err.into();
        assert_eq!(minigraf_err.code(), "WAL-002");
    }

    #[test]
    fn test_wal_fact_size_limit_error_code_is_wal_003() {
        use crate::graph::types::{Fact, Value};
        use uuid::Uuid;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oversized.wal");
        let mut writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();

        let entity = Uuid::new_v4();
        let huge_string = "a".repeat(MAX_FACT_BYTES + 1000);
        let fact = Fact::new(entity, ":test".to_string(), Value::String(huge_string), 1);

        let result = writer.append_entry(1, &[fact]);
        let err = result.expect_err("oversized fact should be rejected");
        let minigraf_err: crate::error::MinigrafError = err.into();
        assert_eq!(minigraf_err.code(), "WAL-003");
    }

    #[test]
    fn test_wal_delete_directory_error_code_is_wal_006() {
        let dir = tempfile::tempdir().unwrap();
        // A directory at the WAL path, rather than a file, makes
        // `std::fs::remove_file` fail regardless of permissions -- portable
        // across platforms without needing a permission-denial trick.
        let path = dir.path().join("not-a-file.wal");
        std::fs::create_dir(&path).unwrap();

        let result = WalWriter::delete_file(&path);
        let err = result.expect_err("deleting a directory should fail");
        let minigraf_err: crate::error::MinigrafError = err.into();
        assert_eq!(minigraf_err.code(), "WAL-006");

        std::fs::remove_dir(&path).unwrap();
    }

    // ── #389: parent-directory fsync ────────────────────────────────────────

    #[test]
    fn test_wal_create_syncs_parent_dir_after_create() {
        use crate::storage::dir_sync::take_sync_log;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");
        take_sync_log();

        let _writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();

        let log = take_sync_log();
        assert_eq!(
            log.len(),
            1,
            "creating the WAL must sync its directory once"
        );
        assert_eq!(
            log[0].dir,
            dir.path(),
            "must sync the WAL's parent directory"
        );
        assert!(
            log[0].child_existed,
            "directory sync must follow the create"
        );
    }

    #[test]
    fn test_wal_retries_failed_parent_dir_sync_until_success() {
        use crate::storage::dir_sync::{fail_next_dir_sync, take_sync_log};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");
        take_sync_log();

        for _ in 0..2 {
            fail_next_dir_sync();
            let result = WalWriter::open_or_create(&path, SyncMode::Full);
            assert_eq!(take_sync_log().len(), 1);
            assert!(result.is_err());
            assert_eq!(
                std::fs::metadata(&path).unwrap().len(),
                WAL_HEADER_SIZE as u64
            );
            WalReader::open(&path).unwrap();
        }

        let _writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();
        let log = take_sync_log();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].child, path);
    }

    #[test]
    fn test_wal_reopen_syncs_parent_dir_only_without_complete_entries() {
        use crate::storage::dir_sync::take_sync_log;
        for (entries, syncs) in [(0, 1), (1, 0)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("test.wal");
            let mut bytes = wal_with_entries(&path, entries);
            let valid_len = bytes.len() as u64;
            bytes.push(0);
            std::fs::write(&path, bytes).unwrap();
            take_sync_log();

            for _ in 0..2 {
                drop(WalWriter::open_or_create(&path, SyncMode::Full).unwrap());
                assert_eq!(std::fs::metadata(&path).unwrap().len(), valid_len);
                assert_eq!(take_sync_log().len(), syncs);
            }
        }
    }

    #[test]
    fn test_wal_reinit_headerless_syncs_parent_dir() {
        use crate::storage::dir_sync::take_sync_log;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");
        // A crash between `create_new` and the header write leaves a short
        // file whose directory entry may never have been synced either.
        std::fs::write(&path, b"MW").unwrap();
        take_sync_log();

        let _writer = WalWriter::open_or_create(&path, SyncMode::Full).unwrap();

        let log = take_sync_log();
        assert_eq!(
            log.len(),
            1,
            "re-initializing the WAL must sync its directory"
        );
        assert!(
            log[0].child_existed,
            "directory sync must follow the header write"
        );
    }

    #[test]
    fn test_wal_delete_syncs_parent_dir_after_remove() {
        use crate::storage::dir_sync::take_sync_log;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wal");
        drop(WalWriter::open_or_create(&path, SyncMode::Full).unwrap());
        take_sync_log();

        WalWriter::delete_file(&path).unwrap();

        let log = take_sync_log();
        assert_eq!(
            log.len(),
            1,
            "deleting the WAL must sync its directory once"
        );
        assert_eq!(
            log[0].dir,
            dir.path(),
            "must sync the WAL's parent directory"
        );
        assert!(
            !log[0].child_existed,
            "directory sync must follow the remove"
        );
    }

    #[test]
    fn test_wal_failed_delete_does_not_sync_parent_dir() {
        use crate::storage::dir_sync::take_sync_log;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("not-a-file.wal");
        std::fs::create_dir(&path).unwrap();
        take_sync_log();

        assert!(WalWriter::delete_file(&path).is_err(), "delete must fail");
        assert!(
            take_sync_log().is_empty(),
            "nothing was removed, nothing to sync"
        );

        std::fs::remove_dir(&path).unwrap();
    }
}
