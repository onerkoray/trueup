//! PostgreSQL adapter (tokio-postgres).

use std::collections::HashMap;

use futures_util::{StreamExt, TryStreamExt};
use tokio_postgres::config::SslMode;
use tokio_postgres::types::{Oid, ToSql};
use tokio_postgres::{Client, Config, NoTls, Row};
use tokio_postgres_rustls::MakeRustlsConnect;
use trueup_core::{Catalog, Column, Decimal, ForeignKey, LogicalType, Profile, Table, TableName, Value};
use trueup_sql::fingerprint::{FpColumn, KeyColumn, KeyRange, boundary_query, count_query, segment_query};
use trueup_sql::{Dialect, Statement};

use crate::{BucketRow, ConnectError, ExecReport, Result, RowStream, guard_error, key_columns, range_filter, redact};

#[derive(Debug)]
pub struct PgConnection {
    client: Client,
    pub(crate) display: String,
    in_snapshot: bool,
    /// Needed to open parallel workers; never printed.
    url: Secret,
    /// `pg_export_snapshot()` of the open snapshot, once workers asked.
    exported: Option<String>,
}

/// A connection string that never appears in `Debug` output.
struct Secret(String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}

/// Session settings that make text output deterministic.
const SESSION: &str = "SET TimeZone = 'UTC'; SET DateStyle = 'ISO, YMD'; SET IntervalStyle = 'postgres'; \
     SET extra_float_digits = 3; SET standard_conforming_strings = on; SET application_name = 'trueup'";

