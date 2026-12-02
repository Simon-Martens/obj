use super::*;
use crate::{layout::Layout, record::SonicRecord};
use obj_core::{CaseSensitivity, FieldType, Value};

fn padded(raw: &str) -> Vec<u8> {
    let mut bytes = raw.as_bytes().to_vec();
    bytes.resize(bytes.len().max(512), b' ');
    bytes
}

#[test]
fn span_visits_and_search_match_the_general_reader() {
    let trie = TypeTrie::compile(
        &[("ts".parse().unwrap(), FieldType::Datetime)].into(),
        &[("links[*]".parse().unwrap(), "targets".into())].into(),
    )
    .unwrap();
    let raw = r#"{"z":[{},[],false,true,null,{"a":"Gß","b":1e500,"c":-0.1200}],"links":["abc"],"ts":"2026-03-01T00:00:00+02:00","q":"a\"b\nc"}"#;
    let bytes = padded(raw);
    let path = Path::new("source.json");
    for types in [None, Some(&trie)] {
        let mut layout = Layout::default();
        let sonic = SonicRecord::parse(path, &bytes, &mut layout, types).unwrap();
        let mut spans = Spans::default();
        let row = spans.parse(&bytes, path, types).unwrap();
        assert_eq!(
            obj_core::record_to_json_string(&row).unwrap(),
            obj_core::record_to_json_string(&sonic).unwrap()
        );
        for q in [
            "gss",
            "1e500",
            "2026-02-28",
            "a\"b\nc",
            "false",
            "links",
            "abc",
        ] {
            let f = TextFinder::new(q, CaseSensitivity::Insensitive).unwrap();
            assert_eq!(
                row.matches(&f, &mut String::new()).unwrap(),
                crate::scan::matches(&f, &sonic, &mut String::new()).unwrap(),
                "{q}"
            );
        }
    }
}

#[test]
fn malformed_layouts_and_ambiguous_names_defer_to_the_general_reader() {
    let mut spans = Spans::default();
    let path = Path::new("row.json");
    for raw in [
        r#"{"a":0,"a":1}"#,
        r#"[{"c":1,"a":2}]"#,
        r#"{"a\u0062":1}"#,
        r#""\uD83C\uDF89""#,
        r#""\ud800""#,
        r#""\z""#,
        "01",
        "[1,]",
        "{]",
        r#"{"x":1e}"#,
        "0 true",
        "-",
        "[1 2]",
        "{}",
        r#"{"a":-0,"b":-2E+30,"c":3.10}"#,
    ] {
        let bytes = padded(raw);
        let mut layout = Layout::default();
        let general = SonicRecord::parse(path, &bytes, &mut layout, None);
        if let Some(row) = spans.parse(&bytes, path, None) {
            assert_eq!(
                Value::from_record(&row),
                Value::from_record(&general.unwrap())
            );
        }
    }
    let deep = padded(&format!("{}0{}", "[".repeat(129), "]".repeat(129)));
    assert!(spans.parse(&deep, path, None).is_none());
    let duplicate = padded(r#"{"x":0,"x":1}"#);
    assert!(spans.parse(&duplicate, path, None).is_none());
}

#[test]
fn accepted_byte_mutations_agree_with_the_json_reference_parser() {
    let seed =
        br#"{"b":[true,false,null,0,-0,12.340,-2E-3,{"a":"escaped\n","b":"text"}],"a":"end"}"#;
    let mut spans = Spans::default();
    let path = Path::new("mutated.json");
    for i in 0..seed.len() {
        for &c in b"[],{}:\\\" .-09etfn\x01\xff" {
            let mut bytes = seed.to_vec();
            bytes[i] = c;
            bytes.resize(512, b' ');
            if let Some(record) = spans.parse(&bytes, path, None) {
                let expected: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                let output =
                    obj_core::record_to_json_vec(&record, &obj_core::JsonOptions::compact())
                        .unwrap();
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&output).unwrap(),
                    expected
                );
            }
        }
    }
}

#[test]
fn dense_documents_fall_back_with_bounded_scratch() {
    let raw = format!("[{}0]", "0,".repeat(20000));
    let mut spans = Spans::default();
    assert!(
        spans
            .parse(raw.as_bytes(), Path::new("dense"), None)
            .is_none()
    );
    assert!(spans.tokens.len() <= 16 * 1024);
    let bytes = padded(r#"{"x":1}"#);
    assert!(spans.parse(&bytes, Path::new("next"), None).is_some());
}
