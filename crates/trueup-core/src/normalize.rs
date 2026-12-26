//! Column type unification, coercion and normalisation (ARCHITECTURE.md §4).
//!
//! Raw values are never modified in place: [`prepare`] returns the
//! *comparison* value, while callers keep the raw value for plans and guards.

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime};
use unicode_normalization::UnicodeNormalization;

use crate::decimal::Decimal;
use crate::profile::{FloatMode, Profile, UnicodeForm};
use crate::value::{LogicalType, NANOS_PER_DAY, Value, date_to_days, naive_to_nanos};

/// How one column pair is compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColumnRule {
    /// Logical type both sides are coerced into before comparison.
    pub compare_as: LogicalType,
    /// Either side is a blank-padded `CHAR(n)`.
    pub fixed_char: bool,
    /// The column is part of the key; key columns are never case-folded.
    pub is_key: bool,
}

/// Chooses the type a column pair is compared as.
pub fn comparison_type(a: LogicalType, b: LogicalType, profile: &Profile) -> LogicalType {
    use LogicalType as L;
    if a == b {
        return a;
    }
    match (a, b) {
        (L::Timestamp, L::TimestampTz) | (L::TimestampTz, L::Timestamp) => L::TimestampTz,
        (L::Bool, L::Int) | (L::Int, L::Bool) if profile.bool_as_int => L::Int,
        (L::Int, L::Decimal) | (L::Decimal, L::Int) => L::Decimal,
        _ if a.strength() == b.strength() => L::Other,
        _ if a.strength() > b.strength() => a,
        _ => b,
    }
}

/// A value could not be converted into the column pair's comparison type.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("cannot read {from:?} value {text:?} as {to:?}")]
pub struct CoerceError {
    pub from: Option<LogicalType>,
    pub to: LogicalType,
    pub text: String,
}

/// Converts `v` into logical type `to`. `Null` coerces to anything.
pub fn coerce(v: &Value, to: LogicalType, profile: &Profile) -> Result<Value, CoerceError> {
    use LogicalType as L;
    let fail = || CoerceError { from: v.logical_type(), to, text: v.to_string() };
    let from = match v.logical_type() {
        None => return Ok(Value::Null),
        Some(t) if t == to || to == L::Other => return Ok(v.clone()),
        Some(t) => t,
    };
    let out = match (v, to) {
        (Value::Text(s) | Value::Other { text: s, .. }, _) => parse_text(s, to).ok_or_else(fail)?,
        (Value::Bool(b), L::Int) => Value::Int(i128::from(*b)),
        (Value::Bool(b), L::Decimal) => Value::Decimal(Decimal::from_i128(i128::from(*b))),
        (Value::Int(i), L::Decimal) => Value::Decimal(Decimal::from_i128(*i)),
        (Value::Int(i), L::Float) => Value::Float(*i as f64),
        (Value::Int(i @ (0 | 1)), L::Bool) => Value::Bool(*i == 1),
        (Value::Decimal(d), L::Float) => Value::Float(d.to_f64()),
        // SQLite's NUMERIC affinity stores `10.50` as REAL; its shortest
        // round-trip text is the decimal the user wrote (minus scale).
        (Value::Float(x), L::Decimal) if x.is_finite() => {
            Value::Decimal(Decimal::parse(ryu::Buffer::new().format(*x)).map_err(|_| fail())?)
        }
        (Value::Decimal(d), L::Int) => Value::Int(d.to_i128().ok_or_else(fail)?),
        (Value::Timestamp(n), L::TimestampTz) if profile.naive_timestamp_as_utc => Value::TimestampTz(*n),
        (Value::TimestampTz(n), L::Timestamp) if profile.naive_timestamp_as_utc => Value::Timestamp(*n),
        (Value::Date(d), L::Timestamp) => Value::Timestamp(i128::from(*d) * i128::from(NANOS_PER_DAY)),
        (Value::Date(d), L::TimestampTz) => Value::TimestampTz(i128::from(*d) * i128::from(NANOS_PER_DAY)),
        (_, L::Text) => Value::Text(v.to_string()),
        _ => {
            let _ = from;
            return Err(fail());
        }
    };
    Ok(out)
}

