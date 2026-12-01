use serde_json::{Value, json};

use crate::{
    CaseSensitivity, Collection, IndexTarget, Path, PathStep, Settings, storage::DictionaryBackend,
};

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
    for backend in [DictionaryBackend::Memory, DictionaryBackend::Sorted] {
        let collection =
            Collection::build_segmented(&records, Settings::default(), 1, backend).unwrap();
        let mut ordinals = Vec::new();
        let report = collection
            .execute_with_diagnostics(&query, |hit| {
                ordinals.push(hit.ordinal);
                Ok::<_, std::convert::Infallible>(())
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
        .execute_with_diagnostics(&query, |hit| {
            ordinals.push(hit.ordinal);
            Ok::<_, std::convert::Infallible>(())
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
    let sorted =
        Collection::build_segmented(&records, Settings::default(), 2, DictionaryBackend::Sorted)
            .unwrap();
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
            field_types: Default::default(),
            fields: vec![path("year")],
            auto_fts,
        };
        let collection =
            Collection::build_segmented(&records, settings, 2, DictionaryBackend::Memory).unwrap();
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
    for (size, backend) in [
        (1, DictionaryBackend::Memory),
        (3, DictionaryBackend::Sorted),
        (8, DictionaryBackend::Memory),
    ] {
        for auto_fts in [false, true] {
            for fields in [vec![], vec![path("score"), path("tags"), tags.clone()]] {
                let corpus = Collection::build_segmented(
                    &records,
                    Settings {
                        field_types: Default::default(),
                        fields,
                        auto_fts,
                    },
                    size,
                    backend,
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
            field_types: Default::default(),
            fields: vec![path("year")],
            auto_fts: true,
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
        let trace = collection
            .execute_with_diagnostics(&query, |_| Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(run(&collection, &query), run(&oracle, &query));
        assert_eq!(trace.work_by_term[0].records_scanned, 0);
        assert_eq!(trace.work_by_term[0].candidates_checked, checked);
    }
}