impl PgConnection {
    pub async fn open(url: &str) -> Result<Self> {
        let config: Config = url.parse()?;
        let client = if config.get_ssl_mode() == SslMode::Require {
            let native = rustls_native_certs::load_native_certs();
            let mut roots = rustls::RootCertStore::empty();
            roots.add_parsable_certificates(native.certs);
            if roots.is_empty() {
                return Err(ConnectError::Unsupported(
                    "PostgreSQL TLS requires a trusted root certificate in the system trust store".into(),
                ));
            }
            let provider = rustls::crypto::CryptoProvider::get_default()
                .cloned()
                .ok_or_else(|| ConnectError::Unsupported("PostgreSQL TLS provider is unavailable".into()))?;
            let tls = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| ConnectError::Unsupported(e.to_string()))?
                .with_root_certificates(roots)
                .with_no_client_auth();
            let (client, connection) = config.connect(MakeRustlsConnect::new(tls)).await?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            client
        } else {
            let (client, connection) = config.connect(NoTls).await?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            client
        };
        client.batch_execute(SESSION).await?;
        Ok(Self { client, display: redact(url), in_snapshot: false, url: Secret(url.to_owned()), exported: None })
    }

    pub async fn catalog(&mut self, schemas: &[String]) -> Result<Catalog> {
        let tables = self
            .client
            .query(
                "SELECT c.oid, n.nspname::text, c.relname::text
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition
                   AND n.nspname NOT IN ('pg_catalog', 'information_schema')
                   AND n.nspname NOT LIKE 'pg\\_%'
                   AND (cardinality($1::text[]) = 0 OR n.nspname = ANY($1))
                 ORDER BY 2, 3",
                &[&schemas],
            )
            .await?;
        let oids: Vec<Oid> = tables.iter().map(|r| r.get(0)).collect();
        let mut by_oid: HashMap<Oid, Table> = tables
            .iter()
            .map(|r| {
                let schema: String = r.get(1);
                let name: String = r.get(2);
                (
                    r.get(0),
                    Table {
                        name: TableName::new(Some(&schema), &name),
                        columns: vec![],
                        primary_key: vec![],
                        foreign_keys: vec![],
                        unique: vec![],
                    },
                )
            })
            .collect();

        let columns = self
            .client
            .query(
                "SELECT a.attrelid, a.attname::text, format_type(a.atttypid, a.atttypmod),
                        COALESCE(bt.typname, t.typname)::text, NOT a.attnotnull,
                        a.attgenerated <> '', a.attidentity = 'a'
                 FROM pg_attribute a
                 JOIN pg_type t ON t.oid = a.atttypid
                 LEFT JOIN pg_type bt ON t.typtype = 'd' AND bt.oid = t.typbasetype
                 WHERE a.attnum > 0 AND NOT a.attisdropped AND a.attrelid = ANY($1)
                 ORDER BY a.attrelid, a.attnum",
                &[&oids],
            )
            .await?;
        for r in &columns {
            let oid: Oid = r.get(0);
            let base: String = r.get(3);
            if let Some(t) = by_oid.get_mut(&oid) {
                t.columns.push(Column {
                    name: r.get(1),
                    type_name: r.get(2),
                    logical: logical_type(&base),
                    nullable: r.get(4),
                    fixed_char: base == "bpchar",
                    generated: r.get(5),
                    identity_always: r.get(6),
                    // format_type already spells length and precision.
                    declared_type: None,
                });
            }
        }

        let constraints = self
            .client
            .query(
                "SELECT con.conrelid, con.conname::text, con.contype::text, con.condeferrable,
                   ARRAY(SELECT a.attname::text FROM unnest(con.conkey) WITH ORDINALITY k(n, o)
                         JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.n ORDER BY k.o),
                   rn.nspname::text, rc.relname::text,
                   ARRAY(SELECT a.attname::text FROM unnest(con.confkey) WITH ORDINALITY k(n, o)
                         JOIN pg_attribute a ON a.attrelid = con.confrelid AND a.attnum = k.n ORDER BY k.o)
                 FROM pg_constraint con
                 LEFT JOIN pg_class rc ON rc.oid = con.confrelid
                 LEFT JOIN pg_namespace rn ON rn.oid = rc.relnamespace
                 WHERE con.contype IN ('p', 'u', 'f') AND con.conrelid = ANY($1)
                 ORDER BY con.conrelid, con.conname",
                &[&oids],
            )
            .await?;
        for r in &constraints {
            let oid: Oid = r.get(0);
            let Some(t) = by_oid.get_mut(&oid) else {
                continue;
            };
            let kind: String = r.get(2);
            let cols: Vec<String> = r.get(4);
            match kind.as_str() {
                "p" => t.primary_key = cols,
                "u" => t.unique.push(cols),
                "f" => {
                    let schema: Option<String> = r.get(5);
                    let name: Option<String> = r.get(6);
                    t.foreign_keys.push(ForeignKey {
                        name: r.get(1),
                        columns: cols,
                        ref_table: TableName::new(schema.as_deref(), name.as_deref().unwrap_or_default()),
                        ref_columns: r.get(7),
                        deferrable: r.get(3),
                    });
                }
                _ => {}
            }
        }
        // Unique indexes that are not constraints (CREATE UNIQUE INDEX) also
        // reject duplicates; partial and expression indexes are skipped.
        let indexes = self
            .client
            .query(
                "SELECT i.indrelid,
                   ARRAY(SELECT a.attname::text FROM unnest(i.indkey) WITH ORDINALITY k(n, o)
                         JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.n ORDER BY k.o)
                 FROM pg_index i
                 WHERE i.indisunique AND NOT i.indisprimary AND i.indpred IS NULL
                   AND NOT (0 = ANY(i.indkey::int2[]))
                   AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = i.indexrelid)
                   AND i.indrelid = ANY($1)",
                &[&oids],
            )
            .await?;
        for r in &indexes {
            let oid: Oid = r.get(0);
            if let Some(t) = by_oid.get_mut(&oid) {
                t.unique.push(r.get(1));
            }
        }
        let mut tables: Vec<Table> = by_oid.into_values().collect();
        tables.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Catalog { tables })
    }

    pub async fn begin_snapshot(&mut self) -> Result<()> {
        if !self.in_snapshot {
            self.client.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?;
            self.in_snapshot = true;
        }
        Ok(())
    }

    /// A new connection reading the **same** snapshot as this one
    /// (`pg_export_snapshot` / `SET TRANSACTION SNAPSHOT`), for parallel
    /// segment work. Valid while this connection's snapshot stays open.
    pub async fn worker(&mut self) -> Result<Self> {
        if !self.in_snapshot {
            return Err(ConnectError::Unsupported("PostgreSQL workers need an open snapshot".into()));
        }
        let id = match &self.exported {
            Some(id) => id.clone(),
            None => {
                let id: String = self.client.query_one("SELECT pg_export_snapshot()", &[]).await?.get(0);
                self.exported = Some(id.clone());
                id
            }
        };
        let mut w = Self::open(&self.url.0).await?;
        // The id comes from the server and is `[0-9A-F-]+`; check anyway.
        if !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            return Err(ConnectError::Unsupported(format!("unexpected snapshot id {id:?}")));
        }
        w.client
            .batch_execute(&format!("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET TRANSACTION SNAPSHOT '{id}'"))
            .await?;
        w.in_snapshot = true;
        Ok(w)
    }

    pub async fn end_snapshot(&mut self) -> Result<()> {
        self.exported = None;
        if self.in_snapshot {
            self.client.batch_execute("COMMIT").await?;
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
        let d = Dialect::Postgres;
        let filter = range_filter(d, table, &columns[..key_len], range)?;
        let mut reads = Vec::with_capacity(columns.len());
        let mut select = Vec::with_capacity(columns.len());
        for name in columns {
            let col = table
                .column(name)
                .ok_or_else(|| ConnectError::Unsupported(format!("column {name} missing from {}", table.name)))?;
            let read = Read::for_column(col);
            select.push(read.expr(&d.ident(name)));
            reads.push((read, col.type_name.clone()));
        }
        let order: Vec<String> = columns[..key_len]
            .iter()
            .map(|name| {
                let col = table.column(name).map(|c| c.logical);
                let ident = d.ident(name);
                match col {
                    Some(LogicalType::Text) => format!("{ident} COLLATE \"C\""),
                    Some(LogicalType::Other) => format!("{ident}::text COLLATE \"C\""),
                    _ => ident,
                }
            })
            .collect();
        let sql =
            format!("SELECT {} FROM {}{filter} ORDER BY {}", select.join(", "), d.table(&table.name), order.join(", "));
        if std::env::var_os("TRUEUP_PG_SCAN").is_some_and(|v| v == "query") {
            let params: [&(dyn ToSql + Sync); 0] = [];
            let rows = self.client.query_raw(&sql, params).await?;
            let stream = rows.map_err(ConnectError::from).and_then(move |row| {
                let decoded = decode_row(&row, &reads);
                async move { decoded }
            });
            return Ok(stream.boxed());
        }
        let copy = self.client.copy_out(format!("COPY ({sql}) TO STDOUT (FORMAT binary)").as_str()).await?;
        Ok(copy_rows(copy, reads).boxed())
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
        let d = Dialect::Postgres;
        let Some(sql) = segment_query(d, &d.table(&table.name), columns, keys, range, bounds, profile) else {
            return Ok(None);
        };
        let rows = self.client.query(&sql, &[]).await?;
        Ok(Some(rows.iter().map(|r| (r.get(0), r.get(1), r.get(2), r.get(3))).collect()))
    }

    pub async fn count(&mut self, table: &Table, keys: &[KeyColumn<'_>], range: &KeyRange) -> Result<String> {
        let d = Dialect::Postgres;
        Ok(self.client.query_one(&count_query(d, &d.table(&table.name), keys, range), &[]).await?.get(0))
    }

    pub async fn value_counts(&mut self, table: &Table, col: &Column, limit: usize) -> Result<Vec<(Value, u64)>> {
        let d = Dialect::Postgres;
        let read = Read::for_column(col);
        let ident = d.ident(&col.name);
        let sql = format!(
            "SELECT {}, count(*) FROM {} GROUP BY {ident} ORDER BY 2 DESC LIMIT {limit}",
            read.expr(&ident),
            d.table(&table.name)
        );
        let reads = [(read, col.type_name.clone())];
        let rows = self.client.query(&sql, &[]).await?;
        rows.iter()
            .map(|r| {
                let n: i64 = r.get(1);
                Ok((decode_row(r, &reads)?.remove(0), n.max(0) as u64))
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
        let d = Dialect::Postgres;
        let key_cols = key_columns(table, keys)?;
        let mut reads = Vec::with_capacity(keys.len());
        let mut select = Vec::with_capacity(keys.len());
        for k in &key_cols {
            let col = table.column(k.name).ok_or_else(|| ConnectError::Unsupported(format!("no column {}", k.name)))?;
            let read = Read::for_column(col);
            select.push(read.expr(&d.ident(k.name)));
            reads.push((read, col.type_name.clone()));
        }
        let inner = boundary_query(d, &d.table(&table.name), &key_cols, range, step);
        let sql = format!("SELECT {} FROM ({inner}) AS bq ORDER BY trueup_rn", select.join(", "));
        let rows = self.client.query(&sql, &[]).await?;
        rows.iter().map(|r| decode_row(r, &reads)).collect()
    }

    pub async fn execute(&mut self, prologue: &[String], statements: &[Statement]) -> Result<ExecReport> {
        self.end_snapshot().await?;
        self.client.batch_execute("BEGIN").await?;
        let result = self.execute_inner(prologue, statements).await;
        match result {
            Ok(report) => {
                self.client.batch_execute("COMMIT").await?;
                Ok(report)
            }
            Err(e) => {
                let _ = self.client.batch_execute("ROLLBACK").await;
                Err(e)
            }
        }
    }

    async fn execute_inner(&mut self, prologue: &[String], statements: &[Statement]) -> Result<ExecReport> {
        for p in prologue {
            self.client.batch_execute(p).await?;
        }
        let mut report = ExecReport::default();
        for st in statements {
            let affected = self.client.execute(st.sql.as_str(), &[]).await?;
            if affected != st.expected_rows {
                return Err(guard_error(st, affected));
            }
            report.statements += 1;
            report.rows += affected;
        }
        Ok(report)
    }
}

fn logical_type(base: &str) -> LogicalType {
    match base {
        "bool" => LogicalType::Bool,
        "int2" | "int4" | "int8" => LogicalType::Int,
        "numeric" => LogicalType::Decimal,
        "float4" | "float8" => LogicalType::Float,
        "text" | "varchar" | "bpchar" | "name" => LogicalType::Text,
        "bytea" => LogicalType::Bytes,
        "date" => LogicalType::Date,
        "time" => LogicalType::Time,
        "timestamp" => LogicalType::Timestamp,
        "timestamptz" => LogicalType::TimestampTz,
        "uuid" => LogicalType::Uuid,
        "json" | "jsonb" => LogicalType::Json,
        _ => LogicalType::Other,
    }
}

/// How a column is fetched. Fixed-width native types use the binary
/// protocol; types whose exact value is best preserved as text (numeric,
/// temporal with infinities, JSON, everything unknown) are read as text in a
/// session with deterministic output settings.
#[derive(Clone, Copy, Debug)]
enum Read {
    Bool,
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    Text,
    Bytes,
    Uuid,
    AsText(LogicalType),
}

impl Read {
    fn for_column(c: &Column) -> Self {
        let t = c.type_name.as_str();
        match c.logical {
            LogicalType::Bool if t == "boolean" => Read::Bool,
            LogicalType::Int if t == "smallint" => Read::Int2,
            LogicalType::Int if t == "integer" => Read::Int4,
            LogicalType::Int if t == "bigint" => Read::Int8,
            LogicalType::Float if t == "real" => Read::Float4,
            LogicalType::Float if t == "double precision" => Read::Float8,
            LogicalType::Text if t == "text" || t == "name" || t.starts_with("character") => Read::Text,
            LogicalType::Bytes if t == "bytea" => Read::Bytes,
            LogicalType::Uuid if t == "uuid" => Read::Uuid,
            other => Read::AsText(other),
        }
    }

    fn expr(self, ident: &str) -> String {
        match self {
            // Text is fetched natively so CHAR(n) keeps its padding (a
            // `::text` cast would strip it and break byte-exact raw values).
            Read::AsText(_) => format!("{ident}::text"),
            _ => ident.to_owned(),
        }
    }
}

fn decode_row(row: &Row, reads: &[(Read, String)]) -> Result<Vec<Value>> {
    let mut out = Vec::with_capacity(reads.len());
    for (i, (read, type_name)) in reads.iter().enumerate() {
        let v = match read {
            Read::Bool => row.try_get::<_, Option<bool>>(i)?.map(Value::Bool),
            Read::Int2 => row.try_get::<_, Option<i16>>(i)?.map(|v| Value::Int(v.into())),
            Read::Int4 => row.try_get::<_, Option<i32>>(i)?.map(|v| Value::Int(v.into())),
            Read::Int8 => row.try_get::<_, Option<i64>>(i)?.map(|v| Value::Int(v.into())),
            Read::Float4 => row.try_get::<_, Option<f32>>(i)?.map(|v| Value::Float(v.into())),
            Read::Float8 => row.try_get::<_, Option<f64>>(i)?.map(Value::Float),
            Read::Text => row.try_get::<_, Option<String>>(i)?.map(Value::Text),
            Read::Bytes => row.try_get::<_, Option<Vec<u8>>>(i)?.map(Value::Bytes),
            Read::Uuid => row.try_get::<_, Option<uuid::Uuid>>(i)?.map(|u| Value::Uuid(*u.as_bytes())),
            Read::AsText(logical) => row.try_get::<_, Option<String>>(i)?.map(|s| from_text(s, *logical, type_name)),
        };
        out.push(v.unwrap_or(Value::Null));
    }
    Ok(out)
}

/// Rows of a `COPY … TO STDOUT (FORMAT binary)`: one message per row
/// carries far less protocol overhead than `DataRow`s, and the columns are
/// already in the types [`Read`] asks for.
fn copy_rows(
    copy: tokio_postgres::CopyOutStream,
    reads: Vec<(Read, String)>,
) -> impl futures_util::Stream<Item = Result<Vec<Value>>> {
    struct State {
        copy: std::pin::Pin<Box<tokio_postgres::CopyOutStream>>,
        reads: Vec<(Read, String)>,
        buf: Vec<u8>,
        pos: usize,
        header: bool,
        done: bool,
    }
    let state = State { copy: Box::pin(copy), reads, buf: Vec::new(), pos: 0, header: false, done: false };
    futures_util::stream::unfold(state, |mut st| async move {
        if st.done {
            return None;
        }
        loop {
            let parsed = if st.header {
                binary_tuple(&st.buf[st.pos..], &st.reads)
            } else {
                binary_header(&st.buf).map(|used| used.map(|n| (None, n)))
            };
            match parsed {
                Ok(Some((row, used))) => {
                    st.pos += used;
                    if !st.header {
                        st.header = true;
                        continue;
                    }
                    match row {
                        Some(row) => return Some((Ok(row), st)),
                        None => {
                            st.done = true;
                            // Drain so the connection is ready for the next query.
                            while let Some(chunk) = st.copy.next().await {
                                if let Err(e) = chunk {
                                    return Some((Err(e.into()), st));
                                }
                            }
                            return None;
                        }
                    }
                }
                Ok(None) => {
                    if st.pos > 0 {
                        st.buf.drain(..st.pos);
                        st.pos = 0;
                    }
                    match st.copy.next().await {
                        Some(Ok(chunk)) => st.buf.extend_from_slice(&chunk),
                        Some(Err(e)) => {
                            st.done = true;
                            return Some((Err(e.into()), st));
                        }
                        None => {
                            st.done = true;
                            return Some((Err(copy_error("COPY output ended inside a row")), st));
                        }
                    }
                }
                Err(e) => {
                    st.done = true;
                    return Some((Err(e), st));
                }
            }
        }
    })
}

fn copy_error(what: &str) -> ConnectError {
    ConnectError::Unsupported(format!("PostgreSQL binary COPY: {what}"))
}

const COPY_SIGNATURE: &[u8] = b"PGCOPY\n\xff\r\n\0";

/// Bytes of the header once complete.
fn binary_header(b: &[u8]) -> Result<Option<usize>> {
    if b.len() < 19 {
        return Ok(None);
    }
    if &b[..11] != COPY_SIGNATURE {
        return Err(copy_error("bad signature"));
    }
    let ext = i32::from_be_bytes([b[15], b[16], b[17], b[18]]);
    let total = 19 + usize::try_from(ext).map_err(|_| copy_error("bad header extension"))?;
    Ok((b.len() >= total).then_some(total))
}

/// One tuple (`Some(row)`) or the trailer (`None`), with the bytes it took;
/// `Ok(None)` when `b` does not hold all of it yet.
fn binary_tuple(b: &[u8], reads: &[(Read, String)]) -> Result<Option<(Option<Vec<Value>>, usize)>> {
    let Some(head) = b.get(..2) else { return Ok(None) };
    let fields = i16::from_be_bytes([head[0], head[1]]);
    if fields == -1 {
        return Ok(Some((None, 2)));
    }
    if usize::try_from(fields).ok() != Some(reads.len()) {
        return Err(copy_error("unexpected column count"));
    }
    let mut pos = 2;
    let mut row = Vec::with_capacity(reads.len());
    for (read, type_name) in reads {
        let Some(len) = b.get(pos..pos + 4) else { return Ok(None) };
        let len = i32::from_be_bytes([len[0], len[1], len[2], len[3]]);
        pos += 4;
        if len < 0 {
            row.push(Value::Null);
            continue;
        }
        let len = len as usize;
        let Some(field) = b.get(pos..pos + len) else { return Ok(None) };
        pos += len;
        row.push(decode_binary(field, *read, type_name)?);
    }
    Ok(Some((Some(row), pos)))
}

fn decode_binary(f: &[u8], read: Read, type_name: &str) -> Result<Value> {
    fn fixed<const N: usize>(f: &[u8]) -> Result<[u8; N]> {
        f.try_into().map_err(|_| copy_error("bad field width"))
    }
    let text = |f: &[u8]| String::from_utf8(f.to_vec()).map_err(|_| copy_error("text is not UTF-8"));
    Ok(match read {
        Read::Bool => Value::Bool(fixed::<1>(f)?[0] != 0),
        Read::Int2 => Value::Int(i16::from_be_bytes(fixed(f)?).into()),
        Read::Int4 => Value::Int(i32::from_be_bytes(fixed(f)?).into()),
        Read::Int8 => Value::Int(i64::from_be_bytes(fixed(f)?).into()),
        Read::Float4 => Value::Float(f32::from_be_bytes(fixed(f)?).into()),
        Read::Float8 => Value::Float(f64::from_be_bytes(fixed(f)?)),
        Read::Text => Value::Text(text(f)?),
        Read::Bytes => Value::Bytes(f.to_vec()),
        Read::Uuid => Value::Uuid(fixed(f)?),
        Read::AsText(logical) => from_text(text(f)?, logical, type_name),
    })
}

/// Parses PostgreSQL text output for `logical`; anything unparseable
/// (`infinity`, `NaN` numerics, BC dates) is kept losslessly as `Other`.
fn from_text(s: String, logical: LogicalType, type_name: &str) -> Value {
    use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime};
    let parsed = match logical {
        LogicalType::Decimal => Decimal::parse(&s).ok().map(Value::Decimal),
        LogicalType::Date => NaiveDate::parse_from_str(&s, "%Y-%m-%d").ok().map(Value::from_naive_date),
        LogicalType::Time => NaiveTime::parse_from_str(&s, "%H:%M:%S%.f").ok().map(Value::from_naive_time),
        LogicalType::Timestamp => {
            NaiveDateTime::parse_from_str(&s, "%Y-%m-%d %H:%M:%S%.f").ok().map(Value::from_naive_datetime)
        }
        LogicalType::TimestampTz => DateTime::parse_from_str(&s, "%Y-%m-%d %H:%M:%S%.f%#z").ok().map(Value::from_utc),
        LogicalType::Json => serde_json::from_str(&s).ok().map(Value::Json),
        // Domains over native types arrive here because their type name is
        // the domain's, not the base type's.
        LogicalType::Int => s.parse().ok().map(Value::Int),
        LogicalType::Float => s.parse().ok().map(Value::Float),
        LogicalType::Bool => match s.as_str() {
            "t" => Some(Value::Bool(true)),
            "f" => Some(Value::Bool(false)),
            _ => None,
        },
        LogicalType::Uuid => uuid::Uuid::parse_str(&s).ok().map(|u| Value::Uuid(*u.as_bytes())),
        LogicalType::Text => Some(Value::Text(s.clone())),
        LogicalType::Bytes => s.strip_prefix("\\x").and_then(hex_decode).map(Value::Bytes),
        _ => None,
    };
    parsed.unwrap_or_else(|| Value::Other { type_name: type_name.to_owned(), text: s })
}

fn hex_decode(h: &str) -> Option<Vec<u8>> {
    if !h.len().is_multiple_of(2) {
        return None;
    }
    (0..h.len()).step_by(2).map(|i| u8::from_str_radix(h.get(i..i + 2)?, 16).ok()).collect()
}

#[cfg(test)]
mod copy_tests {
    use super::*;

    fn field(out: &mut Vec<u8>, bytes: Option<&[u8]>) {
        match bytes {
            Some(b) => {
                out.extend_from_slice(&i32::try_from(b.len()).expect("len").to_be_bytes());
                out.extend_from_slice(b);
            }
            None => out.extend_from_slice(&(-1i32).to_be_bytes()),
        }
    }

    /// Header, two tuples and the trailer, parsed from every possible
    /// prefix: a split anywhere asks for more bytes instead of failing.
    #[test]
    fn binary_copy_parses_across_any_split() {
        let reads = vec![
            (Read::Int8, "bigint".to_owned()),
            (Read::Text, "text".to_owned()),
            (Read::Bool, "boolean".to_owned()),
        ];
        let mut b = COPY_SIGNATURE.to_vec();
        b.extend_from_slice(&0i32.to_be_bytes());
        b.extend_from_slice(&3i32.to_be_bytes());
        b.extend_from_slice(b"ext");
        let header = b.len();
        for (id, text, flag) in [(7i64, Some("şık"), Some(1u8)), (-1, None, None)] {
            b.extend_from_slice(&3i16.to_be_bytes());
            field(&mut b, Some(&id.to_be_bytes()));
            field(&mut b, text.map(str::as_bytes));
            field(&mut b, flag.as_ref().map(std::slice::from_ref));
        }
        b.extend_from_slice(&(-1i16).to_be_bytes());

        assert_eq!(binary_header(&b).expect("header"), Some(header));
        for cut in 0..header {
            assert_eq!(binary_header(&b[..cut]).expect("partial"), None);
        }
        let mut pos = header;
        let mut rows = Vec::new();
        loop {
            let (row, used) = binary_tuple(&b[pos..], &reads).expect("tuple").expect("complete");
            for cut in pos..pos + used {
                assert_eq!(binary_tuple(&b[pos..cut], &reads).expect("partial"), None, "cut at {cut}");
            }
            pos += used;
            match row {
                Some(r) => rows.push(r),
                None => break,
            }
        }
        assert_eq!(pos, b.len());
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(7), Value::Text("şık".into()), Value::Bool(true)],
                vec![Value::Int(-1), Value::Null, Value::Null],
            ]
        );
        let mut bad = b.clone();
        bad[0] = b'X';
        assert!(binary_header(&bad).is_err());
    }
}
