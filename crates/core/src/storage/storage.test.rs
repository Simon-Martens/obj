use std::{borrow::Cow, io, ops::Bound};

use super::{Cursor, DictionaryBackend, GramDictionary, KeyBounds, Posting, Slots, Store};

/// A sorted vector backend that returns owned read results.
pub(super) struct Sorted<Key>(pub(super) Vec<(Key, Slots)>);

impl GramDictionary for Sorted<u64> {
    fn merge(&mut self, key: u64, slots: Slots) {
        match self.0.binary_search_by_key(&key, |(key, _)| *key) {
            Ok(index) => self.0[index].1.union(&slots),
            Err(index) => self.0.insert(index, (key, slots)),
        }
    }

    fn posting(&self, key: u64) -> Option<&Slots> {
        let index = self.0.binary_search_by_key(&key, |(key, _)| *key).ok()?;
        Some(&self.0[index].1)
    }

    fn visit(&self, emit: &mut dyn FnMut(u64, &Slots)) {
        for (key, slots) in &self.0 {
            emit(*key, slots);
        }
    }
}

impl<Key: Clone + Ord + Send + Sync> Store<Key> for Sorted<Key> {
    fn insert(&mut self, key: Key, slot: u32) -> io::Result<bool> {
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

    fn insert_existing(&mut self, key: &Key, slot: u32) -> io::Result<bool> {
        if let Ok(i) = self.0.binary_search_by(|(candidate, _)| candidate.cmp(key)) {
            self.0[i].1.insert(slot);
            return Ok(true);
        }
        Ok(false)
    }

    fn get(&self, key: &Key) -> io::Result<Option<Cow<'_, Slots>>> {
        Ok(self
            .0
            .binary_search_by(|(candidate, _)| candidate.cmp(key))
            .ok()
            .map(|index| Cow::Owned(self.0[index].1.clone())))
    }

    fn range(&self, (low, high): KeyBounds<'_, Key>) -> io::Result<Cursor<'_, Key>> {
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
        Ok(Box::new(self.0[start..end].iter().map(|(key, slots)| {
            Ok(Posting {
                key: Cow::Owned(key.clone()),
                slots: Cow::Owned(slots.clone()),
            })
        })))
    }
}

#[test]
fn both_backends_support_point_reads_and_bidirectional_ranges() {
    use Bound::{Excluded, Included, Unbounded};
    for backend in [DictionaryBackend::Memory, DictionaryBackend::Sorted] {
        let mut store = backend.create::<u32>();
        for (key, slot) in [(30, 4), (10, 2), (20, 1), (10, 0), (10, 2), (40, 3)] {
            store.insert(key, slot).unwrap();
        }

        assert!(store.get(&9).unwrap().is_none());
        let posting = store.get(&10).unwrap().unwrap();
        assert!(posting.iter().eq([0, 2]));
        let mut range = store.range((Excluded(&10), Included(&30))).unwrap();
        assert_eq!(*range.next_back().unwrap().unwrap().key, 30);
        let entry = range.next().unwrap().unwrap();
        assert_eq!(*entry.key, 20);
        assert!(entry.slots.iter().eq([1]));
        assert!(range.next().is_none());

        let range = store.range((Unbounded, Excluded(&10))).unwrap();
        assert_eq!(range.count(), 0);
    }
}
