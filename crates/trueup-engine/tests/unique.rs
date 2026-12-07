//! Plans must respect unique constraints: a value is released before it is
//! claimed, and a real swap is refused before anything runs.
//!
//! SQLite always; PostgreSQL and MySQL when TRUEUP_TEST_PG / TRUEUP_TEST_MYSQL
//! are set.

#![cfg(all(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use mysql_async::prelude::Queryable;
use trueup_connect::Connection;
use trueup_engine::{ApplyOptions, DiffOptions, DiffOutcome, apply, diff};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Engine {
    Sqlite,
    Postgres,
    Mysql,
}

fn ddl(e: Engine) -> &'static str {
    match e {
        Engine::Mysql => {
            "CREATE TABLE users (id INT PRIMARY KEY, email VARCHAR(40) NOT NULL, team INT,
                          UNIQUE KEY users_email (email), UNIQUE KEY users_team (team))"
        }
        _ => {
            "CREATE TABLE users (id INTEGER PRIMARY KEY, email VARCHAR(40) NOT NULL UNIQUE, team INTEGER);
              CREATE UNIQUE INDEX users_team ON users (team)"
        }
    }
}

async fn create(e: Engine, name: &str, dir: &tempfile::TempDir, rows: &str) -> Option<String> {
    let sql = [ddl(e).to_owned(), format!("INSERT INTO users VALUES {rows}")];
    let pid = std::process::id();
    match e {
        Engine::Sqlite => {
            let path = dir.path().join(format!("{name}.db"));
            let c = rusqlite::Connection::open(&path).expect("sqlite");
            for s in &sql {
                c.execute_batch(s).expect("fixture");
            }
            Some(format!("sqlite://{}", path.display()))
        }
        Engine::Postgres => {
            let base = std::env::var("TRUEUP_TEST_PG").ok().filter(|s| !s.is_empty())?;
            let db = format!("trueup_unique_{name}_{pid}");
            let (admin, conn) =
                tokio_postgres::connect(&format!("{base}/postgres"), tokio_postgres::NoTls).await.expect("admin");
            tokio::spawn(conn);
            admin.batch_execute(&format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)")).await.expect("drop");
            admin.batch_execute(&format!("CREATE DATABASE {db}")).await.expect("create");
            let url = format!("{base}/{db}");
            let (c, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.expect("db");
            tokio::spawn(conn);
            for s in &sql {
                c.batch_execute(s).await.expect("fixture");
            }
            Some(url)
        }
        Engine::Mysql => {
            let base = std::env::var("TRUEUP_TEST_MYSQL").ok().filter(|s| !s.is_empty())?;
            let db = format!("trueup_unique_{name}_{pid}");
            let admin = format!("{base}?prefer_socket=false");
            let mut c = mysql_async::Conn::new(mysql_async::Opts::from_url(&admin).expect("url")).await.expect("admin");
            c.query_drop(format!("DROP DATABASE IF EXISTS {db}")).await.expect("drop");
            c.query_drop(format!("CREATE DATABASE {db}")).await.expect("create");
            c.query_drop(format!("USE {db}")).await.expect("use");
            for s in &sql {
                c.query_drop(s.as_str()).await.expect("fixture");
            }
            Some(format!("{base}/{db}"))
        }
    }
}

async fn run(src: &str, dst: &str, plan: bool) -> DiffOutcome {
    let mut s = Connection::open(src).await.expect("source");
    let mut t = Connection::open(dst).await.expect("target");
    diff(&mut s, &mut t, &DiffOptions { plan, ..DiffOptions::default() }).await.expect("diff")
}

#[tokio::test]
async fn released_before_claimed_on_every_engine() {
    let dir = tempfile::tempdir().expect("tmp");
    for e in [Engine::Sqlite, Engine::Postgres, Engine::Mysql] {
        let tag = format!("{e:?}").to_lowercase();
        // Target → source: user 2 gives up b@ which user 1 takes (a chain),
        // user 3 is deleted and new user 4 takes d@ and team 7.
        let Some(src) = create(e, &format!("{tag}_s"), &dir, "(1, 'b@', 1), (2, 'c@', 2), (4, 'd@', 7)").await else {
            continue;
        };
        let dst = create(e, &format!("{tag}_t"), &dir, "(1, 'a@', 1), (2, 'b@', 2), (3, 'd@', 7)").await.expect("dst");
        let first = run(&src, &dst, true).await;
        let plan = first.plan.expect("plan");
        let mut t = Connection::open(&dst).await.expect("target");
        apply(&plan, &mut t, ApplyOptions::default()).await.unwrap_or_else(|err| panic!("{e:?}: {err}"));
        assert!(!run(&src, &dst, false).await.report.has_differences(), "{e:?}");
        apply(&plan.inverse(), &mut t, ApplyOptions::default())
            .await
            .unwrap_or_else(|err| panic!("{e:?} inverse: {err}"));
        assert_eq!(run(&src, &dst, false).await.report.totals, first.report.totals, "{e:?}");
    }
}

#[tokio::test]
async fn swaps_are_refused_but_still_reported() {
    let dir = tempfile::tempdir().expect("tmp");
    let src = create(Engine::Sqlite, "swap_s", &dir, "(1, 'x@', 1), (2, 'y@', 2)").await.expect("src");
    let dst = create(Engine::Sqlite, "swap_t", &dir, "(1, 'y@', 1), (2, 'x@', 2)").await.expect("dst");
    let out = run(&src, &dst, true).await;
    assert!(out.plan.is_none());
    assert_eq!(out.report.totals.changed, 2);
    let note = out.report.notes.join("\n");
    assert!(note.contains("unique value is swapped") && note.contains("users (1)"), "{note}");
}

#[tokio::test]
async fn swaps_park_on_a_temporary_value_on_every_engine() {
    let dir = tempfile::tempdir().expect("tmp");
    for e in [Engine::Sqlite, Engine::Postgres, Engine::Mysql] {
        let tag = format!("{e:?}").to_lowercase();
        // Users 1 and 2 swap emails (NOT NULL: parked on a text value); users
        // 3, 4 and 5 rotate teams (nullable: parked on NULL).
        let Some(src) = create(
            e,
            &format!("{tag}_ps"),
            &dir,
            "(1, 'y@', 1), (2, 'x@', 2), (3, 'p@', 40), (4, 'q@', 50), (5, 'r@', 30)",
        )
        .await
        else {
            continue;
        };
        let dst = create(
            e,
            &format!("{tag}_pt"),
            &dir,
            "(1, 'x@', 1), (2, 'y@', 2), (3, 'p@', 30), (4, 'q@', 40), (5, 'r@', 50)",
        )
        .await
        .expect("dst");
        let mut s = Connection::open(&src).await.expect("source");
        let mut t = Connection::open(&dst).await.expect("target");
        let opts = DiffOptions { plan: true, park_unique_swaps: true, ..DiffOptions::default() };
        let first = diff(&mut s, &mut t, &opts).await.expect("diff");
        let plan = first.plan.unwrap_or_else(|| panic!("{e:?}: {:?}", first.report.notes));
        assert_eq!(plan.parked, 2, "{e:?}");
        assert!(first.report.notes.iter().any(|n| n.contains("2 unique swap(s)")), "{:?}", first.report.notes);
        apply(&plan, &mut t, ApplyOptions::default()).await.unwrap_or_else(|err| panic!("{e:?}: {err}"));
        assert!(!run(&src, &dst, false).await.report.has_differences(), "{e:?}");
        apply(&plan.inverse(), &mut t, ApplyOptions::default())
            .await
            .unwrap_or_else(|err| panic!("{e:?} inverse: {err}"));
        assert_eq!(run(&src, &dst, false).await.report.totals, first.report.totals, "{e:?}");
    }
}
