use super::*;
use crate::{Records, Settings, storage::SegmentBuilder};
use serde_json::json;
use std::{collections::BTreeMap, ops::Bound::Unbounded};

#[test]
fn sliced_postings_and_decoded_costs_match_direct_build() {
    let settings = Settings {
        fields: ["key", "tags[*]", "shape"]
            .map(|s| s.parse().unwrap())
            .into(),
        auto_fts: true,
        ..Default::default()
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
    let mut reference = SegmentBuilder::new(&settings);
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
    let mut builder = SegmentBuilder::new(&settings);
    let source = builder.build(Records::from(&rows), false).unwrap();
    for workers in [1, 4] {
        let parts = ranges
            .iter()
            .cloned()
            .map(|range| IndexSlice {
                index: source.clone(),
                range,
            })
            .collect();
        let (actual, _) = repack(parts, expected.count, workers).unwrap();
        let mut costs = vec![0; selected.len()];
        for (field, reference) in actual.fields_slice().iter().zip(expected.fields_slice()) {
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
                    costs[(s % super::ELEMENT_BASE) as usize] += buf.len() + flat::ENTRY_BYTES;
                }
            }
        }
        assert_eq!(fts_entries(&actual), fts_entries(&expected));
        assert_eq!(field_costs(&actual), costs);
    }
}

#[test]
fn sliced_field_flags_reflect_surviving_dictionary_keys() {
    use crate::storage::field::{DOMAIN_DATE, DOMAIN_IP};
    use crate::{DateKey, IpKey, Value};
    let settings = Settings {
        fields: vec![crate::Path::default()],
        auto_fts: false,
        ..Default::default()
    };
    let records = vec![
        Value::Date(DateKey::parse("2000-02-29").unwrap()),
        Value::String("text".into()),
        Value::Array(vec![
            Value::Ip(IpKey::parse("::1").unwrap()),
            Value::String("element".into()),
        ]),
    ];
    let mut builder = SegmentBuilder::new(&settings);
    let source = builder.build(Records::from(&records), false).unwrap();
    for (slot, domain_flags, direct_strings, terminal_array) in [
        (0, DOMAIN_DATE, false, false),
        (1, 0, true, false),
        (2, DOMAIN_IP, false, true),
    ] {
        let part = IndexSlice {
            index: source.clone(),
            range: slot..slot + 1,
        };
        let (result, _) = repack(vec![part], 1, 1).unwrap();
        let field = &result.fields_slice()[0];
        assert_eq!(field.domain_flags, domain_flags);
        assert_eq!(field.direct_strings, direct_strings);
        assert_eq!(field.has_terminal_array, terminal_array);
    }
}

#[test]
fn repacking_remaps_polymorphic_targets() {
    let settings = Settings {
        fields: vec!["ref".parse().unwrap()],
        auto_fts: false,
        ..Default::default()
    };
    let rows = |order: [&str; 2]| {
        order.map(|name| {
            crate::Value::Object(
                [(
                    "ref".into(),
                    crate::Value::Relation {
                        collection: name.to_owned().into(),
                        id: "同".into(),
                    },
                )]
                .into(),
            )
        })
    };
    let a = rows(["agents", "places"]);
    let b = rows(["places", "agents"]);
    let mut builder = SegmentBuilder::new(&settings);
    let parts = [&a, &b].map(|rows| IndexSlice {
        index: builder
            .build(Records::from(rows.as_slice()), false)
            .unwrap(),
        range: 0..2,
    });
    let (result, _) = repack(parts.into(), 4, 2).unwrap();
    let indices = SegmentIndexes::assemble(settings.clone(), vec![result], None);
    let field = indices[0].field_index().unwrap();
    assert_eq!(
        field
            .relation_rows::<&str>("places", None, &crate::CancelToken::none())
            .unwrap()[0]
            .iter()
            .collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(
        field
            .relation_rows("agents", Some(&["同"]), &crate::CancelToken::none())
            .unwrap()[0]
            .iter()
            .collect::<Vec<_>>(),
        [0, 3]
    );
}

#[test]
fn repacking_clears_element_strings_and_terminal_array_flags_after_deletion() {
    use crate::Value;
    let settings = Settings {
        fields: vec!["ref".parse().unwrap()],
        auto_fts: false,
        ..Default::default()
    };
    let rows = [
        Value::Object(
            [(
                "ref".into(),
                Value::Array(vec![
                    Value::Relation {
                        collection: "places".into(),
                        id: "1".into(),
                    },
                    Value::String("dirty".into()),
                ]),
            )]
            .into(),
        ),
        Value::Object(
            [(
                "ref".into(),
                Value::Relation {
                    collection: "places".into(),
                    id: "2".into(),
                },
            )]
            .into(),
        ),
    ];
    let mut builder = SegmentBuilder::new(&settings);
    let seg = builder.build(Records::from(&rows), false).unwrap();
    assert!(seg.fields[0].element_strings);
    assert!(seg.fields[0].has_terminal_array);
    let (repacked, _) = repack(
        vec![IndexSlice {
            index: seg,
            range: 1..2,
        }],
        1,
        1,
    )
    .unwrap();
    assert!(!repacked.fields[0].element_strings);
    assert!(!repacked.fields[0].has_terminal_array);
    assert!(!repacked.fields[0].direct_strings);
}
