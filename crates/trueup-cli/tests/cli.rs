//! The binary's contract: exit codes and files.

use std::process::Command;

fn db(dir: &tempfile::TempDir, name: &str, rows: &str) -> String {
    let path = dir.path().join(name);
    let c = rusqlite::Connection::open(&path).expect("open");
    c.execute_batch(&format!("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT); {rows}")).expect("setup");
    format!("sqlite://{}", path.display())
}

fn trueup(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_trueup")).args(args).output().expect("run trueup")
}

#[test]
fn exit_codes_follow_diff() {
    let dir = tempfile::tempdir().expect("tmp");
    let a = db(&dir, "a.db", "INSERT INTO t VALUES (1, 'x'), (2, 'y');");
    let b = db(&dir, "b.db", "INSERT INTO t VALUES (1, 'x');");
    let plan = dir.path().join("p.json");
    let plan = plan.to_str().expect("utf8");

    assert_eq!(trueup(&["diff", &a, &a]).status.code(), Some(0));
    let out = trueup(&["diff", &a, &b, "--plan", plan, "--format", "json"]);
    assert_eq!(out.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json report");
    assert_eq!(report["format"], "trueup.report/1");

    let sql = trueup(&["apply", plan, &b, "--dry-run"]);
    assert!(String::from_utf8_lossy(&sql.stdout).contains("INSERT INTO \"t\""));
    assert_eq!(trueup(&["apply", plan, &b]).status.code(), Some(0));
    assert_eq!(trueup(&["diff", &a, &b]).status.code(), Some(0));
    assert_eq!(trueup(&["diff", "nope://x", &b]).status.code(), Some(2));
}
