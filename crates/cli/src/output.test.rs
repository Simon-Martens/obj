use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use obj_core::diagnostics::{AccessRoute, ExplainedTerm, Explanation, SortRoute};
use obj_core::ingestion::{FileVersion, RecordHandle};
use serde_json::{Value as JsonValue, json};

use super::*;
use crate::runner::AggregatedIo;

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
        raw_hits: vec![],
        raw_total: 0,
        raw_emitted: 0,
        hits: vec![OwnedHit {
            validation: None,
            tags: Vec::new(),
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

#[test]
fn raw_matches_have_a_distinct_protocol_and_never_enter_compact_json() {
    let mut result = sample_result();
    let structured = &result.hits[0];
    result.raw_hits.push(OwnedRawHit {
        collection: structured.collection.clone(),
        id: "broken".into(),
        ordinal: 1,
        path: "bad.json".into(),
        handle: structured.handle,
        version: structured.version,
        range: 0..8,
        payload: Some(b"{broken}".to_vec()),
        evidence: None,
        error: Some("invalid JSON".into()),
        failure_kind: Some(obj_core::ingestion::FailureKind::Parse),
    });
    result.raw_total = 3;
    result.raw_emitted = 1;
    let render = |format| {
        let mut bytes = Vec::new();
        OutputWriter::new(&mut bytes, format, false)
            .write_query_result(1, "", &result, &[])
            .unwrap();
        String::from_utf8(bytes).unwrap()
    };
    let events = render(OutputFormat::Ndjson)
        .lines()
        .map(|s| serde_json::from_str::<JsonValue>(s).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(events[0]["type"], "hit");
    assert_eq!(events[1]["type"], "raw_hit");
    assert_eq!(events[1]["raw"], "{broken}");
    assert_eq!(events[1]["error"], "invalid JSON");
    assert_eq!(events[1]["failure_kind"], "parse");
    assert!(events[1].get("data").is_none());
    assert_eq!(events[2]["raw_total"], 3);
    assert_eq!(events[2]["raw_emitted"], 1);
    assert_eq!(events[2]["total"], 1);
    assert_eq!(
        render(OutputFormat::Ids).lines().last().unwrap(),
        "people\tbroken\tbad.json\traw"
    );
    assert!(render(OutputFormat::Table).contains("--- Raw fallback matches (3) ---"));
    assert_eq!(
        serde_json::from_str::<JsonValue>(&render(OutputFormat::Compact)).unwrap()["name"],
        "Goethe"
    );
}

#[test]
fn json_format_emits_compact_pretty_envelope_and_empty_array() {
    for pretty in [false, true] {
        for envelope in [false, true] {
            let mut result = sample_result();
            let opts = OutputOptions {
                format: OutputFormat::Json,
                pretty,
                envelope,
                ..Default::default()
            };
            for empty in [false, true] {
                if empty {
                    result.hits.clear();
                }
                let mut out = Vec::new();
                OutputWriter::with_options(&mut out, opts)
                    .write_query_result(1, "", &result, &[])
                    .unwrap();
                let rows: JsonValue = serde_json::from_slice(&out).unwrap();
                assert!(out.ends_with(b"\n"));
                if empty {
                    assert_eq!(rows, json!([]));
                    continue;
                }
                assert_eq!(out.contains(&b' '), pretty);
                let row = if envelope { &rows[0]["data"] } else { &rows[0] };
                assert_eq!(row["name"], "Goethe");
            }
        }
    }
}

#[test]
fn json_format_supports_fields_and_facets() {
    let path = obj_core::Path(vec![obj_core::PathStep::Key("name".into())]);
    let mut buf = Vec::new();
    let mut out = OutputWriter::new(&mut buf, OutputFormat::Json, false);
    out.write_fields(
        "a",
        vec![obj_core::KnownField {
            path: path.clone(),
            indexed: true,
            scalar_order: true,
            is_multivalued: false,
            observed_types: obj_core::ObservedTypes::ID,
            relation_targets: Vec::new(),
        }],
        std::iter::once(&path),
        std::iter::empty(),
    )
    .unwrap();
    out.write_run_done(0, 0, 0).unwrap();
    let fields: JsonValue = serde_json::from_slice(&buf).unwrap();
    assert_eq!(fields[0]["kind"], "Id");
    buf.clear();
    let mut out = OutputWriter::new(&mut buf, OutputFormat::Json, false);
    out.write_facets(
        1,
        &path,
        obj_core::FacetPage {
            buckets: vec![obj_core::FacetBucket {
                value: Value::Bool(true),
                count: 4,
            }],
            distinct_total: 1,
            truncated: false,
            scanned_candidates: 2,
        },
    )
    .unwrap();
    let page: JsonValue = serde_json::from_slice(&buf).unwrap();
    assert_eq!(page["buckets"], json!([{"value":true,"count":4}]));
    assert_eq!(page["field"], "name");

    for (relations, expected) in [
        (
            obj_core::RelationJsonMode::Object,
            json!([{"value":{"collection":"entries","id":"e1"},"count":2}]),
        ),
        (
            obj_core::RelationJsonMode::IdString,
            json!([{"value":"e1","count":2}]),
        ),
    ] {
        buf.clear();
        let mut out = OutputWriter::with_options(
            &mut buf,
            OutputOptions {
                format: OutputFormat::Json,
                relations,
                ..Default::default()
            },
        );
        out.write_facets(
            1,
            &path,
            obj_core::FacetPage {
                buckets: vec![obj_core::FacetBucket {
                    value: Value::Relation {
                        collection: "entries".into(),
                        id: "e1".into(),
                    },
                    count: 2,
                }],
                distinct_total: 1,
                truncated: false,
                scanned_candidates: 0,
            },
        )
        .unwrap();
        let page: JsonValue = serde_json::from_slice(&buf).unwrap();
        assert_eq!(page["buckets"], expected);
    }
}

#[test]
fn compact_scalar_and_facet_table_render_url_email_file_and_directory() {
    for (value, expected) in [
        (
            Value::Url("https://example.org".into()),
            "https://example.org",
        ),
        (Value::Email("a@example.org".into()), "a@example.org"),
        (Value::File("/tmp/doc.json".into()), "/tmp/doc.json"),
        (Value::Directory("/tmp/docs".into()), "/tmp/docs"),
    ] {
        assert_eq!(compact_scalar(&value), expected);
        let mut buf = Vec::new();
        let mut out = OutputWriter::new(&mut buf, OutputFormat::Table, false);
        out.write_facets(
            1,
            &"x".parse().unwrap(),
            obj_core::FacetPage {
                buckets: vec![obj_core::FacetBucket { value, count: 3 }],
                distinct_total: 1,
                truncated: false,
                scanned_candidates: 0,
            },
        )
        .unwrap();
        let table = String::from_utf8(buf).unwrap();
        assert!(table.contains(&format!("{expected} | 3")), "{table}");
    }
}
