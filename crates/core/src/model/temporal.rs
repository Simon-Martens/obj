//! Proleptic Gregorian date, wall-clock time, UTC datetime, and PocketBase temporal macros.
use crate::Error;

const SECONDS_PER_MINUTE: i64 = 60;
const SECONDS_PER_HOUR: i64 = 3_600;
const SECONDS_PER_DAY: i64 = 86_400;
const NANOS_PER_SECOND: i128 = 1_000_000_000;
/// Days from civil epoch 0000-03-01 to Unix epoch 1970-01-01.
const UNIX_EPOCH_CIVIL_DAYS: i64 = 719_468;
/// First supported Gregorian day (`0001-01-01`) relative to 1970-01-01.
const MIN_DATE_DAY: i32 = -719_162;
/// Last supported Gregorian day (`9999-12-31`) relative to 1970-01-01.
const MAX_DATE_DAY: i32 = 2_932_896;
const MAX_FRAC_DIGITS: usize = 9;

const _: () = {
    assert!(SECONDS_PER_HOUR == 60 * SECONDS_PER_MINUTE);
    assert!(SECONDS_PER_DAY == 24 * SECONDS_PER_HOUR);
    assert!(NANOS_PER_SECOND == 1_000_000_000);
    assert!(UNIX_EPOCH_CIVIL_DAYS == 719_468);
    assert!(MIN_DATE_DAY < 0 && MAX_DATE_DAY > 0);
    assert!(MAX_FRAC_DIGITS == 9);
};

/// Proleptic Gregorian calendar date represented as signed days since `1970-01-01`.
#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash,
)]
pub struct DateKey(
    /// Signed day offset relative to `1970-01-01` (supported range `0001-01-01..=9999-12-31`).
    pub i32,
);

/// Wall-clock time of day represented as nanoseconds since midnight (`0..86_400_000_000_000`).
#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash,
)]
pub struct TimeKey(
    /// Nanoseconds elapsed since `00:00:00`.
    pub u64,
);

/// UTC timestamp represented as signed nanoseconds since `1970-01-01T00:00:00Z`.
#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash,
)]
pub struct DatetimeKey(
    /// Signed UTC nanoseconds relative to the Unix epoch.
    pub i128,
);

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
    if year == 0 {
        return None;
    }
    DateKey::from_ymd(year as i32, month as u32, day as u32).map(|d| i64::from(d.0))
}

fn days_in_month(year: i32, month: u32) -> Option<u32> {
    Some(match month {
        2 => 28 + u32::from(year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)),
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    })
}

impl DateKey {
    /// Construct a `DateKey` from a proleptic Gregorian `(year, month, day)` triple.
    ///
    /// Returns `None` if `year` is outside `1..=9999` or `(month, day)` is not a valid calendar date.
    pub fn from_ymd(year: i32, month: u32, day: u32) -> Option<Self> {
        if !(1..=9999).contains(&year) {
            return None;
        }
        let days = days_in_month(year, month)?;
        if !(1..=days).contains(&day) {
            return None;
        }
        // Shift January and February into the previous year for Gregorian era arithmetic.
        let y = i64::from(year) - i64::from(month <= 2);
        let m = i64::from(if month <= 2 { month + 9 } else { month - 3 });
        assert!((0..=11).contains(&m));
        Some(Self(
            (365 * y + y.div_euclid(4) - y.div_euclid(100)
                + y.div_euclid(400)
                + (153 * m + 2) / 5
                + i64::from(day)
                - 1
                - UNIX_EPOCH_CIVIL_DAYS) as i32,
        ))
    }
}

