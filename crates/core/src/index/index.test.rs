use serde_json::{Number, json};

use crate::{Collection, Error, NumberError, Path, PathStep, Settings, storage::DictionaryBackend};

fn tags() -> Path {
    Path(vec![PathStep::Key("tag".into()), PathStep::Each])
}

#[test]
fn segments_share_slots_and_cover_records_even_with_missing_fields() {
    let records = [
        json!({"tag":["ger","ger"]}),
        json!({}),
        json!({"tag":["ger"]}),
    ];
    let settings = Settings {
        field_types: Default::default(),
        auto_fts: false,
        fields: vec![tags(), Path::default()],
    };
    for backend in [DictionaryBackend::Memory, DictionaryBackend::Sorted] {
        let empty =
            Collection::<crate::Literal>::build_segmented(&[], settings.clone(), 2, backend)
                .unwrap();
        assert!(empty.segments.is_empty());
        assert!(empty.indexes().all(|index| index.covered_segments == 0));

        let collection =
            Collection::build_segmented(&records, settings.clone(), 2, backend).unwrap();
        assert_eq!(collection.segments[0].ordinals(), 0..2);
        assert_eq!(collection.segments[1].ordinals(), 2..3);
        assert_eq!(collection.segments[1].count(), 1);
        assert!(
            collection
                .indexes()
                .all(|index| index.covered_segments == 2)
        );
        assert!(collection.indexes().all(|index| index.covered_slots == 3));
        assert!(collection.indexes().all(|index| !index.scalar_order));

        let term = crate::Term::Predicate {
            path: tags().into(),
            comparison: crate::Comparison::Eq,
            quantifier: crate::Quantifier::Any,
            operand: crate::Operand::Literal("ger".into()),
        };
        let predicate = crate::query::term::BoundTerm::bind(&term).unwrap();
        let probe = collection.indexes[0].prepare(&predicate).unwrap();
        assert!(!probe.needs_verify());
        for segment in 0..2 {
            assert!(probe.lookup(segment, None).unwrap().unwrap().iter().eq([0]));
        }
    }
}

#[test]
fn build_rejects_duplicate_fields_and_out_of_range_numeric_keys() {
    let settings = Settings {
        field_types: Default::default(),
        auto_fts: false,
        fields: vec![tags(), tags()],
    };
    let duplicate = Collection::<crate::Literal>::build(&[], settings);
    assert!(matches!(duplicate, Err(Error::DuplicateField(path)) if path == tags()));

    let number = "1e9223372036854775808".parse::<Number>().unwrap();
    let records = [json!({"tag": [number]})];
    let settings = Settings {
        field_types: Default::default(),
        auto_fts: false,
        fields: vec![tags()],
    };
    assert!(matches!(
        Collection::build(&records, settings),
        Err(Error::Number(NumberError::ExponentOutOfRange))
    ));
}

#[test]
fn an_uncovered_segment_scans_and_prevents_index_order() {
    use std::convert::Infallible;

    use crate::{
        Comparison, Query, Sort, SortDirection, Term,
        diagnostics::{AccessRoute, ScanReason, SortRoute},
    };

    let records = [json!({"v":1}), json!({}), json!({"v":1})];
    let path = Path(vec![PathStep::Key("v".into())]);
    let settings = Settings {
        field_types: Default::default(),
        auto_fts: false,
        fields: vec![path.clone()],
    };
    let mut collection =
        Collection::build_segmented(&records, settings.clone(), 2, DictionaryBackend::Memory)
            .unwrap();
    let prefix =
        Collection::build_segmented(&records[..2], settings, 2, DictionaryBackend::Memory).unwrap();
    collection.indexes = prefix.indexes;

    let query = Query {
        terms: vec![Term::Predicate {
            path: path.clone().into(),
            comparison: Comparison::Eq,
            quantifier: crate::Quantifier::Any,
            operand: crate::Operand::Literal(1.into()),
        }],
        sort: vec![Sort {
            collation: None,
            path: path.into(),
            direction: SortDirection::Ascending,
        }],
        ..Query::default()
    };
    let mut hits = Vec::new();
    let report = collection
        .execute_with_diagnostics(&query, |hit| {
            hits.push(hit.ordinal);
            Ok::<_, Infallible>(())
        })
        .unwrap();
    assert_eq!(hits, [0, 2]);
    assert_eq!(report.explanation.sort, SortRoute::Computed);
    assert_eq!(report.explanation.terms[0].covered_segments, 1);
    assert_eq!(
        report.observations[0].route,
        AccessRoute::Exact { index: 0 }
    );
    assert_eq!(
        report.observations[1].route,
        AccessRoute::Scan(ScanReason::UncoveredSegment)
    );
    assert_eq!(report.work_by_term[0].records_scanned, 1);
}

