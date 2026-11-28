//! Segment dictionary operations. The resident backend stores Roaring postings.

use std::{borrow::Cow, collections::BTreeMap, io, ops::Bound};

use roaring::RoaringBitmap;

/// Record slots in one segment. Index keys never contain record ordinals.
#[derive(Clone, Default)]
pub(crate) struct Slots(RoaringBitmap);

impl Slots {
    pub(crate) fn insert(&mut self, slot: u32) {
        self.0.insert(slot);
    }

    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.0.iter()
    }
}

pub(crate) type KeyBounds<'key, Key> = (Bound<&'key Key>, Bound<&'key Key>);
pub(crate) type Cursor<'store, Key> =
    Box<dyn DoubleEndedIterator<Item = io::Result<Posting<'store, Key>>> + 'store>;

/// One ordered key and its posting. The backend can borrow or decode an entry.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct Posting<'store, Key: Clone> {
    pub(crate) key: Cow<'store, Key>,
    pub(crate) slots: Cow<'store, Slots>,
}

pub(crate) trait Store<Key: Clone> {
    fn insert(&mut self, key: Key, slot: u32) -> io::Result<()>;

    // Both reads are wired into query execution after this build checkpoint.
    #[allow(dead_code)]
    fn get(&self, key: &Key) -> io::Result<Option<Cow<'_, Slots>>>;
    #[allow(dead_code)]
    fn range(&self, bounds: KeyBounds<'_, Key>) -> io::Result<Cursor<'_, Key>>;
}

/// A per-segment ordered dictionary and its compressed postings.
struct Memory<Key>(BTreeMap<Key, Slots>);

impl<Key: Clone + Ord> Store<Key> for Memory<Key> {
    fn insert(&mut self, key: Key, slot: u32) -> io::Result<()> {
        self.0.entry(key).or_default().insert(slot);
        Ok(())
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
pub(crate) enum Backend {
    Memory,
    #[cfg(test)]
    Sorted,
}

impl Backend {
    pub(crate) fn create<Key: Clone + Ord + 'static>(self) -> Box<dyn Store<Key>> {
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
