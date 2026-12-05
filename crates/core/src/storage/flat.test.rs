use std::ops::Bound::{Excluded, Included, Unbounded};

use serde_json::json;

use super::*;
use crate::{
    BuildOptions, Collection, Comparison, Path, PathStep, Query, Settings, Sort, SortDirection,
    Term,
};

fn num(token: &str) -> ScalarKey {
    ScalarKey::Number(NumberKey::parse(token).unwrap())
}

fn encoded(key: &ScalarKey) -> Vec<u8> {
    let mut bytes = Vec::new();
    encode_key(key, &mut bytes);
    bytes
}

fn all_sample_keys() -> Vec<ScalarKey> {
    vec![
        ScalarKey::Null,
        ScalarKey::Bool(false),
        ScalarKey::Bool(true),
        num("-1e1000000"),
        num("-100"),
        num("-10"),
        num("-2"),
        num("-1.5"),
        num("-1"),
        num("-0.001"),
        num("-0.0"),
        num("0"),
        num("0.0001"),
        num("0.5"),
        num("1"),
        num("1.0"),
        num("1.25"),
        num("1e2"),
        num("100"),
        num("100.0000001"),
        num("9.99e999999"),
        ScalarKey::String(String::new()),
        ScalarKey::String("\0".into()),
        ScalarKey::String("A".into()),
        ScalarKey::String("a".into()),
        ScalarKey::String("aa".into()),
        ScalarKey::String("b".into()),
        ScalarKey::String("Straße".into()),
        ScalarKey::String("😀".into()),
        ScalarKey::EmptyArray,
        ScalarKey::NonEmptyArray,
        ScalarKey::EmptyObject,
        ScalarKey::NonEmptyObject,
        ScalarKey::Date(crate::DateKey(-100)),
        ScalarKey::Date(crate::DateKey(0)),
        ScalarKey::Time(crate::TimeKey(4444)),
        ScalarKey::Datetime(crate::DatetimeKey(-1)),
        ScalarKey::Datetime(crate::DatetimeKey(1)),
        ScalarKey::Ip(crate::IpKey::V4(u32::MAX)),
        ScalarKey::Ip(crate::IpKey::V6(0)),
        ScalarKey::Ip(crate::IpKey::V6(u128::MAX)),
        ScalarKey::Id(String::new()),
        ScalarKey::Id("id-1".into()),
        ScalarKey::Url(String::new()),
        ScalarKey::Url("https://example.com".into()),
        ScalarKey::Email(String::new()),
        ScalarKey::Email("a@example.com".into()),
        ScalarKey::File(String::new()),
        ScalarKey::File("/tmp/a.txt".into()),
        ScalarKey::Directory(String::new()),
        ScalarKey::Directory("/tmp/dir".into()),
    ]
}

#[test]
fn scalar_key_encoding_and_comparators_match_ord_for_all_variants() {
    let keys = all_sample_keys();
    let wire: Vec<Vec<u8>> = keys.iter().map(encoded).collect();

    assert_eq!(encoded(&num("-0.0")), encoded(&num("0")));
    assert_eq!(encoded(&num("100")), encoded(&num("1e2")));

    for (i, a) in keys.iter().enumerate() {
        assert_eq!(decode_key(&wire[i]), *a);
        for (j, b) in keys.iter().enumerate() {
            let expected = a.cmp(b);
            assert_eq!(cmp_encoded(&wire[i], &wire[j]), expected);
            assert_eq!(cmp_encoded_to_key(&wire[i], b), expected);
        }
    }
}

fn assert_slots_round_trip(slots: &[u32], expected_tag: u8) {
    let mut wire = Vec::new();
    encode_slots(slots, &mut wire);
    assert_eq!(wire[0], expected_tag);

    let mask = Slots::all(100);
    let count = crate::segmentation::SEGMENT_RECORDS_MAX;
    assert_eq!(
        count_posting_records(&wire, count, false, None),
        slots.len() as u64
    );
    assert_eq!(
        count_posting_records(&wire, count, false, Some(&mask)),
        slots.iter().filter(|&&s| s < 100).count() as u64
    );
    let decoded = decode_slots(&wire);
    let actual: Vec<u32> = decoded.iter().collect();
    assert_eq!(actual, slots);

    for &slot in slots.iter().take(64).chain(slots.iter().rev().take(64)) {
        assert!(slots_contains(&wire, slot));
    }
    let last = *slots.last().unwrap();
    assert!(!slots_contains(&wire, last.saturating_add(1)));
    assert!(!slots_contains(&wire, u32::MAX));
}

