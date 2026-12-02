use std::convert::Infallible;

use serde_json::{Value, json};

use crate::{Collection, Path, PathStep, Settings};

use super::{
    CaseSensitivity, Comparison, Error, ExecuteError, Hit, Query, QuerySummary, Sort,
    SortDirection, Term,
};

pub(super) fn scan(records: &[Value]) -> Collection<'_, serde_json::Value> {
    Collection::build(
        records,
        Settings {
            fields: vec![],
            auto_fts: false,
        },
    )
    .unwrap()
}

pub(super) fn path(key: &str) -> Path {
    Path(vec![PathStep::Key(key.into())])
}

pub(super) fn compare(path: Path, comparison: Comparison, literal: Value) -> Term<'static> {
    Term::Predicate {
        path: path.into(),
        comparison,
        quantifier: crate::Quantifier::Any,
        operand: crate::Operand::Literal(crate::Literal::from_record(&literal).unwrap()),
    }
}

pub(super) fn fts(needle: &str, case: CaseSensitivity) -> Term<'static> {
    Term::Fts {
        needle: needle.into(),
        case,
    }
}

pub(super) fn run(
    collection: &Collection<'_, serde_json::Value>,
    query: &Query,
) -> (QuerySummary, Vec<u64>) {
    let mut hits = Vec::new();
    let summary = collection
        .query(query)
        .for_each(|hit| {
            hits.push(hit.ordinal);
        })
        .unwrap();
    (summary, hits)
}

pub(super) fn matching(
    collection: &Collection<'_, serde_json::Value>,
    terms: Vec<Term<'static>>,
) -> Vec<u64> {
    run(
        collection,
        &Query {
            terms,
            ..Query::default()
        },
    )
    .1
}

pub(super) fn worked_records() -> [Value; 5] {
    [
        json!({"year":1808,"tag":["ger","ger"],"a":"ab","b":"bc"}),
        json!({"year":1808,"tag":[],"title":"abc"}),
        json!({"year":1810,"tag":null,"title":"abc"}),
        json!({"tag":"","title":"else"}),
        json!({"title":"else"}),
    ]
}

#[test]
fn comparisons_distinguish_missing_empty_and_present_values() {
    let values = [
        json!(null),
        json!(""),
        json!(" "),
        json!([]),
        json!({}),
        json!([null]),
        json!({"key": null}),
        json!(0),
        json!(false),
    ];
    let mut records = vec![json!({})];
    records.extend(values.iter().map(|value| json!({"a": value})));
    let collection = scan(&records);

    for (index, value) in values.into_iter().enumerate() {
        let ordinal = index as u64 + 1;
        assert_eq!(
            matching(
                &collection,
                vec![compare(path("a"), Comparison::Eq, value.clone())]
            ),
            if value.is_null() {
                vec![1, 6]
            } else {
                vec![ordinal]
            },
        );
        assert_eq!(
            matching(&collection, vec![compare(path("a"), Comparison::Ne, value)]),
            match ordinal {
                1 => vec![2, 3, 5, 7, 8, 9],
                2 => vec![3],
                3 => vec![2],
                8 | 9 => Vec::new(),
                _ => (1..records.len() as u64)
                    .filter(|&other| other != ordinal)
                    .collect(),
            },
        );
    }
    let each = Path(vec![PathStep::Key("a".into()), PathStep::Each]);
    assert_eq!(
        matching(
            &collection,
            vec![compare(each, Comparison::Eq, json!(null))]
        ),
        [6]
    );
}

#[test]
fn field_names_and_date_like_values_are_literal() {
    let records = [
        json!({"name:lower": "ABC", "a.length": 9, "year:date": "2026-11-28", "a": "9"}),
        json!({"name:lower": "abc", "a": {"length": 9}, "year:date": "2026-11-29"}),
    ];
    let collection = scan(&records);
    for (key, value, expected) in [
        ("name:lower", json!("abc"), vec![1]),
        ("a.length", json!(9), vec![0]),
        ("year:date", json!("2026-11-28"), vec![0]),
        ("a", json!(9), vec![]),
    ] {
        assert_eq!(
            matching(&collection, vec![compare(path(key), Comparison::Eq, value)]),
            expected
        );
    }
    assert_eq!(
        matching(
            &collection,
            vec![compare(
                path("year:date"),
                Comparison::Lt,
                json!("2026-11-29")
            )]
        ),
        [0],
    );
}

