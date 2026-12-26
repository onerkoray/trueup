//! The engine-neutral value model (ARCHITECTURE.md §3).

use std::fmt;

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use serde::{Deserialize, Serialize};

use crate::decimal::Decimal;

pub(crate) const NANOS_PER_SEC: i128 = 1_000_000_000;
pub(crate) const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;

/// Logical type of a column, independent of the engine that stores it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogicalType {
    Bool,
    Int,
    Decimal,
    Float,
    Text,
    Bytes,
    Date,
    Time,
    Timestamp,
    TimestampTz,
    Uuid,
    Json,
    Other,
}

impl LogicalType {
    /// How strongly typed a logical type is. When two engines disagree about
    /// a column, values are coerced towards the stronger type.
    pub(crate) fn strength(self) -> u8 {
        match self {
            LogicalType::Text | LogicalType::Other => 0,
            LogicalType::Bytes => 1,
            LogicalType::Bool => 2,
            LogicalType::Int => 3,
            LogicalType::Decimal => 4,
            LogicalType::Float => 5,
            LogicalType::Json => 6,
            LogicalType::Uuid => 7,
            LogicalType::Date => 8,
            LogicalType::Time => 8,
            LogicalType::Timestamp => 9,
            LogicalType::TimestampTz => 10,
        }
    }
}

/// A single cell value.
///
/// Serialised in plan files with an explicit tag so a plan round-trips
/// without loss (floats keep their bit pattern, decimals their scale).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v", rename_all = "snake_case")]
pub enum Value {
    Null,
    Bool(bool),
    #[serde(with = "i128_str")]
    Int(i128),
    Decimal(Decimal),
    #[serde(with = "f64_bits")]
    Float(f64),
    Text(String),
    #[serde(with = "hex_bytes")]
    Bytes(Vec<u8>),
    /// Days since 1970-01-01.
    Date(i32),
    /// Nanoseconds since midnight.
    Time(i64),
    /// Nanoseconds since 1970-01-01T00:00:00, no time zone.
    #[serde(with = "i128_str")]
    Timestamp(i128),
    /// Nanoseconds since 1970-01-01T00:00:00Z.
    #[serde(with = "i128_str")]
    TimestampTz(i128),
    #[serde(with = "hex_uuid")]
    Uuid([u8; 16]),
    Json(serde_json::Value),
    /// Lossless fallback for types without a native mapping.
    Other {
        type_name: String,
        text: String,
    },
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// The logical type of this value; `None` for `Null`.
    pub fn logical_type(&self) -> Option<LogicalType> {
        Some(match self {
            Value::Null => return None,
            Value::Bool(_) => LogicalType::Bool,
            Value::Int(_) => LogicalType::Int,
            Value::Decimal(_) => LogicalType::Decimal,
            Value::Float(_) => LogicalType::Float,
            Value::Text(_) => LogicalType::Text,
            Value::Bytes(_) => LogicalType::Bytes,
            Value::Date(_) => LogicalType::Date,
            Value::Time(_) => LogicalType::Time,
            Value::Timestamp(_) => LogicalType::Timestamp,
            Value::TimestampTz(_) => LogicalType::TimestampTz,
            Value::Uuid(_) => LogicalType::Uuid,
            Value::Json(_) => LogicalType::Json,
            Value::Other { .. } => LogicalType::Other,
        })
    }

    pub fn from_naive_date(d: NaiveDate) -> Self {
        Value::Date(date_to_days(d))
    }

    pub fn from_naive_time(t: NaiveTime) -> Self {
        Value::Time(i64::from(t.num_seconds_from_midnight()) * 1_000_000_000 + i64::from(t.nanosecond()))
    }

    pub fn from_naive_datetime(dt: NaiveDateTime) -> Self {
        Value::Timestamp(naive_to_nanos(dt))
    }

    pub fn from_utc<Tz: chrono::TimeZone>(dt: DateTime<Tz>) -> Self {
        Value::TimestampTz(naive_to_nanos(dt.naive_utc()))
    }
}

