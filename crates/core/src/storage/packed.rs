//! Immutable columns of segment-local bigram memberships.
use super::{Slots, bigram::GramBlock};

/// One directory per bigram channel. Successive ends delimit columns in the byte arena.
/// A column exactly as long as a full bitset is dense. Every sparse column is shorter.
#[derive(Default)]
pub(super) struct Packed {
    keys: Vec<u16>,
    ends: Vec<usize>,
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
        let key = blocks[0].pair;
        debug_assert!(self.keys.last().is_none_or(|&last| last < key));
        let start = self.data.len();
        let members: u64 = blocks.iter().map(|b| u64::from(b.bits.count_ones())).sum();
        if members < self.dense_bytes as u64 {
            let mut previous = 0;
            for slot in blocks.iter().flat_map(GramBlock::slots) {
                let mut gap = slot - previous;
                previous = slot;
                while gap >= 128 {
                    self.data.push((gap as u8) | 128);
                    gap >>= 7;
                }
                self.data.push(gap as u8);
                if self.data.len() - start >= self.dense_bytes {
                    break;
                }
            }
        }
        if self.data.len() == start || self.data.len() - start >= self.dense_bytes {
            self.data.truncate(start);
            self.data.resize(start + self.dense_bytes, 0);
            for block in blocks {
                let offset = start + (block.first_slot / 64) as usize * 8;
                self.data[offset..offset + 8].copy_from_slice(&block.bits.to_le_bytes());
            }
        }
        self.keys.push(key);
        self.ends.push(self.data.len());
    }

    pub(super) fn seal(&mut self) {
        self.data.shrink_to_fit();
        self.ends.shrink_to_fit();
        self.keys.shrink_to_fit();
    }

    fn column(&self, index: usize) -> Column<'_> {
        let start = index.checked_sub(1).map_or(0, |i| self.ends[i]);
        let bytes = &self.data[start..self.ends[index]];
        if bytes.len() == self.dense_bytes {
            Column::Dense(bytes)
        } else {
            Column::Sparse(bytes)
        }
    }

    pub(super) fn posting(&self, key: u16) -> Option<Column<'_>> {
        Some(self.column(self.keys.binary_search(&key).ok()?))
    }

    /// Inventory reports portable Roaring size as before. Decode one column at a time.
    pub(super) fn visit(&self, mut emit: impl FnMut(u16, &Slots)) {
        for (i, &key) in self.keys.iter().enumerate() {
            emit(key, &self.column(i).slots());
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

fn word_slots(words: impl Iterator<Item = u64>) -> Slots {
    Slots::from_sorted(
        words
            .enumerate()
            .flat_map(|(i, bits)| super::bigram::set_slots(i as u32 * 64, bits)),
    )
}

impl Column<'_> {
    pub(super) fn slots(self) -> Slots {
        match self {
            Self::Dense(bytes) => word_slots(words(bytes)),
            Self::Sparse(bytes) => Slots::from_sorted(positions(bytes)),
        }
    }

    fn length(self) -> usize {
        match self {
            Self::Dense(bytes) | Self::Sparse(bytes) => bytes.len(),
        }
    }

    pub(super) fn intersect(columns: &mut [Self]) -> Slots {
        columns.sort_unstable_by_key(|c| c.length());
        let (first, rest) = columns
            .split_first()
            .expect("query has at least one column");
        if rest.is_empty() {
            return first.slots();
        }
        match first {
            Self::Sparse(bytes) => {
                let mut slots: Vec<_> = positions(bytes).collect();
                for column in rest {
                    match column {
                        Self::Dense(bits) => {
                            slots.retain(|&slot| bits[slot as usize / 8] & (1 << (slot % 8)) != 0)
                        }
                        Self::Sparse(bytes) => {
                            let mut other = positions(bytes).peekable();
                            slots.retain(|slot| {
                                while other.next_if(|s| s < slot).is_some() {}
                                other.peek() == Some(slot)
                            });
                        }
                    }
                    if slots.is_empty() {
                        break;
                    }
                }
                Slots::from_sorted(slots.into_iter())
            }
            Self::Dense(bytes) => {
                // All columns in this segment have the same dense length; sparse columns sort first.
                let mut result: Vec<_> = words(bytes).collect();
                for column in rest {
                    let Self::Dense(bytes) = column else {
                        unreachable!()
                    };
                    let mut any = 0;
                    for (word, mask) in result.iter_mut().zip(words(bytes)) {
                        *word &= mask;
                        any |= *word;
                    }
                    if any == 0 {
                        return Slots::default();
                    }
                }
                word_slots(result.into_iter())
            }
        }
    }
}
