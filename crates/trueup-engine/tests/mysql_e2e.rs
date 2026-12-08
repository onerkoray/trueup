//! Disposable databases on the servers named by TRUEUP_TEST_MYSQL and
//! TRUEUP_TEST_MARIADB. Supply admin URLs without a database or query string.

#![cfg(all(feature = "mysql", feature = "sqlite"))]

use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::TryStreamExt;
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts};
use trueup_connect::{ConnectError, Connection};
use trueup_core::{TableName, Value};
use trueup_engine::{ApplyOptions, DiffOptions, EngineError, apply, diff};

const SCHEMA: &str = "
CREATE TABLE parent (
  code VARCHAR(24) NOT NULL, region INT NOT NULL,
  PRIMARY KEY (code, region)
);
CREATE TABLE child (
  id BIGINT PRIMARY KEY, code VARCHAR(24) NOT NULL, region INT NOT NULL,
  note VARCHAR(80) COLLATE utf8mb4_general_ci, payload BLOB,
  balance DECIMAL(24,6), score FLOAT, profile JSON,
  updated_at TIMESTAMP(6) NOT NULL ON UPDATE CURRENT_TIMESTAMP(6),
  UNIQUE KEY child_region (id, region),
  FOREIGN KEY (code, region) REFERENCES parent(code, region)
);";
const BASE_ROWS: &str = "
INSERT INTO parent VALUES ('Z', 1), ('a', 1), ('é', 2);
INSERT INTO child VALUES
  (2,'Z',1,'before',X'00FF',123456789012345678.123456,0.1,'{\"k\": 1}','2024-01-01 12:30:00.123456'),
  (3,'é',2,NULL,X'',-1.500000,0.25,'{}','2024-01-01 12:30:00.123456');";
const SOURCE_DELTA: &str = "
DELETE FROM child WHERE id=3;
DELETE FROM parent WHERE code='é';
INSERT INTO parent VALUES ('B', 9);
INSERT INTO child VALUES
  (1,'B',9,'',X'DEADBEEF',10.125000,0.5,'{\"a\": [null, 2]}','2024-01-02 12:30:00.234567');
UPDATE child SET note=CONVERT(X'4f27486172615c' USING utf8mb4),
  profile='{\"k\": 2}', updated_at=updated_at WHERE id=2;";

static DATABASE_ID: AtomicUsize = AtomicUsize::new(0);

async fn admin(url: &str) -> Conn {
    let url = url.replacen("mariadb://", "mysql://", 1);
    let opts = Opts::from_url(&format!("{url}?prefer_socket=false")).expect("test server URL");
    Conn::new(opts).await.expect("server admin connection")
}

async fn database(server: &str) -> (String, String) {
    let name = format!("trueup_test_{}_{}", std::process::id(), DATABASE_ID.fetch_add(1, Ordering::Relaxed));
    let mut conn = admin(server).await;
    conn.query_drop(format!("CREATE DATABASE {name} CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci"))
        .await
        .expect("create isolated fixture database");
    conn.query_drop(format!("USE {name}")).await.expect("use fixture database");
    conn.query_drop("SET time_zone='+00:00'").await.expect("UTC fixture");
    conn.query_drop(SCHEMA).await.expect("schema");
    conn.query_drop(BASE_ROWS).await.expect("seed");
    (name.clone(), format!("{server}/{name}"))
}

async fn command(url: &str, sql: &str) {
    admin(url).await.query_drop(sql).await.expect("fixture SQL");
}

fn servers() -> Vec<String> {
    ["TRUEUP_TEST_MYSQL", "TRUEUP_TEST_MARIADB"].into_iter().filter_map(|key| std::env::var(key).ok()).collect()
}