fn parse_zone_offset(zone: &str) -> Option<i64> {
    if zone.eq_ignore_ascii_case("z") {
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

const DAY_NS: i128 = 86_400 * NANOS_PER_SECOND;
impl DateKey {
    /// Parse a strict `YYYY-MM-DD` date string (`0001-01-01..=9999-12-31`).
    pub fn parse(s: &str) -> Option<Self> {
        parse_date_days(s).map(|d| Self(d as i32))
    }
    /// Parse a `YYYY-MM` string into the inclusive [`DatePeriod`] spanning that calendar month.
    pub fn parse_year_month(s: &str) -> Option<DatePeriod> {
        DatePeriod::parse_year_month(s)
    }
    /// Convert back to `(year, month, day)` using March-based 400-year Gregorian eras.
    pub fn to_ymd(self) -> (i32, u32, u32) {
        let z = i64::from(self.0) + UNIX_EPOCH_CIVIL_DAYS;
        let era = z.div_euclid(146097);
        let doe = z.rem_euclid(146097);
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        (
            (yoe + era * 400 + i64::from(month <= 2)) as i32,
            month as u32,
            day as u32,
        )
    }
    /// Format as canonical `YYYY-MM-DD`.
    pub fn format(self) -> String {
        self.to_string()
    }
    /// First UTC nanosecond of this day (`00:00:00.000000000Z`).
    pub fn start_of_day_utc_ns(self) -> i128 {
        i128::from(self.0) * DAY_NS
    }
    /// Last UTC nanosecond of this day (`23:59:59.999999999Z`).
    pub fn end_of_day_utc_ns(self) -> i128 {
        self.start_of_day_utc_ns() + DAY_NS - 1
    }
    /// Zero-based ISO weekday (`0` = Monday .. `6` = Sunday).
    pub fn weekday_iso(self) -> u32 {
        (i64::from(self.0) + 3).rem_euclid(7) as u32
    }
}
impl TimeKey {
    /// Construct a `TimeKey` from `(hour, minute, second, nanosecond)`.
    ///
    /// Returns `None` if any component is out of range (`h < 24`, `m < 60`, `s < 60`, `n < 10^9`).
    pub fn from_hms_nanos(h: u32, m: u32, s: u32, n: u32) -> Option<Self> {
        (h < 24 && m < 60 && s < 60 && n < 1_000_000_000)
            .then(|| Self(u64::from(h * 3600 + m * 60 + s) * 1_000_000_000 + u64::from(n)))
    }
    /// Parse `HH:MM` or `HH:MM:SS[.fraction]` (up to 9 fractional digits).
    pub fn parse(s: &str) -> Option<Self> {
        if s.len() == 5 && s.as_bytes()[2] == b':' {
            return Self::from_hms_nanos(
                parse_digits(s.get(..2)?)? as u32,
                parse_digits(s.get(3..)?)? as u32,
                0,
                0,
            );
        }
        let (sec, n) = parse_clock(s)?;
        Some(Self((sec * 1_000_000_000 + n) as u64))
    }
    /// Format as canonical `HH:MM:SS` (with minimal fractional suffix when non-zero).
    pub fn format(self) -> String {
        self.to_string()
    }
}
impl DatetimeKey {
    /// Parse an RFC 3339 / SQL-style UTC or offset timestamp into normalized UTC nanoseconds.
    ///
    /// Accepts `T`, `t`, or space separator. A space-separated timestamp with no explicit zone
    /// suffix defaults to UTC; `T`/`t`-separated timestamps require `Z`, `z`, or `±HH:MM`.
    pub fn parse(s: &str) -> Option<Self> {
        let (date, time) = s.split_once(['T', 't', ' '])?;
        let day = DateKey::parse(date)?;
        let split = time.find(['Z', 'z', '+', '-']);
        let (clock, zone) = time.split_at(split.unwrap_or(time.len()));
        let offset = if zone.is_empty() && s.as_bytes().get(10) == Some(&b' ') {
            0
        } else {
            parse_zone_offset(zone)?
        };
        let (sec, n) = parse_clock(clock)?;
        let value =
            day.start_of_day_utc_ns() + i128::from(sec - offset) * NANOS_PER_SECOND + i128::from(n);
        (DateKey(MIN_DATE_DAY).start_of_day_utc_ns()..=DateKey(MAX_DATE_DAY).end_of_day_utc_ns())
            .contains(&value)
            .then_some(Self(value))
    }
    /// Format as canonical RFC 3339 UTC (`YYYY-MM-DDTHH:MM:SS[.frac]Z`).
    pub fn format(self) -> String {
        self.to_string()
    }
    /// Parse a signed integer Unix timestamp in whole seconds.
    pub fn parse_unix_seconds(s: &str) -> Option<Self> {
        s.parse::<i128>()
            .ok()?
            .checked_mul(NANOS_PER_SECOND)
            .map(Self)
    }
    /// Convert a [`std::time::SystemTime`] into UTC nanoseconds since the Unix epoch.
    pub fn from_system_time(time: std::time::SystemTime) -> Self {
        Self(match time.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        })
    }
}
impl std::fmt::Display for DateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (y, m, d) = self.to_ymd();
        write!(f, "{y:04}-{m:02}-{d:02}")
    }
}

