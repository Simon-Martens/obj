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
        let empty = Collection::build_segmented(&[], settings.clone(), 2, backend).unwrap();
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
    let duplicate = Collection::build(&[], settings);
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
            literal: json!(1),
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
            literal: json!(1),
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
