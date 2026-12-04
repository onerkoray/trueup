//! Canonical encoding, row digests and key ordering (ARCHITECTURE.md §5–6).

use std::cmp::Ordering;

use serde::{Deserialize, Serialize};

use crate::value::Value;

/// Bumped whenever the byte layout below changes. Golden vectors pin it.
pub const CODEC_VERSION: u32 = 1;

mod tag {
    pub const NULL: u8 = 0;
    pub const BOOL: u8 = 1;
    pub const INT: u8 = 2;
    pub const DECIMAL: u8 = 3;
    pub const FLOAT: u8 = 4;
    pub const TEXT: u8 = 5;
    pub const BYTES: u8 = 6;
    pub const DATE: u8 = 7;
    pub const TIME: u8 = 8;
    pub const TIMESTAMP: u8 = 9;
    pub const TIMESTAMPTZ: u8 = 10;
    pub const UUID: u8 = 11;
    pub const JSON: u8 = 12;
    pub const OTHER: u8 = 13;
}

fn put_len(out: &mut Vec<u8>, mut n: usize) {
    loop {
        let byte = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_len(out, b.len());
    out.extend_from_slice(b);
}

/// Appends the canonical encoding of an already *normalised* value.
pub fn encode_into(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Null => out.push(tag::NULL),
        Value::Bool(b) => {
            out.push(tag::BOOL);
            out.push(u8::from(*b));
        }
        Value::Int(i) => {
            out.push(tag::INT);
            out.extend_from_slice(&i.to_le_bytes());
        }
        Value::Decimal(d) => {
            out.push(tag::DECIMAL);
            out.push(u8::from(d.is_negative()));
            put_len(out, d.scale() as usize);
            put_bytes(out, d.digits().as_bytes());
        }
        Value::Float(x) => {
            out.push(tag::FLOAT);
            let bits = if x.is_nan() {
                f64::NAN.to_bits()
            } else if *x == 0.0 {
                0
            } else {
                x.to_bits()
            };
            out.extend_from_slice(&bits.to_le_bytes());
        }
        Value::Text(s) => {
            out.push(tag::TEXT);
            put_bytes(out, s.as_bytes());
        }
        Value::Bytes(b) => {
            out.push(tag::BYTES);
            put_bytes(out, b);
        }
        Value::Date(d) => {
            out.push(tag::DATE);
            out.extend_from_slice(&d.to_le_bytes());
        }
        Value::Time(n) => {
            out.push(tag::TIME);
            out.extend_from_slice(&n.to_le_bytes());
        }
        Value::Timestamp(n) => {
            out.push(tag::TIMESTAMP);
            out.extend_from_slice(&n.to_le_bytes());
        }
        Value::TimestampTz(n) => {
            out.push(tag::TIMESTAMPTZ);
            out.extend_from_slice(&n.to_le_bytes());
        }
        Value::Uuid(u) => {
            out.push(tag::UUID);
            out.extend_from_slice(u);
        }
        Value::Json(j) => {
            out.push(tag::JSON);
            let mut s = String::new();
            canonical_json(j, &mut s);
            put_bytes(out, s.as_bytes());
        }
        Value::Other { type_name, text } => {
            out.push(tag::OTHER);
            put_bytes(out, type_name.as_bytes());
            put_bytes(out, text.as_bytes());
        }
    }
}

/// JSON with object keys sorted recursively; numbers in serde_json's
/// shortest round-trip form.
fn canonical_json(v: &serde_json::Value, out: &mut String) {
    use serde_json::Value as J;
    match v {
        J::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&J::String(k.clone()).to_string());
                out.push(':');
                canonical_json(&map[k], out);
            }
            out.push('}');
        }
        J::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical_json(item, out);
            }
            out.push(']');
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

/// Canonical encoding of a single normalised value.
pub fn encode(v: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    encode_into(v, &mut out);
    out
}

/// Equality of two normalised values: equal canonical encodings.
pub fn canonical_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Text(x), Value::Text(y)) => x == y,
        (Value::Decimal(x), Value::Decimal(y)) => x == y,
        _ => encode(a) == encode(b),
    }
}

/// 128-bit digest of a normalised row.
pub fn row_digest(row: &[Value]) -> u128 {
    let mut hasher = blake3::Hasher::new();
    let mut buf = Vec::with_capacity(64);
    for v in row {
        buf.clear();
        encode_into(v, &mut buf);
        hasher.update(&buf);
    }
    let mut first = [0u8; 16];
    first.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
    u128::from_le_bytes(first)
}

/// Order-independent fingerprint of a multiset of rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint {
    pub rows: u64,
    #[serde(with = "u128_hex")]
    pub sum: u128,
}

impl Fingerprint {
    pub fn add(&mut self, digest: u128) {
        self.rows += 1;
        self.sum = self.sum.wrapping_add(digest);
    }

