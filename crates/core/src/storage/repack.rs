//! Rebase already indexed slot intervals when workers share a final segment.
use super::field::ELEMENT_BASE;
use super::{
    FieldSegment, Memory, SegmentIndexes, Slots, Store,
    bigram::{BigramIndex, GramColumn, SlotBlock},
    flat::{self, FlatFieldBuilder, FlatFieldStore},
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
    assert!(range.start < range.end);
    assert!(base.checked_add(range.end - range.start).is_some());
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
    blocks: Vec<SlotBlock<K>>,
}

impl<K: PackedKey> Channel<K> {
    fn append(
        &mut self,
        key: K,
        source: GramColumn<'_>,
        range: &Range<u32>,
        base: u32,
        count: u32,
    ) {
        assert!(range.start < range.end);
        assert!(base + (range.end - range.start) <= count);
        let blocks = &mut self.blocks;
        let mut push_word = |first_slot: u32, bits: u64| {
            if bits == 0 {
                return;
            }
            assert!(first_slot.is_multiple_of(64));
            assert!(first_slot < count);
            if let Some(last) = blocks.last_mut()
                && last.key == key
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
                assert!(dest < count);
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
                .take_while(|&slot| slot < range.end)
                .for_each(push_slot),
            GramColumn::BTree(slots) => slots
                .iter()
                .take_while(|&slot| slot < range.end)
                .for_each(&mut push_slot),
        }
    }

    fn coalesce(&mut self) {
        if self.blocks.len() <= 1 {
            return;
        }
        self.blocks.sort_unstable_by_key(|b| (b.key, b.first_slot));
        self.blocks.dedup_by(|later, earlier| {
            let same = (later.key, later.first_slot) == (earlier.key, earlier.first_slot);
            if same {
                earlier.bits |= later.bits;
            }
            same
        });
        debug_assert!(
            self.blocks
                .windows(2)
                .all(|w| (w[0].key, w[0].first_slot) < (w[1].key, w[1].first_slot))
        );
    }

    fn packed(mut self, count: u32) -> Packed<K> {
        assert!(count > 0);
        self.coalesce();
        let mut builder = PackedBuilder::new(count);
        for group in self.blocks.chunk_by(|a, b| a.key == b.key) {
            builder.push(group);
        }
        builder.seal()
    }

