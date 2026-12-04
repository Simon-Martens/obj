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

#[cfg(feature = "file-ingestion")]
#[test]
fn segment_builder_checkpoint_and_rollback_match_clean_build() {
    use super::{SegmentBuilder, SegmentIndexes, paths::SeenPathTrie};
    use crate::{FtsBackend, Settings, Value};
    let settings = Settings {
        fields: ["key", "ref", "n"].map(|p| p.parse().unwrap()).into(),
        auto_fts: true,
    };
    let add = |b: &mut SegmentBuilder<'_>, idx: &mut SegmentIndexes, seen: &mut SeenPathTrie, i| {
        if i == 2 || i == 12 {
            b.add_file_record(idx, &crate::helpers::RawTextRecord::fallback(b"raw"), seen)
                .unwrap();
            return;
        }
        let value = match i % 8 {
            0 => Value::Null,
            1 => Value::Bool(true),
            2 => Value::Number("12".into()),
            3 => Value::String("雪".into()),
            4 => Value::Date(crate::DateKey(5)),
            5 => Value::Id("id".into()),
            6 => Value::Array(vec![Value::Null, Value::Bool(false)]),
            _ => Value::Object(Default::default()),
        };
        let row = Value::Object(
            [
                ("key".into(), value),
                ("n".into(), Value::Number(format!("{i}").into())),
                (format!("path{i}"), Value::Null),
                (
                    "ref".into(),
                    Value::Relation {
                        collection: format!("collection{i}").into(),
                        id: "ref".into(),
                    },
                ),
            ]
            .into(),
        );
        b.add_file_record(idx, &row, seen).unwrap();
    };
    for backend in [DictionaryBackend::Flat, DictionaryBackend::Memory] {
        let build = |rollback| {
            let mut builder = SegmentBuilder::new(&settings, backend, FtsBackend::Packed);
            let mut batch = builder.start();
            let mut seen = SeenPathTrie::default();
            for i in 0..5 {
                add(&mut builder, &mut batch, &mut seen, i);
            }
            if rollback {
                let cp = builder.checkpoint(&batch);
                let paths = seen.checkpoint();
                for i in 5..15 {
                    add(&mut builder, &mut batch, &mut seen, i);
                }
                builder.rollback(&mut batch, cp);
                seen.rollback(paths);
            }
            for i in 15..18 {
                add(&mut builder, &mut batch, &mut seen, i);
            }
            (builder.finish(batch, false), seen)
        };
        let (actual, paths) = build(true);
        let (clean, expected_paths) = build(false);
        assert_eq!(paths.to_paths(), expected_paths.to_paths());
        assert_eq!(paths.to_relations(), expected_paths.to_relations());
        assert_eq!(actual.count, clean.count);
        assert_eq!(actual.relation_targets, clean.relation_targets);
        let slots =
            |v: &Option<std::sync::Arc<Slots>>| v.as_ref().map(|s| s.iter().collect::<Vec<_>>());
        assert_eq!(slots(&actual.raw_fallback), slots(&clean.raw_fallback));
        for (a, b) in actual.fields.iter().zip(&clean.fields) {
            assert_eq!(a.flags_byte(), b.flags_byte());
            assert_eq!(a.domain_flags, b.domain_flags);
            assert_eq!(slots(&a.present), slots(&b.present));
            let entries = |s: &Store| {
                s.range((Bound::Unbounded, Bound::Unbounded))
                    .unwrap()
                    .map(|r| {
                        let e = r.unwrap();
                        (e.key.into_owned(), e.slots.iter().collect::<Vec<_>>())
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(entries(&a.store), entries(&b.store));
            if let (Store::Flat(a), Store::Flat(b)) = (&*a.store, &*b.store) {
                assert_eq!(a.as_raw_bytes(), b.as_raw_bytes());
            }
        }
        let text = |s: &SegmentIndexes| {
            let mut grams = Vec::new();
            let mut scalars = Vec::new();
            let index = s.text_ref().unwrap();
            index.visit(|k, c| grams.push((k, c.slots().iter().collect::<Vec<_>>())));
            index.visit_codepoints(|k, c| scalars.push((k, c.slots().iter().collect::<Vec<_>>())));
            (grams, scalars)
        };
        assert_eq!(text(&actual), text(&clean));
    }
}
