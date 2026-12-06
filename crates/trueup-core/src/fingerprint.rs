//! Text-canonical row fingerprints that databases can compute in SQL
//! (ARCHITECTURE.md §7, docs/design/bisect.md).
//!
//! The BLAKE3 digests in [`crate::codec`] are trueup's internal identity of a
//! row, but no database can compute BLAKE3. Segment bisection needs a digest
//! that **both engines compute themselves**, so only fingerprints travel over
//! the network. This module defines that digest:
//!
//! ```text
//! field(v)  = "N"                                  if v is NULL
//!           = "V" ‖ byte_length(text(v)) ‖ ":" ‖ text(v)
//! row       = field(c1) ‖ field(c2) ‖ …             (column-pair order)
//! digest64  = first 8 bytes of MD5(row), big-endian
//! segment   = (rows, Σ digest64 >> 32, Σ digest64 & 0xffff_ffff)
//! ```
//!
//! `text(v)` is defined on *normalised* values (after coercion and the
//! comparison profile), so two values the profile calls equal have equal
//! text. Splitting each digest into 32-bit halves keeps every engine's
//! `SUM` exact without 128-bit integers.
//!
//! **The safety rule.** A fingerprint may report a difference that the
//! row-level comparison would not (a false positive only costs a segment
//! scan), but it must never report equality where the row-level comparison
//! would find a difference. Types whose SQL text cannot be made to agree
//! with trueup's normalisation (floats, JSON, unmapped types) are therefore
//! not fingerprintable, and tables using them fall back to streaming.

use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};

use crate::normalize::ColumnRule;
use crate::profile::{Profile, UnicodeForm};
use crate::value::{LogicalType, Value};

/// Bumped whenever `text(v)` or the field layout changes.
pub const FINGERPRINT_VERSION: u32 = 1;

/// Whether a column pair can take part in in-database fingerprints at all,
/// independent of engine.
pub fn rule_supported(rule: &ColumnRule, profile: &Profile) -> bool {
    use LogicalType as L;
    match rule.compare_as {
        L::Bool | L::Int | L::Decimal | L::Bytes | L::Date | L::Time | L::Timestamp | L::TimestampTz | L::Uuid => true,
        L::Text => profile.unicode == UnicodeForm::None && (!profile.case_insensitive_text || rule.is_key),
        L::Float | L::Json | L::Other => false,
    }
}

/// Whether a side whose native logical type is `side` can produce the
/// canonical text for `rule` in SQL. Only conversions SQL can mirror
/// exactly are allowed; everything else must stream.
pub fn side_supported(side: LogicalType, rule: &ColumnRule, profile: &Profile) -> bool {
    use LogicalType as L;
    match (rule.compare_as, side) {
        (a, b) if a == b => true,
        (L::Decimal, L::Int | L::Bool) | (L::Int, L::Bool) => true,
        (L::Uuid, L::Text) => true,
        (L::Timestamp, L::TimestampTz) | (L::TimestampTz, L::Timestamp) => profile.naive_timestamp_as_utc,
        _ => false,
    }
}

/// `text(v)` for a normalised, non-null value; `None` if not fingerprintable.
pub fn canonical_text(v: &Value) -> Option<String> {
    Some(match v {
        Value::Null => return None,
        Value::Bool(b) => if *b { "1" } else { "0" }.to_owned(),
        Value::Int(i) => i.to_string(),
        Value::Decimal(d) => d.to_string(),
        Value::Text(s) => s.clone(),
        Value::Bytes(b) => hex::encode(b),
        Value::Date(d) => d.to_string(),
        Value::Time(n) => n.to_string(),
        Value::Timestamp(n) | Value::TimestampTz(n) => n.to_string(),
        Value::Uuid(u) => hex::encode(u),
        Value::Float(_) | Value::Json(_) | Value::Other { .. } => return None,
    })
}

