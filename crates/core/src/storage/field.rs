use super::{Backend, Cursor, KeyBounds, Prepared, Slots, Store};
use crate::{
    Comparison, Error, Path, PathStep,
    diagnostics::{IndexInventory, ScanReason},
    index::{Index, IndexInfo, IndexTarget},
    model::ScalarKey,
    query::term::{BoundTerm, BoundValue},
};
use std::{
    borrow::Cow,
    collections::BTreeSet,
    ops::Bound::{self, Unbounded},
    sync::Arc,
};

/// One worker's field dictionary and its observed ordering capability.
#[derive(Clone)]
pub(crate) struct FieldSegment {
    pub(super) store: Arc<Store<ScalarKey>>,
    pub(super) scalar_order: bool,
    // Key traversal through an ancestor array can reach values skipped by the index.
    has_implicit_array: bool,
    // Scalar predicates flatten a terminal array, while the index stores its shape.
    has_terminal_array: bool,
}

impl FieldSegment {
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn flags_byte(&self) -> u8 {
        let flags = u8::from(self.scalar_order)
            | (u8::from(self.has_implicit_array) << 1)
            | (u8::from(self.has_terminal_array) << 2);
        assert!(flags <= 0b111);
        flags
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn from_persisted(store: super::flat::FlatFieldStore, flags: u8) -> Self {
        Self::from_store(Store::Flat(store), flags)
    }

    #[cfg(feature = "file-ingestion")]
    pub(super) fn from_store(store: Store<ScalarKey>, flags: u8) -> Self {
        assert!(flags <= 0b111);
        let segment = Self {
            store: Arc::new(store),
            scalar_order: (flags & 1) != 0,
            has_implicit_array: (flags & 2) != 0,
            has_terminal_array: (flags & 4) != 0,
        };
        assert_eq!(segment.flags_byte(), flags);
        segment
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn store_ref(&self) -> &Store<ScalarKey> {
        &self.store
    }

    pub(super) fn new(backend: super::DictionaryBackend) -> Self {
        Self {
            store: backend.create(),
            scalar_order: true,
            has_implicit_array: false,
            has_terminal_array: false,
        }
    }

    // Only sealed dictionaries are shared with snapshots.
    fn writable(&mut self) -> &mut Store<ScalarKey> {
        Arc::get_mut(&mut self.store).expect("open segment has one owner")
    }

    #[cfg(feature = "file-ingestion")]
    pub(super) fn insert(&mut self, slot: u32, key: ScalarKey) -> Result<(), Error> {
        self.writable().insert(key, slot)?;
        Ok(())
    }

    pub(super) fn implicit_array(&mut self) {
        self.has_implicit_array = true;
    }

    pub(super) fn mark_container(&mut self, key: &ScalarKey) {
        assert!(matches!(
            key,
            ScalarKey::EmptyArray
                | ScalarKey::NonEmptyArray
                | ScalarKey::EmptyObject
                | ScalarKey::NonEmptyObject
        ));
        self.has_terminal_array |= matches!(key, ScalarKey::NonEmptyArray | ScalarKey::EmptyArray);
        self.scalar_order = false;
        assert!(!self.scalar_order);
    }

    pub(super) fn seal_flat(&mut self, store: super::flat::FlatFieldStore) {
        assert!(matches!(*self.store, Store::Flat(_)));
        self.store = Arc::new(Store::Flat(store));
        assert_eq!(Arc::strong_count(&self.store), 1);
    }

    pub(super) fn container(&mut self, slot: u32, key: ScalarKey) -> Result<(), Error> {
        self.mark_container(&key);
        self.writable().insert(key, slot)?;
        Ok(())
    }

    pub(super) fn scalar(
        &mut self,
        slot: u32,
        event: crate::Event<'_>,
        buffer: &mut String,
    ) -> Result<(), Error> {
        let key = match event {
            crate::Event::Null => ScalarKey::Null,
            crate::Event::Bool(b) => ScalarKey::Bool(b),
            crate::Event::Number(n) => ScalarKey::Number(crate::model::NumberKey::parse(n)?),
            crate::Event::Text(s) => {
                if buffer.capacity() > 0 {
                    buffer.clear();
                    buffer.push_str(s);
                    let key = ScalarKey::String(std::mem::take(buffer));
                    let found = self.writable().insert_existing(&key, slot)?;
                    let ScalarKey::String(probe) = key else {
                        unreachable!("probe is a string")
                    };
                    *buffer = probe;
                    if found {
                        return Ok(());
                    }
                }
                // Give the dictionary an exact-sized string and retain the reusable probe.
                if self
                    .writable()
                    .insert(ScalarKey::String(s.to_owned()), slot)?
                {
                    buffer.reserve(s.len().max(16));
                }
                return Ok(());
            }
            _ => unreachable!("expected scalar event"),
        };
        self.writable().insert(key, slot)?;
        Ok(())
    }
}

/// Ordered field postings, one dictionary per covered segment.
#[derive(Clone)]
pub(crate) struct FieldIndex {
    stores: Vec<Arc<Store<ScalarKey>>>,
    scalar_order: bool,
    has_implicit_array: bool,
    has_terminal_array: bool,
}

impl FieldIndex {
    pub(super) fn new(segment_count: usize) -> Self {
        Self {
            stores: Vec::with_capacity(segment_count),
            scalar_order: true,
            has_implicit_array: false,
            has_terminal_array: false,
        }
    }

    pub(super) fn push(&mut self, segment: FieldSegment) {
        self.stores.push(segment.store);
        self.scalar_order &= segment.scalar_order;
        self.has_implicit_array |= segment.has_implicit_array;
        self.has_terminal_array |= segment.has_terminal_array;
    }

    pub(super) fn seal(self, path: Path, covered_slots: u64) -> Index {
        let info = IndexInfo {
            scalar_order: self.scalar_order && !path.0.contains(&PathStep::Each),
            target: IndexTarget::Field(path),
            equality: true,
            range: true,
            literal_text: false,
            covered_segments: self.stores.len() as u32,
            covered_slots,
        };
        Index::new(info, Backend::Field(self))
    }

    pub(super) fn prepare<'a>(
        &'a self,
        term: &'a BoundTerm<'a>,
    ) -> Result<Prepared<'a>, ScanReason> {
        let BoundTerm::Predicate(predicate) = term else {
            return Err(ScanReason::UnsupportedComparison);
        };
        let value = predicate
            .literal()
            .ok_or(ScanReason::UnsupportedComparison)?;
        if self.has_implicit_array
            || (self.has_terminal_array && !matches!(value, BoundValue::Container(_)))
        {
            return Err(ScanReason::UnsupportedComparison);
        }
        // Wildcard postings cannot prove that every element of a multivalued array matches.
        if predicate.quantifier == crate::Quantifier::All
            && predicate.path.0.contains(&PathStep::Each)
        {
            return Err(ScanReason::UnsupportedComparison);
        }
        let comparison = predicate.comparison;
        if comparison != Comparison::Eq && !comparison.is_range() {
            return Err(ScanReason::UnsupportedComparison);
        }
        let verify = match value {
            BoundValue::Container(crate::Literal::Array(items)) => !items.is_empty(),
            BoundValue::Container(crate::Literal::Object(fields)) => !fields.is_empty(),
            _ => false,
        };
        // The dictionary's key representation is only needed on the first actual lookup.
        Ok(Prepared::Field {
            index: self,
            comparison,
            value,
            key: std::sync::OnceLock::new(),
            verify,
        })
    }