    fn memory(mut self) -> BTreeMap<K, Slots> {
        self.coalesce();
        self.blocks
            .chunk_by(|a, b| a.key == b.key)
            .map(|group| {
                (
                    group[0].key,
                    Slots::from_sorted(group.iter().flat_map(SlotBlock::slots)),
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
    assert!(index.count > 0);
    let mut costs = vec![0; index.count as usize];
    if backend == FieldBackend::Flat {
        let mut bytes = Vec::new();
        for field in index
            .fields_slice()
            .iter()
            .chain(index.dynamic.values().map(|d| &d.field))
        {
            if let Store::Flat(store) = field.store_ref() {
                store.visit_raw(|key, posting| {
                    let cost = key.len() + flat::ENTRY_BYTES;
                    flat::visit_posting_slots(posting, |slot| {
                        costs[(slot % ELEMENT_BASE) as usize] += cost
                    });
                });
                continue;
            }
            for posting in field.store_ref().range((Unbounded, Unbounded))? {
                let posting = posting?;
                bytes.clear();
                super::flat::encode_key(&posting.key, &mut bytes);
                let cost = bytes.len() + flat::ENTRY_BYTES;
                for slot in posting.slots.iter() {
                    costs[(slot % ELEMENT_BASE) as usize] += cost;
                }
            }
        }
    }
    assert_eq!(costs.len(), index.count as usize);
    Ok(costs)
}

pub(crate) fn repack(
    mut parts: Vec<IndexSlice>,
    count: u32,
    options: BuildOptions,
    workers: usize,
) -> Result<SegmentIndexes, Error> {
    assert!(!parts.is_empty());
    assert!(count > 0);
    for part in &parts {
        assert!(part.range.start < part.range.end);
        assert!(part.range.end <= part.index.count);
        assert_eq!(
            part.index.fields_slice().len(),
            parts[0].index.fields_slice().len()
        );
        assert_eq!(
            part.index.text_ref().is_some(),
            parts[0].index.text_ref().is_some()
        );
    }
    assert_eq!(
        parts
            .iter()
            .map(|part| part.range.end - part.range.start)
            .sum::<u32>(),
        count
    );
    if parts.len() == 1 && parts[0].range == (0..parts[0].index.count) {
        assert_eq!(parts[0].index.count, count);
        return Ok(parts.into_iter().next().unwrap().index);
    }
    let base = parts[0].index.fields.len();
    let (paths, targets) = align_parts(&mut parts)?;
    let mut indexes = if parts[0].index.text_ref().is_some() {
        let (fields, text) = join(
            workers,
            |workers| repack_fields(&parts, count, options.field_backend, workers, &targets),
            |workers| repack_text(&parts, count, options.fts_backend, workers),
        );
        SegmentIndexes::from_persisted(count, fields?, Some(Arc::new(text)))
    } else {
        SegmentIndexes::from_persisted(
            count,
            repack_fields(&parts, count, options.field_backend, workers, &targets)?,
            None,
        )
    };
    for field in &mut indexes.fields {
        field.relation_targets = targets.clone();
        field.finish_order();
    }
    indexes.relation_targets = targets;
    indexes.detach_dynamic(base, &paths);
    for (index, range, base) in slices(&parts) {
        if let Some(mask) = &index.raw_fallback {
            let translated = mask.window(range.clone(), base);
            if !translated.is_empty() {
                Arc::make_mut(indexes.raw_fallback.get_or_insert_with(Default::default))
                    .union(&translated);
            }
        }
    }
    Ok(indexes)
}

/// Align dynamic columns before sharing the destination target table among repack workers.
fn align_parts(
    parts: &mut [IndexSlice],
) -> Result<(Vec<crate::Path>, Arc<super::relations::RelationTargets>), Error> {
    let paths = parts
        .iter()
        .flat_map(|p| p.index.dynamic.keys().cloned())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut targets = super::relations::RelationTargets::default();
    for part in parts {
        let backend = part.index.inferred_backend();
        part.index.align_dynamic(&paths, backend);
        for name in part.index.relation_targets.names() {
            targets.intern(name)?;
        }
    }
    let targets = Arc::new(targets);
    Ok((paths, targets))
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
        assert!(workers / 2 > 0);
        let right_result = right(workers - workers / 2);
        (
            handle.join().expect("dictionary packing worker panicked"),
            right_result,
        )
    })
}

fn slices(parts: &[IndexSlice]) -> impl Iterator<Item = (&SegmentIndexes, &Range<u32>, u32)> {
    parts.iter().scan(0, |base, part| {
        assert!(part.range.start < part.range.end);
        assert!(part.range.end <= part.index.count);
        let start = *base;
        *base += part.range.end - part.range.start;
        Some((&part.index, &part.range, start))
    })
}

/// Borrowed canonical wire key with inline remapped relation target and scalar ordering.
#[derive(Clone, Copy)]
struct RemappedKey<'a> {
    bytes: &'a [u8],
    // Meaningfully set only when `bytes[0] == flat::TAG_RELATION`.
    target: u32,
}

impl<'a> RemappedKey<'a> {
    fn from_raw(bytes: &'a [u8], remap: &[u32]) -> Self {
        let target = if bytes[0] == flat::TAG_RELATION {
            let local = u32::from_be_bytes(
                bytes[1..flat::RELATION_HEADER_BYTES]
                    .try_into()
                    .expect("relation target bytes"),
            ) as usize;
            assert!(local < remap.len());
            remap[local]
        } else {
            0
        };
        Self { bytes, target }
    }

    fn write_to(self, out: &mut Vec<u8>) {
        if self.bytes[0] == flat::TAG_RELATION {
            out.push(flat::TAG_RELATION);
            out.extend_from_slice(&self.target.to_be_bytes());
            out.extend_from_slice(&self.bytes[flat::RELATION_HEADER_BYTES..]);
        } else {
            out.extend_from_slice(self.bytes);
        }
    }
}

impl PartialEq for RemappedKey<'_> {
    fn eq(&self, other: &Self) -> bool {
        if self.bytes[0] == flat::TAG_RELATION && other.bytes[0] == flat::TAG_RELATION {
            self.target == other.target
                && self.bytes[flat::RELATION_HEADER_BYTES..]
                    == other.bytes[flat::RELATION_HEADER_BYTES..]
        } else {
            // Canonical NumberKey encoding gives equal bytes exactly when cmp_encoded returns Equal.
            self.bytes == other.bytes
        }
    }
}

impl Eq for RemappedKey<'_> {}

