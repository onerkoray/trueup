//! `--recheck`: differences that resolve while trueup waits (a replica
//! catching up) are set apart from the ones that remain.

#![cfg(feature = "sqlite")]

use std::time::Duration;

use trueup_connect::Connection;
use trueup_engine::{DiffOptions, diff};

fn make(dir: &tempfile::TempDir, name: &str, rows: &str) -> std::path::PathBuf {
    let path = dir.path().join(format!("{name}.db"));
    let c = rusqlite::Connection::open(&path).expect("sqlite");
    c.execute_batch(&format!("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT NOT NULL); {rows}")).expect("setup");
    path
}

#[tokio::test(flavor = "multi_thread")]
async fn rows_that_catch_up_are_set_apart_from_rows_that_stay_different() {
    let dir = tempfile::tempdir().expect("tmp");
    let primary = make(&dir, "primary", "INSERT INTO t VALUES (1,'a'),(2,'b'),(3,'c'),(4,'d'),(5,'e');");
    // The replica lags: row 2 is stale, row 4 not yet replicated, row 9 not
    // yet deleted. Row 3 differs for real.
    let replica = make(&dir, "replica", "INSERT INTO t VALUES (1,'a'),(2,'old'),(3,'WRONG'),(5,'e'),(9,'gone');");

    // Replication catches up while trueup waits.
    let catch_up = replica.clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(700));
        let c = rusqlite::Connection::open(&catch_up).expect("replica");
        c.busy_timeout(Duration::from_secs(10)).expect("busy timeout");
        c.execute_batch(
            "UPDATE t SET v = 'b' WHERE id = 2; INSERT INTO t VALUES (4, 'd'); DELETE FROM t WHERE id = 9;",
        )
        .expect("catch up");
    });

    let mut s = Connection::open(&format!("sqlite://{}", primary.display())).await.expect("primary");
    let mut r = Connection::open(&format!("sqlite://{}", replica.display())).await.expect("replica");
    let opts = DiffOptions { recheck: Some(Duration::from_millis(2500)), ..DiffOptions::default() };
    let report = diff(&mut s, &mut r, &opts).await.expect("diff").report;
    writer.join().expect("writer");

    let t = &report.tables[0];
    // The first read saw four differences ...
    assert_eq!((t.changed, t.only_in_source, t.only_in_target), (2, 1, 1), "{}", report.to_text());
    // ... three of which caught up.
    let rc = t.recheck.expect("recheck");
    assert_eq!((rc.checked, rc.converged, rc.persisting, rc.unchecked), (4, 3, 1, 0), "{}", report.to_text());
    assert!(t.differs(), "row 3 still differs");
    assert!(report.to_text().contains("recheck after 2.5 s: 3 of 4 converged"), "{}", report.to_text());
    assert!(report.notes.iter().any(|n| n.starts_with("3 differing row(s) agreed when read again")));
}

#[tokio::test]
async fn a_replica_that_only_lagged_passes() {
    let dir = tempfile::tempdir().expect("tmp");
    let primary = make(&dir, "p", "INSERT INTO t VALUES (1,'a'),(2,'b');");
    let replica = make(&dir, "r", "INSERT INTO t VALUES (1,'a'),(2,'b');");
    let mut s = Connection::open(&format!("sqlite://{}", primary.display())).await.expect("p");
    let mut r = Connection::open(&format!("sqlite://{}", replica.display())).await.expect("r");
    let opts = DiffOptions { recheck: Some(Duration::ZERO), recheck_max: 1, ..DiffOptions::default() };
    let report = diff(&mut s, &mut r, &opts).await.expect("diff").report;
    assert!(!report.has_differences());
    assert_eq!(report.tables[0].recheck.expect("recheck").checked, 0);
}

#[tokio::test]
async fn rows_beyond_the_recheck_cap_still_count_as_differences() {
    let dir = tempfile::tempdir().expect("tmp");
    let primary = make(&dir, "p", "INSERT INTO t VALUES (1,'a'),(2,'b'),(3,'c');");
    let replica = make(&dir, "r", "INSERT INTO t VALUES (1,'x'),(2,'y'),(3,'z');");
    let mut s = Connection::open(&format!("sqlite://{}", primary.display())).await.expect("p");
    let mut r = Connection::open(&format!("sqlite://{}", replica.display())).await.expect("r");
    let opts = DiffOptions { recheck: Some(Duration::ZERO), recheck_max: 2, ..DiffOptions::default() };
    let rc = diff(&mut s, &mut r, &opts).await.expect("diff").report.tables[0].recheck.expect("recheck");
    assert_eq!((rc.checked, rc.persisting, rc.unchecked), (2, 2, 1));
}
