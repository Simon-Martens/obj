//! Per-segment deletion masks (tombstones) and logically removed file tracking.
use std::{collections::HashSet, ops::Range};

use crate::{segmentation::SegmentRange, storage::Slots};

use super::RecordHandle;

/// Per-segment deletion masks and logically removed file handles.
/// An empty `Slots` entry means zero deleted slots in that segment.
///
/// Invariants:
/// - `per_segment.len() == segment_count` (one mask per published segment).
/// - Every bit in `per_segment[s]` satisfies `slot < ranges[s].count()`.
/// - `deleted_count == per_segment.iter().map(Slots::len).sum::<u64>()`.
#[derive(Clone, Default)]
pub(crate) struct Tombstones {
    per_segment: Vec<Slots>,
    deleted_count: u64,
    removed_files: HashSet<usize>,
}

impl Tombstones {
    /// Allocate an empty tombstone mask for `segment_count` published segments.
    pub(crate) fn new(segment_count: usize) -> Self {
        let tombstones = Self {
            per_segment: vec![Slots::default(); segment_count],
            deleted_count: 0,
            removed_files: HashSet::new(),
        };
        assert_eq!(tombstones.per_segment.len(), segment_count);
        assert_eq!(tombstones.deleted_count, 0);
        tombstones
    }

    /// Fast-path check: true when zero slots have been tombstoned.
    pub(crate) fn is_empty(&self) -> bool {
        assert!(self.deleted_count == 0 || !self.per_segment.is_empty());
        debug_assert_eq!(
            self.deleted_count == 0,
            self.per_segment.iter().all(Slots::is_empty)
        );
        self.deleted_count == 0
    }

    /// Total number of tombstoned record slots across all segments.
    pub(crate) fn deleted_count(&self) -> u64 {
        assert!(self.deleted_count == 0 || !self.per_segment.is_empty());
        debug_assert_eq!(
            self.deleted_count,
            self.per_segment.iter().map(Slots::len).sum::<u64>()
        );
        self.deleted_count
    }

    /// Per-segment deletion mask for `segment`.
    pub(crate) fn segment(&self, segment: usize) -> &Slots {
        assert!(segment < self.per_segment.len());
        let mask = &self.per_segment[segment];
        assert!(mask.len() <= self.deleted_count);
        mask
    }

    /// Borrow all per-segment masks (used by Milestone 4 persistence).
    pub(crate) fn per_segment(&self) -> &[Slots] {
        assert!(self.deleted_count == 0 || !self.per_segment.is_empty());
        &self.per_segment
    }

    /// Borrow all logically removed file handles (used by Milestone 4 persistence).
    pub(crate) fn removed_files(&self) -> &HashSet<usize> {
        &self.removed_files
    }

    /// Reconstruct `Tombstones` from validated persisted per-segment masks and removed file IDs.
    pub(crate) fn from_persisted(per_segment: Vec<Slots>, removed_files: HashSet<usize>) -> Self {
        let deleted_count: u64 = per_segment.iter().map(Slots::len).sum();
        let tombstones = Self {
            per_segment,
            deleted_count,
            removed_files,
        };
        assert_eq!(
            tombstones.deleted_count,
            tombstones.per_segment.iter().map(Slots::len).sum::<u64>()
        );
        tombstones
    }

    /// Return `true` if `handle` has been tombstoned.
    pub(crate) fn is_deleted(&self, handle: RecordHandle) -> bool {
        assert!(handle.segment < self.per_segment.len());
        if self.deleted_count == 0 {
            return false;
        }
        let deleted = self.per_segment[handle.segment].contains(handle.slot);
        assert!(!deleted || !self.per_segment[handle.segment].is_empty());
        deleted
    }

    /// Mark one record handle as deleted. Returns `true` if newly deleted, `false` if already deleted.
    pub(crate) fn mark_deleted(&mut self, handle: RecordHandle, segment_slots: u32) -> bool {
        assert!(handle.segment < self.per_segment.len());
        assert!(handle.slot < segment_slots);
        let mask = &mut self.per_segment[handle.segment];
        if mask.contains(handle.slot) {
            return false;
        }
        let before = mask.len();
        mask.insert(handle.slot);
        assert_eq!(mask.len(), before + 1);
        self.deleted_count += 1;
        true
    }

