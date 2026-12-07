//! # trueup-sql
//!
//! Renders plans as SQL. The same statements are printed by
//! `trueup plan show --sql` and executed by `trueup apply`, so what is
//! reviewed is exactly what runs (ARCHITECTURE.md §8–9).
//!
//! Literal rendering is the only path by which data reaches SQL text; it is
//! deliberately small and property-tested.

pub mod fingerprint;

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use trueup_core::{TableName, Value};
pub use trueup_plan::StepKind;
use trueup_plan::{Plan, TablePlan};

/// Supported SQL dialects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dialect {
    Postgres,
    Sqlite,
    Mysql,
}

impl Dialect {
    pub fn from_engine(engine: &str) -> Option<Self> {
        match engine {
            "postgres" => Some(Dialect::Postgres),
            "sqlite" => Some(Dialect::Sqlite),
            "mysql" => Some(Dialect::Mysql),
            _ => None,
        }
    }

    /// Quotes an identifier, doubling the dialect's delimiter.
    pub fn ident(self, name: &str) -> String {
        match self {
            Dialect::Mysql => format!("`{}`", name.replace('`', "``")),
            _ => format!("\"{}\"", name.replace('"', "\"\"")),
        }
    }

    pub fn table(self, t: &TableName) -> String {
        match (&t.schema, self) {
            (Some(s), Dialect::Postgres | Dialect::Mysql) => format!("{}.{}", self.ident(s), self.ident(&t.name)),
            _ => self.ident(&t.name),
        }
    }

    /// A literal for `v` destined for a column of native type `type_name`.
    pub fn literal(self, v: &Value, type_name: &str) -> String {
        match self {
            Dialect::Postgres => pg_literal(v, type_name),
            Dialect::Sqlite => sqlite_literal(v),
            Dialect::Mysql => mysql_literal(v),
        }
    }

    /// Null-safe equality predicate.
    pub fn null_safe_eq(self, column: &str, literal: &str) -> String {
        match self {
            Dialect::Postgres => format!("{column} IS NOT DISTINCT FROM {literal}"),
            Dialect::Sqlite => format!("{column} IS {literal}"),
            Dialect::Mysql => format!("{column} <=> {literal}"),
        }
    }

    /// Whether a column of this native type can appear in an equality guard.
    pub fn guardable(self, type_name: &str) -> bool {
        match self {
            Dialect::Postgres => {
                let t = type_name.to_ascii_lowercase();
                let base = t.split(['(', '[']).next().unwrap_or("").trim();
                !matches!(base, "json" | "xml" | "point" | "line" | "lseg" | "box" | "path" | "polygon" | "circle")
            }
            Dialect::Sqlite | Dialect::Mysql => true,
        }
    }
}

/// Compares strings by the bytes of their UTF-8 representation.
pub fn mysql_text_bytes(expression: &str) -> String {
    format!("CAST(CONVERT({expression} USING utf8mb4) AS BINARY)")
}

fn mysql_literal(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Bool(b) => u8::from(*b).to_string(),
        Value::Int(_) | Value::Decimal(_) => value.to_string(),
        Value::Float(x) if x.is_finite() => format!("{x:e}"),
        Value::Bytes(bytes) => format!("X'{}'", hex::encode(bytes)),
        Value::Date(_) | Value::Time(_) | Value::Timestamp(_) => quote(&value.to_string()),
        Value::TimestampTz(n) => quote(&Value::Timestamp(*n).to_string()),
        other => format!("CONVERT(X'{}' USING utf8mb4)", hex::encode(other.to_string())),
    }
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn pg_literal(v: &Value, type_name: &str) -> String {
    let cast = |text: &str| format!("{}::{}", quote(text), type_name);
    match v {
        Value::Null => format!("NULL::{type_name}"),
        Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_owned(),
        Value::Int(i) if *i >= 0 => format!("{i}::{type_name}"),
        Value::Int(i) => format!("({i})::{type_name}"),
        // `standard_conforming_strings` is on (enforced by the executor and
        // printed in scripts), so `\x…` is taken literally by bytea input.
        Value::Bytes(b) => cast(&format!("\\x{}", hex::encode(b))),
        other => cast(&other.to_string()),
    }
}