#[test]
fn slots_encoding_round_trips_one_sparse_and_dense_and_probes() {
    assert_slots_round_trip(&[0], POSTING_ONE);
    assert_slots_round_trip(&[65_535], POSTING_ONE);

    assert_slots_round_trip(&[0, 1], POSTING_SPARSE);
    assert_slots_round_trip(&[0, 127, 128, 16_384, 65_535], POSTING_SPARSE);
    let spread: Vec<u32> = (0..50).map(|i| i * 500 + 3).collect();
    assert_slots_round_trip(&spread, POSTING_SPARSE);

    let contiguous: Vec<u32> = (0..4096).collect();
    assert_slots_round_trip(&contiguous, POSTING_DENSE);
    let alternating: Vec<u32> = (0..4096).step_by(2).collect();
    assert_slots_round_trip(&alternating, POSTING_DENSE);
    let full_segment: Vec<u32> = (0..65_536).collect();
    assert_slots_round_trip(&full_segment, POSTING_DENSE);

    let mut wire = Vec::new();
    encode_slots(&alternating, &mut wire);
    assert!(slots_contains(&wire, 0));
    assert!(!slots_contains(&wire, 1));
    assert!(slots_contains(&wire, 4094));
    assert!(!slots_contains(&wire, 4095));
}

#[test]
fn flat_builder_deduplicates_and_reuses_capacity_across_segments() {
    let mut builder = FlatFieldBuilder::default();
    let empty = builder.finish(0);
    assert_eq!(empty.len(), 0);
    assert!(empty.as_raw_bytes().is_empty());

    builder
        .push_event(5, Event::Text("ger"), &mut Default::default())
        .unwrap();
    builder
        .push_event(5, Event::Text("ger"), &mut Default::default())
        .unwrap();
    builder
        .push_event(2, Event::Text("ger"), &mut Default::default())
        .unwrap();
    builder
        .push_event(0, Event::Null, &mut Default::default())
        .unwrap();
    builder
        .push_event(1, Event::Bool(true), &mut Default::default())
        .unwrap();
    builder
        .push_event(3, Event::Number("1e2"), &mut Default::default())
        .unwrap();
    builder.push_key(3, &num("100"));
    assert!(
        builder
            .push_event(
                9,
                Event::Number("1e99999999999999999999"),
                &mut Default::default()
            )
            .is_err()
    );

    let sealed = builder.finish(6);
    assert_eq!(sealed.len(), 4);
    assert!(!sealed.as_raw_bytes().is_empty());
    assert_eq!(builder.staging_bytes(), 0);
    assert!(
        sealed
            .get(&ScalarKey::String("ger".into()))
            .unwrap()
            .iter()
            .eq([2, 5])
    );
    assert!(sealed.get(&num("100")).unwrap().iter().eq([3]));

    // Warm up on fixed-size records, then verify zero capacity growth across segments.
    let mut reused = FlatFieldBuilder::default();
    for round in 0..4 {
        for slot in 0..128u32 {
            let label = format!("key-{:04}", slot % 32);
            reused
                .push_event(slot, Event::Text(&label), &mut Default::default())
                .unwrap();
        }
        let store = reused.finish(128);
        assert_eq!(store.len(), 32);
        if round == 0 {
            let warmed = reused.capacities();
            assert!(warmed.0 > 0 && warmed.1 > 0);
        } else {
            let after = reused.capacities();
            reused
                .push_event(0, Event::Text("key-0000"), &mut Default::default())
                .unwrap();
            assert_eq!(reused.capacities(), after);
            reused.reset();
        }
    }
}