    pub(super) fn lookup<'a>(
        &'a self,
        segment: usize,
        comparison: Comparison,
        value: &BoundValue<'_>,
        key: &std::sync::OnceLock<ScalarKey>,
        input: Option<&Slots>,
    ) -> Result<Option<Cow<'a, Slots>>, Error> {
        self.stores
            .get(segment)
            .map(|store| {
                field_probe(
                    store.as_ref(),
                    comparison,
                    key.get_or_init(|| posting_key(value)),
                    input,
                )
            })
            .transpose()
    }

    pub(super) fn ordered(&self, segment: usize) -> Result<Cursor<'_, ScalarKey>, Error> {
        let store = self
            .stores
            .get(segment)
            .ok_or_else(|| Error::Storage("missing dictionary in covered segment".into()))?;
        Ok(store.range((Unbounded, Unbounded))?)
    }

    pub(super) fn tally(&self, inventory: &mut IndexInventory) -> Result<(), Error> {
        let mut keys = BTreeSet::new();
        for store in &self.stores {
            for entry in store.range((Unbounded, Unbounded))? {
                let entry = entry?;
                inventory.posting_memberships += entry.slots.len();
                inventory.payload_bytes +=
                    field_key_bytes(&entry.key) + entry.slots.payload_bytes();
                keys.insert(entry.key);
            }
        }
        inventory.distinct_keys = keys.len() as u64;
        Ok(())
    }
}

