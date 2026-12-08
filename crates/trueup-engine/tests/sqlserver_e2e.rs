//! SQL Server end to end, on the server named by TRUEUP_TEST_MSSQL
//! (`sqlserver://sa:password@host:port`, no database; TLS is off for the
//! disposable test server).

#![cfg(all(feature = "sqlserver", feature = "sqlite"))]

use std::sync::atomic::{AtomicUsize, Ordering};

use tiberius::{AuthMethod, Client, Config, EncryptionLevel};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};
use trueup_connect::Connection;
use trueup_engine::{ApplyOptions, DiffOptions, DiffOutcome, apply, diff};

static DATABASE_ID: AtomicUsize = AtomicUsize::new(0);

fn server() -> Option<String> {
    std::env::var("TRUEUP_TEST_MSSQL").ok().filter(|s| !s.is_empty())
}

async fn client(server: &str, database: &str) -> Client<Compat<TcpStream>> {
    let rest = server.strip_prefix("sqlserver://").expect("sqlserver:// URL");
    let (user_pass, host_port) = rest.rsplit_once('@').expect("user@host");
    let (user, pass) = user_pass.split_once(':').expect("user:password");
    let (host, port) = host_port.split_once(':').unwrap_or((host_port, "1433"));
    let mut config = Config::new();
    config.host(host);
    config.port(port.parse().expect("port"));
    config.database(database);
    config.authentication(AuthMethod::sql_server(user, pass));
    config.encryption(EncryptionLevel::NotSupported);
    let tcp = TcpStream::connect(config.get_addr()).await.expect("connect");
    Client::connect(config, tcp.compat_write()).await.expect("login")
}

async fn run_sql(server: &str, database: &str, sql: &str) {
    let mut c = client(server, database).await;
    c.simple_query(sql).await.expect("fixture SQL").into_results().await.expect("fixture results");
}

/// A fresh database with snapshot isolation (unless `snapshot` is false).
async fn database(server: &str, snapshot: bool, sql: &str) -> String {
    let name = format!("trueup_test_{}_{}", std::process::id(), DATABASE_ID.fetch_add(1, Ordering::Relaxed));
    run_sql(
        server,
        "master",
        &format!("IF DB_ID('{name}') IS NOT NULL DROP DATABASE [{name}]; CREATE DATABASE [{name}]"),
    )
    .await;
    if snapshot {
        run_sql(server, "master", &format!("ALTER DATABASE [{name}] SET ALLOW_SNAPSHOT_ISOLATION ON")).await;
    }
    run_sql(server, &name, sql).await;
    format!("{server}/{name}?encrypt=false")
}

const SCHEMA: &str = "
CREATE TABLE t (
  id int PRIMARY KEY, name nvarchar(50) NOT NULL, code varchar(10), amount decimal(12,3), price money,
  f float, ok bit, d date, ts datetime2, legacy datetime, tz datetimeoffset, tm time,
  g uniqueidentifier, bin varbinary(20), rv rowversion, calc AS (id * 2));
CREATE TABLE k (a nvarchar(20) COLLATE Latin1_General_100_CS_AS NOT NULL, b int NOT NULL, v int, PRIMARY KEY (a, b));
CREATE TABLE ident (id int IDENTITY(1,1) PRIMARY KEY, v nvarchar(10));";

const SOURCE: &str = "
INSERT INTO t (id, name, code, amount, price, f, ok, d, ts, legacy, tz, tm, g, bin) VALUES
 (1, N'İstanbul', 'ab', 12.5, 3.1415, 1.5, 1, '2026-01-02', '2026-01-02T03:04:05.1234567',
  '2026-01-02T03:04:05.123', '2026-01-02T03:04:05+03:00', '13:14:15.5', '6F9619FF-8B86-D011-B42D-00C04FC964FF', 0x00ff),
 (2, N'ılık', NULL, -0.001, 0, -2.25e10, 0, '1999-12-31', '1999-12-31T23:59:59', '1999-12-31T23:59:59.997',
  '1999-12-31T23:59:59-08:00', '00:00:00', 'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11', NULL),
 (3, N'Ilık ', 'x', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, 0x);
