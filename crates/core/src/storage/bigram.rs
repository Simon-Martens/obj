//! Adjacent and skip-one byte pairs from the UTF-8 encoding of each Unicode-folded span.
use std::borrow::Cow;

use super::packed::{Column, Packed};
use crate::query::text::for_each_folded;
use crate::storage::{DictionaryBackend, GramDictionary, Slots};

const WORD_BITS: u32 = u64::BITS;
const PAIR_COUNT: usize = 1 << u16::BITS;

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
    backend: DictionaryBackend,
    postings: Option<Box<dyn GramDictionary>>,
}

// A complete 64-record word always fits in one batch, even if every byte pair occurs.
const BLOCKS_MAX: usize = 2 * PAIR_COUNT;

impl Channel {
    fn new(backend: DictionaryBackend) -> Self {
        Self {
            words: vec![0; PAIR_COUNT].into_boxed_slice(),
            touched: Vec::new(),
            blocks: Vec::new(),
            backend,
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
        let mut packed = Packed::new(count);
        if self.postings.is_some() {
            self.publish();
            // Spills were merged by pair. Reuse the cleared block buffer to pack one key at a time.
            self.postings.take().unwrap().visit(&mut |pair, slots| {
                for slot in slots.iter() {
                    let first_slot = slot & !63;
                    if self
                        .blocks
                        .last()
                        .is_none_or(|b| b.first_slot != first_slot)
                    {
                        self.blocks.push(GramBlock {
                            pair,
                            first_slot,
                            bits: 0,
                        });
                    }
                    self.blocks.last_mut().unwrap().bits |= 1 << (slot % 64);
                }
                packed.push(&self.blocks);
                self.blocks.clear();
            });
        } else {
            self.blocks.sort_unstable_by_key(|b| (b.pair, b.first_slot));
            for group in self.blocks.chunk_by(|a, b| a.pair == b.pair) {
                packed.push(group);
            }
            self.blocks.clear();
        }
        packed.seal();
        packed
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
                postings.merge(pair, slots);
            }
        } else {
            self.postings = Some(self.backend.gram_dictionary(entries));
        }
        self.blocks.clear();
    }
}

/// Worker-local staging buffers retained when each segment is sealed.
pub(crate) struct BigramBuilder {
    adjacent: Channel,
    skip_one: Channel,
    count: u32,
}

impl BigramBuilder {
    pub(crate) fn new(backend: DictionaryBackend) -> Self {
        Self {
            adjacent: Channel::new(backend),
            skip_one: Channel::new(backend),
            count: 0,
        }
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

    pub(crate) fn finish(&mut self, count: u32) -> BigramIndex {
        assert_eq!(self.count, count);
        if !count.is_multiple_of(WORD_BITS) {
            self.flush(count - 1);
        }
        self.count = 0;
        BigramIndex {
            adjacent: self.adjacent.finish(count),
            skip_one: self.skip_one.finish(count),
        }
    }
}

/// The two posting dictionaries for a sealed segment.
pub(crate) struct BigramIndex {
    adjacent: Packed,
    skip_one: Packed,
}

impl BigramIndex {
    pub(crate) fn candidates(&self, keys: &[Gram], input: Option<&Slots>) -> Cow<'_, Slots> {
        assert!(!keys.is_empty());
        let mut columns = Vec::with_capacity(keys.len());
        for &key in keys {
            let slots = match key {
                Gram::Adjacent(pair) => self.adjacent.posting(pair),
                Gram::SkipOne(pair) => self.skip_one.posting(pair),
            };
            let Some(slots) = slots else {
                return Cow::Owned(Slots::default());
            };
            columns.push(slots);
        }
        Cow::Owned(Column::intersect(&mut columns, input))
    }

    pub(crate) fn visit(&self, mut emit: impl FnMut(Gram, &Slots)) {
        self.adjacent
            .visit(|pair, slots| emit(Gram::Adjacent(pair), slots));
        self.skip_one
            .visit(|pair, slots| emit(Gram::SkipOne(pair), slots));
    }
}

#[cfg(test)]
#[path = "bigram.test.rs"]
mod tests;