    pub fn combine(self, other: Self) -> Self {
        Self { rows: self.rows + other.rows, sum: self.sum.wrapping_add(other.sum) }
    }
}

mod u128_hex {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &u128, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format!("{v:032x}"))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u128, D::Error> {
        u128::from_str_radix(&String::deserialize(d)?, 16).map_err(serde::de::Error::custom)
    }
}

fn rank(v: &Value) -> u8 {
    match v {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Int(_) | Value::Decimal(_) | Value::Float(_) => 2,
        Value::Text(_) => 3,
        Value::Bytes(_) => 4,
        Value::Date(_) => 5,
        Value::Time(_) => 6,
        Value::Timestamp(_) => 7,
        Value::TimestampTz(_) => 8,
        Value::Uuid(_) => 9,
        Value::Json(_) => 10,
        Value::Other { .. } => 11,
    }
}

/// Total order on normalised key values.
///
/// Matches what the engines produce under a binary collation: numbers
/// numerically, text by UTF-8 bytes (= code point order), bytes and UUIDs
/// lexicographically, temporal values chronologically. Mixed numeric
/// variants are compared numerically.
pub fn value_cmp(a: &Value, b: &Value) -> Ordering {
    use crate::decimal::Decimal;
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (Value::Decimal(x), Value::Decimal(y)) => x.numeric_cmp(y),
        (Value::Int(x), Value::Decimal(y)) => Decimal::from_i128(*x).numeric_cmp(y),
        (Value::Decimal(x), Value::Int(y)) => x.numeric_cmp(&Decimal::from_i128(*y)),
        (Value::Float(x), Value::Float(y)) => x.total_cmp(y),
        (Value::Float(x), Value::Int(y)) => x.total_cmp(&(*y as f64)),
        (Value::Int(x), Value::Float(y)) => (*x as f64).total_cmp(y),
        (Value::Float(x), Value::Decimal(y)) => x.total_cmp(&y.to_f64()),
        (Value::Decimal(x), Value::Float(y)) => x.to_f64().total_cmp(y),
        (Value::Text(x), Value::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Value::Bytes(x), Value::Bytes(y)) => x.cmp(y),
        (Value::Date(x), Value::Date(y)) => x.cmp(y),
        (Value::Time(x), Value::Time(y)) => x.cmp(y),
        (Value::Timestamp(x), Value::Timestamp(y)) | (Value::TimestampTz(x), Value::TimestampTz(y)) => x.cmp(y),
        (Value::Uuid(x), Value::Uuid(y)) => x.cmp(y),
        _ => rank(a).cmp(&rank(b)).then_with(|| encode(a).cmp(&encode(b))),
    }
}

/// Lexicographic order on composite keys.
pub fn key_cmp(a: &[Value], b: &[Value]) -> Ordering {
    for (x, y) in a.iter().zip(b) {
        match value_cmp(x, y) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    a.len().cmp(&b.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decimal::Decimal;

    #[test]
    fn json_key_order_does_not_matter() {
        let a: serde_json::Value = serde_json::from_str(r#"{"b":1,"a":[{"y":2,"x":1}]}"#).expect("json");
        let b: serde_json::Value = serde_json::from_str(r#"{"a":[{"x":1,"y":2}],"b":1}"#).expect("json");
        assert!(canonical_eq(&Value::Json(a), &Value::Json(b)));
    }

    #[test]
    fn text_orders_by_code_point() {
        // "Z" < "a" < "é" in binary collation, unlike most locale collations.
        let z = Value::Text("Z".into());
        let a = Value::Text("a".into());
        let e = Value::Text("é".into());
        assert_eq!(value_cmp(&z, &a), Ordering::Less);
        assert_eq!(value_cmp(&a, &e), Ordering::Less);
    }

    #[test]
    fn numeric_keys_compare_across_variants() {
        let d = Value::Decimal(Decimal::parse("10.5").expect("d"));
        assert_eq!(value_cmp(&Value::Int(10), &d), Ordering::Less);
        assert_eq!(value_cmp(&Value::Int(11), &d), Ordering::Greater);
    }

    #[test]
    fn fingerprint_is_order_independent() {
        let rows = [vec![Value::Int(1)], vec![Value::Int(2)], vec![Value::Int(3)]];
        let mut f1 = Fingerprint::default();
        let mut f2 = Fingerprint::default();
        for r in &rows {
            f1.add(row_digest(r));
        }
        for r in rows.iter().rev() {
            f2.add(row_digest(r));
        }
        assert_eq!(f1, f2);
    }

    #[test]
    fn column_boundaries_are_unambiguous() {
        let a = [Value::Text("ab".into()), Value::Text("c".into())];
        let b = [Value::Text("a".into()), Value::Text("bc".into())];
        assert_ne!(row_digest(&a), row_digest(&b));
    }
}