#[test]
fn nested_json_equality_uses_exact_numbers_and_preserves_array_order() {
    let records = [
        serde_json::from_str(r#"{"n":[1, 2], "a": false}"#).unwrap(),
        json!({"n": [2, 1], "a": false}),
        json!({"n": [1, 2], "b": false}),
        json!({"n": [1, 2]}),
    ];
    let literal = serde_json::from_str(r#"{"a":false,"n":[1.00,2e0]}"#).unwrap();
    let collection = scan(&records);
    assert_eq!(
        matching(
            &collection,
            vec![compare(Path::default(), Comparison::Eq, literal)]
        ),
        [0],
    );
}

#[test]
fn fts_is_literal_and_keeps_string_and_number_spans_separate() {
    let records = [
        json!({"a": "ab", "b": "bc", "only_in_key": null}),
        json!({"text": ["Straße", "abc"]}),
        json!({"text": ["STRASSE", false, 1808]}),
        json!("Straße"),
        json!(1808),
    ];
    let collection = scan(&records);
    for (needle, case, expected) in [
        ("abc", CaseSensitivity::Sensitive, vec![1]),
        ("STRASSE", CaseSensitivity::Sensitive, vec![2]),
        ("STRASSE", CaseSensitivity::Insensitive, vec![1, 2, 3]),
        ("1808", CaseSensitivity::Sensitive, vec![2, 4]),
        ("only_in_key", CaseSensitivity::Sensitive, vec![]),
        ("false", CaseSensitivity::Sensitive, vec![]),
    ] {
        assert_eq!(matching(&collection, vec![fts(needle, case)]), expected);
    }
}

#[test]
fn scan_oracle_matches_the_worked_fixture() {
    let records = worked_records();
    let collection = scan(&records);
    for (tag, ordinal) in [(json!([]), 1), (json!(null), 2), (json!(""), 3)] {
        assert_eq!(
            matching(&collection, vec![compare(path("tag"), Comparison::Eq, tag)]),
            [ordinal]
        );
    }
    let each = Path(vec![PathStep::Key("tag".into()), PathStep::Each]);
    assert_eq!(
        matching(
            &collection,
            vec![compare(each, Comparison::Eq, json!("ger"))]
        ),
        [0]
    );

    let mut terms = vec![
        compare(path("year"), Comparison::Eq, json!(1808)),
        fts("abc", CaseSensitivity::Sensitive),
    ];
    assert_eq!(matching(&collection, terms.clone()), [1]);
    terms.reverse();
    assert_eq!(matching(&collection, terms), [1]);

    let mut query = Query {
        sort: vec![Sort {
            collation: None,
            path: path("year").into(),
            direction: SortDirection::Descending,
        }],
        ..Query::default()
    };
    assert_eq!(run(&collection, &query).1, [2, 0, 1, 3, 4]);
    query.offset = 1;
    query.limit = Some(2);
    assert_eq!(
        run(&collection, &query),
        (
            QuerySummary {
                total: 5,
                emitted: 2
            },
            vec![0, 1]
        )
    );
}

#[test]
fn computed_order_is_total_for_scalars_and_keeps_missing_values_last() {
    let records = [
        json!({"a": "9"}),
        json!({"a": 9}),
        json!({"a": null}),
        json!({}),
        json!({"a": false}),
        json!({"a": 9}),
        json!({"a": true}),
        json!({"a": -4}),
    ];
    let collection = scan(&records);
    for (direction, expected) in [
        (SortDirection::Ascending, [2, 4, 6, 7, 1, 5, 0, 3]),
        (SortDirection::Descending, [0, 1, 5, 7, 6, 4, 2, 3]),
    ] {
        let query = Query {
            sort: vec![Sort {
                collation: None,
                path: path("a").into(),
                direction,
            }],
            ..Query::default()
        };
        assert_eq!(run(&collection, &query).1, expected);
    }
}

#[test]
fn validates_every_term_and_sort_before_delivering_a_page() {
    let records = [json!({"a": 2}), json!({"a": []})];
    let collection = scan(&records);
    let mut query = Query {
        sort: vec![Sort {
            collation: None,
            path: path("a").into(),
            direction: SortDirection::Ascending,
        }],
        limit: Some(1),
        ..Query::default()
    };
    let reject_emission =
        |_: Hit<'_, serde_json::Value>| -> Result<(), Infallible> { panic!("unexpected emission") };
    assert_eq!(
        collection.query(&query).try_for_each(reject_emission),
        Err(ExecuteError::Query(Error::ContainerSortKey { ordinal: 1 })),
    );
    query.terms = vec![compare(path("a"), Comparison::Eq, json!(2))];
    assert_eq!(run(&collection, &query).1, [0]);
    query.terms = vec![
        compare(path("a"), Comparison::Gt, json!(3)),
        compare(path("a"), Comparison::Ge, json!(null)),
    ];
    assert_eq!(
        collection.query(&query).try_for_each(reject_emission),
        Err(ExecuteError::Query(Error::InvalidRangeLiteral)),
    );
    query.terms = vec![fts("", CaseSensitivity::Sensitive)];
    assert_eq!(
        scan(&[]).query(&query).try_for_each(reject_emission),
        Err(ExecuteError::Query(Error::EmptyNeedle)),
    );
    query.terms.clear();
    let crate::Target::Data(path) = &mut query.sort[0].path else {
        unreachable!()
    };
    path.0.push(PathStep::Each);
    assert_eq!(
        collection.query(&query).try_for_each(reject_emission),
        Err(ExecuteError::Query(Error::WildcardSort)),
    );
}

#[test]
fn pages_keep_exact_totals_and_propagate_callback_failure() {
    let records = worked_records();
    let collection = scan(&records);
    for query in [
        Query {
            limit: Some(0),
            ..Query::default()
        },
        Query {
            offset: u64::MAX,
            limit: Some(u64::MAX),
            ..Query::default()
        },
    ] {
        assert_eq!(
            run(&collection, &query),
            (
                QuerySummary {
                    total: 5,
                    emitted: 0
                },
                vec![]
            )
        );
    }

    let mut delivered = Vec::new();
    let result = collection.query(&Query::default()).try_for_each(|hit| {
        assert!(std::ptr::eq(hit.record, &records[hit.ordinal as usize]));
        delivered.push(hit.ordinal);
        if hit.ordinal == 1 {
            Err("closed")
        } else {
            Ok(())
        }
    });
    assert_eq!(result, Err(ExecuteError::Callback("closed")));
    assert_eq!(delivered, [0, 1]);
}

#[test]
fn out_of_range_resident_number_can_be_compared_to_other_types() {
    let records = [serde_json::from_str("1e999999999999999999999").unwrap()];
    let collection = scan(&records);
    for literal in [json!(null), json!(false), json!("1"), json!([]), json!({})] {
        let eq = compare(Path::default(), Comparison::Eq, literal.clone());
        let matches_ne = literal.is_null() || literal.is_array() || literal.is_object();
        let ne = compare(Path::default(), Comparison::Ne, literal);
        assert!(matching(&collection, vec![eq]).is_empty());
        assert_eq!(
            matching(&collection, vec![ne]).len(),
            usize::from(matches_ne)
        );
    }

    let numeric_query = Query {
        terms: vec![compare(Path::default(), Comparison::Eq, json!(1))],
        ..Query::default()
    };
    assert_eq!(
        collection
            .query(&numeric_query)
            .try_for_each(|_| Ok::<_, Infallible>(())),
        Err(ExecuteError::Query(Error::Number(
            crate::NumberError::ExponentOutOfRange
        )))
    );
}

#[test]
fn computed_pages_cross_sort_windows_with_stable_ties_and_missing_keys() {
    let count = 9301;
    let records: Vec<_> = (0..count)
        .map(|i| {
            if i % 7 == 0 {
                json!({})
            } else {
                json!({"v": (i * 31) % 107})
            }
        })
        .collect();
    let collection = scan(&records);
    for direction in [SortDirection::Ascending, SortDirection::Descending] {
        let mut expected: Vec<u64> = (0..count).collect();
        expected.sort_by_key(|i| {
            (
                i % 7 == 0,
                if i % 7 == 0 {
                    0
                } else if direction == SortDirection::Ascending {
                    (i * 31) % 107
                } else {
                    107 - (i * 31) % 107
                },
            )
        });
        for (offset, limit) in [
            (0, None),
            (4090, Some(17)),
            (0, Some(2)),
            (9200, Some(u64::MAX)),
            (u64::MAX, Some(1)),
        ] {
            let query = Query {
                sort: vec![Sort {
                    collation: None,
                    path: path("v").into(),
                    direction,
                }],
                offset,
                limit,
                ..Query::default()
            };
            let (summary, hits) = run(&collection, &query);
            assert_eq!(summary.total, count);
            assert_eq!(
                hits,
                expected[offset.min(count) as usize
                    ..offset.saturating_add(limit.unwrap_or(u64::MAX)).min(count) as usize]
            );
        }
    }
}

#[test]
fn limited_sort_validates_late_keys_before_delivering_any_hit() {
    let records = [json!({"v": 1}), json!({"v": []})];
    let collection = scan(&records);
    for (offset, limit) in [(0, 0), (0, 1), (100, 1)] {
        let query = Query {
            offset,
            limit: Some(limit),
            sort: vec![Sort {
                collation: None,
                path: path("v").into(),
                direction: SortDirection::Ascending,
            }],
            ..Query::default()
        };
        let result = collection
            .query(&query)
            .try_for_each::<()>(|_| panic!("unexpected hit"));
        if (offset, limit) == (0, 1) {
            assert_eq!(
                result,
                Err(ExecuteError::Query(Error::ContainerSortKey { ordinal: 1 }))
            );
        } else {
            assert_eq!(
                result,
                Ok(QuerySummary {
                    total: 2,
                    emitted: 0
                })
            );
        }
    }
}

#[test]
fn large_computed_pages_extract_each_numeric_key_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let reads: Vec<_> = (0..5000).map(|_| AtomicUsize::new(0)).collect();
    let reader = |counter: &AtomicUsize, emit: &mut crate::Visitor<'_>| {
        counter.fetch_add(1, Ordering::Relaxed);
        emit(crate::Event::Number("42")).map(|_| ())
    };
    let records = crate::Records::with_reader(&reads, &reader);
    let collection = Collection::build(
        records,
        Settings {
            fields: vec![],
            auto_fts: false,
        },
    )
    .unwrap();
    for counter in &reads {
        counter.store(0, Ordering::Relaxed);
    }
    let query = Query {
        sort: vec![Sort {
            collation: None,
            path: Path(vec![]).into(),
            direction: SortDirection::Descending,
        }],
        ..Query::default()
    };
    let mut next = 0;
    collection
        .query(&query)
        .for_each(|hit| {
            assert_eq!(hit.ordinal, next);
            next += 1;
        })
        .unwrap();
    assert_eq!(next, reads.len() as u64);
    assert!(
        reads
            .iter()
            .all(|counter| counter.load(Ordering::Relaxed) == 1)
    );
}

