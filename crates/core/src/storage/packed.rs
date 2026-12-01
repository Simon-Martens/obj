//! Immutable columns of segment-local text postings, backed by owned or `mmap`ped bytes.
use std::sync::Arc;

use super::{Slots, bigram::SlotBlock, flat::FlatBytes};
#[cfg(feature = "file-ingestion")]
use crate::Error;

/// Integer key encoding used by a packed posting directory.
pub(crate) trait PackedKey: Copy + Ord + Default {
    fn write_le(self, bytes: &mut Vec<u8>);

    fn read_le(bytes: &[u8]) -> Self;
}

impl PackedKey for u16 {
    fn write_le(self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(&self.to_le_bytes());
    }

    fn read_le(bytes: &[u8]) -> Self {
        Self::from_le_bytes(bytes.try_into().unwrap())
    }
}

impl PackedKey for u32 {
    fn write_le(self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(&self.to_le_bytes());
    }

    fn read_le(bytes: &[u8]) -> Self {
        Self::from_le_bytes(bytes.try_into().unwrap())
    }
}

const END_BYTES: usize = size_of::<u32>();

const _: () = {
    assert!(size_of::<u16>() == 2);
    assert!(END_BYTES == 4);
};

/// Mutable builder accumulating sorted posting columns before sealing into one flat `Packed`
/// buffer.
#[derive(Default)]
pub(super) struct PackedBuilder<K: PackedKey = u16> {
    keys: Vec<K>,
    ends: Vec<u32>,
    data: Vec<u8>,
    dense_bytes: usize,
}

/// Immutable text posting channel backed by either owned memory or an `mmap`ped segment file.
///
/// Layout inside `bytes`:
/// - `keys`: `count` sorted little-endian integer keys
/// - `ends`: `count` little-endian `u32` end offsets into `data`
/// - `data`: concatenated sparse LEB128 or dense bitset columns
#[derive(Clone)]
pub(crate) struct Packed<K: PackedKey = u16> {
    key: std::marker::PhantomData<K>,
    bytes: FlatBytes,
    count: u32,
    ends_start: usize,
    data_start: usize,
    dense_bytes: usize,
}

impl<K: PackedKey> PackedBuilder<K> {
    pub(super) fn new(count: u32) -> Self {
        let dense_bytes = count.div_ceil(64) as usize * 8;
        assert!(dense_bytes.is_multiple_of(8));
        Self {
            dense_bytes,
            ..Self::default()
        }
    }

    pub(super) fn push(&mut self, blocks: &[SlotBlock<K>]) {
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
        let key = blocks[0].key;
        let members: u64 = blocks
            .iter()
            .map(|block| u64::from(block.bits.count_ones()))
            .sum();
        if !self.push_sparse(members, blocks.iter().flat_map(SlotBlock::slots)) {
            let bytes = self.dense_column();
            for block in blocks {
                let offset = (block.first_slot / 64) as usize * 8;
                bytes[offset..offset + 8].copy_from_slice(&block.bits.to_le_bytes());
            }
        }
        self.finish_column(key);
    }

    pub(super) fn push_slots(&mut self, key: K, slots: &Slots) {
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

    fn finish_column(&mut self, key: K) {
        debug_assert!(self.keys.last().is_none_or(|&last| last < key));
        self.keys.push(key);
        self.ends
            .push(u32::try_from(self.data.len()).expect("segment bigram arena exceeds u32"));
    }

    /// Pack keys, ends, and data into one contiguous little-endian `FlatBytes` buffer.
    pub(super) fn seal(self) -> Packed<K> {
        assert_eq!(self.keys.len(), self.ends.len());
        if self.keys.is_empty() {
            assert!(self.data.is_empty());
            return Packed::empty(self.dense_bytes);
        }
        let count = u32::try_from(self.keys.len()).expect("bigram count exceeds u32");
        let ends_start = self.keys.len() * size_of::<K>();
        let data_start = ends_start + self.ends.len() * END_BYTES;
        let total = data_start + self.data.len();
        let mut buf = Vec::with_capacity(total);
        for key in &self.keys {
            key.write_le(&mut buf);
        }
        for end in &self.ends {
            buf.extend_from_slice(&end.to_le_bytes());
        }
        buf.extend_from_slice(&self.data);
        assert_eq!(buf.len(), total);
        Packed {
            key: std::marker::PhantomData,
            bytes: FlatBytes::Owned(Arc::from(buf)),
            count,
            ends_start,
            data_start,
            dense_bytes: self.dense_bytes,
        }
    }
}

impl<K: PackedKey> Packed<K> {
    pub(super) fn empty(dense_bytes: usize) -> Self {
        assert!(dense_bytes.is_multiple_of(8));
        Self {
            key: std::marker::PhantomData,
            bytes: FlatBytes::Owned(Arc::from([])),
            count: 0,
            ends_start: 0,
            data_start: 0,
            dense_bytes,
        }
    }

