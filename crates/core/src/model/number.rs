use std::{cmp::Ordering, error::Error, fmt};

pub(crate) const COEFFICIENT_DIGITS_MAX: usize = 4096;

/// A decimal normalized to a sign, coefficient and base-ten exponent.
///
/// The coefficient omits leading and trailing zeroes. Zero has an empty
/// coefficient, positive sign and exponent zero.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NumberKey {
    negative: bool,
    coefficient: Box<str>,
    exponent: i64,
}

/// A numeric token outside the supported decimal representation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NumberError {
    InvalidToken,
    CoefficientTooLong,
    ExponentOutOfRange,
}

impl fmt::Display for NumberError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidToken => formatter.write_str("invalid decimal number token"),
            Self::CoefficientTooLong => {
                write!(
                    formatter,
                    "decimal number exceeds {COEFFICIENT_DIGITS_MAX} coefficient digits"
                )
            }
            Self::ExponentOutOfRange => formatter.write_str("decimal number exponent exceeds i64"),
        }
    }
}

impl Error for NumberError {}

impl NumberKey {
    /// Test exact divisibility by a strictly positive decimal, without expanding its exponent.
    pub fn is_multiple_of(&self, divisor: &Self) -> bool {
        divisor.divides_coefficient(self.exponent, &self.coefficient)
    }

    /// The flat dictionary can borrow the normalized coefficient directly from its key.
    pub(crate) fn divides_coefficient(&self, exponent: i64, digits: &str) -> bool {
        assert!(
            !self.negative && !self.coefficient.is_empty(),
            "multiple_of divisor must be strictly positive"
        );
        if digits.is_empty() {
            return true;
        }
        let delta = i128::from(exponent) - i128::from(self.exponent);
        // A normalized coefficient has no trailing zero to cancel a negative scale.
        delta >= 0 && super::decimal_div::divisible(digits, &self.coefficient, delta as u128)
    }

    /// Whether this normalized decimal is a whole number, including zero.
    pub fn is_integer(&self) -> bool {
        debug_assert!(!self.coefficient.ends_with('0'));
        debug_assert!(!self.coefficient.is_empty() || self.exponent == 0);
        self.exponent >= 0
    }

    pub(crate) fn to_decimal_string(&self) -> String {
        let (negative, exp, digits) = self.parts();
        if digits.is_empty() {
            return "0".into();
        }
        let sign = if negative { "-" } else { "" };
        if !(-6..=20).contains(&exp)
            || digits.len().saturating_add(exp.max(0) as usize) > COEFFICIENT_DIGITS_MAX
        {
            return format!("{sign}{digits}e{exp}");
        }
        if exp >= 0 {
            return format!("{sign}{digits}{}", "0".repeat(exp as usize));
        }
        let places = (-exp) as usize;
        if places >= digits.len() {
            return format!("{sign}0.{}{digits}", "0".repeat(places - digits.len()));
        }
        let (whole, frac) = digits.split_at(digits.len() - places);
        format!("{sign}{whole}.{frac}")
    }

    pub(crate) fn payload_bytes(&self) -> u64 {
        9 + self.coefficient.len() as u64
    }

    pub(crate) fn parts(&self) -> (bool, i64, &str) {
        (self.negative, self.exponent, &self.coefficient)
    }

    /// Reconstruct a `NumberKey` from already-normalized wire fields.
    pub(crate) fn from_normalized_parts(negative: bool, exponent: i64, coefficient: &str) -> Self {
        assert!(coefficient.len() <= COEFFICIENT_DIGITS_MAX);
        assert!(coefficient.bytes().all(|byte| byte.is_ascii_digit()));
        assert!(!(coefficient.is_empty() && (negative || exponent != 0)));
        assert!(
            coefficient.is_empty()
                || (!coefficient.starts_with('0') && !coefficient.ends_with('0'))
        );
        Self {
            negative,
            coefficient: coefficient.into(),
            exponent,
        }
    }

    /// Construct a normalized `NumberKey` directly from a signed 128-bit integer without parsing.
    pub(crate) fn from_i128(value: i128) -> Self {
        let mut buf = [0u8; 40];
        let (negative, exponent, coefficient) = integer_parts(value, &mut buf);
        Self::from_normalized_parts(negative, exponent, coefficient)
    }

    /// Construct a normalized `NumberKey` directly from an unsigned 64-bit integer without parsing.
    pub(crate) fn from_u64(value: u64) -> Self {
        Self::from_i128(i128::from(value))
    }

    /// Compare an unsigned 64-bit integer against a `NumberKey` without heap allocation.
    pub(crate) fn cmp_u64_with(value: u64, other: &Self) -> Ordering {
        let mut buf = [0u8; 40];
        let parts = integer_parts(i128::from(value), &mut buf);
        Self::cmp_parts(parts, other.parts())
    }

