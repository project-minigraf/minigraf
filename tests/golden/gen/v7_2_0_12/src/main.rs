//! Frozen v7 fixtures from the published 2.0.12 writer (#936).
use minigraf::{Minigraf, OpenOptions, QueryResult, Value};
use std::error::Error;
use std::path::{Path, PathBuf};

type Res<T> = Result<T, Box<dyn Error>>;
type Recipe = fn(&Path) -> Res<()>;

const RECIPES: &[(&str, Recipe)] = &[
    ("basic", basic),
    ("pending_wal", pending_wal),
    ("stale_wal", stale_wal),
    ("multivalue", multivalue),
    ("recovered_append", recovered_append),
    ("uncheckpointed", uncheckpointed),
    ("torn_first_checkpoint", torn_first_checkpoint),
];

fn wal_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".wal");
    name.into()
}

fn open(path: &Path) -> Res<Minigraf> {
    Ok(OpenOptions::new()
        .wal_checkpoint_threshold(usize::MAX)
        .path(path)
        .open()?)
}

fn basic(path: &Path) -> Res<()> {
    let db = open(path)?;
    db.execute(
        r#"(transact [[:alice :name "Alice"] [:alice :age 30]
        [:alice :height 1.5] [:alice :active true] [:alice :role :role/admin]
        [:alice :friend :bob] [:bob :name "Bob"] [:bob :motto "Zoë 🚀"]
        [:alice :status :intern {:valid-from "2020-01-01" :valid-to "2021-01-01"}]])"#,
    )?;
    db.execute("(retract [[:alice :age 30]])")?;
    db.execute("(transact [[:alice :age 31]])")?;
    db.checkpoint()?;
    assert_eq!(db.current_tx_count(), 3);
    Ok(())
}

fn pending_wal(path: &Path) -> Res<()> {
    basic(path)?;
    let db = open(path)?;
    db.execute(r#"(transact [[:carol :name "Carol"]])"#)?;
    db.execute("(retract [[:alice :active true]])")?;
    assert_eq!(db.current_tx_count(), 5);
    drop(db);
    // Since #476, MAX suppresses close-time checkpointing as well.
    assert!(wal_path(path).exists());
    Ok(())
}

fn stale_wal(path: &Path) -> Res<()> {
    pending_wal(path)?;
    let wal = std::fs::read(wal_path(path))?;
    let db = open(path)?;
    db.checkpoint()?;
    drop(db);
    assert!(!wal_path(path).exists());
    // Model a crash after saving the facts but before deleting the old WAL.
    std::fs::write(wal_path(path), wal)?;
    Ok(())
}

fn multivalue(path: &Path) -> Res<()> {
    let db = open(path)?;
    db.execute("(transact [[:x :tag :a] [:x :tag :b]])")?;
    db.execute("(transact [[:y :tag :c] [:y :tag :d]])")?;
    db.execute("(retract [[:y :tag :c] [:y :tag :d]])")?;
    db.checkpoint()?;
    assert_eq!(db.current_tx_count(), 3);
    Ok(())
}

fn recovery_rows(db: &Minigraf) -> Res<Vec<String>> {
    let QueryResult::QueryResults { results, .. } =
        db.execute("(query [:find ?n :where [?e :recovery ?n]])")?
    else {
        return Err("expected query rows".into());
    };
    let mut rows = Vec::new();
    for row in results {
        let [Value::String(value)] = row.as_slice() else {
            return Err("expected one string per row".into());
        };
        rows.push(value.clone());
    }
    rows.sort();
    Ok(rows)
}

fn recovered_append(path: &Path) -> Res<()> {
    basic(path)?;
    let db = open(path)?;
    db.execute(r#"(transact [[:before :recovery "before"]])"#)?;
    let valid_end = std::fs::metadata(wal_path(path))?.len();
    db.execute(r#"(transact [[:torn :recovery "torn"]])"#)?;
    drop(db);
    // The published crate's tear_next_append hook is private and cfg(test).
    let wal = std::fs::OpenOptions::new()
        .write(true)
        .open(wal_path(path))?;
    assert!(wal.metadata()?.len() > valid_end + 9);
    wal.set_len(valid_end + 9)?;
    wal.sync_all()?;
    drop(wal);

    let db = open(path)?;
    assert_eq!(std::fs::metadata(wal_path(path))?.len(), valid_end);
    assert_eq!(db.current_tx_count(), 4);
    assert_eq!(recovery_rows(&db)?, ["before"]);
    db.execute(r#"(transact [[:after :recovery "after"]])"#)?;
    assert_eq!(db.current_tx_count(), 5);
    drop(db);
    let db = open(path)?;
    assert_eq!(recovery_rows(&db)?, ["after", "before"]);
    assert_eq!(db.current_tx_count(), 5);
    Ok(())
}

/// 300 facts in one transaction, held only by the WAL.
fn uncheckpointed(path: &Path) -> Res<()> {
    let db = open(path)?;
    let facts: String = (0..300).map(|n| format!("[:item{n} :item/n {n}]")).collect();
    db.execute(&format!("(transact [{facts}])"))?;
    drop(db);
    assert_eq!(std::fs::metadata(path)?.len(), 4096);
    assert!(wal_path(path).exists());
    Ok(())
}

/// `uncheckpointed`, as a kill after the second page write of its first
/// checkpoint leaves it (#1055): each write seals a header with a higher
/// `page_count`, and nothing else in the header changes before the commit.
fn torn_first_checkpoint(path: &Path) -> Res<()> {
    uncheckpointed(path)?;
    let mut header = std::fs::read(path)?;
    let wal = std::fs::read(wal_path(path))?;
    open(path)?.checkpoint()?;
    let pages = std::fs::read(path)?;
    header[8..16].copy_from_slice(&3u64.to_le_bytes());
    let seal = crc32fast::hash(&header[..80]);
    header[80..84].copy_from_slice(&seal.to_le_bytes());
    header.extend_from_slice(&pages[4096..3 * 4096]);
    std::fs::write(path, header)?;
    std::fs::write(wal_path(path), wal)?;
    Ok(())
}

fn main() -> Res<()> {
    let out = PathBuf::from(std::env::args().nth(1).ok_or("usage: <empty-dir>")?);
    std::fs::create_dir_all(&out)?;
    for (name, _) in RECIPES {
        for ext in ["graph", "graph.wal"] {
            let path = out.join(format!("v7_2_0_12_{name}.{ext}"));
            if path.exists() {
                return Err(
                    format!("{} exists; golden files are never replaced", path.display()).into(),
                );
            }
        }
    }
    for (name, recipe) in RECIPES {
        let path = out.join(format!("v7_2_0_12_{name}.graph"));
        recipe(&path)?;
        let bytes = std::fs::read(&path)?;
        assert_eq!(&bytes[..4], b"MGRF");
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into()?), 7);
        print!("v7_2_0_12_{name}: graph=0x{:08x}", crc32fast::hash(&bytes));
        if wal_path(&path).exists() {
            print!(
                " wal=0x{:08x}",
                crc32fast::hash(&std::fs::read(wal_path(&path))?)
            );
        }
        println!();
    }
    Ok(())
}