fn posting_key(value: &BoundValue<'_>) -> ScalarKey {
    match value {
        BoundValue::Null => ScalarKey::Null,
        BoundValue::Bool(b) => ScalarKey::Bool(*b),
        BoundValue::Number(n) => ScalarKey::Number(n.clone()),
        BoundValue::Text(s) => ScalarKey::String((*s).into()),
        BoundValue::Container(crate::Literal::Array(items)) => {
            if items.is_empty() {
                ScalarKey::EmptyArray
            } else {
                ScalarKey::NonEmptyArray
            }
        }
        BoundValue::Container(crate::Literal::Object(fields)) => {
            if fields.is_empty() {
                ScalarKey::EmptyObject
            } else {
                ScalarKey::NonEmptyObject
            }
        }
        #[cfg(feature = "file-ingestion")]
        BoundValue::Timestamp(_) => unreachable!("metadata bypasses field indexes"),
        BoundValue::Pattern(_) | BoundValue::Container(_) => {
            unreachable!("bound container must be an array or object")
        }
    }
}

fn field_probe<'index>(
    store: &'index Store<ScalarKey>,
    comparison: Comparison,
    key: &ScalarKey,
    input: Option<&Slots>,
) -> Result<Cow<'index, Slots>, Error> {
    assert!(comparison == Comparison::Eq || comparison.is_range());
    if comparison == Comparison::Eq {
        return Ok(store
            .get(key)?
            .unwrap_or_else(|| Cow::Owned(Slots::default())));
    }
    if input.is_some_and(Slots::is_empty) {
        return Ok(Cow::Owned(Slots::default()));
    }
    let bounds = range_bounds(key, comparison);
    if let (Store::Flat(flat), Some(Slots::One(target))) = (store, input) {
        let matched = if flat.range_contains(bounds, *target) {
            Slots::One(*target)
        } else {
            Slots::default()
        };
        assert!(matched.len() <= 1);
        return Ok(Cow::Owned(matched));
    }

    let entries = store.range(bounds)?;
    let mut slots = Slots::default();
    match input {
        Some(Slots::One(target)) => {
            for entry in entries {
                if entry?.slots.contains(*target) {
                    return Ok(Cow::Owned(Slots::One(*target)));
                }
            }
        }
        Some(input @ Slots::Sparse(_)) => {
            let target_count = input.len();
            for entry in entries {
                let matched = input.intersected_with(&entry?.slots);
                if !matched.is_empty() {
                    slots.union(&matched);
                    // A multivalued field can repeat a slot across several keys.
                    if slots.len() == target_count {
                        break;
                    }
                }
            }
        }
        Some(Slots::Dense { .. }) | None => {
            for entry in entries {
                slots.union(&entry?.slots);
            }
            if let Some(input) = input {
                slots.intersect(input);
            }
        }
    }
    assert!(input.is_none_or(|mask| slots.len() <= mask.len()));
    Ok(Cow::Owned(slots))
}

fn range_bounds(key: &ScalarKey, comparison: Comparison) -> KeyBounds<'_, ScalarKey> {
    use Bound::{Excluded, Included};

    // The enum order puts every number between true and the empty string.
    // The empty string starts its own key range.
    static EMPTY_STRING: ScalarKey = ScalarKey::String(String::new());
    let (first, last) = match key {
        ScalarKey::Bool(_) => (
            Included(&ScalarKey::Bool(false)),
            Included(&ScalarKey::Bool(true)),
        ),
        ScalarKey::Number(_) => (Excluded(&ScalarKey::Bool(true)), Excluded(&EMPTY_STRING)),
        ScalarKey::String(_) => (Included(&EMPTY_STRING), Excluded(&ScalarKey::EmptyArray)),
        _ => unreachable!("range requires an ordered scalar"),
    };
    match comparison {
        Comparison::Lt => (first, Excluded(key)),
        Comparison::Le => (first, Included(key)),
        Comparison::Gt => (Excluded(key), last),
        Comparison::Ge => (Included(key), last),
        _ => unreachable!("range access requires a range comparison"),
    }
}

fn field_key_bytes(key: &ScalarKey) -> u64 {
    // Count one byte for the variant and the logical bytes of its payload.
    1 + match key {
        ScalarKey::Bool(_) => 1,
        ScalarKey::Number(number) => number.payload_bytes(),
        ScalarKey::String(text) => text.len() as u64,
        _ => 0,
    }
}

#[cfg(test)]
#[path = "field.test.rs"]
mod tests;
