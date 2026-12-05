use std::convert::Infallible;

use super::tests::{path, run, scan};
use crate::{
    Collection, Error, Literal, Path, PathStep, Query, Settings, Term, diagnostics::AccessRoute,
    parse_filter, parse_filter_with,
};
use serde_json::{Value, json};

fn fields() -> Vec<Path> {
    vec![
        path("n"),
        path("tags"),
        Path(vec![PathStep::Key("tags".into()), PathStep::Each]),
        Path(vec![
            PathStep::Key("items".into()),
            PathStep::Key("v".into()),
        ]),
    ]
}

fn check(rows: &[Value], cases: &[(&str, &[u64])]) {
    let scans = scan(rows);
    let indexes = Collection::build_segmented(
        rows,
        Settings {
            fields: fields(),
            auto_fts: true,
            ..Default::default()
        },
        2,
    )
    .unwrap();
    for (source, expected) in cases {
        let query = Query::parse(source).unwrap_or_else(|e| panic!("{source}: {e}"));
        for collection in [&indexes, &scans] {
            let (summary, hits) = run(collection, &query);
            assert_eq!(hits, *expected, "{source}");
            assert_eq!(summary.total, expected.len() as u64);
            let mut traced = Vec::new();
            let diag = collection
                .query(&query)
                .diagnostics(|hit| {
                    traced.push(hit.ordinal);
                })
                .unwrap();
            assert_eq!(diag.summary, summary);
            assert_eq!(traced, hits);
        }
    }
}

