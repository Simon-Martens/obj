//! Adjacent and skip-one byte pairs from the UTF-8 encoding of each Unicode-folded span.
use std::{borrow::Cow, collections::BTreeMap};

use super::packed::{Column, Packed, PackedBuilder};
use crate::FtsBackend;
use crate::query::text::for_each_folded;
use crate::storage::Slots;

const WORD_BITS: u32 = u64::BITS;
const PAIR_COUNT: usize = 1 << u16::BITS;
// A complete 64-record word always fits in one batch, even if every byte pair occurs.
const BLOCKS_MAX: usize = 2 * PAIR_COUNT;

const _: () = {
    assert!(WORD_BITS == 64);
    assert!(PAIR_COUNT == 65_536);
    assert!(BLOCKS_MAX >= PAIR_COUNT);
};

/// A byte pair and the distance between its endpoints in the folded UTF-8 stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Gram {
    Adjacent(u16),
    SkipOne(u16),
}

/// Start a new walker for each text or number span so pairs never cross value boundaries.
fn pair_walker(mut emit: impl FnMut(Gram)) -> impl FnMut(u8) {
    let mut previous = None;
    let mut before_previous = None;
    move |byte| {
        if let Some(left) = previous {
            emit(Gram::Adjacent(u16::from_be_bytes([left, byte])));
        }
        if let Some(left) = before_previous {
            emit(Gram::SkipOne(u16::from_be_bytes([left, byte])));
        }
        before_previous = previous.replace(byte);
    }
}

pub(crate) fn folded_pairs(span: &str, emit: impl FnMut(Gram)) {
    let mut walk = pair_walker(emit);
    for_each_folded(span, |scalar| {
        if scalar.is_ascii() {
            walk(scalar as u8);
        } else {
            scalar.encode_utf8(&mut [0; 4]).bytes().for_each(&mut walk);
        }
    });
}

