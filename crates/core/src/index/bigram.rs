//! Unicode bigram construction adapted from Objekte's native in-memory builder.
//! Each segment has independent adjacent and skip-1 posting dictionaries.

use std::{borrow::Cow, collections::HashMap};

use crate::query::text::for_each_folded;
use crate::storage::{Backend, GramDictionary, Slots};

const SCALAR_BITS: u32 = 21;
const SKIP_ONE: u64 = 1 << (2 * SCALAR_BITS);
const WORD_BITS: u32 = u64::BITS;

/// Visit pairs in one folded span. A fresh walker resets both positions.
fn pair_walker(mut emit: impl FnMut(bool, u64)) -> impl FnMut(char) {
    let mut previous = None;
    let mut before_previous = None;
    move |scalar| {
        let pair = |left: char| (u64::from(left) << SCALAR_BITS) | u64::from(scalar);
        if let Some(left) = previous {
            emit(false, pair(left));
        }
        if let Some(left) = before_previous {
            emit(true, pair(left));
        }
        before_previous = previous.replace(scalar);
    }
}

pub(crate) fn query_keys(folded: &str) -> Vec<u64> {
    let mut keys = Vec::new();
    folded.chars().for_each(pair_walker(|skip, pair| {
        keys.push(if skip { SKIP_ONE | pair } else { pair });
    }));
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// The slots containing one pair in a consecutive group of up to 64 records.
struct GramBlock {
    pair: u64,
    first_slot: u32,
    bits: u64,
}

/// One channel accumulates record bits before publishing ordered postings.
#[derive(Default)]
struct Channel {
    words: HashMap<u64, u64>,
    blocks: Vec<GramBlock>,
}

impl Channel {
    fn flush(&mut self, first_slot: u32) {
        self.blocks
            .extend(self.words.drain().map(|(pair, bits)| GramBlock {
                pair,
                first_slot,
                bits,
            }));
        // Bound retained scratch after an exceptionally diverse block of text.
        if self.words.capacity() > 16_384 {
            self.words.shrink_to(4_096);
        }
    }

    fn finish(mut self, backend: Backend) -> Box<dyn GramDictionary> {
        self.blocks
            .sort_unstable_by_key(|block| (block.pair, block.first_slot));
        let entries = self.blocks.chunk_by(|a, b| a.pair == b.pair).map(|blocks| {
            // First slots increase across blocks. Within each word, consume the lowest bit first.
            let members = blocks.iter().flat_map(|block| {
                let mut bits = block.bits;
                std::iter::from_fn(move || {
                    if bits == 0 {
                        return None;
                    }
                    let offset = bits.trailing_zeros();
                    bits &= bits - 1;
                    Some(block.first_slot + offset)
                })
            });
            (blocks[0].pair, Slots::from_sorted(members))
        });
        backend.gram_dictionary(entries)
    }
}

/// Construction state for a single segment, discarded when its dictionaries are sealed.
#[derive(Default)]
pub(super) struct BigramBuilder {
    adjacent: Channel,
    skip_one: Channel,
    count: u32,
}

impl BigramBuilder {
    pub(super) fn add_record<'a>(&mut self, slot: u32, spans: impl Iterator<Item = &'a str>) {
        assert_eq!(slot, self.count);
        let bit = 1 << (slot % WORD_BITS);
        for span in spans {
            for_each_folded(
                span,
                pair_walker(|skip, pair| {
                    let channel = if skip {
                        &mut self.skip_one
                    } else {
                        &mut self.adjacent
                    };
                    *channel.words.entry(pair).or_default() |= bit;
                }),
            );
        }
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

    pub(super) fn finish(mut self, count: u32, backend: Backend) -> BigramIndex {
        assert_eq!(self.count, count);
        if !count.is_multiple_of(WORD_BITS) {
            self.flush(count - 1);
        }
        BigramIndex {
            adjacent: self.adjacent.finish(backend),
            skip_one: self.skip_one.finish(backend),
        }
    }
}

/// The two posting dictionaries for a sealed segment.
pub(super) struct BigramIndex {
    adjacent: Box<dyn GramDictionary>,
    skip_one: Box<dyn GramDictionary>,
}

impl BigramIndex {
    pub(super) fn candidates(&self, keys: &[u64]) -> Cow<'_, Slots> {
        assert!(!keys.is_empty());
        let mut columns = Vec::with_capacity(keys.len());
        for &key in keys {
            let store = if key & SKIP_ONE == 0 {
                &self.adjacent
            } else {
                &self.skip_one
            };
            let Some(slots) = store.posting(key & !SKIP_ONE) else {
                return Cow::Owned(Slots::default());
            };
            columns.push(slots);
        }
        columns.sort_unstable_by_key(|slots| slots.len());
        let mut result = Cow::Borrowed(columns[0]);
        for slots in &columns[1..] {
            result.to_mut().intersect(slots);
            if result.is_empty() {
                break;
            }
        }
        result
    }

    pub(super) fn visit(&self, mut emit: impl FnMut(u64, &Slots)) {
        self.adjacent.visit(&mut emit);
        self.skip_one
            .visit(&mut |pair, slots| emit(SKIP_ONE | pair, slots));
    }
}

#[cfg(test)]
#[path = "bigram.test.rs"]
mod tests;
