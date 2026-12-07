//! # trueup-connect
//!
//! Engine adapters. Each adapter can
//!
//! 1. introspect a [`Catalog`],
//! 2. open a read-only, snapshot-consistent session,
//! 3. stream a table's rows sorted by key under a **binary collation**
//!    (ARCHITECTURE.md §6), and
//! 4. execute rendered plan statements in one transaction, checking that each
//!    affects exactly the expected number of rows.
//!
//! Dispatch is a closed enum rather than a trait object: the set of engines
//! is known, and enum dispatch keeps the async code free of boxing.

#[cfg(feature = "mysql")]
mod mysql;
#[cfg(feature = "postgres")]
mod postgres;
#[cfg(feature = "sqlite")]
mod sqlite;
#[cfg(feature = "sqlserver")]
mod sqlserver;

use futures_util::stream::BoxStream;
use trueup_core::fingerprint::SegmentFingerprint;
use trueup_core::{Catalog, Profile, Table, Value};
use trueup_plan::{Plan, TablePlan};
pub use trueup_sql::fingerprint::{FpColumn, KeyColumn, KeyRange};
use trueup_sql::{Dialect, Statement, prologue, render_plan};

/// Errors from engine adapters.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error(
        "unsupported connection string {0:?} (expected postgres://…, sqlite://…, mysql://…, mariadb://… or sqlserver://…)"
    )]
    Url(String),
    #[error("{0}")]
    Unsupported(String),
    #[cfg(feature = "postgres")]
    #[error("PostgreSQL: {0}")]
    Postgres(#[from] tokio_postgres::Error),
    #[cfg(feature = "mysql")]
    #[error("MySQL/MariaDB: {0}")]
    Mysql(#[from] mysql_async::Error),
    #[cfg(feature = "sqlite")]
    #[error("SQLite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error(
        "guard failed on {table}: {kind} affected {actual} row(s), expected {expected}. \
         The target changed after the diff (or a cascade touched it); nothing was committed.\n{sql}"
    )]
    Guard { table: String, kind: String, expected: u64, actual: u64, sql: String },
    #[error("background task failed: {0}")]
    Task(String),
}

pub type Result<T, E = ConnectError> = std::result::Result<T, E>;

/// A sorted stream of raw rows.
pub type RowStream<'a> = BoxStream<'a, Result<Vec<Value>>>;

/// What [`Connection::execute`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExecReport {
    pub statements: u64,
    pub rows: u64,
}

/// An open connection to one database.
#[derive(Debug)]
pub enum Connection {
    #[cfg(feature = "mysql")]
    Mysql(Box<mysql::MysqlConnection>),
    #[cfg(feature = "postgres")]
    Postgres(postgres::PgConnection),
    #[cfg(feature = "sqlite")]
    Sqlite(sqlite::SqliteConnection),
    #[cfg(feature = "sqlserver")]
    SqlServer(Box<sqlserver::SqlServerConnection>),
}

