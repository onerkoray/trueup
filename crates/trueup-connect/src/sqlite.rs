//! SQLite adapter (rusqlite, bundled SQLite).
//!
//! rusqlite is synchronous, so every call runs on tokio's blocking pool and
//! scans stream batches back through a bounded channel (backpressure keeps
//! memory flat on large tables).

use std::sync::{Arc, Mutex, MutexGuard};

use futures_util::StreamExt;
use rusqlite::functions::FunctionFlags;
use rusqlite::types::ValueRef;
use trueup_core::fingerprint::row_digest64;
use trueup_core::normalize::{ColumnRule, prepare};
use trueup_core::{Catalog, Column, ForeignKey, LogicalType, Profile, Table, TableName, Value};
use trueup_sql::fingerprint::{
    FpColumn, KeyColumn, KeyRange, SQLITE_FUNCTION, boundary_query, count_query, segment_query,
};
use trueup_sql::{Dialect, Statement};

use crate::{BucketRow, ConnectError, ExecReport, Result, RowStream, guard_error, key_columns, range_filter};

#[cfg(not(target_family = "wasm"))]
const BATCH: usize = 1024;

#[derive(Debug)]
pub struct SqliteConnection {
    conn: Arc<Mutex<rusqlite::Connection>>,
    pub(crate) display: String,
    in_snapshot: bool,
}

/// Accepts `sqlite://path`, `sqlite:path`, `sqlite::memory:` and bare paths
/// ending in `.db`, `.sqlite` or `.sqlite3`.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub fn path_from_url(url: &str) -> Option<String> {
    if let Some(p) = url.strip_prefix("sqlite://").or_else(|| url.strip_prefix("sqlite:")) {
        return Some(p.to_owned());
    }
    let lower = url.to_ascii_lowercase();
    [".db", ".sqlite", ".sqlite3"].iter().any(|ext| lower.ends_with(ext)).then(|| url.to_owned())
}

fn lock(conn: &Mutex<rusqlite::Connection>) -> MutexGuard<'_, rusqlite::Connection> {
    // A poisoned lock only means another task panicked mid-call; the
    // connection itself is still usable (SQLite rolls back on its own).
    conn.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(not(target_family = "wasm"))]
async fn blocking<T: Send + 'static>(
    conn: &Arc<Mutex<rusqlite::Connection>>,
    f: impl FnOnce(&mut rusqlite::Connection) -> Result<T> + Send + 'static,
) -> Result<T> {
    let conn = Arc::clone(conn);
    tokio::task::spawn_blocking(move || f(&mut lock(&conn))).await.map_err(|e| ConnectError::Task(e.to_string()))?
}

/// In the browser there is one thread and SQLite runs in memory: call directly.
#[cfg(target_family = "wasm")]
#[allow(clippy::unused_async)]
async fn blocking<T: Send + 'static>(
    conn: &Arc<Mutex<rusqlite::Connection>>,
    f: impl FnOnce(&mut rusqlite::Connection) -> Result<T> + Send + 'static,
) -> Result<T> {
    f(&mut lock(conn))
}

impl SqliteConnection {
    #[cfg(not(target_family = "wasm"))]
    pub async fn open(path: &str, url: &str) -> Result<Self> {
        let path = path.to_owned();
        let conn = tokio::task::spawn_blocking(move || {
            if path == ":memory:" { rusqlite::Connection::open_in_memory() } else { rusqlite::Connection::open(path) }
        })
        .await
        .map_err(|e| ConnectError::Task(e.to_string()))??;
        Ok(Self { conn: Arc::new(Mutex::new(conn)), display: url.to_owned(), in_snapshot: false })
    }

    /// An in-memory database holding a copy of `bytes` (a SQLite file).
    pub fn from_bytes(bytes: &[u8], label: &str) -> Result<Self> {
        let mut conn = rusqlite::Connection::open_in_memory()?;
        conn.deserialize_read_exact(rusqlite::MAIN_DB, bytes, bytes.len(), false)?;
        Ok(Self { conn: Arc::new(Mutex::new(conn)), display: label.to_owned(), in_snapshot: false })
    }

