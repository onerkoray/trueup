//! SQL Server adapter (2017 and later) over TDS, with `tiberius`.
//!
//! Reads run in one `SNAPSHOT` transaction (the database must allow
//! snapshot isolation). Keys are ordered by code unit under
//! `Latin1_General_100_BIN2`, and composite ranges are expanded because SQL
//! Server has no row-value comparison. Fingerprints are not pushed down:
//! `bisect` streams SQL Server tables. `rowversion` columns are left out of
//! the catalog: they differ between any two databases and are written by
//! the server.

use std::collections::BTreeMap;

use futures_util::TryStreamExt;
use tiberius::{AuthMethod, Client, ColumnData, Config, EncryptionLevel, FromSql};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};
use trueup_core::{Catalog, Column, Decimal, ForeignKey, LogicalType, Profile, Table, TableName, Value};
use trueup_sql::fingerprint::{FpColumn, KeyColumn, KeyRange, boundary_query, count_query, segment_query};
use trueup_sql::{Dialect, SQLSERVER_BINARY, Statement};

use crate::{BucketRow, ConnectError, ExecReport, Result, RowStream, guard_error, key_columns, range_filter, redact};

const DIALECT: Dialect = Dialect::SqlServer;

pub struct SqlServerConnection {
    client: Client<Compat<TcpStream>>,
    pub(crate) display: String,
    in_snapshot: bool,
    /// SQL Server 2019+: UTF-8 collations, needed for in-database fingerprints.
    utf8: bool,
}

impl std::fmt::Debug for SqlServerConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqlServerConnection").field("display", &self.display).finish_non_exhaustive()
    }
}

impl From<tiberius::error::Error> for ConnectError {
    fn from(error: tiberius::error::Error) -> Self {
        ConnectError::Unsupported(format!("SQL Server: {error}"))
    }
}

/// `sqlserver://user:password@host:1433/database` (also `mssql://`).
/// TLS with certificate verification is the default; `encrypt=false`
/// connects without TLS, `ca=/path/to/ca.pem` trusts a private CA.
fn config(url: &str, display: &str) -> Result<Config> {
    let bad = || ConnectError::Url(display.to_owned());
    let rest = url.strip_prefix("sqlserver://").or_else(|| url.strip_prefix("mssql://")).ok_or_else(bad)?;
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, database) = rest.split_once('/').ok_or_else(|| {
        ConnectError::Unsupported("SQL Server URLs require a database name: sqlserver://user:pass@host/db".into())
    })?;
    let (userinfo, host) = authority.rsplit_once('@').ok_or_else(bad)?;
    let (user, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
    let (host, port) = match host.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| bad())?),
        None => (host, 1433),
    };
    if database.is_empty() || host.is_empty() {
        return Err(bad());
    }
    let mut config = Config::new();
    config.host(host);
    config.port(port);
    config.database(decode_component(database));
    config.application_name("trueup");
    config.authentication(AuthMethod::sql_server(decode_component(user), decode_component(password)));
    config.encryption(EncryptionLevel::Required);
    // Scans of large tables and in-database fingerprints run as long as
    // they need; tiberius would otherwise drop the connection after 30 s.
    config.command_timeout(None);
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        match pair.split_once('=').unwrap_or((pair, "")) {
            ("encrypt", "false") => config.encryption(EncryptionLevel::NotSupported),
            ("encrypt", "true") => config.encryption(EncryptionLevel::Required),
            ("ca", path) => config.trust_cert_ca(decode_component(path)),
            ("trust_server_certificate", _) => {
                return Err(ConnectError::Unsupported(
                    "SQL Server TLS requires verifying the certificate: pass ca=/path/to/ca.pem or encrypt=false"
                        .into(),
                ));
            }
            (key, _) => return Err(ConnectError::Unsupported(format!("unknown SQL Server URL option {key:?}"))),
        }
    }
    Ok(config)
}