fn sqlite_literal(v: &Value) -> String {
    match v {
        Value::Null => "NULL".to_owned(),
        Value::Bool(b) => i32::from(*b).to_string(),
        Value::Int(i) => i.to_string(),
        Value::Decimal(d) => d.to_string(),
        Value::Float(x) if x.is_finite() => format!("{}", Value::Float(*x)),
        Value::Float(x) if x.is_nan() => "NULL".to_owned(),
        Value::Float(x) => if *x > 0.0 { "9e999" } else { "-9e999" }.to_owned(),
        Value::Bytes(b) => format!("X'{}'", hex::encode(b)),
        Value::TimestampTz(n) => {
            // SQLite has no zoned type; store UTC as naive ISO text.
            quote(&Value::Timestamp(*n).to_string())
        }
        other => quote(&other.to_string()),
    }
}

/// One executable statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statement {
    pub sql: String,
    /// Rows the statement must affect; anything else aborts the apply.
    pub expected_rows: u64,
    pub kind: StepKind,
    pub table: TableName,
    /// Optional count query verifying that the exact planned row images were written.
    pub verify: Option<String>,
}

/// Maximum rows per multi-row `INSERT`.
pub const INSERT_BATCH: usize = 200;

/// Renders every step of a plan.
pub fn render_plan(plan: &Plan, dialect: Dialect) -> Vec<Statement> {
    let mut out = Vec::new();
    for step in &plan.steps {
        let tp = &plan.tables[step.table];
        match step.kind {
            StepKind::Insert => {
                for chunk in step.rows.chunks(INSERT_BATCH) {
                    let rows: Vec<Vec<Value>> = chunk.iter().map(|&i| tp.inserts[i].clone()).collect();
                    out.push(insert(tp, &rows, dialect));
                }
            }
            StepKind::Update => out.extend(step.rows.iter().map(|&i| {
                let u = &tp.updates[i];
                update(tp, &u.old, &u.new, &u.changed, dialect)
            })),
            StepKind::Delete => out.extend(step.rows.iter().map(|&i| delete(tp, &tp.deletes[i], dialect))),
        }
    }
    out
}

fn insert(tp: &TablePlan, rows: &[Vec<Value>], d: Dialect) -> Statement {
    let cols: Vec<String> = tp.columns.iter().map(|c| d.ident(&c.name)).collect();
    let overriding = d == Dialect::Postgres && tp.columns.iter().any(|c| c.identity_always);
    let mut sql = format!(
        "INSERT INTO {} ({}){} VALUES",
        d.table(&tp.table),
        cols.join(", "),
        if overriding { " OVERRIDING SYSTEM VALUE" } else { "" }
    );
    for (i, row) in rows.iter().enumerate() {
        sql.push_str(if i == 0 { "\n  (" } else { ",\n  (" });
        for (j, (v, c)) in row.iter().zip(&tp.columns).enumerate() {
            if j > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&d.literal(v, &c.type_name));
        }
        sql.push(')');
    }
    let verify = (d == Dialect::Mysql).then(|| verify_rows(tp, rows.iter().map(Vec::as_slice), d));
    Statement { sql, expected_rows: rows.len() as u64, kind: StepKind::Insert, table: tp.table.clone(), verify }
}

fn verify_rows<'a>(tp: &TablePlan, rows: impl Iterator<Item = &'a [Value]>, d: Dialect) -> String {
    let conditions: Vec<_> = rows.map(|row| format!("({})", guard(tp, row, d))).collect();
    format!("SELECT COUNT(*) FROM {} WHERE {}", d.table(&tp.table), conditions.join("\n   OR "))
}

