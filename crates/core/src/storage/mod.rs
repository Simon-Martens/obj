//! Collection-wide index backends and the per-segment dictionaries they use.

mod backend;
pub(crate) mod bigram;
#[cfg(feature = "file-ingestion")]
pub(crate) use build::SegmentCheckpoint;
mod build;
pub(crate) mod field;
pub(crate) mod flat;
pub(crate) mod packed;
pub(crate) mod paths;
pub(crate) mod relations;
#[cfg(feature = "file-ingestion")]
pub(crate) mod repack;
mod slots;
mod text;
mod walk;
#[cfg(feature = "file-ingestion")]
pub(crate) use field::FieldSegment;

#[cfg(test)]
pub(crate) use backend::TestTextBackend;
pub(crate) use backend::{Backend, Prepared};
pub(crate) use build::{SegmentBuilder, SegmentIndexes};

use std::{borrow::Cow, collections::BTreeMap, io, ops::Bound, sync::Arc};

use crate::model::ScalarKey;
pub(crate) use slots::{SlotIter, Slots};

pub(crate) type KeyBounds<'key, Key> = (Bound<&'key Key>, Bound<&'key Key>);

/// Validated scalar key interval derived from top-level conjunctive filters on a sort index.
///
/// `Range` always satisfies `BTreeMap::range` preconditions (never inverted, never equal excluded).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum SortBounds {
    #[default]
    Unbounded,
    Range {
        low: Bound<ScalarKey>,
        high: Bound<ScalarKey>,
    },
    Empty,
}

impl SortBounds {
    /// Construct validated bounds, collapsing inverted or empty intervals to `Empty`.
    pub(crate) fn from_range(low: Bound<ScalarKey>, high: Bound<ScalarKey>) -> Self {
        if !bounds_non_empty(&low, &high) {
            return Self::Empty;
        }
        if matches!((&low, &high), (Bound::Unbounded, Bound::Unbounded)) {
            return Self::Unbounded;
        }
        Self::Range { low, high }
    }

    /// Return the tightest interval containing keys present in both `self` and `other`.
    pub(crate) fn intersect(self, other: Self) -> Self {
        match (self, other) {
            (Self::Empty, _) | (_, Self::Empty) => Self::Empty,
            (Self::Unbounded, other) | (other, Self::Unbounded) => other,
            (Self::Range { low: l1, high: h1 }, Self::Range { low: l2, high: h2 }) => {
                Self::from_range(max_lower(l1, l2), min_upper(h1, h2))
            }
        }
    }

    /// Return the smallest single interval covering all intervals in `ranges`.
    pub(crate) fn convex_hull(ranges: &[(Bound<ScalarKey>, Bound<ScalarKey>)]) -> Self {
        let mut iter = ranges.iter().filter(|(l, h)| bounds_non_empty(l, h));
        let Some((first_low, first_high)) = iter.next() else {
            return Self::Empty;
        };
        let mut low = first_low.clone();
        let mut high = first_high.clone();
        for (l, h) in iter {
            low = min_lower(low, l.clone());
            high = max_upper(high, h.clone());
        }
        Self::from_range(low, high)
    }

    /// Borrow bounds for `Store::range`. Returns `None` when the interval is `Empty`.
    pub(crate) fn as_key_bounds(&self) -> Option<KeyBounds<'_, ScalarKey>> {
        match self {
            Self::Unbounded => Some((Bound::Unbounded, Bound::Unbounded)),
            Self::Range { low, high } => {
                debug_assert!(bounds_non_empty(low, high));
                Some((low.as_ref(), high.as_ref()))
            }
            Self::Empty => None,
        }
    }
}

fn bounds_non_empty(low: &Bound<ScalarKey>, high: &Bound<ScalarKey>) -> bool {
    match (low, high) {
        (Bound::Unbounded, _) | (_, Bound::Unbounded) => true,
        (Bound::Included(a), Bound::Included(b)) => a <= b,
        (Bound::Included(a), Bound::Excluded(b))
        | (Bound::Excluded(a), Bound::Included(b))
        | (Bound::Excluded(a), Bound::Excluded(b)) => a < b,
    }
}

