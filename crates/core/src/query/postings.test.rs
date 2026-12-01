use serde_json::{Value, json};

use crate::{Collection, Path, PathStep, Settings, storage::DictionaryBackend};

use super::{
    Comparison, Query, Sort, SortDirection, Term,
    tests::{compare, path, run, scan, worked_records},
};

#[test]
fn field_indexes_and_ordering_agree_with_scans_on_both_backends() {
    let records = worked_records();
    let each = Path(vec![PathStep::Key("tag".into()), PathStep::Each]);
    let oracle = scan(&records);

    for backend in [DictionaryBackend::Memory, DictionaryBackend::Sorted] {
        let settings = Settings {
            field_types: Default::default(),
            auto_fts: false,
            fields: vec![path("tag"), each.clone(), path("year")],
        };
        let indexed = Collection::build_segmented(&records, settings, 2, backend).unwrap();
        for term in [
            compare(path("tag"), Comparison::Eq, json!([])),
            compare(path("tag"), Comparison::Eq, json!(null)),
            compare(path("tag"), Comparison::Eq, json!("")),
            compare(path("tag"), Comparison::Eq, json!(["ger", "ger"])),
            compare(path("tag"), Comparison::Eq, json!(["ger"])),
            compare(each.clone(), Comparison::Eq, json!("ger")),
            compare(each.clone(), Comparison::Ne, json!("eng")),
            compare(path("absent"), Comparison::Eq, json!(null)),
        ] {
            let query = Query {
                terms: vec![term],
                ..Query::default()
            };
            assert_eq!(run(&indexed, &query), run(&oracle, &query));
        }

        for (direction, expected) in [
            (SortDirection::Ascending, [0, 1, 2, 3, 4]),
            (SortDirection::Descending, [2, 0, 1, 3, 4]),
        ] {
            let mut query = Query {
                sort: vec![Sort {
                    collation: None,
                    path: path("year").into(),
                    direction,
                }],
                ..Query::default()
            };
            assert_eq!(run(&indexed, &query).1, expected);
            query.offset = 1;
            query.limit = Some(3);
            assert_eq!(run(&indexed, &query), run(&oracle, &query));

            query.terms = vec![compare(path("tag"), Comparison::Ne, json!(null))];
            assert_eq!(run(&indexed, &query), run(&oracle, &query));
        }
    }
}