pub(crate) fn query_keys(folded: &str) -> Vec<Gram> {
    #[cfg(test)]
    tests::PREPARATIONS.set(tests::PREPARATIONS.get() + 1);
    let mut keys = Vec::new();
    folded.bytes().for_each(pair_walker(|gram| keys.push(gram)));
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// The slots containing one pair in a consecutive group of up to 64 records.
pub(super) struct GramBlock {
    pub(super) pair: u16,
    pub(super) first_slot: u32,
    pub(super) bits: u64,
}

pub(super) fn set_slots(first: u32, mut bits: u64) -> impl Iterator<Item = u32> {
    std::iter::from_fn(move || {
        if bits == 0 {
            return None;
        }
        let offset = bits.trailing_zeros();
        bits &= bits - 1;
        Some(first + offset)
    })
}

impl GramBlock {
    pub(super) fn slots(&self) -> impl Iterator<Item = u32> {
        set_slots(self.first_slot, self.bits)
    }
}

/// One channel accumulates record bits before publishing ordered postings.
struct Channel {
    words: Box<[u64]>,
    touched: Vec<u16>,
    blocks: Vec<GramBlock>,
    postings: Option<BTreeMap<u16, Slots>>,
}

impl Channel {
    fn new() -> Self {
        Self {
            words: vec![0; PAIR_COUNT].into_boxed_slice(),
            touched: Vec::new(),
            blocks: Vec::new(),
            postings: None,
        }
    }

    fn reset(&mut self) {
        for pair in self.touched.drain(..) {
            self.words[usize::from(pair)] = 0;
        }
        self.blocks.clear();
        self.postings = None;
    }

    #[inline]
    fn add(&mut self, pair: u16, bit: u64) {
        let word = &mut self.words[usize::from(pair)];
        if *word == 0 {
            self.touched.push(pair);
        }
        *word |= bit;
    }

    fn flush(&mut self, first_slot: u32) {
        if self.blocks.len() + self.touched.len() > BLOCKS_MAX {
            self.publish();
        }
        self.blocks
            .extend(self.touched.drain(..).map(|pair| GramBlock {
                pair,
                first_slot,
                bits: std::mem::take(&mut self.words[usize::from(pair)]),
            }));
    }

    fn finish(&mut self, count: u32) -> Packed {
        assert!(self.touched.is_empty());
        let mut packed = PackedBuilder::new(count);
        if self.postings.is_some() {
            self.publish();
            for (pair, slots) in self.postings.take().expect("published spill") {
                packed.push_slots(pair, &slots);
            }
        } else {
            self.blocks.sort_unstable_by_key(|b| (b.pair, b.first_slot));
            for group in self.blocks.chunk_by(|a, b| a.pair == b.pair) {
                packed.push(group);
            }
            self.blocks.clear();
        }
        let sealed = packed.seal();
        assert!(self.blocks.is_empty());
        assert!(self.postings.is_none());
        sealed
    }

    fn finish_btree(&mut self) -> BTreeMap<u16, Slots> {
        assert!(self.touched.is_empty());
        if !self.blocks.is_empty() {
            // Reuses `publish` so spilled and unspilled blocks merge cleanly while keeping
            // `self.blocks` capacity warm for subsequent segments.
            self.publish();
        }
        let postings = self.postings.take().unwrap_or_default();
        assert!(self.blocks.is_empty());
        assert!(self.postings.is_none());
        postings
    }

    fn publish(&mut self) {
        self.blocks
            .sort_unstable_by_key(|block| (block.pair, block.first_slot));
        let entries = self.blocks.chunk_by(|a, b| a.pair == b.pair).map(|blocks| {
            // First slots increase across blocks. Within each word, consume the lowest bit first.
            let members = blocks.iter().flat_map(GramBlock::slots);
            (blocks[0].pair, Slots::from_sorted(members))
        });
        if let Some(postings) = &mut self.postings {
            for (pair, slots) in entries {
                postings
                    .entry(pair)
                    .and_modify(|existing| existing.union(&slots))
                    .or_insert(slots);
            }
        } else {
            self.postings = Some(entries.collect());
        }
        self.blocks.clear();
    }
}

/// Worker-local staging buffers retained when each segment is sealed.
pub(crate) struct BigramBuilder {
    adjacent: Channel,
    skip_one: Channel,
    backend: FtsBackend,
    count: u32,
}

impl BigramBuilder {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_backend(FtsBackend::Packed)
    }

    pub(crate) fn with_backend(backend: FtsBackend) -> Self {
        let builder = Self {
            adjacent: Channel::new(),
            skip_one: Channel::new(),
            backend,
            count: 0,
        };
        assert_eq!(builder.count, 0);
        assert_eq!(builder.backend, backend);
        builder
    }

    pub(crate) fn reset(&mut self) {
        self.adjacent.reset();
        self.skip_one.reset();
        self.count = 0;
    }

    pub(crate) fn add_span(&mut self, slot: u32, span: &str) {
        assert_eq!(slot, self.count);
        let bit = 1 << (slot % WORD_BITS);
        folded_pairs(span, |gram| match gram {
            Gram::Adjacent(pair) => self.adjacent.add(pair, bit),
            Gram::SkipOne(pair) => self.skip_one.add(pair, bit),
        });
    }

    pub(crate) fn finish_record(&mut self, slot: u32) {
        assert_eq!(slot, self.count);
        self.count += 1;
        if self.count.is_multiple_of(WORD_BITS) {
            self.flush(slot);
        }
    }

    fn flush(&mut self, last_slot: u32) {
        let first_slot = last_slot - last_slot % WORD_BITS;
        self.adjacent.flush(first_slot);
        self.skip_one.flush(first_slot);
    }

    pub(super) fn finish(&mut self, count: u32) -> BigramIndex {
        assert_eq!(self.count, count);
        if !count.is_multiple_of(WORD_BITS) {
            self.flush(count - 1);
        }
        self.count = 0;
        let index = match self.backend {
            FtsBackend::Packed => BigramIndex::Packed {
                adjacent: self.adjacent.finish(count),
                skip_one: self.skip_one.finish(count),
            },
            FtsBackend::BTree => BigramIndex::BTree {
                adjacent: self.adjacent.finish_btree(),
                skip_one: self.skip_one.finish_btree(),
            },
        };
        assert_eq!(self.count, 0);
        assert!(self.adjacent.blocks.is_empty());
        assert!(self.skip_one.blocks.is_empty());
        index
    }
}