fn max_lower(a: Bound<ScalarKey>, b: Bound<ScalarKey>) -> Bound<ScalarKey> {
    match (a, b) {
        (Bound::Unbounded, other) | (other, Bound::Unbounded) => other,
        (Bound::Included(x), Bound::Included(y)) => Bound::Included(if x >= y { x } else { y }),
        (Bound::Excluded(x), Bound::Excluded(y)) => Bound::Excluded(if x >= y { x } else { y }),
        (Bound::Included(x), Bound::Excluded(y)) => {
            if x > y {
                Bound::Included(x)
            } else {
                Bound::Excluded(y)
            }
        }
        (Bound::Excluded(x), Bound::Included(y)) => {
            if y > x {
                Bound::Included(y)
            } else {
                Bound::Excluded(x)
            }
        }
    }
}

fn min_upper(a: Bound<ScalarKey>, b: Bound<ScalarKey>) -> Bound<ScalarKey> {
    match (a, b) {
        (Bound::Unbounded, other) | (other, Bound::Unbounded) => other,
        (Bound::Included(x), Bound::Included(y)) => Bound::Included(if x <= y { x } else { y }),
        (Bound::Excluded(x), Bound::Excluded(y)) => Bound::Excluded(if x <= y { x } else { y }),
        (Bound::Included(x), Bound::Excluded(y)) => {
            if x < y {
                Bound::Included(x)
            } else {
                Bound::Excluded(y)
            }
        }
        (Bound::Excluded(x), Bound::Included(y)) => {
            if y < x {
                Bound::Included(y)
            } else {
                Bound::Excluded(x)
            }
        }
    }
}

fn min_lower(a: Bound<ScalarKey>, b: Bound<ScalarKey>) -> Bound<ScalarKey> {
    match (a, b) {
        (Bound::Unbounded, _) | (_, Bound::Unbounded) => Bound::Unbounded,
        (Bound::Included(x), Bound::Included(y)) => Bound::Included(if x <= y { x } else { y }),
        (Bound::Excluded(x), Bound::Excluded(y)) => Bound::Excluded(if x <= y { x } else { y }),
        (Bound::Included(x), Bound::Excluded(y)) => {
            if x <= y {
                Bound::Included(x)
            } else {
                Bound::Excluded(y)
            }
        }
        (Bound::Excluded(x), Bound::Included(y)) => {
            if y <= x {
                Bound::Included(y)
            } else {
                Bound::Excluded(x)
            }
        }
    }
}

fn max_upper(a: Bound<ScalarKey>, b: Bound<ScalarKey>) -> Bound<ScalarKey> {
    match (a, b) {
        (Bound::Unbounded, _) | (_, Bound::Unbounded) => Bound::Unbounded,
        (Bound::Included(x), Bound::Included(y)) => Bound::Included(if x >= y { x } else { y }),
        (Bound::Excluded(x), Bound::Excluded(y)) => Bound::Excluded(if x >= y { x } else { y }),
        (Bound::Included(x), Bound::Excluded(y)) => {
            if x >= y {
                Bound::Included(x)
            } else {
                Bound::Excluded(y)
            }
        }
        (Bound::Excluded(x), Bound::Included(y)) => {
            if y >= x {
                Bound::Included(y)
            } else {
                Bound::Excluded(x)
            }
        }
    }
}

/// Ordered posting cursor over one segment dictionary.
pub(crate) enum Cursor<'store, Key: Clone = ScalarKey> {
    Memory(std::collections::btree_map::Range<'store, Key, Slots>),
    Flat(flat::FlatCursor<'store>),
    #[cfg(test)]
    Sorted(std::slice::Iter<'store, (Key, Slots)>),
    #[cfg(test)]
    Counting {
        inner: std::collections::btree_map::Range<'store, Key, Slots>,
        visited: &'store std::sync::atomic::AtomicUsize,
    },
}

/// One ordered key and its posting. The backend can borrow or decode an entry.
pub(crate) struct Posting<'store, Key: Clone = ScalarKey> {
    pub(crate) key: Cow<'store, Key>,
    pub(crate) slots: Cow<'store, Slots>,
}

impl<'store> Cursor<'store, ScalarKey> {
    /// Advance to a dictionary key whose posting intersects the remaining query hits.
    pub(crate) fn next_matching(
        &mut self,
        reverse: bool,
        hits: &Slots,
    ) -> io::Result<Option<(Cow<'store, ScalarKey>, Slots)>> {
        if let Self::Flat(iter) = self {
            return Ok(iter.next_matching(reverse, hits));
        }
        while let Some(entry) = self.advance(reverse).transpose()? {
            let slots = hits.intersected_with(entry.slots.as_ref());
            if !slots.is_empty() {
                return Ok(Some((entry.key, slots)));
            }
        }
        Ok(None)
    }

    fn advance(&mut self, reverse: bool) -> Option<io::Result<Posting<'store, ScalarKey>>> {
        let (key, slots) = match self {
            Self::Memory(iter) => {
                if reverse {
                    iter.next_back()
                } else {
                    iter.next()
                }?
            }
            Self::Flat(iter) => {
                let entry = if reverse {
                    iter.next_back()
                } else {
                    iter.next()
                }?;
                assert!(!entry.slots.is_empty());
                return Some(Ok(entry));
            }
            #[cfg(test)]
            Self::Sorted(iter) => {
                let (key, slots) = if reverse {
                    iter.next_back()
                } else {
                    iter.next()
                }?;
                return Some(Ok(Posting {
                    key: Cow::Owned(key.clone()),
                    slots: Cow::Owned(slots.clone()),
                }));
            }
            #[cfg(test)]
            Self::Counting { inner, visited } => {
                let entry = if reverse {
                    inner.next_back()
                } else {
                    inner.next()
                }?;
                visited.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                entry
            }
        };
        assert!(!slots.is_empty());
        Some(Ok(Posting {
            key: Cow::Borrowed(key),
            slots: Cow::Borrowed(slots),
        }))
    }
}

