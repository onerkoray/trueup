//! Shared InnoDB adapter for MySQL and MariaDB.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use futures_util::TryStreamExt;
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts, OptsBuilder, Row, TxOpts, Value as Cell};
use trueup_core::{Catalog, Column, Decimal, ForeignKey, LogicalType, Profile, Table, TableName, Value};
use trueup_plan::TablePlan;
use trueup_sql::fingerprint::{FpColumn, KeyColumn, KeyRange, boundary_query, count_query, segment_query};
use trueup_sql::{Dialect, MYSQL_SESSION, Statement, mysql_text_bytes};

use crate::{
    BucketRow, ConnectError, ExecReport, Result, RowStream, guard_error, key_columns, range_filter, redact,
    validate_mysql_plan_table,
};

pub struct MysqlConnection {
    conn: Conn,
    database: String,
    pub(crate) display: String,
    in_snapshot: bool,
}

impl std::fmt::Debug for MysqlConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MysqlConnection").field("display", &self.display).finish_non_exhaustive()
    }
}

const DIALECT: Dialect = Dialect::Mysql;
type KeyColumnRow = (String, String, String, Option<String>, Option<String>, Option<String>);

impl MysqlConnection {
    pub async fn open(url: &str) -> Result<Self> {
        let display = redact(url);
        let driver_url = url.strip_prefix("mariadb://").map(|rest| format!("mysql://{rest}"));
        let opts =
            Opts::from_url(driver_url.as_deref().unwrap_or(url)).map_err(|_| ConnectError::Url(display.clone()))?;
        let database = opts
            .db_name()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| ConnectError::Unsupported("MySQL/MariaDB URLs require a database name".into()))?
            .to_owned();
        if opts.ssl_opts().is_some_and(|s| s.accept_invalid_certs() || s.skip_domain_validation())
            || (opts.ssl_opts().is_some() && opts.socket().is_some())
        {
            return Err(ConnectError::Unsupported(
                "MySQL/MariaDB TLS requires TCP and verification of the certificate and hostname".into(),
            ));
        }
        let opts = OptsBuilder::from_opts(opts).client_found_rows(true).prefer_socket(false);
        let mut conn = Conn::new(opts).await?;
        for &statement in MYSQL_SESSION {
            conn.query_drop(statement).await?;
        }
        Ok(Self { conn, database, display, in_snapshot: false })
    }

    pub async fn catalog(&mut self, schemas: &[String]) -> Result<Catalog> {
        let schemas = if schemas.is_empty() { std::slice::from_ref(&self.database) } else { schemas };
        Self::read_catalog(&mut self.conn, schemas).await
    }

    async fn read_catalog(conn: &mut impl Queryable, schemas: &[String]) -> Result<Catalog> {
        let mut tables = BTreeMap::new();
        for schema in schemas {
            let names: Vec<String> = conn
                .exec(
                    "SELECT TABLE_NAME FROM information_schema.TABLES
                 WHERE TABLE_SCHEMA = ? AND TABLE_TYPE = 'BASE TABLE'",
                    (schema,),
                )
                .await?;
            for name in names {
                let name = TableName::new(Some(schema), &name);
                tables.insert(
                    name.clone(),
                    Table { name, columns: vec![], primary_key: vec![], foreign_keys: vec![], unique: vec![] },
                );
            }
            let columns: Vec<(String, String, String, String, String, String)> = conn
                .exec(
                    "SELECT TABLE_NAME, COLUMN_NAME, DATA_TYPE, IS_NULLABLE, EXTRA, COLUMN_TYPE
                 FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? ORDER BY ORDINAL_POSITION",
                    (schema,),
                )
                .await?;
            for (table, name, type_name, nullable, extra, column_type) in columns {
                if let Some(table) = tables.get_mut(&TableName::new(Some(schema), &table)) {
                    table.columns.push(Column {
                        name,
                        logical: logical_type(&type_name),
                        fixed_char: type_name == "char",
                        type_name,
                        nullable: nullable == "YES",
                        generated: extra.contains("VIRTUAL GENERATED") || extra.contains("STORED GENERATED"),
                        identity_always: false,
                        // `varchar(80)`, `decimal(10,2)`; MariaDB also spells
                        // display widths (`int(11)`), which carry nothing.
                        declared_type: (column_type.contains('(') && !column_type.contains("int("))
                            .then_some(column_type),
                    });
                }
            }
            let keys: Vec<KeyColumnRow> = conn
                .exec(
                    "SELECT TABLE_NAME, CONSTRAINT_NAME, COLUMN_NAME, REFERENCED_TABLE_SCHEMA,
                        REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME
                 FROM information_schema.KEY_COLUMN_USAGE
                 WHERE TABLE_SCHEMA = ?
                 ORDER BY TABLE_NAME, CONSTRAINT_NAME, ORDINAL_POSITION",
                    (schema,),
                )
                .await?;
            for (table, constraint, column, ref_schema, ref_table, ref_column) in keys {
                let name = TableName::new(Some(schema), &table);
                let Some(table) = tables.get_mut(&name) else { continue };
                if let (Some(rs), Some(rt), Some(rc)) = (ref_schema, ref_table, ref_column) {
                    if let Some(fk) = table.foreign_keys.last_mut().filter(|fk| fk.name == constraint) {
                        fk.columns.push(column);
                        fk.ref_columns.push(rc);
                    } else {
                        table.foreign_keys.push(ForeignKey {
                            name: constraint,
                            columns: vec![column],
                            ref_table: TableName::new(Some(&rs), &rt),
                            ref_columns: vec![rc],
                            deferrable: false,
                        });
                    }
                } else if constraint == "PRIMARY" {
                    table.primary_key.push(column);
                }
            }
            // STATISTICS includes expression key parts as NULL column names.
            // Dropping those parts would falsely describe a narrower unique key.
            let indexes: Vec<(String, String, Option<String>)> = conn
                .exec(
                    "SELECT TABLE_NAME, INDEX_NAME, COLUMN_NAME FROM information_schema.STATISTICS
                 WHERE TABLE_SCHEMA = ? AND NON_UNIQUE = 0 AND INDEX_NAME <> 'PRIMARY'
                 ORDER BY TABLE_NAME, INDEX_NAME, SEQ_IN_INDEX",
                    (schema,),
                )
                .await?;
            let mut unique = BTreeMap::<(String, String), Vec<Option<String>>>::new();
            for (table, index, column) in indexes {
                unique.entry((table, index)).or_default().push(column);
            }
            for ((name, _), parts) in unique {
                if let Some(table) = tables.get_mut(&TableName::new(Some(schema), &name))
                    && let Some(columns) = parts.into_iter().collect()
                {
                    table.unique.push(columns);
                }
            }
        }
        Ok(Catalog { tables: tables.into_values().collect() })
    }

    pub async fn begin_snapshot(&mut self) -> Result<()> {
        if self.in_snapshot {
            return Err(ConnectError::Unsupported("MySQL/MariaDB snapshot already open".into()));
        }
        self.conn.query_drop("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").await?;
        self.conn.query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY").await?;
        self.in_snapshot = true;
        Ok(())
    }

    pub async fn end_snapshot(&mut self) -> Result<()> {
        if self.in_snapshot {
            self.conn.query_drop("ROLLBACK").await?;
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
            return Err(ConnectError::Unsupported("MySQL/MariaDB scans require a snapshot".into()));
        }
        lock_innodb(&mut self.conn, &self.database, &table.name).await?;
        let mut reads = Vec::with_capacity(columns.len());
        let mut select = Vec::with_capacity(columns.len());
        let mut order = Vec::with_capacity(key_len);
        for (index, name) in columns.iter().enumerate() {
            let column = table.column(name).ok_or_else(|| {
                ConnectError::Unsupported(format!("unknown MySQL/MariaDB column {}.{name}", table.name))
            })?;
            if column.logical == LogicalType::Other {
                return Err(ConnectError::Unsupported(format!(
                    "unsupported MySQL/MariaDB type {} on {}.{name}",
                    column.type_name, table.name,
                )));
            }
            let ident = DIALECT.ident(name);
            if index < key_len {
                order.push(if matches!(column.logical, LogicalType::Text | LogicalType::Uuid) {
                    mysql_text_bytes(&ident)
                } else {
                    ident.clone()
                });
            }
            select.push(ident);
            reads.push((name.clone(), column.logical));
        }
        let filter = range_filter(DIALECT, table, &columns[..key_len], range)?;
        let sql = format!(
            "SELECT {} FROM {}{filter} ORDER BY {}",
            select.join(", "),
            DIALECT.table(&table.name),
            order.join(", ")
        );
        let stream = self.conn.exec_stream::<Row, _, _>(sql, ()).await?;
        let table_name = table.name.to_string();
        Ok(Box::pin(stream.map_err(ConnectError::from).and_then(move |row| {
            let values = row
                .unwrap()
                .into_iter()
                .zip(&reads)
                .map(|(cell, (column, logical))| {
                    decode(cell, *logical).ok_or_else(|| {
                        ConnectError::Unsupported(format!(
                            "cannot represent MySQL/MariaDB value in {table_name}.{column} as {logical:?}",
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
            return Err(ConnectError::Unsupported("MySQL/MariaDB fingerprints require a snapshot".into()));
        }
        let Some(sql) = segment_query(DIALECT, &DIALECT.table(&table.name), columns, keys, range, bounds, profile)
        else {
            return Ok(None);
        };
        lock_innodb(&mut self.conn, &self.database, &table.name).await?;
        Ok(Some(self.conn.query(sql).await?))
    }

    pub async fn count(&mut self, table: &Table, keys: &[KeyColumn<'_>], range: &KeyRange) -> Result<String> {
        let sql = count_query(DIALECT, &DIALECT.table(&table.name), keys, range);
        let row: Option<String> = self.conn.query_first(sql).await?;
        row.ok_or_else(|| ConnectError::Unsupported("count returned no row".into()))
    }

    pub async fn value_counts(&mut self, table: &Table, col: &Column, limit: usize) -> Result<Vec<(Value, u64)>> {
        let ident = DIALECT.ident(&col.name);
        let group = if matches!(col.logical, LogicalType::Text | LogicalType::Uuid) {
            mysql_text_bytes(&ident)
        } else {
            ident.clone()
        };
        let sql = format!(
            "SELECT MIN({ident}), COUNT(*) FROM {} GROUP BY {group} ORDER BY 2 DESC LIMIT {limit}",
            DIALECT.table(&table.name)
        );
        let rows: Vec<Row> = self.conn.exec(sql, ()).await?;
        rows.into_iter()
            .map(|row| {
                let mut cells = row.unwrap().into_iter();
                let (Some(v), Some(n)) = (cells.next(), cells.next()) else {
                    return Err(ConnectError::Unsupported("value count row too short".into()));
                };
                let value = decode(v, col.logical)
                    .ok_or_else(|| ConnectError::Unsupported(format!("cannot read {}.{}", table.name, col.name)))?;
                let n = match n {
                    Cell::Int(i) => i.max(0) as u64,
                    Cell::UInt(u) => u,
                    _ => 0,
                };
                Ok((value, n))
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
        let select: Vec<String> = key_cols.iter().map(|k| DIALECT.ident(k.name)).collect();
        let inner = boundary_query(DIALECT, &DIALECT.table(&table.name), &key_cols, range, step);
        let sql = format!("SELECT {} FROM ({inner}) AS bq ORDER BY trueup_rn", select.join(", "));
        let rows: Vec<Row> = self.conn.exec(sql, ()).await?;
        rows.into_iter()
            .map(|row| {
                row.unwrap()
                    .into_iter()
                    .zip(&key_cols)
                    .map(|(cell, k)| {
                        decode(cell, k.side).ok_or_else(|| {
                            ConnectError::Unsupported(format!("cannot read boundary {}.{}", table.name, k.name))
                        })
                    })
                    .collect()
            })
            .collect()
    }

    pub async fn execute(
        &mut self,
        prologue: &[String],
        statements: &[Statement],
        plans: &[TablePlan],
    ) -> Result<ExecReport> {
        if self.in_snapshot {
            return Err(ConnectError::Unsupported("end the MySQL/MariaDB snapshot before applying a plan".into()));
        }
        let mut tx = self.conn.start_transaction(TxOpts::default()).await?;
        let result = execute_plan(&mut tx, &self.database, prologue, statements, plans).await;
        match result {
            Ok(report) => {
                tx.commit().await?;
                Ok(report)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }
}

async fn lock_innodb(conn: &mut impl Queryable, database: &str, table: &TableName) -> Result<()> {
    // Acquire a metadata lock before checking the engine so ALTER TABLE
    // cannot swap it or add a trigger before the transaction ends.
    conn.query_drop(format!("SELECT 1 FROM {} LIMIT 0", DIALECT.table(table))).await?;
    let engine: Option<String> = conn
        .exec_first(
            "SELECT ENGINE FROM information_schema.TABLES
         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND TABLE_TYPE = 'BASE TABLE' AND ENGINE IS NOT NULL",
            (table.schema.as_deref().unwrap_or(database), &table.name),
        )
        .await?;
    if !engine.is_some_and(|e| e.eq_ignore_ascii_case("InnoDB")) {
        return Err(ConnectError::Unsupported(format!("MySQL/MariaDB table {table} must use InnoDB")));
    }
    Ok(())
}

async fn execute_plan(
    conn: &mut impl Queryable,
    database: &str,
    prologue: &[String],
    statements: &[Statement],
    plans: &[TablePlan],
) -> Result<ExecReport> {
    for sql in prologue {
        conn.query_drop(sql).await?;
    }
    let tables: BTreeSet<_> = statements.iter().map(|statement| &statement.table).collect();
    for table in &tables {
        lock_innodb(conn, database, table).await?;
    }
    if !plans.is_empty() {
        let schemas: BTreeSet<_> = tables.iter().map(|table| table.schema.as_deref().unwrap_or(database)).collect();
        let schemas: Vec<_> = schemas.into_iter().map(str::to_owned).collect();
        let catalog = MysqlConnection::read_catalog(conn, &schemas).await?;
        for plan in plans.iter().filter(|plan| tables.contains(&plan.table)) {
            let qualified = TableName::new(Some(plan.table.schema.as_deref().unwrap_or(database)), &plan.table.name);
            let current = catalog.find(&qualified).ok_or_else(|| {
                ConnectError::Unsupported(format!("MySQL/MariaDB target table {qualified} is missing"))
            })?;
            validate_mysql_plan_table(plan, current)?;
        }
    }
    for table in tables {
        let schema = table.schema.as_deref().unwrap_or(database);
        let trigger: Option<String> = conn
            .exec_first(
                "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS
             WHERE EVENT_OBJECT_SCHEMA = ? AND EVENT_OBJECT_TABLE = ? LIMIT 1",
                (schema, &table.name),
            )
            .await?;
        if trigger.is_some() {
            return Err(ConnectError::Unsupported(format!("MySQL/MariaDB apply does not support triggers on {table}")));
        }
        let cascade: Option<String> = conn
            .exec_first(
                "SELECT CONSTRAINT_NAME FROM information_schema.REFERENTIAL_CONSTRAINTS
             WHERE UNIQUE_CONSTRAINT_SCHEMA = ? AND REFERENCED_TABLE_NAME = ?
               AND (UPDATE_RULE IN ('CASCADE', 'SET NULL', 'SET DEFAULT')
                 OR DELETE_RULE IN ('CASCADE', 'SET NULL', 'SET DEFAULT')) LIMIT 1",
                (schema, &table.name),
            )
            .await?;
        if cascade.is_some() {
            return Err(ConnectError::Unsupported(format!(
                "MySQL/MariaDB apply does not support cascading foreign keys referencing {table}",
            )));
        }
    }
    let mut report = ExecReport::default();
    for statement in statements {
        let result = conn.query_iter(&statement.sql).await?;
        let actual = result.affected_rows();
        let warnings = result.warnings();
        result.drop_result().await?;
        if warnings != 0 {
            return Err(ConnectError::Unsupported(format!(
                "MySQL/MariaDB emitted {warnings} warning(s) while writing {}; the plan was rolled back",
                statement.table,
            )));
        }
        if actual != statement.expected_rows {
            return Err(guard_error(statement, actual));
        }
        if let Some(sql) = &statement.verify {
            let written: Option<u64> = conn.query_first(sql).await?;
            if written != Some(statement.expected_rows) {
                return Err(ConnectError::Unsupported(format!(
                    "MySQL/MariaDB did not store the exact planned values in {}; the plan was rolled back",
                    statement.table,
                )));
            }
        }
        report.rows += actual;
        report.statements += 1;
    }
    Ok(report)
}

fn logical_type(native: &str) -> LogicalType {
    use LogicalType as L;
    match native {
        "tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "year" => L::Int,
        "decimal" => L::Decimal,
        "float" | "double" => L::Float,
        "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" | "enum" | "set" => L::Text,
        "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob" => L::Bytes,
        "date" => L::Date,
        "time" => L::Time,
        "datetime" => L::Timestamp,
        "timestamp" => L::TimestampTz,
        "uuid" => L::Uuid,
        "json" => L::Json,
        _ => L::Other,
    }
}

fn decode(cell: Cell, logical: LogicalType) -> Option<Value> {
    use LogicalType as L;
    Some(match (cell, logical) {
        (Cell::NULL, _) => Value::Null,
        (Cell::Int(n), L::Int) => Value::Int(n.into()),
        (Cell::UInt(n), L::Int) => Value::Int(n.into()),
        (Cell::Float(n), L::Float) => Value::Float(n.into()),
        (Cell::Double(n), L::Float) => Value::Float(n),
        (Cell::Bytes(bytes), L::Bytes) => Value::Bytes(bytes),
        (Cell::Bytes(bytes), L::Text) => Value::Text(String::from_utf8(bytes).ok()?),
        (Cell::Bytes(bytes), L::Json) => Value::Json(serde_json::from_slice(&bytes).ok()?),
        (Cell::Bytes(bytes), L::Decimal) => Value::Decimal(Decimal::parse(std::str::from_utf8(&bytes).ok()?).ok()?),
        (Cell::Bytes(bytes), L::Uuid) => {
            let text = String::from_utf8(bytes).ok()?.replace('-', "");
            Value::Uuid(hex::decode(text).ok()?.try_into().ok()?)
        }
        (Cell::Date(y, m, d, h, min, sec, micros), L::Date | L::Timestamp | L::TimestampTz) => {
            let date = NaiveDate::from_ymd_opt(y.into(), m.into(), d.into())?;
            if logical == L::Date {
                Value::from_naive_date(date)
            } else {
                let timestamp = date.and_hms_micro_opt(h.into(), min.into(), sec.into(), micros)?;
                if logical == L::TimestampTz {
                    Value::from_utc(timestamp.and_utc())
                } else {
                    Value::from_naive_datetime(timestamp)
                }
            }
        }
        (Cell::Time(false, 0, h, m, s, micros), L::Time) => {
            Value::from_naive_time(chrono::NaiveTime::from_hms_micro_opt(h.into(), m.into(), s.into(), micros)?)
        }
        _ => return None,
    })
}
