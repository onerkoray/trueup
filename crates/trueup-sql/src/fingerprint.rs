//! SQL that makes each engine compute trueup's canonical row fingerprint
//! (`trueup_core::fingerprint`) and restricts work to a key range.
//!
//! Every expression here has a twin in Rust; the cross-engine conformance
//! suite (`crates/trueup-engine/tests/conformance.rs`) checks that both
//! produce identical segment fingerprints on every engine.

use trueup_core::fingerprint::{rule_supported, side_supported};
use trueup_core::normalize::ColumnRule;
use trueup_core::{LogicalType, Profile, Value};

use crate::{Dialect, mysql_text_bytes};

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

/// A half-open key range `[lo, hi)`; `None` is unbounded.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeyRange {
    pub lo: Option<Vec<Value>>,
    pub hi: Option<Vec<Value>>,
}

impl KeyRange {
    pub fn all() -> Self {
        Self::default()
    }

    pub fn is_all(&self) -> bool {
        self.lo.is_none() && self.hi.is_none()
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
        _ => ident,
    }
}

fn key_literal(d: Dialect, k: &KeyColumn<'_>, v: &Value) -> String {
    let lit = d.literal(v, k.type_name);
    match (d, k.side) {
        (Dialect::Mysql, LogicalType::Text | LogicalType::Uuid) => mysql_text_bytes(&lit),
        _ => lit,
    }
}

/// `WHERE` predicate for a range (`None` when unbounded).
pub fn range_predicate(d: Dialect, keys: &[KeyColumn<'_>], range: &KeyRange) -> Option<String> {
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
            (L::Time, L::Time) | (L::Timestamp | L::TimestampTz, L::Timestamp | L::TimestampTz) => {
                format!("(floor(extract(epoch from {id}) * 1000000000 / {p}) * {p})::text")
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
        Dialect::Sqlite => return None,
    };
    Some(expr)
}

/// SQL producing `field(v)` for one column on one side.
pub fn field_expr(d: Dialect, c: &FpColumn<'_>, profile: &Profile) -> Option<String> {
    if !rule_supported(&c.rule, profile) || !side_supported(c.side, &c.rule, profile) {
        return None;
    }
    let v = value_expr(d, c, profile)?;
    Some(match d {
        Dialect::Postgres => {
            format!("CASE WHEN {v} IS NULL THEN 'N' ELSE 'V' || octet_length({v})::text || ':' || {v} END")
        }
        Dialect::Mysql => format!("IF({v} IS NULL, 'N', CONCAT('V', LENGTH({v}), ':', {v}))"),
        Dialect::Sqlite => return None,
    })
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

/// `SELECT rows, Σhi, Σlo` over a key range; all three as text. `None` if a
/// column cannot be fingerprinted on this side.
pub fn segment_query(
    d: Dialect,
    table: &str,
    columns: &[FpColumn<'_>],
    keys: &[KeyColumn<'_>],
    range: &KeyRange,
    profile: &Profile,
) -> Option<String> {
    if !supported(d, columns, profile) {
        return None;
    }
    let filter = range_predicate(d, keys, range).map(|p| format!(" WHERE {p}")).unwrap_or_default();
    Some(match d {
        Dialect::Postgres => {
            let fields: Option<Vec<String>> = columns.iter().map(|c| field_expr(d, c, profile)).collect();
            let row = fields?.join(" || ");
            format!(
                "SELECT count(*)::text, sum(('x' || substr(h, 1, 8))::bit(32)::bigint)::text, \
                 sum(('x' || substr(h, 9, 8))::bit(32)::bigint)::text \
                 FROM (SELECT md5({row}) AS h FROM {table}{filter}) AS fp"
            )
        }
        Dialect::Mysql => {
            let fields: Option<Vec<String>> = columns.iter().map(|c| field_expr(d, c, profile)).collect();
            let row = format!("CONVERT(CONCAT({}) USING utf8mb4)", fields?.join(", "));
            format!(
                "SELECT CAST(COUNT(*) AS CHAR), CAST(SUM(CAST(CONV(SUBSTRING(h, 1, 8), 16, 10) AS UNSIGNED)) AS CHAR), \
                 CAST(SUM(CAST(CONV(SUBSTRING(h, 9, 8), 16, 10) AS UNSIGNED)) AS CHAR) \
                 FROM (SELECT MD5({row}) AS h FROM {table}{filter}) AS fp"
            )
        }
        Dialect::Sqlite => {
            let args: Vec<String> = columns.iter().map(|c| d.ident(c.name)).collect();
            format!(
                "SELECT CAST(count(*) AS TEXT), CAST(sum((h >> 32) & 4294967295) AS TEXT), \
                 CAST(sum(h & 4294967295) AS TEXT) FROM (SELECT {SQLITE_FUNCTION}({}) AS h FROM {table}{filter})",
                args.join(", ")
            )
        }
    })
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
    fn range_predicates_use_binary_order() {
        let keys = [
            KeyColumn { name: "w", side: LogicalType::Text, type_name: "text" },
            KeyColumn { name: "id", side: LogicalType::Int, type_name: "integer" },
        ];
        let range = KeyRange { lo: Some(vec![Value::Text("a'b".into()), Value::Int(3)]), hi: None };
        assert_eq!(
            range_predicate(Dialect::Postgres, &keys, &range).as_deref(),
            Some("(\"w\" COLLATE \"C\", \"id\") >= ('a''b'::text, 3::integer)")
        );
        let my = range_predicate(Dialect::Mysql, &keys, &range).expect("pred");
        assert!(my.starts_with("(CAST(CONVERT(`w` USING utf8mb4) AS BINARY), `id`) >= "));
        assert!(range_predicate(Dialect::Sqlite, &keys, &KeyRange::all()).is_none());
    }

    #[test]
    fn segment_query_shapes() {
        let p = Profile::cross_engine();
        let cols =
            [FpColumn { name: "id", side: LogicalType::Int, type_name: "bigint", rule: rule(LogicalType::Decimal) }];
        let keys = [KeyColumn { name: "id", side: LogicalType::Int, type_name: "bigint" }];
        let t = Dialect::Postgres.table(&TableName::new(Some("s"), "t"));
        let q = segment_query(Dialect::Postgres, &t, &cols, &keys, &KeyRange::all(), &p).expect("q");
        assert!(q.contains("md5(CASE WHEN \"id\"::text IS NULL"));
        let q = segment_query(Dialect::Sqlite, "\"t\"", &cols, &keys, &KeyRange::all(), &p).expect("q");
        assert!(q.contains("trueup_fp(\"id\")"));
    }
}