impl<'store> Iterator for Cursor<'store, ScalarKey> {
    type Item = io::Result<Posting<'store, ScalarKey>>;

    fn next(&mut self) -> Option<Self::Item> {
        self.advance(false)
    }
}

impl DoubleEndedIterator for Cursor<'_, ScalarKey> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.advance(true)
    }
}

/// Per-segment ordered posting dictionary. Wrapped in `Arc<Store<Key>>` so
/// sealed segments share ownership with snapshots and remain a thin pointer
/// for future atomic swaps to disk-backed variants.
pub(crate) enum Store<Key = ScalarKey> {
    Memory(Memory<Key>),
    Flat(flat::FlatFieldStore),
    #[cfg(test)]
    Sorted(tests::Sorted<Key>),
    #[cfg(test)]
    Failing(&'static str),
    #[cfg(test)]
    Counting {
        inner: Memory<Key>,
        visited: std::sync::atomic::AtomicUsize,
    },
}

const _: () = {
    assert!(size_of::<Arc<Store>>() == size_of::<usize>());
    assert!(size_of::<Arc<Store<ScalarKey>>>() == size_of::<usize>());
};

/// A per-segment ordered dictionary and its compressed postings.
pub(crate) struct Memory<Key>(BTreeMap<Key, Slots>);

impl<Key: Ord> Memory<Key> {
    fn insert(&mut self, key: Key, slot: u32) -> io::Result<bool> {
        use std::collections::btree_map::Entry;
        match self.0.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(Slots::default()).insert(slot);
                Ok(false)
            }
            Entry::Occupied(mut entry) => {
                entry.get_mut().insert(slot);
                Ok(true)
            }
        }
    }

    fn insert_existing(&mut self, key: &Key, slot: u32) -> io::Result<bool> {
        if let Some(slots) = self.0.get_mut(key) {
            slots.insert(slot);
            return Ok(true);
        }
        Ok(false)
    }

    fn get(&self, key: &Key) -> io::Result<Option<Cow<'_, Slots>>> {
        Ok(self.0.get(key).map(Cow::Borrowed))
    }

    fn range(
        &self,
        bounds: KeyBounds<'_, Key>,
    ) -> std::collections::btree_map::Range<'_, Key, Slots> {
        self.0.range(bounds)
    }
}

