//! Collection-wide index backends and the per-segment dictionaries they use.

pub(crate) mod bigram;
mod build;
mod field;
mod index_backend;
mod packed;
#[cfg(feature = "file-ingestion")]
mod projection;
mod slots;
mod text;
mod walk;
#[cfg(feature = "file-ingestion")]
pub(crate) use projection::Projection;

pub(crate) use build::{SegmentBuilder, SegmentIndexes};
pub(crate) use index_backend::{Check, IndexBackend, Prepared};

use std::{borrow::Cow, collections::BTreeMap, io, ops::Bound, sync::Arc};

pub(crate) use slots::{SlotIter, Slots};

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

/// Select the physical read and write implementation at construction.
#[derive(Clone, Copy, Debug)]
pub(crate) enum DictionaryBackend {
    Memory,
    #[cfg(test)]
    Sorted,
}

impl DictionaryBackend {
    pub(crate) fn create<Key: Clone + Ord + Send + Sync + 'static>(self) -> Arc<dyn Store<Key>> {
        match self {
            Self::Memory => Arc::new(Memory(BTreeMap::new())),
            #[cfg(test)]
            Self::Sorted => Arc::new(tests::Sorted(Vec::new())),
        }
    }
}

#[cfg(test)]
#[path = "storage.test.rs"]
mod tests;
