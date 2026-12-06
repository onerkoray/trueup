//! Attribution must name the slice that holds the differences and stay
//! silent when differences are spread evenly.

#![cfg(feature = "sqlite")]

use trueup_connect::Connection;
use trueup_engine::{DiffOptions, Strategy, diff};

const COUNTRIES: [&str; 8] = ["DE", "FR", "TR", "US", "JP", "BR", "IN", "NL"];

fn make(dir: &tempfile::TempDir, name: &str, mutate: &str) -> String {
    let path = dir.path().join(format!("{name}.db"));
    let c = rusqlite::Connection::open(&path).expect("sqlite");
    c.execute_batch(
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, country TEXT NOT NULL, status TEXT NOT NULL, amount INTEGER);",
    )
    .expect("ddl");
    let tx = c.unchecked_transaction().expect("tx");
    for id in 0..20_000 {
        tx.execute(
            "INSERT INTO orders VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![id as i64, COUNTRIES[id % 8], ["open", "paid", "shipped"][id % 3], (id % 997) as i64],
        )
        .expect("row");
    }
    tx.commit().expect("commit");
    c.execute_batch(mutate).expect("mutate");
    format!("sqlite://{}", path.display())
}

async fn run(a: &str, b: &str, strategy: Strategy) -> trueup_engine::Report {
    let mut s = Connection::open(a).await.expect("a");
    let mut t = Connection::open(b).await.expect("b");
    diff(&mut s, &mut t, &DiffOptions { strategy, segment_rows: 500, ..DiffOptions::default() })
        .await
        .expect("diff")
        .report
}

#[tokio::test]
async fn names_the_concentrated_slice() {
    let dir = tempfile::tempdir().expect("tmp");
    let a = make(&dir, "a", "");
    // 40 of the 2 500 German orders changed, plus 3 scattered elsewhere.
    let b = make(
        &dir,
        "b",
        "UPDATE orders SET amount = amount + 1 WHERE country = 'DE' AND id < 320;
         UPDATE orders SET amount = -1 WHERE id IN (1001, 7002, 13003);",
    );
    for strategy in [Strategy::Stream, Strategy::Bisect] {
        let report = run(&a, &b, strategy).await;
        let t = &report.tables[0];
        assert_eq!(t.changed, 43, "{}", report.to_text());
        let top = t.attribution.first().unwrap_or_else(|| panic!("no slice\n{}", report.to_text()));
        assert_eq!(
            (top.column.as_str(), top.value.as_str(), top.differing),
            ("country", "DE", 40),
            "{:?}",
            t.attribution
        );
        assert!(top.lift > 5.0, "{top:?}");
        assert!(t.attribution.iter().all(|s| s.column != "status"), "{:?}", t.attribution);
        assert!(report.to_text().contains("country = DE: 40 of the differences"), "{}", report.to_text());
        assert!(report.to_markdown().contains("Where the differences concentrate"));
    }
}

#[tokio::test]
async fn silent_when_spread_evenly() {
    let dir = tempfile::tempdir().expect("tmp");
    let a = make(&dir, "a", "");
    // Every 499th row: 499 is coprime with 8 and 3, so every country and
    // status gets its share. (Every 500th row would hit only two countries,
    // and attribution would rightly say so.)
    let b = make(&dir, "b", "UPDATE orders SET amount = -1 WHERE id % 499 = 7;");
    let report = run(&a, &b, Strategy::Stream).await;
    assert_eq!(report.tables[0].changed, 41);
    assert!(report.tables[0].attribution.is_empty(), "{:?}", report.tables[0].attribution);
}
