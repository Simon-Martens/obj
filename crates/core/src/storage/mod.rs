//! Collection-wide index backends and the per-segment dictionaries they use.

mod backend;
pub(crate) mod bigram;
mod build;
mod field;
mod packed;
#[cfg(feature = "file-ingestion")]
mod projection;
mod slots;
mod text;
mod walk;
#[cfg(feature = "file-ingestion")]
pub(crate) use projection::Projection;

#[cfg(test)]
pub(crate) use backend::TestTextBackend;
pub(crate) use backend::{Backend, Prepared};
pub(crate) use build::{SegmentBuilder, SegmentIndexes};

use std::{borrow::Cow, collections::BTreeMap, io, ops::Bound, sync::Arc};

pub(crate) use slots::{SlotIter, Slots};

pub(crate) type KeyBounds<'key, Key> = (Bound<&'key Key>, Bound<&'key Key>);
/// Ordered posting cursor over one segment dictionary.
pub(crate) enum Cursor<'store, Key: Clone> {
    Memory(std::collections::btree_map::Range<'store, Key, Slots>),
    #[cfg(test)]
    Sorted(std::slice::Iter<'store, (Key, Slots)>),
    #[cfg(test)]
    Counting {
        inner: std::collections::btree_map::Range<'store, Key, Slots>,
        visited: &'store std::sync::atomic::AtomicUsize,
    },
}

/// One ordered key and its posting. The backend can borrow or decode an entry.
pub(crate) struct Posting<'store, Key: Clone> {
    pub(crate) key: Cow<'store, Key>,
    pub(crate) slots: Cow<'store, Slots>,
}

impl<'store, Key: Clone> Cursor<'store, Key> {
    fn advance(&mut self, reverse: bool) -> Option<io::Result<Posting<'store, Key>>> {
        let (key, slots) = match self {
            Self::Memory(iter) => {
                if reverse {
                    iter.next_back()
                } else {
                    iter.next()
                }?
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
        Some(Ok(Posting {
            key: Cow::Borrowed(key),
            slots: Cow::Borrowed(slots),
        }))
    }
}

impl<'store, Key: Clone> Iterator for Cursor<'store, Key> {
    type Item = io::Result<Posting<'store, Key>>;

    fn next(&mut self) -> Option<Self::Item> {
        self.advance(false)
    }
}

impl<Key: Clone> DoubleEndedIterator for Cursor<'_, Key> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.advance(true)
    }
}

/// Per-segment ordered posting dictionary. Wrapped in `Arc<Store<Key>>` so
/// sealed segments share ownership with snapshots and remain a thin pointer
/// for future atomic swaps to disk-backed variants.
pub(crate) enum Store<Key> {
    Memory(Memory<Key>),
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

const _: () = assert!(size_of::<Arc<Store<crate::model::ScalarKey>>>() == size_of::<usize>());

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

impl<Key: Clone + Ord> Store<Key> {
    pub(crate) fn insert(&mut self, key: Key, slot: u32) -> io::Result<bool> {
        match self {
            Self::Memory(inner) => inner.insert(key, slot),
            #[cfg(test)]
            Self::Counting { inner, .. } => inner.insert(key, slot),
            #[cfg(test)]
            Self::Sorted(inner) => inner.insert(key, slot),
            #[cfg(test)]
            Self::Failing(_) => unreachable!("failing test store is read-only"),
        }
    }

    pub(crate) fn insert_existing(&mut self, key: &Key, slot: u32) -> io::Result<bool> {
        match self {
            Self::Memory(inner) => inner.insert_existing(key, slot),
            #[cfg(test)]
            Self::Counting { inner, .. } => inner.insert_existing(key, slot),
            #[cfg(test)]
            Self::Sorted(inner) => inner.insert_existing(key, slot),
            #[cfg(test)]
            Self::Failing(_) => unreachable!("failing test store is read-only"),
        }
    }

    pub(crate) fn get(&self, key: &Key) -> io::Result<Option<Cow<'_, Slots>>> {
        match self {
            Self::Memory(inner) => inner.get(key),
            #[cfg(test)]
            Self::Counting { inner, .. } => inner.get(key),
            #[cfg(test)]
            Self::Sorted(inner) => inner.get(key),
            #[cfg(test)]
            Self::Failing(message) => Err(io::Error::other(*message)),
        }
    }

    pub(crate) fn range(&self, bounds: KeyBounds<'_, Key>) -> io::Result<Cursor<'_, Key>> {
        Ok(match self {
            Self::Memory(inner) => Cursor::Memory(inner.range(bounds)),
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
#[derive(Clone, Copy, Debug)]
pub(crate) enum DictionaryBackend {
    Memory,
    #[cfg(test)]
    Sorted,
}

impl DictionaryBackend {
    pub(crate) fn create<Key: Clone + Ord>(self) -> Arc<Store<Key>> {
        match self {
            Self::Memory => Arc::new(Store::Memory(Memory(BTreeMap::new()))),
            #[cfg(test)]
            Self::Sorted => Arc::new(Store::Sorted(tests::Sorted(Vec::new()))),
        }
    }
}

#[cfg(test)]
#[path = "storage.test.rs"]
mod tests;
