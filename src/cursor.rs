//! Incremental delivery of query results (#432).
//!
//! [`crate::Minigraf::query`] and [`crate::PreparedQuery::query`] return a
//! [`Cursor`], which hands the answer back in [`Batch`]es of rows. The answer
//! is fixed when the cursor opens: writes that commit while it is open do not
//! change it.
//!
//! Queries the streaming engine runs (#473) produce rows as they are pulled,
//! one internal batch at a time: closing or dropping the cursor stops the
//! work. Other queries compute the whole answer when the cursor opens, so
//! `max_derived_facts` applies exactly as it does to
//! [`crate::Minigraf::execute`]. Either way a cursor is owned (it borrows
//! nothing from the database handle), and [`Cursor::next_batch`] can fail.

use crate::error::{ErrorCode, MinigrafError, err_coded};
use crate::graph::storage::Snapshot;
use crate::graph::types::Value;
use crate::query::datalog::executor::{Answer, QueryResult};
use crate::query::engine::Stream;

/// A forward-only cursor over the rows of one query.
///
/// Pull rows with [`Cursor::next_batch`] or iterate over them; each item is one
/// row aligned with [`Cursor::vars`]. Stop early with [`Cursor::close`] or by
/// dropping the cursor.
///
/// ```
/// # use minigraf::Minigraf;
/// let db = Minigraf::in_memory().unwrap();
/// db.execute(r#"(transact [[:alice :person/name "Alice"] [:bob :person/name "Bob"]])"#)
///     .unwrap();
///
/// let mut cursor = db
///     .query("(query [:find ?name :where [?e :person/name ?name]])")
///     .unwrap();
/// assert_eq!(cursor.vars(), ["?name".to_string()].as_slice());
/// while let Some(batch) = cursor.next_batch(1000).unwrap() {
///     for row in batch.rows() {
///         println!("{:?}", row[0]);
///     }
/// }
/// ```
#[derive(Debug)]
pub struct Cursor {
    vars: Vec<String>,
    /// Rows ready to return: the whole answer, or the rest of the last batch
    /// pulled from `stream`.
    rows: std::vec::IntoIter<Vec<Value>>,
    /// The engine's operators, while they have rows to give (#544).
    stream: Option<Box<Stream>>,
    /// An error met after some rows of a batch were gathered; returned by the
    /// next call.
    failed: Option<anyhow::Error>,
    /// The state the answer is read from. It pins the committed generation,
    /// so no checkpoint reuses its pages while the cursor is open (#543).
    snapshot: Snapshot,
}

impl Cursor {
    /// A cursor over `answer`, read from `snapshot`. A result other than rows
    /// is a write, which the callers reject before executing.
    pub(crate) fn open(answer: Answer, snapshot: Snapshot) -> anyhow::Result<Self> {
        let (vars, rows, stream) = match answer {
            Answer::Result(QueryResult::QueryResults { vars, results }) => (vars, results, None),
            Answer::Result(_) => return Err(err_coded!(ErrorCode::Api002)),
            Answer::Stream(stream) => (stream.vars().to_vec(), Vec::new(), Some(stream)),
        };
        Ok(Cursor {
            vars,
            rows: rows.into_iter(),
            stream,
            failed: None,
            snapshot,
        })
    }

    /// Pull the next batch of rows from the stream into `rows`. False once
    /// the stream has no more.
    fn refill(&mut self) -> anyhow::Result<bool> {
        let Some(stream) = &mut self.stream else {
            return Ok(false);
        };
        match stream.next_rows() {
            Ok(Some(rows)) => {
                self.rows = rows.into_iter();
                Ok(true)
            }
            Ok(None) => {
                self.stream = None;
                Ok(false)
            }
            Err(e) => {
                self.stream = None;
                Err(e)
            }
        }
    }