    /// The database as SQLite file bytes.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        Ok(lock(&self.conn).serialize(rusqlite::MAIN_DB)?.to_vec())
    }

    pub async fn catalog(&mut self) -> Result<Catalog> {
        blocking(&self.conn, |c| read_catalog(c).map_err(ConnectError::from)).await
    }

    pub async fn begin_snapshot(&mut self) -> Result<()> {
        if !self.in_snapshot {
            blocking(&self.conn, |c| Ok(c.execute_batch("BEGIN DEFERRED")?)).await?;
            self.in_snapshot = true;
        }
        Ok(())
    }

    pub async fn end_snapshot(&mut self) -> Result<()> {
        if self.in_snapshot {
            blocking(&self.conn, |c| Ok(c.execute_batch("COMMIT")?)).await?;
            self.in_snapshot = false;
        }
        Ok(())
    }

    pub async fn scan<'a>(
        &'a mut self,
        table: &Table,
        columns: &[String],
        key_len: usize,
        range: &KeyRange,
    ) -> Result<RowStream<'a>> {
        let d = Dialect::Sqlite;
        let select: Vec<String> = columns.iter().map(|c| d.ident(c)).collect();
        let order: Vec<String> = columns[..key_len].iter().map(|c| format!("{} COLLATE BINARY", d.ident(c))).collect();
        let filter = range_filter(d, table, &columns[..key_len], range)?;
        let sql =
            format!("SELECT {} FROM {}{filter} ORDER BY {}", select.join(", "), d.table(&table.name), order.join(", "));
        Ok(rows_stream(&self.conn, sql, columns.len()))
    }

    /// Registers `trueup_fp` with the column rules of this query, so SQLite
    /// computes fingerprints with the Rust reference implementation itself.
    pub async fn fingerprints(
        &mut self,
        table: &Table,
        columns: &[FpColumn<'_>],
        keys: &[KeyColumn<'_>],
        range: &KeyRange,
        bounds: &[Vec<Value>],
        profile: &Profile,
    ) -> Result<Option<Vec<BucketRow>>> {
        let d = Dialect::Sqlite;
        let Some(sql) = segment_query(d, &d.table(&table.name), columns, keys, range, bounds, profile) else {
            return Ok(None);
        };
        let rules: Vec<ColumnRule> = columns.iter().map(|c| c.rule).collect();
        let profile = profile.clone();
        blocking(&self.conn, move |c| {
            let arity = i32::try_from(rules.len()).map_err(|_| ConnectError::Unsupported("too many columns".into()))?;
            c.create_scalar_function(
                SQLITE_FUNCTION,
                arity,
                FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
                move |ctx| {
                    let mut prepared = Vec::with_capacity(rules.len());
                    for (i, rule) in rules.iter().enumerate() {
                        prepared.push(prepare(&from_ref(ctx.get_raw(i)), rule, &profile).value);
                    }
                    // Unfingerprintable values cannot occur (rules were checked),
                    // but if one does, a NULL digest makes the segment mismatch.
                    Ok(row_digest64(&prepared).map(|d| d as i64))
                },
            )?;
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<BucketRow>>>()?;
            Ok(Some(rows))
        })
        .await
    }

    pub async fn count(&mut self, table: &Table, keys: &[KeyColumn<'_>], range: &KeyRange) -> Result<String> {
        let d = Dialect::Sqlite;
        let sql = count_query(d, &d.table(&table.name), keys, range);
        blocking(&self.conn, move |c| Ok(c.query_row(&sql, [], |r| r.get(0))?)).await
    }

    pub async fn value_counts(&mut self, table: &Table, col: &Column, limit: usize) -> Result<Vec<(Value, u64)>> {
        let d = Dialect::Sqlite;
        let ident = d.ident(&col.name);
        let sql = format!(
            "SELECT {ident}, count(*) FROM {} GROUP BY {ident} COLLATE BINARY ORDER BY 2 DESC LIMIT {limit}",
            d.table(&table.name)
        );
        blocking(&self.conn, move |c| {
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt
                .query_map([], |r| Ok((from_ref(r.get_ref(0)?), r.get::<_, i64>(1)?.max(0) as u64)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn boundaries(
        &mut self,
        table: &Table,
        keys: &[String],
        range: &KeyRange,
        step: u64,
    ) -> Result<Vec<Vec<Value>>> {
        let d = Dialect::Sqlite;
        let key_cols = key_columns(table, keys)?;
        let select: Vec<String> = key_cols.iter().map(|k| d.ident(k.name)).collect();
        let inner = boundary_query(d, &d.table(&table.name), &key_cols, range, step);
        let sql = format!("SELECT {} FROM ({inner}) AS bq ORDER BY trueup_rn", select.join(", "));
        let width = select.len();
        blocking(&self.conn, move |c| {
            let mut stmt = c.prepare(&sql)?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((0..width).map(|i| r.get_ref(i).map(from_ref)).collect::<rusqlite::Result<Vec<_>>>()?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn execute(&mut self, prologue: &[String], statements: &[Statement]) -> Result<ExecReport> {
        self.end_snapshot().await?;
        let prologue = prologue.to_vec();
        let statements = statements.to_vec();
        blocking(&self.conn, move |c| {
            // foreign_keys cannot change inside a transaction.
            for p in prologue.iter().filter(|p| p.contains("foreign_keys = ON")) {
                c.execute_batch(p)?;
            }
            let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            for p in prologue.iter().filter(|p| !p.contains("foreign_keys = ON")) {
                tx.execute_batch(p)?;
            }
            let mut report = ExecReport::default();
            for st in &statements {
                let affected = tx.execute(&st.sql, [])? as u64;
                if affected != st.expected_rows {
                    return Err(guard_error(st, affected)); // tx dropped → rollback
                }
                report.statements += 1;
                report.rows += affected;
            }
            // Deferred foreign keys are checked here; a violation fails the
            // commit and rolls back.
            tx.commit()?;
            Ok(report)
        })
        .await
    }
}

#[cfg(not(target_family = "wasm"))]
fn rows_stream(conn: &Arc<Mutex<rusqlite::Connection>>, sql: String, width: usize) -> RowStream<'static> {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<Vec<Value>>>>(4);
    let conn = Arc::clone(conn);
    tokio::task::spawn_blocking(move || {
        let guard = lock(&conn);
        let run = || -> Result<()> {
            let mut stmt = guard.prepare(&sql)?;
            let mut rows = stmt.query([])?;
            let mut batch = Vec::with_capacity(BATCH);
            while let Some(row) = rows.next()? {
                let mut out = Vec::with_capacity(width);
                for i in 0..width {
                    out.push(from_ref(row.get_ref(i)?));
                }
                batch.push(out);
                if batch.len() == BATCH && tx.blocking_send(Ok(std::mem::take(&mut batch))).is_err() {
                    return Ok(()); // receiver dropped: diff aborted
                }
            }
            if !batch.is_empty() {
                let _ = tx.blocking_send(Ok(batch));
            }
            Ok(())
        };
        if let Err(e) = run() {
            let _ = tx.blocking_send(Err(e));
        }
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) })
        .flat_map(|batch| match batch {
            Ok(rows) => futures_util::stream::iter(rows.into_iter().map(Ok).collect::<Vec<_>>()),
            Err(e) => futures_util::stream::iter(vec![Err(e)]),
        });
    stream.boxed()
}

/// In the browser the rows are read in one go: there is no thread to stream from.
#[cfg(target_family = "wasm")]
fn rows_stream(conn: &Arc<Mutex<rusqlite::Connection>>, sql: String, width: usize) -> RowStream<'static> {
    let read = || -> Result<Vec<Result<Vec<Value>>>> {
        let guard = lock(conn);
        let mut stmt = guard.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        let mut all = Vec::new();
        while let Some(row) = rows.next()? {
            let mut out = Vec::with_capacity(width);
            for i in 0..width {
                out.push(from_ref(row.get_ref(i)?));
            }
            all.push(Ok(out));
        }
        Ok(all)
    };
    let rows = read().unwrap_or_else(|e| vec![Err(e)]);
    futures_util::stream::iter(rows).boxed()
}

fn from_ref(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Int(i.into()),
        ValueRef::Real(x) => Value::Float(x),
        ValueRef::Text(t) => Value::Text(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::Bytes(b.to_vec()),
    }
}

/// Maps a declared column type to a logical type, following SQLite's
/// affinity rules refined by common type names.
fn logical_type(declared: &str) -> LogicalType {
    let t = declared.to_ascii_uppercase();
    let has = |s: &str| t.contains(s);
    if t.is_empty() {
        LogicalType::Other
    } else if has("BOOL") {
        LogicalType::Bool
    } else if has("TIMESTAMPTZ") || has("WITH TIME ZONE") {
        LogicalType::TimestampTz
    } else if has("DATETIME") || has("TIMESTAMP") {
        LogicalType::Timestamp
    } else if has("DATE") {
        LogicalType::Date
    } else if has("TIME") {
        LogicalType::Time
    } else if has("UUID") {
        LogicalType::Uuid
    } else if has("JSON") {
        LogicalType::Json
    } else if has("INT") {
        LogicalType::Int
    } else if has("CHAR") || has("CLOB") || has("TEXT") {
        LogicalType::Text
    } else if has("BLOB") {
        LogicalType::Bytes
    } else if has("REAL") || has("FLOA") || has("DOUB") {
        LogicalType::Float
    } else if has("DEC") || has("NUMERIC") {
        LogicalType::Decimal
    } else {
        LogicalType::Other
    }
}

fn read_catalog(c: &rusqlite::Connection) -> rusqlite::Result<Catalog> {
    let names: Vec<String> = c
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut tables = Vec::with_capacity(names.len());
    for name in names {
        let quoted = Dialect::Sqlite.ident(&name);
        // table_xinfo also reports generated columns (hidden 2 or 3).
        let mut pk: Vec<(i64, String)> = Vec::new();
        let mut columns = Vec::new();
        let mut stmt = c.prepare(&format!("PRAGMA table_xinfo({quoted})"))?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let col: String = r.get(1)?;
            let declared: String = r.get::<_, Option<String>>(2)?.unwrap_or_default();
            let notnull: bool = r.get(3)?;
            let pk_pos: i64 = r.get(5)?;
            let hidden: i64 = r.get(6)?;
            if hidden == 1 {
                continue; // virtual-table hidden column
            }
            if pk_pos > 0 {
                pk.push((pk_pos, col.clone()));
            }
            columns.push(Column {
                name: col,
                logical: logical_type(&declared),
                type_name: declared,
                nullable: !notnull && pk_pos == 0,
                fixed_char: false, // SQLite never pads CHAR(n)
                generated: hidden == 2 || hidden == 3,
                identity_always: false,
                // The declared type is already the type name.
                declared_type: None,
            });
        }
        pk.sort();
        let mut foreign_keys: Vec<ForeignKey> = Vec::new();
        let mut stmt = c.prepare(&format!("PRAGMA foreign_key_list({quoted})"))?;
        let mut rows = stmt.query([])?;
        let mut current: Option<(i64, ForeignKey)> = None;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let ref_table: String = r.get(2)?;
            let from: String = r.get(3)?;
            let to: Option<String> = r.get(4)?;
            if current.as_ref().is_none_or(|(cid, _)| *cid != id) {
                if let Some((_, fk)) = current.take() {
                    foreign_keys.push(fk);
                }
                current = Some((
                    id,
                    ForeignKey {
                        name: format!("{name}_fk{id}"),
                        columns: vec![],
                        ref_table: TableName::new(None, &ref_table),
                        ref_columns: vec![],
                        // `PRAGMA defer_foreign_keys` can defer any SQLite FK.
                        deferrable: true,
                    },
                ));
            }
            if let Some((_, fk)) = current.as_mut() {
                fk.columns.push(from);
                fk.ref_columns.push(to.unwrap_or_default());
            }
        }
        if let Some((_, fk)) = current.take() {
            foreign_keys.push(fk);
        }
        // Unique constraints and unique indexes; partial and expression
        // indexes are skipped (they do not constrain plain column values).
        let mut unique = Vec::new();
        let indexes: Vec<(String, bool, String, bool)> = c
            .prepare(&format!("PRAGMA index_list({quoted})"))?
            .query_map([], |r| Ok((r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (index, is_unique, origin, partial) in indexes {
            if !is_unique || partial || origin == "pk" {
                continue;
            }
            let cols: Vec<Option<String>> = c
                .prepare(&format!("PRAGMA index_info({})", Dialect::Sqlite.ident(&index)))?
                .query_map([], |r| r.get(2))?
                .collect::<rusqlite::Result<_>>()?;
            if let Some(cols) = cols.into_iter().collect::<Option<Vec<String>>>() {
                unique.push(cols);
            }
        }
        tables.push(Table {
            name: TableName::new(None, &name),
            columns,
            primary_key: pk.into_iter().map(|(_, n)| n).collect(),
            foreign_keys,
            unique,
        });
    }
    // A foreign key without target columns references the parent's PK.
    let pks: Vec<(String, Vec<String>)> = tables.iter().map(|t| (t.name.name.clone(), t.primary_key.clone())).collect();
    for t in &mut tables {
        for fk in &mut t.foreign_keys {
            if fk.ref_columns.iter().any(String::is_empty)
                && let Some((_, pk)) = pks.iter().find(|(n, _)| *n == fk.ref_table.name)
            {
                fk.ref_columns = pk.clone();
            }
        }
    }
    Ok(Catalog { tables })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_types() {
        assert_eq!(logical_type("INTEGER"), LogicalType::Int);
        assert_eq!(logical_type("VARCHAR(20)"), LogicalType::Text);
        assert_eq!(logical_type("DATETIME"), LogicalType::Timestamp);
        assert_eq!(logical_type("BOOLEAN"), LogicalType::Bool);
        assert_eq!(logical_type("DECIMAL(10,2)"), LogicalType::Decimal);
        assert_eq!(logical_type(""), LogicalType::Other);
    }

    #[test]
    fn urls() {
        assert_eq!(path_from_url("sqlite://a.db").as_deref(), Some("a.db"));
        assert_eq!(path_from_url("sqlite::memory:").as_deref(), Some(":memory:"));
        assert_eq!(path_from_url("/tmp/x.sqlite3").as_deref(), Some("/tmp/x.sqlite3"));
        assert_eq!(path_from_url("postgres://h/db"), None);
    }

    #[tokio::test]
    async fn catalog_scan_and_guarded_execute() {
        let mut conn = SqliteConnection::open(":memory:", "sqlite::memory:").await.expect("open");
        blocking(&conn.conn, |c| {
            Ok(c.execute_batch(
                "CREATE TABLE parent (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
                 CREATE TABLE child (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent, at DATETIME);
                 INSERT INTO parent VALUES (2, 'b'), (1, 'a');
                 INSERT INTO child VALUES (10, 1, '2024-01-01 00:00:00');",
            )?)
        })
        .await
        .expect("setup");
        let cat = conn.catalog().await.expect("catalog");
        let child = cat.find(&TableName::new(None, "child")).expect("child").clone();
        assert_eq!(child.foreign_keys[0].ref_columns, ["id"]);
        assert_eq!(child.column("at").map(|c| c.logical), Some(LogicalType::Timestamp));

        let parent = cat.find(&TableName::new(None, "parent")).expect("parent").clone();
        conn.begin_snapshot().await.expect("snapshot");
        let rows: Vec<Vec<Value>> = conn
            .scan(&parent, &["id".into(), "name".into()], 1, &KeyRange::all())
            .await
            .expect("scan")
            .map(|r| r.expect("row"))
            .collect()
            .await;
        assert_eq!(rows[0], vec![Value::Int(1), Value::Text("a".into())]);

        let bad = Statement {
            sql: "DELETE FROM parent WHERE id = 99".into(),
            expected_rows: 1,
            kind: trueup_sql::StepKind::Delete,
            table: parent.name.clone(),
            verify: None,
        };
        let err = conn.execute(&[], &[bad]).await.expect_err("guard must fail");
        assert!(matches!(err, ConnectError::Guard { actual: 0, .. }));
    }
}