#[test]
fn compound_order_matches_across_indexed_and_computed_routes() {
    use crate::diagnostics::SortRoute;
    let rows = [
        json!({"n":1,"s":"a","k":1}),
        json!({"n":2}),
        json!({"s":"z"}),
        json!({"n":1,"s":"a","k":2}),
        json!({"n":2,"s":"b"}),
        json!({}),
        json!({"n":1,"s":"a","k":2}),
        json!({"n":1,"s":"b"}),
    ];
    let indexed = Collection::build_segmented(
        &rows,
        Settings {
            fields: vec![path("n")],
            auto_fts: false,
        },
        2,
        crate::storage::DictionaryBackend::Memory,
    )
    .unwrap();
    let computed = scan(&rows);
    let mut q = Query::parse("SORT BY n DESC, s ASC, k DESC").unwrap();
    assert_eq!(
        indexed.explain(&q).unwrap().sort,
        SortRoute::IndexedPrefix { index: 0 }
    );
    assert_eq!(computed.explain(&q).unwrap().sort, SortRoute::Computed);
    let expected = [4, 1, 3, 6, 0, 7, 2, 5];
    for offset in 0..=rows.len() {
        for limit in 0..=rows.len() {
            q.offset = offset as u64;
            q.limit = Some(limit as u64);
            for c in [&indexed, &computed] {
                assert_eq!(
                    run(c, &q).1,
                    expected[offset..(offset + limit).min(rows.len())]
                );
            }
        }
    }
    let invalid = Query::parse("SORT BY n, tags[*]").unwrap();
    assert_eq!(
        indexed.explain(&invalid).unwrap_err(),
        crate::Error::WildcardSort
    );
}