    /// The engine stream, while it has rows to give.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn stream_mut(&mut self) -> Option<&mut Stream> {
        self.stream.as_deref_mut()
    }

    /// The most bytes this query's holders counted at once (#863): in total
    /// (`None`) or for one tracked op (`Some("Window")`, `"Aggregate"`,
    /// `"IdSpace"`). `None` once the stream has ended or for an answer
    /// computed at open. Only for tests; built with `test-hooks` only.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn __memory_peak(&self, op: Option<&str>) -> Option<usize> {
        self.stream.as_ref().map(|s| s.memory_peak(op))
    }

    /// The engine's operator counters (spec §6.3); empty once the stream is
    /// done or for an answer computed at open.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn counters(&self) -> Vec<crate::query::engine::Counters> {
        self.stream
            .as_ref()
            .map(|s| s.counters())
            .unwrap_or_default()
    }

    /// The variable names of the `:find` clause, in order. Every row has one
    /// value per variable.
    pub fn vars(&self) -> &[String] {
        &self.vars
    }

    /// The newest `tx_count` that recorded an assertion or retraction in the
    /// history selected when this cursor opened, or zero for an empty history.
    /// This covers the whole history before filters such as `:as-of` and
    /// `:valid-at`. Empty or failed writes can leave gaps. Checkpoints and
    /// index rebuilds do not advance the version.
    ///
    /// Within one open database (including its clones and prepared queries),
    /// until the counter is exhausted, the version is at least a commit's
    /// `tx_count` exactly when the history includes that commit's facts.
    /// Reopening the same history preserves the number, but restores, imports
    /// or lost writes can reuse numbers across opens. Compare only within one
    /// open database.
    ///
    /// Rules, registered functions and the current time are outside the
    /// version, so equal versions can give different answers. Reads inside a
    /// write transaction can see staged facts and have no public version.
    ///
    /// A commit can be visible before its call returns, even if it later
    /// returns an error. The version does not verify durability or guarantee
    /// that later batches will succeed.
    ///
    /// # Errors
    ///
    /// Looking up the newest recorded transaction can fail while reading the
    /// database file. This leaves the cursor's position unchanged.
    ///
    /// ```
    /// # use minigraf::{Minigraf, MinigrafError};
    /// # fn main() -> Result<(), MinigrafError> {
    /// let db = Minigraf::in_memory()?;
    /// db.execute("(transact [[:alice :age 30]])")?;
    /// let query = "(query [:find ?age :as-of 1 :where [?e :age ?age]])";
    /// let first = db.query(query)?;
    /// db.execute("(transact [[:bob :age 42]])")?;
    /// assert_eq!(first.snapshot_version()?, 1);
    /// assert_eq!(db.query(query)?.snapshot_version()?, 2);
    /// # Ok(())
    /// # }
    /// ```
    pub fn snapshot_version(&self) -> Result<u64, MinigrafError> {
        self.snapshot.version().map_err(MinigrafError::from)
    }

    /// The next batch of at most `max_rows` rows, or `None` once every row has
    /// been returned. A batch is never empty; `max_rows == 0` is treated as 1.
    ///
    /// # Errors
    ///
    /// Returns an error if reading the database fails while rows are
    /// produced (an I/O error, or a page that fails its checks). Rows
    /// gathered before the failure are returned first, and the error by the
    /// next call; after it the cursor returns `None`.
    pub fn next_batch(&mut self, max_rows: usize) -> Result<Option<Batch>, MinigrafError> {
        if let Some(e) = self.failed.take() {
            return Err(e.into());
        }
        let max = max_rows.max(1);
        let mut rows: Vec<Vec<Value>> = Vec::new();
        loop {
            rows.extend(self.rows.by_ref().take(max - rows.len()));
            if rows.len() == max {
                break;
            }
            match self.refill() {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) if rows.is_empty() => return Err(e.into()),
                Err(e) => {
                    self.failed = Some(e);
                    break;
                }
            }
        }
        if rows.is_empty() {
            Ok(None)
        } else {
            Ok(Some(Batch { rows }))
        }
    }

    /// Stop reading: no further rows are read. Equivalent to dropping the
    /// cursor.
    pub fn close(mut self) {
        if let Some(stream) = &mut self.stream {
            stream.close();
        }
    }
}

impl Iterator for Cursor {
    type Item = Result<Vec<Value>, MinigrafError>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(e) = self.failed.take() {
            return Some(Err(e.into()));
        }
        loop {
            if let Some(row) = self.rows.next() {
                return Some(Ok(row));
            }
            match self.refill() {
                Ok(true) => {}
                Ok(false) => return None,
                Err(e) => return Some(Err(e.into())),
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, None)
    }
}

/// One batch of rows from a [`Cursor`]. Each row is aligned with
/// [`Cursor::vars`].
#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    rows: Vec<Vec<Value>>,
}

impl Batch {
    /// The number of rows in this batch.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether this batch has no rows. Batches returned by
    /// [`Cursor::next_batch`] are never empty.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The rows of this batch.
    pub fn rows(&self) -> &[Vec<Value>] {
        &self.rows
    }

    /// Take the rows of this batch.
    pub fn into_rows(self) -> Vec<Vec<Value>> {
        self.rows
    }
}