/// Percent-decoding for user, password, database and paths.
fn decode_component(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = s.get(i + 1..i + 3)
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl SqlServerConnection {
    pub async fn open(url: &str) -> Result<Self> {
        let display = redact(url);
        let config = config(url, &display)?;
        let tcp = TcpStream::connect(config.get_addr())
            .await
            .map_err(|e| ConnectError::Unsupported(format!("SQL Server: {e}")))?;
        tcp.set_nodelay(true).map_err(|e| ConnectError::Unsupported(format!("SQL Server: {e}")))?;
        let mut client = Client::connect(config, tcp.compat_write()).await?;
        for statement in trueup_sql::SQLSERVER_SESSION {
            client.simple_query(*statement).await?.into_results().await?;
        }
        let version = client
            .simple_query("SELECT CAST(SERVERPROPERTY('ProductMajorVersion') AS int)")
            .await?
            .into_row()
            .await?
            .and_then(|row| row.get::<i32, _>(0))
            .unwrap_or(0);
        Ok(Self { client, display, in_snapshot: false, utf8: version >= 15 })
    }

    async fn rows(&mut self, sql: &str) -> Result<Vec<tiberius::Row>> {
        Ok(self.client.simple_query(sql).await?.into_first_result().await?)
    }

    pub async fn catalog(&mut self, schemas: &[String]) -> Result<Catalog> {
        let filter = if schemas.is_empty() {
            String::new()
        } else {
            let list: Vec<String> = schemas.iter().map(|s| DIALECT.literal(&Value::Text(s.clone()), "")).collect();
            format!(" AND s.name IN ({})", list.join(", "))
        };
        let text = |row: &tiberius::Row, i: usize| row.get::<&str, _>(i).unwrap_or_default().to_owned();
        let mut tables = BTreeMap::new();
        for row in self
            .rows(&format!(
                "SELECT s.name, t.name FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id \
                 WHERE t.is_ms_shipped = 0{filter}"
            ))
            .await?
        {
            let name = TableName::new(Some(&text(&row, 0)), &text(&row, 1));
            tables.insert(
                name.clone(),
                Table { name, columns: vec![], primary_key: vec![], foreign_keys: vec![], unique: vec![] },
            );
        }
        let columns = self
            .rows(&format!(
                "SELECT s.name, t.name, c.name, TYPE_NAME(c.system_type_id), c.is_nullable, c.is_identity, c.is_computed, \
                 CAST(c.max_length AS int), CAST(c.precision AS int), CAST(c.scale AS int) \
                 FROM sys.columns c JOIN sys.tables t ON t.object_id = c.object_id \
                 JOIN sys.schemas s ON s.schema_id = t.schema_id \
                 WHERE t.is_ms_shipped = 0{filter} ORDER BY s.name, t.name, c.column_id"
            ))
            .await?;
        for row in columns {
            let Some(table) = tables.get_mut(&TableName::new(Some(&text(&row, 0)), &text(&row, 1))) else { continue };
            let type_name = text(&row, 3).to_ascii_lowercase();
            if type_name == "timestamp" {
                // rowversion: server-written, different in every database.
                continue;
            }
            table.columns.push(Column {
                name: text(&row, 2),
                logical: logical_type(&type_name),
                fixed_char: matches!(type_name.as_str(), "char" | "nchar"),
                nullable: row.get::<bool, _>(4).unwrap_or(true),
                // IDENTITY needs IDENTITY_INSERT to take explicit values.
                identity_always: row.get::<bool, _>(5).unwrap_or(false),
                generated: row.get::<bool, _>(6).unwrap_or(false),
                declared_type: declared(
                    &type_name,
                    row.get::<i32, _>(7).unwrap_or(0),
                    row.get::<i32, _>(8).unwrap_or(0),
                    row.get::<i32, _>(9).unwrap_or(0),
                ),
                type_name,
            });
        }
        let indexes = self
            .rows(&format!(
                "SELECT s.name, t.name, i.name, i.is_primary_key, c.name FROM sys.indexes i \
                 JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
                   AND ic.is_included_column = 0 \
                 JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
                 JOIN sys.tables t ON t.object_id = i.object_id JOIN sys.schemas s ON s.schema_id = t.schema_id \
                 WHERE i.is_unique = 1 AND i.has_filter = 0 AND t.is_ms_shipped = 0{filter} \
                 ORDER BY s.name, t.name, i.index_id, ic.key_ordinal"
            ))
            .await?;
        let mut unique = BTreeMap::<(TableName, String), (bool, Vec<String>)>::new();
        for row in indexes {
            let name = TableName::new(Some(&text(&row, 0)), &text(&row, 1));
            let entry = unique.entry((name, text(&row, 2))).or_insert((row.get::<bool, _>(3).unwrap_or(false), vec![]));
            entry.1.push(text(&row, 4));
        }
        for ((name, _), (primary, columns)) in unique {
            if let Some(table) = tables.get_mut(&name) {
                if primary {
                    table.primary_key = columns;
                } else {
                    table.unique.push(columns);
                }
            }
        }
        let fks = self
            .rows(&format!(
                "SELECT s.name, t.name, fk.name, pc.name, rs.name, rt.name, rc.name \
                 FROM sys.foreign_keys fk \
                 JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id \
                 JOIN sys.tables t ON t.object_id = fk.parent_object_id JOIN sys.schemas s ON s.schema_id = t.schema_id \
                 JOIN sys.columns pc ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id \
                 JOIN sys.tables rt ON rt.object_id = fk.referenced_object_id \
                 JOIN sys.schemas rs ON rs.schema_id = rt.schema_id \
                 JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id \
                   AND rc.column_id = fkc.referenced_column_id \
                 WHERE t.is_ms_shipped = 0{filter} ORDER BY s.name, t.name, fk.name, fkc.constraint_column_id"
            ))
            .await?;
        for row in fks {
            let Some(table) = tables.get_mut(&TableName::new(Some(&text(&row, 0)), &text(&row, 1))) else { continue };
            let constraint = text(&row, 2);
            if let Some(fk) = table.foreign_keys.last_mut().filter(|fk| fk.name == constraint) {
                fk.columns.push(text(&row, 3));
                fk.ref_columns.push(text(&row, 6));
            } else {
                table.foreign_keys.push(ForeignKey {
                    name: constraint,
                    columns: vec![text(&row, 3)],
                    ref_table: TableName::new(Some(&text(&row, 4)), &text(&row, 5)),
                    ref_columns: vec![text(&row, 6)],
                    deferrable: false,
                });
            }
        }
        Ok(Catalog { tables: tables.into_values().collect() })
    }

    pub async fn begin_snapshot(&mut self) -> Result<()> {
        if self.in_snapshot {
            return Err(ConnectError::Unsupported("SQL Server snapshot already open".into()));
        }
        let state = self.rows("SELECT snapshot_isolation_state FROM sys.databases WHERE name = DB_NAME()").await?;
        if state.first().and_then(|row| row.get::<u8, _>(0)) != Some(1) {
            return Err(ConnectError::Unsupported(
                "SQL Server reads need snapshot isolation for a consistent view: \
                 ALTER DATABASE … SET ALLOW_SNAPSHOT_ISOLATION ON"
                    .into(),
            ));
        }
        self.client
            .simple_query("SET TRANSACTION ISOLATION LEVEL SNAPSHOT; BEGIN TRANSACTION")
            .await?
            .into_results()
            .await?;
        self.in_snapshot = true;
        Ok(())
    }

    pub async fn end_snapshot(&mut self) -> Result<()> {
        if self.in_snapshot {
            self.client
                .simple_query("IF @@TRANCOUNT > 0 ROLLBACK; SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
                .await?
                .into_results()
                .await?;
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
        if !self.in_snapshot {
            return Err(ConnectError::Unsupported("SQL Server scans require a snapshot".into()));
        }
        let mut reads = Vec::with_capacity(columns.len());
        let mut select = Vec::with_capacity(columns.len());
        for name in columns {
            let column = table
                .column(name)
                .ok_or_else(|| ConnectError::Unsupported(format!("unknown SQL Server column {}.{name}", table.name)))?;
            if column.logical == LogicalType::Other {
                return Err(ConnectError::Unsupported(format!(
                    "unsupported SQL Server type {} on {}.{name}",
                    column.type_name, table.name,
                )));
            }
            select.push(select_expr(&DIALECT.ident(name), &column.type_name));
            reads.push((name.clone(), column.logical));
        }
        let keys = key_columns(table, &columns[..key_len])?;
        let order = trueup_sql::fingerprint::order_by(DIALECT, &keys);
        let filter = range_filter(DIALECT, table, &columns[..key_len], range)?;
        let sql = format!("SELECT {} FROM {}{filter} ORDER BY {order}", select.join(", "), DIALECT.table(&table.name));
        let table_name = table.name.to_string();
        let stream = self.client.simple_query(sql).await?.into_row_stream();
        Ok(Box::pin(stream.map_err(ConnectError::from).and_then(move |row| {
            let values = row
                .into_iter()
                .zip(&reads)
                .map(|(cell, (column, logical))| {
                    decode(&cell, *logical).ok_or_else(|| {
                        ConnectError::Unsupported(format!(
                            "cannot represent SQL Server value in {table_name}.{column} as {logical:?}",
                        ))
                    })
                })
                .collect();
            std::future::ready(values)
        })))
    }

    pub async fn fingerprints(
        &mut self,
        table: &Table,
        columns: &[FpColumn<'_>],
        keys: &[KeyColumn<'_>],
        range: &KeyRange,
        bounds: &[Vec<Value>],
        profile: &Profile,
    ) -> Result<Option<Vec<BucketRow>>> {
        if !self.in_snapshot {
            return Err(ConnectError::Unsupported("SQL Server fingerprints require a snapshot".into()));
        }
        if !self.utf8 {
            return Ok(None);
        }
        let Some(sql) = segment_query(DIALECT, &DIALECT.table(&table.name), columns, keys, range, bounds, profile)
        else {
            return Ok(None);
        };
        let text = |row: &tiberius::Row, i: usize| row.get::<&str, _>(i).map(str::to_owned);
        self.rows(&sql)
            .await?
            .iter()
            .map(|row| {
                let (Some(bucket), Some(count)) = (text(row, 0), text(row, 1)) else {
                    return Err(ConnectError::Unsupported("SQL Server fingerprint row incomplete".into()));
                };
                Ok((bucket, count, text(row, 2), text(row, 3)))
            })
            .collect::<Result<Vec<_>>>()
            .map(Some)
    }

    pub async fn count(&mut self, table: &Table, keys: &[KeyColumn<'_>], range: &KeyRange) -> Result<String> {
        let sql = count_query(DIALECT, &DIALECT.table(&table.name), keys, range);
        let rows = self.rows(&sql).await?;
        rows.first()
            .and_then(|row| row.get::<&str, _>(0))
            .map(str::to_owned)
            .ok_or_else(|| ConnectError::Unsupported("count returned no row".into()))
    }

    pub async fn value_counts(&mut self, table: &Table, col: &Column, limit: usize) -> Result<Vec<(Value, u64)>> {
        let ident = DIALECT.ident(&col.name);
        let text = col.logical == LogicalType::Text;
        let (value, group) = if text {
            // Grouped by code units and length: `=` would merge case
            // variants and ignore trailing spaces.
            (format!("MIN({ident})"), format!("{ident} COLLATE {SQLSERVER_BINARY}, DATALENGTH({ident})"))
        } else {
            (ident.clone(), ident.clone())
        };
        let sql = format!(
            "SELECT TOP ({limit}) {}, COUNT_BIG(*) FROM {} GROUP BY {group} ORDER BY 2 DESC",
            select_expr(&value, &col.type_name),
            DIALECT.table(&table.name)
        );
        self.rows(&sql)
            .await?
            .into_iter()
            .map(|row| {
                let mut cells = row.into_iter();
                let (Some(v), Some(ColumnData::I64(Some(n)))) = (cells.next(), cells.next()) else {
                    return Err(ConnectError::Unsupported("value count row too short".into()));
                };
                let value = decode(&v, col.logical)
                    .ok_or_else(|| ConnectError::Unsupported(format!("cannot read {}.{}", table.name, col.name)))?;
                Ok((value, n.max(0) as u64))
            })
            .collect()
    }

    pub async fn boundaries(
        &mut self,
        table: &Table,
        keys: &[String],
        range: &KeyRange,
        step: u64,
    ) -> Result<Vec<Vec<Value>>> {
        let key_cols = key_columns(table, keys)?;
        let select: Vec<String> = key_cols.iter().map(|k| select_expr(&DIALECT.ident(k.name), k.type_name)).collect();
        let inner = boundary_query(DIALECT, &DIALECT.table(&table.name), &key_cols, range, step);
        let sql = format!("SELECT {} FROM ({inner}) AS bq ORDER BY trueup_rn", select.join(", "));
        self.rows(&sql)
            .await?
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .zip(&key_cols)
                    .map(|(cell, k)| {
                        decode(&cell, k.side).ok_or_else(|| {
                            ConnectError::Unsupported(format!("cannot read boundary {}.{}", table.name, k.name))
                        })
                    })
                    .collect()
            })
            .collect()
    }

    pub async fn execute(&mut self, prologue: &[String], statements: &[Statement]) -> Result<ExecReport> {
        if self.in_snapshot {
            return Err(ConnectError::Unsupported("end the SQL Server snapshot before applying a plan".into()));
        }
        self.client.simple_query("BEGIN TRANSACTION").await?.into_results().await?;
        let result = self.execute_in_transaction(prologue, statements).await;
        let end = if result.is_ok() { "COMMIT" } else { "IF @@TRANCOUNT > 0 ROLLBACK" };
        let ended = self.client.simple_query(end).await;
        let report = result?;
        ended?.into_results().await?;
        Ok(report)
    }

    async fn execute_in_transaction(&mut self, prologue: &[String], statements: &[Statement]) -> Result<ExecReport> {
        for sql in prologue {
            self.client.simple_query(sql.as_str()).await?.into_results().await?;
        }
        let tables: std::collections::BTreeSet<_> = statements.iter().map(|s| &s.table).collect();
        for table in tables {
            let qualified = DIALECT.literal(&Value::Text(DIALECT.table(table)), "");
            // Triggers would add their own row counts; cascades change rows
            // the plan does not guard.
            let sql = format!(
                "SELECT (SELECT COUNT(*) FROM sys.triggers WHERE parent_id = OBJECT_ID({qualified}) AND is_disabled = 0), \
                 (SELECT COUNT(*) FROM sys.foreign_keys WHERE referenced_object_id = OBJECT_ID({qualified}) \
                   AND (delete_referential_action <> 0 OR update_referential_action <> 0))"
            );
            let rows = self.rows(&sql).await?;
            let row = rows.first().ok_or_else(|| ConnectError::Unsupported("catalog check returned no row".into()))?;
            if row.get::<i32, _>(0).unwrap_or(0) > 0 {
                return Err(ConnectError::Unsupported(format!(
                    "SQL Server apply does not support triggers on {table}"
                )));
            }
            if row.get::<i32, _>(1).unwrap_or(0) > 0 {
                return Err(ConnectError::Unsupported(format!(
                    "SQL Server apply does not support cascading foreign keys referencing {table}"
                )));
            }
        }
        let mut report = ExecReport::default();
        for statement in statements {
            let actual = self.client.execute(statement.sql.as_str(), &[]).await?.total();
            if actual != statement.expected_rows {
                return Err(guard_error(statement, actual));
            }
            report.rows += actual;
            report.statements += 1;
        }
        Ok(report)
    }
}

/// What the scan selects for a column: types tiberius cannot read exactly
/// are converted on the server.
fn select_expr(expr: &str, type_name: &str) -> String {
    match type_name {
        "money" | "smallmoney" => format!("CAST({expr} AS decimal(19,4))"),
        "xml" | "ntext" => format!("CAST({expr} AS nvarchar(max))"),
        "text" => format!("CAST({expr} AS varchar(max))"),
        "image" => format!("CAST({expr} AS varbinary(max))"),
        // tiberius applies the offset of a datetimeoffset twice when
        // converting to UTC; read every value at offset zero.
        "datetimeoffset" => format!("SWITCHOFFSET({expr}, '+00:00')"),
        _ => expr.to_owned(),
    }
}

fn logical_type(native: &str) -> LogicalType {
    use LogicalType as L;
    match native {
        "tinyint" | "smallint" | "int" | "bigint" => L::Int,
        "bit" => L::Bool,
        "decimal" | "numeric" | "money" | "smallmoney" => L::Decimal,
        "float" | "real" => L::Float,
        "char" | "varchar" | "nchar" | "nvarchar" | "text" | "ntext" | "xml" => L::Text,
        "binary" | "varbinary" | "image" => L::Bytes,
        "uniqueidentifier" => L::Uuid,
        "date" => L::Date,
        "time" => L::Time,
        "datetime" | "datetime2" | "smalldatetime" => L::Timestamp,
        "datetimeoffset" => L::TimestampTz,
        _ => L::Other,
    }
}

fn decode(cell: &ColumnData<'static>, logical: LogicalType) -> Option<Value> {
    use LogicalType as L;
    Some(match (cell, logical) {
        (ColumnData::U8(None) | ColumnData::I16(None) | ColumnData::I32(None) | ColumnData::I64(None), _)
        | (ColumnData::F32(None) | ColumnData::F64(None) | ColumnData::Bit(None) | ColumnData::String(None), _)
        | (ColumnData::Guid(None) | ColumnData::Binary(None) | ColumnData::Numeric(None), _)
        | (ColumnData::DateTime(None) | ColumnData::SmallDateTime(None) | ColumnData::Time(None), _)
        | (ColumnData::Date(None) | ColumnData::DateTime2(None) | ColumnData::DateTimeOffset(None), _)
        | (ColumnData::Xml(None), _) => Value::Null,
        (ColumnData::U8(Some(n)), L::Int) => Value::Int((*n).into()),
        (ColumnData::I16(Some(n)), L::Int) => Value::Int((*n).into()),
        (ColumnData::I32(Some(n)), L::Int) => Value::Int((*n).into()),
        (ColumnData::I64(Some(n)), L::Int) => Value::Int((*n).into()),
        (ColumnData::Bit(Some(b)), L::Bool) => Value::Bool(*b),
        (ColumnData::F32(Some(x)), L::Float) => Value::Float((*x).into()),
        (ColumnData::F64(Some(x)), L::Float) => Value::Float(*x),
        (ColumnData::String(Some(s)), L::Text) => Value::Text(s.to_string()),
        (ColumnData::Binary(Some(b)), L::Bytes) => Value::Bytes(b.to_vec()),
        (ColumnData::Guid(Some(u)), L::Uuid) => Value::Uuid(*u.as_bytes()),
        (ColumnData::Numeric(Some(n)), L::Decimal) => {
            let digits = n.value().unsigned_abs().to_string();
            let scale = usize::from(n.scale());
            let padded = format!("{digits:0>width$}", width = scale + 1);
            let (int, frac) = padded.split_at(padded.len() - scale);
            let sign = if n.value() < 0 { "-" } else { "" };
            let text = if scale == 0 { format!("{sign}{int}") } else { format!("{sign}{int}.{frac}") };
            Value::Decimal(Decimal::parse(&text).ok()?)
        }
        (_, L::Date) => Value::from_naive_date(chrono::NaiveDate::from_sql(cell).ok()??),
        (_, L::Time) => Value::from_naive_time(chrono::NaiveTime::from_sql(cell).ok()??),
        (_, L::Timestamp) => Value::from_naive_datetime(chrono::NaiveDateTime::from_sql(cell).ok()??),
        (_, L::TimestampTz) => Value::from_utc(chrono::DateTime::<chrono::Utc>::from_sql(cell).ok()??),
        _ => return None,
    })
}

/// The declared type from `sys.columns`: lengths in characters for
/// `nchar`/`nvarchar` (stored as bytes, two per character), `max` for -1,
/// precision and scale for decimals, fractional digits for times.
fn declared(type_name: &str, max_length: i32, precision: i32, scale: i32) -> Option<String> {
    let len = |chars: i32| if max_length == -1 { "max".to_owned() } else { chars.to_string() };
    match type_name {
        "nvarchar" | "nchar" => Some(format!("{type_name}({})", len(max_length / 2))),
        "varchar" | "char" | "varbinary" | "binary" => Some(format!("{type_name}({})", len(max_length))),
        "decimal" | "numeric" => Some(format!("{type_name}({precision},{scale})")),
        "datetime2" | "time" | "datetimeoffset" => Some(format!("{type_name}({scale})")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let c = config("sqlserver://sa:p%40ss@db.example:14330/sales?encrypt=false", "x").expect("config");
        assert_eq!(c.get_addr(), "db.example:14330");
        assert!(config("mssql://sa:x@h/db", "x").is_ok());
        assert!(config("sqlserver://sa:x@h", "x").is_err());
        assert!(config("sqlserver://sa:x@h/db?trust_server_certificate=true", "x").is_err());
        assert!(config("sqlserver://sa:x@h/db?bogus=1", "x").is_err());
        assert_eq!(decode_component("p%40ss%2Fw"), "p@ss/w");
    }
}
