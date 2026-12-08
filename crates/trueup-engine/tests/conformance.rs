//! Cross-engine fingerprint conformance.
//!
//! The same rows are loaded into every available engine. For every ordered
//! engine pair, the in-database segment fingerprints must
//!
//! 1. equal the Rust reference computed over the rows each side streams,
//! 2. equal each other (the data is the same), for the whole table and for
//!    every segment between the boundaries the source proposes, and
//! 3. change when a single value changes by one microsecond.
//!
//! SQLite always runs. PostgreSQL, MySQL, MariaDB and SQL Server join when
//! TRUEUP_TEST_PG / TRUEUP_TEST_MYSQL / TRUEUP_TEST_MARIADB / TRUEUP_TEST_MSSQL
//! name admin URLs.

#![cfg(all(feature = "postgres", feature = "mysql", feature = "sqlite", feature = "sqlserver"))]

use std::fmt::Write as _;

use futures_util::TryStreamExt;
use mysql_async::prelude::Queryable;
use trueup_connect::{Connection, FpColumn, KeyRange};
use trueup_core::fingerprint::{SegmentFingerprint, row_digest64};
use trueup_core::normalize::prepare;
use trueup_core::row::RowComparator;
use trueup_core::{Profile, Table, TableName};
use trueup_engine::{DiffOptions, diff};

const ROWS: usize = 3000;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Engine {
    Postgres,
    Mysql,
    Mariadb,
    Sqlite,
    SqlServer,
}

struct Row {
    id: usize,
    txt: Option<String>,
    dec: Option<String>,
    flag: Option<bool>,
    d: Option<String>,
    ts: Option<String>,
    tstz: Option<String>,
    t: Option<String>,
    b: Option<Vec<u8>>,
    u: Option<String>,
}

fn rows() -> Vec<Row> {
    let s = |x: &str| Some(x.to_owned());
    let mut v = vec![
        Row {
            id: 1,
            txt: s("plain"),
            dec: s("10.5000"),
            flag: Some(true),
            d: s("1990-01-31"),
            ts: s("2024-01-01 10:00:00.123456"),
            tstz: s("2024-01-01 07:00:00.123456"),
            t: s("07:30:00.5"),
            b: Some(vec![0, 255]),
            u: s("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"),
        },
        Row {
            id: 2,
            txt: s("é:ü"),
            dec: s("-0.0001"),
            flag: Some(false),
            d: s("1969-07-20"),
            ts: s("1969-12-31 23:59:59.999999"),
            tstz: s("2001-09-09 01:46:40"),
            t: s("23:59:59.999999"),
            b: Some(vec![]),
            u: None,
        },
        Row {
            id: 3,
            txt: s(""),
            dec: s("0"),
            flag: None,
            d: s("2000-02-29"),
            ts: None,
            tstz: None,
            t: s("00:00:00"),
            b: None,
            u: s("00000000-0000-0000-0000-000000000000"),
        },
        Row {
            id: 4,
            txt: None,
            dec: s("12345678901.1234"),
            flag: Some(true),
            d: None,
            ts: s("2038-01-19 03:14:07"),
            tstz: s("2038-01-19 03:14:07"),
            t: None,
            b: Some(vec![1]),
            u: None,
        },
        Row {
            id: 5,
            txt: s("with 'quote' and 🙂"),
            dec: None,
            flag: Some(false),
            d: s("1970-01-01"),
            ts: s("1970-01-01 00:00:00"),
            tstz: s("1970-01-01 00:00:01"),
            t: s("12:00:00"),
            b: Some(vec![0xde, 0xad, 0xbe, 0xef]),
            u: s("ffffffff-ffff-ffff-ffff-ffffffffffff"),
        },
    ];
    for id in 6..=ROWS {
        let micros = id * 37 % 1_000_000;
        let secs = id * 7919 % 86_400;
        let (h, m, sec) = (secs / 3600, secs / 60 % 60, secs % 60);
        v.push(Row {
            id,
            txt: Some(format!("row-{id:05}-{}", ["α", "z", "A", "ß"][id % 4])),
            dec: Some(format!("{}.{:04}", id * 3 / 7, id % 10_000)),
            flag: (id % 5 != 0).then_some(id % 3 == 0),
            d: Some(format!("20{:02}-{:02}-{:02}", id % 30, id % 12 + 1, id % 28 + 1)),
            ts: Some(format!("2020-{:02}-{:02} {h:02}:{m:02}:{sec:02}.{micros:06}", id % 12 + 1, id % 28 + 1)),
            tstz: Some(format!("2021-{:02}-{:02} {h:02}:{m:02}:{sec:02}.{micros:06}", id % 12 + 1, id % 28 + 1)),
            t: Some(format!("{h:02}:{m:02}:{sec:02}.{micros:06}")),
            b: Some(id.to_be_bytes().to_vec()),
            u: Some(format!("{id:08x}-0000-4000-8000-{id:012x}")),
        });
    }
    v
}

