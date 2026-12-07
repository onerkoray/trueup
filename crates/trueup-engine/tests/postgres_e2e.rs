//! End-to-end against a real PostgreSQL. Skipped unless TRUEUP_TEST_PG is
//! set to a superuser URL without a database, e.g.
//! `TRUEUP_TEST_PG=postgres://postgres:pw@localhost:5432`.

use trueup_connect::Connection;
use trueup_core::Profile;
use trueup_engine::{ApplyOptions, DiffOptions, DiffOutcome, apply, diff};

const SCHEMA: &str = include_str!("../../../tests/fixtures/postgres.sql");
const SOURCE: &str = include_str!("../../../tests/fixtures/postgres_source.sql");
const TARGET: &str = include_str!("../../../tests/fixtures/postgres_target.sql");

const SQLITE_SCHEMA: &str = "
CREATE TABLE region (code TEXT PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE customer (
  id INTEGER PRIMARY KEY, region_code TEXT NOT NULL REFERENCES region(code), email VARCHAR(120) NOT NULL UNIQUE,
  country CHAR(4), balance DECIMAL(18,4), score DOUBLE, ratio REAL, vip BOOLEAN NOT NULL, born DATE, wakes TIME,
  created DATETIME, seen TIMESTAMPTZ, token UUID, avatar BLOB, prefs JSON, raw JSON, tags TEXT, balance_x2 NUMERIC);
CREATE TABLE employee (id INTEGER PRIMARY KEY, manager_id INTEGER REFERENCES employee(id), name TEXT NOT NULL);
CREATE TABLE stock (warehouse TEXT, sku INTEGER, qty INTEGER NOT NULL, PRIMARY KEY (warehouse, sku));
";

fn base() -> Option<String> {
    std::env::var("TRUEUP_TEST_PG").ok().filter(|s| !s.is_empty())
}

async fn admin(base: &str) -> tokio_postgres::Client {
    let (client, conn) =
        tokio_postgres::connect(&format!("{base}/postgres"), tokio_postgres::NoTls).await.expect("admin");
    tokio::spawn(conn);
    client
}

async fn create_db(base: &str, name: &str, sql: &[&str]) -> String {
    let a = admin(base).await;
    a.batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).await.expect("drop db");
    a.batch_execute(&format!("CREATE DATABASE {name}")).await.expect("create db");
    let url = format!("{base}/{name}");
    let (c, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.expect("db");
    tokio::spawn(conn);
    for s in sql {
        c.batch_execute(s).await.expect("fixture");
    }
    url
}

async fn run(src: &str, dst: &str, profile: Profile, plan: bool) -> DiffOutcome {
    let mut s = Connection::open(src).await.expect("source");
    let mut t = Connection::open(dst).await.expect("target");
    let opts = DiffOptions { profile, plan, ..DiffOptions::default() };
    diff(&mut s, &mut t, &opts).await.expect("diff")
}

fn table<'a>(o: &'a DiffOutcome, name: &str) -> &'a trueup_engine::TableReport {
    o.report.tables.iter().find(|t| t.table == name).unwrap_or_else(|| panic!("{name}\n{}", o.report.to_text()))
}

#[tokio::test]
async fn postgres_to_postgres_round_trip() {
    let Some(base) = base() else {
        return eprintln!("TRUEUP_TEST_PG not set; skipping");
    };
    let src = create_db(&base, "trueup_e2e_src", &[SCHEMA, SOURCE]).await;
    let dst = create_db(&base, "trueup_e2e_dst", &[SCHEMA, TARGET]).await;

    for profile in [Profile::strict(), Profile::cross_engine()] {
        let o = run(&src, &dst, profile, false).await;
        let region = table(&o, "sales.region");
        assert_eq!((region.equal, region.changed, region.only_in_source, region.only_in_target), (2, 1, 1, 1));
        let customer = table(&o, "sales.customer");
        assert_eq!(
            (customer.equal, customer.changed, customer.only_in_source, customer.only_in_target),
            (1, 1, 2, 1),
            "{}",
            o.report.to_text()
        );
        assert_eq!(customer.column_changes, vec![("vip".to_owned(), 1)]);
        let stock = table(&o, "public.stock");
        assert_eq!((stock.equal, stock.changed, stock.only_in_source, stock.only_in_target), (0, 1, 2, 1));
    }

    let first = run(&src, &dst, Profile::strict(), true).await;
    let plan = first.plan.expect("plan");
    let mut t = Connection::open(&dst).await.expect("target");
    apply(&plan, &mut t, ApplyOptions::default()).await.expect("apply");
    let second = run(&src, &dst, Profile::strict(), false).await;
    assert!(!second.report.has_differences(), "{}", second.report.to_text());

    apply(&plan.inverse(), &mut t, ApplyOptions::default()).await.expect("inverse");
    let third = run(&src, &dst, Profile::strict(), false).await;
    assert_eq!(third.report.totals, first.report.totals);
}