/// Appends `field(v)`. Returns `None` for non-fingerprintable values.
pub fn push_field(out: &mut Vec<u8>, v: &Value) -> Option<()> {
    if v.is_null() {
        out.push(b'N');
        return Some(());
    }
    let text = canonical_text(v)?;
    out.push(b'V');
    out.extend_from_slice(text.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(text.as_bytes());
    Some(())
}

/// The canonical row string (exposed for conformance tests and debugging).
pub fn row_text(prepared: &[Value]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(16 * prepared.len());
    for v in prepared {
        push_field(&mut out, v)?;
    }
    Some(out)
}

/// `digest64` of a row of normalised values.
pub fn row_digest64(prepared: &[Value]) -> Option<u64> {
    let text = row_text(prepared)?;
    Some(digest64(&text))
}

/// First 8 bytes of MD5, big-endian (the order in which SQL reads hex).
pub fn digest64(bytes: &[u8]) -> u64 {
    let d = Md5::digest(bytes);
    let mut first = [0u8; 8];
    first.copy_from_slice(&d[..8]);
    u64::from_be_bytes(first)
}

/// Order-independent fingerprint of a set of rows, as engines compute it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SegmentFingerprint {
    pub rows: u64,
    pub sum_hi: u128,
    pub sum_lo: u128,
}

impl SegmentFingerprint {
    pub fn add(&mut self, digest: u64) {
        self.rows += 1;
        self.sum_hi += u128::from(digest >> 32);
        self.sum_lo += u128::from(digest & 0xffff_ffff);
    }

    /// Parses the three aggregates as engines return them (decimal text;
    /// `SUM` over an empty set is NULL, read as zero).
    pub fn from_parts(rows: &str, hi: Option<&str>, lo: Option<&str>) -> Option<Self> {
        let p = |s: Option<&str>| -> Option<u128> {
            match s.map(str::trim) {
                None | Some("") => Some(0),
                Some(t) => t.split('.').next()?.parse().ok(),
            }
        };
        Some(Self { rows: rows.trim().parse().ok()?, sum_hi: p(hi)?, sum_lo: p(lo)? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decimal::Decimal;

    #[test]
    fn layout_is_length_prefixed() {
        let row = [Value::Text("a:b".into()), Value::Null, Value::Int(-5)];
        assert_eq!(row_text(&row).expect("text"), b"V3:a:bNV2:-5");
        // "ab" + "c" must not collide with "a" + "bc".
        let a = row_digest64(&[Value::Text("ab".into()), Value::Text("c".into())]);
        let b = row_digest64(&[Value::Text("a".into()), Value::Text("bc".into())]);
        assert_ne!(a, b);
    }

    #[test]
    fn byte_length_not_char_length() {
        assert_eq!(row_text(&[Value::Text("é".into())]).expect("text"), "V2:é".as_bytes());
    }

    #[test]
    fn digest_is_md5_prefix() {
        // md5("") = d41d8cd98f00b204e9800998ecf8427e
        assert_eq!(digest64(b""), 0xd41d_8cd9_8f00_b204);
    }

    #[test]
    fn unsupported_values() {
        assert!(row_digest64(&[Value::Float(1.0)]).is_none());
        assert!(canonical_text(&Value::Decimal(Decimal::parse("1.50").expect("d"))).is_some());
    }

    #[test]
    fn segment_parts() {
        let mut f = SegmentFingerprint::default();
        f.add(0xffff_ffff_0000_0001);
        f.add(0x0000_0001_ffff_ffff);
        assert_eq!(f, SegmentFingerprint { rows: 2, sum_hi: 0x1_0000_0000, sum_lo: 0x1_0000_0000 });
        assert_eq!(SegmentFingerprint::from_parts("0", None, None), Some(SegmentFingerprint::default()));
        assert_eq!(SegmentFingerprint::from_parts("2", Some("4294967296"), Some("4294967296.0000")), Some(f));
    }

    #[test]
    fn mixed_naive_and_zoned_need_the_profile_flag() {
        let rule = ColumnRule { compare_as: LogicalType::TimestampTz, fixed_char: false, is_key: false };
        assert!(side_supported(LogicalType::Timestamp, &rule, &Profile::cross_engine()));
        assert!(!side_supported(LogicalType::Timestamp, &rule, &Profile::strict()));
    }
}