impl std::fmt::Display for TimeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sec = self.0 / 1_000_000_000;
        write!(f, "{:02}:{:02}:{:02}", sec / 3600, sec / 60 % 60, sec % 60)?;
        let mut fraction = self.0 % 1_000_000_000;
        if fraction > 0 {
            let mut width = 9;
            while fraction.is_multiple_of(10) {
                width -= 1;
                fraction /= 10;
            }
            write!(f, ".{fraction:0width$}")?;
        }
        Ok(())
    }
}

impl std::fmt::Display for DatetimeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Ok(day) = i32::try_from(self.0.div_euclid(DAY_NS)) else {
            return self.0.fmt(f);
        };
        write!(
            f,
            "{}T{}Z",
            DateKey(day),
            TimeKey(self.0.rem_euclid(DAY_NS) as u64)
        )
    }
}

/// Inclusive calendar date interval `[start, end]` with nanosecond-precise UTC bounds.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct DatePeriod {
    /// First included calendar day.
    pub start: DateKey,
    /// Last included calendar day (`start <= end`).
    pub end: DateKey,
}
impl DatePeriod {
    /// Construct an inclusive period, returning `None` if `start > end`.
    pub fn new(start: DateKey, end: DateKey) -> Option<Self> {
        (start <= end).then_some(Self { start, end })
    }
    /// Parse `YYYY-MM` as the full calendar month from day 1 through the last day of that month.
    pub fn parse_year_month(s: &str) -> Option<Self> {
        if s.len() != 7 || s.as_bytes()[4] != b'-' {
            return None;
        }
        let y = parse_digits(s.get(..4)?)? as i32;
        let m = parse_digits(s.get(5..)?)? as u32;
        Self::new(
            DateKey::from_ymd(y, m, 1)?,
            DateKey::from_ymd(y, m, days_in_month(y, m)?)?,
        )
    }
    /// Return inclusive `(start_ns, end_ns)` UTC nanosecond bounds for this period.
    pub fn utc_ns_bounds(self) -> (i128, i128) {
        (
            self.start.start_of_day_utc_ns(),
            self.end.end_of_day_utc_ns(),
        )
    }
    /// Compare a [`DateKey`] against this period (`Equal` when inside `[start, end]`).
    pub fn cmp_date(self, d: DateKey) -> std::cmp::Ordering {
        d.cmp(&d.clamp(self.start, self.end))
    }
    /// Compare a [`DatetimeKey`] against this period's UTC nanosecond bounds (`Equal` when inside).
    pub fn cmp_datetime(self, d: DatetimeKey) -> std::cmp::Ordering {
        let (lo, hi) = self.utc_ns_bounds();
        d.0.cmp(&d.0.clamp(lo, hi))
    }
    /// Return `true` if `d` falls inside `[start, end]`.
    pub fn contains_date(self, d: DateKey) -> bool {
        self.cmp_date(d).is_eq()
    }
    /// Return `true` if `d` falls within this period's UTC nanosecond bounds.
    pub fn contains_datetime(self, d: DatetimeKey) -> bool {
        self.cmp_datetime(d).is_eq()
    }
}

/// Parse an unsigned duration literal (`<digits><unit>`) into nanoseconds.
///
/// Supported units: `ns`, `ms`, `s`, `m`, `h`, `d` (86,400 s), and `w` (7 days).
pub fn parse_duration_ns(s: &str) -> Option<i128> {
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let factor = match unit {
        "ns" => 1,
        "ms" => 1_000_000,
        "s" => NANOS_PER_SECOND,
        "m" => 60 * NANOS_PER_SECOND,
        "h" => 3600 * NANOS_PER_SECOND,
        "d" => DAY_NS,
        "w" => 7 * DAY_NS,
        _ => return None,
    };
    i128::from(n.parse::<u64>().ok()?).checked_mul(factor)
}

