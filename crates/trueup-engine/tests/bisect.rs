//! `bisect` must report exactly what `stream` reports and build the same
//! plan, while streaming a small fraction of the rows.
//!
//! Always runs SQLite → SQLite. Adds PostgreSQL and MySQL/MariaDB as source
//! or target when TRUEUP_TEST_PG / TRUEUP_TEST_MYSQL / TRUEUP_TEST_MARIADB
//! are set.

#![cfg(all(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use std::fmt::Write as _;

use mysql_async::prelude::Queryable;
use trueup_connect::Connection;
use trueup_core::TableName;
use trueup_engine::{ApplyOptions, DiffOptions, DiffOutcome, Strategy, apply, diff};

const ROWS: usize = 40_000;
const REGIONS: [&str; 4] = ["EU", "US", "ap", "é"];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Engine {
    Sqlite,
    Postgres,
    Mysql,
    Mariadb,
}

fn ddl(e: Engine) -> &'static str {
    match e {
        Engine::Sqlite => {
            "CREATE TABLE items (region TEXT, id INTEGER, name TEXT NOT NULL, price DECIMAL(12,2),
             at DATETIME, active BOOLEAN, PRIMARY KEY (region, id))"
        }
        Engine::Postgres => {
            "CREATE TABLE items (region text, id integer, name text NOT NULL, price numeric(12,2),
             at timestamp(6), active boolean, PRIMARY KEY (region, id))"
        }
        Engine::Mysql | Engine::Mariadb => {
            "CREATE TABLE items (region VARCHAR(8) COLLATE utf8mb4_general_ci, id INT, name VARCHAR(40) NOT NULL,
             price DECIMAL(12,2), at DATETIME(6), active TINYINT(1), PRIMARY KEY (region, id)) CHARACTER SET utf8mb4"
        }
    }
}

/// `(region, id, name, price, at, active)` as SQL literals for `e`.
fn row(e: Engine, n: usize, variant: u32) -> String {
    let region = REGIONS[n % 4];
    let id = n / 4;
    let price = format!("{}.{:02}", n % 1000 + variant as usize, n % 100);
    let at = format!(
        "2024-{:02}-{:02} {:02}:{:02}:{:02}.{:06}",
        n % 12 + 1,
        n % 28 + 1,
        n % 24,
        n % 60,
        n % 60,
        n % 1_000_000
    );
    let active = match (e, n % 3) {
        (_, 0) => "NULL",
        (Engine::Postgres, 1) => "true",
        (Engine::Postgres, _) => "false",
        (_, 1) => "1",
        _ => "0",
    };
    format!("('{region}', {id}, 'item {n}', {price}, '{at}', {active})")
}

fn inserts(e: Engine, ns: impl Iterator<Item = usize>) -> Vec<String> {
    let all: Vec<usize> = ns.collect();
    all.chunks(1000)
        .map(|chunk| {
            let mut s = String::from("INSERT INTO items (region, id, name, price, at, active) VALUES ");
            for (i, n) in chunk.iter().enumerate() {
                if i > 0 {
                    s.push_str(", ");
                }
                let _ = write!(s, "{}", row(e, *n, 0));
            }
            s
        })
        .collect()
}

/// The target differs from the source in a handful of rows spread across
/// the key space: 3 changed, 2 deleted, 2 extra.
fn target_delta(e: Engine) -> Vec<String> {
    let k = |n: usize| (REGIONS[n % 4], n / 4);
    let mut v = Vec::new();
    for n in [17, 20_003, 39_998] {
        let (r, id) = k(n);
        v.push(format!("UPDATE items SET price = price + 1 WHERE region = '{r}' AND id = {id}"));
    }
    for n in [5, 31_337] {
        let (r, id) = k(n);
        v.push(format!("DELETE FROM items WHERE region = '{r}' AND id = {id}"));
    }
    v.push(format!(
        "INSERT INTO items (region, id, name, price, at, active) VALUES {}, {}",
        row(e, ROWS * 2, 0),
        row(e, ROWS * 2 + 7, 0)
    ));
    v
}