#[tokio::test]
async fn mysql_family_round_trip_and_guard_rollback() {
    let servers = servers();
    for (index, source_server) in servers.iter().enumerate() {
        let target_server = &servers[(index + 1) % servers.len()];
        let (source_db, source_url) = database(source_server).await;
        let (target_db, target_url) = database(target_server).await;
        command(&source_url, SOURCE_DELTA).await;
        let mut source = Connection::open(&source_url).await.expect("source");
        let mut target = Connection::open(&target_url).await.expect("target");
        let options = DiffOptions { plan: true, ..Default::default() };
        let outcome = diff(&mut source, &mut target, &options).await.expect("diff");
        assert_eq!(outcome.report.totals.changed, 1);
        assert_eq!(outcome.report.totals.only_in_source, 2);
        assert_eq!(outcome.report.totals.only_in_target, 2);
        let plan = outcome.plan.expect("plan");
        assert_eq!(plan.steps.len(), 5);
        let catalog = target.catalog(&[]).await.expect("catalog");
        let child = catalog.find(&TableName::new(None, "child")).expect("child");
        assert_eq!(child.foreign_keys[0].columns, ["code", "region"]);
        assert_eq!(child.foreign_keys[0].ref_columns, ["code", "region"]);
        assert!(child.unique.iter().any(|key| key == &["id", "region"]));

        // A case-only edit passes the server's normal case-insensitive equality.
        command(&target_url, "UPDATE child SET note='BEFORE', updated_at=updated_at WHERE id=2").await;
        let error = apply(&plan, &mut target, ApplyOptions::default()).await.expect_err("stale plan");
        assert!(matches!(error, EngineError::Connect(ConnectError::Guard { actual: 0, .. })));
        let count: Option<u64> =
            admin(&target_url).await.query_first("SELECT COUNT(*) FROM parent WHERE code='B'").await.expect("query");
        assert_eq!(count, Some(0), "earlier parent insert must roll back");

        command(&target_url, "UPDATE child SET note='before', updated_at=updated_at WHERE id=2").await;
        command(&target_url, "ALTER TABLE child ADD COLUMN extra INT NULL").await;
        let error = apply(&plan, &mut target, ApplyOptions::default()).await.expect_err("schema drift");
        assert!(error.to_string().contains("every writable target column"));
        command(&target_url, "ALTER TABLE child DROP COLUMN extra").await;
        command(&target_url, "CREATE TRIGGER child_observer BEFORE UPDATE ON child FOR EACH ROW SET NEW.id=OLD.id")
            .await;
        let error = apply(&plan, &mut target, ApplyOptions::default()).await.expect_err("trigger-bearing target");
        assert!(error.to_string().contains("does not support triggers"));
        command(&target_url, "DROP TRIGGER child_observer").await;
        assert_eq!(apply(&plan, &mut target, ApplyOptions::default()).await.expect("apply").rows, 5);
        let synced = diff(&mut source, &mut target, &DiffOptions::default()).await.expect("re-diff");
        assert!(!synced.report.has_differences(), "{}", synced.report.to_text());
        apply(&plan.inverse(), &mut target, ApplyOptions::default()).await.expect("undo");
        let undone = diff(&mut source, &mut target, &options).await.expect("undo diff");
        assert_eq!(undone.report.totals, outcome.report.totals);
        assert_eq!(undone.plan.expect("restored plan").tables, plan.tables);

        drop(source);
        drop(target);
        command(source_server, &format!("DROP DATABASE {source_db}")).await;
        command(target_server, &format!("DROP DATABASE {target_db}")).await;
    }
}

#[tokio::test]
async fn mysql_family_snapshot_and_sqlite_comparison() {
    for server in servers() {
        let (name, url) = database(&server).await;
        let mut source = Connection::open(&url).await.expect("source");
        let catalog = source.catalog(&[]).await.expect("catalog");
        let parent = catalog.find(&TableName::new(None, "parent")).expect("parent");
        let columns = ["code".into(), "region".into()];
        source.begin_snapshot().await.expect("snapshot");
        command(&url, "INSERT INTO parent VALUES ('fresh', 42)").await;
        let rows: Vec<_> = source
            .scan(parent, &columns, 2, &trueup_connect::KeyRange::all())
            .await
            .expect("scan")
            .try_collect()
            .await
            .expect("rows");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], [Value::Text("Z".into()), Value::Int(1)]);
        assert_eq!(rows[1], [Value::Text("a".into()), Value::Int(1)]);
        source.end_snapshot().await.expect("end");

        let tmp = tempfile::tempdir().expect("temp dir");
        let path = tmp.path().join("parent.db");
        rusqlite::Connection::open(&path)
            .expect("SQLite fixture")
            .execute_batch("CREATE TABLE parent (code TEXT, region INTEGER, PRIMARY KEY(code, region));")
            .expect("SQLite schema");
        let mut sqlite = Connection::open(&format!("sqlite://{}", path.display())).await.expect("SQLite target");
        let options = DiffOptions { tables: vec![TableName::new(None, "parent")], plan: true, ..Default::default() };
        let plan = diff(&mut source, &mut sqlite, &options).await.expect("cross-engine diff").plan.expect("plan");
        assert_eq!(apply(&plan, &mut sqlite, ApplyOptions::default()).await.expect("copy to SQLite").rows, 4);
        assert!(!diff(&mut source, &mut sqlite, &options).await.expect("re-diff").report.has_differences());
        command(&url, "INSERT INTO parent VALUES ('other', 43)").await;
        let reverse = diff(&mut sqlite, &mut source, &options).await.expect("reverse diff").plan.expect("plan");
        assert_eq!(apply(&reverse, &mut source, ApplyOptions::default()).await.expect("delete on MySQL").rows, 1);
        assert!(!diff(&mut sqlite, &mut source, &options).await.expect("reverse re-diff").report.has_differences());

        drop(source);
        command(&server, &format!("DROP DATABASE {name}")).await;
    }
}