fn ddl(e: Engine) -> &'static str {
    match e {
        Engine::Postgres => {
            "CREATE TABLE conf (id integer PRIMARY KEY, txt text, dec numeric(18,4), flag boolean, d date,
             ts timestamp(6), tstz timestamptz(6), t time(6), b bytea, u uuid)"
        }
        Engine::Mysql | Engine::Mariadb => {
            "CREATE TABLE conf (id INT PRIMARY KEY, txt VARCHAR(64), `dec` DECIMAL(18,4), flag TINYINT(1), d DATE,
             ts DATETIME(6), tstz TIMESTAMP(6) NULL, t TIME(6), b VARBINARY(16), u CHAR(36)) CHARACTER SET utf8mb4"
        }
        Engine::Sqlite => {
            "CREATE TABLE conf (id INTEGER PRIMARY KEY, txt TEXT, dec DECIMAL(18,4), flag BOOLEAN, d DATE,
             ts DATETIME, tstz TIMESTAMPTZ, t TIME, b BLOB, u UUID)"
        }
        Engine::SqlServer => {
            "CREATE TABLE conf (id int PRIMARY KEY, txt nvarchar(64), dec decimal(18,4), flag bit, d date,
             ts datetime2(6), tstz datetimeoffset(6), t time(6), b varbinary(16), u uniqueidentifier)"
        }
    }
}

fn lit_text(e: Engine, s: &Option<String>, cast: &str) -> String {
    match s {
        None => "NULL".into(),
        Some(s) => {
            let q = format!("'{}'", s.replace('\'', "''"));
            if e == Engine::SqlServer && cast == "text" {
                return format!("N{q}");
            }
            if e == Engine::Postgres && !cast.is_empty() { format!("{q}::{cast}") } else { q }
        }
    }
}

fn insert(e: Engine, rows: &[Row]) -> Vec<String> {
    // SQL Server takes at most 1000 rows per VALUES list.
    rows.chunks(500)
        .map(|chunk| {
            let mut sql = String::from("INSERT INTO conf (id, txt, ");
            sql.push_str(match e {
                Engine::Postgres | Engine::Sqlite => "dec",
                Engine::SqlServer => "[dec]",
                Engine::Mysql | Engine::Mariadb => "`dec`",
            });
            sql.push_str(", flag, d, ts, tstz, t, b, u) VALUES ");
            for (i, r) in chunk.iter().enumerate() {
                if i > 0 {
                    sql.push_str(", ");
                }
                let flag = match (r.flag, e) {
                    (None, _) => "NULL".to_owned(),
                    (Some(f), Engine::Postgres) => f.to_string(),
                    (Some(f), _) => u8::from(f).to_string(),
                };
                let b = match (&r.b, e) {
                    (None, _) => "NULL".to_owned(),
                    (Some(b), Engine::Postgres) => format!("'\\x{}'::bytea", hex::encode(b)),
                    (Some(b), Engine::SqlServer) => format!("0x{}", hex::encode(b)),
                    (Some(b), _) => format!("X'{}'", hex::encode(b)),
                };
                let tstz = match (&r.tstz, e) {
                    (Some(t), Engine::Postgres) => format!("'{t}+00'::timestamptz"),
                    (Some(t), Engine::SqlServer) => format!("'{}+00:00'", t.replacen(' ', "T", 1)),
                    _ => lit_text(e, &r.tstz, ""),
                };
                let dec = match (&r.dec, e) {
                    // Numeric literal, so SQLite's NUMERIC affinity stores REAL
                    // exactly as an application would.
                    (Some(d), Engine::Sqlite) => d.clone(),
                    _ => lit_text(e, &r.dec, "numeric"),
                };
                let _ = write!(
                    sql,
                    "({}, {}, {dec}, {flag}, {}, {}, {tstz}, {}, {b}, {})",
                    r.id,
                    lit_text(e, &r.txt, "text"),
                    lit_text(e, &r.d, "date"),
                    lit_text(e, &r.ts, "timestamp"),
                    lit_text(e, &r.t, "time"),
                    lit_text(e, &r.u, "uuid"),
                );
            }
            sql
        })
        .collect()
}

