//! Immutable columns of segment-local bigram memberships.
use super::{Slots, bigram::GramBlock};

/// One directory per bigram channel. Successive ends delimit columns in the byte arena.
/// A column exactly as long as a full bitset is dense. Every sparse column is shorter.
#[derive(Default)]
pub(super) struct Packed {
    keys: Vec<u16>,
    ends: Vec<u32>,
    data: Vec<u8>,
    dense_bytes: usize,
}

impl Packed {
    pub(super) fn new(count: u32) -> Self {
        Self {
            dense_bytes: count.div_ceil(64) as usize * 8,
            ..Self::default()
        }
    }

    pub(super) fn push(&mut self, blocks: &[GramBlock]) {
        debug_assert!(!blocks.is_empty());
        debug_assert!(
            blocks
                .iter()
                .all(|block| block.first_slot.is_multiple_of(64))
        );
        debug_assert!(
            blocks
                .windows(2)
                .all(|pair| pair[0].first_slot < pair[1].first_slot)
        );
        let key = blocks[0].pair;
        let members: u64 = blocks
            .iter()
            .map(|block| u64::from(block.bits.count_ones()))
            .sum();
        if !self.push_sparse(members, blocks.iter().flat_map(GramBlock::slots)) {
            let bytes = self.dense_column();
            for block in blocks {
                let offset = (block.first_slot / 64) as usize * 8;
                bytes[offset..offset + 8].copy_from_slice(&block.bits.to_le_bytes());
            }
        }
        self.finish_column(key);
    }

    pub(super) fn push_slots(&mut self, key: u16, slots: &Slots) {
        if !self.push_sparse(slots.len(), slots.iter()) {
            let bytes = self.dense_column();
            if let Slots::Dense { words, .. } = slots {
                assert!(words.len() <= bytes.len() / 8);
                for (target, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(words) {
                    target.copy_from_slice(&word.to_le_bytes());
                }
            } else {
                for slot in slots.iter() {
                    bytes[(slot / 8) as usize] |= 1 << (slot % 8);
                }
            }
        }
        self.finish_column(key);
    }

    fn push_sparse(&mut self, members: u64, slots: impl Iterator<Item = u32>) -> bool {
        assert!(members > 0);
        if members >= self.dense_bytes as u64 {
            return false;
        }
        let start = self.data.len();
        let mut previous = 0;
        for slot in slots {
            let mut gap = slot - previous;
            previous = slot;
            while gap >= 128 {
                self.data.push((gap as u8) | 128);
                gap >>= 7;
            }
            self.data.push(gap as u8);
            if self.data.len() - start >= self.dense_bytes {
                self.data.truncate(start);
                return false;
            }
        }
        true
    }

    fn dense_column(&mut self) -> &mut [u8] {
        let start = self.data.len();
        self.data.resize(start + self.dense_bytes, 0);
        &mut self.data[start..]
    }

    fn finish_column(&mut self, key: u16) {
        debug_assert!(self.keys.last().is_none_or(|&last| last < key));
        self.keys.push(key);
        self.ends
            .push(u32::try_from(self.data.len()).expect("segment bigram arena exceeds u32"));
    }

    pub(super) fn seal(&mut self) {
        self.data.shrink_to_fit();
        self.ends.shrink_to_fit();
        self.keys.shrink_to_fit();
    }

    fn column(&self, index: usize) -> Column<'_> {
        let start = index.checked_sub(1).map_or(0, |i| self.ends[i]);
        let bytes = &self.data[start as usize..self.ends[index] as usize];
        if bytes.len() == self.dense_bytes {
            Column::Dense(bytes)
        } else {
            Column::Sparse(bytes)
        }
    }

    pub(super) fn posting(&self, key: u16) -> Option<Column<'_>> {
        Some(self.column(self.keys.binary_search(&key).ok()?))
    }

    /// Visit stored column bytes without materializing their postings.
    pub(super) fn visit(&self, mut emit: impl FnMut(u16, Column<'_>)) {
        for (i, &key) in self.keys.iter().enumerate() {
            emit(key, self.column(i));
        }
    }
}

/// Borrowed membership bits or ascending slot IDs encoded as unsigned LEB128 gaps.
#[derive(Clone, Copy)]
pub(super) enum Column<'a> {
    Dense(&'a [u8]),
    Sparse(&'a [u8]),
}

fn positions(mut bytes: &[u8]) -> impl Iterator<Item = u32> {
    let mut slot = 0;
    std::iter::from_fn(move || {
        let mut gap = 0;
        let mut shift = 0;
        loop {
            let (&byte, rest) = bytes.split_first()?;
            bytes = rest;
            gap |= u32::from(byte & 127) << shift;
            if byte < 128 {
                slot += gap;
                return Some(slot);
            }
            shift += 7;
        }
    })
}

fn words(bytes: &[u8]) -> impl Iterator<Item = u64> + '_ {
    bytes
        .as_chunks::<8>()
        .0
        .iter()
        .map(|word| u64::from_le_bytes(*word))
}

impl Column<'_> {
    pub(super) fn slots(self) -> Slots {
        match self {
            Self::Dense(bytes) => Slots::from_words(words(bytes).collect()),
            Self::Sparse(bytes) => Slots::from_sorted(positions(bytes)),
        }
    }

    pub(super) fn members(self) -> u64 {
        match self {
            Self::Dense(bytes) => words(bytes).map(|word| u64::from(word.count_ones())).sum(),
            // Only the last byte of each LEB128 gap has a clear high bit.
            Self::Sparse(bytes) => bytes.iter().filter(|&&byte| byte < 128).count() as u64,
        }
    }

    pub(super) fn length(self) -> usize {
        match self {
            Self::Dense(bytes) | Self::Sparse(bytes) => bytes.len(),
        }
    }

    pub(super) fn intersect(columns: &mut [Self], input: Option<&Slots>) -> Slots {
        columns.sort_unstable_by_key(|c| c.length());
        let (first, rest) = columns
            .split_first()
            .expect("query has at least one column");
        let (mut result, remaining) = match input {
            Some(input)
                if matches!(first, Self::Dense(_)) || input.len() <= first.length() as u64 =>
            {
                (input.clone(), &columns[..])
            }
            _ => {
                let mut set = first.slots();
                if let Some(input) = input {
                    set.intersect(input);
                }
                (set, rest)
            }
        };
        for column in remaining {
            if result.is_empty() {
                break;
            }
            match column {
                Self::Sparse(b) => result.intersect_sparse(positions(b)),
                Self::Dense(b) => {
                    let words = b.as_chunks::<8>().0;
                    result.intersect_words(words.len(), |i| u64::from_le_bytes(words[i]));
                }
            }
        }
        result
    }
}