    /// Reconstruct a validated `Packed` channel over owned or `mmap`ped bytes without copying.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn from_bytes(
        bytes: FlatBytes,
        count: u32,
        dense_bytes: usize,
    ) -> Result<Self, Error> {
        if !dense_bytes.is_multiple_of(8) {
            return Err(Error::Storage(
                "packed FTS dense_bytes not 8-byte aligned".into(),
            ));
        }
        let slice = bytes.as_slice();
        if count == 0 {
            if !slice.is_empty() {
                return Err(Error::Storage("corrupt empty packed FTS channel".into()));
            }
            return Ok(Self {
                key: std::marker::PhantomData,
                bytes,
                count: 0,
                ends_start: 0,
                data_start: 0,
                dense_bytes,
            });
        }
        let ends_start = (count as usize)
            .checked_mul(size_of::<K>())
            .ok_or_else(|| Error::Storage("packed FTS key count overflow".into()))?;
        let ends_len = (count as usize)
            .checked_mul(END_BYTES)
            .ok_or_else(|| Error::Storage("packed FTS end count overflow".into()))?;
        let data_start = ends_start
            .checked_add(ends_len)
            .ok_or_else(|| Error::Storage("packed FTS data offset overflow".into()))?;
        if data_start > slice.len() {
            return Err(Error::Storage("packed FTS directory truncated".into()));
        }
        let last_off = ends_start + (count as usize - 1) * END_BYTES;
        let last_end =
            u32::from_le_bytes(slice[last_off..last_off + 4].try_into().unwrap()) as usize;
        if last_end != slice.len() - data_start {
            return Err(Error::Storage("packed FTS data length mismatch".into()));
        }
        Ok(Self {
            key: std::marker::PhantomData,
            bytes,
            count,
            ends_start,
            data_start,
            dense_bytes,
        })
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn as_raw_bytes(&self) -> &[u8] {
        let slice = self.bytes.as_slice();
        assert_eq!(self.count == 0, slice.is_empty());
        slice
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn len(&self) -> u32 {
        assert!(self.data_start <= self.bytes.len());
        self.count
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn dense_bytes(&self) -> usize {
        assert!(self.dense_bytes.is_multiple_of(8));
        self.dense_bytes
    }

    #[cfg(all(test, feature = "file-ingestion"))]
    pub(crate) fn is_mapped(&self) -> bool {
        self.bytes.is_mapped()
    }

    fn key_at(&self, index: usize) -> K {
        assert!(index < self.count as usize);
        let buf = self.bytes.as_slice();
        let off = index * size_of::<K>();
        K::read_le(&buf[off..off + size_of::<K>()])
    }

    fn end_at(&self, index: usize) -> usize {
        assert!(index < self.count as usize);
        let buf = self.bytes.as_slice();
        let off = self.ends_start + index * END_BYTES;
        u32::from_le_bytes(buf[off..off + END_BYTES].try_into().unwrap()) as usize
    }

    fn column(&self, index: usize) -> Column<'_> {
        let start = index.checked_sub(1).map_or(0, |i| self.end_at(i));
        let end = self.end_at(index);
        assert!(start <= end);
        let buf = self.bytes.as_slice();
        let bytes = &buf[self.data_start + start..self.data_start + end];
        if bytes.len() == self.dense_bytes {
            Column::Dense(bytes)
        } else {
            Column::Sparse(bytes)
        }
    }

    pub(super) fn posting(&self, key: K) -> Option<Column<'_>> {
        let mut lo = 0usize;
        let mut hi = self.count as usize;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.key_at(mid).cmp(&key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(self.column(mid)),
            }
        }
        None
    }

    /// Visit stored column bytes without materializing their postings.
    pub(super) fn visit(&self, mut emit: impl FnMut(K, Column<'_>)) {
        for i in 0..self.count as usize {
            emit(self.key_at(i), self.column(i));
        }
    }
}

/// Borrowed membership bits or ascending slot IDs encoded as unsigned LEB128 gaps.
#[derive(Clone, Copy)]
pub(super) enum Column<'a> {
    Dense(&'a [u8]),
    Sparse(&'a [u8]),
}

pub(super) fn positions(mut bytes: &[u8]) -> impl Iterator<Item = u32> {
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
