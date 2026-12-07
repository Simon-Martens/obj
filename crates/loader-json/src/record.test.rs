use super::*;
use crate::scan;
use obj_core::{CaseSensitivity, Value, helpers::TextFinder};
use std::ops::ControlFlow::{Break, Continue};

fn evaluate(layout: &mut Layout, bytes: &[u8]) -> Result<Value, Error> {
    let record = SonicRecord::parse(Path::new("source.json"), bytes, layout, None)?;
    Value::from_record(&record)
}

#[test]
fn values_preserve_spelling_escapes_and_duplicate_keys() {
    let mut layout = Layout::default();
    let raw=br#"{"n":[123456789012345678901234567890,1.808e3,1808.0],"a\u0062":"old","ab":"\uD83C\uDF89","a\"b":"a\\b\n","obj":{"c":3,"\u0063":7}}"#;
    let value = evaluate(&mut layout, raw).unwrap();
    let Value::Object(map) = value else { panic!() };
    assert_eq!(map["ab"], Value::String("🎉".into()));
    assert_eq!(map["a\"b"], Value::String("a\\b\n".into()));
    assert_eq!(
        map["n"],
        Value::Array(
            ["123456789012345678901234567890", "1.808e3", "1808.0"]
                .map(|s| Value::Number(s.into()))
                .into()
        )
    );
    assert_eq!(map["obj"], evaluate(&mut layout, br#"{"c":7}"#).unwrap());
}

#[test]
fn strict_syntax_with_and_without_reused_layout() {
    let valid = br#"{"key":"hello","other":[]}"#;
    for invalid in [
        b"".as_slice(),
        b"{",
        b"[1,]",
        b"{} trailing",
        br#"{"key":1,}"#,
        br#"{"key":1} []"#,
        br#"{"key": 1,"other":[1,2}"#,
        br#"{"key":"\z","other":[]}"#,
        br#"{"key":"\uZZZZ","other":[]}"#,
        br#"{"key":"\ud800","other":[]}"#,
        br#"{"key":"\udc00","other":[]}"#,
        br#"{"key":"\ud800\u0041","other":[]}"#,
        b"{\"key\":\"hello\x01\",\"other\":[]}",
        br#"{"key":01,"other":[]}"#,
        br#"{"key":1.,"other":[]}"#,
        br#"{"key":NaN,"other":[]}"#,
        br#"{"key":"hello","other":[1, ]}"#,
        b"\"\xff\"",
        br#"{"key":"hello","other":truejunk}"#,
        br#"{"key":"hello","other":nul}"#,
        br#"{"key":"hello","other":{]}}"#,
    ] {
        for warm in [false, true] {
            let mut layout = Layout::default();
            if warm {
                evaluate(&mut layout, valid).unwrap();
            }
            let err = evaluate(&mut layout, invalid).unwrap_err();
            assert!(
                err.to_string().contains("source.json"),
                "{invalid:?}: {err}"
            );
        }
    }
    let deep = format!("{}0{}", "[".repeat(129), "]".repeat(129));
    assert!(matches!(
        evaluate(&mut Layout::default(), deep.as_bytes()),
        Err(Error::DepthLimit)
    ));
    let boundary = format!("{}0{}", "[".repeat(128), "]".repeat(128));
    SonicRecord::parse(
        Path::new("x"),
        boundary.as_bytes(),
        &mut Layout::default(),
        None,
    )
    .unwrap();
}

#[test]
fn cached_layout_agrees_with_serde_for_alternate_shapes_and_modified_bytes() {
    let mut layout = Layout::default();
    let fixtures: &[&[u8]] = &[
        br#"{"a":"text","b":123,"c":["x"],"d":false}"#,
        br#"{"a":0,"b":true,"c":{},"d":null}"#,
        br#"{"a":[],"b":"a\"b","c":[1,2],"d":1.2}"#,
        br#"{"d":1,"d":2,"c":{"b":1,"b":2}}"#,
        br#"{"d":3,"d":4,"c":{"x":2}}"#,
        br#"{}"#,
        br#"[{"a":1}, 2, null, false]"#,
    ];
    for input in fixtures.iter().cycle().take(fixtures.len() * 3) {
        let expected: serde_json::Value = serde_json::from_slice(input).unwrap();
        assert_eq!(
            evaluate(&mut layout, input).unwrap(),
            Value::from_record(&expected).unwrap()
        );
    }
    let template = fixtures[0];
    for pos in 0..template.len() {
        for replacement in [
            0, b' ', b'7', b'"', b'\\', b'}', b'{', b'[', b']', b':', b',', b'+', b'-', 0xff,
        ] {
            evaluate(&mut layout, template).unwrap();
            let mut bytes = template.to_vec();
            bytes[pos] = replacement;
            let expected = serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .map(|v| Value::from_record(&v).unwrap());
            assert_eq!(evaluate(&mut layout, &bytes).ok(), expected, "{bytes:?}");
        }
    }
}

#[test]
fn fts_searches_only_surviving_decoded_values() {
    for (json, needle, expected) in [
        (r#"{"keyOnly":true,"nothing":null}"#, "keyOnly", false),
        (r#"{"keyOnly":true,"nothing":null}"#, "true", false),
        (r#"{"keyOnly":true,"nothing":null}"#, "null", false),
        (r#"{"v":"Fa\u0075st"}"#, "faust", true),
        (r#"{"v":"frühling"}"#, "FRÜHLING", true),
        (r#"{"v":"Straße"}"#, "STRASSE", true),
        (r#"{"v":"hidden","v":"other"}"#, "hidden", false),
        (r#"[{"v":"hidden","\u0076":"other"}]"#, "hidden", false),
        (r#"{"n":123456789012345678901234567890}"#, "4567890", true),
        (r#"{"a":"hello","b":"world"}"#, "absent", false),
    ] {
        let mut layout = Layout::default();
        let row = SonicRecord::parse(Path::new("x"), json.as_bytes(), &mut layout, None).unwrap();
        let term = TextFinder::new(needle, CaseSensitivity::Insensitive).unwrap();
        assert_eq!(
            scan::matches(&term, &row, &mut String::new()).unwrap(),
            expected
        );
    }
}

#[test]
fn shallow_break_stops_callback_delivery() {
    for raw in [r#"{"a":1,"b":2}"#, "[1,2]"] {
        let mut layout = Layout::default();
        let row = SonicRecord::parse(Path::new("x"), raw.as_bytes(), &mut layout, None).unwrap();
        let mut events = 0;
        row.read(&mut |_| {
            events += 1;
            Ok(Break(()))
        })
        .unwrap();
        assert_eq!(events, 1);
        events = 0;
        row.read(&mut |event| {
            events += 1;
            Ok(match event {
                Event::Object | Event::Array => Continue(()),
                _ => Break(()),
            })
        })
        .unwrap();
        assert_eq!(events, 2);
    }
}

#[test]
fn failed_shape_never_replaces_validated_layout() {
    let mut layout = Layout::default();
    for invalid in [br#"{"x":1,"x":2,"#.as_slice(), br#"{"x":1,"x":2"#, b"\\"] {
        assert!(evaluate(&mut layout, invalid).is_err());
    }
    let expected = Value::from_record(&serde_json::json!({"x":2})).unwrap();
    assert_eq!(
        evaluate(&mut layout, br#"{"x":1,"x":2}"#).unwrap(),
        expected
    );
    assert!(evaluate(&mut layout, br#"{"a":1,"a":2,"#).is_err());
    let mut seen = Vec::new();
    SonicRecord::parse(Path::new("x"), br#"{"a":1,"a":2}"#, &mut layout, None)
        .unwrap()
        .read(&mut |event| {
            if let Event::Field(k, _) = event {
                seen.push(k.to_owned());
            }
            Ok(Continue(()))
        })
        .unwrap();
    assert_eq!(seen, ["a"]);
}

#[test]
fn typed_nodes_resolve_keys_indices_and_wildcards_without_retyping_dirty_text() {
    use obj_core::{DateKey, DatetimeKey, FieldType, IpKey, TimeKey};
    let fields = [
        ("day", FieldType::Date),
        ("meta.ts", FieldType::Datetime),
        ("events[*].at", FieldType::Time),
        ("events[0].at", FieldType::Auto),
        ("events[0].ip", FieldType::Ip),
        ("events[*].day", FieldType::Date),
    ]
    .map(|(p, ty)| (p.parse().unwrap(), ty))
    .into_iter()
    .collect();
    let trie = TypeTrie::compile(&fields, &Default::default());
    let bytes = br#"{"day":"2024-02-29","meta":{"ts":"2026-03-01 02:00:00+02:00"},
        "events":[{"at":"09:00","ip":"2001:DB8::1","day":"2024-02-29"},
                  {"at":"09\u003a00","ip":"::1","day":"invalid"}]}"#;
    let mut layout = Layout::default();
    let row =
        SonicRecord::parse(Path::new("source.json"), bytes, &mut layout, trie.as_ref()).unwrap();
    let value = Value::from_record(&row).unwrap();
    let day = Value::Date(DateKey::parse("2024-02-29").unwrap());
    for (p, expected) in [
        ("day", day.clone()),
        (
            "meta.ts",
            Value::Datetime(DatetimeKey::parse("2026-03-01T00:00:00Z").unwrap()),
        ),
        ("events[0].at", Value::from("09:00")),
        (
            "events[0].ip",
            Value::Ip(IpKey::parse("2001:db8::1").unwrap()),
        ),
        ("events[0].day", day),
        (
            "events[1].at",
            Value::Time(TimeKey::parse("09:00").unwrap()),
        ),
        ("events[1].ip", Value::from("::1")),
        ("events[1].day", Value::from("invalid")),
    ] {
        let path = p.parse().unwrap();
        assert_eq!(
            obj_core::extract_field(&row, &path).unwrap(),
            Some(expected.clone())
        );
        assert_eq!(
            obj_core::extract_field(&value, &path).unwrap(),
            Some(expected)
        );
    }
}

#[test]
fn relation_rules_preserve_borrowed_text_and_raw_rejection() {
    let types = [("nested.id".parse().unwrap(), obj_core::FieldType::Id)].into();
    let relations = [("links[*]".parse().unwrap(), "places".into())].into();
    let trie = TypeTrie::compile(&types, &relations).unwrap();
    let bytes = br#"{"nested":{"id":"abc"},"links":["def"]}"#;
    let mut layout = Layout::default();
    let row = SonicRecord::parse(Path::new("r.json"), bytes, &mut layout, Some(&trie)).unwrap();
    let value = Value::from_record(&row).unwrap();
    assert_eq!(
        row.unescaped_raw(),
        Some(std::str::from_utf8(bytes).unwrap())
    );
    assert_eq!(
        value.get(&"nested.id".parse().unwrap()),
        Some(&Value::Id("abc".into()))
    );
    assert_eq!(
        value.get(&"links[0]".parse().unwrap()),
        Some(&Value::Relation {
            collection: "places".into(),
            id: "def".into(),
        })
    );
}

#[test]
fn url_email_file_and_directory_types_preserve_raw_spans_and_variants() {
    use obj_core::FieldType;
    let fields = [
        ("site", FieldType::Url),
        ("mail", FieldType::Email),
        ("doc", FieldType::File),
        ("root", FieldType::Directory),
    ]
    .map(|(p, ty)| (p.parse().unwrap(), ty))
    .into_iter()
    .collect();
    let trie = TypeTrie::compile(&fields, &Default::default()).unwrap();
    let bytes = br#"{"site":"https://example.org","mail":"a@b.c","doc":"/a/b.json","root":"/a"}"#;
    let mut layout = Layout::default();
    let row = SonicRecord::parse(Path::new("r.json"), bytes, &mut layout, Some(&trie)).unwrap();
    assert_eq!(
        row.unescaped_raw(),
        Some(std::str::from_utf8(bytes).unwrap())
    );
    let value = Value::from_record(&row).unwrap();
    for (p, expected) in [
        ("site", Value::Url("https://example.org".into())),
        ("mail", Value::Email("a@b.c".into())),
        ("doc", Value::File("/a/b.json".into())),
        ("root", Value::Directory("/a".into())),
    ] {
        let path = p.parse().unwrap();
        assert_eq!(
            obj_core::extract_field(&row, &path).unwrap(),
            Some(expected.clone())
        );
        assert_eq!(value.get(&path), Some(&expected));
    }
}

/// Verify pretty-printed nested objects/arrays trim whitespace from sonic_rs lazy spans.
#[test]
fn pretty_printed_nested_values_trim_json_whitespace_and_export() {
    let pretty = serde_json::to_vec_pretty(&serde_json::json!({
        "code": "REC-0004",
        "year": 1802,
        "chapters": [
            { "cid": "CH-1", "heading": "Vorrede", "pages": 12 },
            { "cid": "CH-2", "heading": "Gedichte", "pages": -3 }
        ]
    }))
    .unwrap();
    let mut layout = Layout::default();
    let row = SonicRecord::parse(Path::new("bundle.json"), &pretty, &mut layout, None).unwrap();
    let mut out = Vec::new();
    let mut writer = obj_core::JsonStreamWriter::new(
        &mut out,
        obj_core::JsonStreamFormat::JsonArray,
        obj_core::RelationJsonMode::Object,
    );
    writer.write_record(&row).unwrap();
    writer.finish().unwrap();
    let exported: serde_json::Value = serde_json::from_slice(&out).unwrap();
    let expected: serde_json::Value = serde_json::from_slice(&pretty).unwrap();
    assert_eq!(exported[0], expected);
    assert_eq!(
        Value::from_record(&row).unwrap(),
        Value::from_record(&expected).unwrap()
    );
}
