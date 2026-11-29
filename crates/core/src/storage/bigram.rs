//! Unicode bigram construction adapted from Objekte's native in-memory builder.
//! Each segment has independent adjacent and skip-1 posting dictionaries.

use std::{borrow::Cow, collections::HashMap};

use crate::query::text::for_each_folded;
use crate::storage::{DictionaryBackend, GramDictionary, Slots};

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

pub(super) fn query_keys(folded: &str) -> Vec<u64> {
    #[cfg(test)]
    tests::PREPARATIONS.set(tests::PREPARATIONS.get() + 1);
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
struct Channel {
    words: HashMap<u64, u64>,
    blocks: Vec<GramBlock>,
    backend: DictionaryBackend,
    postings: Option<Box<dyn GramDictionary>>,
}

// Limits apply to each of the two channels of an active segment worker.
const WORDS_MAX: usize = 16_384;
const BLOCKS_MAX: usize = 131_072;

impl Channel {
    fn new(backend: DictionaryBackend) -> Self {
        Self {
            words: HashMap::new(),
            blocks: Vec::new(),
            backend,
            postings: None,
        }
    }

    #[inline]
    fn add(&mut self, pair: u64, bit: u64, first_slot: u32) {
        if self.words.len() == WORDS_MAX {
            // Publish before resuming this word. Later occurrences of this pair
            // may overlap the published slots and are combined by set union.
            self.spill_word(first_slot);
        }
        *self.words.entry(pair).or_default() |= bit;
    }

    #[cold]
    fn spill_word(&mut self, first_slot: u32) {
        self.flush(first_slot);
        self.publish();
    }

    fn flush(&mut self, first_slot: u32) {
        if self.blocks.len() + self.words.len() > BLOCKS_MAX {
            self.publish();
        }
        self.blocks
            .extend(self.words.drain().map(|(pair, bits)| GramBlock {
                pair,
                first_slot,
                bits,
            }));
    }

    fn finish(&mut self) -> Box<dyn GramDictionary> {
        self.publish();
        self.postings
            .take()
            .expect("publishing creates the dictionary")
    }

    fn publish(&mut self) {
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
pub(super) struct BigramBuilder {
    adjacent: Channel,
    skip_one: Channel,
    count: u32,
}

impl BigramBuilder {
    pub(super) fn new(backend: DictionaryBackend) -> Self {
        Self {
            adjacent: Channel::new(backend),
            skip_one: Channel::new(backend),
            count: 0,
        }
    }

    pub(super) fn add_span(&mut self, slot: u32, span: &str) {
        assert_eq!(slot, self.count);
        let bit = 1 << (slot % WORD_BITS);
        for_each_folded(
            span,
            pair_walker(|skip, pair| {
                let channel = if skip {
                    &mut self.skip_one
                } else {
                    &mut self.adjacent
                };
                channel.add(pair, bit, slot - slot % WORD_BITS);
            }),
        );
    }

    pub(super) fn finish_record(&mut self, slot: u32) {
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
        BigramIndex {
            adjacent: self.adjacent.finish(),
            skip_one: self.skip_one.finish(),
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