#[test]
fn indexed_prefix_reads_container_suffix_only_for_overlapping_ties() {
    let rows = [
        json!({"n":1, "s":[]}),
        json!({"n":2, "s":{}}),
        json!({"n":2,"s":0}),
    ];
    let collection = Collection::build(
        &rows,
        Settings {
            fields: vec![path("n")],
            auto_fts: false,
        },
    )
    .unwrap();
    let mut query = Query::parse("SORT BY n, s").unwrap();
    query.limit = Some(1);
    assert_eq!(run(&collection, &query).1, [0]);
    query.offset = 1;
    assert_eq!(
        collection
            .query(&query)
            .try_for_each::<()>(|_| panic!("unexpected hit")),
        Err(ExecuteError::Query(Error::ContainerSortKey { ordinal: 1 }))
    );
}

#[test]
fn indexed_sort_range_bounds_skip_out_of_range_keys() {
    let records: Vec<_> = (0..1000).map(|n| json!({"n": n})).collect();
    let mut col = Collection::build(
        &records,
        Settings {
            fields: vec![path("n")],
            auto_fts: false,
        },
    )
    .unwrap();
    let (index, store) = col.indexes[0]
        .field_index()
        .unwrap()
        .counting_index(path("n"));
    col.indexes[0] = index;
    let filter = "n >= 400 && n < 410";
    let query = Query::parse(filter).unwrap();
    assert_eq!(run(&col, &query).1, (400..410).collect::<Vec<_>>());
    let filter_visits = store.take_visits();
    for (direction, expected) in [
        ("ASC", [400, 401, 402, 403, 404]),
        ("DESC", [409, 408, 407, 406, 405]),
    ] {
        let mut query = Query::parse(&format!("{filter} SORT BY n {direction}")).unwrap();
        query.limit = Some(5);
        let (summary, page) = run(&col, &query);
        assert_eq!(summary.total, 10);
        assert_eq!(page, expected);
        let sort_visits = store.take_visits() - filter_visits;
        assert!(
            (5..=10).contains(&sort_visits),
            "{direction}: {sort_visits}"
        );
    }
}

