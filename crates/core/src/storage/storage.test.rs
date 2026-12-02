use std::{borrow::Cow, io, ops::Bound};

use super::{DictionaryBackend, KeyBounds, Slots, Store, flat::FlatFieldBuilder};
use crate::model::{NumberKey, ScalarKey};

/// A sorted vector backend that returns owned read results.
pub(crate) struct Sorted<Key>(pub(super) Vec<(Key, Slots)>);

impl<Key: Clone + Ord> Sorted<Key> {
    pub(super) fn insert(&mut self, key: Key, slot: u32) -> io::Result<bool> {
        let search = self
            .0
            .binary_search_by(|(candidate, _)| candidate.cmp(&key));
        let index = match search {
            Ok(index) => index,
            Err(index) => {
                self.0.insert(index, (key, Slots::default()));
                index
            }
        };
        self.0[index].1.insert(slot);
        Ok(search.is_ok())
    }

    pub(super) fn insert_existing(&mut self, key: &Key, slot: u32) -> io::Result<bool> {
        if let Ok(i) = self.0.binary_search_by(|(candidate, _)| candidate.cmp(key)) {
            self.0[i].1.insert(slot);
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn get(&self, key: &Key) -> io::Result<Option<Cow<'_, Slots>>> {
        Ok(self
            .0
            .binary_search_by(|(candidate, _)| candidate.cmp(key))
            .ok()
            .map(|index| Cow::Owned(self.0[index].1.clone())))
    }

    pub(super) fn range(
        &self,
        (low, high): KeyBounds<'_, Key>,
    ) -> std::slice::Iter<'_, (Key, Slots)> {
        let start = self.0.partition_point(|(key, _)| match low {
            Bound::Included(low) => key < low,
            Bound::Excluded(low) => key <= low,
            Bound::Unbounded => false,
        });
        let end = self.0.partition_point(|(key, _)| match high {
            Bound::Included(high) => key <= high,
            Bound::Excluded(high) => key < high,
            Bound::Unbounded => true,
        });
        self.0[start..end].iter()
    }
}

fn num_key(token: &str) -> ScalarKey {
    ScalarKey::Number(NumberKey::parse(token).unwrap())
}

fn build_test_store(
    backend: DictionaryBackend,
    pairs: &[(ScalarKey, u32)],
) -> std::sync::Arc<Store> {
    if backend == DictionaryBackend::Flat {
        let mut builder = FlatFieldBuilder::default();
        for (key, slot) in pairs {
            builder.push_key(*slot, key);
        }
        return std::sync::Arc::new(Store::Flat(
            builder.finish(pairs.iter().map(|(_, slot)| slot + 1).max().unwrap_or(0)),
        ));
    }
    let mut store = backend.create();
    let writable = std::sync::Arc::get_mut(&mut store).unwrap();
    for (key, slot) in pairs {
        writable.insert(key.clone(), *slot).unwrap();
    }
    store
}

#[test]
fn all_backends_support_point_reads_and_bidirectional_ranges() {
    use Bound::{Excluded, Included, Unbounded};
    let pairs = [
        (num_key("30"), 4),
        (num_key("10"), 2),
        (num_key("20"), 1),
        (num_key("10"), 0),
        (num_key("10"), 2),
        (num_key("40"), 3),
    ];
    for backend in [
        DictionaryBackend::Memory,
        DictionaryBackend::Flat,
        DictionaryBackend::Sorted,
    ] {
        let store = build_test_store(backend, &pairs);
        let k9 = num_key("9");
        let k10 = num_key("10");
        let k20 = num_key("20");
        let k30 = num_key("30");

        assert!(store.get(&k9).unwrap().is_none());
        let posting = store.get(&k10).unwrap().unwrap();
        assert!(posting.iter().eq([0, 2]));

        let mut range = store.range((Excluded(&k10), Included(&k30))).unwrap();
        assert_eq!(*range.next_back().unwrap().unwrap().key, k30);
        let entry = range.next().unwrap().unwrap();
        assert_eq!(*entry.key, k20);
        assert!(entry.slots.iter().eq([1]));
        assert!(range.next().is_none());

        let range = store.range((Unbounded, Excluded(&k10))).unwrap();
        assert_eq!(range.count(), 0);
    }
}

