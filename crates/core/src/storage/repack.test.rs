use super::*;
use crate::{
    Records, Settings,
    storage::{DictionaryBackend, SegmentBuilder},
};
use serde_json::json;

#[test]
fn sliced_postings_and_decoded_costs_match_direct_build_for_every_backend() {
    let settings = Settings {
        field_types: Default::default(),
        fields: ["key", "tags[*]", "shape"]
            .map(|s| s.parse().unwrap())
            .into(),
        auto_fts: true,
    };
    let rows = (0..120).map(|i|json!({
        "key": match i%7 {0=>json!(null),1=>json!(true),2=>json!(i-37),3=>json!("é"),4=>json!([]),5=>json!({"n":1}),_=>json!(false)},
        "tags":["common","common",format!("group{}",i%9)],
        "shape": if i%2==0 {json!({})}else{json!([1,2])},
        "text": if i%17==0 {"Straße Ω燕"}else{"always"}
    })).collect::<Vec<_>>();
    let ranges = [13..97, 0..71, 5..30];
    let selected = ranges
        .iter()
        .cloned()
        .flatten()
        .map(|s| rows[s as usize].clone())
        .collect::<Vec<_>>();
    let mut reference =
        SegmentBuilder::new(&settings, DictionaryBackend::Memory, FtsBackend::BTree);
    let expected = reference.build(Records::from(&selected), false).unwrap();
    let fts_entries = |segment: &SegmentIndexes| {
        let text = segment.text_ref().unwrap();
        let mut pairs = BTreeMap::new();
        text.visit(|key, column| {
            pairs.insert(key, column.slots().iter().collect::<Vec<_>>());
        });
        let mut cps = BTreeMap::new();
        text.visit_codepoints(|key, column| {
            cps.insert(key, column.slots().iter().collect::<Vec<_>>());
        });
        (pairs, cps)
    };
    for (field_backend, dictionary) in [
        (FieldBackend::Flat, DictionaryBackend::Flat),
        (FieldBackend::BTree, DictionaryBackend::Memory),
    ] {
        for fts_backend in [FtsBackend::Packed, FtsBackend::BTree] {
            let mut builder = SegmentBuilder::new(&settings, dictionary, fts_backend);
            let source = builder.build(Records::from(&rows), false).unwrap();
            let options = BuildOptions {
                field_backend,
                fts_backend,
                ..Default::default()
            };
            for workers in [1, 4] {
                let parts = ranges
                    .iter()
                    .cloned()
                    .map(|range| IndexSlice {
                        index: source.clone(),
                        range,
                    })
                    .collect();
                let actual = repack(parts, expected.count, options, workers).unwrap();
                let mut costs = vec![0; selected.len()];
                for (field, reference) in actual.fields_slice().iter().zip(expected.fields_slice())
                {
                    let entries = |field: &FieldSegment| {
                        field
                            .store_ref()
                            .range((Unbounded, Unbounded))
                            .unwrap()
                            .map(|p| {
                                let p = p.unwrap();
                                (p.key.into_owned(), p.slots.iter().collect::<Vec<_>>())
                            })
                            .collect::<Vec<_>>()
                    };
                    let postings = entries(reference);
                    assert_eq!(entries(field), postings);
                    for (key, slots) in postings {
                        assert!(
                            field
                                .store_ref()
                                .get(&key)
                                .unwrap()
                                .unwrap()
                                .iter()
                                .eq(slots.iter().copied())
                        );
                        let mut buf = Vec::new();
                        flat::encode_key(&key, &mut buf);
                        for s in slots {
                            costs[(s % super::ELEMENT_BASE) as usize] +=
                                buf.len() + flat::ENTRY_BYTES;
                        }
                    }
                }
                assert_eq!(fts_entries(&actual), fts_entries(&expected));
                if field_backend == FieldBackend::Flat {
                    assert_eq!(field_costs(&actual, field_backend).unwrap(), costs);
                }
            }
        }
    }
}
