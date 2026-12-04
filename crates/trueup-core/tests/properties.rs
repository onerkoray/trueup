use proptest::prelude::*;
use std::cmp::Ordering;
use trueup_core::{Decimal, Value, value_cmp};

proptest! {
    #[test]
    fn decimal_parse_display_round_trip(i in any::<i64>(), scale in 0u32..12) {
        let s = Decimal::from_i128(i128::from(i)).to_string();
        let d = Decimal::parse(&format!("{s}e-{scale}")).expect("parse");
        let back = Decimal::parse(&d.to_string()).expect("reparse");
        prop_assert_eq!(d, back);
    }

    #[test]
    fn decimal_order_matches_integer_order(a in any::<i64>(), b in any::<i64>()) {
        let da = Decimal::from_i128(i128::from(a));
        let db = Decimal::from_i128(i128::from(b));
        prop_assert_eq!(da.numeric_cmp(&db), a.cmp(&b));
    }

    #[test]
    fn trim_scale_preserves_value(i in any::<i32>(), zeros in 0usize..6) {
        let text = format!("{i}.{}", "0".repeat(zeros + 1));
        let d = Decimal::parse(&text).expect("parse");
        prop_assert_eq!(d.trim_scale().numeric_cmp(&d), Ordering::Equal);
        prop_assert_eq!(d.trim_scale().scale(), 0);
    }

    #[test]
    fn text_order_is_code_point_order(a in ".*", b in ".*") {
        let expected = a.chars().cmp(b.chars());
        prop_assert_eq!(value_cmp(&Value::Text(a), &Value::Text(b)), expected);
    }
}