#[cfg(feature = "file-ingestion")]
#[test]
fn projection_flat_bytes_matches_each_staged_delta() {
    use crate::{
        FieldBackend, FtsBackend, Settings,
        storage::{Projector, SegmentBuilder, projection::FieldOp},
    };
    let settings = Settings {
        fields: ["key", "nested.child", "values[*]"]
            .map(|s| s.parse().unwrap())
            .into(),
        auto_fts: true,
    };
    let shared_targets = crate::storage::relations::SharedRelationTargets::default();
    let mut projector = Projector::new(&settings, shared_targets.clone());
    let mut builder = SegmentBuilder::new(&settings, DictionaryBackend::Flat, FtsBackend::Packed);
    let mut batch = builder.start();
    for token in [
        "null",
        "false",
        "true",
        "-152",
        "23",
        "7.2e-8",
        r#""""#,
        r#""雪""#,
        "[]",
        "[1]",
        "{}",
        "{\"x\":1}",
    ] {
        let key: serde_json::Value = serde_json::from_str(token).unwrap();
        let row = serde_json::json!({"key":key, "nested":[{"child":1}], "values":[1,1,"ß"]});
        let projection = projector.project(&row).unwrap();
        assert!(
            projection
                .fields
                .iter()
                .any(|op| matches!(op, FieldOp::Implicit(_)))
        );
        let expected = projection.flat_bytes(FieldBackend::Flat);
        assert!(expected > 0);
        assert_eq!(projection.flat_bytes(FieldBackend::BTree), 0);
        let before = builder.staging_bytes();
        builder
            .apply(&mut batch, projection, &shared_targets)
            .unwrap();
        assert_eq!(builder.staging_bytes() - before, expected);
    }
}

#[test]
fn parallel_finish_without_text_preserves_every_field_dictionary() {
    let settings = crate::Settings {
        fields: ["bucket", "name", "active", "other"]
            .map(|field| field.parse().unwrap())
            .into(),
        auto_fts: false,
    };
    let rows: Vec<_> = (0..640)
        .map(|row| {
            serde_json::json!({
                "bucket": row % 9, "name": format!("entry-{row}"), "active": row % 2 == 0,
            })
        })
        .collect();
    let seal = |workers| {
        let mut builder = super::SegmentBuilder::new(
            &settings,
            DictionaryBackend::Flat,
            crate::FtsBackend::Packed,
        );
        let mut batch = builder.start();
        let records = crate::Records::from(&rows);
        for slot in 0..rows.len() {
            builder.add(&mut batch, &records.view(slot), false).unwrap();
        }
        let batch = builder.finish_with_workers(batch, false, workers);
        assert_eq!(batch.count, 640);
        batch
            .fields
            .iter()
            .map(|field| {
                let Store::Flat(store) = &*field.store else {
                    panic!("expected flat fields");
                };
                store.as_raw_bytes().to_vec()
            })
            .collect::<Vec<_>>()
    };
    let serial = seal(1);
    assert_eq!(serial, seal(2));
    assert_eq!(serial, seal(4));
}

#[test]
fn sort_bounds_intersect_and_empty() {
    use super::SortBounds::{self, Empty, Unbounded};
    use Bound::{Excluded, Included};
    let inc = |n| Included(num_key(n));
    let exc = |n| Excluded(num_key(n));
    let range = SortBounds::from_range;
    let left = range(inc("10"), exc("20"));
    assert_eq!(Unbounded.intersect(left.clone()), left);
    assert_eq!(
        left.clone().intersect(range(inc("15"), inc("25"))),
        range(inc("15"), exc("20"))
    );
    assert_eq!(left.intersect(range(inc("20"), inc("30"))), Empty);
    let point = range(inc("10"), inc("10"));
    assert_eq!(
        point.as_key_bounds(),
        Some((Included(&num_key("10")), Included(&num_key("10"))))
    );
    assert_eq!(range(exc("10"), exc("20")).intersect(point), Empty);
    for (low, high) in [
        (exc("10"), exc("10")),
        (inc("10"), exc("10")),
        (exc("10"), inc("10")),
        (inc("20"), inc("10")),
    ] {
        assert_eq!(range(low, high).as_key_bounds(), None);
    }
    let open = range(exc("10"), exc("20"));
    let closed = range(inc("10"), inc("20"));
    assert_eq!(open.clone().intersect(closed.clone()), open);
    assert_eq!(closed.intersect(open.clone()), open);
}

#[test]
fn sort_bounds_convex_hull() {
    use super::SortBounds;
    use Bound::{Excluded, Included, Unbounded};
    let a = (Included(num_key("1")), Included(num_key("3")));
    let b = (Included(num_key("10")), Excluded(num_key("20")));
    assert_eq!(SortBounds::convex_hull(&[]), SortBounds::Empty);
    assert_eq!(
        SortBounds::convex_hull(&[b.clone(), a.clone()]),
        SortBounds::from_range(a.0, b.1)
    );
    let sides = [
        (Unbounded, Excluded(num_key("3"))),
        (Included(num_key("10")), Unbounded),
    ];
    assert_eq!(SortBounds::convex_hull(&sides), SortBounds::Unbounded);
}
