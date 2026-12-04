use serde_json::json;

use crate::{
    CaseSensitivity, Collection, Comparison, Query, QuerySummary, Settings, Sort, SortDirection,
    diagnostics::{AccessRoute, ExplainedTerm, ScanReason, SortRoute, TermWork},
};

use super::tests::{compare, fts, path, run, worked_records};

fn worked_query() -> Query<'static> {
    Query {
        terms: vec![
            compare(path("year"), Comparison::Eq, json!(1808)),
            fts("abc", CaseSensitivity::Sensitive),
        ],
        ..Query::default()
    }
}

#[test]
fn trace_counts_exact_work_in_caller_order() {
    let records = worked_records();
    let settings = Settings {
        fields: vec![path("year")],
        auto_fts: true,
        ..Default::default()
    };
    let indexed = Collection::build_segmented(&records, settings, 2).unwrap();
    let query = worked_query();

    let mut ordinals = vec![];
    let observed = indexed
        .query(&query)
        .diagnostics(|hit| {
            ordinals.push(hit.ordinal);
        })
        .unwrap();
    assert_eq!((observed.summary, ordinals), run(&indexed, &query));
    assert_eq!(
        observed.summary,
        QuerySummary {
            total: 1,
            emitted: 1
        }
    );
    assert_eq!(observed.explanation, indexed.explain(&query).unwrap());
    assert_eq!(
        observed.explanation.terms,
        [
            ExplainedTerm {
                term_index: 0,
                route: AccessRoute::Exact { index: 0 },
                covered_segments: 3
            },
            ExplainedTerm {
                term_index: 1,
                route: AccessRoute::Candidates { index: 1 },
                covered_segments: 3
            },
        ]
    );
    assert_eq!(
        observed.work_by_term,
        [
            TermWork {
                input_slots: 5,
                index_hits: 2,
                output_slots: 2,
                ..TermWork::default()
            },
            TermWork {
                input_slots: 2,
                index_hits: 1,
                candidates_checked: 1,
                output_slots: 1,
                ..TermWork::default()
            },
        ]
    );
    assert_eq!(observed.observations.len(), 6);
    assert!(observed.observations[3].skipped);
    assert!(observed.observations[5].skipped);
    assert_eq!(observed.observations[3].work, TermWork::default());
    assert!(observed.first_hit_ns.unwrap() <= observed.total_ns);
}

#[test]
fn reversed_work_and_empty_delivery_are_reported() {
    let records = worked_records();
    let settings = Settings {
        fields: vec![path("year")],
        auto_fts: true,
        ..Default::default()
    };
    let indexed = Collection::build_segmented(&records, settings, 2).unwrap();
    let mut query = worked_query();
    query.terms.reverse();
    query.limit = Some(0);
    let reversed = indexed.query(&query).diagnostics(|_| {}).unwrap();
    assert_eq!(
        reversed.work_by_term,
        [
            TermWork {
                input_slots: 5,
                index_hits: 2,
                candidates_checked: 2,
                output_slots: 2,
                ..TermWork::default()
            },
            TermWork {
                input_slots: 2,
                index_hits: 2,
                output_slots: 1,
                ..TermWork::default()
            },
        ]
    );
    assert_eq!(
        reversed.summary,
        QuerySummary {
            total: 1,
            emitted: 0
        }
    );
    assert_eq!(reversed.first_hit_ns, None);
}

#[test]
fn scan_reasons_and_sort_route_are_explained() {
    let records = worked_records();
    let settings = Settings {
        fields: vec![path("year")],
        auto_fts: false,
        ..Default::default()
    };
    let collection = Collection::build(&records, settings).unwrap();
    let mut query = Query {
        terms: vec![compare(path("year"), Comparison::Ne, json!(1808))],
        sort: vec![Sort {
            collation: None,
            path: path("year").into(),
            direction: SortDirection::Descending,
        }],
        ..Query::default()
    };
    let trace = collection.query(&query).diagnostics(|_| {}).unwrap();
    assert_eq!(
        trace.explanation.terms[0].route,
        AccessRoute::Scan(ScanReason::UnsupportedComparison)
    );
    assert_eq!(trace.explanation.sort, SortRoute::Indexed { index: 0 });
    assert_eq!(trace.work_by_term[0].records_scanned, 5);
    assert_eq!(trace.work_by_term[0].index_hits, 0);
    assert_eq!(trace.summary.total, 1);

    query.terms = vec![compare(path("tag"), Comparison::Eq, json!(null))];
    query.sort[0].path = path("title").into();
    let trace = collection.query(&query).diagnostics(|_| {}).unwrap();
    assert_eq!(
        trace.explanation.terms[0].route,
        AccessRoute::Scan(ScanReason::UnindexedPath)
    );
    assert_eq!(trace.explanation.sort, SortRoute::Computed);
    assert_eq!(trace.work_by_term[0].records_scanned, 5);
    assert_eq!(trace.summary.total, 1);

    query.terms = vec![fts("a", CaseSensitivity::Sensitive)];
    let short = Collection::build(&records, Settings::default()).unwrap();
    assert_eq!(
        collection.explain(&query).unwrap().terms[0].route,
        AccessRoute::Scan(ScanReason::TextIndexDisabled)
    );
    assert_eq!(
        short.explain(&query).unwrap().terms[0].route,
        AccessRoute::Exact { index: 0 }
    );
    query.terms = vec![fts("a", CaseSensitivity::Insensitive)];
    assert_eq!(
        short.explain(&query).unwrap().terms[0].route,
        AccessRoute::Scan(ScanReason::ShortNeedle)
    );
}

