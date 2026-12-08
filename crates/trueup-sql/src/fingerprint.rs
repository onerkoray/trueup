//! SQL that makes each engine compute trueup's canonical row fingerprint
//! (`trueup_core::fingerprint`) and restricts work to a key range.
//!
//! Every expression here has a twin in Rust; the cross-engine conformance
//! suite (`crates/trueup-engine/tests/conformance.rs`) checks that both
//! produce identical segment fingerprints on every engine.

use std::fmt::Write as _;
use trueup_core::fingerprint::{rule_supported, side_supported};
use trueup_core::normalize::ColumnRule;

use trueup_core::{LogicalType, Profile, Value};

use crate::{Dialect, SQLSERVER_BINARY, mysql_text_bytes};

/// Name of the SQLite scalar function the connector registers; it runs the
/// Rust reference implementation inside SQLite.
pub const SQLITE_FUNCTION: &str = "trueup_fp";

/// One column as one side sees it.
#[derive(Clone, Copy, Debug)]
pub struct FpColumn<'a> {
    pub name: &'a str,
    /// The side's own logical type.
    pub side: LogicalType,
    /// The side's native type name.
    pub type_name: &'a str,
    pub rule: ColumnRule,
}

/// A half-open key range `[lo, hi)`; `None` is unbounded. With `keys`,
/// only rows whose key is one of them (point reads for `--recheck`). With
/// `filter`, only rows matching that SQL predicate, written in the
/// engine's own dialect (for tools that read a slice of a table).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeyRange {
    pub lo: Option<Vec<Value>>,
    pub hi: Option<Vec<Value>>,
    pub keys: Option<Vec<Vec<Value>>>,
    pub filter: Option<String>,
}

impl KeyRange {
    pub fn all() -> Self {
        Self::default()
    }

    pub fn is_all(&self) -> bool {
        self.lo.is_none() && self.hi.is_none() && self.keys.is_none() && self.filter.is_none()
    }

    /// Exactly these keys.
    pub fn keys(keys: Vec<Vec<Value>>) -> Self {
        Self { keys: Some(keys), ..Self::default() }
    }

    /// Only rows matching a SQL predicate in the engine's dialect.
    pub fn filtered(predicate: impl Into<String>) -> Self {
        Self { filter: Some(predicate.into()), ..Self::default() }
    }
}

/// A key column as one side sees it.
#[derive(Clone, Copy, Debug)]
pub struct KeyColumn<'a> {
    pub name: &'a str,
    pub side: LogicalType,
    pub type_name: &'a str,
}

/// Whether a key column can be range-restricted with the same order as
/// trueup's comparator (binary for text, numeric, chronological).
pub fn key_rangeable(side: LogicalType) -> bool {
    use LogicalType as L;
    matches!(side, L::Int | L::Decimal | L::Text | L::Uuid | L::Bytes | L::Date | L::Timestamp | L::TimestampTz)
}

fn key_expr(d: Dialect, k: &KeyColumn<'_>) -> String {
    let ident = d.ident(k.name);
    match (d, k.side) {
        (Dialect::Postgres, LogicalType::Text) => format!("{ident} COLLATE \"C\""),
        (Dialect::Mysql, LogicalType::Text | LogicalType::Uuid) => mysql_text_bytes(&ident),
        (Dialect::Sqlite, LogicalType::Text) => format!("{ident} COLLATE BINARY"),
        // Code-unit order; non-Unicode columns are widened first so the
        // order is Unicode's, not the code page's.
        (Dialect::SqlServer, LogicalType::Text) => {
            let t = k.type_name.to_ascii_lowercase();
            if t.starts_with('n') {
                format!("{ident} COLLATE {SQLSERVER_BINARY}")
            } else {
                format!("CAST({ident} AS nvarchar(max)) COLLATE {SQLSERVER_BINARY}")
            }
        }
        // uniqueidentifier sorts bytes 10–15 first; its text sorts like
        // trueup's byte order.
        (Dialect::SqlServer, LogicalType::Uuid) => format!("CONVERT(char(36), {ident}) COLLATE {SQLSERVER_BINARY}"),
        _ => ident,
    }
}

