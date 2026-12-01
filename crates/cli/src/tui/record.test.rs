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
    let rows = state.build_rows(&doc, "weimar", false);
    assert!(rows.iter().any(|r| r.label == "city" && r.matched));
    // Arrays start folded, so `[0]` is not shown until expanded.
    assert!(!rows.iter().any(|r| r.label == "[0]"));
    state.toggle_branch("tags", true);
    let expanded = state.build_rows(&doc, "", false);
    assert!(
        expanded
            .iter()
            .any(|r| r.label == "[0]" && r.value == "writer")
    );
}