#[test]
fn indexed_sort_bounds_soundness_matrix() {
    let mut rows: Vec<_> = (0..2000)
        .rev()
        .map(|i| json!({"n": i % 1000, "label": i}))
        .collect();
    rows.extend([json!({"n":"missing?"}), json!({"n":null}), json!({})]);
    let oracle = scan(&rows);
    for field_backend in [crate::FieldBackend::BTree, crate::FieldBackend::Flat] {
        let col = Collection::build_with_options(
            &rows,
            Settings {
                fields: vec![path("n")],
                auto_fts: false,
            },
            crate::BuildOptions {
                field_backend,
                segment_records: Some(64),
                ..Default::default()
            },
        )
        .unwrap();
        for filter in [
            "n = 42",
            "n > 10 && n <= 20",
            "n > 20 && n < 10",
            "n < 5 || n > 990",
            "!(n >= 10 && n <= 20)",
            "n:null = true",
            "n = null",
            "n >= 10",
            "n >= 10 && n <= 20",
        ] {
            for order in ["n ASC", "n DESC", "n ASC, label DESC"] {
                let query = Query::parse(&format!("{filter} SORT BY {order}")).unwrap();
                assert_eq!(
                    run(&col, &query),
                    run(&oracle, &query),
                    "{filter} / {order}"
                );
            }
        }
    }
}

