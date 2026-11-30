use super::*;
use crate::{model::ScalarKey, query::file_filter::FileFilter};
use read::RetainedPayload;
use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashMap},
};

/// One verified ordinal and its sort key, or an ordering error deferred until paging.
pub(crate) type Verified = (usize, Result<Option<ScalarKey>, Error>);

const RETAIN_BYTES_MAX: usize = 8 * 1024 * 1024;
const RETAIN_MAPPED_MAX: usize = 4096;
pub(crate) const RETAIN_TOPK_MAX: usize = 4096;

/// How candidate payloads compete for retention during this query.
#[derive(Clone, Copy)]
pub(crate) enum RetainStrategy {
    None,
    InputOrder { top_k: usize },
    Computed { top_k: usize, descending: bool },
    Bounded,
}

/// Available payload bytes and mapping references across one or both scan passes.
#[derive(Clone, Copy)]
pub(crate) struct RetainBudget {
    bytes: usize,
    maps: usize,
}

impl Default for RetainBudget {
    fn default() -> Self {
        Self {
            bytes: RETAIN_BYTES_MAX,
            maps: RETAIN_MAPPED_MAX,
        }
    }
}

/// Phase-one matches, reusable payloads, and actual candidate I/O.
#[derive(Default)]
pub(crate) struct ScanOutput {
    pub(crate) verified: Vec<Verified>,
    pub(crate) retained: Vec<HashMap<usize, RetainedPayload>>,
    pub(crate) candidates_scanned: u64,
    pub(crate) files_opened: u64,
}

impl ScanOutput {
    /// A deferred scan shares the query-wide budget with the still-live first pass.
    pub(crate) fn budget_remaining(&self) -> RetainBudget {
        let mut budget = RetainBudget::default();
        for payload in self.retained.iter().flat_map(HashMap::values) {
            budget.bytes -= payload.heap_bytes();
            budget.maps -= usize::from(payload.is_mapped());
        }
        budget
    }
}

/// Missing keys follow present keys in either direction.
pub(crate) fn compare_keys(
    a: Option<&ScalarKey>,
    b: Option<&ScalarKey>,
    descending: bool,
) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) if descending => b.cmp(a),
        (Some(a), Some(b)) => a.cmp(b),
        _ => b.is_some().cmp(&a.is_some()),
    }
}

/// The greatest heap entry is the worst match. Input-order entries all carry an absent key.
#[derive(Eq, PartialEq)]
struct HeapEntry {
    key: Option<ScalarKey>,
    descending: bool,
    logical: usize,
    physical: usize,
}

impl HeapEntry {
    fn compare(&self, key: Option<&ScalarKey>, logical: usize) -> Ordering {
        compare_keys(self.key.as_ref(), key, self.descending)
            .then_with(|| self.logical.cmp(&logical))
    }
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.descending
            .cmp(&other.descending)
            .then_with(|| self.compare(other.key.as_ref(), other.logical))
            .then_with(|| self.physical.cmp(&other.physical))
    }
}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A worker's share of the payload budget. Ranked queries evict worse entries when full.
struct Retainer {
    strategy: RetainStrategy,
    free: RetainBudget,
    capacity: RetainBudget,
    heap: BinaryHeap<HeapEntry>,
    entries: HashMap<usize, RetainedPayload>,
}

impl Retainer {
    fn consider(
        &mut self,
        ordinal: usize,
        result: &Result<Option<ScalarKey>, Error>,
        reader: &read::Reader,
        slot: usize,
        catalog: &FileCatalog,
    ) {
        if matches!(self.strategy, RetainStrategy::None) {
            return;
        }
        let len = reader.bytes(slot).len();
        if len > read::WINDOW as usize {
            return;
        }
        let mapped = catalog.sources.mapped && len > 0;
        let bytes = if mapped { 0 } else { len };
        let maps = usize::from(mapped);
        if bytes > self.capacity.bytes || maps > self.capacity.maps {
            return;
        }
        let (top_k, descending, key) = match self.strategy {
            RetainStrategy::InputOrder { top_k } => (top_k, false, None),
            RetainStrategy::Computed { top_k, descending } => {
                let Ok(key) = result else { return };
                (top_k, descending, key.as_ref())
            }
            RetainStrategy::Bounded => (0, false, None),
            RetainStrategy::None => unreachable!(),
        };
        if top_k > 0 {
            let logical = catalog.ordinal(ordinal);
            while self.heap.len() >= top_k || self.free.bytes < bytes || self.free.maps < maps {
                let Some(worst) = self.heap.peek() else {
                    return;
                };
                if !worst.compare(key, logical).is_gt() {
                    return;
                }
                let ordinal = self.heap.pop().unwrap().physical;
                let payload = self.entries.remove(&ordinal).unwrap();
                self.free.bytes += payload.heap_bytes();
                self.free.maps += usize::from(payload.is_mapped());
            }
            // Clone the sort key only after determining this candidate survives pruning.
            self.heap.push(HeapEntry {
                key: key.cloned(),
                logical,
                physical: ordinal,
                descending,
            });
        } else if self.free.bytes < bytes || self.free.maps < maps {
            return;
        }
        self.free.bytes -= bytes;
        self.free.maps -= maps;
        self.entries.insert(ordinal, reader.retain(slot));
    }
}

