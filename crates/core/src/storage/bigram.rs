//! Exact Unicode scalars and adjacent and skip-one byte pairs from each folded text span.
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
};

use super::packed::{Column, Packed, PackedBuilder, PackedKey};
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
#[derive(Default)]
struct PairWalker {
    previous: Option<u8>,
    before_previous: Option<u8>,
}

impl PairWalker {
    #[inline]
    fn push(&mut self, byte: u8, mut emit: impl FnMut(Gram)) {
        if let Some(left) = self.previous {
            emit(Gram::Adjacent(u16::from_be_bytes([left, byte])));
        }
        if let Some(left) = self.before_previous {
            emit(Gram::SkipOne(u16::from_be_bytes([left, byte])));
        }
        self.before_previous = self.previous.replace(byte);
    }
}

pub(crate) fn folded_pairs(span: &str, emit: impl FnMut(Gram)) {
    let mut walker = PairWalker::default();
    let mut emit = emit;
    let mut walk = |byte| walker.push(byte, &mut emit);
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
    let mut walker = PairWalker::default();
    for byte in folded.bytes() {
        walker.push(byte, |gram| keys.push(gram));
    }
    keys.sort_unstable();
    keys.dedup();
    keys
}

pub(crate) fn query_codepoints(literal: &str) -> Vec<u32> {
    assert!(!literal.is_empty());
    let mut keys: Vec<_> = literal.chars().map(u32::from).collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// The slots containing one posting key in a consecutive group of up to 64 records.
#[derive(Clone, Copy)]
pub(super) struct SlotBlock<K> {
    pub(super) key: K,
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

impl<K> SlotBlock<K> {
    pub(super) fn slots(&self) -> impl Iterator<Item = u32> {
        set_slots(self.first_slot, self.bits)
    }
}

/// One channel accumulates record bits before publishing ordered postings.
struct Channel {
    words: Box<[u64]>,
    touched: Vec<u16>,
    staged: Staged<u16>,
}

/// Sorted runs shared by the byte-pair and Unicode scalar builders.
#[derive(Default)]
struct Staged<K: PackedKey> {
    blocks: Vec<SlotBlock<K>>,
    postings: Option<BTreeMap<K, Slots>>,
}

impl Channel {
    #[cfg(feature = "file-ingestion")]
    fn checkpoint(&self) -> ChannelCheckpoint {
        ChannelCheckpoint {
            blocks_len: self.staged.blocks.len(),
        }
    }
    #[cfg(feature = "file-ingestion")]
    fn mask_active(&mut self, keep_mask: u64) {
        let words = &mut self.words;
        self.touched.retain(|&pair| {
            let word = &mut words[usize::from(pair)];
            *word &= keep_mask;
            *word != 0
        });
    }
    #[cfg(feature = "file-ingestion")]
    fn clear_active(&mut self) {
        for pair in self.touched.drain(..) {
            self.words[usize::from(pair)] = 0;
        }
    }
    #[cfg(feature = "file-ingestion")]
    fn rollback(&mut self, cp: ChannelCheckpoint, target_count: u32, flushed: bool) {
        let keep_bit = target_count % WORD_BITS;
        let keep_mask = if keep_bit == 0 {
            0
        } else {
            (1u64 << keep_bit) - 1
        };
        if !flushed {
            self.mask_active(keep_mask);
            return;
        }
        self.clear_active();
        let keep_word_first = target_count - keep_bit;
        if self.staged.postings.is_some() {
            self.staged.publish();
            let mut postings = self.staged.postings.take().unwrap();
            postings.retain(|&pair, slots| {
                if keep_bit > 0 {
                    let tail = slots.window(keep_word_first..target_count, 0);
                    for bit_idx in tail.iter() {
                        self.add(pair, 1u64 << bit_idx);
                    }
                }
                if keep_word_first == 0 {
                    return false;
                }
                *slots = slots.window(0..keep_word_first, 0);
                !slots.is_empty()
            });
            if !postings.is_empty() {
                self.staged.postings = Some(postings);
            }
            return;
        }
        assert!(cp.blocks_len <= self.staged.blocks.len());
        if keep_bit > 0 {
            for idx in cp.blocks_len..self.staged.blocks.len() {
                let block = self.staged.blocks[idx];
                if block.first_slot == keep_word_first {
                    let bits = block.bits & keep_mask;
                    if bits != 0 {
                        self.add(block.key, bits);
                    }
                }
            }
        }
        self.staged.blocks.truncate(cp.blocks_len);
    }

    fn new() -> Self {
        Self {
            words: vec![0; PAIR_COUNT].into_boxed_slice(),
            touched: Vec::new(),
            staged: Staged::default(),
        }
    }

    fn reset(&mut self) {
        for pair in self.touched.drain(..) {
            self.words[usize::from(pair)] = 0;
        }
        self.staged.clear();
    }

    #[inline]
    fn add(&mut self, pair: u16, mask: u64) {
        assert_ne!(mask, 0);
        let word = &mut self.words[usize::from(pair)];
        if *word == 0 {
            self.touched.push(pair);
        }
        *word |= mask;
    }

    fn flush(&mut self, first_slot: u32) {
        if self.staged.blocks.len() + self.touched.len() > BLOCKS_MAX {
            self.staged.publish();
        }
        self.staged
            .blocks
            .extend(self.touched.drain(..).map(|pair| SlotBlock {
                key: pair,
                first_slot,
                bits: std::mem::take(&mut self.words[usize::from(pair)]),
            }));
    }
}

/// Exact scalar memberships in the active 64-record word.
struct CodepointChannel {
    latin1: Box<[u64; 256]>,
    other: HashMap<u32, u64>,
    staged: Staged<u32>,
}

impl CodepointChannel {
    #[cfg(feature = "file-ingestion")]
    fn checkpoint(&self) -> ChannelCheckpoint {
        ChannelCheckpoint {
            blocks_len: self.staged.blocks.len(),
        }
    }
    #[cfg(feature = "file-ingestion")]
    fn mask_active(&mut self, keep_mask: u64) {
        for word in self.latin1.iter_mut() {
            *word &= keep_mask;
        }
        self.other.retain(|_, word| {
            *word &= keep_mask;
            *word != 0
        });
    }
    #[cfg(feature = "file-ingestion")]
    fn clear_active(&mut self) {
        self.latin1.fill(0);
        self.other.clear();
    }
    #[cfg(feature = "file-ingestion")]
    fn rollback(&mut self, cp: ChannelCheckpoint, target_count: u32, flushed: bool) {
        let keep_bit = target_count % WORD_BITS;
        let keep_mask = if keep_bit == 0 {
            0
        } else {
            (1u64 << keep_bit) - 1
        };
        if !flushed {
            self.mask_active(keep_mask);
            return;
        }
        self.clear_active();
        let keep_word_first = target_count - keep_bit;
        if self.staged.postings.is_some() {
            self.staged.publish();
            let mut postings = self.staged.postings.take().unwrap();
            postings.retain(|&pair, slots| {
                if keep_bit > 0 {
                    let tail = slots.window(keep_word_first..target_count, 0);
                    for bit_idx in tail.iter() {
                        self.add_raw(pair, 1u64 << bit_idx);
                    }
                }
                if keep_word_first == 0 {
                    return false;
                }
                *slots = slots.window(0..keep_word_first, 0);
                !slots.is_empty()
            });
            if !postings.is_empty() {
                self.staged.postings = Some(postings);
            }
            return;
        }
        assert!(cp.blocks_len <= self.staged.blocks.len());
        if keep_bit > 0 {
            for idx in cp.blocks_len..self.staged.blocks.len() {
                let block = self.staged.blocks[idx];
                if block.first_slot == keep_word_first {
                    let bits = block.bits & keep_mask;
                    if bits != 0 {
                        self.add_raw(block.key, bits);
                    }
                }
            }
        }
        self.staged.blocks.truncate(cp.blocks_len);
    }

    fn new() -> Self {
        Self {
            latin1: Box::new([0; 256]),
            other: HashMap::new(),
            staged: Staged::default(),
        }
    }

    fn reset(&mut self) {
        self.latin1.fill(0);
        self.other.clear();
        self.staged.clear();
    }

    fn add(&mut self, ch: char, mask: u64) {
        self.add_raw(u32::from(ch), mask);
    }

    fn add_raw(&mut self, key: u32, mask: u64) {
        assert_ne!(mask, 0);
        if key < 256 {
            self.latin1[key as usize] |= mask;
        } else {
            *self.other.entry(key).or_default() |= mask;
        }
    }

    fn flush(&mut self, first_slot: u32) {
        if self.staged.blocks.len() + 256 + self.other.len() > BLOCKS_MAX {
            self.staged.publish();
        }
        for (key, word) in self.latin1.iter_mut().enumerate() {
            if *word != 0 {
                self.staged.blocks.push(SlotBlock {
                    key: key as u32,
                    first_slot,
                    bits: std::mem::take(word),
                });
            }
        }
        self.staged
            .blocks
            .extend(self.other.drain().map(|(key, bits)| SlotBlock {
                key,
                first_slot,
                bits,
            }));
    }
}

impl<K: PackedKey> Staged<K> {
    fn clear(&mut self) {
        self.blocks.clear();
        self.postings = None;
    }

    fn finish(&mut self, count: u32) -> Packed<K> {
        let mut packed = PackedBuilder::new(count);
        if self.postings.is_some() {
            self.publish();
            for (pair, slots) in self.postings.take().expect("published spill") {
                packed.push_slots(pair, &slots);
            }
        } else {
            self.blocks
                .sort_unstable_by_key(|block| (block.key, block.first_slot));
            for group in self.blocks.chunk_by(|a, b| a.key == b.key) {
                packed.push(group);
            }
            self.blocks.clear();
        }
        let sealed = packed.seal();
        assert!(self.blocks.is_empty());
        assert!(self.postings.is_none());
        sealed
    }

    fn publish(&mut self) {
        self.blocks
            .sort_unstable_by_key(|block| (block.key, block.first_slot));
        let entries = self.blocks.chunk_by(|a, b| a.key == b.key).map(|blocks| {
            // First slots increase across blocks. Within each word, consume the lowest bit first.
            let members = blocks.iter().flat_map(SlotBlock::slots);
            (blocks[0].key, Slots::from_sorted(members))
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
    codepoints: CodepointChannel,
    count: u32,
}

/// Snapshot of one bigram channel's staged run length for per-file rollback.
#[cfg(feature = "file-ingestion")]
#[derive(Clone, Copy)]
struct ChannelCheckpoint {
    blocks_len: usize,
}

/// Snapshot of `BigramBuilder` progress for per-file rollback.
#[cfg(feature = "file-ingestion")]
#[derive(Clone, Copy)]
pub(crate) struct BigramCheckpoint {
    count: u32,
    adjacent: ChannelCheckpoint,
    skip_one: ChannelCheckpoint,
    codepoints: ChannelCheckpoint,
}

impl BigramBuilder {
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn checkpoint(&self) -> BigramCheckpoint {
        BigramCheckpoint {
            count: self.count,
            adjacent: self.adjacent.checkpoint(),
            skip_one: self.skip_one.checkpoint(),
            codepoints: self.codepoints.checkpoint(),
        }
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn rollback(&mut self, cp: BigramCheckpoint) {
        assert!(cp.count <= self.count);
        // A failed record can touch the active word before its count advances.
        // A flush ran iff the number of completed 64-record words increased.
        let flushed = (self.count / WORD_BITS) > (cp.count / WORD_BITS);
        self.adjacent.rollback(cp.adjacent, cp.count, flushed);
        self.skip_one.rollback(cp.skip_one, cp.count, flushed);
        self.codepoints.rollback(cp.codepoints, cp.count, flushed);
        self.count = cp.count;
    }

    pub(crate) fn new() -> Self {
        let builder = Self {
            adjacent: Channel::new(),
            skip_one: Channel::new(),
            codepoints: CodepointChannel::new(),
            count: 0,
        };
        assert_eq!(builder.count, 0);
        builder
    }

    pub(crate) fn reset(&mut self) {
        self.adjacent.reset();
        self.skip_one.reset();
        self.codepoints.reset();
        self.count = 0;
    }

    pub(crate) fn add_span(&mut self, slot: u32, span: &str) {
        assert_eq!(slot, self.count);
        let bit = 1 << (slot % WORD_BITS);
        if span.is_ascii() {
            self.add_ascii_span(span.as_bytes(), bit);
            return;
        }
        let mut pairs = PairWalker::default();
        for scalar in span.chars() {
            self.codepoints.add(scalar, bit);
            let mut walk = |byte| {
                pairs.push(byte, |gram| match gram {
                    Gram::Adjacent(pair) => self.adjacent.add(pair, bit),
                    Gram::SkipOne(pair) => self.skip_one.add(pair, bit),
                })
            };
            if scalar.is_ascii() {
                walk((scalar as u8).to_ascii_lowercase());
            } else {
                crate::query::text::fold_scalar(scalar, |folded| {
                    folded.encode_utf8(&mut [0; 4]).bytes().for_each(&mut walk);
                });
            }
        }
    }

    fn add_ascii_span(&mut self, bytes: &[u8], bit: u64) {
        let Some((&first, rest)) = bytes.split_first() else {
            return;
        };
        self.codepoints.latin1[usize::from(first)] |= bit;
        let Some((&second, rest)) = rest.split_first() else {
            return;
        };
        self.codepoints.latin1[usize::from(second)] |= bit;
        let mut older = first.to_ascii_lowercase();
        let mut previous = second.to_ascii_lowercase();
        self.adjacent
            .add(u16::from_be_bytes([older, previous]), bit);
        let mut remaining = rest;
        while let Some((&byte, tail)) = remaining.split_first() {
            remaining = tail;
            self.codepoints.latin1[usize::from(byte)] |= bit;
            let current = byte.to_ascii_lowercase();
            self.adjacent
                .add(u16::from_be_bytes([previous, current]), bit);
            self.skip_one.add(u16::from_be_bytes([older, current]), bit);
            // After three identical folded bytes, extending the run adds no new gram.
            // Skip only identical source bytes because codepoint postings preserve case.
            if older == previous && previous == current {
                let repeated = remaining.iter().take_while(|&&next| next == byte).count();
                remaining = &remaining[repeated..];
            }
            older = previous;
            previous = current;
        }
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
        self.codepoints.flush(first_slot);
    }

    pub(super) fn finish(&mut self, count: u32) -> BigramIndex {
        assert_eq!(self.count, count);
        if !count.is_multiple_of(WORD_BITS) {
            self.flush(count - 1);
        }
        assert!(self.adjacent.touched.is_empty());
        assert!(self.skip_one.touched.is_empty());
        debug_assert!(self.codepoints.latin1.iter().all(|&word| word == 0));
        assert!(self.codepoints.other.is_empty());
        self.count = 0;
        let index = BigramIndex {
            adjacent: self.adjacent.staged.finish(count),
            skip_one: self.skip_one.staged.finish(count),
            codepoints: self.codepoints.staged.finish(count),
        };
        assert!(self.adjacent.staged.blocks.is_empty());
        assert!(self.skip_one.staged.blocks.is_empty());
        index
    }
}

/// Packed sparse and dense postings for one segment's bigrams and Unicode scalars.
pub(crate) struct BigramIndex {
    adjacent: Packed,
    skip_one: Packed,
    codepoints: Packed<u32>,
}

#[cfg(feature = "file-ingestion")]
impl BigramIndex {
    pub(crate) fn from_packed(adjacent: Packed, skip_one: Packed, codepoints: Packed<u32>) -> Self {
        assert_eq!(adjacent.dense_bytes(), skip_one.dense_bytes());
        assert_eq!(adjacent.dense_bytes(), codepoints.dense_bytes());
        Self {
            adjacent,
            skip_one,
            codepoints,
        }
    }

    pub(crate) fn adjacent(&self) -> &Packed {
        &self.adjacent
    }
    pub(crate) fn skip_one(&self) -> &Packed {
        &self.skip_one
    }
    pub(crate) fn codepoints(&self) -> &Packed<u32> {
        &self.codepoints
    }

    #[cfg(test)]
    pub(crate) fn is_mapped(&self) -> bool {
        self.adjacent.is_mapped() && self.skip_one.is_mapped() && self.codepoints.is_mapped()
    }
}

fn packed_candidates<'a>(
    adjacent: &'a Packed,
    skip_one: &'a Packed,
    codepoints: &'a Packed<u32>,
    scalar_keys: &[u32],
    keys: &[Gram],
    input: Option<&Slots>,
) -> Cow<'a, Slots> {
    assert!(!keys.is_empty() || !scalar_keys.is_empty());
    let mut columns = Vec::with_capacity(keys.len() + scalar_keys.len());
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
    for &key in scalar_keys {
        let Some(column) = codepoints.posting(key) else {
            return Cow::Owned(Slots::default());
        };
        columns.push(column);
    }
    Cow::Owned(Column::intersect(&mut columns, input))
}

impl BigramIndex {
    pub(super) fn candidates(
        &self,
        keys: &[Gram],
        scalar_keys: &[u32],
        input: Option<&Slots>,
    ) -> Cow<'_, Slots> {
        assert!(!keys.is_empty() || !scalar_keys.is_empty());
        let result = packed_candidates(
            &self.adjacent,
            &self.skip_one,
            &self.codepoints,
            scalar_keys,
            keys,
            input,
        );
        if let Some(input) = input {
            assert!(result.len() <= input.len());
        }
        result
    }

    pub(super) fn visit_codepoints(&self, emit: impl FnMut(u32, Column<'_>)) {
        self.codepoints.visit(emit)
    }
    pub(super) fn visit_pairs(&self, skip: bool, emit: impl FnMut(u16, Column<'_>)) {
        (if skip { &self.skip_one } else { &self.adjacent }).visit(emit)
    }

    pub(super) fn visit(&self, mut emit: impl FnMut(Gram, Column<'_>)) {
        self.visit_pairs(false, |key, column| emit(Gram::Adjacent(key), column));
        self.visit_pairs(true, |key, column| emit(Gram::SkipOne(key), column));
    }
}

#[cfg(test)]
#[path = "bigram.test.rs"]
mod tests;
