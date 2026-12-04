use super::*;
use crate::{Path, PathStep, ingestion, segmentation};
use serde_json::json;
use std::{collections::BTreeMap, ops::Bound::Unbounded};

#[test]
fn serial_and_parallel_workers_seal_identical_postings_in_segment_order() {
    let rows: Vec<_> = (0..131)
        .map(|i| json!({"bucket":i%5,"tag":["Straße","ABC","Straße"]}))
        .collect();
    let ranges = segmentation::layout(rows.len(), 64).unwrap();
    let records = Records::from(&rows);
    let settings = Settings {
        fields: vec![
            Path(vec![PathStep::Key("bucket".into())]),
            Path(vec![PathStep::Key("tag".into()), PathStep::Each]),
        ],
        auto_fts: true,
        ..Default::default()
    };
    let build = |workers| {
        ingestion::dispatch(
            &ranges,
            workers,
            || SegmentBuilder::new(&settings),
            |builder, segment| builder.build(records.range(segment.ordinals()), false),
        )
        .unwrap()
        .0
    };
    let serial = build(1);
    let parallel = build(2);
    assert_eq!(serial.len(), parallel.len());
    for (a, b) in serial.iter().zip(&parallel) {
        assert_segments_equal(a, b);
    }
}

fn assert_segments_equal(a: &SegmentIndexes, b: &SegmentIndexes) {
    assert_eq!(a.count, b.count);
    assert_eq!(a.fields.len(), b.fields.len());
    for (left, right) in a.fields.iter().zip(&b.fields) {
        assert_eq!(field_entries(left), field_entries(right));
    }
    assert_eq!(
        bigram_entries(a.text.as_ref().unwrap()),
        bigram_entries(b.text.as_ref().unwrap())
    );
}

fn field_entries(field: &FieldSegment) -> Vec<(crate::model::ScalarKey, Vec<u32>)> {
    field
        .store
        .range((Unbounded, Unbounded))
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.key.into_owned(),
                entry.slots.iter().collect::<Vec<_>>(),
            )
        })
        .collect()
}

fn bigram_entries(text: &BigramIndex) -> BTreeMap<crate::storage::bigram::Gram, Vec<u32>> {
    let mut pairs = BTreeMap::new();
    text.visit(|key, column| {
        pairs.insert(key, column.slots().iter().collect::<Vec<_>>());
    });
    pairs
}

#[test]
fn overlapping_fields_and_text_read_each_value_once() {
    use crate::{Event, Record, Visitor};
    use std::cell::Cell;

    /// Refuse to replay a value to a second index in the same build.
    struct Once<'a>(Cell<bool>, Event<'a>, Option<Event<'a>>);
    impl Record for Once<'_> {
        fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
            assert!(!self.0.replace(true), "value read twice");
            if emit(self.1)?.is_continue()
                && let Some(child) = self.2
            {
                return emit(child).map(|_| ());
            }
            Ok(())
        }
    }
    let text = Once(Cell::new(false), Event::Text("Straße"), None);
    let object = Once(
        Cell::new(false),
        Event::Object,
        Some(Event::Field("name", &text)),
    );
    let array = Once(
        Cell::new(false),
        Event::Array,
        Some(Event::Element(&object)),
    );
    let root = Once(
        Cell::new(false),
        Event::Object,
        Some(Event::Field("people", &array)),
    );
    let settings = Settings {
        fields: ["people", "people[*].name", "people[0].name"]
            .into_iter()
            .map(|p| p.parse().unwrap())
            .collect(),
        auto_fts: true,
        ..Default::default()
    };
    let mut builder = SegmentBuilder::new(&settings);
    let mut batch = builder.start();
    builder.add(&mut batch, &root, false).unwrap();
    assert!(
        [root.0.get(), array.0.get(), object.0.get(), text.0.get()]
            .into_iter()
            .all(|visited| visited)
    );
    let batch = builder.finish(batch, false);
    assert!(
        batch.fields[1]
            .store
            .get(&crate::model::ScalarKey::String("Straße".into()))
            .unwrap()
            .is_some()
    );
}