impl<L: FileLoader> FileCollection<L> {
    pub(crate) async fn scan_files(
        &self,
        filter: Arc<FileFilter>,
        mut ordinals: Vec<usize>,
        sort: bool,
        strategy: RetainStrategy,
        budget: RetainBudget,
    ) -> Result<ScanOutput, Error> {
        if ordinals.is_empty() {
            return Ok(ScanOutput::default());
        }
        let location = |i: &usize| {
            let r = self.catalog.sources.row(*i).loc;
            (r.file, r.start, r.end)
        };
        if !ordinals.is_sorted_by_key(location) {
            ordinals.sort_unstable_by_key(location);
        }
        let size = ordinals
            .len()
            .div_ceil(self.workers)
            .clamp(1, read::BATCH * 8);
        let count = ordinals.len().div_ceil(size);
        // Bound worker count for retaining scans so minimum window-sized shares fit globally.
        // A deferred pass can have less than one full share left.
        let active_workers = match strategy {
            RetainStrategy::None => count.min(self.workers),
            _ => count
                .min(self.workers)
                .min((budget.bytes / read::WINDOW as usize).max(1))
                .min((budget.maps / 64).max(1)),
        };
        let share = RetainBudget {
            bytes: budget.bytes / active_workers,
            maps: budget.maps / active_workers,
        };
        let ordinals = Arc::new(ordinals);
        let segments = Arc::new(self.segments.clone());
        let results = workers::run(count, active_workers, |jobs| {
            let (loader, catalog, ordinals, filter, segments) = (
                self.loader.clone(),
                self.catalog.clone(),
                ordinals.clone(),
                filter.clone(),
                segments.clone(),
            );
            async move {
                let bindings = filter.bindings()?;
                let mut reader = read::Reader::default();
                let mut scratch = L::Scratch::default();
                let mut out = Vec::new();
                let mut scanned = 0;
                let mut retainer = Retainer {
                    strategy,
                    free: share,
                    capacity: share,
                    entries: HashMap::new(),
                    heap: BinaryHeap::new(),
                };
                while let Some(i) = jobs.next() {
                    let mut rest = &ordinals[i * size..((i + 1) * size).min(ordinals.len())];
                    while !rest.is_empty() {
                        let window = reader.window(&catalog.sources, rest, &jobs).await?;
                        let (group, tail) = rest.split_at(window.count);
                        for (j, &ordinal) in group.iter().enumerate() {
                            let segment = segments.partition_point(|s| s.ordinals().end <= ordinal);
                            let slot = (ordinal - segments[segment].ordinals().start) as u32;
                            let request = ScanQuery {
                                filter: &filter,
                                bindings: &bindings,
                                segment,
                                slot,
                                sort,
                                hit: catalog.hit(ordinal),
                            };
                            scanned += 1;
                            if let Some(key) = loader
                                .scan(request, window.reader.bytes(j), &mut scratch)
                                .await?
                                .0
                            {
                                retainer.consider(ordinal, &key, window.reader, j, &catalog);
                                out.push((ordinal, key));
                            }
                        }
                        rest = tail;
                    }
                }
                Ok((out, retainer.entries, scanned, reader.take_files_opened()))
            }
        })
        .await?;
        let mut scan = ScanOutput::default();
        for (verified, entries, scanned, opened) in results {
            scan.verified.extend(verified);
            if !entries.is_empty() {
                scan.retained.push(entries);
            }
            scan.candidates_scanned += scanned;
            scan.files_opened += opened;
        }
        Ok(scan)
    }
}
