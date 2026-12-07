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

fn users(dir: &tempfile::TempDir, name: &str, rows: &str) -> String {
    let path = dir.path().join(name);
    let c = rusqlite::Connection::open(&path).expect("open");
    c.execute_batch(&format!("CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT, phone TEXT, plan TEXT); {rows}"))
        .expect("setup");
    format!("sqlite://{}", path.display())
}

#[test]
fn masked_copy_passes_only_when_exactly_the_masked_columns_differ() {
    let dir = tempfile::tempdir().expect("tmp");
    let prod = users(
        &dir,
        "prod.db",
        "INSERT INTO users VALUES (1,'ada@x.io','+90 555','pro'),(2,'bo@x.io','+90 556','free'),(3,'cy@x.io',NULL,'pro');",
    );
    let masked = users(
        &dir,
        "masked.db",
        "INSERT INTO users VALUES (1,'u1@example.test','+00 000','pro'),(2,'u2@example.test','+00 001','free'),(3,'u3@example.test',NULL,'pro');",
    );
    let leaky = users(
        &dir,
        "leaky.db",
        "INSERT INTO users VALUES (1,'u1@example.test','+00 000','pro'),(2,'bo@x.io','+00 001','pro'),(3,'u3@example.test',NULL,'pro');",
    );
    let expect = "users.email,users.phone";

    // A plain diff fails: the copy differs.
    assert_eq!(trueup(&["diff", &prod, &masked]).status.code(), Some(1));
    let ok = trueup(&["diff", &prod, &masked, "--expect-changed-columns", expect, "--format", "json"]);
    assert_eq!(ok.status.code(), Some(0), "{}", String::from_utf8_lossy(&ok.stderr));
    let report: serde_json::Value = serde_json::from_slice(&ok.stdout).expect("json");
    assert_eq!(report["expectation"]["holds"], true);
    let phone = &report["expectation"]["coverage"][1];
    assert_eq!(
        (phone["column"].as_str(), phone["changed"].as_u64(), phone["rows"].as_u64()),
        (Some("phone"), Some(2), Some(3))
    );

    // Row 2 kept its real email and its plan changed: two violations.
    let bad = trueup(&["diff", &prod, &leaky, "--expect-changed-columns", expect]);
    assert_eq!(bad.status.code(), Some(1));
    let text = String::from_utf8_lossy(&bad.stdout);
    assert!(text.contains("expectation BROKEN"), "{text}");
    assert!(text.contains("users.plan changed in 1 row(s) but is not expected to change"), "{text}");
    let strict = trueup(&["diff", &prod, &masked, "--expect-changed-columns", expect, "--min-changed-share", "0.9"]);
    assert_eq!(strict.status.code(), Some(1), "phone changed in 2 of 3 rows");

    let html = trueup(&["diff", &prod, &leaky, "--expect-changed-columns", expect, "--format", "html"]);
    let html = String::from_utf8_lossy(&html.stdout);
    assert!(html.starts_with("<!DOCTYPE html>") && html.contains("expectation broken"));
    assert_eq!(trueup(&["diff", &prod, &masked, "--expect-changed-columns", "email"]).status.code(), Some(2));
}
