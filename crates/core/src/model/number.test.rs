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

#[test]
fn exact_decimal_multiples() {
    for (a, d, expected) in [
        ("0", "3", true),
        ("-0.0", "0.1", true),
        ("0e5", "3", true),
        ("-0.30", "0.05", true),
        ("-0.31", "0.05", false),
        ("0.3", "0.1", true),
        ("0.15", "0.05", true),
        ("1.2", "0.4", true),
        ("0.0075", "0.0025", true),
        ("0.125", "0.25", false),
        ("0.5", "0.25", true),
        ("10", "2.5", true),
        ("10", "12.5", false),
        ("1e1000", "2", true),
        ("1e1000", "3", false),
        ("3e1000", "12", true),
        ("1e-1000", "1e-999", false),
        ("1e-999", "1e-1000", true),
        ("1e9223372036854775807", "2e-9223372036854775808", true),
    ] {
        assert_eq!(
            super::NumberKey::parse(a)
                .unwrap()
                .is_multiple_of(&super::NumberKey::parse(d).unwrap()),
            expected,
            "{a} / {d}"
        );
    }
}

#[test]
fn large_divisors_and_scale_cancellation() {
    let parse = |s: &str| super::NumberKey::parse(s).unwrap();
    for length in [30, 100, 1000, 4095] {
        let zeros = "0".repeat(length - 2);
        // Multiply (10^(n-1)+1) by 2, 5 or 7 without using a second big integer library.
        for factor in [1, 2, 5, 7] {
            let d = parse(&format!("{factor}{zeros}{factor}"));
            let two_d = 2 * factor;
            let coefficient = format!("{two_d}{:0width$}", two_d, width = length - 1);
            assert!(parse(&coefficient).is_multiple_of(&d));
            assert!(
                !parse(&format!("{two_d}{:0width$}", two_d + 1, width = length - 1))
                    .is_multiple_of(&d)
            );
            assert_eq!(
                parse(&format!("1{zeros}1e10000")).is_multiple_of(&d),
                factor != 7
            );
        }
    }
}

#[test]
fn long_quotient_digits_and_prime_power_divisors() {
    let parse = |s: &str| super::NumberKey::parse(s).unwrap();
    // (10^n - 1)^2 has a long quotient and alternating full and empty remainder limbs.
    let n = 2000;
    let d = parse(&"9".repeat(n));
    let square = format!("{}8{}1", "9".repeat(n - 1), "0".repeat(n - 1));
    assert!(parse(&square).is_multiple_of(&d));
    assert!(!parse(&square.replace("8", "7")).is_multiple_of(&d));
    for prime in [2u128, 5] {
        let exponent = 50;
        let divisor = parse(&prime.pow(exponent).to_string());
        assert!(parse(&format!("1e{exponent}")).is_multiple_of(&divisor));
        assert!(!parse(&format!("1e{}", exponent - 1)).is_multiple_of(&divisor));
    }
}
