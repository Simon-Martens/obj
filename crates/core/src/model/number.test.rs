#[test]
fn canonical_json_round_trips() {
    let long = "9".repeat(super::COEFFICIENT_DIGITS_MAX);
    for token in [
        "0",
        "1",
        "-1",
        "1808",
        "0.5",
        "0.000125",
        "12.34",
        "1e25",
        "-1e-25",
        "1e1000000",
        &long,
        &format!("{long}e3"),
    ] {
        let n = super::NumberKey::parse(token).unwrap();
        assert_eq!(super::NumberKey::parse(&n.to_decimal_string()).unwrap(), n);
    }
}
