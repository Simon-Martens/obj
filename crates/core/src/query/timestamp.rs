//! Exact Unix nanoseconds for file catalog time comparisons.
use crate::{Error, Literal};

pub(super) fn literal(value: &Literal<'_>) -> Result<i128, Error> {
    let ns = match value {
        Literal::Number(s) => s
            .parse::<i128>()
            .ok()
            .and_then(|v| v.checked_mul(1_000_000_000)),
        Literal::String(s) => parse(s),
        _ => None,
    };
    ns.ok_or(Error::InvalidPredicate(
        "expected Unix seconds or an RFC3339 timestamp",
    ))
}

fn parse(s: &str) -> Option<i128> {
    let digits = |part: &str| {
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse::<i64>().ok())
            .flatten()
    };
    let (date, time) = s.split_once('T')?;
    if date.len() != 10 || date.as_bytes()[4] != b'-' || date.as_bytes()[7] != b'-' {
        return None;
    }
    let year = digits(date.get(..4)?)?;
    let month = digits(date.get(5..7)?)?;
    let day = digits(date.get(8..)?)?;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        2 => 28 + i64::from(leap),
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    if !(1..=days).contains(&day) {
        return None;
    }
    // Shift January and February into the previous year for Gregorian era arithmetic.
    let y = year - i64::from(month <= 2);
    let m = if month <= 2 { month + 9 } else { month - 3 };
    let epoch_days =
        365 * y + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) + (153 * m + 2) / 5 + day
            - 1
            - 719468;
    let (clock, zone) = time.split_at(time.find(['Z', '+', '-'])?);
    let offset = if zone == "Z" {
        0
    } else {
        if zone.len() != 6 || zone.as_bytes()[3] != b':' || !zone.starts_with(['+', '-']) {
            return None;
        }
        let h = digits(zone.get(1..3)?)?;
        let m = digits(zone.get(4..)?)?;
        if h > 23 || m > 59 {
            return None;
        }
        (h * 3600 + m * 60) * if zone.starts_with('-') { -1 } else { 1 }
    };
    let (clock, frac) = clock
        .split_once('.')
        .map_or((clock, None), |(a, b)| (a, Some(b)));
    if clock.len() != 8 || clock.as_bytes()[2] != b':' || clock.as_bytes()[5] != b':' {
        return None;
    }
    let h = digits(clock.get(..2)?)?;
    let m = digits(clock.get(3..5)?)?;
    let sec = digits(clock.get(6..)?)?;
    if h > 23 || m > 59 || sec > 59 {
        return None;
    }
    let nanos = match frac {
        None => 0,
        Some(f) if (1..=9).contains(&f.len()) => digits(f)? * 10i64.pow(9 - f.len() as u32),
        _ => return None,
    };
    Some(
        i128::from(epoch_days * 86400 + h * 3600 + m * 60 + sec - offset) * 1_000_000_000
            + i128::from(nanos),
    )
}
