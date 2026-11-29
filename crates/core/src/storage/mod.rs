//! Collection-wide index backends and the per-segment dictionaries they use.

pub(crate) mod bigram;
mod build;
mod field;
mod index_backend;
#[cfg(feature = "file-ingestion")]
mod projection;
mod text;
mod walk;
#[cfg(feature = "file-ingestion")]
pub(crate) use projection::Projection;

pub(crate) use build::{SegmentBuilder, SegmentIndexes};
pub(crate) use index_backend::{Check, IndexBackend, Prepared};

use std::{borrow::Cow, collections::BTreeMap, io, ops::Bound};

use roaring::RoaringBitmap;

/// Record slots in one segment. Index keys never contain record ordinals.
#[derive(Clone, Default)]
pub(crate) struct Slots(RoaringBitmap);

pub(crate) type SlotIter = roaring::bitmap::IntoIter;

impl Slots {
    pub(crate) fn from_sorted(slots: impl Iterator<Item = u32>) -> Self {
        Self(RoaringBitmap::from_sorted_iter(slots).expect("bigram slots must increase"))
    }

    pub(crate) fn all(count: u32) -> Self {
        let mut slots = RoaringBitmap::new();
        slots.insert_range(0..count);
        Self(slots)
    }

    pub(crate) fn serialized_bytes(&self) -> u64 {
        self.0.serialized_size() as u64
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn contains(&self, slot: u32) -> bool {
        self.0.contains(slot)
    }

    pub(crate) fn len(&self) -> u64 {
        self.0.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn intersect(&mut self, other: &Self) {
        self.0 &= &other.0;
    }

    pub(crate) fn union(&mut self, other: &Self) {
        self.0 |= &other.0;
    }

    pub(crate) fn subtract(&mut self, other: &Self) {
        self.0 -= &other.0;
    }

    pub(crate) fn into_iter(self) -> SlotIter {
        self.0.into_iter()
    }

    pub(crate) fn insert(&mut self, slot: u32) {
        self.0.insert(slot);
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.0.iter()
    }
}

pub(crate) type KeyBounds<'key, Key> = (Bound<&'key Key>, Bound<&'key Key>);
pub(crate) type Cursor<'store, Key> =
    Box<dyn DoubleEndedIterator<Item = io::Result<Posting<'store, Key>>> + 'store>;

/// One ordered key and its posting. The backend can borrow or decode an entry.
pub(crate) struct Posting<'store, Key: Clone> {
    pub(crate) key: Cow<'store, Key>,
    pub(crate) slots: Cow<'store, Slots>,
}

pub(crate) trait Store<Key: Clone>: Send + Sync {
    /// Return whether the key already had a posting.
    fn insert(&mut self, key: Key, slot: u32) -> io::Result<bool>;

    fn insert_existing(&mut self, key: &Key, slot: u32) -> io::Result<bool>;

    fn get(&self, key: &Key) -> io::Result<Option<Cow<'_, Slots>>>;
    fn range(&self, bounds: KeyBounds<'_, Key>) -> io::Result<Cursor<'_, Key>>;
}

/// A per-segment ordered dictionary and its compressed postings.
struct Memory<Key>(BTreeMap<Key, Slots>);

impl<Key: Clone + Ord + Send + Sync> Store<Key> for Memory<Key> {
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

    fn range(&self, bounds: KeyBounds<'_, Key>) -> io::Result<Cursor<'_, Key>> {
        Ok(Box::new(self.0.range(bounds).map(|(key, slots)| {
            Ok(Posting {
                key: Cow::Borrowed(key),
                slots: Cow::Borrowed(slots),
            })
        })))
    }
}

/// Point reads and inventory traversal over finalized bigram postings.
pub(crate) trait GramDictionary: Send + Sync {
    fn merge(&mut self, key: u16, slots: Slots);
    fn posting(&self, key: u16) -> Option<&Slots>;
    fn visit(&self, emit: &mut dyn FnMut(u16, &Slots));
}

impl GramDictionary for BTreeMap<u16, Slots> {
    fn merge(&mut self, key: u16, slots: Slots) {
        match self.entry(key) {
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                entry.get_mut().union(&slots)
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(slots);
            }
        }
    }

    fn posting(&self, key: u16) -> Option<&Slots> {
        self.get(&key)
    }

    fn visit(&self, emit: &mut dyn FnMut(u16, &Slots)) {
        for (&key, slots) in self {
            emit(key, slots);
        }
    }
}

/// Select the physical read and write implementation at construction.
#[derive(Clone, Copy, Debug)]
pub(crate) enum DictionaryBackend {
    Memory,
    #[cfg(test)]
    Sorted,
}

impl DictionaryBackend {
    /// Build the dictionary directly from the first ordered batch.
    pub(crate) fn gram_dictionary(
        self,
        entries: impl Iterator<Item = (u16, Slots)>,
    ) -> Box<dyn GramDictionary> {
        match self {
            Self::Memory => Box::new(entries.collect::<BTreeMap<_, _>>()),
            #[cfg(test)]
            Self::Sorted => Box::new(tests::Sorted(entries.collect())),
        }
    }

    pub(crate) fn create<Key: Clone + Ord + Send + Sync + 'static>(self) -> Box<dyn Store<Key>> {
        match self {
            Self::Memory => Box::new(Memory(BTreeMap::new())),
            #[cfg(test)]
            Self::Sorted => Box::new(tests::Sorted(Vec::new())),
        }
    }
}

#[cfg(test)]
#[path = "storage.test.rs"]
mod tests;
