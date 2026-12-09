#![cfg(not(target_arch = "wasm32"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use minigraf::{Minigraf, QueryResult, Value};

const UPDATE: &str = "(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work 10 :max-writes 2])";

#[test]
fn update_entry_points_phase_one() {
    let db = Minigraf::in_memory().unwrap();
    assert_eq!(db.execute(UPDATE).unwrap_err().code(), "API-028");
    assert_eq!(db.prepare(UPDATE).err().unwrap().code(), "API-028");
    assert_eq!(db.query(UPDATE).err().unwrap().code(), "API-012");
    let mut tx = db.begin_write().unwrap();
    tx.execute("(transact [[:e :a 1]])").unwrap();
    assert_eq!(tx.execute(UPDATE).unwrap_err().code(), "API-028");
    match tx
        .execute("(query [:find ?a ?v :where [:e ?a ?v]])")
        .unwrap()
    {
        QueryResult::QueryResults { results, .. } => assert_eq!(
            results,
            vec![vec![Value::Keyword(":a".into()), Value::Integer(1)]]
        ),
        _ => panic!("expected rows"),
    }
    tx.execute("(transact [[:e :a 2]])").unwrap();
    tx.rollback();
    let mut tx = db.begin_write_owned().unwrap();
    std::thread::spawn(move || {
        assert_eq!(tx.execute(UPDATE).unwrap_err().code(), "API-028");
        tx.execute("(transact [[:e :a 3]])").unwrap();
        tx.commit().unwrap();
    })
    .join()
    .unwrap();
}

#[test]
fn update_read_only_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("readonly.graph");
    drop(Minigraf::open(&path).unwrap());
    let db =
        Minigraf::open_with_options(&path, minigraf::OpenOptions::new().read_only(true)).unwrap();
    assert_eq!(db.execute(UPDATE).unwrap_err().code(), "API-014");
}

#[test]
fn update_repl_rejects() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new(env!("CARGO_BIN_EXE_minigraf"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{UPDATE}").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let text =
        String::from_utf8(output.stdout).unwrap() + &String::from_utf8(output.stderr).unwrap();
    assert!(text.contains("API-028"));
}
