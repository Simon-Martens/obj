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
    for backend in [DictionaryBackend::Memory, DictionaryBackend::Sorted] {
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
            text.visit(|key, slots| {
                pairs.insert(key, slots.iter().collect::<Vec<_>>());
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
