use std::ops::Range;

use crate::Error;

pub(crate) const RECORDS_PER_SEGMENT: u32 = 4096;
pub(crate) const SEGMENT_RECORDS_MAX: u32 = 65_536;
pub(crate) const SEGMENT_BYTES_MAX: usize = 8 * 1024 * 1024;
const _: () = {
    assert!(RECORDS_PER_SEGMENT > 0);
    assert!(RECORDS_PER_SEGMENT.is_multiple_of(64));
    assert!(SEGMENT_RECORDS_MAX >= RECORDS_PER_SEGMENT);
    assert!(SEGMENT_RECORDS_MAX.is_multiple_of(64));
    assert!(SEGMENT_BYTES_MAX > 0);
};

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

/// Append a worker-sealed segment after its file group is assigned an ordinal base.
#[cfg(feature = "file-ingestion")]
pub(crate) fn append(segments: &mut Vec<SegmentRange>, count: u32) -> Result<(), Error> {
    assert!(count > 0);
    let index = u32::try_from(segments.len()).map_err(|_| Error::TooManySegments)?;
    let base = segments.last().map_or(0, |s| s.ordinals().end);
    base.checked_add(count as usize)
        .ok_or_else(|| Error::Storage("record count exceeds address space".into()))?;
    segments.push(SegmentRange { index, base, count });
    Ok(())
}
