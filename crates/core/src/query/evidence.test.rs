use super::*;
use serde_json::json;
fn check(filter: &str, row: serde_json::Value, opts: EvidenceOptions) -> MatchEvidence {
    let q = Query::parse(filter).unwrap();
    PreparedEvidence::new(&q, opts, false, &Default::default())
        .unwrap()
        .resident(&row)
        .unwrap()
}
#[test]
fn original_utf8_ranges_and_bounded_snippets() {
    for (s, q, start, end) in [
        ("Straße", r#""strasse":i"#, 0, 7),
        ("aßb", r#""ss":i"#, 1, 3),
        ("İstanbul", r#""i":i"#, 0, 2),
        ("ﬃ", r#""f":i"#, 0, 3),
    ] {
        let e = check(q, json!(s), Default::default());
        assert_eq!(e.matches[0].spans, [MatchSpan { start, end }]);
        assert!(!e.truncated);
    }
    let text = format!("{}foo bar foo{}", "é".repeat(750), "X".repeat(490));
    let e = check(
        r#""foo""#,
        json!(text),
        EvidenceOptions {
            max_value_bytes: 64,
            max_spans_per_match: 1,
            ..Default::default()
        },
    );
    let m = &e.matches[0];
    let span = m.spans[0];
    assert_eq!(m.value_start + span.start, 1500);
    assert_eq!(&m.value.as_ref().unwrap()[span.start..span.end], "foo");
    assert!(e.truncated);
    let e = check("/^$/", json!(""), Default::default());
    assert_eq!(e.matches[0].spans, [MatchSpan { start: 0, end: 0 }]);
}
#[test]
fn preserves_boolean_provenance_and_concrete_paths() {
    let row = json!({"items":[{"name":"skip"},{"name":"Goethe Schiller"}]});
    let run = |q| check(q, row.clone(), Default::default());
    let e = run(r#"("Goethe" && "missing") || "Schiller""#);
    assert_eq!(e.matches.len(), 1);
    assert_eq!(e.matches[0].term_index, 2);
    let e = run(r#""Goethe" || "Schiller""#);
    assert_eq!(e.matches.len(), 2);
    assert_eq!(e.matches[1].term_index, 1);
    let e = run(r#""Goethe" && !("missing")"#);
    assert_eq!(e.matches.len(), 1);
    for q in [
        r#"items.name:lower ?= "goethe schiller""#,
        r#"items.name ?~i "goe%sch""#,
        "/goethe|schiller/i",
    ] {
        let e = run(q);
        assert_eq!(e.matches[0].target.to_string(), "items[1].name");
        assert!(!e.matches[0].spans.is_empty());
    }
    let e = run("absent:exists = false");
    assert_eq!(e.matches[0].value, None);
    assert_eq!(e.matches[0].kind, MatchKind::Modifier);
    let e = run("items:length > 1");
    assert_eq!(e.matches[0].target.to_string(), "items");
}

#[test]
fn patterns_and_regex_report_exact_disjoint_ranges() {
    let opts = EvidenceOptions::default();
    let regex = check(
        "/Goethe|Schiller/i",
        json!("Briefe von goethe an SCHILLER"),
        opts,
    );
    assert_eq!(
        regex.matches[0].spans,
        [
            MatchSpan { start: 11, end: 17 },
            MatchSpan { start: 21, end: 29 }
        ]
    );
    let pattern = check(
        r#"title ~ "Br%von""#,
        json!({"title":"Briefe von Goethe"}),
        opts,
    );
    assert_eq!(
        pattern.matches[0].spans,
        [
            MatchSpan { start: 0, end: 2 },
            MatchSpan { start: 7, end: 10 }
        ]
    );
    for filter in ["field:null = true", "field:exists = true"] {
        let structural = check(filter, json!({"field":null}), opts);
        assert_eq!(structural.matches[0].target.to_string(), "field");
        assert!(structural.matches[0].spans.is_empty());
    }
    let sibling = check(
        "a[*].b[*].x ?= a[*].b[*].y",
        json!({"a":[{"b":[{"x":1,"y":2},{"x":2,"y":2}]}]}),
        opts,
    );
    assert_eq!(sibling.matches.len(), 1);
    assert_eq!(sibling.matches[0].target.to_string(), "a[0].b[1].x");
}

#[test]
fn native_domain_values_share_fts_facets_sorting_and_evidence() {
    use crate::{
        Collection, DateKey, DatetimeKey, FacetRequest, FieldType, IpKey, Settings, TimeKey, Value,
        diagnostics::{AccessRoute, SortRoute},
    };
    let path = crate::Path::default();
    let rows = [
        Value::Date(DateKey::parse("2026-01-01").unwrap()),
        Value::Datetime(DatetimeKey::parse("2026-01-01 02:00:00").unwrap()),
        Value::Ip(IpKey::parse("192.168.0.1").unwrap()),
        Value::Time(TimeKey::parse("10:30").unwrap()),
    ];
    let cfg = Settings {
        fields: vec![path.clone()],
        ..Default::default()
    };
    for ty in [FieldType::Auto, FieldType::Date] {
        let c = Collection::build(&rows, cfg.clone().with_field_type(path.clone(), ty)).unwrap();
        let facets = c.facets(&FacetRequest::new(path.clone())).unwrap();
        assert_eq!(facets.distinct_total, 4);
        for value in &rows {
            assert!(facets.buckets.iter().any(|b| &b.value == value));
        }
        for (f, n) in [("@root = 2026-01-01", 2), ("@root = 192.168.0.0/16", 1)] {
            let q = Query::parse(f).unwrap();
            assert!(matches!(
                c.explain(&q).unwrap().terms[0].route,
                AccessRoute::Exact { .. }
            ));
            assert_eq!(
                c.execute(&q, |_| Ok::<_, std::convert::Infallible>(()))
                    .unwrap()
                    .total,
                n
            );
        }
        let sorted = Query::parse("SORT BY @root").unwrap();
        assert!(matches!(
            c.explain(&sorted).unwrap().sort,
            SortRoute::Indexed { .. }
        ));
        for (f, n, frag) in [
            (r#""2026-01""#, 2, "2026-01"),
            (r"/192\.168\./", 1, "192.168."),
        ] {
            let q = Query::parse(f).unwrap();
            let summary = c
                .execute_with_evidence(&q, Default::default(), |hit| {
                    let evidence = hit.evidence.unwrap();
                    let m = &evidence.matches[0];
                    let span = m.spans[0];
                    assert_eq!(&m.value.as_ref().unwrap()[span.start..span.end], frag);
                    Ok::<_, std::convert::Infallible>(())
                })
                .unwrap();
            assert_eq!(summary.total, n);
        }
    }
    let mixed = [rows[0].clone(), Value::from("2026-01-01")];
    let c = Collection::build(&mixed, cfg).unwrap();
    let q = Query::parse("@root = 2026-01-01").unwrap();
    assert!(matches!(
        c.explain(&q).unwrap().terms[0].route,
        AccessRoute::Scan(_)
    ));
    assert_eq!(
        c.execute(&q, |_| Ok::<_, std::convert::Infallible>(()))
            .unwrap()
            .total,
        2
    );
}