/// Borrowed posting entry yielded when inspecting either bigram backend.
#[derive(Clone, Copy)]
pub(super) enum GramColumn<'a> {
    /// Packed sparse LEB128 or dense bitset column.
    Packed(Column<'a>),
    /// In-memory `Slots` posting from the `BTreeMap` backend.
    BTree(&'a Slots),
}

impl<'a> GramColumn<'a> {
    #[cfg(test)]
    pub(super) fn slots(self) -> Cow<'a, Slots> {
        let slots = match self {
            Self::Packed(column) => Cow::Owned(column.slots()),
            Self::BTree(slots) => Cow::Borrowed(slots),
        };
        assert!(!slots.is_empty());
        assert_eq!(slots.len(), self.members());
        slots
    }

    pub(super) fn members(self) -> u64 {
        let count = match self {
            Self::Packed(column) => {
                assert!(column.length() > 0);
                column.members()
            }
            Self::BTree(slots) => {
                assert!(slots.payload_bytes() > 0);
                slots.len()
            }
        };
        assert!(count > 0);
        count
    }

    pub(super) fn payload_bytes(self) -> u64 {
        let bytes = match self {
            Self::Packed(column) => {
                assert!(column.length() > 0);
                column.length() as u64
            }
            Self::BTree(slots) => {
                assert!(!slots.is_empty());
                slots.payload_bytes()
            }
        };
        assert!(bytes > 0);
        bytes
    }
}

/// Physical storage backing for one segment's two bigram channels.
pub(crate) enum BigramIndex {
    /// Packed sparse LEB128 / dense bitset columns (default, mmap-ready).
    Packed { adjacent: Packed, skip_one: Packed },
    /// Legacy `BTreeMap<u16, Slots>` channels retained for perf comparisons.
    BTree {
        adjacent: BTreeMap<u16, Slots>,
        skip_one: BTreeMap<u16, Slots>,
    },
}

#[cfg(feature = "file-ingestion")]
impl BigramIndex {
    /// Construct a `BigramIndex::Packed` directly from validated owned or `mmap`ped channels.
    pub(crate) fn from_packed(adjacent: Packed, skip_one: Packed) -> Self {
        assert_eq!(adjacent.dense_bytes(), skip_one.dense_bytes());
        Self::Packed { adjacent, skip_one }
    }

    /// Borrow packed channels directly, or pack `BTree` channels on the fly for persistence.
    pub(crate) fn as_packed_channels(
        &self,
        record_count: u32,
    ) -> (Cow<'_, Packed>, Cow<'_, Packed>) {
        match self {
            Self::Packed { adjacent, skip_one } => {
                (Cow::Borrowed(adjacent), Cow::Borrowed(skip_one))
            }
            Self::BTree { adjacent, skip_one } => {
                let pack = |map: &BTreeMap<u16, Slots>| {
                    let mut builder = PackedBuilder::new(record_count);
                    for (&pair, slots) in map {
                        builder.push_slots(pair, slots);
                    }
                    builder.seal()
                };
                (Cow::Owned(pack(adjacent)), Cow::Owned(pack(skip_one)))
            }
        }
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn is_mapped(&self) -> bool {
        match self {
            Self::Packed { adjacent, skip_one } => adjacent.is_mapped() && skip_one.is_mapped(),
            Self::BTree { .. } => false,
        }
    }
}

fn packed_candidates<'a>(
    adjacent: &'a Packed,
    skip_one: &'a Packed,
    keys: &[Gram],
    input: Option<&Slots>,
) -> Cow<'a, Slots> {
    assert!(!keys.is_empty());
    let mut columns = Vec::with_capacity(keys.len());
    for &key in keys {
        let slots = match key {
            Gram::Adjacent(pair) => adjacent.posting(pair),
            Gram::SkipOne(pair) => skip_one.posting(pair),
        };
        let Some(slots) = slots else {
            return Cow::Owned(Slots::default());
        };
        columns.push(slots);
    }
    assert_eq!(columns.len(), keys.len());
    Cow::Owned(Column::intersect(&mut columns, input))
}