INSERT INTO k VALUES (N'a', 1, 1), (N'a', 2, 2), (N'b', 1, 4), (N'bb', 1, 3), (N'é', 1, 5), (N'z', 9, 6), (N'Z', 9, 7);
INSERT INTO ident (v) VALUES (N'one'), (N'two'), (N'three');";

const TARGET: &str = "
INSERT INTO t (id, name, code, amount, price, f, ok, d, ts, legacy, tz, tm, g, bin) VALUES
 (1, N'istanbul', 'ab ', 12.5, 3.1415, 1.5, 1, '2026-01-02', '2026-01-02T03:04:05.1234567',
  '2026-01-02T03:04:05.127', '2026-01-02T03:04:05+03:00', '13:14:15.5', '6F9619FF-8B86-D011-B42D-00C04FC964FF', 0x00ff00),
 (4, N'new', 'n', 1, 1, 1, 1, '2020-01-01', '2020-01-01', '2020-01-01', '2020-01-01T00:00:00+00:00', '01:02:03', NULL, 0x01);
INSERT INTO k VALUES (N'a', 1, 1), (N'a', 2, 20), (N'b', 1, 4), (N'é', 1, 5), (N'z', 9, 6);
INSERT INTO ident (v) VALUES (N'one');";

async fn run(src: &str, dst: &str, opts: &DiffOptions) -> DiffOutcome {
    let mut s = Connection::open(src).await.expect("source");
    let mut t = Connection::open(dst).await.expect("target");
    diff(&mut s, &mut t, opts).await.expect("diff")
}

#[tokio::test]
async fn sqlserver_round_trip_keeps_case_spaces_bytes_and_offsets() {
    let Some(server) = server() else {
        return eprintln!("TRUEUP_TEST_MSSQL not set; skipping");
    };
    let src = database(&server, true, &format!("{SCHEMA}{SOURCE}")).await;
    let dst = database(&server, true, &format!("{SCHEMA}{TARGET}")).await;
    let plan_opts = DiffOptions { plan: true, ..DiffOptions::default() };
    let first = run(&src, &dst, &plan_opts).await;
    let table = |o: &DiffOutcome, name: &str| {
        o.report.tables.iter().find(|t| t.table == name).unwrap_or_else(|| panic!("{name}")).clone()
    };
    let t = table(&first, "dbo.t");
    // Case (İ/i), a trailing space, a trailing zero byte and a datetime
    // tick are all differences; the rowversion column is not compared.
    assert_eq!((t.equal, t.only_in_source, t.only_in_target, t.changed), (0, 2, 1, 1), "{t:?}");
    let changed: Vec<&str> = t.column_changes.iter().map(|(c, _)| c.as_str()).collect();
    assert_eq!(changed, ["name", "code", "legacy", "bin"]);
    assert!(!t.compared_columns.iter().any(|c| c == "rv"));
    // 'Z' and 'z' are different keys under a binary order.
    let k = table(&first, "dbo.k");
    assert_eq!((k.equal, k.only_in_source, k.only_in_target, k.changed), (4, 2, 0, 1), "{k:?}");
    let plan = first.plan.expect("plan");
    let mut target = Connection::open(&dst).await.expect("target");
    let applied = apply(&plan, &mut target, ApplyOptions::default()).await.expect("apply");
    assert_eq!(applied.rows, 9);
    let after = run(&src, &dst, &DiffOptions::default()).await;
    assert!(!after.report.has_differences(), "{:?}", after.report.totals);

    // The inverse plan restores the target exactly.
    apply(&plan.inverse(), &mut target, ApplyOptions::default()).await.expect("inverse");
    assert_eq!(run(&src, &dst, &DiffOptions::default()).await.report.totals, first.report.totals);

    // A second apply of the same plan fails its guards and changes nothing.
    apply(&plan, &mut target, ApplyOptions::default()).await.expect("apply again after inverse");
    assert!(apply(&plan, &mut target, ApplyOptions::default()).await.is_err());
    assert!(!run(&src, &dst, &DiffOptions::default()).await.report.has_differences());

    // --recheck reads the differing keys back with a composite key filter.
    run_sql(
        &server,
        dst.rsplit_once('/').expect("db").1.split('?').next().expect("db"),
        "UPDATE k SET v = 99 WHERE a = N'é'",
    )
    .await;
    let recheck = DiffOptions { recheck: Some(std::time::Duration::from_millis(10)), ..DiffOptions::default() };
    let rechecked = run(&src, &dst, &recheck).await;
    let k = table(&rechecked, "dbo.k");
    assert_eq!(k.changed, 1);
    assert_eq!(k.recheck.as_ref().map(|r| r.persisting), Some(1), "{k:?}");
}

