//! Exact Unicode scalars and adjacent and skip-one byte pairs from each folded text span.
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
};

use super::packed::{Column, Packed, PackedBuilder, PackedKey};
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

/// Keep the scalar and gram callbacks separate so the ASCII loop specializes both updates.
#[inline]
fn visit_span<T>(
    target: &mut T,
    span: &str,
    mut on_scalar: impl FnMut(&mut T, char),
    mut on_gram: impl FnMut(&mut T, Gram),
) {
    let mut pairs = PairWalker::default();
    if span.is_ascii() {
        for byte in span.bytes() {
            on_scalar(target, char::from(byte));
            pairs.push(byte.to_ascii_lowercase(), |gram| on_gram(target, gram));
        }
    } else {
        for scalar in span.chars() {
            on_scalar(target, scalar);
            let mut walk = |byte| pairs.push(byte, |gram| on_gram(target, gram));
            if scalar.is_ascii() {
                walk((scalar as u8).to_ascii_lowercase());
            } else {
                crate::query::text::fold_scalar(scalar, |folded| {
                    folded.encode_utf8(&mut [0; 4]).bytes().for_each(&mut walk);
                });
            }
        }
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
        assert_ne!(mask, 0);
        let key = u32::from(ch);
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

    fn finish_btree(&mut self) -> BTreeMap<K, Slots> {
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
    backend: FtsBackend,
    #[cfg(feature = "file-ingestion")]
    carry: Option<(std::sync::Arc<ProjectedTextWord>, u8, u8)>,
    count: u32,
}

#[cfg(feature = "file-ingestion")]
const TERM_PAGE_SIZE: usize = 256;
#[cfg(feature = "file-ingestion")]
const CODEPOINT_BASE: u32 = 2 * PAIR_COUNT as u32;

#[cfg(feature = "file-ingestion")]
const _: () = {
    assert!(TERM_PAGE_SIZE.is_power_of_two());
    assert!((2 * PAIR_COUNT).is_multiple_of(TERM_PAGE_SIZE));
    assert!((2 * PAIR_COUNT) / TERM_PAGE_SIZE < u16::MAX as usize);
    assert!(CODEPOINT_BASE == 2 * PAIR_COUNT as u32);
    assert!(CODEPOINT_BASE.checked_add(char::MAX as u32).is_some());
};

/// Slot masks from at most 64 contiguous projected rows, before destination slots are assigned.
#[cfg(feature = "file-ingestion")]
pub(crate) struct ProjectedTextWord {
    terms: Vec<(u32, u64)>,
}

/// Worker-local pages for byte pairs occurring in a read batch, plus exact scalar masks.
#[cfg(feature = "file-ingestion")]
pub(crate) struct TextWordScratch {
    /// Page zero holds Latin-1 scalar masks. Other pages serve the two byte-pair channels.
    pages: Box<[u16]>,
    words: Vec<[u64; TERM_PAGE_SIZE]>,
    active_pages: Vec<usize>,
    others: HashMap<u32, u64>,
}

#[cfg(feature = "file-ingestion")]
impl TextWordScratch {
    pub(crate) fn new() -> Self {
        Self {
            pages: vec![u16::MAX; 2 * PAIR_COUNT / TERM_PAGE_SIZE].into_boxed_slice(),
            words: vec![[0; TERM_PAGE_SIZE]],
            active_pages: Vec::new(),
            others: HashMap::new(),
        }
    }

    #[cold]
    fn new_page(&mut self, page_index: usize) -> usize {
        let page = self.active_pages.len() + 1;
        assert!(page_index < self.pages.len());
        assert!(page < usize::from(u16::MAX));
        assert_eq!(self.pages[page_index], u16::MAX);
        assert!(page <= self.words.len());
        self.active_pages.push(page_index);
        self.pages[page_index] = page as u16;
        if page == self.words.len() {
            self.words.push([0; TERM_PAGE_SIZE]);
        }
        page
    }

    #[inline]
    fn pair(&mut self, key: usize, bit: u64) {
        assert!(key < CODEPOINT_BASE as usize);
        let page_index = key / TERM_PAGE_SIZE;
        assert!(page_index < self.pages.len());
        let page = self.pages[page_index];
        let page = if page == u16::MAX {
            self.new_page(page_index)
        } else {
            page as usize
        };
        debug_assert!(page < usize::from(u16::MAX));
        self.words[page][key % TERM_PAGE_SIZE] |= bit;
    }

    pub(super) fn add(&mut self, slot: usize, text: &str) {
        assert!(slot < WORD_BITS as usize);
        let bit = 1 << slot;
        visit_span(
            self,
            text,
            |scratch, scalar| {
                if (scalar as usize) < TERM_PAGE_SIZE {
                    scratch.words[0][scalar as usize] |= bit;
                } else {
                    *scratch.others.entry(scalar as u32).or_default() |= bit;
                }
            },
            |scratch, gram| match gram {
                Gram::Adjacent(key) => scratch.pair(usize::from(key), bit),
                Gram::SkipOne(key) => scratch.pair(PAIR_COUNT + usize::from(key), bit),
            },
        );
    }

    pub(super) fn take_word(&mut self) -> ProjectedTextWord {
        assert!(self.active_pages.len() < self.words.len());
        let mut terms = Vec::new();
        for (key, bits) in self.words[0].iter_mut().enumerate() {
            if *bits != 0 {
                terms.push((CODEPOINT_BASE + key as u32, std::mem::take(bits)));
            }
        }
        terms.extend(
            self.others
                .drain()
                .map(|(key, bits)| (CODEPOINT_BASE + key, bits)),
        );
        for page_id in self.active_pages.drain(..) {
            let page = std::mem::replace(&mut self.pages[page_id], u16::MAX);
            assert_ne!(page, u16::MAX);
            assert_ne!(page, 0);
            for (offset, bits) in self.words[usize::from(page)].iter_mut().enumerate() {
                if *bits != 0 {
                    terms.push((
                        (page_id * TERM_PAGE_SIZE + offset) as u32,
                        std::mem::take(bits),
                    ));
                }
            }
        }
        ProjectedTextWord { terms }
    }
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
            codepoints: CodepointChannel::new(),
            backend,
            #[cfg(feature = "file-ingestion")]
            carry: None,
            count: 0,
        };
        assert_eq!(builder.count, 0);
        assert_eq!(builder.backend, backend);
        builder
    }

    pub(crate) fn reset(&mut self) {
        #[cfg(feature = "file-ingestion")]
        {
            self.carry = None;
        }
        self.adjacent.reset();
        self.skip_one.reset();
        self.codepoints.reset();
        self.count = 0;
    }

    #[cfg(feature = "file-ingestion")]
    /// The first projected row owns this window. At most one following word can receive its tail.
    pub(super) fn add_word(
        &mut self,
        slot: u32,
        word: std::sync::Arc<ProjectedTextWord>,
        start: u8,
        end: u8,
    ) {
        assert!(self.carry.is_none());
        assert_eq!(slot, self.count);
        assert!(start < end);
        assert!(u32::from(end) <= WORD_BITS);
        let shift = slot % WORD_BITS;
        let head = (WORD_BITS - shift).min(u32::from(end - start));
        let middle = start + head as u8;
        self.apply_window(&word, start, middle, shift);
        if middle < end {
            self.carry = Some((word, middle, end));
        }
    }

    #[cfg(feature = "file-ingestion")]
    fn apply_window(&mut self, word: &ProjectedTextWord, start: u8, end: u8, shift: u32) {
        let slot_count = u32::from(end - start);
        assert!(slot_count > 0);
        assert!(shift + slot_count <= WORD_BITS);
        let filter = u64::MAX >> (WORD_BITS - slot_count);
        for &(key, source) in &word.terms {
            let mask = ((source >> start) & filter) << shift;
            if mask == 0 {
                continue;
            }
            if key < PAIR_COUNT as u32 {
                self.adjacent.add(key as u16, mask);
            } else if key < CODEPOINT_BASE {
                self.skip_one.add(key as u16, mask);
            } else {
                self.codepoints
                    .add(char::from_u32(key - CODEPOINT_BASE).unwrap(), mask);
            }
        }
    }

    pub(crate) fn add_span(&mut self, slot: u32, span: &str) {
        assert_eq!(slot, self.count);
        let bit = 1 << (slot % WORD_BITS);
        #[cfg(feature = "file-ingestion")]
        assert!(self.carry.is_none());
        visit_span(
            self,
            span,
            |builder, scalar| builder.codepoints.add(scalar, bit),
            |builder, gram| match gram {
                Gram::Adjacent(pair) => builder.adjacent.add(pair, bit),
                Gram::SkipOne(pair) => builder.skip_one.add(pair, bit),
            },
        );
    }

    pub(crate) fn finish_record(&mut self, slot: u32) {
        assert_eq!(slot, self.count);
        self.count += 1;
        if self.count.is_multiple_of(WORD_BITS) {
            self.flush(slot);
            #[cfg(feature = "file-ingestion")]
            if let Some((word, start, end)) = self.carry.take() {
                self.apply_window(&word, start, end, 0);
            }
        }
    }

    fn flush(&mut self, last_slot: u32) {
        let first_slot = last_slot - last_slot % WORD_BITS;
        self.adjacent.flush(first_slot);
        self.skip_one.flush(first_slot);
        self.codepoints.flush(first_slot);
    }

    pub(super) fn finish(&mut self, count: u32) -> BigramIndex {
        #[cfg(feature = "file-ingestion")]
        assert!(self.carry.is_none());
        assert_eq!(self.count, count);
        if !count.is_multiple_of(WORD_BITS) {
            self.flush(count - 1);
        }
        assert!(self.adjacent.touched.is_empty());
        assert!(self.skip_one.touched.is_empty());
        debug_assert!(self.codepoints.latin1.iter().all(|&word| word == 0));
        assert!(self.codepoints.other.is_empty());
        self.count = 0;
        let index = match self.backend {
            FtsBackend::Packed => BigramIndex::Packed {
                adjacent: self.adjacent.staged.finish(count),
                skip_one: self.skip_one.staged.finish(count),
                codepoints: self.codepoints.staged.finish(count),
            },
            FtsBackend::BTree => BigramIndex::BTree {
                adjacent: self.adjacent.staged.finish_btree(),
                skip_one: self.skip_one.staged.finish_btree(),
                codepoints: self.codepoints.staged.finish_btree(),
            },
        };
        assert_eq!(self.count, 0);
        assert!(self.adjacent.staged.blocks.is_empty());
        assert!(self.skip_one.staged.blocks.is_empty());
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

/// Physical storage backing for one segment's folded bigrams and exact Unicode scalars.
pub(crate) enum BigramIndex {
    /// Packed sparse LEB128 / dense bitset columns (default, mmap-ready).
    Packed {
        adjacent: Packed,
        skip_one: Packed,
        codepoints: Packed<u32>,
    },
    /// Legacy `BTreeMap<u16, Slots>` channels retained for perf comparisons.
    BTree {
        adjacent: BTreeMap<u16, Slots>,
        skip_one: BTreeMap<u16, Slots>,
        codepoints: BTreeMap<u32, Slots>,
    },
}

/// Channel views retained while writing the segment directory and payload.
#[cfg(feature = "file-ingestion")]
pub(crate) struct PackedFtsChannels<'a> {
    pub(crate) adjacent: Cow<'a, Packed>,
    pub(crate) skip_one: Cow<'a, Packed>,
    pub(crate) codepoints: Cow<'a, Packed<u32>>,
}

#[cfg(feature = "file-ingestion")]
impl BigramIndex {
    pub(crate) fn from_packed(adjacent: Packed, skip_one: Packed, codepoints: Packed<u32>) -> Self {
        assert_eq!(adjacent.dense_bytes(), skip_one.dense_bytes());
        assert_eq!(adjacent.dense_bytes(), codepoints.dense_bytes());
        Self::Packed {
            adjacent,
            skip_one,
            codepoints,
        }
    }

    pub(crate) fn as_packed_channels(&self, record_count: u32) -> PackedFtsChannels<'_> {
        fn pack<K: PackedKey>(map: &BTreeMap<K, Slots>, count: u32) -> Packed<K> {
            let mut builder = PackedBuilder::new(count);
            for (&key, slots) in map {
                builder.push_slots(key, slots);
            }
            builder.seal()
        }
        match self {
            Self::Packed {
                adjacent,
                skip_one,
                codepoints,
            } => PackedFtsChannels {
                adjacent: Cow::Borrowed(adjacent),
                skip_one: Cow::Borrowed(skip_one),
                codepoints: Cow::Borrowed(codepoints),
            },
            Self::BTree {
                adjacent,
                skip_one,
                codepoints,
            } => PackedFtsChannels {
                adjacent: Cow::Owned(pack(adjacent, record_count)),
                skip_one: Cow::Owned(pack(skip_one, record_count)),
                codepoints: Cow::Owned(pack(codepoints, record_count)),
            },
        }
    }

    #[cfg(test)]
    pub(crate) fn is_mapped(&self) -> bool {
        match self {
            Self::Packed {
                adjacent,
                skip_one,
                codepoints,
            } => adjacent.is_mapped() && skip_one.is_mapped() && codepoints.is_mapped(),
            Self::BTree { .. } => false,
        }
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
    codepoints: &'a BTreeMap<u32, Slots>,
    scalar_keys: &[u32],
    keys: &[Gram],
    input: Option<&Slots>,
) -> Cow<'a, Slots> {
    assert!(!keys.is_empty() || !scalar_keys.is_empty());
    if input.is_some_and(Slots::is_empty) {
        return Cow::Owned(Slots::default());
    }
    let mut postings = keys
        .iter()
        .map(|&key| btree_posting(adjacent, skip_one, key))
        .chain(scalar_keys.iter().map(|key| codepoints.get(key)));
    if keys.len() + scalar_keys.len() == 1 && input.is_none() {
        return postings
            .next()
            .flatten()
            .map_or_else(|| Cow::Owned(Slots::default()), Cow::Borrowed);
    }
    let expected = keys.len() + scalar_keys.len() + usize::from(input.is_some());
    let mut sets: Vec<&Slots> = Vec::with_capacity(expected);
    if let Some(input) = input {
        sets.push(input);
    }
    for posting in postings {
        let Some(posting) = posting else {
            return Cow::Owned(Slots::default());
        };
        sets.push(posting);
    }
    assert_eq!(sets.len(), expected);
    Cow::Owned(intersect_slots(&mut sets))
}

