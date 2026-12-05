//! Unified pagination bounds and bounded top-K selection shared across resident, file, and
//! multi-collection query execution.
use std::{cmp::Ordering, collections::BinaryHeap};

use crate::{CancelToken, Error};

/// Maximum `offset + limit` window size that uses a bounded max-heap instead of materializing and
/// partitioning all candidate ranks.
pub(crate) const TOPK_HEAP_MAX: usize = 4096;
const _: () = assert!(TOPK_HEAP_MAX > 0);

/// Validated zero-based pagination slice `[start .. start + count)` within a finite hit set.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct PageBounds {
    pub(crate) start: usize,
    pub(crate) count: usize,
}

impl PageBounds {
    pub(crate) fn is_empty(self) -> bool {
        self.count == 0
    }

    pub(crate) fn end(self) -> usize {
        self.start + self.count
    }
}

/// Compute exact `[start .. start + count)` pagination bounds for `total` surviving hits.
pub(crate) fn page_bounds(total: u64, offset: u64, limit: Option<u64>) -> PageBounds {
    let start_u64 = offset.min(total);
    let count_u64 = limit.unwrap_or(total).min(total - start_u64);
    let start = usize::try_from(start_u64).unwrap_or(usize::MAX);
    let count = usize::try_from(count_u64).unwrap_or(usize::MAX - start);
    PageBounds { start, count }
}

/// Select and return the sorted `[bounds.start .. bounds.end())` page from `items` in `O(N + K log K)`.
pub(crate) fn select_page_by<T>(
    items: &mut Vec<T>,
    bounds: PageBounds,
    mut cmp: impl FnMut(&T, &T) -> Ordering,
) -> Vec<T> {
    if bounds.count == 0 || bounds.start >= items.len() {
        return Vec::new();
    }
    let end = bounds.end().min(items.len());
    if end < items.len() {
        items.select_nth_unstable_by(end - 1, &mut cmp);
        items.truncate(end);
    }
    if bounds.start > 0 {
        items.select_nth_unstable_by(bounds.start, &mut cmp);
    }
    items[bounds.start..end].sort_unstable_by(&mut cmp);
    let page: Vec<_> = items.drain(bounds.start..end).collect();
    assert_eq!(page.len(), end - bounds.start);
    page
}

enum TopKStorage<T> {
    Empty,
    Heap(BinaryHeap<T>),
    All(Vec<T>),
}

/// Streaming top-K selector that keeps only `offset + limit` items when bounded by
/// [`TOPK_HEAP_MAX`], and falls back to linear-time selection when the page window is larger.
pub(crate) struct TopKHeap<T> {
    bounds: PageBounds,
    storage: TopKStorage<T>,
}

impl<T: Ord> TopKHeap<T> {
    /// Create a streaming top-K selector with an optional expected input cardinality.
    pub(crate) fn with_total_hint(bounds: PageBounds, total_hint: Option<usize>) -> Self {
        if bounds.is_empty() {
            return Self {
                bounds,
                storage: TopKStorage::Empty,
            };
        }
        let end = bounds.end();
        let use_heap = end <= TOPK_HEAP_MAX && total_hint.is_none_or(|total| end < total);
        let storage = if use_heap {
            TopKStorage::Heap(BinaryHeap::with_capacity(end))
        } else {
            TopKStorage::All(Vec::with_capacity(total_hint.unwrap_or(0)))
        };
        Self { bounds, storage }
    }

    /// Admit one candidate into the bounded top-K window.
    pub(crate) fn push(&mut self, item: T) {
        match &mut self.storage {
            TopKStorage::Empty => {}
            TopKStorage::Heap(heap) => {
                let end = self.bounds.end();
                if heap.len() < end {
                    heap.push(item);
                } else if item < *heap.peek().expect("nonempty heap") {
                    *heap.peek_mut().expect("nonempty heap") = item;
                }
            }
            TopKStorage::All(items) => items.push(item),
        }
    }