#[test]
fn build_inventory_reports_keys_and_posting_memberships() {
    let records = [
        json!({"v":"aa"}),
        json!({"v":"aa"}),
        json!({"v":"ab"}),
        json!({}),
    ];
    let settings = Settings {
        fields: vec![path("v")],
        auto_fts: true,
        ..Default::default()
    };
    let (collection, report) = Collection::build_with_diagnostics(&records, settings).unwrap();
    assert_eq!(report.records, 4);
    assert_eq!(report.segments, 1);
    assert!(report.field_ns + report.fts_ns + report.finalization_ns <= report.total_ns);
    assert_eq!(report.indexes.len(), 2);
    for (info, inventory) in collection.indexes().zip(report.indexes) {
        assert_eq!(inventory.info, *info);

        assert_eq!(inventory.info.covered_slots, 4);
        let expected = match info.target {
            crate::IndexTarget::Field(_) => (2, 3, 18),
            crate::IndexTarget::WholeRecord | crate::IndexTarget::Fts(_) => (4, 7, 19),
        };
        assert_eq!(
            (
                inventory.distinct_keys,
                inventory.posting_memberships,
                inventory.payload_bytes
            ),
            expected
        );
    }
}

#[test]
fn text_inventory_counts_adjacent_and_skip_one_memberships_independently() {
    let records = [json!("aaa"), json!("aa")];
    let (_, report) = Collection::build_with_diagnostics(&records, Settings::default()).unwrap();
    let inventory = &report.indexes[0];
    assert_eq!(inventory.distinct_keys, 3);
    assert_eq!(inventory.posting_memberships, 5);
}

#[test]
fn inventory_counts_shared_field_keys_and_grams_once_across_segments() {
    let records = [json!("ab"), json!("bc"), json!("ab"), json!("cd")];
    let settings = Settings {
        fields: vec![crate::Path::default()],
        auto_fts: true,
        ..Default::default()
    };
    let collection = Collection::build_segmented(&records, settings.clone(), 2).unwrap();
    let (_, first) = Collection::build_with_diagnostics(&records[..2], settings.clone()).unwrap();
    let (_, second) = Collection::build_with_diagnostics(&records[2..], settings).unwrap();
    for ((index, first), second) in collection
        .indexes
        .iter()
        .zip(first.indexes)
        .zip(second.indexes)
    {
        let inventory = index.inventory().unwrap();
        let expected = match inventory.info.target {
            crate::IndexTarget::Field(_) => (3, 4),
            crate::IndexTarget::WholeRecord | crate::IndexTarget::Fts(_) => (7, 12),
        };
        assert_eq!(
            (inventory.distinct_keys, inventory.posting_memberships),
            expected
        );
        assert_eq!(
            inventory.payload_bytes,
            first.payload_bytes + second.payload_bytes
        );
    }
}

