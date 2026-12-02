use std::{borrow::Cow, cmp::Ordering, collections::BinaryHeap, mem};

use crate::{
    index::Index,
    model::ScalarKey,
    storage::{Cursor, SlotIter, Slots},
};

use super::{Error, SortDirection, execute::SegmentHits};

#[cfg(feature = "file-ingestion")]
const TOPK_HEAP_MAX: usize = 4096;
#[cfg(feature = "file-ingestion")]
const _: () = assert!(TOPK_HEAP_MAX > 0);

/// Merge the ordered posting groups of the covered segments and then emit missing rows.
struct Merge<'index> {
    cancel: crate::CancelToken,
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
    entries: Option<Cursor<'index, ScalarKey>>,
}

/// A matching key and its slots in one segment.
struct Group<'index> {
    key: Cow<'index, ScalarKey>,
    segment_index: usize,
    slots: Slots,
    direction: SortDirection,
}

pub(super) fn indexed_order<'index>(
    cancel: &crate::CancelToken,
    index: &'index Index,
    bounds: &crate::storage::SortBounds,
    matches: Vec<SegmentHits>,
    direction: SortDirection,
) -> Result<impl Iterator<Item = Result<usize, Error>> + 'index, Error> {
    start_merge(cancel, index, bounds, matches, direction)
}

fn start_merge<'index>(
    cancel: &crate::CancelToken,
    index: &'index Index,
    bounds: &crate::storage::SortBounds,
    matches: Vec<SegmentHits>,
    direction: SortDirection,
) -> Result<Merge<'index>, Error> {
    let mut merge = Merge {
        cancel: cancel.clone(),
        segments: Vec::with_capacity(matches.len()),
        heap: BinaryHeap::new(),
        active: None,
        refill: None,
        next_missing_segment: 0,
        direction,
    };
    let key_bounds = bounds.as_key_bounds();
    for (segment_index, hits) in matches.into_iter().enumerate() {
        let entries = if hits.slots.is_empty() {
            None
        } else if let Some(key_bounds) = key_bounds {
            Some(index.ordered_range(segment_index, key_bounds)?)
        } else {
            None
        };
        merge.segments.push(SegmentCursor { hits, entries });
        merge.push_group(segment_index)?;
    }
    Ok(merge)
}