fn key_literal(d: Dialect, k: &KeyColumn<'_>, v: &Value) -> String {
    let lit = d.literal(v, k.type_name);
    match (d, k.side) {
        (Dialect::Mysql, LogicalType::Text | LogicalType::Uuid) => mysql_text_bytes(&lit),
        (Dialect::SqlServer, LogicalType::Uuid) => format!("UPPER('{v}')"),
        _ => lit,
    }
}

/// `WHERE` predicate for a range (`None` when unbounded).
pub fn range_predicate(d: Dialect, keys: &[KeyColumn<'_>], range: &KeyRange) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if d == Dialect::SqlServer {
        parts.extend(sqlserver_range(keys, range));
    } else {
        parts.extend(row_value_range(d, keys, range));
    }
    if let Some(filter) = &range.filter {
        parts.push(format!("({filter})"));
    }
    (!parts.is_empty()).then(|| parts.join(" AND "))
}

fn row_value_range(d: Dialect, keys: &[KeyColumn<'_>], range: &KeyRange) -> Option<String> {
    let tuple = |parts: Vec<String>| {
        if parts.len() == 1 { parts.into_iter().next().unwrap_or_default() } else { format!("({})", parts.join(", ")) }
    };
    let lhs = tuple(keys.iter().map(|k| key_expr(d, k)).collect());
    let bound = |values: &[Value]| tuple(keys.iter().zip(values).map(|(k, v)| key_literal(d, k, v)).collect());
    let mut parts = Vec::new();
    if let Some(lo) = &range.lo {
        parts.push(format!("{lhs} >= {}", bound(lo)));
    }
    if let Some(hi) = &range.hi {
        parts.push(format!("{lhs} < {}", bound(hi)));
    }
    if let Some(set) = &range.keys {
        // An empty set matches nothing. A single-column key becomes an IN
        // list, which planners turn into one index probe per value
        // (PostgreSQL: `= ANY(array)`); a long OR chain is planned term by
        // term and grows slower than linearly. Row-value IN lists are not
        // portable (SQLite only takes them from a subquery), so composite
        // keys keep the OR of row-value equalities, which works everywhere
        // (SQLite ≥ 3.15).
        parts.push(if set.is_empty() {
            "1 = 0".to_owned()
        } else if keys.len() == 1 {
            format!("{lhs} IN ({})", set.iter().map(|k| bound(k)).collect::<Vec<_>>().join(", "))
        } else {
            format!("({})", set.iter().map(|k| format!("{lhs} = {}", bound(k))).collect::<Vec<_>>().join(" OR "))
        });
    }
    (!parts.is_empty()).then(|| parts.join(" AND "))
}

/// SQL Server has no row-value comparison: `(a, b) >= (x, y)` becomes
/// `a > x OR (a = x AND b >= y)`.
fn sqlserver_range(keys: &[KeyColumn<'_>], range: &KeyRange) -> Option<String> {
    let d = Dialect::SqlServer;
    let cols: Vec<String> = keys.iter().map(|k| key_expr(d, k)).collect();
    let lits = |values: &[Value]| keys.iter().zip(values).map(|(k, v)| key_literal(d, k, v)).collect::<Vec<_>>();
    let compare = |values: &[Value], last: &str| {
        let lits = lits(values);
        let mut alternatives = Vec::new();
        for i in 0..cols.len() {
            let mut terms: Vec<String> = (0..i).map(|j| format!("{} = {}", cols[j], lits[j])).collect();
            let op = if i + 1 == cols.len() { last } else { &last[..1] };
            terms.push(format!("{} {op} {}", cols[i], lits[i]));
            alternatives.push(if terms.len() == 1 { terms.remove(0) } else { format!("({})", terms.join(" AND ")) });
        }
        format!("({})", alternatives.join(" OR "))
    };
    let mut parts = Vec::new();
    if let Some(lo) = &range.lo {
        parts.push(compare(lo, ">="));
    }
    if let Some(hi) = &range.hi {
        parts.push(compare(hi, "<"));
    }
    if let Some(set) = &range.keys {
        if set.is_empty() {
            parts.push("1 = 0".to_owned());
        } else if cols.len() == 1 {
            let values: Vec<String> = set.iter().map(|k| lits(k).remove(0)).collect();
            parts.push(format!("{} IN ({})", cols[0], values.join(", ")));
        } else {
            let any: Vec<String> = set
                .iter()
                .map(|k| {
                    let eq: Vec<String> = cols.iter().zip(lits(k)).map(|(c, l)| format!("{c} = {l}")).collect();
                    format!("({})", eq.join(" AND "))
                })
                .collect();
            parts.push(format!("({})", any.join(" OR ")));
        }
    }
    (!parts.is_empty()).then(|| parts.join(" AND "))
}

/// `ORDER BY` list matching [`range_predicate`]'s order.
pub fn order_by(d: Dialect, keys: &[KeyColumn<'_>]) -> String {
    keys.iter().map(|k| key_expr(d, k)).collect::<Vec<_>>().join(", ")
}

fn decimal_trim(profile: &Profile) -> bool {
    profile.ignore_decimal_scale || profile.unify_numeric
}

/// SQL producing `text(v)` (or NULL) for one column on one side.
fn value_expr(d: Dialect, c: &FpColumn<'_>, profile: &Profile) -> Option<String> {
    use LogicalType as L;
    let id = d.ident(c.name);
    let p = profile.timestamp_precision.nanos();
    let expr = match d {
        Dialect::Postgres => match (c.rule.compare_as, c.side) {
            (L::Bool | L::Int | L::Decimal, L::Bool) => format!("CASE WHEN {id} THEN '1' WHEN NOT {id} THEN '0' END"),
            (L::Int | L::Decimal, L::Int) => format!("{id}::text"),
            (L::Decimal, L::Decimal) if decimal_trim(profile) => format!("trim_scale({id})::text"),
            (L::Decimal, L::Decimal) => format!("{id}::text"),
            (L::Text, L::Text) => {
                let bpchar = c.type_name.starts_with("character(") || c.type_name == "character";
                let base = if c.rule.fixed_char && profile.trim_char_padding {
                    format!("rtrim({id}::text, ' ')")
                } else if bpchar {
                    // A bpchar → text cast drops the padding trueup keeps.
                    return None;
                } else {
                    format!("{id}::text")
                };
                if profile.empty_string_is_null { format!("NULLIF({base}, '')") } else { base }
            }
            (L::Bytes, L::Bytes) => format!("encode({id}, 'hex')"),
            (L::Date, L::Date) => format!("({id} - DATE '1970-01-01')::text"),
            (L::Time, L::Time) => format!("(floor(extract(epoch from {id}) * 1000000000 / {p}) * {p})::text"),
            (L::Timestamp | L::TimestampTz, L::Timestamp | L::TimestampTz) => {
                // PostgreSQL stores microseconds, so at micro- or nanosecond
                // precision integer arithmetic is exact (and much cheaper than
                // numeric floor). Infinities keep their text form, which is
                // what trueup reads for them.
                let exact = if p <= 1000 {
                    format!("((extract(epoch from {id}) * 1000000)::bigint * 1000)::text")
                } else {
                    format!("(floor(extract(epoch from {id}) * 1000000000 / {p}) * {p})::text")
                };
                format!("CASE WHEN isfinite({id}) THEN {exact} ELSE {id}::text END")
            }
            (L::Uuid, L::Uuid) => format!("replace({id}::text, '-', '')"),
            (L::Uuid, L::Text) => format!("lower(replace({id}, '-', ''))"),
            _ => return None,
        },
        Dialect::Mysql => {
            let text = format!("CONVERT({id} USING utf8mb4)");
            match (c.rule.compare_as, c.side) {
                (L::Int | L::Decimal, L::Int) => format!("CAST({id} AS CHAR)"),
                (L::Decimal, L::Decimal) if decimal_trim(profile) => {
                    let s = format!("CAST({id} AS CHAR)");
                    format!("IF(LOCATE('.', {s}) > 0, TRIM(TRAILING '.' FROM TRIM(TRAILING '0' FROM {s})), {s})")
                }
                (L::Decimal, L::Decimal) => format!("CAST({id} AS CHAR)"),
                (L::Text, L::Text) => {
                    let base = if c.rule.fixed_char && profile.trim_char_padding {
                        format!("TRIM(TRAILING ' ' FROM {text})")
                    } else {
                        text
                    };
                    if profile.empty_string_is_null { format!("NULLIF({base}, '')") } else { base }
                }
                (L::Bytes, L::Bytes) => format!("LOWER(HEX({id}))"),
                (L::Date, L::Date) => format!("CAST(DATEDIFF({id}, '1970-01-01') AS CHAR)"),
                (L::Time, L::Time) => format!(
                    "CAST(FLOOR((CAST(HOUR({id}) * 3600 + MINUTE({id}) * 60 + SECOND({id}) AS DECIMAL(30,0)) * 1000000 \
                     + MICROSECOND({id})) * 1000 / {p}) * {p} AS CHAR)"
                ),
                (L::Timestamp | L::TimestampTz, L::Timestamp | L::TimestampTz) => format!(
                    "CAST(FLOOR(CAST(TIMESTAMPDIFF(MICROSECOND, '1970-01-01 00:00:00', {id}) AS DECIMAL(30,0)) \
                     * 1000 / {p}) * {p} AS CHAR)"
                ),
                (L::Uuid, L::Uuid | L::Text) => format!("LOWER(REPLACE({text}, '-', ''))"),
                _ => return None,
            }
        }
        Dialect::SqlServer => sqlserver_value(c, profile, &id, p)?,
        Dialect::Sqlite => return None,
    };
    Some(expr)
}

/// `text(v)` as `nvarchar` on SQL Server.
fn sqlserver_value(c: &FpColumn<'_>, profile: &Profile, id: &str, p: i64) -> Option<String> {
    use LogicalType as L;
    let t = c.type_name.to_ascii_lowercase();
    // Integer nanoseconds as exact decimals, floored to the profile's
    // precision (decimal arithmetic: no overflow past 2262, floor for
    // instants before 1970).
    let floor = |ns: String| format!("CAST(FLOOR(({ns}) / {p}) * {p} AS decimal(38,0))");
    Some(match (c.rule.compare_as, c.side) {
        (L::Bool | L::Int | L::Decimal, L::Bool) => format!("CASE WHEN {id} = 1 THEN N'1' WHEN {id} = 0 THEN N'0' END"),
        (L::Int | L::Decimal, L::Int) => format!("CAST({id} AS nvarchar(40))"),
        (L::Decimal, L::Decimal) => {
            let s = if t.ends_with("money") {
                format!("CAST(CAST({id} AS decimal(19,4)) AS nvarchar(60))")
            } else {
                format!("CAST({id} AS nvarchar(60))")
            };
            if decimal_trim(profile) {
                // Drop trailing zeros, then a trailing point (no TRIM(TRAILING …) before 2022).
                let zeros = format!("LEFT({s}, LEN({s}) - PATINDEX(N'%[^0]%', REVERSE({s})) + 1)");
                format!(
                    "CASE WHEN CHARINDEX(N'.', {s}) = 0 THEN {s} \
                     WHEN RIGHT({zeros}, 1) = N'.' THEN LEFT({zeros}, LEN({zeros}) - 1) ELSE {zeros} END"
                )
            } else {
                s
            }
        }
        (L::Text, L::Text) => {
            if t == "xml" || t == "text" || t == "ntext" {
                return None;
            }
            let text = format!("CAST({id} AS nvarchar(max))");
            let base = if c.rule.fixed_char && profile.trim_char_padding { format!("RTRIM({text})") } else { text };
            if profile.empty_string_is_null { format!("NULLIF({base}, N'')") } else { base }
        }
        (L::Bytes, L::Bytes) if t != "image" => format!("LOWER(CONVERT(nvarchar(max), {id}, 2))"),
        (L::Date, L::Date) => format!("CAST(DATEDIFF_BIG(day, '1970-01-01', {id}) AS nvarchar(20))"),
        (L::Time, L::Time) => format!(
            "CAST({} AS nvarchar(40))",
            floor(format!(
                "CAST(DATEDIFF_BIG(nanosecond, CAST('00:00:00' AS time(7)), CAST({id} AS time(7))) AS decimal(38,0))"
            ))
        ),
        (L::Timestamp | L::TimestampTz, L::Timestamp | L::TimestampTz) => {
            let utc = if t == "datetimeoffset" {
                format!("CAST(SWITCHOFFSET({id}, '+00:00') AS datetime2(7))")
            } else {
                format!("CAST({id} AS datetime2(7))")
            };
            let ns = format!(
                "CAST(DATEDIFF_BIG(day, '1970-01-01', {utc}) AS decimal(38,0)) * 86400000000000 \
                 + DATEDIFF_BIG(nanosecond, CAST(CAST({utc} AS date) AS datetime2(7)), {utc})"
            );
            format!("CAST({} AS nvarchar(40))", floor(ns))
        }
        (L::Uuid, L::Uuid) => format!("LOWER(REPLACE(CONVERT(nvarchar(36), {id}), N'-', N''))"),
        (L::Uuid, L::Text) => format!("LOWER(REPLACE(CAST({id} AS nvarchar(max)), N'-', N''))"),
        _ => return None,
    })
}

/// Text bytes as UTF-8 (SQL Server 2019+ collations).
const SQLSERVER_UTF8: &str = "Latin1_General_100_BIN2_UTF8";

/// SQL producing `field(v)` for one column on one side.
pub fn field_expr(d: Dialect, c: &FpColumn<'_>, profile: &Profile) -> Option<String> {
    let v = checked_value_expr(d, c, profile)?;
    Some(wrap_field(d, &v))
}

fn checked_value_expr(d: Dialect, c: &FpColumn<'_>, profile: &Profile) -> Option<String> {
    if !rule_supported(&c.rule, profile) || !side_supported(c.side, &c.rule, profile) {
        return None;
    }
    value_expr(d, c, profile)
}

/// `field(v)` around an expression (or a column of a derived table).
fn wrap_field(d: Dialect, v: &str) -> String {
    match d {
        Dialect::Postgres => {
            format!("CASE WHEN {v} IS NULL THEN 'N' ELSE 'V' || octet_length({v})::text || ':' || {v} END")
        }
        Dialect::SqlServer => format!(
            "CASE WHEN {v} IS NULL THEN N'N' ELSE CONCAT(N'V', \
             DATALENGTH(CAST({v} COLLATE {SQLSERVER_UTF8} AS varchar(max))), N':', {v}) END"
        ),
        _ => format!("IF({v} IS NULL, 'N', CONCAT('V', LENGTH({v}), ':', {v}))"),
    }
}

/// Whether every column can be fingerprinted on this side.
pub fn supported(d: Dialect, columns: &[FpColumn<'_>], profile: &Profile) -> bool {
    match d {
        // SQLite runs the Rust implementation, so only engine-independent
        // rules matter.
        Dialect::Sqlite => columns.iter().all(|c| rule_supported(&c.rule, profile)),
        _ => columns.iter().all(|c| field_expr(d, c, profile).is_some()),
    }
}

/// One pass over `range` that fingerprints every sub-range between
/// `bounds` (ascending, inside `range`): returns rows
/// `(bucket, rows, Σhi, Σlo)` as text, bucket `i` covering
/// `[bounds[i-1], bounds[i])`. Empty buckets return no row. `None` if a
/// column cannot be fingerprinted on this side.
pub fn segment_query(
    d: Dialect,
    table: &str,
    columns: &[FpColumn<'_>],
    keys: &[KeyColumn<'_>],
    range: &KeyRange,
    bounds: &[Vec<Value>],
    profile: &Profile,
) -> Option<String> {
    if !supported(d, columns, profile) {
        return None;
    }
    let filter = range_predicate(d, keys, range).map(|p| format!(" WHERE {p}")).unwrap_or_default();
    let bucket = bucket_expr(d, keys, bounds);
    // Each value expression is evaluated once, in a derived table the
    // planner may not flatten (`OFFSET 0` / `LIMIT`), otherwise it would
    // inline every expression three times; the outer query wraps and hashes.
    let values: Option<Vec<String>> = columns
        .iter()
        .enumerate()
        .map(|(i, c)| checked_value_expr(d, c, profile).map(|v| format!("{v} AS v{i}")))
        .collect();
    let fields = |d| (0..columns.len()).map(|i| wrap_field(d, &format!("v{i}"))).collect::<Vec<_>>();
    Some(match d {
        Dialect::Postgres => {
            let values = values?.join(", ");
            let row = fields(d).join(" || ");
            format!(
                "SELECT b::text, count(*)::text, sum(('x' || substr(h, 1, 8))::bit(32)::bigint)::text, \
                 sum(('x' || substr(h, 9, 8))::bit(32)::bigint)::text \
                 FROM (SELECT b, md5({row}) AS h FROM (SELECT {bucket} AS b, {values} FROM {table}{filter} OFFSET 0) \
                 AS vals) AS fp GROUP BY b"
            )
        }
        Dialect::Mysql => {
            let values = values?.join(", ");
            let row = format!("CONVERT(CONCAT({}) USING utf8mb4)", fields(d).join(", "));
            format!(
                "SELECT CAST(b AS CHAR), CAST(COUNT(*) AS CHAR), \
                 CAST(SUM(CAST(CONV(SUBSTRING(h, 1, 8), 16, 10) AS UNSIGNED)) AS CHAR), \
                 CAST(SUM(CAST(CONV(SUBSTRING(h, 9, 8), 16, 10) AS UNSIGNED)) AS CHAR) \
                 FROM (SELECT b, MD5({row}) AS h FROM (SELECT {bucket} AS b, {values} FROM {table}{filter} \
                 LIMIT 18446744073709551615) AS vals) AS fp GROUP BY b"
            )
        }
        Dialect::SqlServer => {
            let values = values?.join(", ");
            let row = format!(
                "CAST(CONCAT(CAST(N'' AS nvarchar(max)), {}) COLLATE {SQLSERVER_UTF8} AS varchar(max))",
                fields(d).join(", ")
            );
            format!(
                "SELECT CAST(b AS varchar(20)), CAST(COUNT_BIG(*) AS varchar(20)), \
                 CAST(SUM(CAST(SUBSTRING(h, 1, 4) AS bigint)) AS varchar(40)), \
                 CAST(SUM(CAST(SUBSTRING(h, 5, 4) AS bigint)) AS varchar(40)) \
                 FROM (SELECT b, HASHBYTES('MD5', {row}) AS h FROM (SELECT {bucket} AS b, {values} \
                 FROM {table}{filter}) AS vals) AS fp GROUP BY b"
            )
        }
        Dialect::Sqlite => {
            let args: Vec<String> = columns.iter().map(|c| d.ident(c.name)).collect();
            format!(
                "SELECT CAST(b AS TEXT), CAST(count(*) AS TEXT), CAST(sum((h >> 32) & 4294967295) AS TEXT), \
                 CAST(sum(h & 4294967295) AS TEXT) \
                 FROM (SELECT {bucket} AS b, {SQLITE_FUNCTION}({}) AS h FROM {table}{filter}) GROUP BY b",
                args.join(", ")
            )
        }
    })
}

fn bucket_expr(d: Dialect, keys: &[KeyColumn<'_>], bounds: &[Vec<Value>]) -> String {
    if bounds.is_empty() {
        return "0".into();
    }
    let tuple = |parts: Vec<String>| {
        if parts.len() == 1 { parts.into_iter().next().unwrap_or_default() } else { format!("({})", parts.join(", ")) }
    };
    if d == Dialect::SqlServer {
        let mut s = String::from("CASE");
        for (i, b) in bounds.iter().enumerate() {
            let below = sqlserver_range(keys, &KeyRange { hi: Some(b.clone()), ..KeyRange::default() })
                .unwrap_or_else(|| "1 = 0".into());
            let _ = write!(s, " WHEN {below} THEN {i}");
        }
        let _ = write!(s, " ELSE {} END", bounds.len());
        return s;
    }
    let lhs = tuple(keys.iter().map(|k| key_expr(d, k)).collect());
    let mut s = String::from("CASE");
    for (i, b) in bounds.iter().enumerate() {
        let rhs = tuple(keys.iter().zip(b).map(|(k, v)| key_literal(d, k, v)).collect());
        let _ = write!(s, " WHEN {lhs} < {rhs} THEN {i}");
    }
    let _ = write!(s, " ELSE {} END", bounds.len());
    s
}

/// `SELECT count(*)` over a range, as text.
pub fn count_query(d: Dialect, table: &str, keys: &[KeyColumn<'_>], range: &KeyRange) -> String {
    let filter = range_predicate(d, keys, range).map(|p| format!(" WHERE {p}")).unwrap_or_default();
    match d {
        Dialect::Mysql => format!("SELECT CAST(COUNT(*) AS CHAR) FROM {table}{filter}"),
        Dialect::Postgres => format!("SELECT count(*)::text FROM {table}{filter}"),
        Dialect::Sqlite => format!("SELECT CAST(count(*) AS TEXT) FROM {table}{filter}"),
        Dialect::SqlServer => format!("SELECT CAST(COUNT_BIG(*) AS varchar(20)) FROM {table}{filter}"),
    }
}

/// Every `step`-th key in key order within `range`, skipping the first row
/// (the range's own lower bound): segment boundaries. Returns the key
/// columns plus `trueup_rn`; callers wrap it as
/// `SELECT … FROM (<this>) AS bq ORDER BY trueup_rn` to decode the keys.
pub fn boundary_query(d: Dialect, table: &str, keys: &[KeyColumn<'_>], range: &KeyRange, step: u64) -> String {
    let filter = range_predicate(d, keys, range).map(|p| format!(" WHERE {p}")).unwrap_or_default();
    let cols: Vec<String> = keys.iter().map(|k| d.ident(k.name)).collect();
    let order = order_by(d, keys);
    let step = step.max(1);
    format!(
        "SELECT {cols}, trueup_rn FROM (SELECT {cols}, row_number() OVER (ORDER BY {order}) AS trueup_rn \
         FROM {table}{filter}) AS b WHERE trueup_rn > 1 AND (trueup_rn - 1) % {step} = 0",
        cols = cols.join(", "),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use trueup_core::TableName;

    fn rule(t: LogicalType) -> ColumnRule {
        ColumnRule { compare_as: t, fixed_char: false, is_key: false }
    }

    #[test]
    fn floats_and_json_are_not_pushed_down() {
        let p = Profile::cross_engine();
        for t in [LogicalType::Float, LogicalType::Json] {
            let c = FpColumn { name: "x", side: t, type_name: "x", rule: rule(t) };
            assert!(field_expr(Dialect::Postgres, &c, &p).is_none());
            assert!(!supported(Dialect::Sqlite, &[c], &p));
        }
    }

    #[test]
    fn key_sets_are_in_lists_for_one_column() {
        let one = [KeyColumn { name: "id", side: LogicalType::Int, type_name: "integer" }];
        let set = KeyRange::keys(vec![vec![Value::Int(3)], vec![Value::Int(7)]]);
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite] {
            let p = range_predicate(d, &one, &set).expect("predicate");
            assert!(p.contains(" IN (") && !p.contains(" OR "), "{d:?}: {p}");
        }
        assert_eq!(range_predicate(Dialect::SqlServer, &one, &set).as_deref(), Some("[id] IN (3, 7)"));
        let two = [
            KeyColumn { name: "a", side: LogicalType::Int, type_name: "integer" },
            KeyColumn { name: "b", side: LogicalType::Int, type_name: "integer" },
        ];
        let pairs = KeyRange::keys(vec![vec![Value::Int(1), Value::Int(2)]]);
        assert!(
            range_predicate(Dialect::Postgres, &two, &pairs).expect("predicate").contains(" = "),
            "composite keys keep row equality"
        );
        assert_eq!(range_predicate(Dialect::Postgres, &one, &KeyRange::keys(vec![])).as_deref(), Some("1 = 0"));
    }

    #[test]
    fn filter_joins_the_key_predicate() {
        let keys = [KeyColumn { name: "id", side: LogicalType::Int, type_name: "integer" }];
        let only = KeyRange::filtered("country = 'TR' OR vip");
        assert_eq!(range_predicate(Dialect::Postgres, &keys, &only).as_deref(), Some("(country = 'TR' OR vip)"));
        assert!(!only.is_all());
        let both = KeyRange { lo: Some(vec![Value::Int(5)]), ..only };
        assert_eq!(
            range_predicate(Dialect::SqlServer, &keys, &both).as_deref(),
            Some("([id] >= 5) AND (country = 'TR' OR vip)")
        );
    }

    #[test]
    fn range_predicates_use_binary_order() {
        let keys = [
            KeyColumn { name: "w", side: LogicalType::Text, type_name: "text" },
            KeyColumn { name: "id", side: LogicalType::Int, type_name: "integer" },
        ];
        let range = KeyRange { lo: Some(vec![Value::Text("a'b".into()), Value::Int(3)]), ..KeyRange::default() };
        assert_eq!(
            range_predicate(Dialect::Postgres, &keys, &range).as_deref(),
            Some("(\"w\" COLLATE \"C\", \"id\") >= ('a''b'::text, 3::integer)")
        );
        let my = range_predicate(Dialect::Mysql, &keys, &range).expect("pred");
        assert!(my.starts_with("(CAST(CONVERT(`w` USING utf8mb4) AS BINARY), `id`) >= "));
        assert!(range_predicate(Dialect::Sqlite, &keys, &KeyRange::all()).is_none());
        let points = KeyRange::keys(vec![
            vec![Value::Text("a".into()), Value::Int(1)],
            vec![Value::Text("b".into()), Value::Int(2)],
        ]);
        assert_eq!(
            range_predicate(Dialect::Postgres, &keys, &points).as_deref(),
            Some(
                "((\"w\" COLLATE \"C\", \"id\") = ('a'::text, 1::integer) OR (\"w\" COLLATE \"C\", \"id\") = ('b'::text, 2::integer))"
            )
        );
        assert_eq!(range_predicate(Dialect::Sqlite, &keys, &KeyRange::keys(vec![])).as_deref(), Some("1 = 0"));
    }

    #[test]
    fn segment_query_shapes() {
        let p = Profile::cross_engine();
        let cols =
            [FpColumn { name: "id", side: LogicalType::Int, type_name: "bigint", rule: rule(LogicalType::Decimal) }];
        let keys = [KeyColumn { name: "id", side: LogicalType::Int, type_name: "bigint" }];
        let t = Dialect::Postgres.table(&TableName::new(Some("s"), "t"));
        let q = segment_query(Dialect::Postgres, &t, &cols, &keys, &KeyRange::all(), &[], &p).expect("q");
        assert!(q.contains("md5(CASE WHEN v0 IS NULL"), "{q}");
        assert!(q.contains("SELECT 0 AS b, \"id\"::text AS v0 FROM"), "{q}");
        let bounds = [vec![Value::Int(10)], vec![Value::Int(20)]];
        let q = segment_query(Dialect::Sqlite, "\"t\"", &cols, &keys, &KeyRange::all(), &bounds, &p).expect("q");
        assert!(q.contains("CASE WHEN \"id\" < 10 THEN 0 WHEN \"id\" < 20 THEN 1 ELSE 2 END"), "{q}");
        assert!(q.contains("trueup_fp(\"id\")"));
    }
}

#[cfg(test)]
mod sqlserver_tests {
    use super::*;

    #[test]
    fn composite_ranges_are_expanded_without_row_values() {
        let keys = [
            KeyColumn { name: "a", side: LogicalType::Text, type_name: "nvarchar" },
            KeyColumn { name: "b", side: LogicalType::Int, type_name: "int" },
        ];
        let range = KeyRange {
            lo: Some(vec![Value::Text("x".into()), Value::Int(1)]),
            hi: Some(vec![Value::Text("y".into()), Value::Int(2)]),
            keys: None,
            filter: None,
        };
        let a = "[a] COLLATE Latin1_General_100_BIN2";
        assert_eq!(
            range_predicate(Dialect::SqlServer, &keys, &range).as_deref(),
            Some(&*format!("({a} > N'x' OR ({a} = N'x' AND [b] >= 1)) AND ({a} < N'y' OR ({a} = N'y' AND [b] < 2))"))
        );
        let points = KeyRange::keys(vec![vec![Value::Text("x".into()), Value::Int(1)]]);
        assert_eq!(
            range_predicate(Dialect::SqlServer, &keys, &points).as_deref(),
            Some(&*format!("(({a} = N'x' AND [b] = 1))"))
        );
        let narrow = [KeyColumn { name: "c", side: LogicalType::Text, type_name: "varchar" }];
        let only = KeyRange { lo: Some(vec![Value::Text("q".into())]), ..KeyRange::default() };
        assert_eq!(
            range_predicate(Dialect::SqlServer, &narrow, &only).as_deref(),
            Some("(CAST([c] AS nvarchar(max)) COLLATE Latin1_General_100_BIN2 >= N'q')")
        );
        let profile = Profile::cross_engine();
        let column = |t: LogicalType, type_name| FpColumn {
            name: "x",
            side: t,
            type_name,
            rule: ColumnRule { compare_as: t, fixed_char: false, is_key: false },
        };
        assert!(supported(Dialect::SqlServer, &[column(LogicalType::Int, "int")], &profile));
        assert!(!supported(Dialect::SqlServer, &[column(LogicalType::Float, "float")], &profile));
        assert!(!supported(Dialect::SqlServer, &[column(LogicalType::Text, "ntext")], &profile));
    }
}
