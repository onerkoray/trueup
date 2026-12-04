//! diff → plan → apply → re-diff == 0, and the inverse restores the target.
//! Runs on SQLite so it needs no external database.

use trueup_connect::Connection;
use trueup_engine::{ApplyOptions, DiffOptions, apply, diff};
use trueup_plan::Plan;

const SCHEMA: &str = "
PRAGMA foreign_keys = ON;
CREATE TABLE region (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE customer (
  id INTEGER PRIMARY KEY,
  region_id INTEGER NOT NULL REFERENCES region(id),
  email TEXT NOT NULL,
  balance DECIMAL(12,2),
  vip BOOLEAN,
  created DATETIME,
  avatar BLOB
);
CREATE TABLE employee (id INTEGER PRIMARY KEY, manager_id INTEGER REFERENCES employee(id), name TEXT);
CREATE TABLE audit (event TEXT, at DATETIME);
";

const SOURCE: &str = "
INSERT INTO region VALUES (1, 'EMEA'), (2, 'APAC'), (4, 'LATAM');
INSERT INTO customer VALUES
  (1, 1, 'a@x.io', '10.50', 1, '2024-01-01 10:00:00.123456', X'00ff'),
  (2, 2, 'b@x.io', '0.00',  0, '2024-01-02 11:00:00', NULL),
  (3, 4, 'c@x.io', NULL,    1, '2024-01-03 12:00:00', X'01'),
  (5, 4, 'O''Brien@x.io', '7', 0, NULL, NULL);
INSERT INTO employee VALUES (1, NULL, 'ceo'), (2, 1, 'cto'), (3, 2, 'dev'), (4, 3, 'intern');
INSERT INTO audit VALUES ('boot', '2024-01-01');
";

const TARGET: &str = "
INSERT INTO region VALUES (1, 'EMEA'), (2, 'Asia-Pacific'), (3, 'NA');
INSERT INTO customer VALUES
  (1, 1, 'a@x.io', '10.5', 1, '2024-01-01 10:00:00.123456', X'00ff'),
  (2, 2, 'b@x.io', '0.00', 1, '2024-01-02 11:00:00', NULL),
  (4, 3, 'd@x.io', '1.00', 0, NULL, NULL);
INSERT INTO employee VALUES (1, NULL, 'ceo'), (7, 1, 'old'), (8, 7, 'older');
";

fn make(dir: &tempfile::TempDir, name: &str, data: &str) -> String {
    let path = dir.path().join(name);
    let conn = rusqlite::Connection::open(&path).expect("open");
    conn.execute_batch(SCHEMA).expect("schema");
    conn.execute_batch(data).expect("data");
    format!("sqlite://{}", path.display())
}

async fn run(src: &str, dst: &str, plan: bool) -> trueup_engine::DiffOutcome {
    let mut s = Connection::open(src).await.expect("source");
    let mut t = Connection::open(dst).await.expect("target");
    let opts = DiffOptions { plan, ..DiffOptions::default() };
    diff(&mut s, &mut t, &opts).await.expect("diff")
}

#[tokio::test]
async fn round_trip_and_inverse() {
    let dir = tempfile::tempdir().expect("tmp");
    let src = make(&dir, "src.db", SOURCE);
    let dst = make(&dir, "dst.db", TARGET);

    let first = run(&src, &dst, true).await;
    let report = &first.report;
    let by = |n: &str| report.tables.iter().find(|t| t.table == n).expect(n);
    // 10.50 vs 10.5 is equal under cross-engine (decimal scale ignored).
    assert_eq!(by("customer").equal, 1);
    assert_eq!(by("customer").changed, 1, "vip differs for customer 2");
    assert_eq!(by("customer").only_in_source, 2);
    assert_eq!(by("customer").only_in_target, 1);
    assert_eq!(by("region").changed, 1);
    assert!(matches!(by("audit").status, trueup_engine::TableStatus::Skipped(_)));

    let plan = first.plan.expect("plan");
    // The file round trip is part of the contract.
    let plan = Plan::from_json(&plan.to_json()).expect("plan file");
    let script = trueup_sql::render_script(&plan, trueup_sql::Dialect::Sqlite);
    assert!(script.contains("O''Brien@x.io"));

    let mut t = Connection::open(&dst).await.expect("target");
    let exec = apply(&plan, &mut t, ApplyOptions::default()).await.expect("apply");
    assert_eq!(exec.rows as usize, plan.stats().inserts + plan.stats().updates + plan.stats().deletes);

    let second = run(&src, &dst, false).await;
    assert!(!second.report.has_differences(), "{}", second.report.to_text());

    // Re-applying the same plan must fail its guards and change nothing.
    let mut t = Connection::open(&dst).await.expect("target");
    assert!(apply(&plan, &mut t, ApplyOptions::default()).await.is_err());

    // The inverse restores the original target exactly.
    let inverse = plan.inverse();
    apply(&inverse, &mut t, ApplyOptions::default()).await.expect("inverse");
    let third = run(&src, &dst, false).await;
    assert_eq!(third.report.totals, first.report.totals);
}