#[tokio::test]
async fn sqlserver_without_snapshot_isolation_is_refused_with_the_fix() {
    let Some(server) = server() else {
        return eprintln!("TRUEUP_TEST_MSSQL not set; skipping");
    };
    let src = database(&server, false, SCHEMA).await;
    let mut s = Connection::open(&src).await.expect("source");
    let mut t = Connection::open(&src).await.expect("target");
    let err = diff(&mut s, &mut t, &DiffOptions::default()).await.expect_err("no snapshot isolation");
    assert!(err.to_string().contains("ALLOW_SNAPSHOT_ISOLATION ON"), "{err}");
}

#[tokio::test]
async fn sqlite_and_sqlserver_agree_on_unicode_key_order_and_sync_both_ways() {
    let Some(server) = server() else {
        return eprintln!("TRUEUP_TEST_MSSQL not set; skipping");
    };
    let rows = "(N'Z', 1, 10, '2026-03-01'), (N'a', 1, 11, '2026-03-02'), (N'b', 2, NULL, NULL), \
                (N'é', 1, 13, '1970-01-01'), (N'İ', 1, 14, '2000-02-29'), (N'ı', 1, 15, '2026-12-31')";
    let mssql = database(
        &server,
        true,
        &format!(
            "CREATE TABLE p (name nvarchar(20) COLLATE Latin1_General_100_CS_AS NOT NULL, n int NOT NULL, qty int, day date, PRIMARY KEY (name, n));
             INSERT INTO p VALUES {rows};"
        ),
    )
    .await;
    let dir = tempfile::tempdir().expect("tmp");
    let path = dir.path().join("p.db");
    let lite = rusqlite::Connection::open(&path).expect("sqlite");
    lite.execute_batch(&format!(
        "CREATE TABLE p (name TEXT NOT NULL, n INTEGER NOT NULL, qty INTEGER, day DATE, PRIMARY KEY (name, n));
         INSERT INTO p VALUES {};",
        rows.replace("N'", "'")
    ))
    .expect("sqlite fixture");
    let sqlite = format!("sqlite://{}", path.display());
    let opts = DiffOptions { plan: true, ..DiffOptions::default() };
    let same = run(&sqlite, &mssql, &opts).await;
    assert!(!same.report.has_differences(), "{:?}", same.report.tables);

    lite.execute_batch(
        "DELETE FROM p WHERE name = 'Z'; UPDATE p SET qty = 99, day = '2027-01-01' WHERE name = 'ı';
         INSERT INTO p VALUES ('ö', 3, 1, '2026-06-15'), ('A', 0, NULL, NULL);",
    )
    .expect("sqlite change");
    let changed = run(&sqlite, &mssql, &opts).await;
    assert_eq!(
        (changed.report.totals.only_in_source, changed.report.totals.only_in_target, changed.report.totals.changed),
        (2, 1, 1)
    );
    let mut target = Connection::open(&mssql).await.expect("mssql");
    apply(&changed.plan.expect("plan"), &mut target, ApplyOptions::default()).await.expect("apply to SQL Server");
    assert!(!run(&sqlite, &mssql, &DiffOptions::default()).await.report.has_differences());

    // And back: SQL Server as the source, SQLite as the target.
    run_sql(
        &server,
        mssql.rsplit_once('/').expect("db").1.split('?').next().expect("db"),
        "UPDATE p SET qty = qty + 1",
    )
    .await;
    let back = run(&mssql, &sqlite, &opts).await;
    assert_eq!(back.report.totals.changed, 5);
    let mut lite_target = Connection::open(&sqlite).await.expect("sqlite");
    apply(&back.plan.expect("plan"), &mut lite_target, ApplyOptions::default()).await.expect("apply to SQLite");
    assert!(!run(&mssql, &sqlite, &DiffOptions::default()).await.report.has_differences());
}