async fn create(e: Engine, name: &str, dir: &tempfile::TempDir, delta: bool) -> Option<String> {
    let mut sql = vec![ddl(e).to_owned()];
    sql.extend(inserts(e, 0..ROWS));
    if delta {
        sql.extend(target_delta(e));
    }
    let pid = std::process::id();
    match e {
        Engine::Sqlite => {
            let path = dir.path().join(format!("{name}.db"));
            let c = rusqlite::Connection::open(&path).expect("sqlite");
            for s in &sql {
                c.execute_batch(s).expect("sqlite fixture");
            }
            Some(format!("sqlite://{}", path.display()))
        }
        Engine::Postgres => {
            let base = std::env::var("TRUEUP_TEST_PG").ok().filter(|s| !s.is_empty())?;
            let db = format!("trueup_bisect_{name}_{pid}");
            let (admin, conn) =
                tokio_postgres::connect(&format!("{base}/postgres"), tokio_postgres::NoTls).await.expect("admin");
            tokio::spawn(conn);
            admin.batch_execute(&format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)")).await.expect("drop");
            admin.batch_execute(&format!("CREATE DATABASE {db}")).await.expect("create");
            let url = format!("{base}/{db}");
            let (c, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.expect("db");
            tokio::spawn(conn);
            for s in &sql {
                c.batch_execute(s).await.expect("pg fixture");
            }
            Some(url)
        }
        Engine::Mysql | Engine::Mariadb => {
            let key = if e == Engine::Mysql { "TRUEUP_TEST_MYSQL" } else { "TRUEUP_TEST_MARIADB" };
            let base = std::env::var(key).ok().filter(|s| !s.is_empty())?;
            let db = format!("trueup_bisect_{name}_{pid}");
            let admin = format!("{}?prefer_socket=false", base.replacen("mariadb://", "mysql://", 1));
            let mut c = mysql_async::Conn::new(mysql_async::Opts::from_url(&admin).expect("url")).await.expect("admin");
            c.query_drop(format!("DROP DATABASE IF EXISTS {db}")).await.expect("drop");
            c.query_drop(format!("CREATE DATABASE {db} CHARACTER SET utf8mb4")).await.expect("create");
            c.query_drop(format!("USE {db}")).await.expect("use");
            for s in &sql {
                c.query_drop(s.as_str()).await.expect("mysql fixture");
            }
            Some(format!("{base}/{db}"))
        }
    }
}

async fn run(src: &str, dst: &str, strategy: Strategy, plan: bool) -> DiffOutcome {
    let mut s = Connection::open(src).await.expect("source");
    let mut t = Connection::open(dst).await.expect("target");
    let opts = DiffOptions {
        strategy,
        plan,
        segment_rows: 500,
        tables: vec![TableName::new(None, "items")],
        ..DiffOptions::default()
    };
    diff(&mut s, &mut t, &opts).await.expect("diff")
}

async fn check(a: Engine, b: Engine, dir: &tempfile::TempDir) {
    let tag = format!("{a:?}_{b:?}").to_lowercase();
    let Some(src) = create(a, &format!("{tag}_s"), dir, false).await else { return };
    let Some(dst) = create(b, &format!("{tag}_t"), dir, true).await else { return };
    let label = format!("{a:?} → {b:?}");

    let streamed = run(&src, &dst, Strategy::Stream, true).await;
    let bisected = run(&src, &dst, Strategy::Bisect, true).await;
    let (st, bt) = (&streamed.report.tables[0], &bisected.report.tables[0]);
    assert_eq!(bt.strategy, "bisect", "{label}: {:?}", bt.strategy_note);
    assert_eq!(
        (bt.equal, bt.changed, bt.only_in_source, bt.only_in_target, bt.source_rows, bt.target_rows),
        (st.equal, st.changed, st.only_in_source, st.only_in_target, st.source_rows, st.target_rows),
        "{label}\nstream:\n{}\nbisect:\n{}",
        streamed.report.to_text(),
        bisected.report.to_text()
    );
    assert_eq!((bt.changed, bt.only_in_source, bt.only_in_target), (3, 2, 2), "{label}");
    assert_eq!(bt.column_changes, st.column_changes, "{label}");
    let total = st.rows_streamed;
    assert!(
        bt.rows_streamed * 10 < total,
        "{label}: bisect streamed {} of {total} rows\n{}",
        bt.rows_streamed,
        bisected.report.to_text()
    );
    // Same plan, row for row (only the timestamp differs).
    let (sp, bp) = (streamed.plan.expect("plan"), bisected.plan.expect("plan"));
    assert_eq!(sp.tables, bp.tables, "{label}: plans differ");

    let mut t = Connection::open(&dst).await.expect("target");
    apply(&bp, &mut t, ApplyOptions::default()).await.expect("apply");
    let after = run(&src, &dst, Strategy::Bisect, false).await;
    assert!(!after.report.has_differences(), "{label}\n{}", after.report.to_text());
    // Identical tables move only segment boundaries, never rows.
    let a = &after.report.tables[0];
    assert!(a.rows_streamed < 64 && a.segments <= 33, "{label}: {} streamed, {} segments", a.rows_streamed, a.segments);
}

#[tokio::test]
async fn bisect_matches_stream_and_moves_little() {
    let dir = tempfile::tempdir().expect("tmp");
    let pairs = [
        (Engine::Sqlite, Engine::Sqlite),
        (Engine::Postgres, Engine::Postgres),
        (Engine::Postgres, Engine::Sqlite),
        (Engine::Sqlite, Engine::Mysql),
        (Engine::Mysql, Engine::Postgres),
        (Engine::Mariadb, Engine::Mysql),
    ];
    for (a, b) in pairs {
        check(a, b, &dir).await;
    }
}

#[tokio::test]
async fn unfingerprintable_tables_stream_with_a_reason() {
    let dir = tempfile::tempdir().expect("tmp");
    let path = dir.path().join("f.db");
    rusqlite::Connection::open(&path)
        .expect("sqlite")
        .execute_batch("CREATE TABLE m (id INTEGER PRIMARY KEY, x REAL); INSERT INTO m VALUES (1, 0.5);")
        .expect("fixture");
    let url = format!("sqlite://{}", path.display());
    let out = run_any(&url, Strategy::Bisect).await;
    let t = &out.report.tables[0];
    assert_eq!(t.strategy, "stream");
    assert!(t.strategy_note.as_deref().is_some_and(|n| n.contains("column x")), "{:?}", t.strategy_note);
    let out = run_any(&url, Strategy::Auto).await;
    assert_eq!((out.report.tables[0].strategy.as_str(), out.report.tables[0].strategy_note.as_ref()), ("stream", None));
}

async fn run_any(url: &str, strategy: Strategy) -> DiffOutcome {
    let mut s = Connection::open(url).await.expect("source");
    let mut t = Connection::open(url).await.expect("target");
    diff(&mut s, &mut t, &DiffOptions { strategy, ..DiffOptions::default() }).await.expect("diff")
}

/// Workers must read the leader's snapshot, not "now": a row committed
/// after the snapshot was taken is invisible to every worker.
#[tokio::test]
async fn postgres_workers_share_the_snapshot() {
    let dir = tempfile::tempdir().expect("tmp");
    let Some(url) = create(Engine::Postgres, "snapshot", &dir, false).await else { return };
    let mut leader = Connection::open(&url).await.expect("leader");
    let table = leader.catalog(&[]).await.expect("catalog").tables.into_iter().next().expect("items");
    leader.begin_snapshot().await.expect("snapshot");
    let keys = table.primary_key.clone();
    let all = trueup_connect::KeyRange::all();
    let before = leader.count(&table, &keys, &all).await.expect("count");

    let (writer, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.expect("writer");
    tokio::spawn(conn);
    writer
        .batch_execute("INSERT INTO items VALUES ('zz', 1, 'late', 1, '2024-01-01', true)")
        .await
        .expect("concurrent insert");

    let mut workers = leader.workers(3).await.expect("workers");
    assert_eq!(workers.len(), 3);
    for w in &mut workers {
        assert_eq!(w.count(&table, &keys, &all).await.expect("worker count"), before);
    }
    leader.end_snapshot().await.expect("end");
    assert_eq!(leader.count(&table, &keys, &all).await.expect("fresh count"), before + 1);

    // Engines that cannot share a snapshot offer no workers.
    let lite = create(Engine::Sqlite, "snapshot_lite", &dir, false).await.expect("sqlite");
    let mut c = Connection::open(&lite).await.expect("sqlite");
    c.begin_snapshot().await.expect("snapshot");
    assert!(c.workers(3).await.expect("workers").is_empty());
}