    /// Mark every physical ordinal in `physical_range` as deleted across segment boundaries.
    /// Returns the number of newly deleted slots.
    pub(crate) fn mark_range(
        &mut self,
        ranges: &[SegmentRange],
        physical_range: Range<usize>,
    ) -> u64 {
        assert_eq!(self.per_segment.len(), ranges.len());
        assert!(physical_range.start <= physical_range.end);
        if physical_range.is_empty() {
            return 0;
        }
        let mut newly_deleted = 0u64;
        let mut segment =
            ranges.partition_point(|range| range.ordinals().end <= physical_range.start);
        let mut cursor = physical_range.start;
        while cursor < physical_range.end {
            assert!(segment < ranges.len());
            let bounds = ranges[segment].ordinals();
            assert!(cursor >= bounds.start && cursor < bounds.end);
            let stop = physical_range.end.min(bounds.end);
            let count = ranges[segment].count();
            for physical in cursor..stop {
                let handle = RecordHandle {
                    segment,
                    slot: (physical - bounds.start) as u32,
                };
                if self.mark_deleted(handle, count) {
                    newly_deleted += 1;
                }
            }
            cursor = stop;
            segment += 1;
        }
        assert!(newly_deleted <= (physical_range.end - physical_range.start) as u64);
        newly_deleted
    }

    /// Count tombstoned slots inside `physical_range` across segment boundaries.
    pub(crate) fn deleted_in_range(
        &self,
        ranges: &[SegmentRange],
        physical_range: Range<usize>,
    ) -> usize {
        assert_eq!(self.per_segment.len(), ranges.len());
        assert!(physical_range.start <= physical_range.end);
        if self.deleted_count == 0 || physical_range.is_empty() {
            return 0;
        }
        let mut deleted = 0usize;
        let mut segment =
            ranges.partition_point(|range| range.ordinals().end <= physical_range.start);
        let mut cursor = physical_range.start;
        while cursor < physical_range.end {
            assert!(segment < ranges.len());
            let bounds = ranges[segment].ordinals();
            assert!(cursor >= bounds.start && cursor < bounds.end);
            let stop = physical_range.end.min(bounds.end);
            let mask = &self.per_segment[segment];
            if !mask.is_empty() {
                for physical in cursor..stop {
                    if mask.contains((physical - bounds.start) as u32) {
                        deleted += 1;
                    }
                }
            }
            cursor = stop;
            segment += 1;
        }
        assert!(deleted <= physical_range.end - physical_range.start);
        deleted
    }

    /// Number of segments tracked by this tombstone table.
    pub(crate) fn segment_count(&self) -> usize {
        assert!(self.deleted_count == 0 || !self.per_segment.is_empty());
        self.per_segment.len()
    }

    /// Append an empty tombstone mask for a newly appended delta segment (Milestone 3).
    pub(crate) fn push_segment(&mut self) {
        let before = self.per_segment.len();
        self.per_segment.push(Slots::default());
        assert_eq!(self.per_segment.len(), before + 1);
        assert!(self.per_segment[before].is_empty());
    }

    /// Append an existing per-segment tombstone mask when carrying a clean segment across `compact()`.
    pub(crate) fn push_mask(&mut self, mask: Slots) {
        let before = self.per_segment.len();
        let added = mask.len();
        self.per_segment.push(mask);
        self.deleted_count += added;
        assert_eq!(self.per_segment.len(), before + 1);
        assert!(self.deleted_count >= added);
    }

    /// Return `true` if `file` was logically removed via `remove_file`.
    pub(crate) fn is_file_removed(&self, file: usize) -> bool {
        if self.removed_files.is_empty() {
            return false;
        }
        let removed = self.removed_files.contains(&file);
        assert!(!removed || !self.removed_files.is_empty());
        removed
    }

    /// Mark `file` as logically removed. Returns `true` if newly marked.
    pub(crate) fn mark_file_removed(&mut self, file: usize) -> bool {
        let before = self.removed_files.len();
        let inserted = self.removed_files.insert(file);
        assert_eq!(self.removed_files.len(), before + usize::from(inserted));
        assert!(self.removed_files.contains(&file));
        inserted
    }
}