impl PartialOrd for RemappedKey<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RemappedKey<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        if self.bytes[0] == flat::TAG_RELATION && other.bytes[0] == flat::TAG_RELATION {
            self.target.cmp(&other.target).then_with(|| {
                self.bytes[flat::RELATION_HEADER_BYTES..]
                    .cmp(&other.bytes[flat::RELATION_HEADER_BYTES..])
            })
        } else {
            super::flat::cmp_encoded(self.bytes, other.bytes)
        }
    }
}

/// Dictionary facts for keys with postings that survived the selected slot ranges.
#[derive(Default)]
struct ObservedKeys {
    flags: u8,
    domain_flags: u8,
}

impl ObservedKeys {
    fn observe(&mut self, tag: u8, first_slot: u32, last_slot: u32) {
        assert!(first_slot <= last_slot);
        self.domain_flags |= flat::domain_flag(tag);
        if tag == flat::TAG_STRING {
            if first_slot < ELEMENT_BASE {
                self.flags |= 1 << 5;
            }
            if last_slot >= ELEMENT_BASE {
                self.flags |= 1 << 7;
            }
        }
        if matches!(tag, flat::TAG_EMPTY_ARRAY | flat::TAG_NON_EMPTY_ARRAY)
            || last_slot >= ELEMENT_BASE
        {
            self.flags |= 1 << 2;
        }
    }
}

fn repack_flat_field(
    parts: &[IndexSlice],
    field: usize,
    count: u32,
    observed: &mut ObservedKeys,
    targets: &super::relations::RelationTargets,
) -> FlatFieldStore {
    assert!(!parts.is_empty());
    assert!(count > 0);
    let mut entries = Vec::new();
    let mut remap = Vec::new();
    for (index, range, base) in slices(parts) {
        remap.clear();
        remap.extend(
            index
                .relation_targets
                .names()
                .iter()
                .map(|name| targets.lookup(name).expect("merged relation target")),
        );
        let Store::Flat(store) = index.fields_slice()[field].store_ref() else {
            unreachable!()
        };
        store.visit_raw(|key, posting| {
            let remapped = RemappedKey::from_raw(key, &remap);
            if index.fields_slice()[field].flags_byte() & 4 != 0 {
                flat::window_posting_each(
                    posting,
                    &(range.start + ELEMENT_BASE..range.end + ELEMENT_BASE),
                    base + ELEMENT_BASE,
                    |slot| entries.push((remapped, slot)),
                );
            }
            flat::window_posting_each(posting, range, base, |slot| {
                assert!(slot < count);
                entries.push((remapped, slot));
            })
        });
    }
    if entries.is_empty() {
        return FlatFieldStore::empty();
    }
    entries.sort_unstable();
    entries.dedup();
    let mut key_data = Vec::new();
    let mut key_ends = Vec::new();
    let mut posting_data = Vec::new();
    let mut posting_ends = Vec::new();
    let mut slots = Vec::new();
    for group in entries.chunk_by(|a, b| a.0 == b.0) {
        let (key, first_slot) = group[0];
        let last_slot = group[group.len() - 1].1;
        observed.observe(key.bytes[0], first_slot, last_slot);
        key.write_to(&mut key_data);
        key_ends.push(u32::try_from(key_data.len()).expect("segment keys exceed u32"));
        slots.clear();
        slots.extend(group.iter().map(|(_, slot)| slot));
        flat::encode_slots(&slots, &mut posting_data);
        posting_ends.push(u32::try_from(posting_data.len()).expect("segment postings exceed u32"));
    }
    assert_eq!(key_ends.len(), posting_ends.len());
    FlatFieldBuilder::pack_sections(&key_ends, &key_data, &posting_ends, &posting_data)
}

fn repack_one_field(
    parts: &[IndexSlice],
    field: usize,
    count: u32,
    backend: FieldBackend,
    targets: &super::relations::RelationTargets,
) -> Result<FieldSegment, Error> {
    assert!(!parts.is_empty());
    assert!(count > 0);
    let mut flags = 1;
    let mut all_flat = backend == FieldBackend::Flat;
    for part in parts {
        let field = &part.index.fields_slice()[field];
        let source = field.flags_byte();
        // Recompute bits 2 (has_terminal_array), 3 (all_present), 5 (direct_strings), and 7
        // (element_strings) from the surviving postings rather than inheriting dead flags.
        flags = (flags & source & 1) | ((flags | source) & 0b0101_0010);
        all_flat &= matches!(field.store_ref(), Store::Flat(_));
    }
    let mut present = Slots::default();
    for (index, range, base) in slices(parts) {
        let selected = match &index.fields_slice()[field].present {
            Some(slots) => slots.window(range.clone(), base),
            None => Slots::from_sorted(base..base + range.len() as u32),
        };
        present.union(&selected);
    }
    let present = (present.len() != u64::from(count)).then_some(present);
    flags |= u8::from(present.is_none()) << 3;
    let mut observed = ObservedKeys::default();
    let store = if all_flat {
        Store::Flat(repack_flat_field(
            parts,
            field,
            count,
            &mut observed,
            targets,
        ))
    } else {
        repack_field_map(parts, field, backend, &mut observed, targets)?
    };
    Ok(FieldSegment::from_store(
        store,
        flags | observed.flags,
        observed.domain_flags,
        present,
        count,
    ))
}