    /// Consume the selector and return the exact ordered slice `[start .. end)`.
    pub(crate) fn finish(self) -> Vec<T> {
        match self.storage {
            TopKStorage::Empty => Vec::new(),
            TopKStorage::Heap(heap) => {
                let sorted = heap.into_sorted_vec();
                if self.bounds.start >= sorted.len() {
                    return Vec::new();
                }
                let end = self.bounds.end().min(sorted.len());
                sorted
                    .into_iter()
                    .skip(self.bounds.start)
                    .take(end - self.bounds.start)
                    .collect()
            }
            TopKStorage::All(mut items) => select_page_by(&mut items, self.bounds, Ord::cmp),
        }
    }
}

/// In-place cancellable heapsort using `compare`, checking `cancel` every stride.
#[cfg(feature = "file-ingestion")]
pub(crate) fn sort_cancellable_by<T>(
    cancel: &CancelToken,
    items: &mut [T],
    compare: impl Fn(&T, &T) -> Ordering,
) -> Result<(), Error> {
    let try_cmp = |a: &T, b: &T| Ok::<_, Error>(compare(a, b));
    cancel.check()?;
    heapify_try(cancel, items, &try_cmp)?;
    for last in (1..items.len()).rev() {
        cancel.check_stride(last)?;
        items.swap(0, last);
        sift_down_try(&mut items[..last], 0, &try_cmp)?;
    }
    cancel.check()
}

/// Select the smallest `end` items in ascending order using a fallible comparator while validating
/// every item in `items` and honouring cooperative cancellation.
pub(crate) fn select_top_try<T>(
    cancel: &CancelToken,
    mut items: impl Iterator<Item = Result<T, Error>>,
    end: usize,
    compare: impl Fn(&T, &T) -> Result<Ordering, Error>,
) -> Result<Vec<T>, Error> {
    assert!(end > 0);
    let mut ranks = if end <= TOPK_HEAP_MAX {
        top_ranks_try(cancel, &mut items, end, &compare)?
    } else {
        let mut ranks: Vec<_> = items.collect::<Result<_, _>>()?;
        heapify_try(cancel, &mut ranks, &compare)?;
        ranks
    };
    assert!(end <= ranks.len());
    for last in (1..ranks.len()).rev() {
        cancel.check_stride(last)?;
        ranks.swap(0, last);
        sift_down_try(&mut ranks[..last], 0, &compare)?;
    }
    ranks.truncate(end);
    Ok(ranks)
}

fn top_ranks_try<T>(
    cancel: &CancelToken,
    items: &mut impl Iterator<Item = Result<T, Error>>,
    end: usize,
    compare: &impl Fn(&T, &T) -> Result<Ordering, Error>,
) -> Result<Vec<T>, Error> {
    assert!((1..=TOPK_HEAP_MAX).contains(&end));
    let mut ranks = Vec::with_capacity(end);
    for item in items.take(end) {
        ranks.push(item?);
    }
    assert_eq!(ranks.len(), end);
    heapify_try(cancel, &mut ranks, compare)?;
    for item in items {
        let item = item?;
        if compare(&item, &ranks[0])?.is_lt() {
            ranks[0] = item;
            sift_down_try(&mut ranks, 0, compare)?;
        }
    }
    Ok(ranks)
}

fn heapify_try<T>(
    cancel: &CancelToken,
    ranks: &mut [T],
    compare: &impl Fn(&T, &T) -> Result<Ordering, Error>,
) -> Result<(), Error> {
    for root in (0..ranks.len() / 2).rev() {
        cancel.check_stride(root)?;
        sift_down_try(ranks, root, compare)?;
    }
    Ok(())
}

fn sift_down_try<T>(
    heap: &mut [T],
    mut parent: usize,
    compare: &impl Fn(&T, &T) -> Result<Ordering, Error>,
) -> Result<(), Error> {
    while parent * 2 + 1 < heap.len() {
        let mut child = parent * 2 + 1;
        if child + 1 < heap.len() && compare(&heap[child + 1], &heap[child])?.is_gt() {
            child += 1;
        }
        if !compare(&heap[child], &heap[parent])?.is_gt() {
            break;
        }
        heap.swap(parent, child);
        parent = child;
    }
    Ok(())
}

#[cfg(test)]
#[path = "pager.test.rs"]
mod tests;