fn parse_text(s: &str, to: LogicalType) -> Option<Value> {
    use LogicalType as L;
    let t = s.trim();
    Some(match to {
        L::Text | L::Other => Value::Text(s.to_owned()),
        L::Bool => match t.to_ascii_lowercase().as_str() {
            "t" | "true" | "1" | "y" | "yes" => Value::Bool(true),
            "f" | "false" | "0" | "n" | "no" => Value::Bool(false),
            _ => return None,
        },
        L::Int => Value::Int(t.parse().ok()?),
        L::Decimal => Value::Decimal(Decimal::parse(t).ok()?),
        L::Float => Value::Float(match t.to_ascii_lowercase().as_str() {
            "nan" => f64::NAN,
            "infinity" | "inf" => f64::INFINITY,
            "-infinity" | "-inf" => f64::NEG_INFINITY,
            _ => t.parse().ok()?,
        }),
        L::Bytes => Value::Bytes(hex::decode(t.strip_prefix("\\x")?).ok()?),
        L::Date => Value::Date(date_to_days(NaiveDate::parse_from_str(t, "%Y-%m-%d").ok()?)),
        L::Time => Value::from_naive_time(NaiveTime::parse_from_str(t, "%H:%M:%S%.f").ok()?),
        L::Timestamp => Value::Timestamp(naive_to_nanos(parse_naive_datetime(t)?)),
        L::TimestampTz => Value::TimestampTz(parse_timestamptz(t)?),
        L::Uuid => {
            let hex: String = t.chars().filter(|c| *c != '-').collect();
            let bytes = hex::decode(hex).ok()?;
            Value::Uuid(bytes.try_into().ok()?)
        }
        L::Json => Value::Json(serde_json::from_str(t).ok()?),
    })
}

fn parse_naive_datetime(t: &str) -> Option<NaiveDateTime> {
    const FORMATS: [&str; 2] = ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"];
    FORMATS
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(t, f).ok())
        .or_else(|| NaiveDate::parse_from_str(t, "%Y-%m-%d").ok().and_then(|d| d.and_hms_opt(0, 0, 0)))
}

fn parse_timestamptz(t: &str) -> Option<i128> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(t) {
        return Some(naive_to_nanos(dt.naive_utc()));
    }
    // PostgreSQL text output: "2024-01-02 03:04:05.6+03" / "+05:30".
    for f in ["%Y-%m-%d %H:%M:%S%.f%#z", "%Y-%m-%d %H:%M:%S%.f%:z"] {
        if let Ok(dt) = DateTime::parse_from_str(t, f) {
            return Some(naive_to_nanos(dt.naive_utc()));
        }
    }
    let t = t.strip_suffix('Z').unwrap_or(t);
    parse_naive_datetime(t).map(naive_to_nanos)
}

/// Decode database timestamps strictly. Missing offsets and invalid dates stay unparsed.
pub fn parse_temporal(s: &str, logical: LogicalType) -> Option<Value> {
    match logical {
        LogicalType::Date => NaiveDate::parse_from_str(s, "%Y-%m-%d").ok().map(Value::from_naive_date),
        LogicalType::Time => NaiveTime::parse_from_str(s, "%H:%M:%S%.f").ok().map(Value::from_naive_time),
        LogicalType::Timestamp => {
            NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f").ok().map(Value::from_naive_datetime)
        }
        LogicalType::TimestampTz => DateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f%#z").ok().map(Value::from_utc),
        _ => None,
    }
}

/// Applies the profile to an already-coerced value.
pub fn normalize(v: Value, rule: &ColumnRule, profile: &Profile) -> Value {
    match v {
        Value::Text(mut s) => {
            if rule.fixed_char && profile.trim_char_padding {
                s.truncate(s.trim_end_matches(' ').len());
            }
            if profile.empty_string_is_null && s.is_empty() {
                return Value::Null;
            }
            if profile.unicode == UnicodeForm::Nfc {
                s = s.nfc().collect();
            }
            if profile.case_insensitive_text && !rule.is_key {
                s = s.to_lowercase();
            }
            Value::Text(s)
        }
        // Unmapped types compare by their lossless text form, so the same
        // value read as `text[]` on one engine and TEXT on another matches.
        Value::Other { text, .. } => normalize(Value::Text(text), rule, profile),
        Value::Bool(b) if profile.bool_as_int => normalize(Value::Int(i128::from(b)), rule, profile),
        // Scale 0: already in trimmed form.
        Value::Int(i) if profile.unify_numeric => Value::Decimal(Decimal::from_i128(i)),
        Value::Decimal(d) if profile.ignore_decimal_scale || profile.unify_numeric => {
            Value::Decimal(d.into_trimmed_scale())
        }
        Value::Float(x) => Value::Float(canonical_float(x, profile.float)),
        Value::Time(n) => {
            let p = profile.timestamp_precision.nanos();
            Value::Time(n.div_euclid(p) * p)
        }
        Value::Timestamp(n) => Value::Timestamp(truncate(n, profile)),
        Value::TimestampTz(n) => Value::TimestampTz(truncate(n, profile)),
        other => other,
    }
}

