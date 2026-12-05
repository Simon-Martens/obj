use serde_json::json;

use super::*;

#[test]
fn find_match_span_handles_unicode_case_folding() {
    let text = "Große Straße in Weimar";
    let span = find_match_span(text, "STRASSE", false).unwrap();
    assert_eq!(&text[span.0..span.1], "Straße");
    assert!(find_match_span(text, "STRASSE", true).is_none());
}

#[test]
fn record_detail_state_folds_arrays_by_default_and_toggles() {
    let doc = Value::from_record(&json!({
        "name": "Goethe",
        "tags": ["writer", "poet"],
        "meta": {"city": "Weimar"}
    }))
    .unwrap();
    let mut state = RecordDetailState::default();
    let rows = state.build_rows(&doc, None, "weimar", false);
    assert!(rows.iter().any(|r| r.label == "city" && r.matched));
    // Arrays start folded, so `[0]` is not shown until expanded.
    assert!(!rows.iter().any(|r| r.label == "[0]"));
    state.toggle_branch("tags", true);
    let expanded = state.build_rows(&doc, None, "", false);
    assert!(
        expanded
            .iter()
            .any(|r| r.label == "[0]" && r.value == "writer")
    );
}

#[test]
fn snippets_and_detail_rows_use_the_same_engine_ranges() {
    let doc = Value::from_record(&json!({"title":"Goethe und Schiller im Almanach"})).unwrap();
    let rows = [doc.clone()];
    let col = obj_core::Collection::build(&rows, Default::default()).unwrap();
    for (q, parts) in [
        ("/Goethe|Schiller/i", vec!["Goethe", "Schiller"]),
        (r#"title ~ "Almanach""#, vec!["Almanach"]),
        (r#""schiller":i"#, vec!["Schiller"]),
    ] {
        let e = col
            .collect_evidence(&obj_core::Query::parse(q).unwrap(), 0, &Default::default())
            .unwrap();
        let tree = RecordDetailState::default().build_rows(&doc, Some(&e), "", false);
        assert!(tree[0].matched);
        assert_eq!(
            tree[0]
                .highlight_spans
                .iter()
                .map(|s| &tree[0].value[s.start..s.end])
                .collect::<Vec<_>>(),
            parts
        );
        let hit = OwnedHit {
            validation: None,
            tags: Vec::new(),
            collection: "docs".into(),
            id: "1".into(),
            handle: obj_core::ingestion::RecordHandle {
                segment: 0,
                slot: 0,
            },
            ordinal: 0,
            path: "a.json".into(),
            range: 0..1,
            version: obj_core::ingestion::FileVersion {
                len: 1,
                modified: std::time::UNIX_EPOCH,
                created: None,
            },
            payload: None,
            value: None,
            evidence: Some(e),
        };
        let (snippet, ranges) = hit_snippet(&hit, None, 80);
        assert_eq!(
            ranges
                .iter()
                .map(|s| &snippet[s.start..s.end])
                .collect::<Vec<_>>(),
            parts
        );
    }
}
