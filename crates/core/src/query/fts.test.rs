use serde_json::{Value, json};

use crate::{CaseSensitivity, Collection, IndexTarget, Path, PathStep, Settings};

use super::{
    Comparison, Query, Sort, SortDirection,
    tests::{compare, fts, matching, path, run, scan, worked_records},
};

#[test]
fn skip_one_postings_restrict_candidates_before_literal_verification() {
    let records = [
        json!(["ab", "bc", "ac"]),
        json!(["ab", "bc", "axc"]),
        json!("abc"),
    ];
    let query = Query {
        now_utc_ns: None,
        terms: vec![fts("abc", CaseSensitivity::Sensitive)],
        ..Query::default()
    };
    let collection = Collection::build_segmented(&records, Settings::default(), 1).unwrap();
    let mut ordinals = Vec::new();
    let report = collection
        .query(&query)
        .diagnostics(|hit| {
            ordinals.push(hit.ordinal);
        })
        .unwrap();
    let candidates: Vec<_> = report
        .observations
        .iter()
        .map(|segment| segment.work.candidates_checked)
        .collect();
    assert_eq!(candidates, [0, 1, 1]);
    assert_eq!(report.work_by_term[0].candidates_rejected, 1);
    assert_eq!(ordinals, [2]);
}

#[test]
fn exact_scalar_excludes_records_containing_only_its_byte_pairs() {
    // 中 is E4 B8 AD. The first row contains E4 B8, B8 AD and E4 .. AD
    // in separate values, so all its byte-pair postings match.
    let records = [
        json!(["一", "渭", "\u{402d}"]),
        json!("中文"),
        json!("unrelated"),
    ];
    let query = Query {
        now_utc_ns: None,
        terms: vec![fts("中", CaseSensitivity::Sensitive)],
        ..Query::default()
    };
    let indexed = Collection::build(&records, Settings::default()).unwrap();
    let mut ordinals = Vec::new();
    let trace = indexed
        .query(&query)
        .diagnostics(|hit| {
            ordinals.push(hit.ordinal);
        })
        .unwrap();
    assert_eq!(trace.work_by_term[0].candidates_checked, 0);
    assert_eq!(trace.work_by_term[0].candidates_rejected, 0);
    assert_eq!(ordinals, [1]);
}

#[test]
fn text_candidates_preserve_literal_span_and_case_rules() {
    use CaseSensitivity::{Insensitive, Sensitive};
    let records = [
        json!({"a":"ab", "b":"bc", "property_only":false}),
        json!({"a":"abc", "b":[1808, null]}),
        json!({"also_unconfigured": {"text": ["Straße", "ü", "a%bc"]}}),
        json!({"text":"STRASSE"}),
        json!(1808),
        json!(["ß", "aaa"]),
        json!(["a", "a"]),
        json!("a"),
    ];
    let corpus = Collection::build(&records, Settings::default()).unwrap();
    let sorted = Collection::build_segmented(&records, Settings::default(), 2).unwrap();
    let oracle = scan(&records);
    let index = corpus.indexes().next().unwrap();
    assert_eq!(index.target, IndexTarget::WholeRecord);
    assert!(index.literal_text);
    assert_eq!(corpus.indexes().len(), 1);

    for (needle, case, expected) in [
        ("abc", Sensitive, vec![1]),
        ("1808", Sensitive, vec![1, 4]),
        ("STRASSE", Sensitive, vec![3]),
        ("STRASSE", Insensitive, vec![2, 3]),
        ("ß", Insensitive, vec![2, 3, 5]),
        ("ß", Sensitive, vec![2, 5]),
        ("Ü", Insensitive, vec![2]),
        ("a%bc", Sensitive, vec![2]),
        ("property_only", Sensitive, vec![]),
        ("aa", Sensitive, vec![5]),
        ("aaaa", Sensitive, vec![]),
    ] {
        let terms = vec![fts(needle, case)];
        assert_eq!(matching(&corpus, terms.clone()), expected);
        assert_eq!(matching(&sorted, terms.clone()), expected);
        assert_eq!(matching(&oracle, terms), expected);
    }
}