#[test]
fn worker_caps_preserve_exact_dictionaries_and_coverage() {
    use crate::{BuildOptions, diagnostics::BuildDiagnostics};
    use std::num::NonZeroUsize;

    let records = (0..131)
        .map(|i| {
            let mut value = json!({"rank": i, "bucket": i % 5, "tag": ["Straße", "ABC", "Straße"]});
            if i == 72 {
                value["rank"] = json!([]);
            }
            value
        })
        .collect::<Vec<_>>();
    let bucket = Path(vec![PathStep::Key("bucket".into())]);
    let settings = Settings {
        field_types: Default::default(),
        fields: vec![
            Path(vec![PathStep::Key("rank".into())]),
            tags(),
            bucket.clone(),
        ],
        auto_fts: true,
    };
    for backend in [DictionaryBackend::Memory, DictionaryBackend::Sorted] {
        let build = |cap| {
            let mut report = BuildDiagnostics::default();
            let built = Collection::construct(
                &records,
                settings.clone(),
                64,
                backend,
                BuildOptions {
                    max_workers: NonZeroUsize::new(cap),
                    ..BuildOptions::default()
                },
                Some(&mut report),
            )
            .unwrap();
            (built, report.workers)
        };
        let (one, serial_workers) = build(1);
        let (many, parallel_workers) = build(2);
        assert_eq!(serial_workers, 1);
        assert_eq!(
            parallel_workers,
            std::thread::available_parallelism()
                .map_or(1, NonZeroUsize::get)
                .min(2)
        );
        for (serial, parallel) in one.indexes.iter().zip(&many.indexes) {
            assert_eq!(serial.inventory().unwrap(), parallel.inventory().unwrap());
            assert_eq!(parallel.info.covered_slots, 131);
            assert_eq!(parallel.info.covered_segments, 3);
            assert_eq!(
                parallel.info.scalar_order,
                parallel.info.target == crate::IndexTarget::Field(bucket.clone())
            );
        }
        for collection in [&one, &many] {
            let mut hits = Vec::new();
            let query = crate::Query {
                sort: vec![crate::Sort {
                    collation: None,
                    path: bucket.clone().into(),
                    direction: crate::SortDirection::Ascending,
                }],
                offset: 1,
                limit: Some(3),
                ..Default::default()
            };
            let result = collection
                .execute(&query, |hit| {
                    hits.push(hit.ordinal);
                    Ok::<_, std::convert::Infallible>(())
                })
                .unwrap();
            assert_eq!(result.total, 131);
            assert_eq!(hits, [5, 10, 15]);
        }
    }
}

#[test]
fn parallel_build_reports_the_first_invalid_input_number() {
    let too_large = "1e9223372036854775808".parse::<Number>().unwrap();
    let too_long = "9".repeat(4097).parse::<Number>().unwrap();
    let records = [json!(0), json!(too_large), json!(too_long), json!(0)];
    let settings = Settings {
        field_types: Default::default(),
        fields: vec![Path::default()],
        auto_fts: true,
    };
    for backend in [DictionaryBackend::Memory, DictionaryBackend::Sorted] {
        let result = Collection::build_segmented(&records, settings.clone(), 2, backend);
        assert!(matches!(
            result,
            Err(Error::Number(NumberError::ExponentOutOfRange))
        ));
    }
}

#[test]
fn diagnostics_count_workers_only_for_indexed_segments() {
    use crate::BuildOptions;
    let rows = vec![json!("abc"); 4100];
    let build = |rows: &[serde_json::Value], auto_fts, max_workers| {
        Collection::build_with_diagnostics_and_options(
            rows,
            Settings {
                field_types: Default::default(),
                fields: vec![],
                auto_fts,
            },
            BuildOptions {
                max_workers,
                ..BuildOptions::default()
            },
        )
        .unwrap()
        .1
        .workers
    };
    assert_eq!(build(&[], true, None), 0);
    assert_eq!(build(&rows, false, None), 0);
    assert_eq!(build(&rows[..1], true, None), 1);
    assert_eq!(build(&rows, true, Some(std::num::NonZeroUsize::MIN)), 1);
    assert_eq!(
        build(&rows, true, None),
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(2)
    );
}

#[test]
#[should_panic(expected = "slot outside its segment")]
fn invalid_local_slot_cannot_address_the_next_segment() {
    let segments = crate::segmentation::layout(3, 2).unwrap();
    segments[0].ordinal(2);
}

#[test]
fn whole_record_backends_choose_their_own_queries_and_verification() {
    use crate::{
        CaseSensitivity, Query, Term,
        diagnostics::AccessRoute,
        storage::{Backend, Slots, TestTextBackend},
    };

    let rows = [json!("xz"), json!("zebra")];
    let mut collection = Collection::build(&rows, Settings::default()).unwrap();
    let info = collection.indexes[0].info.clone();
    let mut x = Slots::default();
    x.insert(0);
    let backend = Backend::Stub(TestTextBackend {
        exact_needle: "x",
        exact_slots: x,
        candidate_needle: "ze",
        candidate_slots: Slots::all(2),
    });
    collection.indexes.push(super::Index::new(info, backend));
    let run = |collection: &Collection<'_, serde_json::Value>, needle: &str| {
        let query = Query {
            terms: vec![Term::Fts {
                needle: needle.into(),
                case: CaseSensitivity::Sensitive,
            }],
            ..Query::default()
        };
        let mut ordinals = Vec::new();
        let report = collection
            .execute_with_diagnostics(&query, |hit| {
                ordinals.push(hit.ordinal);
                Ok::<_, ()>(())
            })
            .unwrap();
        (ordinals, report)
    };
    // Put the selective stub first. It declines "z", so the text index proves it.
    collection.indexes.reverse();
    let (hits, report) = run(&collection, "z");
    assert_eq!(hits, [0, 1]);
    assert_eq!(
        report.explanation.terms[0].route,
        AccessRoute::Exact { index: 1 }
    );
    assert_eq!(report.work_by_term[0].candidates_checked, 0);
    let (hits, report) = run(&collection, "ze");
    assert_eq!(hits, [1]);
    assert_eq!(
        report.explanation.terms[0].route,
        AccessRoute::Candidates { index: 0 }
    );
    assert_eq!(report.work_by_term[0].candidates_rejected, 1);
    assert_eq!(report.work_by_term[0].candidates_checked, 2);
}
