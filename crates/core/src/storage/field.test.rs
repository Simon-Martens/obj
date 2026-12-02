use crate::{Collection, Error, Path, Settings, model::ScalarKey};
use serde_json::json;
#[test]
fn a_covered_storage_read_error_is_propagated() {
    use crate::{Comparison, ExecuteError, Query, Term, storage::Store};
    use std::convert::Infallible;

    let records = [json!(1)];
    let root = Path::default();
    let settings = Settings {
        fields: vec![root.clone()],
        auto_fts: false,
    };
    let mut collection = Collection::build(&records, settings).unwrap();
    let mut backend = super::FieldIndex::new(1);
    backend.push(super::FieldSegment {
        domain_flags: 0,
        store: std::sync::Arc::new(Store::Failing("failed point read")),
        scalar_order: true,
        count: 1,
        repeated_targets: false,
        direct_strings: false,
        element_strings: false,
        relation_targets: Default::default(),
        present: None,
        is_multivalued: false,
        has_terminal_array: false,
    });
    collection.indexes[0] = backend.seal(root.clone(), 1);
    let query = Query {
        terms: vec![Term::Predicate {
            path: root.into(),
            comparison: Comparison::Eq,
            quantifier: crate::Quantifier::Any,
            operand: crate::Operand::Literal(1.into()),
        }],
        ..Query::default()
    };
    let result = collection
        .query(&query)
        .try_for_each(|_| -> Result<(), Infallible> {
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

#[test]
fn bounded_range_cursor_stops_after_matching_every_requested_slot() {
    use super::{Slots, Store, field_probe};

    let mut store = Store::counting();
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
        assert_eq!(store.take_visits(), expected_visits);
    }
}

impl super::FieldIndex {
    /// Copy the built fixture postings into a counting store without changing planner capabilities.
    pub(crate) fn counting_index(
        &self,
        path: Path,
    ) -> (crate::index::Index, std::sync::Arc<super::Store>) {
        use std::{ops::Bound::Unbounded, sync::Arc};
        let [segment] = self.segments() else {
            panic!("expected one test segment")
        };
        let mut counting = super::Store::counting();
        for entry in segment.store.range((Unbounded, Unbounded)).unwrap() {
            let entry = entry.unwrap();
            for slot in entry.slots.iter() {
                counting.insert(entry.key.as_ref().clone(), slot).unwrap();
            }
        }
        let store = Arc::new(counting);
        let mut field = self.clone();
        field.stores[0].store = store.clone();
        (field.seal(path, u64::from(segment.count)), store)
    }
}
