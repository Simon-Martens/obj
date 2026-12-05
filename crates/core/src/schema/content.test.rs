use super::*;
use crate::Value;
use ContentEncoding::*;
use content_json::parse_json_value;

#[test]
fn canonical_encodings_and_size_limits() {
    for (encoding, input, bytes) in [
        (Base64, "", &[][..]),
        (Base64, "TQ==", b"M"),
        (Base64, "TWE=", b"Ma"),
        (Base64, "TWFu", b"Man"),
        (Base64url, "", b""),
        (Base64url, "-_8", b"\xfb\xff"),
        (Base64url, "-_8=", b"\xfb\xff"),
        (Base64url, "TQ", b"M"),
        (Hex, "", b""),
        (Hex, "AafF", b"\xaa\xff"),
    ] {
        assert_eq!(decode_content(input, encoding).unwrap(), bytes);
    }
    for (encoding, inputs) in [
        (
            Base64,
            &["AB==", "AAB=", "a", "a@aa", "AA A", "A=AA", "A===", "===="][..],
        ),
        (
            Base64url,
            &["A", "+/8", "AB", "AAB", "A=AA", "AA=", " A", "A+==", "A/=="],
        ),
        (Hex, &["a", "ab f", "gg"]),
    ] {
        for input in inputs {
            assert!(decode_content(input, encoding).is_err(), "{input}");
        }
    }
    for (e, n) in [
        (Hex, 2 * SCHEMA_CONTENT_BYTES_MAX),
        (Base64, SCHEMA_CONTENT_BYTES_MAX.div_ceil(3) * 4),
    ] {
        assert_eq!(decode_content(&"A".repeat(n + 4), e), Err(SIZE));
    }
    assert_eq!(
        decode_content(&"ab".repeat(SCHEMA_CONTENT_BYTES_MAX), Hex)
            .unwrap()
            .len(),
        SCHEMA_CONTENT_BYTES_MAX
    );
}

#[test]
fn strict_json_syntax_and_exact_tokens() {
    let input = br#" {"a":false,"a":[true,null,{"s":"\u0041\uD83D\uDE00\"\\\/\b\f\n\r\t"}]} "#;
    let Value::Object(object) = parse_json_value(input).unwrap() else {
        panic!()
    };
    let Value::Array(values) = &object["a"] else {
        panic!()
    };
    assert_eq!(values[..2], [Value::Bool(true), Value::Null]);
    let Value::Object(inner) = &values[2] else {
        panic!()
    };
    assert_eq!(inner["s"], Value::String("A😀\"\\/\x08\x0c\n\r\t".into()));
    let exact = "12345678901234567890.1234567890123456789";
    assert_eq!(
        parse_json_value(exact.as_bytes()).unwrap(),
        Value::Number(exact.into())
    );
    for input in [
        r#""\uD800""#,
        r#""\uDC00""#,
        r#""\uD800\u0041""#,
        r#""\x22""#,
        "\"a\tb\"",
        "[0,]",
        "{\"a\":2,}",
        "true false",
        "01",
        "+1",
        "1.",
        "1e+",
        "\u{00a0}null",
        "-",
        "{\"a\" 1}",
    ] {
        assert!(parse_json_value(input.as_bytes()).is_err(), "{input}");
    }
    assert!(parse_json_value(&[255]).is_err());
    let nested = |n| format!("{}null{}", "[".repeat(n), "]".repeat(n));
    assert!(parse_json_value(nested(SCHEMA_DEPTH_MAX).as_bytes()).is_ok());
    assert_eq!(
        parse_json_value(nested(SCHEMA_DEPTH_MAX + 1).as_bytes()),
        Err("JSON nesting depth exceeded")
    );
}
