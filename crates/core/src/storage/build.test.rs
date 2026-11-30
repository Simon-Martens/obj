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
    };
    for backend in [
        DictionaryBackend::Memory,
        DictionaryBackend::Flat,
        DictionaryBackend::Sorted,
    ] {
        let build = |workers| {
            ingestion::dispatch(
                &ranges,
                workers,
                || SegmentBuilder::new(&settings, backend),
                |builder, segment| builder.build(records.range(segment.ordinals()), false),
            )
            .unwrap()
            .0
        };
        let entries = |field: &FieldSegment| {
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
                .collect::<Vec<_>>()
        };
        let grams = |text: &BigramIndex| {
            let mut pairs = BTreeMap::new();
            text.visit(|key, column| {
                pairs.insert(key, column.slots().iter().collect::<Vec<_>>());
            });
            pairs
        };
        let serial = build(1);
        let parallel = build(2);
        assert_eq!(serial.len(), parallel.len());
        for (a, b) in serial.iter().zip(&parallel) {
            assert_eq!(a.count, b.count);
            assert_eq!(a.fields.len(), b.fields.len());
            for (left, right) in a.fields.iter().zip(&b.fields) {
                assert_eq!(entries(left), entries(right));
            }
            assert_eq!(
                grams(a.text.as_ref().unwrap()),
                grams(b.text.as_ref().unwrap())
            );
        }
    }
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
    };
    let mut builder = SegmentBuilder::new(&settings, DictionaryBackend::Memory);
    let mut batch = builder.start();
    builder.add(&mut batch, &root, false).unwrap();
    assert!(
        [root.0.get(), array.0.get(), object.0.get(), text.0.get()]
            .into_iter()
            .all(|visited| visited)
    );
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
    };
    let mut builder = SegmentBuilder::new(&settings, DictionaryBackend::Memory);
    // Fill a whole 64-row block and leave another word partially populated.
    let mut failed = vec![Literal::from("stale"); 65];
    failed.push(Literal::Number("1e999999999999999999999".into()));
    assert!(builder.build(Records::from(&failed), false).is_err());

    let rows = [Literal::from("new")];
    let sealed = builder.build(Records::from(&rows), false).unwrap();
    let index = sealed.text.unwrap();
    for key in query_keys("stale") {
        assert!(index.candidates(&[key], None).is_empty());
    }
    assert_eq!(
        index
            .candidates(&query_keys("new"), None)
            .iter()
            .collect::<Vec<_>>(),
        [0]
    );
}

#[test]
fn indexing_array_shape_stops_at_the_first_element() {
    use crate::model::{ScalarKey, record::tests::CountedRecord};

    let values = vec![1; 100];
    let counted = CountedRecord::new(&values);
    let row = counted.as_field("places");
    let settings = Settings {
        fields: vec!["places".parse().unwrap()],
        auto_fts: false,
    };
    let mut builder = SegmentBuilder::new(&settings, DictionaryBackend::Memory);
    let mut batch = builder.start();
    builder.add(&mut batch, &row, false).unwrap();
    assert_eq!(counted.events(), 2);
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
    };
    let mut builder = SegmentBuilder::new(&settings, DictionaryBackend::Flat);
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