#[tokio::test]
async fn postgres_to_sqlite_and_back() {
    let Some(base) = base() else {
        return eprintln!("TRUEUP_TEST_PG not set; skipping");
    };
    let pg = create_db(&base, "trueup_e2e_xsrc", &[SCHEMA, SOURCE]).await;
    let dir = tempfile::tempdir().expect("tmp");
    let path = dir.path().join("copy.db");
    rusqlite::Connection::open(&path).expect("sqlite").execute_batch(SQLITE_SCHEMA).expect("schema");
    let lite = format!("sqlite://{}", path.display());

    // PostgreSQL → empty SQLite.
    let first = run(&pg, &lite, Profile::cross_engine(), true).await;
    assert_eq!(first.report.totals.only_in_source, 4 + 4 + 4 + 3, "{}", first.report.to_text());
    let mut t = Connection::open(&lite).await.expect("sqlite");
    apply(first.plan.as_ref().expect("plan"), &mut t, ApplyOptions::default()).await.expect("apply to sqlite");
    let second = run(&pg, &lite, Profile::cross_engine(), false).await;
    // SQLite cannot store NaN; that single value is the only expected gap.
    let customer = table(&second, "sales.customer");
    assert_eq!(customer.column_changes, vec![("score".to_owned(), 1)], "{}", second.report.to_text());
    assert_eq!(second.report.totals.changed, 1, "{}", second.report.to_text());
    assert_eq!(second.report.totals.only_in_source + second.report.totals.only_in_target, 0);

    // SQLite → empty PostgreSQL (schema only).
    let empty = create_db(&base, "trueup_e2e_xdst", &[SCHEMA]).await;
    let mut opts_lite = Connection::open(&lite).await.expect("sqlite");
    let mut pg_target = Connection::open(&empty).await.expect("pg");
    let opts = DiffOptions { plan: true, ..DiffOptions::default() };
    let back = diff(&mut opts_lite, &mut pg_target, &opts).await.expect("diff");
    apply(back.plan.as_ref().expect("plan"), &mut pg_target, ApplyOptions::default()).await.expect("apply to pg");
    let check = run(&lite, &empty, Profile::cross_engine(), false).await;
    assert!(!check.report.has_differences(), "{}", check.report.to_text());
}

/// Tables spread over several connection pairs must give exactly the result
/// of one pair, for both strategies, with the plan in table order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_tables_match_sequential() {
    let Some(base) = base() else {
        return eprintln!("TRUEUP_TEST_PG not set; skipping");
    };
    let mut setup = String::new();
    for i in 1..=5 {
        setup.push_str(&format!(
            "CREATE TABLE p{i} (id int PRIMARY KEY, v int NOT NULL, g text NOT NULL);
             INSERT INTO p{i} SELECT n, n * {i}, 'g' || (n % 7) FROM generate_series(1, 3000) n;"
        ));
    }
    let drift = "UPDATE p1 SET v = v + 1 WHERE id % 100 = 0; DELETE FROM p3 WHERE id BETWEEN 10 AND 14;
                 INSERT INTO p4 VALUES (9999, 0, 'new'); UPDATE p5 SET g = 'zz' WHERE id % 500 = 1;";
    let src = create_db(&base, "trueup_par_src", &[&setup]).await;
    let dst = create_db(&base, "trueup_par_dst", &[&setup, drift]).await;

    for strategy in [trueup_engine::Strategy::Stream, trueup_engine::Strategy::Auto] {
        let mut outcomes = Vec::new();
        for jobs in [1, 3] {
            let mut s = Connection::open(&src).await.expect("source");
            let mut t = Connection::open(&dst).await.expect("target");
            let opts = DiffOptions { plan: true, strategy, jobs, ..DiffOptions::default() };
            outcomes.push(diff(&mut s, &mut t, &opts).await.expect("diff"));
        }
        let (one, many) = (&outcomes[0], &outcomes[1]);
        let counts = |o: &DiffOutcome| {
            o.report
                .tables
                .iter()
                .map(|t| {
                    (t.table.clone(), t.equal, t.changed, t.only_in_source, t.only_in_target, t.column_changes.clone())
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(counts(one), counts(many), "{strategy:?}");
        let (pa, pb) = (one.plan.as_ref().expect("plan"), many.plan.as_ref().expect("plan"));
        assert_eq!(pa.tables, pb.tables, "{strategy:?}");
        assert_eq!(pa.steps, pb.steps, "{strategy:?}");
        assert!(many.report.notes.iter().any(|n| n.contains("compared in parallel")), "{:?}", many.report.notes);
        assert!(!one.report.notes.iter().any(|n| n.contains("compared in parallel")));
        let p1 = table(many, "public.p1");
        assert_eq!((p1.changed, p1.column_changes.clone()), (30, vec![("v".to_owned(), 30)]));
        assert_eq!(table(many, "public.p3").only_in_source, 5);
        assert_eq!(table(many, "public.p4").only_in_target, 1);
    }
}
