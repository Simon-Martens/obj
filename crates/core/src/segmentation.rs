use std::ops::Range;

use crate::Error;

pub(crate) const RECORDS_PER_SEGMENT: u32 = 4096;

/// One contiguous range shared by all indexes in a collection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SegmentRange {
    index: u32,
    base: usize,
    count: u32,
}

impl SegmentRange {
    pub(crate) fn index(self) -> u32 {
        self.index
    }

    pub(crate) fn count(self) -> u32 {
        self.count
    }

    pub(crate) fn ordinal(self, slot: u32) -> usize {
        assert!(slot < self.count, "slot outside its segment");
        self.base + slot as usize
    }

    pub(crate) fn ordinals(self) -> Range<usize> {
        self.base..self.base + self.count as usize
    }
}

pub(crate) fn layout(records: usize, segment_size: u32) -> Result<Vec<SegmentRange>, Error> {
    assert!(segment_size > 0);
    let segment_size = segment_size as usize;
    let segment_count = records.div_ceil(segment_size);
    u32::try_from(segment_count).map_err(|_| Error::TooManySegments)?;
    let mut segments = Vec::with_capacity(segment_count);
    for (index, base) in (0..records).step_by(segment_size).enumerate() {
        let count = (records - base).min(segment_size) as u32;
        debug_assert!(count > 0);
        segments.push(SegmentRange {
            index: index as u32,
            base,
            count,
        });
    }
    assert_eq!(segments.len(), segment_count);
    Ok(segments)
}