#[test]
fn worked_conjunction_verifies_candidates_in_either_term_order() {
    let records = worked_records();
    let mut terms = vec![
        compare(path("year"), Comparison::Eq, json!(1808)),
        fts("abc", CaseSensitivity::Sensitive),
    ];
    for auto_fts in [true, false] {
        let settings = Settings {
            fields: vec![path("year")],
            auto_fts,
            ..Default::default()
        };
        let collection = Collection::build_segmented(&records, settings, 2).unwrap();
        assert_eq!(matching(&collection, terms.clone()), [1]);
        terms.reverse();
        assert_eq!(matching(&collection, terms.clone()), [1]);
        terms.reverse();
    }
}

#[test]
fn generated_records_agree_with_scans_across_coverage_and_page_shapes() {
    let records = generated_records();
    let oracle = scan(&records);
    let tags = Path(vec![PathStep::Key("tags".into()), PathStep::Each]);
    let term_sets = [
        vec![],
        vec![compare(path("score"), Comparison::Gt, json!(0.5))],
        vec![compare(path("tags"), Comparison::Eq, json!(["aa", null]))],
        vec![compare(tags.clone(), Comparison::Ne, json!("aa"))],
        vec![fts("Straße", CaseSensitivity::Insensitive)],
        vec![
            compare(tags.clone(), Comparison::Eq, json!("aa")),
            fts("ab", CaseSensitivity::Sensitive),
        ],
    ];
    for size in [1, 3, 8] {
        for auto_fts in [false, true] {
            for fields in [vec![], vec![path("score"), path("tags"), tags.clone()]] {
                let corpus = Collection::build_segmented(
                    &records,
                    Settings {
                        fields,
                        auto_fts,
                        ..Default::default()
                    },
                    size,
                )
                .unwrap();
                assert_parity(&corpus, &oracle, &term_sets);
            }
        }
    }
}

fn assert_parity(
    corpus: &Collection<'_, serde_json::Value>,
    oracle: &Collection<'_, serde_json::Value>,
    term_sets: &[Vec<crate::Term>],
) {
    for original in term_sets {
        let mut terms = original.clone();
        for _ in 0..2 {
            for sort in [
                None,
                Some(Sort {
                    collation: None,
                    path: path("score").into(),
                    direction: SortDirection::Descending,
                }),
                Some(Sort {
                    collation: None,
                    path: path("title").into(),
                    direction: SortDirection::Ascending,
                }),
            ] {
                for (offset, limit) in [(0, None), (2, Some(7)), (3, Some(0)), (80, Some(7))] {
                    let query = Query {
                        now_utc_ns: None,
                        terms: terms.clone(),
                        sort: sort.clone().into_iter().collect(),
                        offset,
                        limit,
                    };
                    assert_eq!(run(corpus, &query), run(oracle, &query), "{query:?}");
                }
            }
            terms.reverse();
        }
    }
}

fn generated_records() -> Vec<Value> {
    let mut state = 92643_u64;
    (0..53)
        .map(|index| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let title = ["Straße", "ABC", "ab", "bc", "Ü", "STRASSE"][(state >> 32) as usize % 6];
            let tags = match (state >> 17) % 5 {
                0 => json!(["aa", null]),
                1 => json!(["aa", "bb", "aa"]),
                2 => json!([]),
                3 => json!(null),
                _ => json!({"tag":"aa"}),
            };
            match index % 6 {
                0 => json!({"title":title, "tags":tags}),
                1 => json!({"title":title, "tags":tags, "score":null}),
                2 => json!({"title":title, "tags":tags, "score":state % 13 < 7}),
                3 => json!({"title":title, "tags":tags, "score":"8"}),
                _ => json!({"title":title, "tags":tags, "score":((state >> 22) % 45) as f64 / 8.0}),
            }
        })
        .collect()
}