    /// Compare two normalized `(negative, exponent, coefficient)` triples without allocation.
    pub(crate) fn cmp_parts(
        (a_neg, a_exp, a_coeff): (bool, i64, &str),
        (b_neg, b_exp, b_coeff): (bool, i64, &str),
    ) -> Ordering {
        debug_assert!(!(a_neg && a_coeff.is_empty()));
        debug_assert!(!(b_neg && b_coeff.is_empty()));
        if a_neg != b_neg {
            return b_neg.cmp(&a_neg);
        }
        let order = match (a_coeff.is_empty(), b_coeff.is_empty()) {
            (true, _) | (_, true) => b_coeff.is_empty().cmp(&a_coeff.is_empty()),
            (false, false) => {
                let magnitude = a_coeff.len() as i128 + i128::from(a_exp);
                let other_magnitude = b_coeff.len() as i128 + i128::from(b_exp);
                // With equal magnitudes, a proper prefix is smaller because the longer
                // normalized coefficient eventually contains a nonzero digit.
                magnitude
                    .cmp(&other_magnitude)
                    .then_with(|| a_coeff.cmp(b_coeff))
            }
        };
        if a_neg { order.reverse() } else { order }
    }

    // Adapted from Objekte's exact decimal parser and comparator.
    pub(crate) fn parse(token: &str) -> Result<Self, NumberError> {
        let (mantissa, negative) = match token.strip_prefix('-') {
            Some(mantissa) => (mantissa, true),
            None => (token, false),
        };
        let (mantissa, exponent) = match mantissa.split_once(['e', 'E']) {
            Some((mantissa, exponent)) => (mantissa, parse_exponent(exponent)?),
            None => (mantissa, 0),
        };
        let (integer, fraction) = match mantissa.split_once('.') {
            Some((_, "")) => return Err(NumberError::InvalidToken),
            Some(parts) => parts,
            None => (mantissa, ""),
        };
        validate_coefficient(integer, fraction)?;

        let length = integer.len() + fraction.len();
        let digits = integer.bytes().chain(fraction.bytes());
        let leading_zeroes = digits.clone().take_while(|&digit| digit == b'0').count();
        if leading_zeroes == length {
            return Ok(Self {
                negative: false,
                coefficient: "".into(),
                exponent: 0,
            });
        }
        let trailing_zeroes = digits
            .clone()
            .rev()
            .take_while(|&digit| digit == b'0')
            .count();
        let significant_digits = length - leading_zeroes - trailing_zeroes;
        let mut coefficient = String::with_capacity(significant_digits);
        coefficient.extend(
            digits
                .skip(leading_zeroes)
                .take(significant_digits)
                .map(char::from),
        );
        debug_assert_eq!(coefficient.len(), significant_digits);
        let coefficient = coefficient.into_boxed_str();
        let exponent =
            i64::try_from(i128::from(exponent) - fraction.len() as i128 + trailing_zeroes as i128)
                .map_err(|_| NumberError::ExponentOutOfRange)?;

        Ok(Self {
            negative,
            coefficient,
            exponent,
        })
    }
}

impl Ord for NumberKey {
    fn cmp(&self, other: &Self) -> Ordering {
        Self::cmp_parts(self.parts(), other.parts())
    }
}

impl PartialOrd for NumberKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_exponent(exponent: &str) -> Result<i64, NumberError> {
    let digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(NumberError::InvalidToken);
    }
    exponent
        .parse()
        .map_err(|_| NumberError::ExponentOutOfRange)
}

fn validate_coefficient(integer: &str, fraction: &str) -> Result<(), NumberError> {
    if integer.len().saturating_add(fraction.len()) > COEFFICIENT_DIGITS_MAX {
        return Err(NumberError::CoefficientTooLong);
    }
    if integer.is_empty() || (integer.len() > 1 && integer.starts_with('0')) {
        return Err(NumberError::InvalidToken);
    }
    if integer
        .bytes()
        .chain(fraction.bytes())
        .all(|byte| byte.is_ascii_digit())
    {
        Ok(())
    } else {
        Err(NumberError::InvalidToken)
    }
}

/// Normalize a signed 128-bit integer into `(negative, exponent, coefficient)` in `buf`.
fn integer_parts(value: i128, buf: &mut [u8; 40]) -> (bool, i64, &str) {
    if value == 0 {
        return (false, 0, "");
    }
    let negative = value < 0;
    let mut mag = value.unsigned_abs();
    let mut exponent = 0i64;
    while mag.is_multiple_of(10) {
        mag /= 10;
        exponent += 1;
    }
    assert!(mag > 0);
    let mut cursor = buf.len();
    while mag > 0 {
        cursor -= 1;
        buf[cursor] = b'0' + (mag % 10) as u8;
        mag /= 10;
    }
    let coeff = std::str::from_utf8(&buf[cursor..]).expect("ASCII decimal digits");
    assert!(!coeff.is_empty());
    assert!(!coeff.starts_with('0') && !coeff.ends_with('0'));
    (negative, exponent, coeff)
}

#[cfg(test)]
#[path = "number.test.rs"]
mod tests;