#[test]
fn flat_cursor_handles_forward_reverse_mixed_and_empty_bounds() {
    let empty = FlatFieldStore::empty();
    assert!(empty.get(&ScalarKey::Null).is_none());
    assert_eq!(empty.range((Unbounded, Unbounded)).count(), 0);
    assert!(!empty.range_contains((Unbounded, Unbounded), 0));

    let mut builder = FlatFieldBuilder::default();
    for (slot, label) in [(10, "a"), (20, "b"), (30, "c"), (40, "d"), (50, "e")] {
        builder
            .push_event(slot, Event::Text(label), &mut Default::default())
            .unwrap();
    }
    let store = builder.finish(51);

    let ka = ScalarKey::String("a".into());
    let kb = ScalarKey::String("b".into());
    let kd = ScalarKey::String("d".into());
    let ke = ScalarKey::String("e".into());

    let forward: Vec<_> = store
        .range((Unbounded, Unbounded))
        .map(|entry| entry.key.into_owned())
        .collect();
    let reverse: Vec<_> = store
        .range((Unbounded, Unbounded))
        .rev()
        .map(|entry| entry.key.into_owned())
        .collect();
    assert_eq!(forward.len(), 5);
    assert_eq!(reverse.into_iter().rev().collect::<Vec<_>>(), forward);

    let mut mixed = store.range((Excluded(&ka), Included(&kd)));
    assert_eq!(*mixed.next().unwrap().key, kb);
    assert_eq!(*mixed.next_back().unwrap().key, kd);
    assert_eq!(*mixed.next().unwrap().key, ScalarKey::String("c".into()));
    assert!(mixed.next().is_none());
    assert!(mixed.next_back().is_none());

    assert_eq!(store.range((Included(&kb), Excluded(&kb))).count(), 0);
    assert_eq!(store.range((Excluded(&kb), Included(&kb))).count(), 0);
    assert_eq!(store.range((Included(&ke), Included(&ka))).count(), 0);
    assert!(store.range_contains((Included(&kb), Included(&kd)), 30));
    assert!(!store.range_contains((Included(&kb), Included(&kd)), 10));
}

fn parity_records() -> Vec<serde_json::Value> {
    (0..180)
        .map(|i| {
            let group = match i {
                1 => "single",
                0 | 130 => "sparse",
                _ => "dense",
            };
            let score = match i % 7 {
                0 => json!(null),
                1 => json!(false),
                2 => json!(true),
                3 => json!(-10 + (i as i64)),
                4 => json!((i as f64) / 4.0),
                5 => json!(format!("item-{i:03}-Straße")),
                _ => json!([i, i + 1]),
            };
            json!({
                "group": group,
                "rank": i % 29,
                "score": score,
                "language": if i % 3 == 0 {
                    json!(["ger", "ger", "eng"])
                } else {
                    json!(["fra"])
                },
            })
        })
        .collect()
}

fn execute_ordinals(collection: &Collection<'_, serde_json::Value>, query: &Query<'_>) -> Vec<u64> {
    let mut hits = Vec::new();
    collection
        .query(query)
        .for_each(|hit| {
            hits.push(hit.ordinal);
        })
        .unwrap();
    hits
}

#[test]
fn flat_segment_layouts_agree_on_queries_sorts_and_inventory() {
    let rows = parity_records();
    let settings = Settings {
        fields: ["group", "rank", "score", "language[*]"]
            .map(|p| p.parse().unwrap())
            .to_vec(),
        auto_fts: false,
        ..Default::default()
    };
    let (flat, flat_diag) = Collection::build_with_diagnostics_and_options(
        &rows,
        settings.clone(),
        BuildOptions {
            segment_records: Some(64),
            ..Default::default()
        },
    )
    .unwrap();
    let (reference, inventory) = Collection::build_with_diagnostics(&rows, settings).unwrap();
    assert_eq!(flat_diag.indexes.len(), inventory.indexes.len());
    for (a, b) in flat_diag.indexes.iter().zip(&inventory.indexes) {
        assert_eq!(a.info.target, b.info.target);
        assert_eq!(a.distinct_keys, b.distinct_keys);
        assert_eq!(a.posting_memberships, b.posting_memberships);
    }

    let filters = [
        "rank = 5",
        "rank < 5",
        "rank <= 5",
        "rank > 20",
        "rank >= 20",
        "group = 'single' && rank >= 0",
        "group = 'sparse' && rank >= 0",
        "group = 'dense' && rank <= 10",
        "language[*] ?= 'ger'",
        "language[*] ?>= 'fra'",
        "score = null",
        "score = true",
        "score >= 10",
    ];
    let rank_path = Path(vec![PathStep::Key("rank".into())]);
    for filter in filters {
        let mut query = Query::parse(filter).unwrap();
        assert_eq!(
            execute_ordinals(&flat, &query),
            execute_ordinals(&reference, &query)
        );
        for direction in [SortDirection::Ascending, SortDirection::Descending] {
            query.sort = vec![Sort {
                collation: None,
                path: rank_path.clone().into(),
                direction,
            }];
            assert_eq!(
                execute_ordinals(&flat, &query),
                execute_ordinals(&reference, &query)
            );
        }
    }
}