#[test]
fn whole_record_candidates_require_field_verification() {
    let rows = [
        json!({"name":"Goethe","tag":"a","title":"Almanach Leipzig Wien 100%"}),
        json!({"name":"goethe","tag":"ü","title":"Wien Leipzig 1000"}),
        json!({"note":"Goethe","other":"aü","title":"Liebe"}),
        json!({"name":"Schiller","title":"Goethe"}),
        json!({"title":["Leip","Wien"]}),
    ];
    let collection = Collection::build(
        &rows,
        Settings {
            fields: vec![path("title")],
            auto_fts: true,
            ..Default::default()
        },
    )
    .unwrap();
    let oracle = super::tests::scan(&rows);
    for (filter, expected, checked) in [
        (r#"name ?= "Goethe""#, vec![0], 3),
        (r#"name = "Goethe""#, vec![0], 3),
        (r#"title ~ "Almanach""#, vec![0], 1),
        (r#"title ?~ "%Goethe%""#, vec![3], 3),
        (r#"title ~ "Leip%Wien""#, vec![0], 3),
        (r#"title ~ "100\%""#, vec![0], 1),
        (r#"tag ?= "a""#, vec![0], 2),
        (r#"tag = "a""#, vec![0], 2),
        (r#"tag ~ "ü""#, vec![1], 2),
        (r#"title ~ "Liebe""#, vec![2], 1),
        (r#"!(name ?= "Goethe")"#, vec![1, 2, 3, 4], 3),
    ] {
        let query = Query::parse(filter).unwrap();
        let trace = collection.query(&query).diagnostics(|_| {}).unwrap();
        assert_eq!(
            trace.explanation.terms[0].route,
            AccessRoute::Candidates { index: 1 },
            "{filter}"
        );
        assert_eq!(
            trace.work_by_term[0].candidates_checked, checked,
            "{filter}"
        );
        assert_eq!(run(&collection, &query), run(&oracle, &query), "{filter}");
        assert_eq!(run(&collection, &query).1, expected, "{filter}");
        if filter == r#"name ?= "Goethe""# {
            assert_eq!(trace.work_by_term[0].candidates_rejected, 2);
            assert_eq!(trace.work_by_term[0].output_slots, 1);
        }
    }
}

#[test]
fn field_index_has_priority_and_unsupported_predicates_keep_scan_semantics() {
    let rows = [
        json!({"title":"Liebe","language": [], "year":1808.0, "flag":true, "meta":null}),
        json!({"title":"","language":["german"],"year":1.808e3}),
        json!({"language":["german","french"],"places":[]}),
        json!({"title":"foo","places":"bar"}),
    ];
    let mut collection = Collection::build(
        &rows,
        Settings {
            fields: vec![path("title"), path("rank")],
            auto_fts: true,
            ..Default::default()
        },
    )
    .unwrap();
    collection.indexes.reverse();
    let unindexed = AccessRoute::Scan(ScanReason::UnindexedPath);
    let unsupported = AccessRoute::Scan(ScanReason::UnsupportedComparison);
    let oracle = super::tests::scan(&rows);
    for (filter, route, expected) in [
        (
            r#"title = "Liebe""#,
            AccessRoute::Exact { index: 2 },
            vec![0],
        ),
        (
            r#"title ~ "Liebe""#,
            AccessRoute::Candidates { index: 0 },
            vec![0],
        ),
        (
            r#"language = "ger""#,
            AccessRoute::Candidates { index: 0 },
            vec![],
        ),
        (
            r#"language ~ "ger""#,
            AccessRoute::Candidates { index: 0 },
            vec![1],
        ),
        (r#"places ?= """#, unindexed, vec![]),
        (r#"places ~ """#, unindexed, vec![3]),
        (r#"places ~ "%%""#, unindexed, vec![3]),
        (r#"places !~ "foo""#, unindexed, vec![3]),
        (r#"places ?!= "bar""#, unindexed, vec![]),
        ("year = 1808", unindexed, vec![0, 1]),
        ("flag = true", unindexed, vec![0]),
        ("meta = null", unindexed, vec![0]),
        ("rank != 1808", unsupported, vec![]),
        (r#"places ?= title"#, unindexed, vec![]),
        (r#"year > 1800"#, unindexed, vec![0, 1]),
    ] {
        let query = Query::parse(filter).unwrap();
        assert_eq!(
            collection.explain(&query).unwrap().terms[0].route,
            route,
            "{filter}"
        );
        assert_eq!(run(&collection, &query), run(&oracle, &query), "{filter}");
        assert_eq!(run(&collection, &query).1, expected, "{filter}");
    }
}

#[test]
fn nested_and_or_not_preserves_sort_bounds_and_trace_observations() {
    use crate::{Term, storage::SortBounds};
    let rows = [json!({"n": 0}), json!({"n": 1}), json!({"n": 2})];
    let collection = Collection::build(
        &rows,
        Settings {
            fields: vec![path("n")],
            auto_fts: false,
            ..Default::default()
        },
    )
    .unwrap();
    let pred = |op, n: i32| compare(path("n"), op, json!(n));
    let mut query = Query::parse("SORT BY n ASC").unwrap();
    // Both endpoints are inside a nested conjunction. Together they exclude every row.
    query.terms = vec![Term::And(vec![
        Term::And(vec![pred(Comparison::Ge, 2), pred(Comparison::Lt, 2)]),
        pred(Comparison::Ge, 0),
    ])];
    let bindings = super::plan::bind(&query).unwrap();
    let plan = collection.plan(&query, &bindings).unwrap();
    assert_eq!(plan.sort_bounds, SortBounds::Empty);
    #[cfg(feature = "file-ingestion")]
    assert!(plan.expr.is_positive_conjunction());

    query.terms = vec![Term::Or(vec![
        pred(Comparison::Eq, 1),
        Term::Not(Box::new(pred(Comparison::Eq, 1))),
        pred(Comparison::Eq, 2),
    ])];
    let bindings = super::plan::bind(&query).unwrap();
    let plan = collection.plan(&query, &bindings).unwrap();
    assert_eq!(plan.sort_bounds, SortBounds::Unbounded);
    #[cfg(feature = "file-ingestion")]
    assert!(!plan.expr.is_positive_conjunction());
    let trace = collection.query(&query).diagnostics(|_| {}).unwrap();
    assert_eq!(trace.summary.total, 3);
    let work: Vec<_> = trace
        .observations
        .iter()
        .map(|o| {
            (
                o.term_index,
                o.segment_index,
                o.work.input_slots,
                o.work.output_slots,
                o.skipped,
            )
        })
        .collect();
    assert_eq!(
        work,
        [(0, 0, 3, 1, false), (1, 0, 2, 0, false), (2, 0, 0, 0, true)]
    );
}