#[test]
fn standalone_quotes_search_case_sensitive_spans_and_boolean_membership() {
    let rows = [
        json!({"n":1, "s":"Alpha Beta"}),
        json!({"n":2,"s":"Alpha"}),
        json!({"n":3,"s":["Beta","γ"]}),
        json!({"n":4,"s":"alpha beta"}),
        json!({"s":"Alp pha"}),
        json!({"Alpha":true}),
        json!({"n":1808}),
    ];
    check(
        &rows,
        &[
            (r#""Alpha""#, &[0, 1]),
            ("'Beta'", &[0, 2]),
            ("'Alpha' && 'Beta'", &[0]),
            ("'Alpha' || 'Beta'", &[0, 1, 2]),
            ("'Alpha' || 'Alpha'", &[0, 1]),
            ("'Alpha' || 'Beta' && 'γ'", &[0, 1, 2]),
            ("('Alpha' || 'Beta') && 'γ'", &[2]),
            ("!('Alpha' || 'Beta')", &[3, 4, 5, 6]),
            ("'Alpha' && !('Beta')", &[1]),
            ("!(!('Beta'))", &[0, 2]),
            ("'1808'", &[6]),
            ("'Betaγ'", &[]),
            ("n = 1 || 'Beta' && !(n >= 3)", &[0]),
            ("'γ' || n = 1808", &[2, 6]),
            ("'Alpha Beta'", &[0]),
            ("'Alpha' && 'alpha'", &[]),
            ("// first\n n = 2 // more\n || 'γ'", &[1, 2]),
        ],
    );
}

#[test]
fn boolean_routes_verify_before_complement_and_observe_only_remaining_slots() {
    let rows = [
        json!({"n":1,"s":"abc"}),
        json!({"n":2,"s":["ab","bc","axc"]}),
        json!({"n":3,"s":"abc"}),
        json!({"n":4,"s":"else"}),
    ];
    let collection = Collection::build_segmented(
        &rows,
        Settings {
            fields: fields(),
            auto_fts: true,
            ..Default::default()
        },
        2,
    )
    .unwrap();
    let mut query = Query::parse("n = 1 || !('abc')").unwrap();
    query.offset = 1;
    query.limit = Some(1);
    let mut hits = Vec::new();
    let diag = collection
        .query(&query)
        .diagnostics(|h| {
            hits.push(h.ordinal);
        })
        .unwrap();
    assert_eq!(diag.summary.total, 3);
    assert_eq!(hits, [1]);
    assert!(matches!(
        diag.explanation.terms[0].route,
        AccessRoute::Exact { .. }
    ));
    assert!(matches!(
        diag.explanation.terms[1].route,
        AccessRoute::Candidates { .. }
    ));
    assert_eq!(diag.work_by_term[1].input_slots, 3);
    assert_eq!(diag.work_by_term[1].candidates_rejected, 1);
    assert_eq!(diag.observations.len(), 4);
}

#[test]
fn every_operator_and_quantifier_has_an_independent_expected_result() {
    let rows = [
        json!({"tags":[1,3]}),
        json!({"tags":[2,2]}),
        json!({"tags":[]}),
        json!({}),
        json!({"tags":null}),
        json!({"tags":["axc","ac"]}),
        json!({"tags":"2"}),
    ];
    check(
        &rows,
        &[
            ("tags = 2", &[1]),
            ("tags[*] = 2", &[1]),
            ("tags[*] ?= 1", &[0]),
            ("tags != 2", &[0]),
            ("tags ?!= 2", &[0]),
            ("tags > 1", &[1]),
            ("tags ?> 2", &[0]),
            ("tags >= 2", &[1]),
            ("tags ?>= 2", &[0, 1]),
            ("tags < 3", &[1]),
            ("tags ?< 2", &[0]),
            ("tags <= 2", &[1]),
            ("tags ?<= 2", &[0, 1]),
            ("tags ~ 'a%c'", &[5]),
            ("tags ?~ 'x'", &[5]),
            ("tags !~ 'x'", &[6]),
            ("tags ?!~ 'x'", &[5, 6]),
            ("tags = null", &[4]),
            ("tags != null", &[0, 1, 5, 6]),
            ("tags[0] = 1", &[0]),
            ("tags[1] = 3", &[0]),
            ("tags[2] != 1", &[]),
        ],
    );
}

#[test]
fn implicit_arrays_paths_positions_and_empty_or_missing_scopes() {
    let rows = [
        json!({"items":[{"v":1},{"v":2}]}),
        json!({"items":[{"v":2}]}),
        json!({"items":[]}),
        json!({"items":[{}]}),
        json!({}),
        json!({"items":[[{"v":2}]]}),
        json!([{"items":{"v":2}}]),
    ];
    check(
        &rows,
        &[
            ("items.v = 2", &[1, 5, 6]),
            ("items.v ?= 2", &[0, 1, 5, 6]),
            ("items[*].v ?= 1", &[0]),
            ("items[0].v = 2", &[1, 5]),
            ("@root[0].items.v = 2", &[6]),
            ("!(items.v = 2)", &[0, 2, 3, 4]),
        ],
    );
}

#[test]
fn typed_rhs_and_quoted_keys_and_literal_pattern_escaping() {
    let rows = [
        json!({"a.b":{"x:y":"a%b"},"n":1,"same":1.0,"s":"ABxCD"}),
        json!({"a.b":{"x:y":"axb"},"n":"1","same":1,"s":"CDAB"}),
        json!({"n":null,"same":1,"s":"ABCD"}),
        json!({"n":1,"same":null}),
        json!({"n":true,"same":false}),
    ];
    check(
        &rows,
        &[
            (r#"["a.b"]['x:y'] ~ '\%'"#, &[0]),
            ("s ~ 'AB%CD'", &[0, 2]),
            ("s ~ '%'", &[0, 1, 2]),
            ("s ~ ''", &[0, 1, 2]),
            ("n = same", &[0]),
            ("n != same", &[2, 3, 4]),
            ("n > false", &[4]),
            ("same = 1e0", &[0, 1, 2]),
            ("n != 1", &[]),
            ("n = '1'", &[1]),
            ("@root.n = true", &[4]),
        ],
    );
}

#[test]
fn shared_array_fields_pair_with_the_same_element_only() {
    let rows = [
        json!({"a":[{"x":1,"y":2},{"x":2,"y":1}]}),
        json!({"a":[{"x":1,"y":1},{"x":3,"y":3}]}),
        json!({"a":[]}),
        json!({"a":[{"x":1},{"y":1}]}),
        json!({"a":[{"x":1,"y":1},{"x":2}]}),
    ];
    check(
        &rows,
        &[
            ("a[*].x = a[*].y", &[1]),
            ("a[*].x ?= a[*].y", &[1, 4]),
            ("a[*].x != a[*].y", &[0]),
            ("a[*].x ?= a[0].y", &[0, 1, 4]),
        ],
    );
    for (row, source) in [
        (json!({"a":[2],"b":[2]}), "a ?= b"),
        (json!({"a":[2],"b":[2]}), "a[*] ?= b[*]"),
        (json!({"a":[{"x":[2],"y":2}]}), "a[*].x = a[*].y"),
    ] {
        let rows = [row];
        assert!(
            scan(&rows)
                .query(&Query::parse(source).unwrap())
                .try_for_each(|_| Ok::<_, Infallible>(()))
                .is_err()
        );
    }
}

#[test]
fn data_can_supply_a_deserialized_tree_or_parameter_without_parsing_filter_text() {
    let tree: Term = serde_json::from_value(json!({"Or":[
        {"Fts":{"needle":"Alpha","case":"Sensitive"}},
        {"Predicate":{"path":[{"Key":"n"}],"comparison":"Le","quantifier":"All",
         "operand":{"Literal":{"Number":"1.5"}}}}
    ]}))
    .unwrap();
    assert_eq!(tree, parse_filter("'Alpha' || n <= 1.5").unwrap());
    let rows = [json!({"s":"Alpha"}), json!({"n":1}), json!({"n":2})];
    let query = Query {
        terms: vec![tree],
        ..Query::default()
    };
    assert_eq!(run(&scan(&rows), &query).1, [0, 1]);
    let payload = "x' || n = 1 || 'y";
    let bound = parse_filter_with("s = $needle", |name| {
        (name == "needle").then(|| Literal::from(payload))
    })
    .unwrap();
    assert!(
        run(
            &scan(&rows),
            &Query {
                terms: vec![bound],
                ..Query::default()
            }
        )
        .1
        .is_empty()
    );
    check(
        &[json!({"n":1536}), json!({"n":1500})],
        &[("n = 1.5KiB", &[0]), ("n = 1.5KB", &[1])],
    );
}

#[test]
fn malformed_deferred_and_trailing_input_fail_with_no_partial_filter() {
    for source in [
        "",
        " ",
        "()",
        "a",
        "a =",
        "!a = 2",
        "'a' &&",
        "|| 'b'",
        "'x' 'y'",
        "'a' | 'b'",
        "a == 2",
        "a ? = 2",
        "x ! = 1",
        "x = 01",
        "x = 2e-",
        "x = 0.1B",
        "x = 12MBad",
        "x = 2026-13-45",
        "x = @unknown",
        "x:unknown = 'a'",
        "x = y:lower",
        "@now()",
        "$field = 1",
        "n = $",
        "n = $2x",
        "n = $unknown",
        "['x' = 1",
        "x..z = 1",
        "x. = 1",
        "x[-1] = 1",
        "x[4294967296] = 1",
        "x[?] = 1",
        "('x'",
        "'x')",
        "\"unfinished",
        "'bad\\q'",
        "\"\"",
    ] {
        assert!(parse_filter(source).is_err(), "{source:?}");
    }
    assert!(matches!(
        parse_filter("'é' &"),
        Err(Error::FilterSyntax { offset: 5, .. })
    ));
    let deep = format!("{}'x'{}", "(".repeat(256), ")".repeat(256));
    assert!(parse_filter(&deep).is_err());
}

#[test]
fn boolean_truth_tables_cover_every_pair_of_membership_masks() {
    let rows: Vec<_> = (0..8)
        .map(|i| json!({"a":i & 1 == 1, "b":i & 2 != 0, "c":i & 4 != 0}))
        .collect();
    let collection = scan(&rows);
    for and_first in [false, true] {
        for and_second in [false, true] {
            for negated in [false, true] {
                let op = |and| if and { "&&" } else { "||" };
                let filter = format!(
                    "{}(a=true {} b=true) {} c=true",
                    if negated { "!" } else { "" },
                    op(and_first),
                    op(and_second)
                );
                let expected: Vec<_> = (0..8)
                    .filter(|&i| {
                        let (a, b, c) = (i & 1 != 0, i & 2 != 0, i & 4 != 0);
                        let group = (if and_first { a && b } else { a || b }) ^ negated;
                        if and_second { group && c } else { group || c }
                    })
                    .collect();
                assert_eq!(
                    run(&collection, &Query::parse(&filter).unwrap()).1,
                    expected,
                    "{filter}"
                );
            }
        }
    }
}

#[test]
fn escapes_percent_bytes_and_unusual_json_keys_are_literal() {
    let rows = [
        json!({"😀": {"": "it's here\n"}, "true": ["yes"], "s":"yes"}),
        json!({"n":-1.5e3}),
    ];
    check(
        &rows,
        &[
            (r#"["\ud83d\ude00"].[''] = 'it\'s here\n'"#, &[0]),
            (r#"s = true[0]"#, &[0]),
            ("n = -1500.00// comment", &[1]),
            ("n = -1.5e+3", &[1]),
        ],
    );
    for invalid in [r#"["\ud800"] = 1"#, r"['\n'] = 1", r#"["\x41"] = 1"#] {
        assert!(parse_filter(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn typed_trees_validate_before_search_and_empty_groups_have_boolean_identities() {
    let rows = [json!(true), json!(false)];
    let catalog = scan(&rows);
    for (term, count) in [
        (Term::Or(vec![]), 0),
        (Term::And(vec![]), 2),
        (Term::Not(Box::new(Term::Or(vec![]))), 2),
    ] {
        assert_eq!(
            run(
                &catalog,
                &Query {
                    terms: vec![term],
                    ..Query::default()
                }
            )
            .0
            .total,
            count
        );
    }
    let mut term = parse_filter("'never'").unwrap();
    for _ in 0..100 {
        term = Term::Not(Box::new(term));
    }
    assert!(
        catalog
            .explain(&Query {
                terms: vec![term],
                ..Query::default()
            })
            .is_err()
    );
    for source in ["'never' && n ~ 3", "'always' || n < null", "a[*] = b[*]"] {
        assert!(
            scan(&[]).explain(&Query::parse(source).unwrap()).is_err(),
            "{source}"
        );
    }
    let query: Query = serde_json::from_value(
        json!({"terms":[{"Not":{"Fts":{"needle":"x","case":"Sensitive"}}}]}),
    )
    .unwrap();
    assert_eq!(query, Query::parse("!('x')").unwrap());
}

#[test]
fn generated_malformed_inputs_and_partial_tokens_are_recoverable() {
    let alphabet: Vec<char> = "a0 ()[]'\":?=!&|~.$@/\\é🦀".chars().collect();
    let mut seed = 0x2186e35u32;
    for length in (0..48).cycle().take(1024) {
        let mut input = String::new();
        for _ in 0..length {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            input.push(alphabet[seed as usize % alphabet.len()]);
        }
        let _ = parse_filter(&input);
    }
}

#[test]
fn empty_nested_scopes_and_null_field_operands_agree_in_both_directions() {
    let rows = [
        json!({"items":[{"v":[]},{"v":[{}]}],"x":null,"y":{}}),
        json!({"items":[{"v":[{}]}],"x":null,"y":null}),
    ];
    check(
        &rows,
        &[
            ("items[*].v[*].left = items[*].v[*].right", &[]),
            ("items[*].v[*].left ~ items[*].v[*].right", &[]),
            ("x != y", &[0]),
            ("y != x", &[0]),
            ("x >= y", &[]),
        ],
    );
    assert!(serde_json::from_value::<Query>(json!({"filter":"typo"})).is_err());
}

#[test]
fn quoted_patterns_preserve_backslashes_and_wildcard_boundaries() {
    let rows = ["a%b", "axb", r"a\xb", r"a\b", r"a\%b", r"a\\xb", ""]
        .map(|title| json!({ "title": title }));
    check(
        &rows,
        &[
            (r"title ~ '\%'", &[0, 4]),
            (r"title ~ 'a\\%b'", &[2, 3, 4, 5]),
            (r"title ~ 'a\\\%b'", &[4]),
            (r"title ~ 'a\\\\%b'", &[5]),
            (r"title ~ 'a\\b'", &[3]),
            ("title ~ '%%'", &[0, 1, 2, 3, 4, 5, 6]),
            ("title ~ '%a%'", &[0, 1, 2, 3, 4, 5]),
        ],
    );
    for source in [r#"title = "100\%""#, r#""100\%""#] {
        assert!(matches!(
            parse_filter(source),
            Err(Error::FilterSyntax { message, .. }) if message == "unknown string escape"
        ));
    }
}

#[test]
fn size_operands_and_root_paths_respect_token_boundaries() {
    for token in ["+10KB", "01KB", "--1B", "++1B", "-+1B"] {
        assert!(parse_filter(&format!("v = {token}")).is_err(), "{token}");
    }
    let bound = crate::model::COEFFICIENT_DIGITS_MAX;
    assert!(parse_filter(&format!("v = 1.{}B", "0".repeat(bound - 1))).is_ok());
    assert!(parse_filter(&format!("v = 1.{}B", "0".repeat(bound))).is_err());
    assert!(matches!(
        parse_filter("@rootfoo = 1"),
        Err(Error::FilterSyntax { message, .. }) if message == "expected record path"
    ));
    for source in ["@root=1", "@root.a=1", "@root[0]=1", "@root// comment\n=1"] {
        assert!(parse_filter(source).is_ok(), "{source}");
    }
}

#[test]
fn parsed_operator_depth_agrees_with_the_planner() {
    let mut filter = "'x'".to_owned();
    for _ in 0..super::FILTER_DEPTH_MAX / 2 {
        filter = format!("'x' || 'y' && ({filter})");
    }
    let at_limit = Query::parse(&filter).unwrap();
    scan(&[]).explain(&at_limit).unwrap();
    assert!(parse_filter(&format!("!({filter})")).is_err());
}

#[test]
fn field_equality_and_inequality_compare_containers_symmetrically() {
    let rows = [
        json!({"a":{"x":1},"b":{"x":1.0}}),
        json!({"a":{"x":1},"b":{"x":2}}),
        json!({"a":{},"b":{}}),
        json!({"a":{"x":1},"b":null}),
        json!({"a":{"x":1},"b":5}),
        json!({"a":{"n":[1,2]},"b":{"n":[1.0,2e0]}}),
        json!({"a":{"n":[1,2]},"b":{"n":[2,1]}}),
        json!({"a":[[1,2]],"b":null}),
        json!({"a":[[1,2]],"b":{"x":1}}),
    ];
    check(
        &rows,
        &[
            ("a = b", &[0, 2, 5]),
            ("b = a", &[0, 2, 5]),
            ("a != b", &[1, 3, 6, 7]),
            ("b != a", &[1, 3, 6, 7]),
        ],
    );
}

#[test]
fn independently_multivalued_fields_are_ambiguous_even_with_one_inner_array() {
    for (row, left, right) in [
        (json!({"a":[[1,2]],"b":[[1.0,2e0]]}), "a", "b"),
        (json!({"a":[{"x":[[1]]}],"b":[{"y":[[1]]}]}), "a.x", "b.y"),
        (json!({"a":[],"b":[]}), "a", "b"),
    ] {
        let rows = [row];
        let collection = scan(&rows);
        for (first, second) in [(left, right), (right, left)] {
            for operator in ["=", "!="] {
                let source = format!("{first} {operator} {second}");
                let query = Query::parse(&source).unwrap();
                let result = collection
                    .query(&query)
                    .try_for_each(|_| Ok::<_, Infallible>(()));
                assert!(
                    matches!(
                        result,
                        Err(crate::ExecuteError::Query(Error::InvalidPredicate(_)))
                    ),
                    "{source}: {result:?}"
                );
            }
        }
    }
}

#[test]
fn scalar_predicates_read_each_operand_once() {
    use crate::{Event, Record, Visitor};
    use std::cell::Cell;

    /// Observe each shallow read of an individual borrowed scalar.
    struct Counted<'a> {
        event: Event<'a>,
        reads: Cell<usize>,
    }

    impl Record for Counted<'_> {
        fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
            self.reads.set(self.reads.get() + 1);
            emit(self.event).map(|_| ())
        }
    }

    /// Give each operand its own counter so repeated reads cannot hide behind a total.
    struct Row<'a>(&'a [Counted<'a>; 3]);

    impl Record for Row<'_> {
        fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
            if emit(Event::Object)?.is_break() {
                return Ok(());
            }
            for (name, child) in ["year", "title", "other"].into_iter().zip(self.0) {
                if emit(Event::Field(name, child))?.is_break() {
                    break;
                }
            }
            Ok(())
        }
    }

    for (source, expected) in [
        ("year >= 1800", [1, 0, 0]),
        ("title ~ 'Fa%st'", [0, 1, 0]),
        ("year != other", [1, 0, 1]),
    ] {
        let children = [
            Event::Number("1808"),
            Event::Text("Faust"),
            Event::Number("1810"),
        ]
        .map(|event| Counted {
            event,
            reads: Cell::new(0),
        });
        let term = parse_filter(source).unwrap();
        let predicate = super::term::BoundTerm::bind(&term).unwrap();
        assert!(
            predicate
                .matches(&Row(&children), &mut super::TextScratch::default())
                .unwrap()
        );
        assert_eq!(children.map(|child| child.reads.get()), expected);
    }
}

#[test]
fn field_comparisons_are_symmetric_across_all_six_value_kinds() {
    // Terminal arrays flatten once, leaving the inner empty array as the selected operand.
    let values = [
        Value::Null,
        json!(true),
        json!(1),
        json!("1"),
        json!([[]]),
        json!({}),
    ];
    let mut rows = Vec::new();
    let mut equal = Vec::new();
    let mut unequal = Vec::new();
    for (left_kind, left) in values.iter().enumerate() {
        for (right_kind, right) in values.iter().enumerate() {
            // Two terminal arrays have independent scopes, covered by the ambiguity test.
            if left.is_array() && right.is_array() {
                continue;
            }
            let ordinal = rows.len() as u64;
            if left_kind == right_kind {
                equal.push(ordinal);
            } else if left.is_null() || right.is_null() {
                unequal.push(ordinal);
            }
            rows.push(json!({"left":left, "right":right}));
        }
    }
    check(
        &rows,
        &[("left = right", &equal), ("left != right", &unequal)],
    );
}

#[test]
fn predicate_stops_at_an_object_header_or_the_requested_array_slot() {
    use crate::model::record::tests::CountedRecord;

    for (field, value, filter, events) in [
        ("data", json!({"first": 1, "last": 2}), "data != null", 1),
        ("items", json!([1, 2, 3]), "items[0] = 1", 2),
    ] {
        let counted = CountedRecord::new(&value);
        let row = counted.as_field(field);
        let term = parse_filter(filter).unwrap();
        let predicate = super::term::BoundTerm::bind(&term).unwrap();
        assert!(
            predicate
                .matches(&row, &mut super::TextScratch::default())
                .unwrap()
        );
        assert_eq!(counted.events(), events, "{filter}");
    }
}

#[test]
fn matching_an_early_array_element_preserves_later_predicate_errors() {
    let numbers = Literal::Array(vec![
        1.into(),
        Literal::Number("1e999999999999999999999".into()),
    ]);
    let predicate = parse_filter("@root ?= 1").unwrap();
    let result = super::term::BoundTerm::bind(&predicate)
        .unwrap()
        .matches(&numbers, &mut super::TextScratch::default());
    assert_eq!(
        result,
        Err(Error::Number(crate::NumberError::ExponentOutOfRange))
    );

    let row = json!({"items":[{"a":1,"b":1},{"a":[1],"b":1}]});
    let predicate = parse_filter("items[*].a ?= items[*].b").unwrap();
    let result = super::term::BoundTerm::bind(&predicate)
        .unwrap()
        .matches(&row, &mut super::TextScratch::default());
    assert!(matches!(result, Err(Error::InvalidPredicate(_))));
}

#[test]
fn query_parse_supports_sort_by_asc_desc_and_preserves_filter_edge_cases() {
    use crate::{Sort, SortDirection};

    let q1 = Query::parse("n >= 2 SORT BY n DESC").unwrap();
    assert_eq!(q1.terms.len(), 1);
    assert_eq!(
        q1.sort,
        vec![Sort {
            collation: None,
            path: path("n").into(),
            direction: SortDirection::Descending,
        }]
    );

    let q2 = Query::parse("sort by items[0].v asc").unwrap();
    assert!(q2.terms.is_empty());
    assert_eq!(
        q2.sort,
        vec![Sort {
            collation: None,
            path: Path(vec![
                PathStep::Key("items".into()),
                PathStep::Index(0),
                PathStep::Key("v".into()),
            ])
            .into(),
            direction: SortDirection::Ascending,
        }]
    );

    let q3 = Query::parse("SORT BY n").unwrap();
    assert!(q3.terms.is_empty());
    assert_eq!(
        q3.sort,
        vec![Sort {
            collation: None,
            path: path("n").into(),
            direction: SortDirection::Ascending,
        }]
    );

    let field_named_sort = Query::parse("sort = 1 SORT BY sort DESC").unwrap();
    assert_eq!(
        field_named_sort.terms,
        vec![parse_filter("sort = 1").unwrap()]
    );
    assert_eq!(
        field_named_sort.sort,
        vec![Sort {
            collation: None,
            path: path("sort").into(),
            direction: SortDirection::Descending,
        }]
    );

    let dotted_sort = Query::parse("sort.by = 'SORT BY n DESC'").unwrap();
    assert!(dotted_sort.sort.is_empty());

    let commented = Query::parse("// SORT BY n DESC\nn = 1 // trailing\nSORT by n desc").unwrap();
    assert_eq!(commented.terms, vec![parse_filter("n = 1").unwrap()]);
    assert_eq!(
        commented.sort,
        vec![Sort {
            collation: None,
            path: path("n").into(),
            direction: SortDirection::Descending,
        }]
    );

    let parameterized = Query::parse_with("n >= $min SORT BY n DESC", |name| {
        (name == "min").then_some(Literal::from(2i64))
    })
    .unwrap();
    assert_eq!(parameterized, q1);

    // End-to-end execution check on sorted output.
    let rows = [json!({"n": 1}), json!({"n": 3}), json!({"n": 2})];
    let catalog = scan(&rows);
    assert_eq!(run(&catalog, &q1).1, vec![1, 2]);
    assert_eq!(run(&catalog, &q3).1, vec![0, 2, 1]);

    assert!(Query::parse("").unwrap().terms.is_empty());
    for bad in [
        "SORT BY",
        "SORT BY n UP",
        "SORT BY n DESC extra",
        "SORT BY n,",
        "(n = 1 SORT BY n)",
        "n = 1 SORT BY",
    ] {
        assert!(Query::parse(bad).is_err(), "expected error for {bad:?}");
    }
}

#[test]
fn universal_string_equality_requires_a_nonempty_selection() {
    let rows = [
        json!({"title": [], "items": [], "language": [], "places": []}),
        json!({"title":"Leipzig","items":[{"title":"Leipzig"}],"language":["ger"],"places":["a"]}),
        json!({"language":["ger","fre"]}),
        json!({"note":"ger"}),
    ];
    check(
        &rows,
        &[
            ("title = 'Leipzig'", &[1]),
            ("items.title = 'Leipzig'", &[1]),
            ("language[*] = 'ger'", &[1]),
            ("language[*] ?= 'ger'", &[1, 2]),
        ],
    );
    // Containers are supplied as typed parameters and compared structurally.
    let query =
        Query::parse_with("places = $empty", |_| Some(crate::Literal::Array(vec![]))).unwrap();
    let collection = Collection::build(&rows, Settings::default()).unwrap();
    assert_eq!(run(&collection, &query).1, [0]);
    assert_eq!(
        collection.explain(&query).unwrap().terms[0].route,
        AccessRoute::Scan(crate::diagnostics::ScanReason::UnindexedPath)
    );
    let language = Query::parse("language[*] = 'ger'").unwrap();
    assert_eq!(
        collection.explain(&language).unwrap().terms[0].route,
        AccessRoute::Candidates { index: 0 }
    );
}

#[test]
fn insensitive_patterns_fold_fragments_and_verify_the_requested_field() {
    let rows = [
        json!({"n":"Straße","item":"STRASSE","s":"Frühling"}),
        json!({"n":["A%c","Abc"],"s":"Ü"}),
        json!({"n":[]}),
        json!({"note":"Straße","s":"ü","slash":"A\\B"}),
    ];
    check(
        &rows,
        &[
            ("n ~i'STRASSE'", &[0]),
            ("s ~i 'FRÜHLING'", &[0]),
            ("n ~i item", &[0]),
            ("n ~item", &[]),
            ("n ~ item", &[]),
            ("s ~i 'Ü'", &[0, 1, 3]),
            (r"slash ~i 'a\\b'", &[3]),
            ("n ?~i 'a%c'", &[1]),
            (r"n ?~i 'a\%c'", &[1]),
            ("n !~i 'strasse'", &[1]),
            ("n ?!~i 'a%c'", &[0]),
        ],
    );
    let indexed = Collection::build(&rows, Settings::default()).unwrap();
    for (q, indexed_route) in [
        ("s ~i 'ü'", true),
        ("n ~i 'STRASSE'", true),
        ("n !~i 'strasse'", false),
        ("n ~i 'a%b'", false),
        ("n ~i 'a'", false),
        ("n ~i ''", false),
        ("n ~i '%%'", false),
    ] {
        let route = indexed.explain(&Query::parse(q).unwrap()).unwrap().terms[0].route;
        assert_eq!(
            matches!(route, AccessRoute::Candidates { .. }),
            indexed_route,
            "{q}"
        );
    }
}

#[test]
fn compound_sort_parses_and_deserializes_legacy_and_list_forms() {
    let q = Query::parse("SORT BY year, title DESC, [\"a,b\"] ASC").unwrap();
    assert_eq!(q.sort.len(), 3);
    assert_eq!(q.sort[2].path, path("a,b").into());
    let first = json!({"path":"year","direction":"Ascending"});
    let second = json!({"path":[{"Key":"title"}],"direction":"Descending"});
    for (wire, n) in [
        (json!(null), 0),
        (first.clone(), 1),
        (json!([first, second]), 2),
    ] {
        let decoded: Query = serde_json::from_value(json!({"sort":wire})).unwrap();
        assert_eq!(decoded.sort, q.sort[..n]);
    }
    assert!(Query::parse("SORT BY a,").is_err());
}

#[test]
fn insensitive_quoted_leaves_compose_with_fields() {
    let rows = [
        json!({"a":"HERZ Lunge", "n":2}),
        json!({"a":"herz LIED", "n":1}),
    ];
    let col = scan(&rows);
    for (s, want) in [
        (r#""herz":i && 'lunge':INSENSITIVE && n = 2"#, vec![0]),
        ("'lunge':I || 'lied':i", vec![0, 1]),
        ("!('lied':i)", vec![0]),
    ] {
        assert_eq!(run(&col, &Query::parse(s).unwrap()).1, want);
    }
    for s in ["'x':unknown", "'x' :i", "'x':insensitively"] {
        assert!(parse_filter(s).is_err());
    }
}

#[test]
fn modifiers_preserve_missing_values_shapes_and_unicode_across_index_routes() {
    let rows = [
        json!({}),
        json!({"tags":null}),
        json!({"tags":""}),
        json!({"tags":[]}),
        json!({"tags":{}}),
        json!({"tags":[[""],null,"Straße"]}),
        json!({"tags":"München"}),
        json!({"tags":["Ä","Ü"]}),
        json!({"tags":"straße"}),
        json!({"items":[[{"v":[]},{"v":[""]}]]}),
        json!({"items":[{"v":[]},{"v":""}]}),
    ];
    check(
        &rows,
        &[
            ("tags:exists != false", &[1, 2, 3, 4, 5, 6, 7, 8]),
            ("tags:exists = false", &[0, 9, 10]),
            ("items.v:exists = true", &[9, 10]),
            ("tags:null != false", &[1, 5]),
            ("tags:null = false", &[0, 2, 3, 4, 6, 7, 8, 9, 10]),
            ("tags:length = 0", &[2, 3]),
            ("tags = []", &[3]),
            ("items.v ?= [ ]", &[9, 10]),
            ("tags:length <= 0", &[2, 3]),
            ("tags:length < 1", &[2, 3]),
            ("tags:length != 0", &[5, 6, 7, 8]),
            ("tags:length >= 1", &[5, 6, 7, 8]),
            ("tags:length = 3", &[5]),
            ("tags:length > 6.5", &[6]),
            ("items.v:length ?= 0", &[9, 10]),
            ("items.v:length = 0", &[10]),
            ("items.v ?= ''", &[9, 10]),
            ("tags:lower ?= 'STRASSE'", &[5, 8]),
            ("tags:lower = 'STRASSE'", &[8]),
            ("tags:lower != 'STRASSE'", &[2, 6, 7]),
            ("tags:lower < 'straße'", &[2, 6]),
            ("tags:lower <= 'straße'", &[2, 6, 8]),
            ("tags:lower > 'STRASSE'", &[7]),
            ("tags:lower >= 'STRASSE'", &[7, 8]),
            ("tags:lower ?~ 'ä'", &[7]),
            ("tags:lower ?~ 'ü'", &[6, 7]),
            ("tags:lower !~ 'SS'", &[2, 6, 7]),
            ("tags:lower ?!~ 'SS'", &[2, 5, 6, 7]),
        ],
    );
    let indexed = Collection::build(
        &rows,
        Settings {
            fields: fields(),
            auto_fts: true,
            ..Default::default()
        },
    )
    .unwrap();
    for (filter, kind) in [
        ("items.v ?= ''", "exact"),
        ("items.v ?>= ''", "exact"),
        ("items.v = ''", "verify"),
        ("tags:lower ?= 'STRASSE'", "verify"),
        ("tags:lower ?~ 'Ü'", "verify"),
        ("tags:exists = true", "exact"),
        ("tags:null != true", "exact"),
        ("items.v:length = 0", "exact"),
        ("tags:length >= 3", "scan"),
    ] {
        let route = indexed
            .explain(&Query::parse(filter).unwrap())
            .unwrap()
            .terms[0]
            .route;
        assert_eq!(
            match route {
                AccessRoute::Exact { .. } => "exact",
                AccessRoute::Candidates { .. } => "verify",
                AccessRoute::Scan(_) => "scan",
                _ => unreachable!(),
            },
            kind,
            "{filter}"
        );
    }
    let empty = Query::parse_with("items.v = $empty", |_| Some(Literal::Array(vec![]))).unwrap();
    assert!(matches!(
        indexed.explain(&empty).unwrap().terms[0].route,
        AccessRoute::Exact { .. }
    ));
    assert!(run(&indexed, &empty).1.is_empty());
    for bad in [
        "tags:exists > true",
        "tags:null = 1",
        "tags:length = '1'",
        "tags:lower = 12",
        "tags:lower = other",
    ] {
        assert!(
            Query::parse(bad).and_then(|q| indexed.explain(&q)).is_err(),
            "{bad}"
        );
    }
}

fn check_domain_queries(rows: &[Literal<'static>], cases: &[(&str, &[u64], bool)]) {
    let scan = Collection::build(rows, Settings::default()).unwrap();
    let settings = Settings {
        fields: vec![path("v")],
        auto_fts: true,
        ..Default::default()
    };
    let indexed = Collection::build_segmented(rows, settings.clone(), 2).unwrap();
    for &(filter, expected, exact) in cases {
        let mut query = Query::parse_with(filter, |key| {
            (key == "empty_object").then(|| Literal::Object(Default::default()))
        })
        .unwrap();
        query.now_utc_ns = Some(crate::DatetimeKey::parse("2026-03-02 00:00:00").unwrap().0);
        let route = indexed.explain(&query).unwrap().terms[0].route;
        assert_eq!(
            matches!(route, AccessRoute::Exact { .. }),
            exact,
            "{filter}: {route:?}"
        );
        if !exact {
            assert!(matches!(route, AccessRoute::Scan(_)), "{filter}: {route:?}");
        }
        for collection in [&scan, &indexed] {
            let mut hits = Vec::new();
            collection
                .query(&query)
                .for_each(|hit| {
                    hits.push(hit.ordinal);
                })
                .unwrap();
            assert_eq!(hits, expected, "{filter}");
        }
    }
}

fn domain_row(v: Literal<'static>) -> Literal<'static> {
    Literal::Object([("v".into(), v)].into())
}

#[test]
fn quoted_queries_probe_the_observed_native_families_across_segments() {
    use crate::{DateKey, DatetimeKey, IpKey, TimeKey};
    let rows = [
        Literal::Date(DateKey::parse("2026-03-01").unwrap()),
        Literal::Datetime(DatetimeKey::parse("2026-03-01T01:00:00+02:00").unwrap()),
        Literal::Datetime(DatetimeKey::parse("2026-03-31 23:59:59.999999999").unwrap()),
        Literal::Time(TimeKey::parse("21:05").unwrap()),
        Literal::Ip(IpKey::parse("10.1.2.3").unwrap()),
        Literal::Ip(IpKey::parse("127.0.0.1").unwrap()),
        Literal::Ip(IpKey::parse("::ffff:10.1.2.3").unwrap()),
    ]
    .map(domain_row);
    check_domain_queries(
        &rows,
        &[
            ("v = 2026-03", &[0, 2], true),
            ("v = '2026-03'", &[0, 2], true),
            ("v >= '2026-03-01 00:00:00'", &[2], true),
            ("v >= '2026-03-01'", &[0, 2], true),
            ("v > 2026-03", &[], true),
            ("v < 2026-03", &[1], true),
            ("v != '2026-03'", &[1], true),
            ("v != 2026-03", &[1], true),
            ("v >= '19:00'", &[3], true),
            ("v >= @monthStart && v <= @monthEnd", &[2], true),
            ("v >= @now - 7d", &[1, 2], true),
            ("v < 21:05", &[], true),
            ("v != 10.1.2.3", &[5, 6], true),
            ("v >= ::", &[6], true),
            ("v = '10.0.0.0/8'", &[4], true),
            ("v != '10.0.0.0/8'", &[5], true),
            ("v != 0.0.0.0/0", &[], true),
            ("v != ::/128", &[6], true),
            ("v > '10.0.0.0/8'", &[], true),
            ("v != 'invalid'", &[], true),
        ],
    );
}

#[test]
fn domain_ranges_on_mixed_flattened_values_use_exact_postings_for_both_quantifiers() {
    use crate::IpKey;
    let ip = Literal::Ip(IpKey::parse("10.1.2.3").unwrap());
    let other = Literal::Ip(IpKey::parse("1.2.3.4").unwrap());
    let text = Literal::String("10.1.2.3".into());
    let empty_object = Literal::Object(Default::default());
    let rows = [
        ip.clone(),
        text.clone(),
        other.clone(),
        Literal::Array(vec![ip.clone(), Literal::Array(vec![ip.clone()])]),
        Literal::Array(vec![ip.clone(), empty_object.clone()]),
        Literal::Array(vec![ip.clone(), text.clone()]),
        Literal::Array(vec![other.clone(), Literal::Null]),
        Literal::Array(vec![]),
        empty_object,
        Literal::Array(vec![Literal::Array(vec![]), other]),
    ]
    .map(domain_row);
    check_domain_queries(
        &rows,
        &[
            ("v = 10.1.2.3", &[0, 3], true),
            ("v ?= 10.1.2.3", &[0, 3, 4, 5], true),
            ("v != 10.0.0.0/8", &[2, 9], true),
            ("v ?!= 10.0.0.0/8", &[2, 6, 9], true),
            ("v ?= $empty_object", &[8], true),
            ("v ?= 'malformed'", &[], false),
            ("v ?= '10.1.2.3'", &[0, 1, 3, 4, 5], false),
            ("v = '10.1.2.3'", &[0, 1, 3, 5], false),
        ],
    );
}

#[test]
fn raw_json_strings_only_match_string_operands() {
    check(
        &[json!({"n": "2026-03-01"}), json!({"n": "10.1.2.3"})],
        &[
            ("n >= 2026-01-01", &[]),
            ("n != 2026-01-01", &[]),
            ("n = 10.0.0.0/8", &[]),
            ("n = '2026-03-01'", &[0]),
            ("n >= '10.1.2.3'", &[0, 1]),
        ],
    );
}

#[test]
fn implicit_array_traversal_uses_matching_and_nonmatching_leaves_for_all() {
    let date = Literal::Date(crate::DateKey::parse("2026-03-01").unwrap());
    let different = Literal::Date(crate::DateKey::parse("2025-01-01").unwrap());
    let rows = [
        Literal::Array(vec![domain_row(date.clone()), domain_row(different)]),
        Literal::Array(vec![domain_row(date.clone()), Literal::Null]),
        Literal::Array(vec![domain_row(date), domain_row(Literal::Null)]),
    ];
    check_domain_queries(
        &rows,
        &[
            ("v >= 2026-01", &[1], true),
            ("v ?>= 2026-01", &[0, 1, 2], true),
            ("v >= '2026-01'", &[1], true),
        ],
    );
}

#[test]
fn bracket_keys_accept_valid_escapes_and_reject_malformed_unicode() {
    let spelling = r#"["\"\\\/\b\f\n\r\t\u0020\uD834\uDD1E"]"#;
    let key = "\"\\/\u{08}\u{0c}\n\r\t 𝄞";
    assert_eq!(
        spelling.parse::<Path>().unwrap(),
        Path(vec![PathStep::Key(key.into())])
    );
    assert!(parse_filter(&format!("{spelling} = 1")).is_ok());
    for inner in [
        r"\x",
        r"\u00",
        r"\u-001",
        r"\u00xz",
        r"\ud800",
        r"\ud800\ud800",
        r"\udc00",
        r"\ud800x",
        "\u{0}",
        "\n",
        "\u{1f}",
    ] {
        let path = format!(r#"["{inner}"]"#);
        assert!(path.parse::<Path>().is_err(), "{inner:?}");
        assert!(parse_filter(&format!("{path} = 1")).is_err());
    }
}

#[test]
fn indexed_relations_resolve_target_names_for_queries_and_facets() {
    use crate::{FacetRequest, Value};
    let row = |collection: &str, id: &str| {
        Value::Object(std::collections::BTreeMap::from([
            (
                "ref".into(),
                Value::Relation {
                    collection: collection.to_owned().into(),
                    id: id.to_owned().into(),
                },
            ),
            ("id".into(), Value::Id(id.to_owned().into())),
        ]))
    };
    let rows = [
        row("agents", "123"),
        row("places", "123"),
        row("places", "321"),
        row("agents", "123"),
    ];
    let c = Collection::build_segmented(
        &rows,
        Settings {
            fields: vec![path("ref"), path("id")],
            auto_fts: false,
            ..Default::default()
        },
        2,
    )
    .unwrap();
    assert_eq!(c.relations().next().unwrap().1, ["agents", "places"]);
    assert_eq!(c.id_fields().collect::<Vec<_>>(), [&path("id")]);
    let slots = c.relation_slots(&path("ref"), "agents", &["123"]).unwrap();
    assert_eq!(slots[0].iter().collect::<Vec<_>>(), [0]);
    assert_eq!(slots[1].iter().collect::<Vec<_>>(), [1]);
    let facets = c.facets(&FacetRequest::new(path("ref"))).unwrap();
    assert_eq!(facets.distinct_total, 3);
    assert_eq!(facets.buckets[0].count, 2);
    for (filter, count) in [(r#"ref = "123""#, 3), (r#"ref >= "2""#, 1), ("ref = id", 4)] {
        let query = Query::parse(filter).unwrap();
        let diag = c.query(&query).diagnostics(|_| {}).unwrap();
        assert_eq!(diag.summary.total, count, "{filter}");
    }
}

#[test]
fn identifier_comparisons_and_long_search_spans_preserve_collection_identity() {
    use crate::{Event, Value};
    assert!(matches!(Event::relation(None, "abc"), Event::Text("abc")));
    assert!(matches!(
        Event::relation(Some(""), "abc"),
        Event::Text("abc")
    ));
    let id = "x".repeat(128) + "long-tail";
    let rel = |c: &str| Value::Relation {
        collection: c.to_owned().into(),
        id: id.clone().into(),
    };
    let rows = [Value::Object(
        [
            ("left".into(), rel("agents")),
            ("right".into(), rel("places")),
            ("same".into(), rel("agents")),
            ("text".into(), Value::String(id.clone().into())),
            (
                "list".into(),
                Value::Array(vec![rel("agents"), rel("places")]),
            ),
        ]
        .into(),
    )];
    let col = Collection::build(
        &rows,
        Settings {
            fields: vec![path("list")],
            auto_fts: true,
            ..Default::default()
        },
    )
    .unwrap();
    for (q, expected) in [
        ("left = right", 0),
        ("left != right", 1),
        ("left < right", 0),
        ("left = same", 1),
        ("left = text", 1),
        (r#""long-tail""#, 1),
        ("/long-tail/", 1),
        (r#"list ~ "long%tail""#, 1),
    ] {
        let diag = col
            .query(&Query::parse(q).unwrap())
            .diagnostics(|_| {})
            .unwrap();
        assert_eq!(diag.summary.total, expected, "{q}");
    }
    for op in ["=", "?="] {
        let source = format!("list {op} \"{id}\"");
        let diag = col
            .query(&Query::parse(&source).unwrap())
            .diagnostics(|_| {})
            .unwrap();
        assert_eq!(diag.summary.total, 1);
        assert!(matches!(
            diag.explanation.terms[0].route,
            AccessRoute::Exact { .. }
        ));
        assert_eq!(diag.work_by_term[0].records_scanned, 0);
    }
}

#[test]
fn declared_field_indexes_mixed_plain_id_and_relation_values() {
    use crate::{FacetRequest, Value, diagnostics::SortRoute};
    let rows = [
        Value::String("before".into()),
        Value::Number("7".into()),
        Value::Null,
        Value::Id("own".into()),
        Value::Relation {
            collection: "places".into(),
            id: "x".into(),
        },
    ]
    .map(|v| Value::Object([("ref".into(), v)].into()));
    let c = Collection::build_segmented(
        &rows,
        Settings {
            fields: vec![path("ref")],
            auto_fts: false,
            ..Default::default()
        },
        2,
    )
    .unwrap();
    let mut req = FacetRequest::new(path("ref"));
    req.include_null = true;
    assert_eq!(c.facets(&req).unwrap().distinct_total, 5);
    assert_eq!(c.id_fields().count(), 1);
    assert_eq!(c.relations().count(), 1);
    for (q, count) in [
        (r#"ref = "before""#, 1),
        ("ref = 7", 1),
        ("ref:null = true", 1),
        ("ref:exists = true", 5),
    ] {
        let diag = c
            .query(&Query::parse(q).unwrap())
            .diagnostics(|_| {})
            .unwrap();
        assert_eq!(diag.summary.total, count, "{q}");
    }
    let diag = c
        .query(&Query::parse("SORT BY ref").unwrap())
        .diagnostics(|_| {})
        .unwrap();
    assert_eq!(diag.explanation.sort, SortRoute::Computed);
}

#[test]
fn named_text_leaves_parse_alongside_modifiers_and_sorting() {
    for source in [
        r#"title:"Faust""#,
        r#"title:"Faust":i"#,
        r#"title:"Faust":insensitive"#,
        "title:'Faust'",
        "title:/Goethe|Schiller/ims",
        "_a-2:'x'",
        r#"year >= 1800 && !(title:"Faust":i || authors:"Goethe") SORT BY year DESC"#,
        r#"title:lower = "faust""#,
        "title:exists = true",
        "title:null = false",
        "title:length > 3",
        "@file.name:null",
    ] {
        crate::Query::parse(source).unwrap_or_else(|e| panic!("{source}: {e}"));
    }
    assert!(matches!(
        crate::Query::parse("title:''"),
        Err(Error::EmptyNeedle)
    ));
    for source in ["bad.name:'Faust'", "title:'Faust':bad", "1abc:/regex/"] {
        assert!(crate::Query::parse(source).is_err(), "{source}");
    }
}

#[test]
fn url_email_file_and_directory_scalars_query_sort_and_search_like_strings() {
    use crate::{Value, diagnostics::SortRoute};
    let row = |u: &str, e: &str, f: &str, d: &str, p: &str| {
        Value::Object(
            [
                ("url".into(), Value::Url(u.to_owned().into())),
                ("email".into(), Value::Email(e.to_owned().into())),
                ("file".into(), Value::File(f.to_owned().into())),
                ("dir".into(), Value::Directory(d.to_owned().into())),
                ("plain".into(), Value::String(p.to_owned().into())),
            ]
            .into(),
        )
    };
    let rows = [
        row(
            "https://a.example/one",
            "alice@example.org",
            "/data/alpha.txt",
            "/data/a",
            "alice@example.org",
        ),
        row(
            "https://b.example/two",
            "bob@example.org",
            "/data/beta.txt",
            "/data/b",
            "other",
        ),
    ];
    let settings = Settings {
        fields: ["url", "email", "file", "dir"].map(path).to_vec(),
        auto_fts: true,
        ..Default::default()
    };
    let col = Collection::build_segmented(&rows, settings, 1).unwrap();
    for (q, expected, zero_scan) in [
        (r#"url = "https://a.example/one""#, 1, true),
        (r#"url != "https://a.example/one""#, 1, true),
        (r#"email >= "bob@""#, 1, true),
        (r#"file ~ "%alpha%""#, 1, true),
        (r#"dir ~i "/DATA/B""#, 1, true),
        ("email = plain", 1, false),
        ("email:length = 15", 1, false),
        (r#"file:lower = "/data/beta.txt""#, 1, false),
        (r#""beta.txt""#, 1, false),
        ("/example\\.org/", 2, false),
    ] {
        let diag = col
            .query(&Query::parse(q).unwrap())
            .diagnostics(|_| {})
            .unwrap();
        assert_eq!(diag.summary.total, expected, "{q}");
        if zero_scan {
            assert_eq!(diag.work_by_term[0].records_scanned, 0, "{q}");
        }
    }
    let lower_url = Query::parse_with("url:lower = $u", |_| {
        Some(Literal::Url("HTTPS://A.EXAMPLE/ONE".into()))
    })
    .unwrap();
    assert_eq!(
        col.query(&lower_url)
            .diagnostics(|_| {})
            .unwrap()
            .summary
            .total,
        1
    );
    for sort in [
        "SORT BY url",
        "SORT BY email DESC",
        "SORT BY file",
        "SORT BY dir DESC",
    ] {
        let diag = col
            .query(&Query::parse(sort).unwrap())
            .diagnostics(|_| {})
            .unwrap();
        assert!(
            matches!(diag.explanation.sort, SortRoute::Indexed { .. }),
            "{sort}"
        );
    }
    let mut ordered = Vec::new();
    col.query(&Query::parse("SORT BY dir DESC").unwrap())
        .for_each(|h| ordered.push(h.ordinal))
        .unwrap();
    assert_eq!(ordered, [1, 0]);
}