impl<'index> Merge<'index> {
    fn push_group(&mut self, segment_index: usize) -> Result<(), Error> {
        self.cancel.check()?;
        let segment = &mut self.segments[segment_index];
        if !segment.hits.slots.is_empty()
            && let Some(entries) = &mut segment.entries
        {
            let reverse = self.direction == SortDirection::Descending;
            let Some((key, slots)) = entries.next_matching(reverse, &segment.hits.slots)? else {
                return Ok(());
            };
            // With a single-valued path, each hit can occur in only this group.
            // Subtract emitted groups so the slots left at exhaustion are missing.
            segment.hits.slots.subtract(&slots);
            let key = match key.as_ref() {
                ScalarKey::Id(_) | ScalarKey::Relation { .. } => match key.into_owned() {
                    ScalarKey::Id(id) | ScalarKey::Relation { id, .. } => {
                        Cow::Owned(ScalarKey::String(id))
                    }
                    _ => unreachable!(),
                },
                _ => key,
            };
            self.heap.push(Group {
                key,
                slots,
                segment_index,
                direction: self.direction,
            });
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

            self.cancel.check()?;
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

/// A page slice within a complete primary-key group, including the final missing-key group.
pub(super) struct PrefixBucket {
    pub(super) ordinals: Vec<usize>,
    pub(super) skip: usize,
    pub(super) take: usize,
}

pub(super) fn prefix_buckets(
    cancel: &crate::CancelToken,
    index: &Index,
    bounds: &crate::storage::SortBounds,
    matches: Vec<SegmentHits>,
    direction: SortDirection,
    skip: usize,
    count: usize,
) -> Result<Vec<PrefixBucket>, Error> {
    let mut buckets = Vec::new();
    visit_buckets(
        cancel,
        index,
        bounds,
        matches,
        direction,
        skip,
        count,
        |group, skip, take| {
            buckets.push(PrefixBucket {
                ordinals: mem::take(group),
                skip,
                take,
            });
        },
    )?;
    Ok(buckets)
}

#[allow(clippy::too_many_arguments)]
fn visit_buckets(
    cancel: &crate::CancelToken,
    index: &Index,
    bounds: &crate::storage::SortBounds,
    matches: Vec<SegmentHits>,
    direction: SortDirection,
    mut skip: usize,
    mut count: usize,
    mut visit: impl FnMut(&mut Vec<usize>, usize, usize),
) -> Result<(), Error> {
    let mut merge = start_merge(cancel, index, bounds, matches, direction)?;
    let mut group = Vec::new();
    let mut append = |group: &mut Vec<usize>, skip: &mut usize, count: &mut usize| {
        if *skip >= group.len() {
            *skip -= group.len();
            group.clear();
            return;
        }
        let n = (*count).min(group.len() - *skip);
        visit(group, *skip, n);
        *skip = 0;
        *count -= n;
        group.clear();
    };
    while count > 0 {
        cancel.check()?;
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
            cancel.check()?;
            group.extend(seg.hits.slots.iter().map(|s| seg.hits.segment.ordinal(s)));
        }
        append(&mut group, &mut skip, &mut count);
    }
    assert_eq!(count, 0);
    Ok(())
}

/// Select the `start..start + count` physical ordinals in logical order without sorting all hits.
#[cfg(feature = "file-ingestion")]
pub(super) fn select_logical_page(
    physical: impl Iterator<Item = usize>,
    total: usize,
    start: usize,
    count: usize,
    ordinal: impl Fn(usize) -> usize,
) -> Vec<usize> {
    assert!(count > 0);
    let end = start + count;
    assert!(end <= total);
    let page = if end <= TOPK_HEAP_MAX && end < total {
        select_logical_heap(physical, start, end, ordinal)
    } else {
        select_logical_partition(physical, total, start, end, ordinal)
    };
    assert_eq!(page.len(), count);
    page
}

#[cfg(feature = "file-ingestion")]
fn select_logical_heap(
    physical: impl Iterator<Item = usize>,
    start: usize,
    end: usize,
    ordinal: impl Fn(usize) -> usize,
) -> Vec<usize> {
    assert!(end > 0);
    assert!(start < end);
    // Max-heap keeps the `end` smallest `(logical, physical)` pairs; root is the largest kept.
    let mut heap: BinaryHeap<(usize, usize)> = BinaryHeap::with_capacity(end);
    for phys in physical {
        let key = ordinal(phys);
        if heap.len() < end {
            heap.push((key, phys));
        } else if key < heap.peek().unwrap().0 {
            *heap.peek_mut().unwrap() = (key, phys);
        }
    }
    assert_eq!(heap.len(), end);
    let sorted = heap.into_sorted_vec();
    sorted[start..end].iter().map(|&(_, phys)| phys).collect()
}

#[cfg(feature = "file-ingestion")]
fn select_logical_partition(
    physical: impl Iterator<Item = usize>,
    total: usize,
    start: usize,
    end: usize,
    ordinal: impl Fn(usize) -> usize,
) -> Vec<usize> {
    assert!(start < end);
    assert!(end <= total);
    let mut keyed: Vec<(usize, usize)> = Vec::with_capacity(total);
    keyed.extend(physical.map(|phys| (ordinal(phys), phys)));
    assert_eq!(keyed.len(), total);
    if end < total {
        keyed.select_nth_unstable_by_key(end - 1, |&(logical, _)| logical);
        keyed.truncate(end);
    }
    if end == total {
        keyed.sort_unstable_by_key(|&(logical, _)| logical);
        return keyed[start..end].iter().map(|&(_, phys)| phys).collect();
    }
    if start > 0 {
        keyed.select_nth_unstable_by_key(start, |&(logical, _)| logical);
    }
    let slice = &mut keyed[start..end];
    slice.sort_unstable_by_key(|&(logical, _)| logical);
    slice.iter().map(|&(_, phys)| phys).collect()
}

/// Resolve ties by logical input order when live segments interleave.
#[cfg(feature = "file-ingestion")]
#[allow(clippy::too_many_arguments)]
pub(super) fn file_page(
    cancel: &crate::CancelToken,
    index: &Index,
    bounds: &crate::storage::SortBounds,
    matches: Vec<SegmentHits>,
    direction: SortDirection,
    is_monotonic: bool,
    ordinal: impl Fn(usize) -> usize,
    skip: usize,
    count: usize,
) -> Result<Vec<usize>, Error> {
    assert!(count > 0);
    let mut page = Vec::with_capacity(count);
    visit_buckets(
        cancel,
        index,
        bounds,
        matches,
        direction,
        skip,
        count,
        |ordinals, skip, take| {
            if is_monotonic {
                // `Group::cmp` pops smaller `segment_index` first for equal keys in both
                // ASC and DESC directions, and slots iterate ascending within each segment.
                debug_assert!(ordinals.is_sorted_by_key(|&i| ordinal(i)));
                page.extend_from_slice(&ordinals[skip..skip + take]);
            } else {
                page.extend(select_logical_page(
                    ordinals.iter().copied(),
                    ordinals.len(),
                    skip,
                    take,
                    &ordinal,
                ));
            }
        },
    )?;
    assert_eq!(page.len(), count);
    Ok(page)
}