/// UTC calendar anchor evaluated against a query execution's reference timestamp.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[serde(rename_all = "camelCase")]
pub enum TemporalAnchor {
    /// Current UTC instant (`@now`).
    Now,
    /// Start of the current UTC day (`@todayStart`, `00:00:00Z`).
    TodayStart,
    /// End of the current UTC day (`@todayEnd`, `23:59:59.999999999Z`).
    TodayEnd,
    /// Start of the current ISO week, Monday `00:00:00Z` (`@weekStart`).
    WeekStart,
    /// End of the current ISO week, Sunday `23:59:59.999999999Z` (`@weekEnd`).
    WeekEnd,
    /// Start of the current UTC month (`@monthStart`).
    MonthStart,
    /// End of the current UTC month (`@monthEnd`).
    MonthEnd,
    /// Start of the current UTC year (`@yearStart`).
    YearStart,
    /// End of the current UTC year (`@yearEnd`).
    YearEnd,
    /// Whole current UTC day period (`@today`).
    Today,
    /// Whole previous UTC day period (`@yesterday`).
    Yesterday,
    /// Whole next UTC day period (`@tomorrow`).
    Tomorrow,
    /// Whole current ISO week period, Monday through Sunday (`@thisWeek`).
    ThisWeek,
    /// Whole current UTC calendar month period (`@thisMonth`).
    ThisMonth,
    /// Whole current UTC calendar year period (`@thisYear`).
    ThisYear,
    /// Current UTC year number (`@year`, e.g. `2026`).
    Year,
    /// Current UTC month number (`@month`, `1..=12`).
    Month,
    /// Current UTC day of month (`@day`, `1..=31`).
    Day,
    /// Current UTC weekday (`@weekday`, `0` = Sunday .. `6` = Saturday).
    Weekday,
    /// Current UTC hour (`@hour`, `0..=23`).
    Hour,
    /// Current UTC minute (`@minute`, `0..=59`).
    Minute,
    /// Current UTC second (`@second`, `0..=59`).
    Second,
}
impl TemporalAnchor {
    /// Parse a macro name (without leading `@`, case-insensitive ASCII) into a `TemporalAnchor`.
    pub fn parse(name: &str) -> Option<Self> {
        Self::NAMES
            .iter()
            .find(|(_, spelling)| name.eq_ignore_ascii_case(spelling))
            .map(|(anchor, _)| *anchor)
    }

    const NAMES: &'static [(Self, &'static str)] = &[
        (Self::Now, "now"),
        (Self::TodayStart, "todayStart"),
        (Self::TodayEnd, "todayEnd"),
        (Self::WeekStart, "weekStart"),
        (Self::WeekEnd, "weekEnd"),
        (Self::MonthStart, "monthStart"),
        (Self::MonthEnd, "monthEnd"),
        (Self::YearStart, "yearStart"),
        (Self::YearEnd, "yearEnd"),
        (Self::Today, "today"),
        (Self::Yesterday, "yesterday"),
        (Self::Tomorrow, "tomorrow"),
        (Self::ThisWeek, "thisWeek"),
        (Self::ThisMonth, "thisMonth"),
        (Self::ThisYear, "thisYear"),
        (Self::Year, "year"),
        (Self::Month, "month"),
        (Self::Day, "day"),
        (Self::Weekday, "weekday"),
        (Self::Hour, "hour"),
        (Self::Minute, "minute"),
        (Self::Second, "second"),
    ];

    fn name(self) -> &'static str {
        Self::NAMES
            .iter()
            .find(|(anchor, _)| *anchor == self)
            .expect("all anchors named")
            .1
    }
}
/// Temporal anchor paired with an optional signed nanosecond offset (e.g. `@now - 7d`).
///
/// Non-zero offsets are only valid on instant anchors (`Now`, `*Start`, `*End`).
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct TemporalMacro {
    /// Base UTC calendar anchor.
    pub anchor: TemporalAnchor,
    /// Signed duration offset in nanoseconds applied to instant anchors.
    #[serde(default)]
    pub offset_ns: i128,
}
impl std::fmt::Display for TemporalMacro {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "@{}", self.anchor.name())?;
        if self.offset_ns != 0 {
            write!(f, "{:+}ns", self.offset_ns)?;
        }
        Ok(())
    }
}

