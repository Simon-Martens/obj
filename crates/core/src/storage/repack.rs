//! Rebase already indexed slot intervals when workers share a final segment.
use super::{
    FieldSegment, Memory, SegmentIndexes, Slots, Store,
    bigram::{BigramIndex, GramColumn, SlotBlock},
    flat::FlatFieldStore,
    packed::{Column, Packed, PackedBuilder, PackedKey},
    slots::window_words,
};
use crate::{BuildOptions, Error, FieldBackend, FtsBackend};
use std::{
    collections::BTreeMap,
    ops::{Bound::Unbounded, Range},
    sync::Arc,
};

/// A contiguous run of records from a worker's sealed segment.
pub(crate) struct IndexSlice {
    pub(crate) index: SegmentIndexes,
    pub(crate) range: Range<u32>,
}

fn append<K: Ord>(
    target: &mut BTreeMap<K, Slots>,
    key: K,
    slots: &Slots,
    range: &Range<u32>,
    base: u32,
) {
    let shifted = slots.window(range.clone(), base);
    if !shifted.is_empty() {
        target
            .entry(key)
            .and_modify(|previous| previous.union(&shifted))
            .or_insert(shifted);
    }
}

/// Sorted nonempty words per posting avoid repeatedly copying the preceding worker tails.
#[derive(Default)]
struct Channel<K: PackedKey> {
    columns: std::collections::HashMap<K, Vec<SlotBlock<K>>>,
}

impl<K: PackedKey + std::hash::Hash> Channel<K> {
    fn append(&mut self, key: K, source: GramColumn<'_>, range: &Range<u32>, base: u32) {
        let blocks = self.columns.entry(key).or_default();
        let mut push_word = |first_slot: u32, bits: u64| {
            if bits == 0 {
                return;
            }
            if let Some(last) = blocks.last_mut()
                && last.first_slot == first_slot
            {
                last.bits |= bits;
            } else {
                blocks.push(SlotBlock {
                    key,
                    first_slot,
                    bits,
                });
            }
        };
        let mut push_slot = |slot| {
            if range.contains(&slot) {
                let dest = base + (slot - range.start);
                push_word(dest & !63, 1 << (dest % 64));
            }
        };
        match source {
            GramColumn::Packed(Column::Dense(bytes)) => {
                let words = bytes.as_chunks::<8>().0;
                window_words(
                    range,
                    base,
                    words.len(),
                    |i| u64::from_le_bytes(words[i]),
                    push_word,
                );
            }
            GramColumn::BTree(Slots::Dense { words, .. }) => {
                window_words(range, base, words.len(), |i| words[i], push_word)
            }
            GramColumn::Packed(Column::Sparse(bytes)) => super::packed::positions(bytes)
                .take_while(|&s| s < range.end)
                .for_each(push_slot),
            GramColumn::BTree(slots) => slots
                .iter()
                .take_while(|&s| s < range.end)
                .for_each(&mut push_slot),
        }
    }

    fn packed(self, count: u32) -> Packed<K> {
        let mut columns: Vec<_> = self.columns.into_iter().collect();
        columns.sort_unstable_by_key(|(key, _)| *key);
        let mut builder = PackedBuilder::new(count);
        for (_, blocks) in columns {
            if !blocks.is_empty() {
                builder.push(&blocks);
            }
        }
        builder.seal()
    }
    fn memory(self) -> BTreeMap<K, Slots> {
        self.columns
            .into_iter()
            .filter(|(_, blocks)| !blocks.is_empty())
            .map(|(key, blocks)| {
                (
                    key,
                    Slots::from_sorted(blocks.iter().flat_map(SlotBlock::slots)),
                )
            })
            .collect()
    }
}

/// Recover the flat staging cost of each distinct stored field membership during compaction.
pub(crate) fn field_costs(
    index: &SegmentIndexes,
    backend: FieldBackend,
) -> Result<Vec<usize>, Error> {
    let mut costs = vec![0; index.count as usize];
    if backend == FieldBackend::Flat {
        let mut bytes = Vec::new();
        for field in index.fields_slice() {
            for posting in field.store_ref().range((Unbounded, Unbounded))? {
                let posting = posting?;
                bytes.clear();
                super::flat::encode_key(&posting.key, &mut bytes);
                let cost = bytes.len() + size_of::<(u32, u32, u32)>();
                for slot in posting.slots.iter() {
                    costs[slot as usize] += cost;
                }
            }
        }
    }
    Ok(costs)
}