impl IntoIterator for Batch {
    type Item = Vec<Value>;
    type IntoIter = std::vec::IntoIter<Vec<Value>>;

    fn into_iter(self) -> Self::IntoIter {
        self.rows.into_iter()
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::query::engine::{BATCH_ROWS, Counters};
    use crate::storage::fault::{self, Fault, Site};
    use crate::{Minigraf, OpenOptions};

    const NUMBERS: &str = "(query [:find ?v :where [?e :n ?v]])";

    fn check_version_fault(gap: bool, at: u64) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fault.graph");
        let db = Minigraf::open(&path).unwrap();
        db.execute("(transact [[:a :n 1] [:b :n 2]])").unwrap();
        if gap {
            db.execute("(transact [])").unwrap();
        }
        db.checkpoint().unwrap();
        drop(db);

        let db = OpenOptions::new()
            .page_cache_size(0)
            .path(path)
            .open()
            .unwrap();
        assert_eq!(db.current_tx_count(), if gap { 2 } else { 1 });
        let cursor = db.query(NUMBERS).unwrap();
        fault::arm(Fault::ReadEio, at);
        let result = cursor.snapshot_version();
        let reads = fault::count();
        assert_eq!(fault::disarm(), Some(Site::PageRead));
        assert_eq!(reads, at + 1);
        let error = result.unwrap_err();
        assert_eq!(error.code(), "INT-000");
        assert!(error.to_string().contains("fault injection: EIO"));
        assert_eq!(cursor.snapshot_version().unwrap(), 1);
        let mut rows = cursor.collect::<Result<Vec<_>, _>>().unwrap();
        rows.sort();
        assert_eq!(rows, [vec![Value::Integer(1)], vec![Value::Integer(2)]]);
    }

    #[test]
    fn snapshot_version_propagates_read_error() {
        check_version_fault(false, 0);
    }

    #[test]
    fn snapshot_version_propagates_read_error_with_gap() {
        check_version_fault(true, 0);
        check_version_fault(true, 1);
    }

    #[test]
    fn snapshot_version_ignores_v7_header_gap() {
        use crate::storage::LegacyHeaderV7;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.graph");
        let mut bytes = std::fs::read("tests/golden/v7_2_0_12_basic.graph").unwrap();
        let mut header = LegacyHeaderV7::detect(&bytes).unwrap().unwrap();
        header.last_checkpointed_tx_count = 9;
        header.header_checksum = header.checksum();
        let encoded = header.to_bytes();
        bytes[..encoded.len()].copy_from_slice(&encoded);
        std::fs::write(&path, bytes).unwrap();

        for read_only in [true, false] {
            let db = OpenOptions::new()
                .read_only(read_only)
                .path(&path)
                .open()
                .unwrap();
            assert_eq!(db.current_tx_count(), 9);
            let cursor = db
                .query("(query [:find ?v :where [:alice :age ?v]])")
                .unwrap();
            assert_eq!(cursor.snapshot_version().unwrap(), 3);
            assert_eq!(
                cursor.collect::<Result<Vec<_>, _>>().unwrap(),
                [vec![Value::Integer(31)]]
            );
        }
    }

    fn numbered(n: u64, gap: u64) -> (tempfile::TempDir, Minigraf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transactions.graph");
        let mut writer = crate::LogWriter::create(&path, OpenOptions::new()).unwrap();
        for tx_count in 1..=n {
            writer
                .append(&crate::FactRecord {
                    entity: uuid::Uuid::nil(),
                    attribute: ":n".into(),
                    value: Value::Integer(1),
                    tx_count,
                    tx_id: tx_count,
                    valid_from: 0,
                    valid_to: i64::MAX,
                    asserted: true,
                })
                .unwrap();
        }
        writer.advance_tx_count(n + gap).unwrap();
        writer.finish().unwrap();
        let db = OpenOptions::new()
            .page_cache_size(0)
            .path(path)
            .open()
            .unwrap();
        (dir, db)
    }