impl Store<ScalarKey> {
    /// Remove direct slots `>= start_slot` and element slots `>= element_base + start_slot`
    /// from an in-memory BTree store during per-file rollback.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn rollback_slots(&mut self, start_slot: u32, element_base: u32) {
        let Self::Memory(inner) = self else {
            return;
        };
        if start_slot == 0 {
            inner.0.clear();
            return;
        }
        inner.0.retain(|_, slots| {
            let mut kept = slots.window(0..start_slot, 0);
            let elem = slots.window(element_base..element_base + start_slot, element_base);
            if !elem.is_empty() {
                kept.union(&elem);
            }
            *slots = kept;
            !slots.is_empty()
        });
    }

    pub(crate) fn insert(&mut self, key: ScalarKey, slot: u32) -> io::Result<bool> {
        match self {
            Self::Memory(inner) => inner.insert(key, slot),
            Self::Flat(_) => unreachable!("flat store is immutable once sealed"),
            #[cfg(test)]
            Self::Counting { inner, .. } => inner.insert(key, slot),
            #[cfg(test)]
            Self::Sorted(inner) => inner.insert(key, slot),
            #[cfg(test)]
            Self::Failing(_) => unreachable!("failing test store is read-only"),
        }
    }

    pub(crate) fn insert_existing(&mut self, key: &ScalarKey, slot: u32) -> io::Result<bool> {
        match self {
            Self::Memory(inner) => inner.insert_existing(key, slot),
            Self::Flat(_) => unreachable!("flat store is immutable once sealed"),
            #[cfg(test)]
            Self::Counting { inner, .. } => inner.insert_existing(key, slot),
            #[cfg(test)]
            Self::Sorted(inner) => inner.insert_existing(key, slot),
            #[cfg(test)]
            Self::Failing(_) => unreachable!("failing test store is read-only"),
        }
    }

    /// Borrow the flat field store directly, or convert an in-memory `BTreeMap` store on save.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn as_flat_store(&self, record_count: u32) -> Cow<'_, flat::FlatFieldStore> {
        match self {
            Self::Flat(store) => Cow::Borrowed(store),
            Self::Memory(inner) => Cow::Owned(flat::FlatFieldStore::from_memory_map(
                &inner.0,
                record_count,
            )),
            #[cfg(test)]
            Self::Counting { inner, .. } => Cow::Owned(flat::FlatFieldStore::from_memory_map(
                &inner.0,
                record_count,
            )),
            #[cfg(test)]
            Self::Sorted(_) | Self::Failing(_) => {
                unreachable!("test-only store backend cannot be persisted")
            }
        }
    }

    pub(crate) fn get(&self, key: &ScalarKey) -> io::Result<Option<Cow<'_, Slots>>> {
        match self {
            Self::Memory(inner) => inner.get(key),
            Self::Flat(inner) => Ok(inner.get(key).map(Cow::Owned)),
            #[cfg(test)]
            Self::Counting { inner, .. } => inner.get(key),
            #[cfg(test)]
            Self::Sorted(inner) => inner.get(key),
            #[cfg(test)]
            Self::Failing(message) => Err(io::Error::other(*message)),
        }
    }

    pub(crate) fn range(
        &self,
        bounds: KeyBounds<'_, ScalarKey>,
    ) -> io::Result<Cursor<'_, ScalarKey>> {
        Ok(match self {
            Self::Memory(inner) => Cursor::Memory(inner.range(bounds)),
            Self::Flat(inner) => Cursor::Flat(inner.range(bounds)),
            #[cfg(test)]
            Self::Counting { inner, visited } => Cursor::Counting {
                inner: inner.range(bounds),
                visited,
            },
            #[cfg(test)]
            Self::Sorted(inner) => Cursor::Sorted(inner.range(bounds)),
            #[cfg(test)]
            Self::Failing(message) => return Err(io::Error::other(*message)),
        })
    }

    #[cfg(test)]
    pub(crate) fn counting() -> Self {
        Self::Counting {
            inner: Memory(BTreeMap::new()),
            visited: Default::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn take_visits(&self) -> usize {
        let Self::Counting { visited, .. } = self else {
            unreachable!("expected counting store")
        };
        visited.swap(0, std::sync::atomic::Ordering::Relaxed)
    }
}

/// Select the physical read and write implementation at construction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DictionaryBackend {
    Memory,
    Flat,
    #[cfg(test)]
    Sorted,
}

impl DictionaryBackend {
    /// Map the public `FieldBackend` setting to the internal dictionary implementation.
    pub(crate) fn from_field_backend(backend: crate::FieldBackend) -> Self {
        let selected = match backend {
            crate::FieldBackend::Flat => Self::Flat,
            crate::FieldBackend::BTree => Self::Memory,
        };
        assert_eq!(selected == Self::Flat, backend == crate::FieldBackend::Flat);
        assert_eq!(
            selected == Self::Memory,
            backend == crate::FieldBackend::BTree
        );
        selected
    }

    pub(crate) fn create(self) -> Arc<Store<ScalarKey>> {
        let store = match self {
            Self::Memory => Arc::new(Store::Memory(Memory(BTreeMap::new()))),
            Self::Flat => Arc::new(Store::Flat(flat::FlatFieldStore::empty())),
            #[cfg(test)]
            Self::Sorted => Arc::new(Store::Sorted(tests::Sorted(Vec::new()))),
        };
        assert_eq!(Arc::strong_count(&store), 1);
        assert_eq!(matches!(*store, Store::Flat(_)), self == Self::Flat);
        store
    }
}

#[cfg(test)]
#[path = "storage.test.rs"]
mod tests;
