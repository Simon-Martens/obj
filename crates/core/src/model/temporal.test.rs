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