fn typed_sort_records() -> Vec<crate::Literal<'static>> {
    use crate::{DateKey, DatetimeKey, IpKey, Literal, TimeKey};
    (0..192)
        .map(|i| {
            let n = (i * 13) % 31;
            let id = format!("{n:02}");
            let target = if i / 64 == 1 { "cities" } else { "people" };
            Literal::Object(
                [
                    ("date", Literal::Date(DateKey(n))),
                    ("datetime", Literal::Datetime(DatetimeKey(i128::from(n)))),
                    ("time", Literal::Time(TimeKey(n as u64))),
                    ("ip", Literal::Ip(IpKey::V4(n as u32))),
                    ("id", Literal::Id(id.clone().into())),
                    (
                        "single_target",
                        Literal::Relation {
                            collection: "people".into(),
                            id: id.clone().into(),
                        },
                    ),
                    (
                        "relation",
                        Literal::Relation {
                            collection: target.into(),
                            id: id.into(),
                        },
                    ),
                ]
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
            )
        })
        .collect()
}

#[test]
fn indexed_sort_bounds_on_typed_fields() {
    use crate::{DateKey, DatetimeKey, IpKey, Literal, TimeKey};
    let rows = typed_sort_records();
    for name in [
        "date",
        "datetime",
        "time",
        "ip",
        "id",
        "relation",
        "single_target",
    ] {
        let build = |fields| {
            Collection::build_with_options(
                &rows,
                Settings {
                    fields,
                    auto_fts: false,
                },
                crate::BuildOptions {
                    segment_records: Some(64),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        // Include the preceding relation field so segment-local target IDs can differ.
        let fields = if name == "single_target" {
            vec![path("relation"), path(name)]
        } else {
            vec![path(name)]
        };
        let col = build(fields);
        let oracle = build(vec![]);
        let value = match name {
            "date" => Literal::Date(DateKey(10)),
            "datetime" => Literal::Datetime(DatetimeKey(10)),
            "time" => Literal::Time(TimeKey(10)),
            "ip" => Literal::Ip(IpKey::V4(10)),
            _ => Literal::String("10".into()),
        };
        for direction in ["ASC", "DESC"] {
            let mut query = Query::parse(&format!("SORT BY {name} {direction}")).unwrap();
            query.terms.push(Term::Predicate {
                path: path(name).into(),
                comparison: Comparison::Ge,
                quantifier: crate::Quantifier::Any,
                operand: crate::Operand::Literal(value.clone()),
            });
            let hits = |c: &Collection<'_, Literal<'_>>| {
                let mut hits = vec![];
                c.query(&query)
                    .for_each(|h| {
                        hits.push(h.ordinal);
                    })
                    .unwrap();
                hits
            };
            let expected = hits(&oracle);
            assert!(!expected.is_empty());
            assert_eq!(hits(&col), expected, "{name} {direction}");
        }
    }
}

#[test]
fn collection_indexed_field_value_parity_flat_and_btree() {
    use crate::{IndexedFieldValue::*, Value as V};
    let variants = [
        json!({}),
        json!({"v":null}),
        json!({"v":[]}),
        json!({"v":{}}),
        json!({"v":{"a":1}}),
        json!({"v":["only"]}),
        json!({"v":[1,{"a":2}]}),
        json!({"v":[[]]}),
        json!({"v":["z","a","z"]}),
    ];
    let expected = [
        Missing,
        Scalar(V::Null),
        Scalar(V::Array(vec![])),
        Scalar(V::Object(Default::default())),
        Container,
        Multiple(vec![V::String("only".into())]),
        Container,
        Container,
        Multiple(vec![V::String("a".into()), V::String("z".into())]),
    ];
    let rows: Vec<_> = variants.iter().cycle().take(200).cloned().collect();
    let field = path("v");
    for backend in [crate::FieldBackend::Flat, crate::FieldBackend::BTree] {
        let col = Collection::build_with_options(
            rows.as_slice(),
            Settings {
                fields: vec![field.clone()],
                auto_fts: false,
            },
            crate::BuildOptions {
                field_backend: backend,
                segment_records: Some(64),
                ..Default::default()
            },
        )
        .unwrap();
        for i in 0..rows.len() {
            assert_eq!(
                col.indexed_field_value(i as u64, &field).unwrap().as_ref(),
                Some(&expected[i % variants.len()])
            );
        }
        assert_eq!(col.indexed_field_value(0, &path("other")).unwrap(), None);
        assert!(matches!(
            col.indexed_field_value(200, &field),
            Err(Error::InvalidRecordRange)
        ));
    }
}

#[test]
fn forward_values_preserve_typed_domains_and_implicit_arrays() {
    use crate::{IndexedFieldValue::*, Value as V};
    let values = [
        V::Date(crate::DateKey(42)),
        V::Time(crate::TimeKey(7)),
        V::Datetime(crate::DatetimeKey(-1)),
        V::Ip(crate::IpKey::V4(5)),
        V::Id("07".into()),
        V::Relation {
            collection: "people".into(),
            id: "07".into(),
        },
    ];
    let child = |s: &'static str| V::Object([("type".into(), V::String(s.into()))].into());
    let rows: Vec<_> = values
        .iter()
        .cycle()
        .take(129)
        .map(|v| {
            V::Object(
                [
                    ("v".into(), v.clone()),
                    (
                        "contributors".into(),
                        V::Array(vec![child("b"), child("a")]),
                    ),
                ]
                .into(),
            )
        })
        .collect();
    let nested: Path = "contributors.type".parse().unwrap();
    for field_backend in [crate::FieldBackend::Flat, crate::FieldBackend::BTree] {
        let col = Collection::build_with_options(
            &rows,
            Settings {
                fields: vec![path("v"), nested.clone()],
                auto_fts: false,
            },
            crate::BuildOptions {
                field_backend,
                segment_records: Some(64),
                ..Default::default()
            },
        )
        .unwrap();
        for i in 0..rows.len() {
            assert_eq!(
                col.indexed_field_value(i as u64, &path("v")).unwrap(),
                Some(Scalar(values[i % values.len()].clone()))
            );
            assert_eq!(
                col.indexed_field_value(i as u64, &nested).unwrap(),
                Some(Multiple(vec![V::String("a".into()), V::String("b".into())]))
            );
        }
    }
}

#[test]
fn collection_query_builder_collect_for_each_count_and_diagnostics() {
    let rows = worked_records();
    let col = scan(&rows);
    let text = "year >= 1800 SORT BY year ASC";
    let page = col
        .parse_query(text)
        .unwrap()
        .offset(1)
        .limit(2)
        .collect()
        .unwrap();
    assert_eq!(
        page.summary,
        QuerySummary {
            total: 3,
            emitted: 2
        }
    );
    assert_eq!(
        page.hits.iter().map(|h| h.ordinal).collect::<Vec<_>>(),
        [1, 2]
    );
    assert!(std::ptr::eq(page.hits[0].record, &rows[1]));
    let q = Query::parse(text).unwrap();
    let mut ids = Vec::new();
    col.query(&q).for_each(|h| ids.push(h.ordinal)).unwrap();
    assert_eq!(ids, [0, 1, 2]);
    assert_eq!(col.query(&q).offset(9).count().unwrap(), 3);
    assert_eq!(
        col.query(&q).evidence(Default::default()).count().unwrap(),
        3
    );
    let built = Query::default()
        .with_fts("faust", CaseSensitivity::Insensitive)
        .with_sort(Sort {
            path: Path::field("year").into(),
            direction: SortDirection::Descending,
            collation: None,
        })
        .offset(0)
        .limit(1)
        .limit_opt(None)
        .now_utc_ns(123);
    assert_eq!(built.offset, 0);
    assert_eq!(built.limit, None);
    assert_eq!(built.now_utc_ns, Some(123));
    assert_eq!(col.query(&built).count().unwrap(), 1);
    let evidence = col
        .query(&q)
        .evidence(Default::default())
        .collect()
        .unwrap();
    assert!(evidence.hits.iter().all(|h| h.evidence.is_some()));
    let diag = col.query(&q).diagnostics(|_| {}).unwrap();
    assert_eq!(diag.summary, evidence.summary);
    let source = crate::CancelSource::new();
    source.cancel();
    assert!(matches!(
        col.query(&q).cancel(&source.token()).for_each(|_| panic!()),
        Err(Error::Cancelled)
    ));
}
