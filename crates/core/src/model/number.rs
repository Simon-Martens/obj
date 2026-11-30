use std::{cmp::Ordering, error::Error, fmt};

pub(crate) const COEFFICIENT_DIGITS_MAX: usize = 4096;

/// A JSON decimal normalized to a sign, coefficient and base-ten exponent.
///
/// The coefficient omits leading and trailing zeroes. Zero has an empty
/// coefficient, positive sign and exponent zero.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NumberKey {
    negative: bool,
    coefficient: Box<str>,
    exponent: i64,
}

/// A JSON number token outside the supported decimal representation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NumberError {
    InvalidToken,
    CoefficientTooLong,
    ExponentOutOfRange,
}

impl fmt::Display for NumberError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidToken => formatter.write_str("invalid JSON number token"),
            Self::CoefficientTooLong => {
                write!(
                    formatter,
                    "JSON number exceeds {COEFFICIENT_DIGITS_MAX} coefficient digits"
                )
            }
            Self::ExponentOutOfRange => formatter.write_str("JSON number exponent exceeds i64"),
        }
    }
}

impl Error for NumberError {}

impl NumberKey {
    pub(crate) fn payload_bytes(&self) -> u64 {
        9 + self.coefficient.len() as u64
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
        debug_assert!(!(self.negative && self.coefficient.is_empty()));
        debug_assert!(!(other.negative && other.coefficient.is_empty()));
        if self.negative != other.negative {
            return other.negative.cmp(&self.negative);
        }
        let order = match (self.coefficient.is_empty(), other.coefficient.is_empty()) {
            (true, _) | (_, true) => other
                .coefficient
                .is_empty()
                .cmp(&self.coefficient.is_empty()),
            (false, false) => {
                let magnitude = self.coefficient.len() as i128 + i128::from(self.exponent);
                let other_magnitude = other.coefficient.len() as i128 + i128::from(other.exponent);
                // With equal magnitudes, a proper prefix is smaller because the longer
                // normalized coefficient eventually contains a nonzero digit.
                magnitude
                    .cmp(&other_magnitude)
                    .then_with(|| self.coefficient.cmp(&other.coefficient))
            }
        };
        if self.negative {
            order.reverse()
        } else {
            order
        }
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