pub(crate) fn date_to_days(d: NaiveDate) -> i32 {
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).expect("valid epoch");
    (d - epoch).num_days() as i32
}

pub(crate) fn naive_to_nanos(dt: NaiveDateTime) -> i128 {
    let utc = dt.and_utc();
    i128::from(utc.timestamp()) * NANOS_PER_SEC + i128::from(utc.timestamp_subsec_nanos())
}

pub(crate) fn nanos_to_naive(n: i128) -> Option<NaiveDateTime> {
    let secs = i64::try_from(n.div_euclid(NANOS_PER_SEC)).ok()?;
    let nanos = n.rem_euclid(NANOS_PER_SEC) as u32;
    DateTime::from_timestamp(secs, nanos).map(|d| d.naive_utc())
}

pub(crate) fn days_to_date(days: i32) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(1970, 1, 1)?.checked_add_signed(chrono::Duration::days(i64::from(days)))
}

/// Formats a fractional-second timestamp with the minimal number of digits.
fn fmt_nanos_frac(f: &mut fmt::Formatter<'_>, nanos: u32) -> fmt::Result {
    if nanos == 0 {
        return Ok(());
    }
    let s = format!("{nanos:09}");
    write!(f, ".{}", s.trim_end_matches('0'))
}

/// Human/SQL-literal form. This is the text used when rendering literals, so
/// every variant must round-trip through the engines' text input functions.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("NULL"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Int(i) => write!(f, "{i}"),
            Value::Decimal(d) => write!(f, "{d}"),
            Value::Float(x) => {
                if x.is_nan() {
                    f.write_str("NaN")
                } else if x.is_infinite() {
                    f.write_str(if *x > 0.0 { "Infinity" } else { "-Infinity" })
                } else {
                    f.write_str(ryu::Buffer::new().format(*x))
                }
            }
            Value::Text(s) => f.write_str(s),
            Value::Bytes(b) => write!(f, "\\x{}", hex::encode(b)),
            Value::Date(d) => match days_to_date(*d) {
                Some(d) => write!(f, "{}", d.format("%Y-%m-%d")),
                None => write!(f, "<date {d}>"),
            },
            Value::Time(n) => {
                let secs = n.div_euclid(1_000_000_000);
                let nanos = n.rem_euclid(1_000_000_000) as u32;
                write!(f, "{:02}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60)?;
                fmt_nanos_frac(f, nanos)
            }
            Value::Timestamp(n) | Value::TimestampTz(n) => match nanos_to_naive(*n) {
                Some(dt) => {
                    write!(f, "{}", dt.format("%Y-%m-%d %H:%M:%S"))?;
                    fmt_nanos_frac(f, dt.nanosecond())?;
                    if matches!(self, Value::TimestampTz(_)) {
                        f.write_str("+00")?;
                    }
                    Ok(())
                }
                None => write!(f, "<timestamp {n}>"),
            },
            Value::Uuid(u) => {
                let h = hex::encode(u);
                write!(f, "{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
            }
            Value::Json(j) => write!(f, "{j}"),
            Value::Other { text, .. } => f.write_str(text),
        }
    }
}

mod i128_str {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &i128, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&v.to_string())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<i128, D::Error> {
        String::deserialize(d)?.parse().map_err(serde::de::Error::custom)
    }
}

mod f64_bits {
    use serde::{Deserialize, Deserializer, Serializer};

    /// Floats are stored as their bit pattern (hex) so NaN payloads, -0.0
    /// and the last ulp survive a plan file round trip.
    pub fn serialize<S: Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format!("{:016x}", v.to_bits()))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
        let s = String::deserialize(d)?;
        u64::from_str_radix(&s, 16).map(f64::from_bits).map_err(serde::de::Error::custom)
    }
}