    #[test]
    fn snapshot_version_bounds_page_reads() {
        fn reads(n: u64, gap: u64) -> u64 {
            let (_dir, db) = numbered(n, gap);
            let cursor = db.query(NUMBERS).unwrap();
            fault::arm(Fault::ReadEio, u64::MAX);
            let version = cursor.snapshot_version();
            let count = fault::count();
            assert_eq!(fault::disarm(), None);
            assert_eq!(version.unwrap(), n);

            let next = db.query(NUMBERS).unwrap();
            fault::arm(Fault::ReadEio, 0);
            let again = next.snapshot_version();
            assert_eq!(fault::disarm(), None, "a repeated lookup reads no pages");
            assert_eq!(again.unwrap(), n);
            count
        }

        for n in [1024, 65_536] {
            let depth = reads(n, 0).max(1);
            // 1,025 makes the last step scan about 1,000 recorded numbers.
            for gap in [1u64, 1000, 1025] {
                let steps = u64::from(gap.ilog2()) + 2;
                let count = reads(n, gap);
                eprintln!("{n} transactions, gap {gap}: {count} page reads, depth {depth}");
                assert!(count <= 4 * depth * steps, "{n}, gap {gap}: {count}");
            }
        }
    }

    #[test]
    fn snapshot_version_shares_nothing_from_a_failed_lookup() {
        let (_dir, db) = numbered(1024, 1025);
        let mut failed = 0;
        loop {
            let cursor = db.query(NUMBERS).unwrap();
            fault::arm(Fault::ReadEio, failed);
            let version = cursor.snapshot_version();
            if fault::disarm().is_none() {
                assert_eq!(version.unwrap(), 1024);
                break;
            }
            assert!(version.is_err(), "read {failed} failed");
            failed += 1;
        }
        eprintln!("{failed} failing reads");
        assert!(failed > 12, "reaches the scan after the last step");
    }

    const AGES: &str = "(query [:find ?e ?a :where [?e :person/age ?a]])";
    const N: usize = 5000;

    fn people(db: &Minigraf) {
        let facts: String = (0..N).map(|i| format!("[:p{i} :person/age {i}]")).collect();
        db.execute(&format!("(transact [{facts}])")).unwrap();
    }

    fn scan(counters: &[Counters]) -> Counters {
        *counters.last().expect("a scan")
    }

    /// Every row of `cursor`, `n` at a time.
    fn drain(cursor: &mut Cursor, n: usize) -> Vec<Vec<Value>> {
        let mut rows = Vec::new();
        while let Some(batch) = cursor.next_batch(n).unwrap() {
            rows.extend(batch.into_rows());
        }
        rows
    }

    fn sorted(mut rows: Vec<Vec<Value>>) -> Vec<Vec<u8>> {
        let mut out: Vec<Vec<u8>> = rows
            .drain(..)
            .map(|r| {
                r.iter()
                    .flat_map(crate::storage::index::encode_value)
                    .collect()
            })
            .collect();
        out.sort();
        out
    }

    /// One pull reads one internal batch; closing reads nothing more.
    fn first_batch_then_close(db: &Minigraf) {
        let mut cursor = db.query(AGES).unwrap();
        assert_eq!(cursor.next_batch(7).unwrap().expect("a batch").len(), 7);
        let counters = cursor.counters();
        let first = scan(&counters);
        assert!(first.rows_in > 0, "the scan read keys");
        assert!(
            first.rows_in <= 2 * BATCH_ROWS as u64,
            "one pull reads one internal batch, not the attribute"
        );
        assert_eq!(first.batches, 1);
        assert_eq!(counters[0].op, "Project");
        assert_eq!(counters[0].rows_out, first.rows_out);

        // The rest of that batch comes from the cursor's buffer.
        let rest = first.rows_out as usize - 7;
        assert_eq!(
            cursor.next_batch(rest).unwrap().expect("a batch").len(),
            rest
        );
        assert_eq!(cursor.counters(), counters, "no pull for buffered rows");

        let mut stream = cursor.stream.take().expect("an engine stream");
        stream.close();
        assert!(stream.next_rows().unwrap().is_none(), "closed");
        assert_eq!(stream.counters(), counters, "no rows read after close");
    }

    #[test]
    fn in_memory_cursor_reads_one_batch_at_a_time() {
        let db = Minigraf::in_memory().unwrap();
        people(&db);
        first_batch_then_close(&db);
    }