#[test]
fn restarting_a_failed_segment_discards_all_partial_text_postings() {
    use crate::Literal;
    use crate::storage::bigram::query_keys;

    let settings = Settings {
        fields: vec![Path::default()],
        auto_fts: true,
        ..Default::default()
    };
    let mut builder = SegmentBuilder::new(&settings);
    // Fill a whole 64-row block and leave another word partially populated.
    let mut failed = vec![Literal::from("stale"); 65];
    failed.push(Literal::Number("1e999999999999999999999".into()));
    assert!(builder.build(Records::from(&failed), false).is_err());

    let rows = [Literal::from("new")];
    let sealed = builder.build(Records::from(&rows), false).unwrap();
    let index = sealed.text.unwrap();
    for key in query_keys("stale") {
        assert!(index.candidates(&[key], &[], None).is_empty());
    }
    assert_eq!(
        index
            .candidates(&query_keys("new"), &[], None)
            .iter()
            .collect::<Vec<_>>(),
        [0]
    );
}

#[test]
fn indexing_terminal_arrays_visits_every_element() {
    use crate::model::{ScalarKey, record::tests::CountedRecord};

    let values = vec![1; 100];
    let counted = CountedRecord::new(&values);
    let row = counted.as_field("places");
    let settings = Settings {
        fields: vec!["places".parse().unwrap()],
        auto_fts: false,
        ..Default::default()
    };
    let mut builder = SegmentBuilder::new(&settings);
    let mut batch = builder.start();
    builder.add(&mut batch, &row, false).unwrap();
    assert_eq!(counted.events(), values.len() + 1);
    let batch = builder.finish(batch, false);
    let posting = batch.fields[0]
        .store
        .get(&ScalarKey::NonEmptyArray)
        .unwrap()
        .unwrap();
    assert!(posting.iter().eq([0]));
}

#[test]
fn restarting_a_failed_flat_segment_discards_partial_field_postings() {
    use crate::{Literal, model::ScalarKey};

    let settings = Settings {
        fields: vec![Path::default()],
        auto_fts: false,
        ..Default::default()
    };
    let mut builder = SegmentBuilder::new(&settings);
    let failed = vec![
        Literal::from("stale"),
        Literal::Number("1e999999999999999999999".into()),
    ];
    assert!(builder.build(Records::from(&failed), false).is_err());

    let rows = [Literal::from("fresh")];
    let sealed = builder.build(Records::from(&rows), false).unwrap();
    let store = &sealed.fields[0].store;
    assert!(
        store
            .get(&ScalarKey::String("stale".into()))
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get(&ScalarKey::String("fresh".into()))
            .unwrap()
            .unwrap()
            .iter()
            .eq([0])
    );
}

#[test]
fn collection_segment_sizes_produce_identical_query_results() {
    use crate::{BuildOptions, CaseSensitivity, Collection, Query, Sort, SortDirection, Term};

    let rows: Vec<_> = (0..150)
        .map(|i| {
            json!({
                "bucket": i % 7,
                "rank": (i * 37) % 100,
                "title": format!("Almanach {:03} Straße {}", i, if i % 5 == 0 { "Leipzig" } else { "Berlin" }),
            })
        })
        .collect();
    let settings = Settings {
        fields: vec![
            "bucket".parse().unwrap(),
            "rank".parse().unwrap(),
            "title".parse().unwrap(),
        ],
        auto_fts: true,
        ..Default::default()
    };
    let mut sorted = Query::parse("bucket >= 2 && bucket <= 4").unwrap();
    sorted.sort = vec![Sort {
        collation: None,
        path: "rank".parse().unwrap(),
        direction: SortDirection::Descending,
    }];
    let mut fts = Query::default();
    fts.terms.push(Term::Fts {
        index: None,
        needle: "Straße Leipzig".into(),
        case: CaseSensitivity::Insensitive,
    });
    let queries = [Query::parse("bucket = 3").unwrap(), sorted, fts];
    let run = |segment_records| {
        let options = BuildOptions {
            segment_records: Some(segment_records),
            ..BuildOptions::default()
        };
        let collection =
            Collection::build_with_options(Records::from(&rows), settings.clone(), options)
                .unwrap();
        queries
            .iter()
            .map(|query| {
                let mut hits = Vec::new();
                let summary = collection
                    .query(query)
                    .for_each(|hit| {
                        hits.push(hit.ordinal);
                    })
                    .unwrap();
                (summary.total, hits)
            })
            .collect::<Vec<_>>()
    };
    let baseline = run(64);
    for segment_records in [64, 128] {
        assert_eq!(run(segment_records), baseline);
    }
}

