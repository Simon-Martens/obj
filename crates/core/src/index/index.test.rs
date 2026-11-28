use serde_json::{Number, json};

use crate::{
    Collection, Error, NumberError, Path, PathStep, Settings, model::ScalarKey, storage::Backend,
};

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
        auto_fts: false,
        fields: vec![tags(), Path::default()],
    };
    for backend in [Backend::Memory, Backend::Sorted] {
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

        let key = ScalarKey::String("ger".to_owned());
        let super::Dictionaries::Field(postings) = &collection.indexes[0].data else {
            panic!("expected a field dictionary");
        };
        for segment in postings {
            assert!(segment.get(&key).unwrap().unwrap().iter().eq([0]));
        }
    }
}

#[test]
fn build_rejects_duplicate_fields_and_out_of_range_numeric_keys() {
    let settings = Settings {
        auto_fts: false,
        fields: vec![tags(), tags()],
    };
    let duplicate = Collection::<crate::Literal>::build(&[], settings);
    assert!(matches!(duplicate, Err(Error::DuplicateField(path)) if path == tags()));

    let number = "1e9223372036854775808".parse::<Number>().unwrap();
    let records = [json!({"tag": [number]})];
    let settings = Settings {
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
        auto_fts: false,
        fields: vec![path.clone()],
    };
    let mut collection =
        Collection::build_segmented(&records, settings, 2, Backend::Memory).unwrap();
    let index = &mut collection.indexes[0];
    let super::Dictionaries::Field(stores) = &mut index.data else {
        panic!("expected a field dictionary");
    };
    stores.pop();
    index.info.covered_segments = 1;
    index.info.covered_slots = 2;

    let query = Query {
        terms: vec![Term::Compare {
            path: path.clone(),
            comparison: Comparison::Eq,
            literal: 1.into(),
        }],
        sort: Some(Sort {
            path,
            direction: SortDirection::Ascending,
        }),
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
fn a_covered_storage_read_error_is_propagated() {
    use std::{borrow::Cow, convert::Infallible, io};

    use crate::{
        Comparison, ExecuteError, Query, Term,
        storage::{Cursor, KeyBounds, Slots, Store},
    };

    /// Simulates a reader error after an index has been built and advertised.
    struct ReadFailure;

    impl Store<ScalarKey> for ReadFailure {
        fn insert(&mut self, _: ScalarKey, _: u32) -> io::Result<()> {
            unreachable!("test store simulates an error from a sealed reader")
        }

        fn get(&self, _: &ScalarKey) -> io::Result<Option<Cow<'_, Slots>>> {
            Err(io::Error::other("failed point read"))
        }

        fn range(&self, _: KeyBounds<'_, ScalarKey>) -> io::Result<Cursor<'_, ScalarKey>> {
            Err(io::Error::other("failed range read"))
        }
    }

    let records = [json!(1)];
    let root = Path::default();
    let settings = Settings {
        fields: vec![root.clone()],
        auto_fts: false,
    };
    let mut collection = Collection::build(&records, settings).unwrap();
    let super::Dictionaries::Field(stores) = &mut collection.indexes[0].data else {
        panic!("expected a field dictionary");
    };
    stores[0] = Box::new(ReadFailure);
    let query = Query {
        terms: vec![Term::Compare {
            path: root,
            comparison: Comparison::Eq,
            literal: 1.into(),
        }],
        ..Query::default()
    };
    let result = collection.execute(&query, |_| -> Result<(), Infallible> {
        panic!("the reader failed before delivery")
    });
    assert_eq!(
        result,
        Err(ExecuteError::Query(Error::Storage(
            "failed point read".into()
        )))
    );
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
        fields: vec![
            Path(vec![PathStep::Key("rank".into())]),
            tags(),
            bucket.clone(),
        ],
        auto_fts: true,
    };
    for backend in [Backend::Memory, Backend::Sorted] {
        let build = |cap| {
            let mut report = BuildDiagnostics::default();
            let built = Collection::construct(
                &records,
                settings.clone(),
                64,
                backend,
                BuildOptions {
                    max_workers: NonZeroUsize::new(cap),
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
            assert_same_postings(&serial.data, &parallel.data);
        }
        for collection in [&one, &many] {
            let mut hits = Vec::new();
            let query = crate::Query {
                sort: Some(crate::Sort {
                    path: bucket.clone(),
                    direction: crate::SortDirection::Ascending,
                }),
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

fn assert_same_postings(serial: &super::Dictionaries, parallel: &super::Dictionaries) {
    use super::Dictionaries::{Field, Text};
    use std::{collections::BTreeMap, ops::Bound::Unbounded};
    match (serial, parallel) {
        (Field(a), Field(b)) => {
            let entries = |store: &dyn crate::storage::Store<ScalarKey>| {
                store
                    .range((Unbounded, Unbounded))
                    .unwrap()
                    .map(|entry| {
                        let entry = entry.unwrap();
                        (
                            entry.key.into_owned(),
                            entry.slots.iter().collect::<Vec<_>>(),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(a.len(), b.len());
            for (left, right) in a.iter().zip(b) {
                assert_eq!(entries(&**left), entries(&**right));
            }
        }
        (Text(a), Text(b)) => {
            let entries = |index: &super::BigramIndex| {
                let mut entries = BTreeMap::new();
                index.visit(|key, slots| {
                    entries.insert(key, slots.iter().collect::<Vec<_>>());
                });
                entries
            };
            assert_eq!(a.len(), b.len());
            for (left, right) in a.iter().zip(b) {
                assert_eq!(entries(left), entries(right));
            }
        }
        _ => panic!("mismatched index kind"),
    }
}

#[test]
fn parallel_build_reports_the_first_invalid_input_number() {
    let too_large = "1e9223372036854775808".parse::<Number>().unwrap();
    let too_long = "9".repeat(4097).parse::<Number>().unwrap();
    let records = [json!(0), json!(too_large), json!(too_long), json!(0)];
    let settings = Settings {
        fields: vec![Path::default()],
        auto_fts: true,
    };
    for backend in [Backend::Memory, Backend::Sorted] {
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
                fields: vec![],
                auto_fts,
            },
            BuildOptions { max_workers },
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