fn repack_field_map(
    parts: &[IndexSlice],
    field: usize,
    backend: FieldBackend,
    observed: &mut ObservedKeys,
    targets: &super::relations::RelationTargets,
) -> Result<Store, Error> {
    let mut map = BTreeMap::new();
    for (index, range, base) in slices(parts) {
        for posting in index.fields_slice()[field]
            .store_ref()
            .range((Unbounded, Unbounded))?
        {
            let posting = posting?;
            let mut key = posting.key.into_owned();
            if let crate::model::ScalarKey::Relation { target, .. } = &mut key {
                let name = index.relation_targets.name(*target);
                *target = targets.lookup(name).expect("merged relation target");
            }
            if index.fields_slice()[field].has_terminal_array {
                append(
                    &mut map,
                    key.clone(),
                    &posting.slots,
                    &(range.start + ELEMENT_BASE..range.end + ELEMENT_BASE),
                    base + ELEMENT_BASE,
                );
            }
            append(&mut map, key, posting.slots.as_ref(), range, base);
        }
    }
    for (key, slots) in &map {
        let mut iter = slots.iter();
        let first = iter.next().expect("nonempty posting");
        let last = iter.last().unwrap_or(first);
        observed.observe(flat::key_tag(key), first, last);
    }
    Ok(match backend {
        FieldBackend::Flat => Store::Flat(FlatFieldStore::from_memory_map(&map)),
        FieldBackend::BTree => Store::Memory(Memory(map)),
    })
}

fn repack_fields(
    parts: &[IndexSlice],
    count: u32,
    backend: FieldBackend,
    workers: usize,
    targets: &super::relations::RelationTargets,
) -> Result<Vec<FieldSegment>, Error> {
    assert!(!parts.is_empty());
    assert!(count > 0);
    let fields = parts[0].index.fields.len();
    let make = |range: Range<usize>| {
        range
            .map(|field| repack_one_field(parts, field, count, backend, targets))
            .collect::<Result<Vec<_>, _>>()
    };
    if fields < 2 || workers < 2 {
        return make(0..fields);
    }
    let chunk = fields.div_ceil(workers.min(fields));
    std::thread::scope(|scope| {
        let tasks = (0..fields)
            .step_by(chunk)
            .map(|i| scope.spawn(move || make(i..(i + chunk).min(fields))))
            .collect::<Vec<_>>();
        let mut result = Vec::with_capacity(fields);
        for task in tasks {
            result.extend(task.join().expect("field repacking worker panicked")?);
        }
        assert_eq!(result.len(), fields);
        Ok(result)
    })
}

fn repack_text(
    parts: &[IndexSlice],
    count: u32,
    backend: FtsBackend,
    workers: usize,
) -> BigramIndex {
    assert!(!parts.is_empty());
    assert!(count > 0);
    let pairs = |skip| {
        let mut channel = Channel::default();
        for (index, range, base) in slices(parts) {
            index.text_ref().unwrap().visit_pairs(skip, |key, column| {
                channel.append(key, column, range, base, count)
            });
        }
        channel
    };
    let codepoints = || {
        let mut channel = Channel::default();
        for (index, range, base) in slices(parts) {
            index
                .text_ref()
                .unwrap()
                .visit_codepoints(|key, column| channel.append(key, column, range, base, count));
        }
        channel
    };
    match backend {
        FtsBackend::BTree => {
            let (adjacent, (skip_one, codepoints)) = join(
                workers,
                |_| pairs(false).memory(),
                |workers| join(workers, |_| pairs(true).memory(), |_| codepoints().memory()),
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
                |workers| {
                    join(
                        workers,
                        |_| pairs(true).packed(count),
                        |_| codepoints().packed(count),
                    )
                },
            );
            BigramIndex::from_packed(adjacent, skip_one, codepoints)
        }
    }
}

#[cfg(test)]
#[path = "repack.test.rs"]
mod tests;