#[tokio::test]
async fn sqlserver_bisect_on_request_matches_streaming() {
    let Some(server) = server() else {
        return eprintln!("TRUEUP_TEST_MSSQL not set; skipping");
    };
    let fill = "CREATE TABLE w (id int PRIMARY KEY, name nvarchar(40), amount decimal(12,2), at datetimeoffset, g uniqueidentifier);
        WITH n AS (SELECT TOP (6000) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS x FROM sys.all_objects a CROSS JOIN sys.all_objects b)
        INSERT INTO w SELECT x, CONCAT(N'row-', x, N'-ğ🙂'), x / 7.0, DATEADD(second, x, CAST('1969-12-31T23:00:00+05:30' AS datetimeoffset)),
          CAST(HASHBYTES('MD5', CAST(x AS varchar(20))) AS uniqueidentifier) FROM n;";
    let src = database(&server, true, fill).await;
    let dst = database(
        &server,
        true,
        &format!("{fill} UPDATE w SET name = N'X' WHERE id IN (17, 4000); DELETE FROM w WHERE id = 5999;"),
    )
    .await;
    let stream =
        run(&src, &dst, &DiffOptions { strategy: trueup_engine::Strategy::Stream, ..DiffOptions::default() }).await;
    let auto = run(&src, &dst, &DiffOptions::default()).await;
    assert_eq!(auto.report.tables[0].strategy, "stream", "auto streams SQL Server");
    let bisect = run(
        &src,
        &dst,
        &DiffOptions { strategy: trueup_engine::Strategy::Bisect, segment_rows: 200, ..DiffOptions::default() },
    )
    .await;
    let t = &bisect.report.tables[0];
    assert_eq!(t.strategy, "bisect", "{:?}", t.strategy_note);
    assert!(t.rows_streamed < 2000, "bisect streamed {} rows", t.rows_streamed);
    assert_eq!(bisect.report.totals, stream.report.totals);
    assert_eq!((t.changed, t.only_in_source), (2, 1));
}

#[tokio::test]
async fn catalog_records_declared_types() {
    let Some(server) = server() else { return };
    let url = database(
        &server,
        false,
        "CREATE TABLE d (id int PRIMARY KEY, name nvarchar(40), body nvarchar(max), code varchar(10), \
         amount decimal(10,2), at datetime2(3), raw varbinary(16))",
    )
    .await;
    let mut c = Connection::open(&url).await.expect("open");
    let catalog = c.catalog(&[]).await.expect("catalog");
    let d = catalog.tables.iter().find(|t| t.name.name == "d").expect("table d");
    let declared = |name: &str| d.column(name).expect(name).declared_type.clone();
    assert_eq!(declared("name").as_deref(), Some("nvarchar(40)"), "characters, not bytes");
    assert_eq!(declared("body").as_deref(), Some("nvarchar(max)"));
    assert_eq!(declared("code").as_deref(), Some("varchar(10)"));
    assert_eq!(declared("amount").as_deref(), Some("decimal(10,2)"));
    assert_eq!(declared("at").as_deref(), Some("datetime2(3)"));
    assert_eq!(declared("raw").as_deref(), Some("varbinary(16)"));
    assert_eq!(declared("id"), None);
}