/// Strips the password from a URL for display, logs and plan files.
pub fn redact(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let (authority, tail) = match rest.find(['/', '?']) {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let authority = match authority.rsplit_once('@') {
        Some((userinfo, host)) => match userinfo.split_once(':') {
            Some((user, _)) => format!("{user}:***@{host}"),
            None => format!("{userinfo}@{host}"),
        },
        None => authority.to_owned(),
    };
    let tail = redact_query(tail);
    format!("{scheme}://{authority}{tail}")
}

fn redact_query(tail: &str) -> String {
    let Some((path, query)) = tail.split_once('?') else {
        return tail.to_owned();
    };
    let parts: Vec<String> = query
        .split('&')
        .map(|kv| match kv.split_once('=') {
            Some((k, _)) if k.eq_ignore_ascii_case("password") => format!("{k}=***"),
            _ => kv.to_owned(),
        })
        .collect();
    format!("{path}?{}", parts.join("&"))
}

impl Connection {
    /// Opens a connection from a URL: `postgres://…`, `postgresql://…`,
    /// `mysql://…`, `mariadb://…`, `sqlite://path`, `sqlite::memory:` or
    /// a path ending in `.db`/`.sqlite`.
    pub async fn open(url: &str) -> Result<Self> {
        #[cfg(any(feature = "postgres", feature = "sqlserver"))]
        {
            // tiberius enables rustls' aws-lc-rs provider next to ring;
            // with both compiled in, rustls has no implicit default. Use
            // ring everywhere, as the PostgreSQL and MySQL adapters always
            // have. A provider installed by an embedding program wins.
            static PROVIDER: std::sync::Once = std::sync::Once::new();
            // Deprecated only for lacking post-quantum key exchange, which
            // ring never offered here before either.
            #[allow(deprecated)]
            PROVIDER.call_once(|| {
                let _ = rustls::crypto::ring::default_provider().install_default();
            });
        }
        #[cfg(feature = "mysql")]
        if url.starts_with("mysql://") || url.starts_with("mariadb://") {
            return Ok(Connection::Mysql(Box::new(mysql::MysqlConnection::open(url).await?)));
        }
        #[cfg(feature = "postgres")]
        if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            return Ok(Connection::Postgres(postgres::PgConnection::open(url).await?));
        }
        #[cfg(feature = "sqlserver")]
        if url.starts_with("sqlserver://") || url.starts_with("mssql://") {
            return Ok(Connection::SqlServer(Box::new(sqlserver::SqlServerConnection::open(url).await?)));
        }
        #[cfg(all(feature = "sqlite", not(target_family = "wasm")))]
        if let Some(path) = sqlite::path_from_url(url) {
            return Ok(Connection::Sqlite(sqlite::SqliteConnection::open(&path, url).await?));
        }
        Err(ConnectError::Url(redact(url)))
    }

    /// An in-memory SQLite database holding a copy of a SQLite file's bytes
    /// (how the browser build opens dropped files).
    #[cfg(feature = "sqlite")]
    pub fn sqlite_from_bytes(bytes: &[u8], label: &str) -> Result<Self> {
        Ok(Connection::Sqlite(sqlite::SqliteConnection::from_bytes(bytes, label)?))
    }

    /// A SQLite connection's database as file bytes (after an apply).
    pub fn sqlite_bytes(&self) -> Result<Vec<u8>> {
        match self {
            #[cfg(feature = "sqlite")]
            Connection::Sqlite(c) => c.to_bytes(),
            #[allow(unreachable_patterns)]
            _ => Err(ConnectError::Unsupported("only SQLite databases can be exported as a file".into())),
        }
    }

    pub fn engine(&self) -> &'static str {
        match self {
            #[cfg(feature = "mysql")]
            Connection::Mysql(_) => "mysql",
            #[cfg(feature = "postgres")]
            Connection::Postgres(_) => "postgres",
            #[cfg(feature = "sqlite")]
            Connection::Sqlite(_) => "sqlite",
            #[cfg(feature = "sqlserver")]
            Connection::SqlServer(_) => "sqlserver",
        }
    }

    pub fn dialect(&self) -> Dialect {
        match self {
            #[cfg(feature = "mysql")]
            Connection::Mysql(_) => Dialect::Mysql,
            #[cfg(feature = "postgres")]
            Connection::Postgres(_) => Dialect::Postgres,
            #[cfg(feature = "sqlite")]
            Connection::Sqlite(_) => Dialect::Sqlite,
            #[cfg(feature = "sqlserver")]
            Connection::SqlServer(_) => Dialect::SqlServer,
        }
    }

    /// Credential-free description of the endpoint.
    pub fn display(&self) -> String {
        match self {
            #[cfg(feature = "mysql")]
            Connection::Mysql(c) => c.display.clone(),
            #[cfg(feature = "postgres")]
            Connection::Postgres(c) => c.display.clone(),
            #[cfg(feature = "sqlite")]
            Connection::Sqlite(c) => c.display.clone(),
            #[cfg(feature = "sqlserver")]
            Connection::SqlServer(c) => c.display.clone(),
        }
    }

    /// Reads tables, columns, keys and foreign keys. `schemas` limits the
    /// schemas searched. By default PostgreSQL searches all non-system
    /// schemas and MySQL/MariaDB searches the database specified in the URL.
    pub async fn catalog(&mut self, schemas: &[String]) -> Result<Catalog> {
        let _ = schemas; // unused when only SQLite is compiled in
        match self {
            #[cfg(feature = "mysql")]
            Connection::Mysql(c) => c.catalog(schemas).await,
            #[cfg(feature = "postgres")]
            Connection::Postgres(c) => c.catalog(schemas).await,
            #[cfg(feature = "sqlite")]
            Connection::Sqlite(c) => c.catalog().await,
            #[cfg(feature = "sqlserver")]
            Connection::SqlServer(c) => c.catalog(schemas).await,
        }
    }

    /// Starts a read-only transaction; all scans until
    /// [`Connection::end_snapshot`] see the same snapshot.
    pub async fn begin_snapshot(&mut self) -> Result<()> {
        match self {
            #[cfg(feature = "mysql")]
            Connection::Mysql(c) => c.begin_snapshot().await,
            #[cfg(feature = "postgres")]
            Connection::Postgres(c) => c.begin_snapshot().await,
            #[cfg(feature = "sqlite")]
            Connection::Sqlite(c) => c.begin_snapshot().await,
            #[cfg(feature = "sqlserver")]
            Connection::SqlServer(c) => c.begin_snapshot().await,
        }
    }

    pub async fn end_snapshot(&mut self) -> Result<()> {
        match self {
            #[cfg(feature = "mysql")]
            Connection::Mysql(c) => c.end_snapshot().await,
            #[cfg(feature = "postgres")]
            Connection::Postgres(c) => c.end_snapshot().await,
            #[cfg(feature = "sqlite")]
            Connection::Sqlite(c) => c.end_snapshot().await,
            #[cfg(feature = "sqlserver")]
            Connection::SqlServer(c) => c.end_snapshot().await,
        }
    }

    /// Streams `columns` of `table` within `range`, ordered by the first
    /// `key_len` columns, using binary collation for text.
    pub async fn scan<'a>(
        &'a mut self,
        table: &Table,
        columns: &[String],
        key_len: usize,
        range: &KeyRange,
    ) -> Result<RowStream<'a>> {
        match self {
            #[cfg(feature = "mysql")]
            Connection::Mysql(c) => c.scan(table, columns, key_len, range).await,
            #[cfg(feature = "postgres")]
            Connection::Postgres(c) => c.scan(table, columns, key_len, range).await,
            #[cfg(feature = "sqlite")]
            Connection::Sqlite(c) => c.scan(table, columns, key_len, range).await,
            #[cfg(feature = "sqlserver")]
            Connection::SqlServer(c) => c.scan(table, columns, key_len, range).await,
        }
    }

    /// Opens up to `n` extra connections that read exactly the snapshot
    /// this connection has open, for parallel segment work. Engines that
    /// cannot share a snapshot between connections (MySQL/MariaDB, SQLite)
    /// return none: parallel work there would compare different points in
    /// time.
    pub async fn workers(&mut self, n: usize) -> Result<Vec<Connection>> {
        let _ = n; // unused without PostgreSQL
        match self {
            #[cfg(feature = "postgres")]
            Connection::Postgres(c) => {
                let mut out = Vec::with_capacity(n);
                for _ in 0..n {
                    out.push(Connection::Postgres(c.worker().await?));
                }
                Ok(out)
            }
            #[allow(unreachable_patterns)]
            _ => Ok(Vec::new()),
        }
    }

    /// Fingerprints every sub-range of `range` between `bounds` in one pass
    /// inside the database: `bounds.len() + 1` fingerprints, in key order.
    /// `Ok(None)` means a column cannot be fingerprinted on this engine and
    /// the caller must stream instead. Bounds must be in this side's types.
    pub async fn fingerprints(
        &mut self,
        table: &Table,
        columns: &[FpColumn<'_>],
        keys: &[String],
        range: &KeyRange,
        bounds: &[Vec<Value>],
        profile: &Profile,
    ) -> Result<Option<Vec<SegmentFingerprint>>> {
        let keys = key_columns(table, keys)?;
        let rows = match self {
            #[cfg(feature = "mysql")]
            Connection::Mysql(c) => c.fingerprints(table, columns, &keys, range, bounds, profile).await?,
            #[cfg(feature = "postgres")]
            Connection::Postgres(c) => c.fingerprints(table, columns, &keys, range, bounds, profile).await?,
            #[cfg(feature = "sqlite")]
            Connection::Sqlite(c) => c.fingerprints(table, columns, &keys, range, bounds, profile).await?,
            #[cfg(feature = "sqlserver")]
            Connection::SqlServer(c) => c.fingerprints(table, columns, &keys, range, bounds, profile).await?,
        };
        rows.map(|rows| buckets(rows, bounds.len() + 1)).transpose()
    }

    /// Fingerprint of the whole `range`.
    pub async fn fingerprint(
        &mut self,
        table: &Table,
        columns: &[FpColumn<'_>],
        keys: &[String],
        range: &KeyRange,
        profile: &Profile,
    ) -> Result<Option<SegmentFingerprint>> {
        Ok(self.fingerprints(table, columns, keys, range, &[], profile).await?.map(|v| v[0]))
    }

    /// Rows in `range`.
    pub async fn count(&mut self, table: &Table, keys: &[String], range: &KeyRange) -> Result<u64> {
        let keys = key_columns(table, keys)?;
        let text = match self {
            #[cfg(feature = "mysql")]
            Connection::Mysql(c) => c.count(table, &keys, range).await?,
            #[cfg(feature = "postgres")]
            Connection::Postgres(c) => c.count(table, &keys, range).await?,
            #[cfg(feature = "sqlite")]
            Connection::Sqlite(c) => c.count(table, &keys, range).await?,
            #[cfg(feature = "sqlserver")]
            Connection::SqlServer(c) => c.count(table, &keys, range).await?,
        };
        text.trim().parse().map_err(|_| ConnectError::Unsupported(format!("unreadable count {text:?}")))
    }

    /// The most frequent values of one column with their row counts, or
    /// `None` if the column has more than `limit` distinct values. Text is
    /// grouped by its bytes (case-insensitive collations would merge values
    /// trueup compares as different).
    pub async fn value_counts(
        &mut self,
        table: &Table,
        column: &str,
        limit: usize,
    ) -> Result<Option<Vec<(Value, u64)>>> {
        let col = table
            .column(column)
            .ok_or_else(|| ConnectError::Unsupported(format!("column {column} missing from {}", table.name)))?;
        let rows = match self {
            #[cfg(feature = "mysql")]
            Connection::Mysql(c) => c.value_counts(table, col, limit + 1).await?,
            #[cfg(feature = "postgres")]
            Connection::Postgres(c) => c.value_counts(table, col, limit + 1).await?,
            #[cfg(feature = "sqlite")]
            Connection::Sqlite(c) => c.value_counts(table, col, limit + 1).await?,
            #[cfg(feature = "sqlserver")]
            Connection::SqlServer(c) => c.value_counts(table, col, limit + 1).await?,
        };
        Ok((rows.len() <= limit).then_some(rows))
    }

    /// Every `step`-th key of `range` in key order (segment boundaries).
    pub async fn boundaries(
        &mut self,
        table: &Table,
        keys: &[String],
        range: &KeyRange,
        step: u64,
    ) -> Result<Vec<Vec<Value>>> {
        match self {
            #[cfg(feature = "mysql")]
            Connection::Mysql(c) => c.boundaries(table, keys, range, step).await,
            #[cfg(feature = "postgres")]
            Connection::Postgres(c) => c.boundaries(table, keys, range, step).await,
            #[cfg(feature = "sqlite")]
            Connection::Sqlite(c) => c.boundaries(table, keys, range, step).await,
            #[cfg(feature = "sqlserver")]
            Connection::SqlServer(c) => c.boundaries(table, keys, range, step).await,
        }
    }

    /// Runs `prologue` then `statements` in one transaction. Any statement
    /// affecting an unexpected number of rows rolls everything back.
    pub async fn execute(&mut self, prologue: &[String], statements: &[Statement]) -> Result<ExecReport> {
        match self {
            #[cfg(feature = "mysql")]
            Connection::Mysql(c) => c.execute(prologue, statements, &[]).await,
            #[cfg(feature = "postgres")]
            Connection::Postgres(c) => c.execute(prologue, statements).await,
            #[cfg(feature = "sqlite")]
            Connection::Sqlite(c) => c.execute(prologue, statements).await,
            #[cfg(feature = "sqlserver")]
            Connection::SqlServer(c) => c.execute(prologue, statements).await,
        }
    }

    /// Renders and applies a plan, rechecking MySQL/MariaDB schema under the transaction's metadata locks.
    pub async fn execute_plan(&mut self, plan: &Plan) -> Result<ExecReport> {
        let dialect = self.dialect();
        let statements = render_plan(plan, dialect);
        let prologue = prologue(plan, dialect);
        match self {
            #[cfg(feature = "mysql")]
            Connection::Mysql(connection) => {
                if plan.requires_deferred_constraints {
                    return Err(ConnectError::Unsupported("MySQL/MariaDB cannot defer foreign keys".into()));
                }
                connection.execute(&prologue, &statements, &plan.tables).await
            }
            #[cfg(feature = "postgres")]
            Connection::Postgres(connection) => connection.execute(&prologue, &statements).await,
            #[cfg(feature = "sqlite")]
            Connection::Sqlite(connection) => connection.execute(&prologue, &statements).await,
            #[cfg(feature = "sqlserver")]
            Connection::SqlServer(connection) => {
                if plan.requires_deferred_constraints {
                    return Err(ConnectError::Unsupported("SQL Server cannot defer foreign keys".into()));
                }
                connection.execute(&prologue, &statements).await
            }
        }
    }
}

/// Checks that the row image includes all writable columns and a unique, required key.
pub fn validate_mysql_plan_table(plan: &TablePlan, table: &Table) -> Result<()> {
    let writable = table.columns.iter().filter(|column| !column.generated);
    if plan.columns.len() < plan.key_len
        || writable.clone().count() != plan.columns.len()
        || writable.into_iter().any(|column| {
            !plan.columns.iter().any(|planned| planned.name == column.name && planned.type_name == column.type_name)
        })
        || plan.key_names().any(|key| table.column(key).is_none_or(|column| column.nullable))
    {
        return Err(ConnectError::Unsupported(format!(
            "MySQL/MariaDB plan for {} requires every writable target column and a non-null writable key",
            table.name,
        )));
    }
    let keys = plan.key_names().collect::<Vec<_>>();
    if !std::iter::once(&table.primary_key)
        .chain(&table.unique)
        .any(|unique| unique.len() == keys.len() && unique.iter().all(|column| keys.contains(&column.as_str())))
    {
        return Err(ConnectError::Unsupported(format!(
            "MySQL/MariaDB plan key for {} must be backed by a primary key or unique constraint",
            table.name,
        )));
    }
    Ok(())
}

/// Key columns of `table` as the range SQL needs them.
pub(crate) fn key_columns<'a>(table: &'a Table, names: &[String]) -> Result<Vec<KeyColumn<'a>>> {
    names
        .iter()
        .map(|n| {
            let c = table
                .column(n)
                .ok_or_else(|| ConnectError::Unsupported(format!("key column {n} missing from {}", table.name)))?;
            Ok(KeyColumn { name: &c.name, side: c.logical, type_name: &c.type_name })
        })
        .collect()
}