/// Concrete value produced by resolving a [`TemporalMacro`] against an execution clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResolvedTemporal {
    /// Single UTC instant (`@now`, `@todayStart`, `@monthEnd`, etc.).
    Instant(DatetimeKey),
    /// Inclusive calendar date period (`@today`, `@yesterday`, `@thisWeek`, etc.).
    Period(DatePeriod),
    /// Calendar/clock integer component (`@year`, `@month`, `@day`, `@weekday`, `@hour`, `@minute`, `@second`).
    Integer(u64),
}
impl TemporalMacro {
    /// Resolve this macro against `now` (UTC nanoseconds since the Unix epoch).
    ///
    /// Returns [`Error::InvalidPredicate`] if `now` or the shifted instant falls outside
    /// `0001-01-01..=9999-12-31`, or if a non-zero offset is applied to a period/integer anchor.
    pub fn resolve(self, now: i128) -> Result<ResolvedTemporal, Error> {
        use TemporalAnchor::*;
        let invalid = Error::InvalidPredicate("temporal value outside Gregorian range");
        let min_ns = DateKey(MIN_DATE_DAY).start_of_day_utc_ns();
        let max_ns = DateKey(MAX_DATE_DAY).end_of_day_utc_ns();
        if !(min_ns..=max_ns).contains(&now) {
            return Err(invalid);
        }
        let today = DateKey(now.div_euclid(DAY_NS) as i32);
        let (y, m, d) = today.to_ymd();
        let wd = today.weekday_iso() as i32;
        let (lo, hi) = match self.anchor {
            WeekStart | WeekEnd | ThisWeek => (DateKey(today.0 - wd), DateKey(today.0 + 6 - wd)),
            MonthStart | MonthEnd | ThisMonth => (
                DateKey(today.0 - d as i32 + 1),
                DateKey(today.0 - d as i32 + days_in_month(y, m).unwrap() as i32),
            ),
            YearStart | YearEnd | ThisYear => (
                DateKey::from_ymd(y, 1, 1).unwrap(),
                DateKey::from_ymd(y, 12, 31).unwrap(),
            ),
            Yesterday => (DateKey(today.0 - 1), DateKey(today.0 - 1)),
            Tomorrow => (DateKey(today.0 + 1), DateKey(today.0 + 1)),
            _ => (today, today),
        };
        if !(MIN_DATE_DAY..=MAX_DATE_DAY).contains(&lo.0)
            || !(MIN_DATE_DAY..=MAX_DATE_DAY).contains(&hi.0)
        {
            return Err(invalid);
        }
        let instant = match self.anchor {
            Now => Some(now),
            TodayStart | WeekStart | MonthStart | YearStart => Some(lo.start_of_day_utc_ns()),
            TodayEnd | WeekEnd | MonthEnd | YearEnd => Some(hi.end_of_day_utc_ns()),
            _ => None,
        };
        if let Some(ns) = instant {
            let shifted = ns
                .checked_add(self.offset_ns)
                .filter(|v| (min_ns..=max_ns).contains(v))
                .ok_or(invalid)?;
            return Ok(ResolvedTemporal::Instant(DatetimeKey(shifted)));
        }
        if self.offset_ns != 0 {
            return Err(Error::InvalidPredicate(
                "duration offsets apply only to instant temporal macros",
            ));
        }
        let secs = (now.rem_euclid(DAY_NS) / NANOS_PER_SECOND) as u32;
        let part = match self.anchor {
            Year => y as u32,
            Month => m,
            Day => d,
            Weekday => (wd as u32 + 1) % 7,
            Hour => secs / 3600,
            Minute => (secs / 60) % 60,
            Second => secs % 60,
            _ => return Ok(ResolvedTemporal::Period(DatePeriod { start: lo, end: hi })),
        };
        Ok(ResolvedTemporal::Integer(u64::from(part)))
    }
}

#[cfg(test)]
#[path = "temporal.test.rs"]
mod tests;