#[test]
fn undeclared_id_and_relation_fields_do_not_auto_create_indexes() {
    use crate::{Collection, Query, Value, diagnostics::AccessRoute};
    let rows = vec![Value::Object(
        [
            ("id".into(), Value::Id("doc-1".into())),
            (
                "ref".into(),
                Value::Relation {
                    collection: "books".into(),
                    id: "b0".into(),
                },
            ),
        ]
        .into(),
    )];
    let unindexed = Collection::build(
        Records::from(&rows),
        Settings {
            fields: vec![],
            auto_fts: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(unindexed.indexes().len(), 0);
    assert_eq!(unindexed.relations().count(), 0);
    assert_eq!(unindexed.id_fields().count(), 0);

    // With auto_fts enabled, unindexed relations are still recorded in seen_relations without
    // creating any field posting index.
    let fts_only = Collection::build(
        Records::from(&rows),
        Settings {
            fields: vec![],
            auto_fts: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(fts_only.indexes().len(), 1);
    assert_eq!(
        fts_only
            .relations()
            .map(|(p, t)| (p.to_string(), t.to_vec()))
            .collect::<Vec<_>>(),
        vec![("ref".into(), vec!["books".into()])]
    );
    assert!(
        fts_only
            .known_fields()
            .iter()
            .any(|f| f.path == "ref".parse().unwrap() && !f.indexed)
    );

    let indexed = Collection::build(
        Records::from(&rows),
        Settings {
            fields: vec!["id".parse().unwrap(), "ref".parse().unwrap()],
            auto_fts: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(indexed.indexes().len(), 2);
    assert_eq!(indexed.relations().count(), 1);
    assert_eq!(indexed.id_fields().count(), 1);
    let query = Query::parse(r#"ref = "b0""#).unwrap();
    assert!(matches!(
        indexed.explain(&query).unwrap().terms[0].route,
        AccessRoute::Exact { .. }
    ));
    assert_eq!(
        indexed
            .query(&query)
            .try_for_each(|_| Ok::<_, ()>(()))
            .unwrap()
            .total,
        1
    );
}

#[cfg(feature = "file-ingestion")]
#[test]
fn rollback_discards_partial_custom_indexes_across_a_word_boundary() {
    /// Fail in the second extractor after the first one has already completed its slot.
    struct Indexed<'a>(&'a str, bool);

    impl crate::Record for Indexed<'_> {
        fn read(&self, emit: &mut crate::Visitor<'_>) -> Result<(), Error> {
            emit(crate::Event::Text(self.0)).map(|_| ())
        }

        fn read_fts(&self, index: &str, sink: &mut crate::FtsSink<'_>) -> Result<(), Error> {
            let _ = sink.emit(self.0)?;
            if self.1 && index == "second" {
                return Err(Error::Reader("failed extraction".into()));
            }
            Ok(())
        }
    }

    let settings = Settings::new()
        .auto_fts(false)
        .fts_index("first")
        .fts_index("second");
    let mut builder = SegmentBuilder::new(&settings);
    let mut segment = builder.start();
    let mut seen = Default::default();
    for _ in 0..63 {
        builder
            .add_file_record(
                &mut segment,
                &Indexed("base", false),
                &mut seen,
                &[],
                &mut Vec::new(),
            )
            .unwrap();
    }
    let checkpoint = builder.checkpoint(&segment);
    assert!(
        builder
            .add_file_record(
                &mut segment,
                &Indexed("stale", true),
                &mut seen,
                &[],
                &mut Vec::new()
            )
            .is_err()
    );
    builder.rollback(&mut segment, checkpoint);
    builder
        .add_file_record(
            &mut segment,
            &Indexed("new", false),
            &mut seen,
            &[],
            &mut Vec::new(),
        )
        .unwrap();
    let sealed = builder.finish(segment, false);
    assert_eq!(sealed.count, 64);
    assert_eq!(sealed.custom_text.len(), 2);
    for index in &sealed.custom_text {
        let slots = |needle| {
            index
                .candidates(&super::super::bigram::query_keys(needle), &[], None)
                .iter()
                .collect::<Vec<_>>()
        };
        assert!(slots("stale").is_empty());
        assert_eq!(slots("new"), [63]);
        assert_eq!(slots("base"), (0..63).collect::<Vec<_>>());
    }
}