    #[test]
    fn file_cursor_reads_one_batch_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let db = Minigraf::open(dir.path().join("lazy.graph")).unwrap();
        people(&db);
        db.checkpoint().unwrap();
        first_batch_then_close(&db);
    }

    #[test]
    fn filters_count_their_rows() {
        let db = Minigraf::in_memory().unwrap();
        people(&db);
        let mut cursor = db
            .query("(query [:find ?a :where [?e :person/age ?a] [(< ?a 10)]])")
            .unwrap();
        assert_eq!(drain(&mut cursor, 3).len(), 10);
        let mut cursor = db
            .query("(query [:find ?a :where [?e :person/age ?a] [(< ?a 10)]])")
            .unwrap();
        cursor.next_batch(1).unwrap().expect("a batch");
        let counters = cursor.counters();
        let ops: Vec<&str> = counters.iter().map(|c| c.op).collect();
        assert_eq!(ops, ["Project", "Filter", "Scan"]);
        assert_eq!(counters[1].rows_in, counters[2].rows_out);
        assert_eq!(counters[1].rows_out, counters[0].rows_in);
    }

    /// `:limit` closes the operators below it once it has its rows: the
    /// scan reads one internal batch for 10 rows, and nothing for none
    /// (#306 spec §4.1).
    fn limit_stops_the_scan(db: &Minigraf) {
        let q = |n: usize| format!("(query [:find ?e ?a :where [?e :person/age ?a] :limit {n}])");
        let mut cursor = db.query(&q(10)).unwrap();
        assert_eq!(cursor.next_batch(10).unwrap().expect("rows").len(), 10);
        // Read before the stream ends: an ended cursor drops its counters.
        let counters = cursor.counters();
        let ops: Vec<&str> = counters.iter().map(|c| c.op).collect();
        assert_eq!(ops, ["Project", "Limit", "Scan"]);
        assert_eq!(counters[1].rows_out, 10);
        let read = scan(&counters).rows_in;
        assert!(read > 0, "the scan read keys");
        assert!(
            read <= 2 * BATCH_ROWS as u64,
            "one internal batch, not the attribute"
        );
        assert_eq!(scan(&counters).batches, 1);
        assert!(cursor.next_batch(10).unwrap().is_none(), "no more rows");

        let mut cursor = db.query(&q(0)).unwrap();
        let mut stream = cursor.stream.take().expect("an engine stream");
        assert!(stream.next_rows().unwrap().is_none(), "no rows");
        assert_eq!(scan(&stream.counters()).rows_in, 0, "limit 0 reads nothing");
    }

    #[test]
    fn limit_stops_the_scan_in_memory() {
        let db = Minigraf::in_memory().unwrap();
        people(&db);
        limit_stops_the_scan(&db);
    }

    #[test]
    fn limit_stops_the_scan_on_file() {
        let dir = tempfile::tempdir().unwrap();
        let db = Minigraf::open(dir.path().join("limit.graph")).unwrap();
        people(&db);
        db.checkpoint().unwrap();
        limit_stops_the_scan(&db);
    }

    /// Spec §10: a lazy cursor's answer is unchanged by writes and by
    /// checkpoints that free the pages it has yet to read.
    #[test]
    fn lazy_cursor_keeps_its_answer_across_page_freeing_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let db = Minigraf::open(dir.path().join("pinned.graph")).unwrap();
        people(&db);
        db.checkpoint().unwrap();
        let expected = sorted(drain(&mut db.query(AGES).unwrap(), 1000));
        assert_eq!(expected.len(), N);

        let mut cursor = db.query(AGES).unwrap();
        let mut rows = cursor.next_batch(7).unwrap().expect("a batch").into_rows();
        assert!(
            scan(&cursor.counters()).rows_in < N as u64,
            "the cursor has keys left to read"
        );
        // Rewrite every leaf of the attribute, several times over.
        for round in 0..4 {
            let facts: String = (0..N)
                .map(|i| format!("[:p{i} :person/age {}]", i + (round + 1) * N))
                .collect();
            db.execute(&format!("(transact [{facts}])")).unwrap();
            db.checkpoint().unwrap();
        }
        db.execute("(transact [[:late :person/age -1]])").unwrap();
        assert!(
            db.verify().unwrap().is_ok(),
            "verify clean with the cursor open"
        );
        rows.extend(drain(&mut cursor, 500));
        assert_eq!(sorted(rows), expected, "the answer at open");
    }

    #[test]
    fn in_memory_lazy_cursor_ignores_later_writes() {
        let db = Minigraf::in_memory().unwrap();
        people(&db);
        let expected = sorted(drain(&mut db.query(AGES).unwrap(), 1000));
        let mut cursor = db.query(AGES).unwrap();
        let mut rows = cursor.next_batch(7).unwrap().expect("a batch").into_rows();
        db.execute("(retract [[:p0 :person/age 0] [:p4999 :person/age 4999]])")
            .unwrap();
        db.execute("(transact [[:late :person/age -1]])").unwrap();
        rows.extend(cursor.by_ref().map(Result::unwrap));
        assert_eq!(sorted(rows), expected, "the answer at open");
    }
}