#[test]
fn custom_segment_records_and_invalid_options_are_enforced() {
    let rows: Vec<_> = (0..130).map(|i| json!({"v": i})).collect();
    let settings = Settings {
        fields: vec![Path(vec![PathStep::Key("v".into())])],
        auto_fts: false,
        ..Default::default()
    };
    let query = Query {
        terms: vec![Term::Predicate {
            path: Path(vec![PathStep::Key("v".into())]).into(),
            comparison: Comparison::Ge,
            quantifier: crate::Quantifier::Any,
            operand: crate::Operand::Literal(100.into()),
        }],
        ..Query::default()
    };

    for (size, expected_segments) in [(64, 3), (4096, 1), (16_384, 1), (65_536, 1)] {
        let (collection, report) = Collection::build_with_diagnostics_and_options(
            &rows,
            settings.clone(),
            BuildOptions {
                segment_records: Some(size),
                ..BuildOptions::default()
            },
        )
        .unwrap();
        assert_eq!(report.segments, expected_segments);
        assert_eq!(execute_ordinals(&collection, &query).len(), 30);
    }

    for invalid in [Some(0), Some(100), Some(65_600)] {
        let result = Collection::build_with_options(
            &rows,
            settings.clone(),
            BuildOptions {
                segment_records: invalid,
                ..BuildOptions::default()
            },
        );
        assert!(matches!(result, Err(Error::Storage(_))));
    }
    let zero_bytes = Collection::build_with_options(
        &rows,
        settings,
        BuildOptions {
            segment_bytes: Some(0),
            ..BuildOptions::default()
        },
    );
    assert!(matches!(zero_bytes, Err(Error::Storage(_))));
}

#[test]
fn relation_wire_order_matches_native_key_order() {
    use crate::model::ScalarKey;
    let mut keys = vec![ScalarKey::Id("東京".into())];
    for target in [0, 1, 255, 256, u32::MAX] {
        for id in ["", "ä", "東京"] {
            keys.push(ScalarKey::Relation {
                target,
                id: id.into(),
            });
        }
    }
    for left in &keys {
        let mut bytes = Vec::new();
        super::encode_key(left, &mut bytes);
        assert_eq!(&super::decode_key(&bytes), left);
        if let ScalarKey::Relation { target, id } = left {
            assert_eq!(bytes[0], super::TAG_RELATION);
            assert_eq!(&bytes[1..5], &target.to_be_bytes());
            assert_eq!(&bytes[5..], id.as_bytes());
        } else {
            assert_eq!(bytes[0], super::TAG_ID);
        }
        for right in &keys {
            let mut other = Vec::new();
            super::encode_key(right, &mut other);
            assert_eq!(super::cmp_encoded(&bytes, &other), left.cmp(right));
            assert_eq!(super::cmp_encoded_to_key(&bytes, right), left.cmp(right));
        }
    }
}

#[cfg(feature = "file-ingestion")]
#[test]
fn validate_typed_keys_rejects_out_of_bounds_relation_targets() {
    use crate::model::ScalarKey;
    use crate::storage::relations::RelationTargets;
    let mut builder = super::FlatFieldBuilder::default();
    builder.push_key(
        0,
        &ScalarKey::Relation {
            target: 2,
            id: "123".into(),
        },
    );
    let store = builder.finish(1);
    let empty = RelationTargets::default();
    assert!(store.validate_typed_keys(&empty).is_err());

    let mut targets = RelationTargets::default();
    targets.intern("a").unwrap();
    targets.intern("b").unwrap();
    targets.intern("c").unwrap();
    assert!(store.validate_typed_keys(&targets).is_ok());
}

#[test]
fn forward_single_bitpacked_all_widths() {
    let targets = Default::default();
    for (count, bits) in [
        (1, 1),
        (2, 2),
        (3, 2),
        (4, 4),
        (15, 4),
        (16, 8),
        (255, 8),
        (256, 16),
        (300, 16),
        (65_536, 32),
    ] {
        let mut builder = FlatFieldBuilder::default();
        for slot in 0..count {
            builder.push_key(slot, &ScalarKey::Date(crate::DateKey(slot as i32)));
        }
        let rows = count + u32::from(count < 65_536);
        let store = builder.finish(rows);
        assert_eq!(store.bytes.as_slice()[store.forward_start + 1], bits);
        for slot in 0..rows {
            let mut keys = Vec::new();
            store.forward_keys(slot, &mut keys);
            let value = store.forward_value(slot, &targets);
            if slot == count {
                assert!(keys.is_empty() && value.is_missing());
            } else {
                let date = crate::DateKey(slot as i32);
                assert_eq!(keys, [ScalarKey::Date(date)]);
                assert_eq!(value.as_scalar(), Some(&crate::Value::Date(date)));
            }
        }
    }
}