pub(crate) fn repack(
    parts: Vec<IndexSlice>,
    count: u32,
    options: BuildOptions,
    workers: usize,
) -> Result<SegmentIndexes, Error> {
    assert!(!parts.is_empty() && count > 0);
    if parts.len() == 1 && parts[0].range == (0..parts[0].index.count) {
        return Ok(parts.into_iter().next().unwrap().index);
    }
    let (fields, text) = if parts[0].index.text_ref().is_some() {
        join(
            workers,
            |_| repack_fields(&parts, options.field_backend),
            |n| repack_text(&parts, count, options.fts_backend, n),
        )
    } else {
        return Ok(SegmentIndexes::from_persisted(
            count,
            repack_fields(&parts, options.field_backend)?,
            None,
        ));
    };
    Ok(SegmentIndexes::from_persisted(
        count,
        fields?,
        Some(Arc::new(text)),
    ))
}

/// Divide idle workers among independent dictionaries in a small set of destination segments.
fn join<A: Send, B>(
    workers: usize,
    left: impl FnOnce(usize) -> A + Send,
    right: impl FnOnce(usize) -> B,
) -> (A, B) {
    if workers < 2 {
        return (left(1), right(1));
    }
    std::thread::scope(|scope| {
        let handle = scope.spawn(move || left(workers / 2));
        let b = right(workers - workers / 2);
        (
            handle.join().expect("dictionary packing worker panicked"),
            b,
        )
    })
}

fn slices(parts: &[IndexSlice]) -> impl Iterator<Item = (&SegmentIndexes, &Range<u32>, u32)> {
    parts.iter().scan(0, |base, part| {
        assert!(part.range.start < part.range.end && part.range.end <= part.index.count);
        let start = *base;
        *base += part.range.end - part.range.start;
        Some((&part.index, &part.range, start))
    })
}

fn repack_fields(parts: &[IndexSlice], backend: FieldBackend) -> Result<Vec<FieldSegment>, Error> {
    let mut fields: Vec<_> = (0..parts[0].index.fields.len())
        .map(|_| (BTreeMap::new(), 1u8))
        .collect();
    for (index, range, base) in slices(parts) {
        for ((target, flags), field) in fields.iter_mut().zip(index.fields_slice()) {
            let source = field.flags_byte();
            *flags = (*flags & source & 1) | ((*flags | source) & 6);
            for posting in field.store_ref().range((Unbounded, Unbounded))? {
                let posting = posting?;
                append(
                    target,
                    posting.key.into_owned(),
                    posting.slots.as_ref(),
                    range,
                    base,
                );
            }
        }
    }
    Ok(fields
        .into_iter()
        .map(|(map, flags)| {
            let store = match backend {
                FieldBackend::Flat => Store::Flat(FlatFieldStore::from_memory_map(&map)),
                FieldBackend::BTree => Store::Memory(Memory(map)),
            };
            FieldSegment::from_store(store, flags)
        })
        .collect())
}

fn repack_text(
    parts: &[IndexSlice],
    count: u32,
    backend: FtsBackend,
    workers: usize,
) -> BigramIndex {
    let pairs = |skip| {
        let mut channel = Channel::default();
        for (index, range, base) in slices(parts) {
            index
                .text_ref()
                .unwrap()
                .visit_pairs(skip, |key, col| channel.append(key, col, range, base));
        }
        channel
    };
    let codepoints = || {
        let mut channel = Channel::default();
        for (index, range, base) in slices(parts) {
            index
                .text_ref()
                .unwrap()
                .visit_codepoints(|key, col| channel.append(key, col, range, base));
        }
        channel
    };
    match backend {
        FtsBackend::BTree => {
            let (adjacent, (skip_one, codepoints)) = join(
                workers,
                |_| pairs(false).memory(),
                |n| join(n, |_| pairs(true).memory(), |_| codepoints().memory()),
            );
            BigramIndex::BTree {
                adjacent,
                skip_one,
                codepoints,
            }
        }
        FtsBackend::Packed => {
            let (adjacent, (skip_one, codepoints)) = join(
                workers,
                |_| pairs(false).packed(count),
                |n| {
                    join(
                        n,
                        |_| pairs(true).packed(count),
                        |_| codepoints().packed(count),
                    )
                },
            );
            BigramIndex::from_packed(adjacent, skip_one, codepoints)
        }
    }
}