#[test]
fn ranges_are_bounded_to_the_literal_type_and_keep_exact_decimals() {
    let records = [
        "null",
        "true",
        "1",
        "1.00",
        "1.00000000000000000001",
        "9007199254740993",
        "9007199254740992",
        "-0",
        r#""0""#,
        r#""""#,
        "[]",
        "{}",
        r#""ä""#,
    ]
    .map(|text| serde_json::from_str::<Value>(text).unwrap());
    let root = Path::default();
    let oracle = scan(&records);
    let settings = Settings {
        field_types: Default::default(),
        auto_fts: false,
        fields: vec![root.clone()],
    };
    let indexed =
        Collection::build_segmented(&records, settings, 3, DictionaryBackend::Memory).unwrap();

    for (comparison, literal, ordinals) in [
        (Comparison::Eq, "1e0", vec![2, 3]),
        (Comparison::Ge, "9007199254740993", vec![5]),
        (Comparison::Lt, "1", vec![7]),
        (Comparison::Le, "1", vec![2, 3, 7]),
        (Comparison::Gt, "1", vec![4, 5, 6]),
        (Comparison::Ge, r#""0""#, vec![8, 12]),
        (Comparison::Lt, r#""""#, vec![]),
        (Comparison::Le, r#""""#, vec![9]),
    ] {
        let term = compare(
            root.clone(),
            comparison,
            serde_json::from_str(literal).unwrap(),
        );
        let query = Query {
            terms: vec![term],
            ..Query::default()
        };
        assert_eq!(run(&indexed, &query).1, ordinals);
        assert_eq!(run(&indexed, &query), run(&oracle, &query));
    }
}

#[test]
fn scalar_ranges_use_exact_postings_without_terminal_arrays() {
    use crate::diagnostics::AccessRoute;

    let records = [json!({}), json!(null), json!(0), json!(1), json!("2")];
    let root = Path::default();
    let indexed = Collection::build(
        &records,
        Settings {
            field_types: Default::default(),
            auto_fts: false,
            fields: vec![root.clone()],
        },
    )
    .unwrap();
    let query = Query {
        terms: vec![compare(root, Comparison::Ge, json!(1))],
        ..Query::default()
    };
    assert_eq!(
        indexed.explain(&query).unwrap().terms[0].route,
        AccessRoute::Exact { index: 0 }
    );
    assert_eq!(run(&indexed, &query).1, [3]);
}

#[test]
fn empty_array_queries_use_exact_field_postings_across_segments() {
    use crate::diagnostics::AccessRoute;

    let records = [
        json!({"places": [], "contributors": ["a"]}),
        json!({"places": ["b"], "contributors": []}),
        json!({}),
    ];
    let fields = [path("places"), path("contributors")];
    let settings = Settings {
        field_types: Default::default(),
        fields: fields.to_vec(),
        auto_fts: false,
    };
    let indexed =
        Collection::build_segmented(&records, settings, 1, DictionaryBackend::Memory).unwrap();
    for (index, field) in fields.into_iter().enumerate() {
        let query = Query {
            terms: vec![compare(field, Comparison::Eq, json!([]))],
            ..Query::default()
        };
        assert_eq!(
            indexed.explain(&query).unwrap().terms[0].route,
            AccessRoute::Exact { index }
        );
        assert_eq!(run(&indexed, &query).1, [index as u64]);
    }
}

#[test]
fn ordered_merge_preserves_ties_and_missing_across_segments() {
    let records = [
        json!({"v":3}),
        json!({}),
        json!({"v":3}),
        json!({"v":null}),
        json!({"v":1}),
        json!({"v":"1"}),
        json!({"v":3}),
        json!({}),
        json!({"v":false}),
    ];
    let settings = Settings {
        field_types: Default::default(),
        auto_fts: false,
        fields: vec![path("v")],
    };
    let oracle = scan(&records);
    for size in [1, 2, 4, 9] {
        let indexed = Collection::build_segmented(
            &records,
            settings.clone(),
            size,
            DictionaryBackend::Memory,
        )
        .unwrap();
        for (direction, expected) in [
            (SortDirection::Ascending, [3, 8, 4, 0, 2, 6, 5, 1, 7]),
            (SortDirection::Descending, [5, 0, 2, 6, 4, 8, 3, 1, 7]),
        ] {
            let query = Query {
                sort: vec![Sort {
                    collation: None,
                    path: path("v").into(),
                    direction,
                }],
                ..Query::default()
            };
            assert_eq!(run(&indexed, &query).1, expected);
            for (offset, limit) in [(1, 4), (5, 4), (u64::MAX, u64::MAX), (1, 0)] {
                let page = Query {
                    offset,
                    limit: Some(limit),
                    ..query.clone()
                };
                assert_eq!(run(&indexed, &page), run(&oracle, &page));
            }
        }
    }
}

#[test]
fn a_container_in_an_excluded_record_allows_computed_order() {
    let records = [json!({"v": []}), json!({"v":2}), json!({"v":1})];
    let indexed = Collection::build(
        &records,
        Settings {
            field_types: Default::default(),
            auto_fts: false,
            fields: vec![path("v")],
        },
    )
    .unwrap();
    assert!(!indexed.indexes().next().unwrap().scalar_order);
    let query = Query {
        terms: vec![Term::Predicate {
            path: path("v").into(),
            comparison: Comparison::Ge,
            quantifier: crate::Quantifier::Any,
            operand: crate::Operand::Literal(1.into()),
        }],
        sort: vec![Sort {
            collation: None,
            path: path("v").into(),
            direction: SortDirection::Ascending,
        }],
        ..Query::default()
    };
    assert_eq!(run(&indexed, &query).1, [2, 1]);
}

#[test]
fn indexed_boolean_ranges_stop_at_boolean_keys() {
    use crate::diagnostics::AccessRoute;

    let records = [
        json!(null),
        json!(false),
        json!(true),
        json!(0),
        json!("false"),
    ];
    let indexed = Collection::build(
        &records,
        Settings {
            field_types: Default::default(),
            fields: vec![Path::default()],
            auto_fts: false,
        },
    )
    .unwrap();
    for (filter, expected) in [
        ("@root < false", &[][..]),
        ("@root <= false", &[1]),
        ("@root > false", &[2]),
        ("@root < true", &[1]),
        ("@root >= true", &[2]),
        ("@root > true", &[]),
    ] {
        let query = Query::parse(filter).unwrap();
        assert!(matches!(
            indexed.explain(&query).unwrap().terms[0].route,
            AccessRoute::Exact { .. }
        ));
        assert_eq!(run(&indexed, &query).1, expected, "{filter}");
    }
}

#[test]
fn diagnostics_count_the_unrestricted_range_after_a_selective_equality() {
    let rows = [json!(0), json!(1), json!(2), json!(3)];
    let indexed = Collection::build(
        &rows,
        Settings {
            field_types: Default::default(),
            fields: vec![Path::default()],
            auto_fts: false,
        },
    )
    .unwrap();
    let query = Query::parse("@root = 2 && @root > 0").unwrap();
    assert_eq!(run(&indexed, &query), run(&scan(&rows), &query));
    let diagnostics = indexed
        .execute_with_diagnostics(&query, |_| Ok::<_, std::convert::Infallible>(()))
        .unwrap();
    let range = &diagnostics.work_by_term[1];
    assert_eq!(
        (range.input_slots, range.index_hits, range.output_slots),
        (1, 3, 1)
    );
}
