//! Golden vectors freezing the canonical encoding (CODEC_VERSION 1).
//! Changing any expected value here is a breaking change: bump CODEC_VERSION.

use trueup_core::codec::encode;
use trueup_core::{CODEC_VERSION, Decimal, Value, row_digest};

#[test]
fn codec_version_is_pinned() {
    assert_eq!(CODEC_VERSION, 1);
}

#[test]
fn value_encodings() {
    let cases: Vec<(Value, &str)> = vec![
        (Value::Null, "00"),
        (Value::Bool(true), "0101"),
        (Value::Int(-1), "02ffffffffffffffffffffffffffffffff"),
        (Value::Decimal(Decimal::parse("-12.50").expect("dec")), "0301020431323530"),
        (Value::Float(-0.0), "040000000000000000"),
        (Value::Text("é".into()), "0502c3a9"),
        (Value::Bytes(vec![0xde, 0xad]), "0602dead"),
        (Value::Date(-1), "07ffffffff"),
        (Value::Uuid([0xab; 16]), "0babababababababababababababababab"),
        (Value::Json(serde_json::json!({"b": 1, "a": null})), "0c107b2261223a6e756c6c2c2262223a317d"),
    ];
    for (v, hex) in cases {
        assert_eq!(hex::encode(encode(&v)), hex, "{v:?}");
    }
}

#[test]
fn row_digest_vector() {
    let row = [Value::Int(1), Value::Text("trueup".into()), Value::Null];
    assert_eq!(format!("{:032x}", row_digest(&row)), GOLDEN_ROW_DIGEST);
}

const GOLDEN_ROW_DIGEST: &str = "2238afdb9fba7053790da91aff97f5dc";