#[tokio::test]
async fn mysql_family_native_types_and_lossy_writes() {
    for server in servers() {
        let (name, url) = database(&server).await;
        command(
            &url,
            "CREATE TABLE typed (
               id BIGINT UNSIGNED PRIMARY KEY, d DATE, t TIME(6), dt DATETIME(6)
             );
             INSERT INTO typed VALUES (18446744073709551615,'2024-02-29','23:59:59.123456',
                                       '2024-02-29 01:02:03.456789');
             CREATE TABLE amounts (id INT PRIMARY KEY, amount DECIMAL(4,1));
             INSERT INTO amounts VALUES (1, 1.0);",
        )
        .await;
        let mut mysql = Connection::open(&url).await.expect("MySQL target");
        let catalog = mysql.catalog(&[]).await.expect("catalog");
        let typed = catalog.find(&TableName::new(None, "typed")).expect("typed");
        mysql.begin_snapshot().await.expect("snapshot");
        let columns = ["id".into(), "d".into(), "t".into(), "dt".into()];
        let rows: Vec<_> = mysql
            .scan(typed, &columns, 1, &trueup_connect::KeyRange::all())
            .await
            .expect("scan")
            .try_collect()
            .await
            .expect("rows");
        assert_eq!(rows[0][0], Value::Int(u64::MAX.into()));
        assert_eq!(rows[0][1].to_string(), "2024-02-29");
        assert_eq!(rows[0][2].to_string(), "23:59:59.123456");
        assert_eq!(rows[0][3].to_string(), "2024-02-29 01:02:03.456789");
        mysql.end_snapshot().await.expect("end");

        if server.starts_with("mariadb://") {
            command(
                &url,
                "ALTER TABLE typed ADD COLUMN token UUID;
                           UPDATE typed SET token='12345678-1234-5678-1234-567812345678';",
            )
            .await;
            let catalog = mysql.catalog(&[]).await.expect("catalog");
            let typed = catalog.find(&TableName::new(None, "typed")).expect("typed");
            mysql.begin_snapshot().await.expect("snapshot");
            let columns = ["id".into(), "token".into()];
            let rows: Vec<_> = mysql
                .scan(typed, &columns, 1, &trueup_connect::KeyRange::all())
                .await
                .expect("scan")
                .try_collect()
                .await
                .expect("rows");
            assert!(matches!(rows[0][1], Value::Uuid(_)));
            assert_eq!(rows[0][1].to_string(), "12345678-1234-5678-1234-567812345678");
            mysql.end_snapshot().await.expect("end");
        } else {
            command(
                &url,
                "CREATE TABLE functional_key (
                a INT NOT NULL, b INT NOT NULL, UNIQUE KEY expr_key (a, ((b + 1)))
            )",
            )
            .await;
            let catalog = mysql.catalog(&[]).await.expect("catalog");
            let functional = catalog.find(&TableName::new(None, "functional_key")).expect("functional key");
            assert!(functional.unique.is_empty(), "a alone is not a unique key");
        }

        let tmp = tempfile::tempdir().expect("temp dir");
        let path = tmp.path().join("amounts.db");
        rusqlite::Connection::open(&path)
            .expect("SQLite fixture")
            .execute_batch(
                "CREATE TABLE amounts (id INTEGER PRIMARY KEY, amount DECIMAL(4,2));
                            INSERT INTO amounts VALUES (1, 1.23), (2, 0.5);",
            )
            .expect("SQLite schema");
        let mut sqlite = Connection::open(&format!("sqlite://{}", path.display())).await.expect("SQLite source");
        let options = DiffOptions { tables: vec![TableName::new(None, "amounts")], plan: true, ..Default::default() };
        let plan = diff(&mut sqlite, &mut mysql, &options).await.expect("diff").plan.expect("plan");
        let error = apply(&plan, &mut mysql, ApplyOptions::default()).await.expect_err("lossy write");
        assert!(error.to_string().contains("rolled back"));
        let rows: Vec<(u64, String)> =
            admin(&url).await.query("SELECT id, CAST(amount AS CHAR) FROM amounts").await.expect("query");
        assert_eq!(rows, [(1, "1.0".to_owned())], "the preceding insert must roll back");

        drop(mysql);
        command(&server, &format!("DROP DATABASE {name}")).await;
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn mysql_family_and_postgres_round_trip() {
    let Ok(pg_url) = std::env::var("TRUEUP_TEST_PG") else { return };
    for server in servers() {
        let (name, url) = database(&server).await;
        let (admin, task) = tokio_postgres::connect(&format!("{pg_url}/postgres"), tokio_postgres::NoTls)
            .await
            .expect("PostgreSQL admin connection");
        tokio::spawn(task);
        admin.batch_execute(&format!("CREATE DATABASE {name}")).await.expect("PostgreSQL fixture database");
        let pg_url = format!("{pg_url}/{name}");
        let (client, task) = tokio_postgres::connect(&pg_url, tokio_postgres::NoTls).await.expect("fixture connection");
        tokio::spawn(task);
        client
            .batch_execute(
                "CREATE TABLE parent (code VARCHAR(24) NOT NULL, region INT NOT NULL, PRIMARY KEY (code, region));
             INSERT INTO parent VALUES ('B', 9);",
            )
            .await
            .expect("PostgreSQL fixture");
        drop(client);

        let mut mysql = Connection::open(&url).await.expect("MySQL-family connection");
        let mut postgres = Connection::open(&pg_url).await.expect("PostgreSQL connection");
        let options = DiffOptions { tables: vec![TableName::new(None, "parent")], plan: true, ..Default::default() };
        let forward = diff(&mut mysql, &mut postgres, &options).await.expect("PG diff").plan.expect("plan");
        assert_eq!(apply(&forward, &mut postgres, ApplyOptions::default()).await.expect("PG apply").rows, 4);
        assert!(!diff(&mut mysql, &mut postgres, &options).await.expect("PG re-diff").report.has_differences());
        apply(&forward.inverse(), &mut postgres, ApplyOptions::default()).await.expect("PG inverse");

        command(&url, "DELETE FROM child").await;
        let reverse = diff(&mut postgres, &mut mysql, &options).await.expect("MySQL diff").plan.expect("plan");
        assert_eq!(apply(&reverse, &mut mysql, ApplyOptions::default()).await.expect("MySQL apply").rows, 4);
        assert!(!diff(&mut postgres, &mut mysql, &options).await.expect("MySQL re-diff").report.has_differences());
        apply(&reverse.inverse(), &mut mysql, ApplyOptions::default()).await.expect("MySQL inverse");

        drop(mysql);
        drop(postgres);
        admin.batch_execute(&format!("DROP DATABASE {name} WITH (FORCE)")).await.expect("drop PostgreSQL fixture");
        command(&server, &format!("DROP DATABASE {name}")).await;
    }
}

#[tokio::test]
async fn catalog_records_declared_types() {
    for server in servers() {
        let (_, url) = database(&server).await;
        let mut c = Connection::open(&url).await.expect("open");
        let catalog = c.catalog(&[]).await.expect("catalog");
        let child = catalog.find(&TableName::new(None, "child")).expect("child");
        let declared = |name: &str| child.column(name).expect(name).declared_type.clone();
        assert_eq!(declared("note").as_deref(), Some("varchar(80)"), "{server}");
        assert_eq!(declared("balance").as_deref(), Some("decimal(24,6)"), "{server}");
        assert_eq!(declared("updated_at").as_deref(), Some("timestamp(6)"), "{server}");
        // Display widths (MariaDB's bigint(20)) carry nothing.
        assert_eq!(declared("id"), None, "{server}");
        assert_eq!(child.column("note").expect("note").type_name, "varchar", "type_name stays bare");
    }
}