async fn setup(e: Engine, dir: &tempfile::TempDir) -> Option<String> {
    let rows = rows();
    let pid = std::process::id();
    match e {
        Engine::Sqlite => {
            let path = dir.path().join("conf.db");
            let c = rusqlite::Connection::open(&path).expect("sqlite");
            c.execute_batch(ddl(e)).expect("ddl");
            for s in insert(e, &rows) {
                c.execute_batch(&s).expect("insert");
            }
            Some(format!("sqlite://{}", path.display()))
        }
        Engine::Postgres => {
            let base = std::env::var("TRUEUP_TEST_PG").ok().filter(|s| !s.is_empty())?;
            let name = format!("trueup_conf_{pid}");
            let (admin, conn) =
                tokio_postgres::connect(&format!("{base}/postgres"), tokio_postgres::NoTls).await.expect("admin");
            tokio::spawn(conn);
            admin.batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).await.expect("drop");
            admin.batch_execute(&format!("CREATE DATABASE {name}")).await.expect("create");
            let url = format!("{base}/{name}");
            let (c, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.expect("db");
            tokio::spawn(conn);
            c.batch_execute(ddl(e)).await.expect("ddl");
            for s in insert(e, &rows) {
                c.batch_execute(&s).await.expect("insert");
            }
            Some(url)
        }
        Engine::SqlServer => {
            let base = std::env::var("TRUEUP_TEST_MSSQL").ok().filter(|s| !s.is_empty())?;
            let name = format!("trueup_conf_{pid}");
            mssql(
                &base,
                "master",
                &format!(
                    "IF DB_ID('{name}') IS NOT NULL DROP DATABASE [{name}]; CREATE DATABASE [{name}]; \
                 ALTER DATABASE [{name}] SET ALLOW_SNAPSHOT_ISOLATION ON"
                ),
            )
            .await;
            mssql(&base, &name, ddl(e)).await;
            for s in insert(e, &rows) {
                mssql(&base, &name, &s).await;
            }
            Some(format!("{base}/{name}?encrypt=false"))
        }
        Engine::Mysql | Engine::Mariadb => {
            let key = if e == Engine::Mysql { "TRUEUP_TEST_MYSQL" } else { "TRUEUP_TEST_MARIADB" };
            let base = std::env::var(key).ok().filter(|s| !s.is_empty())?;
            let name = format!("trueup_conf_{pid}");
            let admin_url = format!("{}?prefer_socket=false", base.replacen("mariadb://", "mysql://", 1));
            let mut c =
                mysql_async::Conn::new(mysql_async::Opts::from_url(&admin_url).expect("url")).await.expect("admin");
            c.query_drop(format!("DROP DATABASE IF EXISTS {name}")).await.expect("drop");
            c.query_drop(format!("CREATE DATABASE {name} CHARACTER SET utf8mb4")).await.expect("create");
            c.query_drop(format!("USE {name}")).await.expect("use");
            c.query_drop("SET time_zone = '+00:00'").await.expect("utc");
            c.query_drop(ddl(e)).await.expect("ddl");
            for s in insert(e, &rows) {
                c.query_drop(s).await.expect("insert");
            }
            Some(format!("{base}/{name}"))
        }
    }
}

