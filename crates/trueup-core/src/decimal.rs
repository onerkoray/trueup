//! Arbitrary-precision decimal with an explicit scale.
//!
//! Engines disagree on decimal precision (PostgreSQL `numeric` is unbounded,
//! SQL Server stops at 38 digits), so trueup carries decimals as digit
//! strings and never round-trips them through binary floating point.

use std::cmp::Ordering;
use std::fmt;

use serde::{Deserialize, Serialize};

/// `(-1)^negative × digits × 10^(-scale)`.
///
/// Invariants: `digits` is non-empty ASCII digits without leading zeros
/// (zero is `"0"`), and zero is never negative.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Decimal {
    negative: bool,
    digits: String,
    scale: u32,
}

/// Error returned when text is not a plain decimal number.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not a decimal number: {0:?}")]
pub struct ParseDecimalError(pub String);

impl Decimal {
    /// Parses `[+-]digits[.digits]` and scientific notation (`1.5e-3`).
    pub fn parse(input: &str) -> Result<Self, ParseDecimalError> {
        let err = || ParseDecimalError(input.to_owned());
        let s = input.trim();
        let (negative, s) = match s.as_bytes().first() {
            Some(b'-') => (true, &s[1..]),
            Some(b'+') => (false, &s[1..]),
            _ => (false, s),
        };
        let (mantissa, exponent) = match s.find(['e', 'E']) {
            Some(i) => (&s[..i], s[i + 1..].parse::<i64>().map_err(|_| err())?),
            None => (s, 0),
        };
        let (int_part, frac_part) = match mantissa.split_once('.') {
            Some((i, f)) => (i, f),
            None => (mantissa, ""),
        };
        if int_part.is_empty() && frac_part.is_empty() {
            return Err(err());
        }
        if !int_part.bytes().chain(frac_part.bytes()).all(|b| b.is_ascii_digit()) {
            return Err(err());
        }
        let mut digits = String::with_capacity(int_part.len() + frac_part.len());
        digits.push_str(int_part);
        digits.push_str(frac_part);
        let mut scale = frac_part.len() as i64 - exponent;
        if scale < 0 {
            digits.extend(std::iter::repeat_n('0', (-scale) as usize));
            scale = 0;
        }
        let scale = u32::try_from(scale).map_err(|_| err())?;
        Ok(Self::from_parts(negative, digits, scale))
    }

    fn from_parts(negative: bool, digits: String, scale: u32) -> Self {
        let trimmed = digits.trim_start_matches('0');
        let digits = if trimmed.is_empty() { "0".to_owned() } else { trimmed.to_owned() };
        let negative = negative && digits != "0";
        Self { negative, digits, scale }
    }

    /// Exact conversion from an integer.
    pub fn from_i128(v: i128) -> Self {
        Self::from_parts(v < 0, v.unsigned_abs().to_string(), 0)
    }

    /// Whether the value is negative.
    pub fn is_negative(&self) -> bool {
        self.negative
    }

    /// Number of digits after the decimal point.
    pub fn scale(&self) -> u32 {
        self.scale
    }

    /// Unscaled magnitude digits.
    pub fn digits(&self) -> &str {
        &self.digits
    }

    /// Removes insignificant trailing fractional zeros: `1.500` → `1.5`,
    /// `2.00` → `2`.
    pub fn trim_scale(&self) -> Self {
        let mut digits = self.digits.clone();
        let mut scale = self.scale;
        while scale > 0 && digits.len() > 1 && digits.ends_with('0') {
            digits.pop();
            scale -= 1;
        }
        if digits == "0" {
            scale = 0;
        }
        Self::from_parts(self.negative, digits, scale)
    }

    /// Lossy conversion, used only when a column pair is compared as float.
    pub fn to_f64(&self) -> f64 {
        self.to_string().parse().unwrap_or(f64::NAN)
    }

    /// Integer value if the decimal has no fractional part and fits.
    pub fn to_i128(&self) -> Option<i128> {
        let t = self.trim_scale();
        if t.scale != 0 {
            return None;
        }
        let m: i128 = t.digits.parse().ok()?;
        Some(if t.negative { -m } else { m })
    }

    fn cmp_magnitude(&self, other: &Self) -> Ordering {
        let scale = self.scale.max(other.scale);
        let a = pad(&self.digits, scale - self.scale);
        let b = pad(&other.digits, scale - other.scale);
        let a = a.trim_start_matches('0');
        let b = b.trim_start_matches('0');
        a.len().cmp(&b.len()).then_with(|| a.cmp(b))
    }
}

fn pad(digits: &str, zeros: u32) -> String {
    let mut s = String::with_capacity(digits.len() + zeros as usize);
    s.push_str(digits);
    s.extend(std::iter::repeat_n('0', zeros as usize));
    s
}

impl Decimal {
    /// Numeric order: `1.0` and `1.00` compare equal here even though they
    /// are distinct values (scale is part of identity until trimmed), which
    /// is why `Decimal` deliberately does not implement `Ord`.
    pub fn numeric_cmp(&self, other: &Self) -> Ordering {
        match (self.negative, other.negative) {
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
            (false, false) => self.cmp_magnitude(other),
            (true, true) => other.cmp_magnitude(self),
        }
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.negative {
            f.write_str("-")?;
        }
        let scale = self.scale as usize;
        if scale == 0 {
            return f.write_str(&self.digits);
        }
        let digits = if self.digits.len() <= scale { pad_left(&self.digits, scale + 1) } else { self.digits.clone() };
        let (i, frac) = digits.split_at(digits.len() - scale);
        write!(f, "{i}.{frac}")
    }
}

fn pad_left(digits: &str, width: usize) -> String {
    format!("{digits:0>width$}")
}
