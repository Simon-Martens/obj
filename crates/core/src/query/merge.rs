use std::{borrow::Cow, cmp::Ordering, collections::BinaryHeap, mem};

use crate::{
    index::Index,
    model::ScalarKey,
    storage::{Cursor, SlotIter, Slots},
};

use super::{Error, SortDirection, execute::SegmentHits};

/// Merge the ordered posting groups of the covered segments and then emit missing rows.
struct Merge<'index> {
    segments: Vec<SegmentCursor<'index>>,
    heap: BinaryHeap<Group<'index>>,
    active: Option<(usize, SlotIter)>,
    refill: Option<usize>,
    next_missing_segment: usize,
    direction: SortDirection,
}

/// An ordered dictionary cursor and the matching slots still to deliver.
struct SegmentCursor<'index> {
    hits: SegmentHits,
    entries: Cursor<'index, ScalarKey>,
}

/// A matching key and its slots in one segment.
struct Group<'index> {
    key: Cow<'index, ScalarKey>,
    segment_index: usize,
    slots: Slots,
    direction: SortDirection,
}

pub(super) fn indexed_order(
    index: &Index,
    matches: Vec<SegmentHits>,
    direction: SortDirection,
) -> Result<impl Iterator<Item = Result<usize, Error>> + '_, Error> {
    let mut merge = Merge {
        segments: Vec::with_capacity(matches.len()),
        heap: BinaryHeap::new(),
        active: None,
        refill: None,
        next_missing_segment: 0,
        direction,
    };
    for (segment_index, hits) in matches.into_iter().enumerate() {
        merge.segments.push(SegmentCursor {
            hits,
            entries: index.ordered(segment_index)?,
        });
        merge.push_group(segment_index)?;
    }
    Ok(merge)
}

impl<'index> Merge<'index> {
    fn push_group(&mut self, segment_index: usize) -> Result<(), Error> {
        let segment = &mut self.segments[segment_index];
        while !segment.hits.slots.is_empty() {
            let entry = match self.direction {
                SortDirection::Ascending => segment.entries.next(),
                SortDirection::Descending => segment.entries.next_back(),
            };
            let Some(entry) = entry else { break };
            let entry = entry?;
            let mut slots = entry.slots.into_owned();
            slots.intersect(&segment.hits.slots);
            if slots.is_empty() {
                continue;
            }
            // With a single-valued path, each hit can occur in only this group.
            // Subtract emitted groups so the slots left at exhaustion are missing.
            segment.hits.slots.subtract(&slots);
            self.heap.push(Group {
                key: entry.key,
                slots,
                segment_index,
                direction: self.direction,
            });
            break;
        }
        Ok(())
    }

    fn advance(&mut self) -> Result<Option<usize>, Error> {
        loop {
            if let Some((segment_index, slots)) = &mut self.active
                && let Some(slot) = slots.next()
            {
                return Ok(Some(
                    self.segments[*segment_index].hits.segment.ordinal(slot),
                ));
            }

            if let Some(segment_index) = self.refill.take() {
                self.push_group(segment_index)?;
            }
            if let Some(group) = self.heap.pop() {
                self.refill = Some(group.segment_index);
                self.active = Some((group.segment_index, group.slots.into_iter()));
                continue;
            }

            let segment_index = self.next_missing_segment;
            let Some(segment) = self.segments.get_mut(segment_index) else {
                return Ok(None);
            };
            self.next_missing_segment += 1;
            self.active = Some((
                segment_index,
                mem::take(&mut segment.hits.slots).into_iter(),
            ));
        }
    }
}

impl Iterator for Merge<'_> {
    type Item = Result<usize, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.advance().transpose()
    }
}

impl Ord for Group<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        assert_eq!(self.direction, other.direction);
        // BinaryHeap returns the greatest entry. Give the first output key priority.
        let key_order = match self.direction {
            SortDirection::Ascending => other.key.cmp(&self.key),
            SortDirection::Descending => self.key.cmp(&other.key),
        };
        key_order.then_with(|| other.segment_index.cmp(&self.segment_index))
    }
}

impl PartialOrd for Group<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Group<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Group<'_> {}

/// Interleaved live segments can contain files from different input-order positions.
/// Merge indexed keys as usual, resolving equal-key slots by the snapshot's logical order.
#[cfg(feature = "file-ingestion")]
pub(super) fn file_page(
    index: &Index,
    matches: Vec<SegmentHits>,
    direction: SortDirection,
    ordinal: impl Fn(usize) -> usize,
    mut skip: usize,
    mut count: usize,
) -> Result<Vec<usize>, Error> {
    let mut merge = Merge {
        segments: Vec::with_capacity(matches.len()),
        heap: BinaryHeap::new(),
        active: None,
        refill: None,
        next_missing_segment: 0,
        direction,
    };
    for (i, hits) in matches.into_iter().enumerate() {
        merge.segments.push(SegmentCursor {
            hits,
            entries: index.ordered(i)?,
        });
        merge.push_group(i)?;
    }
    let mut result = Vec::with_capacity(count);
    let mut group = Vec::new();
    let mut append = |group: &mut Vec<usize>, skip: &mut usize, count: &mut usize| {
        if *skip >= group.len() {
            *skip -= group.len();
            group.clear();
            return;
        }
        group.sort_unstable_by_key(|&i| ordinal(i));
        let n = (*count).min(group.len() - *skip);
        result.extend_from_slice(&group[*skip..*skip + n]);
        *skip = 0;
        *count -= n;
        group.clear();
    };
    while count > 0 {
        let Some(head) = merge.heap.pop() else { break };
        let key = head.key;
        let mut index = head.segment_index;
        let mut slots = head.slots;
        loop {
            let seg = merge.segments[index].hits.segment;
            group.extend(slots.iter().map(|s| seg.ordinal(s)));
            merge.push_group(index)?;
            if !merge.heap.peek().is_some_and(|g| g.key == key) {
                break;
            }
            let next = merge.heap.pop().unwrap();
            index = next.segment_index;
            slots = next.slots;
        }
        append(&mut group, &mut skip, &mut count);
    }
    if count > 0 {
        for seg in merge.segments {
            group.extend(seg.hits.slots.iter().map(|s| seg.hits.segment.ordinal(s)));
        }
        append(&mut group, &mut skip, &mut count);
    }
    Ok(result)
}