fn btree_posting<'a>(
    adjacent: &'a BTreeMap<u16, Slots>,
    skip_one: &'a BTreeMap<u16, Slots>,
    key: Gram,
) -> Option<&'a Slots> {
    let posting = match key {
        Gram::Adjacent(pair) => adjacent.get(&pair),
        Gram::SkipOne(pair) => skip_one.get(&pair),
    };
    if let Some(slots) = posting {
        assert!(!slots.is_empty());
    }
    posting
}

fn intersect_slots(sets: &mut [&Slots]) -> Slots {
    assert!(sets.len() >= 2);
    // Sorting ascending ensures the smallest set (including `input`) drives the intersection.
    sets.sort_unstable_by_key(|slots| slots.len());
    let mut result = sets[0].intersected_with(sets[1]);
    for &next in &sets[2..] {
        if result.is_empty() {
            break;
        }
        result.intersect(next);
    }
    assert!(result.len() <= sets[0].len());
    result
}

fn btree_candidates<'a>(
    adjacent: &'a BTreeMap<u16, Slots>,
    skip_one: &'a BTreeMap<u16, Slots>,
    keys: &[Gram],
    input: Option<&Slots>,
) -> Cow<'a, Slots> {
    assert!(!keys.is_empty());
    if input.is_some_and(Slots::is_empty) {
        return Cow::Owned(Slots::default());
    }
    if keys.len() == 1 && input.is_none() {
        return match btree_posting(adjacent, skip_one, keys[0]) {
            Some(posting) => Cow::Borrowed(posting),
            None => Cow::Owned(Slots::default()),
        };
    }
    let expected = keys.len() + usize::from(input.is_some());
    let mut sets: Vec<&Slots> = Vec::with_capacity(expected);
    if let Some(input) = input {
        sets.push(input);
    }
    for &key in keys {
        let Some(posting) = btree_posting(adjacent, skip_one, key) else {
            return Cow::Owned(Slots::default());
        };
        sets.push(posting);
    }
    assert_eq!(sets.len(), expected);
    Cow::Owned(intersect_slots(&mut sets))
}

impl BigramIndex {
    pub(super) fn candidates(&self, keys: &[Gram], input: Option<&Slots>) -> Cow<'_, Slots> {
        assert!(!keys.is_empty());
        let result = match self {
            Self::Packed { adjacent, skip_one } => {
                packed_candidates(adjacent, skip_one, keys, input)
            }
            Self::BTree { adjacent, skip_one } => btree_candidates(adjacent, skip_one, keys, input),
        };
        if let Some(input) = input {
            assert!(result.len() <= input.len());
        }
        result
    }

    pub(super) fn visit(&self, mut emit: impl FnMut(Gram, GramColumn<'_>)) {
        match self {
            Self::Packed { adjacent, skip_one } => {
                adjacent.visit(|pair, column| {
                    assert!(column.length() > 0);
                    emit(Gram::Adjacent(pair), GramColumn::Packed(column));
                });
                skip_one.visit(|pair, column| {
                    assert!(column.length() > 0);
                    emit(Gram::SkipOne(pair), GramColumn::Packed(column));
                });
            }
            Self::BTree { adjacent, skip_one } => {
                for (&pair, slots) in adjacent {
                    assert!(!slots.is_empty());
                    emit(Gram::Adjacent(pair), GramColumn::BTree(slots));
                }
                for (&pair, slots) in skip_one {
                    assert!(!slots.is_empty());
                    emit(Gram::SkipOne(pair), GramColumn::BTree(slots));
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "bigram.test.rs"]
mod tests;
