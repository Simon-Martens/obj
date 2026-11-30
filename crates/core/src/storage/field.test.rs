use crate::{Collection, Error, Path, Settings, model::ScalarKey};
use serde_json::json;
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
        fn insert(&mut self, _: ScalarKey, _: u32) -> io::Result<bool> {
            unreachable!("test store simulates an error from a sealed reader")
        }

        fn insert_existing(&mut self, _: &ScalarKey, _: u32) -> io::Result<bool> {
            unreachable!("test store is already sealed")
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
    let mut backend = super::FieldIndex::new(1);
    backend.push(super::FieldSegment {
        store: std::sync::Arc::new(ReadFailure),
        scalar_order: true,
        has_implicit_array: false,
        has_terminal_array: false,
    });
    collection.indexes[0] = backend.seal(root.clone(), 1);
    let query = Query {
        terms: vec![Term::Predicate {
            path: root,
            comparison: Comparison::Eq,
            quantifier: crate::Quantifier::Any,
            operand: crate::Operand::Literal(1.into()),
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
fn a_short_new_key_does_not_keep_the_previous_long_probe_buffer() {
    use crate::storage::DictionaryBackend;
    use std::ops::Bound::Unbounded;

    let mut field = super::FieldSegment::new(DictionaryBackend::Memory);
    let mut buffer = String::new();
    let long = "a".repeat(8192);
    for (slot, text) in [&long[..], &long, &long, "b"].into_iter().enumerate() {
        field
            .scalar(slot as u32, crate::Event::Text(text), &mut buffer)
            .unwrap();
    }
    assert!(buffer.capacity() > 0);
    let mut entries = field.store.range((Unbounded, Unbounded)).unwrap();
    assert!(entries.next().unwrap().unwrap().slots.iter().eq([0, 1, 2]));
    let short = entries.next().unwrap().unwrap();
    let ScalarKey::String(key) = short.key.as_ref() else {
        panic!("expected text key")
    };
    assert_eq!(key, "b");
    assert!(key.capacity() < long.len());
    assert!(short.slots.iter().eq([3]));
}

/// Counts range cursor entries as the caller consumes them.
struct CountingStore {
    inner: crate::storage::Memory<ScalarKey>,
    visited: std::sync::atomic::AtomicUsize,
}

impl crate::storage::Store<ScalarKey> for CountingStore {
    fn insert(&mut self, key: ScalarKey, slot: u32) -> std::io::Result<bool> {
        self.inner.insert(key, slot)
    }

    fn insert_existing(&mut self, key: &ScalarKey, slot: u32) -> std::io::Result<bool> {
        self.inner.insert_existing(key, slot)
    }

    fn get(&self, key: &ScalarKey) -> std::io::Result<Option<std::borrow::Cow<'_, super::Slots>>> {
        self.inner.get(key)
    }

    fn range(
        &self,
        bounds: super::KeyBounds<'_, ScalarKey>,
    ) -> std::io::Result<super::Cursor<'_, ScalarKey>> {
        Ok(Box::new(self.inner.range(bounds)?.inspect(|_| {
            self.visited
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        })))
    }
}

#[test]
fn bounded_range_cursor_stops_after_matching_every_requested_slot() {
    use super::{Slots, Store, field_probe};
    use std::sync::atomic::Ordering;

    let mut store = CountingStore {
        inner: crate::storage::Memory(Default::default()),
        visited: Default::default(),
    };
    // Slot 1 occurs under two keys. Seeing it twice cannot satisfy the other requested slot.
    for (text, slot) in [("a", 1), ("b", 1), ("c", 130), ("d", 2)] {
        store.insert(ScalarKey::String(text.into()), slot).unwrap();
    }
    let sparse = Slots::from_sorted([1, 130].into_iter());
    assert!(matches!(sparse, Slots::Sparse(_)));
    for (input, expected_slots, expected_visits) in [
        (Slots::default(), &[][..], 0),
        (Slots::One(1), &[1], 1),
        (sparse, &[1, 130], 3),
        (Slots::One(4), &[], 4),
    ] {
        let lower = ScalarKey::String("a".into());
        let result = field_probe(&store, crate::Comparison::Ge, &lower, Some(&input)).unwrap();
        assert!(result.iter().eq(expected_slots.iter().copied()));
        assert_eq!(store.visited.swap(0, Ordering::Relaxed), expected_visits);
    }
}
