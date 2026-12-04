//! Comparison profiles (ARCHITECTURE.md §4).

use serde::{Deserialize, Serialize};

/// Precision at which timestamps and times are compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Precision {
    Nanos,
    Micros,
    Millis,
    Seconds,
}

impl Precision {
    pub fn nanos(self) -> i64 {
        match self {
            Precision::Nanos => 1,
            Precision::Micros => 1_000,
            Precision::Millis => 1_000_000,
            Precision::Seconds => 1_000_000_000,
        }
    }
}

/// How floating-point values are compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "mode", content = "digits")]
pub enum FloatMode {
    /// Bit-exact (after canonicalising NaN and -0.0).
    Exact,
    /// Rounded to this many significant decimal digits (1..=17).
    Significant(u8),
}

/// Unicode normalisation applied to text before comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnicodeForm {
    None,
    Nfc,
}

/// Every decision that changes what "equal" means.
///
/// Profiles are recorded in reports and plan files, so a result can always be
/// traced back to the rules that produced it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub timestamp_precision: Precision,
    pub float: FloatMode,
    /// Compare `INT 1` and `NUMERIC 1.0` as equal numbers.
    pub unify_numeric: bool,
    /// Ignore insignificant trailing zeros in decimals (`1.50` = `1.5`).
    pub ignore_decimal_scale: bool,
    /// Treat booleans as `0`/`1` integers (MySQL `TINYINT(1)`).
    pub bool_as_int: bool,
    /// Treat `''` as `NULL` (Oracle semantics).
    pub empty_string_is_null: bool,
    /// Strip trailing spaces from fixed-width `CHAR(n)` columns.
    pub trim_char_padding: bool,
    pub unicode: UnicodeForm,
    /// Compare text case-insensitively (only for non-key columns).
    pub case_insensitive_text: bool,
    /// Interpret timestamps without zone as UTC when the other side has one.
    pub naive_timestamp_as_utc: bool,
}

impl Profile {
    /// Bit-for-bit comparison. Use between two databases of the same engine.
    pub fn strict() -> Self {
        Self {
            name: "strict".into(),
            timestamp_precision: Precision::Nanos,
            float: FloatMode::Exact,
            unify_numeric: false,
            ignore_decimal_scale: false,
            bool_as_int: false,
            empty_string_is_null: false,
            trim_char_padding: false,
            unicode: UnicodeForm::None,
            case_insensitive_text: false,
            naive_timestamp_as_utc: false,
        }
    }

    /// Sensible defaults for comparing different engines.
    pub fn cross_engine() -> Self {
        Self {
            name: "cross-engine".into(),
            timestamp_precision: Precision::Micros,
            float: FloatMode::Significant(15),
            unify_numeric: true,
            ignore_decimal_scale: true,
            bool_as_int: true,
            empty_string_is_null: false,
            trim_char_padding: true,
            unicode: UnicodeForm::None,
            case_insensitive_text: false,
            naive_timestamp_as_utc: true,
        }
    }

    /// Looks a built-in profile up by name.
    pub fn by_name(name: &str) -> Option<Self> {
        match name {
            "strict" => Some(Self::strict()),
            "cross-engine" | "cross_engine" => Some(Self::cross_engine()),
            _ => None,
        }
    }
}

impl Default for Profile {
    fn default() -> Self {
        Self::cross_engine()
    }
}
