use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use obj_core::diagnostics::{AccessRoute, ExplainedTerm, Explanation, SortRoute};
use obj_core::ingestion::{FileVersion, RecordHandle};
use serde_json::{Value as JsonValue, json};

use super::*;
use crate::runner::AggregatedIo;

#[test]
fn compact_json_strips_whitespace_outside_strings_only() {
    let mut out = Vec::new();
    compact_json(
        b"{ \"a\" : \"hello   world\" , \n \"b\" : [ 1 , 2 ] }",
        &mut out,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        r#"{"a":"hello   world","b":[1,2]}"#
    );
}

#[test]
fn ndjson_and_ids_output_emit_expected_events() {
    let result = sample_result();
    let mut ndjson_buf = Vec::new();
    let mut writer = OutputWriter::new(&mut ndjson_buf, OutputFormat::Ndjson, true);
    writer
        .write_query_result(1, r#"name = "Goethe""#, &result, &[])
        .unwrap();
    writer.write_run_done(1, 0, 2_000_000).unwrap();
    let text = String::from_utf8(ndjson_buf).unwrap();
    let lines: Vec<JsonValue> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["type"], "hit");
    assert_eq!(lines[0]["data"]["name"], "Goethe");
    assert_eq!(lines[1]["type"], "query_done");
    assert_eq!(lines[1]["plans"][0]["plan"]["terms"][0]["route"], "Exact");
    assert_eq!(lines[2]["type"], "run_done");

    let mut ids_buf = Vec::new();
    let mut ids_writer = OutputWriter::new(&mut ids_buf, OutputFormat::Ids, false);
    ids_writer.write_query_result(1, "", &result, &[]).unwrap();
    assert_eq!(
        String::from_utf8(ids_buf).unwrap(),
        "people\tgoethe\t/tmp/goethe.json\n"
    );
}

fn sample_result() -> ExecutedQuery {
    let doc = Value::from_record(&json!({"name":"Goethe","y":1})).unwrap();
    ExecutedQuery {
        hits: vec![OwnedHit {
            evidence: None,
            collection: "people".into(),
            id: "goethe".into(),
            handle: RecordHandle {
                segment: 0,
                slot: 0,
            },
            ordinal: 0,
            path: PathBuf::from("/tmp/goethe.json"),
            range: 0..24,
            version: FileVersion {
                len: 24,
                created: None,
                modified: UNIX_EPOCH,
            },
            payload: None,
            value: Some(doc),
        }],
        total: 1,
        emitted: 1,
        complete: true,
        elapsed_ns: 1_234_000,
        first_hit_ns: Some(500_000),
        io: AggregatedIo::default(),
        explanations: vec![(
            "people".into(),
            Explanation {
                terms: vec![ExplainedTerm {
                    term_index: 0,
                    route: AccessRoute::Exact { index: 0 },
                    covered_segments: 1,
                }],
                sort: SortRoute::InputOrder,
            },
        )],
    }
}

#[test]
fn ndjson_hit_streams_sequence_data_raw_and_locator_variants() {
    let mut result = sample_result();
    let hit = &mut result.hits[0];
    hit.payload = Some(b"ignored when decoded".to_vec());
    let mut raw = hit.clone();
    raw.value = None;
    raw.payload = Some(b"raw bytes".to_vec());
    let mut locator = raw.clone();
    locator.payload = None;
    result.hits.extend([raw, locator]);
    result.total = 3;
    result.emitted = 3;
    let mut buf = Vec::new();
    OutputWriter::new(&mut buf, OutputFormat::Ndjson, false)
        .write_query_result(1, "", &result, &[])
        .unwrap();
    let events: Vec<JsonValue> = std::str::from_utf8(&buf)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events.len(), 4);
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["sequence"], index + 1);
        assert_eq!(event["protocol_version"], PROTOCOL_VERSION);
    }
    assert_eq!(events[0]["data"]["name"], "Goethe");
    assert!(events[0].get("raw").is_none());
    assert_eq!(events[1]["raw"], "raw bytes");
    assert!(events[1].get("data").is_none());
    assert!(events[2].get("data").is_none());
    assert!(events[2].get("raw").is_none());
    assert_eq!(events[3]["type"], "query_done");
}

#[test]
fn compact_and_table_include_the_matched_field_and_snippet() {
    let mut result = sample_result();
    result.hits[0].evidence = Some(
        serde_json::from_value(json!({
            "truncated": false,
            "matches":[{"target":"name","kind":"fts","term_index":0,"value":"Goethe",
                        "spans":[{"start":0,"end":6}]}]
        }))
        .unwrap(),
    );
    for format in [OutputFormat::Table, OutputFormat::Compact] {
        let mut buf = Vec::new();
        OutputWriter::new(&mut buf, format, false)
            .write_query_result(1, "", &result, &[])
            .unwrap();
        let text = String::from_utf8(buf).unwrap();
        if format == OutputFormat::Compact {
            let item: JsonValue = serde_json::from_str(text.trim()).unwrap();
            assert_eq!(item["data"]["name"], "Goethe");
            assert_eq!(item["matches"][0]["target"], "name");
        } else {
            assert!(text.contains("name  Goethe"));
        }
    }
}
