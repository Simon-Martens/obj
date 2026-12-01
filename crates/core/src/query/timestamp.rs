//! Exact Unix nanoseconds for file catalog time comparisons.
use crate::{Error, Literal};

const SECONDS_PER_MINUTE: i64 = 60;
const SECONDS_PER_HOUR: i64 = 3_600;
const SECONDS_PER_DAY: i64 = 86_400;
const NANOS_PER_SECOND: i128 = 1_000_000_000;
/// Days from civil epoch 0000-03-01 to Unix epoch 1970-01-01.
const UNIX_EPOCH_CIVIL_DAYS: i64 = 719_468;
const MAX_FRAC_DIGITS: usize = 9;

const _: () = {
    assert!(SECONDS_PER_HOUR == 60 * SECONDS_PER_MINUTE);
    assert!(SECONDS_PER_DAY == 24 * SECONDS_PER_HOUR);
    assert!(NANOS_PER_SECOND == 1_000_000_000);
    assert!(UNIX_EPOCH_CIVIL_DAYS == 719_468);
    assert!(MAX_FRAC_DIGITS == 9);
};

pub(super) fn literal(value: &Literal<'_>) -> Result<i128, Error> {
    assert!(!matches!(value, Literal::Null));
    let ns = match value {
        Literal::Number(s) => s
            .parse::<i128>()
            .ok()
            .and_then(|v| v.checked_mul(NANOS_PER_SECOND)),
        Literal::String(s) => parse(s),
        _ => None,
    };
    ns.ok_or(Error::InvalidPredicate(
        "expected Unix seconds or an RFC3339 timestamp",
    ))
}

fn parse(s: &str) -> Option<i128> {
    let (date, time) = s.split_once('T')?;
    let epoch_days = parse_date_days(date)?;
    let (clock, zone) = time.split_at(time.find(['Z', '+', '-'])?);
    let offset = parse_zone_offset(zone)?;
    let (clock_secs, nanos) = parse_clock(clock)?;
    assert!((0..SECONDS_PER_DAY).contains(&clock_secs));
    assert!((0..NANOS_PER_SECOND as i64).contains(&nanos));
    let total_secs = epoch_days * SECONDS_PER_DAY + clock_secs - offset;
    Some(i128::from(total_secs) * NANOS_PER_SECOND + i128::from(nanos))
}

fn parse_digits(part: &str) -> Option<i64> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse::<i64>().ok()
}

fn parse_date_days(date: &str) -> Option<i64> {
    if date.len() != 10 || date.as_bytes()[4] != b'-' || date.as_bytes()[7] != b'-' {
        return None;
    }
    let year = parse_digits(date.get(..4)?)?;
    let month = parse_digits(date.get(5..7)?)?;
    let day = parse_digits(date.get(8..)?)?;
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
    assert!((0..=11).contains(&m));
    Some(
        365 * y + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) + (153 * m + 2) / 5 + day
            - 1
            - UNIX_EPOCH_CIVIL_DAYS,
    )
}

fn parse_zone_offset(zone: &str) -> Option<i64> {
    if zone == "Z" {
        return Some(0);
    }
    if zone.len() != 6 || zone.as_bytes()[3] != b':' || !zone.starts_with(['+', '-']) {
        return None;
    }
    let h = parse_digits(zone.get(1..3)?)?;
    let m = parse_digits(zone.get(4..)?)?;
    if h > 23 || m > 59 {
        return None;
    }
    let magnitude = h * SECONDS_PER_HOUR + m * SECONDS_PER_MINUTE;
    assert!(magnitude < SECONDS_PER_DAY);
    Some(if zone.starts_with('-') {
        -magnitude
    } else {
        magnitude
    })
}

fn parse_clock(clock: &str) -> Option<(i64, i64)> {
    let (hms, frac) = clock
        .split_once('.')
        .map_or((clock, None), |(a, b)| (a, Some(b)));
    if hms.len() != 8 || hms.as_bytes()[2] != b':' || hms.as_bytes()[5] != b':' {
        return None;
    }
    let h = parse_digits(hms.get(..2)?)?;
    let m = parse_digits(hms.get(3..5)?)?;
    let sec = parse_digits(hms.get(6..)?)?;
    if h > 23 || m > 59 || sec > 59 {
        return None;
    }
    let nanos = match frac {
        None => 0,
        Some(f) if (1..=MAX_FRAC_DIGITS).contains(&f.len()) => {
            parse_digits(f)? * 10i64.pow((MAX_FRAC_DIGITS - f.len()) as u32)
        }
        _ => return None,
    };
    let clock_secs = h * SECONDS_PER_HOUR + m * SECONDS_PER_MINUTE + sec;
    assert!((0..SECONDS_PER_DAY).contains(&clock_secs));
    Some((clock_secs, nanos))
}
