use super::*;
#[test]
fn civil_clock_roundtrips_and_offsets() {
    for d in [
        "0001-01-01",
        "1787-01-01",
        "2000-02-29",
        "2024-02-29",
        "9999-12-31",
    ] {
        assert_eq!(DateKey::parse(d).unwrap().format(), d);
    }
    for d in ["0000-01-01", "1900-02-29", "2025-02-29"] {
        assert!(DateKey::parse(d).is_none());
    }
    let dt = DatetimeKey::parse("2026-01-01T00:00:00Z").unwrap();
    for d in [
        "2026-01-01T02:00:00+02:00",
        "2026-01-01 00:00:00.000Z",
        "2026-01-01 00:00:00",
    ] {
        assert_eq!(DatetimeKey::parse(d), Some(dt));
    }
    assert_eq!(TimeKey::parse("00:00:00.5"), Some(TimeKey(500000000)));
    assert_eq!(TimeKey::parse("00:00:00.000000001"), Some(TimeKey(1)));
}

#[test]
fn utc_anchors_use_iso_weeks_and_sunday_zero_calendar_parts() {
    use ResolvedTemporal::*;
    for (date, mon, sun, weekday) in [
        ("2024-02-29", "2024-02-26", "2024-03-03", 4),
        ("2023-01-01", "2022-12-26", "2023-01-01", 0),
        ("2024-01-01", "2024-01-01", "2024-01-07", 1),
    ] {
        let now = DatetimeKey::parse(&format!("{date}T12:34:56Z")).unwrap();
        let d = DateKey::parse(date).unwrap();
        let (y, m, day) = d.to_ymd();
        let resolve = |s: &str| {
            TemporalMacro {
                anchor: TemporalAnchor::parse(s).unwrap(),
                offset_ns: 0,
            }
            .resolve(now.0)
            .unwrap()
        };
        let week =
            DatePeriod::new(DateKey::parse(mon).unwrap(), DateKey::parse(sun).unwrap()).unwrap();
        let month = DatePeriod::parse_year_month(&date[..7]).unwrap();
        let year = DatePeriod::new(
            DateKey::from_ymd(y, 1, 1).unwrap(),
            DateKey::from_ymd(y, 12, 31).unwrap(),
        )
        .unwrap();
        assert_eq!(resolve("now"), Instant(now));
        for (name, period) in [
            ("today", DatePeriod::new(d, d).unwrap()),
            ("thisWeek", week),
            ("thisMonth", month),
            ("thisYear", year),
        ] {
            assert_eq!(resolve(name), Period(period));
            let base = name.trim_start_matches("this");
            assert_eq!(
                resolve(&format!("{base}Start")),
                Instant(DatetimeKey(period.utc_ns_bounds().0))
            );
            assert_eq!(
                resolve(&format!("{base}End")),
                Instant(DatetimeKey(period.utc_ns_bounds().1))
            );
        }
        for (name, n) in [("yesterday", -1), ("tomorrow", 1)] {
            let d = DateKey(d.0 + n);
            assert_eq!(resolve(name), Period(DatePeriod::new(d, d).unwrap()));
        }
        for (name, n) in [
            ("year", y as u32),
            ("month", m),
            ("day", day),
            ("weekday", weekday),
            ("hour", 12),
            ("minute", 34),
            ("second", 56),
        ] {
            assert_eq!(resolve(name), Integer(n.into()));
        }
        for (unit, n) in [
            ("ns", 1),
            ("ms", 1000000),
            ("s", 1000000000),
            ("m", 60000000000),
            ("h", 3600000000000),
            ("d", DAY_NS),
            ("w", 7 * DAY_NS),
        ] {
            assert_eq!(parse_duration_ns(&format!("2{unit}")), Some(2 * n));
            for offset in [-n, n] {
                assert_eq!(
                    TemporalMacro {
                        anchor: TemporalAnchor::Now,
                        offset_ns: offset
                    }
                    .resolve(now.0)
                    .unwrap(),
                    Instant(DatetimeKey(now.0 + offset))
                );
            }
        }
    }
}

#[test]
fn macro_resolution_rejects_shifted_gregorian_overflow() {
    let min_now = DatetimeKey::parse("0001-01-01T00:00:00Z").unwrap().0;
    let max_now = DatetimeKey::parse("9999-12-31T23:59:59.999999999Z")
        .unwrap()
        .0;
    for (anchor, offset_ns, now) in [
        (TemporalAnchor::Yesterday, 0, min_now),
        (TemporalAnchor::Now, -1, min_now),
        (TemporalAnchor::Tomorrow, 0, max_now),
        (TemporalAnchor::WeekEnd, 0, max_now),
        (TemporalAnchor::Now, 1, max_now),
    ] {
        assert!(
            TemporalMacro { anchor, offset_ns }.resolve(now).is_err(),
            "{anchor:?} with offset {offset_ns} at {now} should fail Gregorian bounds check"
        );
    }
}