mod hex_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex::encode(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        hex::decode(String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

mod hex_uuid {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8; 16], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex::encode(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 16], D::Error> {
        let bytes = hex::decode(String::deserialize(d)?).map_err(serde::de::Error::custom)?;
        bytes.try_into().map_err(|_| serde::de::Error::custom("uuid must be 16 bytes"))
    }
}

impl From<time::Date> for Value {
    fn from(date: time::Date) -> Self {
        Self::Date((date - time::OffsetDateTime::UNIX_EPOCH.date()).whole_days() as i32)
    }
}
impl From<time::Time> for Value {
    fn from(t: time::Time) -> Self {
        Self::Time((t - time::Time::MIDNIGHT).whole_nanoseconds() as i64)
    }
}
impl From<time::PrimitiveDateTime> for Value {
    fn from(dt: time::PrimitiveDateTime) -> Self {
        Self::Timestamp(dt.assume_utc().unix_timestamp_nanos())
    }
}
impl From<time::OffsetDateTime> for Value {
    fn from(dt: time::OffsetDateTime) -> Self {
        Self::TimestampTz(dt.unix_timestamp_nanos())
    }
}

#[test]
fn driver_values_match_chrono_before_epoch() {
    let old = NaiveDate::from_ymd_opt(1969, 12, 31)
        .expect("valid date")
        .and_hms_nano_opt(23, 59, 59, 999_999_999)
        .expect("last nanosecond of the day");
    let new = time::OffsetDateTime::from_unix_timestamp_nanos(-1).expect("instant just before epoch");
    assert_eq!(Value::from_naive_date(old.date()), Value::from(new.date()));
    assert_eq!(Value::from_naive_time(old.time()), Value::from(new.time()));
    assert_eq!(Value::from_naive_datetime(old), Value::from(new.date().with_time(new.time())));
    let local = old.and_utc().with_timezone(&chrono::FixedOffset::east_opt(19800).expect("valid UTC offset"));
    assert_eq!(Value::from_utc(local), Value::from(new));
    assert_eq!(Value::from(new), Value::TimestampTz(-1));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_round_trip_shapes() {
        let d = NaiveDate::from_ymd_opt(2024, 2, 29).expect("date");
        assert_eq!(Value::from_naive_date(d).to_string(), "2024-02-29");
        let dt = d.and_hms_nano_opt(13, 5, 9, 120_000_000).expect("dt");
        assert_eq!(Value::from_naive_datetime(dt).to_string(), "2024-02-29 13:05:09.12");
        assert_eq!(Value::Time(3_600_000_000_001).to_string(), "01:00:00.000000001");
        assert_eq!(Value::Bytes(vec![0, 255]).to_string(), "\\x00ff");
        assert_eq!(Value::Float(0.1).to_string(), "0.1");
    }

    #[test]
    fn pre_epoch_timestamps() {
        let dt = NaiveDate::from_ymd_opt(1969, 12, 31)
            .and_then(|d| d.and_hms_nano_opt(23, 59, 59, 500_000_000))
            .expect("dt");
        let v = Value::from_naive_datetime(dt);
        assert_eq!(v, Value::Timestamp(-500_000_000));
        assert_eq!(v.to_string(), "1969-12-31 23:59:59.5");
    }

    #[test]
    fn serde_is_lossless() {
        let values = vec![
            Value::Float(-0.0),
            Value::Float(f64::from_bits(0x7ff8_0000_0000_0001)),
            Value::Int(i128::MIN),
            Value::Decimal(Decimal::parse("1.500").expect("dec")),
            Value::Uuid([7; 16]),
            Value::Bytes(vec![1, 2, 3]),
        ];
        let json = serde_json::to_string(&values).expect("ser");
        let back: Vec<Value> = serde_json::from_str(&json).expect("de");
        for (a, b) in values.iter().zip(&back) {
            match (a, b) {
                (Value::Float(x), Value::Float(y)) => assert_eq!(x.to_bits(), y.to_bits()),
                _ => assert_eq!(a, b),
            }
        }
    }
}