impl BigramIndex {
    pub(super) fn candidates(
        &self,
        keys: &[Gram],
        scalar_keys: &[u32],
        input: Option<&Slots>,
    ) -> Cow<'_, Slots> {
        assert!(!keys.is_empty() || !scalar_keys.is_empty());
        let result = match self {
            Self::Packed {
                adjacent,
                skip_one,
                codepoints,
            } => packed_candidates(adjacent, skip_one, codepoints, scalar_keys, keys, input),
            Self::BTree {
                adjacent,
                skip_one,
                codepoints,
            } => btree_candidates(adjacent, skip_one, codepoints, scalar_keys, keys, input),
        };
        if let Some(input) = input {
            assert!(result.len() <= input.len());
        }
        result
    }

    pub(super) fn visit_codepoints(&self, mut emit: impl FnMut(u32, GramColumn<'_>)) {
        match self {
            Self::Packed { codepoints, .. } => {
                codepoints.visit(|key, column| emit(key, GramColumn::Packed(column)))
            }
            Self::BTree { codepoints, .. } => {
                for (&key, slots) in codepoints {
                    emit(key, GramColumn::BTree(slots));
                }
            }
        }
    }

    pub(super) fn visit_pairs(&self, skip: bool, mut emit: impl FnMut(u16, GramColumn<'_>)) {
        match self {
            Self::Packed {
                adjacent, skip_one, ..
            } => {
                let pairs = if skip { skip_one } else { adjacent };
                pairs.visit(|key, column| emit(key, GramColumn::Packed(column)));
            }
            Self::BTree {
                adjacent, skip_one, ..
            } => {
                let pairs = if skip { skip_one } else { adjacent };
                for (&key, slots) in pairs {
                    emit(key, GramColumn::BTree(slots));
                }
            }
        }
    }

    pub(super) fn visit(&self, mut emit: impl FnMut(Gram, GramColumn<'_>)) {
        self.visit_pairs(false, |key, column| emit(Gram::Adjacent(key), column));
        self.visit_pairs(true, |key, column| emit(Gram::SkipOne(key), column));
    }
}

#[cfg(test)]
#[path = "bigram.test.rs"]
mod tests;