pub(crate) fn range_filter(d: Dialect, table: &Table, keys: &[String], range: &KeyRange) -> Result<String> {
    if range.is_all() {
        return Ok(String::new());
    }
    let keys = key_columns(table, keys)?;
    Ok(trueup_sql::fingerprint::range_predicate(d, &keys, range).map(|p| format!(" WHERE {p}")).unwrap_or_default())
}

/// `(bucket, rows, Σhi, Σlo)` as an engine returns them.
pub(crate) type BucketRow = (String, String, Option<String>, Option<String>);

fn buckets(rows: Vec<BucketRow>, n: usize) -> Result<Vec<SegmentFingerprint>> {
    let mut out = vec![SegmentFingerprint::default(); n];
    for (bucket, count, hi, lo) in rows {
        let i: usize = bucket
            .trim()
            .parse()
            .ok()
            .filter(|i| *i < n)
            .ok_or_else(|| ConnectError::Unsupported(format!("unexpected fingerprint bucket {bucket:?}")))?;
        out[i] = SegmentFingerprint::from_parts(&count, hi.as_deref(), lo.as_deref())
            .ok_or_else(|| ConnectError::Unsupported(format!("unreadable fingerprint ({count}, {hi:?}, {lo:?})")))?;
    }
    Ok(out)
}

pub(crate) fn guard_error(st: &Statement, actual: u64) -> ConnectError {
    let mut sql = st.sql.clone();
    if sql.len() > 600 {
        let mut cut = 600;
        while !sql.is_char_boundary(cut) {
            cut -= 1;
        }
        sql.truncate(cut);
        sql.push_str(" …");
    }
    ConnectError::Guard {
        table: st.table.to_string(),
        kind: format!("{:?}", st.kind).to_uppercase(),
        expected: st.expected_rows,
        actual,
        sql,
    }
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn redacts_passwords() {
        assert_eq!(redact("postgres://u:secret@h:5432/db"), "postgres://u:***@h:5432/db");
        assert_eq!(redact("postgres://h/db?user=u&password=x"), "postgres://h/db?user=u&password=***");
        assert_eq!(redact("postgres://u@h/db"), "postgres://u@h/db");
        assert_eq!(redact("sqlite://a.db"), "sqlite://a.db");
        assert_eq!(redact("postgres://u:p@ss@h/db"), "postgres://u:***@h/db");
    }
}