/// Runs SQL on the TRUEUP_TEST_MSSQL server (`sqlserver://user:pass@host:port`).
async fn mssql(base: &str, database: &str, sql: &str) {
    use tokio_util::compat::TokioAsyncWriteCompatExt;
    let rest = base.strip_prefix("sqlserver://").expect("sqlserver:// URL");
    let (user_pass, host_port) = rest.rsplit_once('@').expect("user@host");
    let (user, pass) = user_pass.split_once(':').expect("user:password");
    let (host, port) = host_port.split_once(':').unwrap_or((host_port, "1433"));
    let mut config = tiberius::Config::new();
    config.host(host);
    config.port(port.parse().expect("port"));
    config.database(database);
    config.authentication(tiberius::AuthMethod::sql_server(user, pass));
    config.encryption(tiberius::EncryptionLevel::NotSupported);
    let tcp = tokio::net::TcpStream::connect(config.get_addr()).await.expect("connect");
    let mut client = tiberius::Client::connect(config, tcp.compat_write()).await.expect("login");
    client.simple_query(sql).await.expect("SQL").into_results().await.expect("results");
}

async fn table(c: &mut Connection) -> Table {
    let cat = c.catalog(&[]).await.expect("catalog");
    cat.tables.into_iter().find(|t| t.name.name == "conf").expect("conf table")
}

fn columns<'a>(t: &'a Table, cmp: &RowComparator) -> Vec<FpColumn<'a>> {
    cmp.columns()
        .iter()
        .map(|p| {
            let c = t.column(&p.name).expect("column");
            FpColumn { name: &c.name, side: c.logical, type_name: &c.type_name, rule: p.rule }
        })
        .collect()
}

async fn reference(c: &mut Connection, t: &Table, cmp: &RowComparator) -> SegmentFingerprint {
    let rows: Vec<_> = c
        .scan(t, &cmp.column_names(), cmp.key_len(), &KeyRange::all())
        .await
        .expect("scan")
        .try_collect()
        .await
        .expect("rows");
    let mut fp = SegmentFingerprint::default();
    for raw in rows {
        let prepared: Vec<_> =
            raw.iter().zip(cmp.columns()).map(|(v, p)| prepare(v, &p.rule, cmp.profile()).value).collect();
        fp.add(row_digest64(&prepared).expect("fingerprintable"));
    }
    fp
}

async fn fingerprint(c: &mut Connection, t: &Table, cmp: &RowComparator, range: &KeyRange) -> SegmentFingerprint {
    let cols = columns(t, cmp);
    c.fingerprint(t, &cols, &cmp.key_names(), range, cmp.profile())
        .await
        .expect("fingerprint query")
        .unwrap_or_else(|| panic!("{} cannot fingerprint the fixture", c.engine()))
}

/// Names the columns whose SQL fingerprint disagrees with Rust, then fails.
async fn diagnose(c: &mut Connection, t: &Table, cmp: &RowComparator, label: &str) {
    let rows: Vec<_> = c
        .scan(t, &cmp.column_names(), cmp.key_len(), &KeyRange::all())
        .await
        .expect("scan")
        .try_collect()
        .await
        .expect("rows");
    let all = columns(t, cmp);
    let mut bad = Vec::new();
    for (i, col) in all.iter().enumerate() {
        let sql = c.fingerprint(t, std::slice::from_ref(col), &cmp.key_names(), &KeyRange::all(), cmp.profile()).await;
        let mut fp = SegmentFingerprint::default();
        let mut examples = Vec::new();
        for raw in &rows {
            let v = prepare(&raw[i], &cmp.columns()[i].rule, cmp.profile()).value;
            if examples.len() < 3 {
                examples.push(format!("{:?}", v));
            }
            fp.add(row_digest64(&[v]).expect("fp"));
        }
        if sql.as_ref().ok().and_then(|x| x.as_ref()) != Some(&fp) {
            bad.push(format!("{} ({:?} as {:?}) e.g. {:?}", col.name, col.side, col.rule.compare_as, examples));
        }
    }
    panic!("{label} on {}: SQL vs Rust differ in {bad:#?}", c.engine());
}