#[test]
fn forward_single_preserves_typed_keys() {
    let mut keys = all_sample_keys();
    let mut targets = super::super::relations::RelationTargets::default();
    keys.push(ScalarKey::Id("007".into()));
    keys.push(ScalarKey::Relation {
        target: targets.intern("people").unwrap(),
        id: "abc".into(),
    });
    let mut builder = FlatFieldBuilder::default();
    for (slot, key) in keys.iter().enumerate() {
        builder.push_key(slot as u32, key);
    }
    let store = builder.finish(keys.len() as u32);
    for (slot, key) in keys.iter().enumerate() {
        let mut actual = Vec::new();
        store.forward_keys(slot as u32, &mut actual);
        assert_eq!(actual.as_slice(), std::slice::from_ref(key));
        assert_eq!(
            store.forward_value(slot as u32, &targets),
            super::super::field::classify_indexed_keys(&actual, &targets)
        );
    }
}

#[test]
fn forward_multi_csr_and_element_plane_dedup() {
    for count in [255, 257] {
        let mut builder = FlatFieldBuilder::default();
        for slot in 0..count {
            let key = ScalarKey::Date(crate::DateKey(slot as i32));
            builder.push_key(slot, &key);
            builder.push_key(super::super::field::ELEMENT_BASE + slot, &key);
            builder.push_key(slot, &ScalarKey::Null);
        }
        let store = builder.finish(count + 1);
        assert_eq!(
            store.bytes.as_slice()[store.forward_start + 1],
            if count == 255 { 1 } else { 2 }
        );
        for slot in 0..count {
            let mut keys = Vec::new();
            store.forward_keys(slot, &mut keys);
            assert_eq!(
                keys,
                [
                    ScalarKey::Null,
                    ScalarKey::Date(crate::DateKey(slot as i32))
                ]
            );
        }
        assert!(store.forward_value(count, &Default::default()).is_missing());
    }
}

#[cfg(feature = "file-ingestion")]
#[test]
fn forward_from_bytes_rejects_corrupt_headers_and_entries() {
    for multi in [false, true] {
        let mut builder = FlatFieldBuilder::default();
        for slot in 0..3 {
            builder.push_key(slot, &ScalarKey::Bool(slot != 0));
            if multi {
                builder.push_key(slot, &ScalarKey::Null);
            }
        }
        let store = builder.finish(3);
        let (count, k, p, d, f) = store.layout();
        let load = |bytes: Vec<u8>| {
            FlatFieldStore::from_bytes(FlatBytes::Owned(bytes.into()), count, k, p, d, f, 3)
        };
        let bytes = store.as_raw_bytes();
        for (off, v) in [(0, 99), (1, 3), (2, 1)] {
            let mut bad = bytes.to_vec();
            bad[f + off] = v;
            assert!(load(bad).is_err());
        }
        assert!(load(bytes[..bytes.len() - 1].to_vec()).is_err());
        if multi {
            for off in [10, 22] {
                let mut bad = bytes.to_vec();
                bad[f + off] = 9;
                assert!(load(bad).is_err());
            }
            for off in [14, 26] {
                let mut bad = bytes.to_vec();
                bad[f + off] = 9;
                assert!(load(bad).unwrap().validate_forward().is_err());
            }
        } else {
            let mut bad = bytes.to_vec();
            bad[f + 6] |= 3;
            assert!(load(bad).unwrap().validate_forward().is_err());
        }
    }
}

#[test]
fn integer_classification_agrees_with_the_wire_header() {
    for (token, whole) in [
        ("0", true),
        ("-0e-18", true),
        ("1.0", true),
        ("-120e-1", true),
        ("1e999999", true),
        ("-1.25", false),
        ("1e-999999", false),
    ] {
        let number = NumberKey::parse(token).unwrap();
        assert_eq!(number.is_integer(), whole, "{token}");
        assert_eq!(
            encoded_number_is_integer(&encoded(&num(token))),
            whole,
            "{token}"
        );
    }
}