fn truncate(n: i128, profile: &Profile) -> i128 {
    let p = i128::from(profile.timestamp_precision.nanos());
    n.div_euclid(p) * p
}

fn canonical_float(x: f64, mode: FloatMode) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
    if x == 0.0 {
        return 0.0;
    }
    match mode {
        FloatMode::Exact => x,
        FloatMode::Significant(d) if x.is_finite() => {
            let d = usize::from(d.clamp(1, 17));
            format!("{:.*e}", d - 1, x).parse().unwrap_or(x)
        }
        FloatMode::Significant(_) => x,
    }
}

/// Result of preparing one raw value for comparison.
#[derive(Clone, Debug, PartialEq)]
pub struct Prepared {
    pub value: Value,
    /// The raw value could not be read as the comparison type; it is
    /// compared as-is and will almost certainly show up as a difference.
    pub coercion_failed: bool,
}

/// Coerces then normalises a raw value.
pub fn prepare(raw: &Value, rule: &ColumnRule, profile: &Profile) -> Prepared {
    match coerce(raw, rule.compare_as, profile) {
        Ok(v) => Prepared { value: normalize(v, rule, profile), coercion_failed: false },
        Err(_) => Prepared { value: normalize(raw.clone(), rule, profile), coercion_failed: true },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Precision;

    fn rule(t: LogicalType) -> ColumnRule {
        ColumnRule { compare_as: t, fixed_char: false, is_key: false }
    }

    #[test]
    fn cross_engine_unifies_common_mismatches() {
        let p = Profile::cross_engine();
        let r = rule(comparison_type(LogicalType::Int, LogicalType::Decimal, &p));
        assert_eq!(
            prepare(&Value::Int(3), &r, &p).value,
            prepare(&Value::Decimal(Decimal::parse("3.000").expect("d")), &r, &p).value
        );
        let r = rule(comparison_type(LogicalType::Bool, LogicalType::Int, &p));
        assert_eq!(prepare(&Value::Bool(true), &r, &p).value, prepare(&Value::Int(1), &r, &p).value);
    }

    #[test]
    fn sqlite_text_timestamps_meet_postgres_timestamptz() {
        let p = Profile::cross_engine();
        let r = rule(comparison_type(LogicalType::Text, LogicalType::TimestampTz, &p));
        assert_eq!(r.compare_as, LogicalType::TimestampTz);
        let a = prepare(&Value::Text("2024-05-01 10:00:00.123456789".into()), &r, &p).value;
        let b = prepare(&Value::Text("2024-05-01T13:00:00.123456+03:00".into()), &r, &p).value;
        assert_eq!(a, b);
    }

    #[test]
    fn precision_truncates_towards_negative_infinity() {
        let mut p = Profile::strict();
        p.timestamp_precision = Precision::Seconds;
        let r = rule(LogicalType::Timestamp);
        assert_eq!(normalize(Value::Timestamp(-1), &r, &p), Value::Timestamp(-1_000_000_000));
    }

    #[test]
    fn float_significant_digits() {
        let p = Profile::cross_engine();
        let r = rule(LogicalType::Float);
        let a = normalize(Value::Float(0.1 + 0.2), &r, &p);
        let b = normalize(Value::Float(0.3), &r, &p);
        assert_eq!(a, b);
        assert_eq!(normalize(Value::Float(-0.0), &r, &p), Value::Float(0.0));
    }

    #[test]
    fn sqlite_real_meets_decimal() {
        let p = Profile::cross_engine();
        let r = rule(LogicalType::Decimal);
        let a = prepare(&Value::Float(10.5), &r, &p);
        assert!(!a.coercion_failed);
        assert_eq!(a.value, prepare(&Value::Text("10.50".into()), &r, &p).value);
    }

    #[test]
    fn char_padding_and_coercion_failures() {
        let p = Profile::cross_engine();
        let r = ColumnRule { compare_as: LogicalType::Text, fixed_char: true, is_key: false };
        assert_eq!(prepare(&Value::Text("ab  ".into()), &r, &p).value, Value::Text("ab".into()));
        let r = rule(LogicalType::Uuid);
        assert!(prepare(&Value::Text("nope".into()), &r, &p).coercion_failed);
    }
    #[test]
    fn database_timestamp_offsets() {
        for text in ["1970-01-01 03:00:00.5+03", "1970-01-01 05:30:00.5+0530", "1969-12-31 20:30:00.5-03:30"] {
            assert_eq!(parse_temporal(text, LogicalType::TimestampTz), Some(Value::TimestampTz(500_000_000)));
        }
        assert!(parse_temporal("2023-02-29", LogicalType::Date).is_none());
        assert!(parse_temporal("2024-01-01 12:34:56", LogicalType::TimestampTz).is_none());
    }
}