fn guard(tp: &TablePlan, old: &[Value], d: Dialect) -> String {
    let mut parts = Vec::new();
    for (v, c) in old.iter().zip(&tp.columns) {
        if !d.guardable(&c.type_name) {
            continue;
        }
        let mut column = d.ident(&c.name);
        let mut literal = d.literal(v, &c.type_name);
        if d == Dialect::Mysql {
            match c.type_name.as_str() {
                "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" | "enum" | "set" | "uuid" => {
                    column = mysql_text_bytes(&column);
                    literal = format!("CAST({literal} AS BINARY)");
                }
                "float" | "double" => column = format!("({column} + 0e0)"),
                "json" => {
                    column = format!("CAST({column} AS BINARY)");
                    literal = format!("CAST(CAST({literal} AS JSON) AS BINARY)");
                }
                _ => {}
            }
        }
        parts.push(d.null_safe_eq(&column, &literal));
    }
    parts.join("\n  AND ")
}

fn update(tp: &TablePlan, old: &[Value], new: &[Value], changed: &[usize], d: Dialect) -> Statement {
    let mut sql = format!("UPDATE {} SET ", d.table(&tp.table));
    for (i, &c) in changed.iter().enumerate() {
        if i > 0 {
            sql.push_str(", ");
        }
        let col = &tp.columns[c];
        let _ = write!(sql, "{} = {}", d.ident(&col.name), d.literal(&new[c], &col.type_name));
    }
    if d == Dialect::Mysql {
        // Explicitly retaining a timestamp suppresses ON UPDATE CURRENT_TIMESTAMP.
        for (index, column) in tp.columns.iter().enumerate() {
            if matches!(column.type_name.as_str(), "timestamp" | "datetime") && !changed.contains(&index) {
                let name = d.ident(&column.name);
                let _ = write!(sql, ", {name} = {name}");
            }
        }
    }
    let _ = write!(sql, "\nWHERE {}", guard(tp, old, d));
    let verify = (d == Dialect::Mysql).then(|| verify_rows(tp, std::iter::once(new), d));
    Statement { sql, expected_rows: 1, kind: StepKind::Update, table: tp.table.clone(), verify }
}

fn delete(tp: &TablePlan, old: &[Value], d: Dialect) -> Statement {
    let sql = format!("DELETE FROM {}\nWHERE {}", d.table(&tp.table), guard(tp, old, d));
    Statement { sql, expected_rows: 1, kind: StepKind::Delete, table: tp.table.clone(), verify: None }
}

/// Session prologue the executor runs and scripts print.
pub fn prologue(plan: &Plan, dialect: Dialect) -> Vec<String> {
    match dialect {
        Dialect::Postgres => {
            let mut v = vec!["SET standard_conforming_strings = on".to_owned()];
            if plan.requires_deferred_constraints {
                v.push("SET CONSTRAINTS ALL DEFERRED".to_owned());
            }
            v
        }
        Dialect::Sqlite => {
            let mut v = vec!["PRAGMA foreign_keys = ON".to_owned()];
            if plan.requires_deferred_constraints {
                v.push("PRAGMA defer_foreign_keys = ON".to_owned());
            }
            v
        }
        Dialect::Mysql => MYSQL_SESSION.iter().map(|statement| (*statement).to_owned()).collect(),
    }
}

pub const MYSQL_SESSION: &[&str] = &[
    "SET NAMES utf8mb4",
    "SET SESSION time_zone = '+00:00', foreign_key_checks = 1, unique_checks = 1",
    "SET SESSION sql_mode = 'STRICT_ALL_TABLES,NO_ZERO_DATE,NO_ZERO_IN_DATE,NO_AUTO_VALUE_ON_ZERO,NO_ENGINE_SUBSTITUTION'",
];