#[test]
fn exact_scalar_and_case_sensitive_intersections_match_scans() {
    let rows = [
        json!({"v":"a","year":1}),
        json!("A"),
        json!("bar"),
        json!("BAR"),
        json!(""),
        json!(123),
        json!("ü"),
        json!("Ü"),
        json!("Frühling"),
        json!("Übung"),
        json!("Der Tag"),
        json!("der Tag"),
        json!("Die der"),
        json!("🎉"),
    ];
    let collection = Collection::build(
        &rows,
        Settings {
            fields: vec![path("year")],
            auto_fts: true,
            ..Default::default()
        },
    )
    .unwrap();
    let oracle = scan(&rows);
    for (terms, checked) in [
        (vec![fts("a", CaseSensitivity::Sensitive)], 0),
        (vec![fts("ü", CaseSensitivity::Sensitive)], 0),
        (vec![fts("🎉", CaseSensitivity::Sensitive)], 0),
        (
            vec![crate::Term::Not(Box::new(fts(
                "a",
                CaseSensitivity::Sensitive,
            )))],
            0,
        ),
        (
            vec![
                fts("a", CaseSensitivity::Sensitive),
                compare(path("year"), Comparison::Eq, json!(1)),
            ],
            0,
        ),
        (vec![fts("Der", CaseSensitivity::Sensitive)], 2),
    ] {
        let query = Query {
            now_utc_ns: None,
            terms,
            ..Query::default()
        };
        let trace = collection.query(&query).diagnostics(|_| {}).unwrap();
        assert_eq!(run(&collection, &query), run(&oracle, &query));
        assert_eq!(trace.work_by_term[0].records_scanned, 0);
        assert_eq!(trace.work_by_term[0].candidates_checked, checked);
    }
}

/// The normalized title exists only in its named index.
struct TitleRow {
    title: &'static str,
    body: &'static str,
}

impl crate::Record for TitleRow {
    fn read(&self, emit: &mut crate::Visitor<'_>) -> Result<(), crate::Error> {
        for event in [
            crate::Event::Object,
            crate::Event::Field("title", &self.title),
            crate::Event::Field("body", &self.body),
        ] {
            if emit(event)?.is_break() {
                break;
            }
        }
        Ok(())
    }

    fn read_fts(&self, name: &str, sink: &mut crate::FtsSink<'_>) -> Result<(), crate::Error> {
        match name {
            "titles" => {
                let _ = sink.emit(self.title)?;
            }
            "ascii_folded" => {
                let text = sink.buffer();
                for c in self.title.chars().filter(|c| *c != '-') {
                    text.push(if c == 'ü' { 'u' } else { c });
                }
                let _ = sink.emit_buffer()?;
            }
            _ => panic!("unexpected index {name}"),
        }
        Ok(())
    }
}