async fn check_pair(a: (Engine, &str), b: (Engine, &str), profile: &Profile) {
    let label = format!("{:?} → {:?} ({})", a.0, b.0, profile.name);
    let mut s = Connection::open(a.1).await.expect("source");
    let mut t = Connection::open(b.1).await.expect("target");
    let (st, tt) = (table(&mut s).await, table(&mut t).await);
    let cmp = RowComparator::new(&st, &tt, None, profile).expect("comparator");
    s.begin_snapshot().await.expect("snapshot");
    t.begin_snapshot().await.expect("snapshot");

    let fs = fingerprint(&mut s, &st, &cmp, &KeyRange::all()).await;
    let ft = fingerprint(&mut t, &tt, &cmp, &KeyRange::all()).await;
    assert_eq!(fs.rows, ROWS as u64, "{label}");
    if fs != reference(&mut s, &st, &cmp).await {
        diagnose(&mut s, &st, &cmp, &label).await;
    }
    if ft != reference(&mut t, &tt, &cmp).await {
        diagnose(&mut t, &tt, &cmp, &label).await;
    }
    assert_eq!(fs, ft, "{label}: same data, different fingerprints");

    let bounds = s.boundaries(&st, &cmp.key_names(), &KeyRange::all(), 700).await.expect("boundaries");
    assert_eq!(bounds.len(), (ROWS - 1) / 700, "{label}");
    let mut edges: Vec<Option<Vec<_>>> = vec![None];
    edges.extend(bounds.into_iter().map(Some));
    edges.push(None);
    let mut total = 0;
    for w in edges.windows(2) {
        let range = KeyRange { lo: w[0].clone(), hi: w[1].clone(), keys: None, filter: None };
        let x = fingerprint(&mut s, &st, &cmp, &range).await;
        let y = fingerprint(&mut t, &tt, &cmp, &range).await;
        assert_eq!(x, y, "{label}: segment {range:?}");
        total += x.rows;
    }
    assert_eq!(total, ROWS as u64, "{label}: segments must partition the table");
    s.end_snapshot().await.expect("end");
    t.end_snapshot().await.expect("end");
}

async fn engines(dir: &tempfile::TempDir) -> Vec<(Engine, String)> {
    let mut out = Vec::new();
    for e in [Engine::Sqlite, Engine::Postgres, Engine::Mysql, Engine::Mariadb, Engine::SqlServer] {
        if let Some(url) = setup(e, dir).await {
            out.push((e, url));
        }
    }
    out
}

#[tokio::test]
async fn fingerprints_agree_across_engines_and_with_rust() {
    let dir = tempfile::tempdir().expect("tmp");
    let engines = engines(&dir).await;
    eprintln!("conformance engines: {:?}", engines.iter().map(|e| e.0).collect::<Vec<_>>());
    for a in &engines {
        // Same engine, both profiles.
        check_pair((a.0, &a.1), (a.0, &a.1), &Profile::strict()).await;
        for b in &engines {
            check_pair((a.0, &a.1), (b.0, &b.1), &Profile::cross_engine()).await;
        }
    }

    // One microsecond on one row must change the fingerprint of every pair
    // and agree with the row-level diff.
    if let [(first, first_url), rest @ ..] = engines.as_slice() {
        let bump = match first {
            Engine::Sqlite => "UPDATE conf SET ts = '2024-01-01 10:00:00.123457' WHERE id = 1",
            _ => unreachable!("SQLite is always first"),
        };
        rusqlite::Connection::open(first_url.trim_start_matches("sqlite://"))
            .expect("sqlite")
            .execute_batch(bump)
            .expect("bump");
        for (e, url) in rest {
            let mut s = Connection::open(first_url).await.expect("source");
            let mut t = Connection::open(url).await.expect("target");
            let (st, tt) = (table(&mut s).await, table(&mut t).await);
            let cmp = RowComparator::new(&st, &tt, None, &Profile::cross_engine()).expect("cmp");
            s.begin_snapshot().await.expect("snap");
            t.begin_snapshot().await.expect("snap");
            let fs = fingerprint(&mut s, &st, &cmp, &KeyRange::all()).await;
            let ft = fingerprint(&mut t, &tt, &cmp, &KeyRange::all()).await;
            assert_ne!(fs, ft, "Sqlite → {e:?}: a changed microsecond went unnoticed");
            s.end_snapshot().await.expect("end");
            t.end_snapshot().await.expect("end");
            let outcome = diff(
                &mut s,
                &mut t,
                &DiffOptions { tables: vec![TableName::new(None, "conf")], ..DiffOptions::default() },
            )
            .await
            .expect("diff");
            assert_eq!(outcome.report.totals.changed, 1, "{}", outcome.report.to_text());
        }
    }
}