/// A complete, reviewable script with per-statement row expectations.
pub fn render_script(plan: &Plan, dialect: Dialect) -> String {
    let stats = plan.stats();
    let mut s = String::new();
    let hash: String = plan.hash.chars().take(16).collect();
    let source_display = plan.source.display.replace(['\r', '\n'], " ");
    let source_engine = plan.source.engine.replace(['\r', '\n'], " ");
    let target_display = plan.target.display.replace(['\r', '\n'], " ");
    let target_engine = plan.target.engine.replace(['\r', '\n'], " ");
    let profile = plan.profile.name.replace(['\r', '\n'], " ");
    let _ = writeln!(s, "-- trueup plan {}", hash.replace(['\r', '\n'], " "));
    let _ = writeln!(s, "-- source: {source_display} ({source_engine})");
    let _ = writeln!(s, "-- target: {target_display} ({target_engine})");
    let _ = writeln!(s, "-- profile: {profile}; {stats}");
    let _ = writeln!(s, "-- Every UPDATE/DELETE must affect exactly one row; `trueup apply` aborts otherwise.");
    if plan.parked > 0 {
        let _ = writeln!(
            s,
            "-- {} unique swap(s): one row of each is parked on a temporary value, then given its final value.",
            plan.parked
        );
    }
    if dialect == Dialect::Sqlite {
        // PRAGMA foreign_keys is a no-op inside a transaction.
        for p in prologue(plan, dialect).iter().filter(|p| p.contains("foreign_keys = ON")) {
            let _ = writeln!(s, "{p};");
        }
    }
    s.push_str("BEGIN;\n");
    for p in prologue(plan, dialect).iter().filter(|p| dialect == Dialect::Postgres || !p.contains("foreign_keys = ON"))
    {
        let _ = writeln!(s, "{p};");
    }
    for st in render_plan(plan, dialect) {
        let table = st.table.to_string().replace(['\r', '\n'], " ");
        let _ = writeln!(s, "\n-- {:?} {table} (expect {} row(s))", st.kind, st.expected_rows);
        let _ = writeln!(s, "{};", st.sql);
        if let Some(verify) = st.verify {
            let _ = writeln!(s, "-- Verify {} exact row image(s)\n{verify};", st.expected_rows);
        }
    }
    s.push_str("\nCOMMIT;\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use trueup_core::Decimal;

    #[test]
    fn postgres_literals_cast_and_escape() {
        let d = Dialect::Postgres;
        assert_eq!(d.literal(&Value::Text("O'Hara".into()), "text"), "'O''Hara'::text");
        assert_eq!(d.literal(&Value::Null, "integer"), "NULL::integer");
        assert_eq!(d.literal(&Value::Bytes(vec![0, 1]), "bytea"), "'\\x0001'::bytea");
        assert_eq!(
            d.literal(&Value::Decimal(Decimal::parse("-1.50").expect("d")), "numeric(10,2)"),
            "'-1.50'::numeric(10,2)"
        );
        assert_eq!(d.literal(&Value::Float(f64::NAN), "double precision"), "'NaN'::double precision");
    }

    #[test]
    fn sqlite_literals() {
        let d = Dialect::Sqlite;
        assert_eq!(d.literal(&Value::Bool(true), "BOOLEAN"), "1");
        assert_eq!(d.literal(&Value::Bytes(vec![255]), "BLOB"), "X'ff'");
        assert_eq!(d.literal(&Value::TimestampTz(0), "TEXT"), "'1970-01-01 00:00:00'");
    }

    #[test]
    fn identifiers_are_quoted() {
        let t = TableName::new(Some("my\"schema"), "order");
        assert_eq!(Dialect::Postgres.table(&t), "\"my\"\"schema\".\"order\"");
        assert_eq!(Dialect::Sqlite.table(&t), "\"order\"");
    }

    #[test]
    fn json_is_not_guarded_on_postgres() {
        assert!(!Dialect::Postgres.guardable("json"));
        assert!(Dialect::Postgres.guardable("jsonb"));
        assert!(Dialect::Postgres.guardable("character varying(20)"));
    }

    proptest::proptest! {
        /// A rendered text literal is a single SQL token: exactly the
        /// characters between the outer quotes, with quotes doubled.
        #[test]
        fn text_literal_never_escapes(s in ".*") {
            let lit = Dialect::Sqlite.literal(&Value::Text(s.clone()), "TEXT");
            proptest::prop_assert!(lit.starts_with('\'') && lit.ends_with('\''));
            let inner = &lit[1..lit.len() - 1];
            proptest::prop_assert_eq!(inner.replace("''", "'"), s);
            proptest::prop_assert!(!inner.replace("''", "").contains('\''));
        }
    }
}