#[test]
fn named_indexes_isolate_borrowed_and_formatted_spans_across_segments() {
    use crate::diagnostics::AccessRoute;
    let rows = [
        TitleRow {
            title: "Mül-ler",
            body: "outside",
        },
        TitleRow {
            title: "Faust",
            body: "unrelated",
        },
    ];
    for auto in [false, true] {
        let settings = Settings::new()
            .auto_fts(auto)
            .fts_index("titles")
            .fts_index("ascii_folded");
        let collection = Collection::build_segmented(&rows, settings, 1).unwrap();
        for (expr, count) in [
            ("titles:'Faust'", 1),
            ("titles:'outside'", 0),
            ("'Muller'", 0),
            ("ascii_folded:'Muller'", 1),
            ("ascii_folded:'muller':i", 1),
            ("ascii_folded:/^muller$/i", 1),
            ("titles:'Muller'", 0),
        ] {
            let query = Query::parse(expr).unwrap();
            assert_eq!(collection.query(&query).count().unwrap(), count, "{expr}");
        }
        for (literal, exact) in [("ü", true), ("Mül", false)] {
            let query =
                Query::default().with_fts(literal, CaseSensitivity::Sensitive, Some("titles"));
            let route = collection.explain(&query).unwrap().terms[0].route;
            assert_eq!(matches!(route, AccessRoute::Exact { .. }), exact);
            assert_eq!(matches!(route, AccessRoute::Candidates { .. }), !exact);
        }
        let query = Query::parse("body ~ 'muller'").unwrap();
        let explanation = collection.explain(&query).unwrap();
        if let Some(index) = explanation.terms[0].route.index() {
            assert_eq!(
                collection.indexes().nth(index).unwrap().target,
                IndexTarget::WholeRecord
            );
        }
        let query = Query::parse("body = 'outside' && ascii_folded:'Muller'").unwrap();
        let found = collection
            .query(&query)
            .evidence(Default::default())
            .collect()
            .unwrap();
        assert_eq!(found.hits.len(), 1);
        let matches = &found.hits[0].evidence.as_ref().unwrap().matches;
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].term_index, 0);
    }
}

#[test]
fn planning_checks_literal_and_regex_index_names_even_on_empty_collections() {
    for rows in [
        &[][..],
        &[TitleRow {
            title: "Faust",
            body: "",
        }][..],
    ] {
        let collection = Collection::build(rows, Settings::new().fts_index("titles")).unwrap();
        for name in ["titles", "missing"] {
            for query in [
                Query::default().with_fts("Faust", CaseSensitivity::Sensitive, Some(name)),
                Query::default().with_fts_regex("Faust", Default::default(), Some(name)),
            ] {
                if name == "missing" {
                    let err = crate::Error::UnknownFtsIndex(name.to_owned());
                    assert_eq!(collection.explain(&query).unwrap_err(), err);
                    assert_eq!(collection.query(&query).count().unwrap_err(), err);
                } else {
                    assert!(collection.explain(&query).is_ok());
                    assert_eq!(collection.query(&query).count().unwrap(), rows.len() as u64);
                }
            }
        }
    }
}

#[test]
fn records_with_reader_supports_custom_fts_reader_and_parallel_finish() {
    let rows: Vec<(u32, String)> = (0..600).map(|i| (i, format!("Item-{i}"))).collect();
    let read_row = |row: &(u32, String), emit: &mut crate::Visitor<'_>| {
        if emit(crate::Event::Object)?.is_continue() {
            let _ = emit(crate::Event::Field("id", &row.0))?;
        }
        Ok(())
    };
    let read_fts = |row: &(u32, String), index: &str, sink: &mut crate::FtsSink<'_>| {
        match index {
            "norm_a" => {
                let buf = sink.buffer();
                buf.push_str("alpha_");
                buf.push_str(&row.1.to_ascii_lowercase());
                let _ = sink.emit_buffer()?;
            }
            "norm_b" => {
                let buf = sink.buffer();
                buf.push_str("beta_");
                buf.push_str(&row.0.to_string());
                let _ = sink.emit_buffer()?;
            }
            _ => {}
        }
        Ok(())
    };
    let records = crate::Records::with_reader(&rows, &read_row).with_fts_reader(&read_fts);
    for auto_fts in [false, true] {
        let settings = Settings::new()
            .auto_fts(auto_fts)
            .fts_index("norm_a")
            .fts_index("norm_b");
        let collection = Collection::build(records, settings).unwrap();
        let q_a = Query::parse(r#"norm_a:"alpha_item-512""#).unwrap();
        let q_b = Query::parse(r#"norm_b:"beta_599""#).unwrap();
        assert_eq!(collection.query(&q_a).count().unwrap(), 1);
        assert_eq!(collection.query(&q_b).count().unwrap(), 1);
    }
}
