use super::*;
use crate::{
    model::ScalarKey,
    query::collation::CompiledSort,
    query::file_filter::{FileFilter, ScanSort},
};
use read::{RetainedEntry, WorkerRetained};
use std::{borrow::Cow, cmp::Ordering, collections::BinaryHeap};

/// One verified ordinal and its sort key, or an ordering error deferred until paging.
pub(crate) type Verified = (usize, Result<Box<[Option<ScalarKey>]>, Error>);

const RETAIN_BYTES_MAX: usize = 8 * 1024 * 1024;
const RETAIN_MAPPED_MAX: usize = 4096;
pub(crate) const RETAIN_TOPK_MAX: usize = 4096;

const _: () = {
    assert!(RETAIN_BYTES_MAX >= read::WINDOW as usize);
    assert!(RETAIN_MAPPED_MAX >= 64);
    assert!(RETAIN_TOPK_MAX > 0);
    assert!(read::WINDOW >= read::GAP);
    assert!(read::BATCH > 0);
};

/// How candidate payloads compete for retention during this query.
#[derive(Clone)]
pub(crate) enum RetainStrategy {
    None,
    InputOrder {
        top_k: usize,
    },
    Computed {
        top_k: usize,
        sorts: Arc<[CompiledSort]>,
    },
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
    pub(crate) retained: Vec<WorkerRetained>,
    pub(crate) candidates_scanned: u64,
    pub(crate) files_opened: u64,
}

impl ScanOutput {
    /// A deferred scan shares the query-wide budget with the still-live first pass.
    pub(crate) fn budget_remaining(&self) -> RetainBudget {
        let used_bytes = self
            .retained
            .iter()
            .map(WorkerRetained::heap_bytes)
            .sum::<usize>();
        let used_maps = self
            .retained
            .iter()
            .map(WorkerRetained::mapped_count)
            .sum::<usize>();
        assert!(used_bytes <= RETAIN_BYTES_MAX);
        assert!(used_maps <= RETAIN_MAPPED_MAX);
        RetainBudget {
            bytes: RETAIN_BYTES_MAX - used_bytes,
            maps: RETAIN_MAPPED_MAX - used_maps,
        }
    }
}

/// Missing keys follow present keys in either direction.
pub(crate) fn compare_keys(
    a: Option<&ScalarKey>,
    b: Option<&ScalarKey>,
    spec: &CompiledSort,
) -> Ordering {
    match (a, b) {
        (Some(ScalarKey::String(a)), Some(ScalarKey::String(b)))
            if let Some(c) = &spec.collation =>
        {
            spec.direct(c.compare(a, b))
        }
        (Some(a), Some(b)) => spec.direct(a.cmp(b)),
        _ => b.is_some().cmp(&a.is_some()),
    }
}

pub(crate) fn compare_key_slices(
    a: &[Option<ScalarKey>],
    b: &[Option<ScalarKey>],
    sorts: &[CompiledSort],
) -> Ordering {
    assert_eq!(a.len(), sorts.len());
    assert_eq!(b.len(), sorts.len());
    a.iter()
        .zip(b)
        .zip(sorts)
        .map(|((x, y), dir)| compare_keys(x.as_ref(), y.as_ref(), dir))
        .find(|ord| !ord.is_eq())
        .unwrap_or(Ordering::Equal)
}

/// Greater ranks appear later on the page. A candidate borrows its key until admitted.
enum RetainRank<'a> {
    InputOrder {
        logical: usize,
    },
    Computed {
        key: Cow<'a, [Option<ScalarKey>]>,
        logical: usize,
        sorts: Arc<[CompiledSort]>,
    },
}

impl RetainRank<'_> {
    fn into_owned(self) -> RetainRank<'static> {
        match self {
            Self::InputOrder { logical } => RetainRank::InputOrder { logical },
            Self::Computed {
                key,
                logical,
                sorts,
            } => RetainRank::Computed {
                key: Cow::Owned(key.into_owned()),
                logical,
                sorts,
            },
        }
    }
}

impl Ord for RetainRank<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::InputOrder { logical: a }, Self::InputOrder { logical: b }) => a.cmp(b),
            (
                Self::Computed {
                    key: a,
                    logical: i,
                    sorts: ad,
                },
                Self::Computed {
                    key: b,
                    logical: j,
                    sorts: bd,
                },
            ) => {
                debug_assert!(Arc::ptr_eq(ad, bd));
                compare_key_slices(a, b, ad).then_with(|| i.cmp(j))
            }
            _ => unreachable!("all heap entries in one retainer share one rank variant"),
        }
    }
}

impl Eq for RetainRank<'_> {}
impl PartialEq for RetainRank<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl PartialOrd for RetainRank<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A candidate's rank and its physical catalog address.
#[derive(Ord, PartialOrd, Eq, PartialEq)]
struct HeapEntry {
    rank: RetainRank<'static>,
    physical: usize,
}

/// A worker's share of the payload budget. Ranked queries evict worse entries when full.
pub(super) struct Retainer {
    strategy: RetainStrategy,
    free: RetainBudget,
    capacity: RetainBudget,
    heap: BinaryHeap<HeapEntry>,
    pub(super) retained: WorkerRetained,
}

impl RetainBudget {
    pub(super) fn share(self, workers: usize) -> Self {
        assert!(workers > 0);
        Self {
            bytes: self.bytes / workers,
            maps: self.maps / workers,
        }
    }

    fn fits(self, cost: Self) -> bool {
        self.bytes >= cost.bytes && self.maps >= cost.maps
    }
}

impl Retainer {
    pub(super) fn new(strategy: RetainStrategy, capacity: RetainBudget) -> Self {
        let strategy = if capacity.bytes == 0 && capacity.maps == 0 {
            RetainStrategy::None
        } else {
            strategy
        };
        Self {
            strategy,
            free: capacity,
            capacity,
            heap: BinaryHeap::new(),
            retained: WorkerRetained::default(),
        }
    }

    pub(super) fn consider(
        &mut self,
        ordinal: usize,
        logical: usize,
        result: &Result<Box<[Option<ScalarKey>]>, Error>,
        reader: &read::Reader,
        slot: usize,
        mapped: bool,
    ) {
        assert!(self.free.bytes <= self.capacity.bytes);
        assert!(self.free.maps <= self.capacity.maps);
        if matches!(self.strategy, RetainStrategy::None) {
            return;
        }
        let len = reader.bytes(slot).len();
        if len > read::WINDOW as usize {
            return;
        }
        let mapped = mapped && len > 0;
        let cost = RetainBudget {
            bytes: if mapped { 0 } else { len },
            maps: usize::from(mapped),
        };
        if !self.capacity.fits(cost) {
            return;
        }
        let (top_k, rank) = match &self.strategy {
            RetainStrategy::Bounded => {
                if self.free.fits(cost) {
                    let entry = reader.retain_into_arena(slot, &mut self.retained.arena);
                    self.insert(ordinal, entry, cost);
                }
                return;
            }
            RetainStrategy::InputOrder { top_k } => (*top_k, RetainRank::InputOrder { logical }),
            RetainStrategy::Computed { top_k, sorts } => {
                let Ok(key) = result else { return };
                (
                    *top_k,
                    RetainRank::Computed {
                        key: Cow::Borrowed(key),
                        logical,
                        sorts: sorts.clone(),
                    },
                )
            }
            RetainStrategy::None => unreachable!(),
        };
        self.retain_ranked(ordinal, top_k, rank, cost, || reader.retain_owned(slot));
    }

    fn insert(&mut self, ordinal: usize, entry: RetainedEntry, cost: RetainBudget) {
        assert!(self.free.fits(cost));
        self.free.bytes -= cost.bytes;
        self.free.maps -= cost.maps;
        assert!(self.retained.insert(ordinal, entry).is_none());
    }

    fn retain_ranked(
        &mut self,
        ordinal: usize,
        top_k: usize,
        rank: RetainRank<'_>,
        cost: RetainBudget,
        payload: impl FnOnce() -> RetainedEntry,
    ) {
        assert!(top_k > 0);
        if self.heap.len() >= top_k && self.heap.peek().expect("full heap").rank <= rank {
            return;
        }
        if !self.free.fits(cost) && !self.can_reclaim_for(&rank, cost) {
            return;
        }
        while self.needs_eviction(top_k, cost) {
            self.evict_worst(&rank);
        }
        self.insert(ordinal, payload(), cost);
        self.heap.push(HeapEntry {
            rank: rank.into_owned(),
            physical: ordinal,
        });
        assert_eq!(self.heap.len(), self.retained.len());
        assert!(self.heap.len() <= top_k);
    }

    fn needs_eviction(&self, top_k: usize, cost: RetainBudget) -> bool {
        self.heap.len() >= top_k || !self.free.fits(cost)
    }

    /// Prove the entire candidate fits before releasing even the first worse entry.
    fn can_reclaim_for(&self, incoming: &RetainRank<'_>, cost: RetainBudget) -> bool {
        let mut free = self.free;
        for entry in &self.heap {
            if entry.rank > *incoming {
                let payload = self.retained.get(entry.physical).expect("heap/map sync");
                free.bytes += payload.heap_bytes();
                free.maps += usize::from(payload.is_mapped());
                if free.fits(cost) {
                    return true;
                }
            }
        }
        false
    }

    fn evict_worst(&mut self, incoming: &RetainRank<'_>) {
        let worst = self.heap.pop().expect("reclaimable entry");
        assert!(worst.rank > *incoming);
        let removed = self.retained.remove(worst.physical).expect("heap/map sync");
        self.free.bytes += removed.heap_bytes();
        self.free.maps += usize::from(removed.is_mapped());
        assert!(self.free.bytes <= self.capacity.bytes);
        assert!(self.free.maps <= self.capacity.maps);
    }
}

/// Immutable inputs shared by all workers in one scan pass.
struct ScanPass<L> {
    loader: Arc<L>,
    catalog: Arc<FileCatalog>,
    filter: Arc<FileFilter>,
    ordinals: Vec<usize>,
    size: usize,
    sort: ScanSort,
}

impl<L: FileLoader> ScanPass<L> {
    async fn scan_worker(
        self: Arc<Self>,
        jobs: Arc<workers::Jobs>,
        mut retainer: Retainer,
    ) -> Result<(Vec<Verified>, WorkerRetained, u64, u64), Error> {
        let mapped = self.catalog.sources.mapped;
        let bindings = self.filter.bindings()?;
        let local_bindings = self.filter.local_bindings()?;
        let mut reader = read::Reader::default();
        let mut scratch = L::Scratch::default();
        let mut text_scratch = crate::TextScratch::default();
        let mut verified = Vec::new();
        let mut scanned = 0;
        loop {
            self.filter.cancel.check()?;
            let Some(i) = jobs.next() else { break };
            let mut rest =
                &self.ordinals[i * self.size..((i + 1) * self.size).min(self.ordinals.len())];
            while !rest.is_empty() {
                let window = reader
                    .window(&self.filter.cancel, &self.catalog, rest, &jobs)
                    .await?;
                let (group, tail) = rest.split_at(window.count);
                for (j, &ordinal) in group.iter().enumerate() {
                    let hit = self.catalog.hit(ordinal);
                    let logical = hit.ordinal as usize;
                    let mut request = ScanQuery {
                        worker_text: Some(&mut text_scratch),
                        filter: &self.filter,
                        bindings: &bindings,
                        local_bindings: &local_bindings,
                        segment: hit.handle.segment,
                        slot: hit.handle.slot,
                        sort: if hit.is_raw_fallback {
                            ScanSort::None
                        } else {
                            self.sort
                        },
                        hit,
                    };
                    self.filter.cancel.check()?;
                    scanned += 1;
                    let bytes = window.reader.bytes(j);
                    let result = if request.hit.is_raw_fallback {
                        let text = request.worker_text.take().expect("file scan worker");
                        request.evaluate(&crate::helpers::RawTextRecord::fallback(bytes), text)?
                    } else {
                        self.loader.scan(request, bytes, &mut scratch).await?
                    };
                    if let Some(key) = result.0 {
                        retainer.consider(ordinal, logical, &key, window.reader, j, mapped);
                        verified.push((ordinal, key));
                    }
                }
                rest = tail;
            }
        }
        Ok((
            verified,
            retainer.retained,
            scanned,
            reader.take_files_opened(),
        ))
    }
}

impl<L: FileLoader> FileCollection<L> {
    pub(crate) async fn scan_files(
        &self,
        filter: Arc<FileFilter>,
        mut ordinals: Vec<usize>,
        sort: ScanSort,
        strategy: RetainStrategy,
        budget: RetainBudget,
    ) -> Result<ScanOutput, Error> {
        filter.cancel.check()?;
        if ordinals.is_empty() {
            return Ok(ScanOutput::default());
        }
        let location = |i: &usize| {
            let r = self.catalog.sources.row_loc(*i);
            (r.file, r.start, r.end)
        };
        if !ordinals.is_sorted_by_key(location) {
            // Decode each packed location once while reordering the read requests.
            ordinals.sort_by_cached_key(location);
        }
        let size = ordinals
            .len()
            .div_ceil(self.workers)
            .clamp(1, read::BATCH * 8);
        let count = ordinals.len().div_ceil(size);
        let active_workers = count.min(self.workers).max(1);
        assert!(active_workers > 0);
        assert!(active_workers <= self.workers);
        let share = budget.share(active_workers);
        let pass = Arc::new(ScanPass {
            loader: self.loader.clone(),
            catalog: self.catalog.clone(),
            filter,
            ordinals,
            size,
            sort,
        });
        let results = workers::run(&pass.filter.cancel, count, active_workers, |jobs| {
            pass.clone()
                .scan_worker(jobs, Retainer::new(strategy.clone(), share))
        })
        .await?;
        let mut scan = ScanOutput::default();
        for (verified, retained, scanned, opened) in results {
            scan.verified.extend(verified);
            if !retained.is_empty() {
                scan.retained.push(retained);
            }
            scan.candidates_scanned += scanned;
            scan.files_opened += opened;
        }
        Ok(scan)
    }

    /// Evaluate non-column leaves in parallel, binding filter terms once per worker task.
    pub(crate) async fn eval_column_ordinals_parallel<T, F>(
        &self,
        mut ordinals: Vec<usize>,
        filter: Arc<FileFilter>,
        columns: Arc<Vec<bool>>,
        cancel: &crate::CancelToken,
        classify: F,
    ) -> Result<(Vec<T>, u64, u64), Error>
    where
        T: Send + 'static,
        F: Fn(usize, Option<bool>, &dyn crate::Record, &[Option<bool>]) -> Result<Option<T>, Error>
            + Send
            + Sync
            + 'static,
    {
        cancel.check()?;
        if ordinals.is_empty() {
            return Ok((Vec::new(), 0, 0));
        }
        let location = |i: &usize| {
            let r = self.catalog.sources.row_loc(*i);
            (r.file, r.start, r.end)
        };
        if !ordinals.is_sorted_by_key(location) {
            ordinals.sort_by_cached_key(location);
        }
        let size = ordinals
            .len()
            .div_ceil(self.workers)
            .clamp(1, read::BATCH * 8);
        let count = ordinals.len().div_ceil(size);
        let active_workers = count.min(self.workers).max(1);
        let loader = self.loader.clone();
        let catalog = self.catalog.clone();
        let ordinals = Arc::new(ordinals);
        let classify = Arc::new(classify);
        let results = workers::run(cancel, count, active_workers, |jobs| {
            let loader = loader.clone();
            let catalog = catalog.clone();
            let ordinals = ordinals.clone();
            let filter = filter.clone();
            let columns = columns.clone();
            let classify = classify.clone();
            let cancel = cancel.clone();
            async move {
                eval_column_ordinals_worker(
                    loader, catalog, ordinals, size, jobs, filter, columns, cancel, classify,
                )
                .await
            }
        })
        .await?;
        let mut out = Vec::new();
        let mut scanned = 0u64;
        let mut opened = 0u64;
        for (chunk, chunk_scanned, chunk_opened) in results {
            out.extend(chunk);
            scanned += chunk_scanned;
            opened += chunk_opened;
        }
        Ok((out, scanned, opened))
    }

    /// Decode and project live ordinals in parallel with file-grouped windows and worker buffers.
    /// Returns `(projected, candidates_scanned, files_opened)`.
    pub(crate) async fn map_ordinals_parallel<T, F>(
        &self,
        mut ordinals: Vec<usize>,
        cancel: &crate::CancelToken,
        map: F,
    ) -> Result<(Vec<T>, u64, u64), Error>
    where
        T: Send + 'static,
        F: Fn(
                usize,
                &FileHit<'_>,
                &dyn crate::Record,
                &mut crate::TextScratch,
            ) -> Result<Option<T>, Error>
            + Send
            + Sync
            + 'static,
    {
        cancel.check()?;
        if ordinals.is_empty() {
            return Ok((Vec::new(), 0, 0));
        }
        let location = |i: &usize| {
            let r = self.catalog.sources.row_loc(*i);
            (r.file, r.start, r.end)
        };
        if !ordinals.is_sorted_by_key(location) {
            // Decode each packed location once while reordering the read requests.
            ordinals.sort_by_cached_key(location);
        }
        let size = ordinals
            .len()
            .div_ceil(self.workers)
            .clamp(1, read::BATCH * 8);
        let count = ordinals.len().div_ceil(size);
        let active_workers = count.min(self.workers).max(1);
        let loader = self.loader.clone();
        let catalog = self.catalog.clone();
        let ordinals = Arc::new(ordinals);
        let map = Arc::new(map);
        let results =
            workers::run(cancel, count, active_workers, |jobs| {
                let loader = loader.clone();
                let catalog = catalog.clone();
                let ordinals = ordinals.clone();
                let map = map.clone();
                let cancel = cancel.clone();
                async move {
                    map_ordinals_worker(loader, catalog, ordinals, size, jobs, cancel, map).await
                }
            })
            .await?;
        let mut out = Vec::new();
        let mut scanned = 0u64;
        let mut opened = 0u64;
        for (chunk, chunk_scanned, chunk_opened) in results {
            out.extend(chunk);
            scanned += chunk_scanned;
            opened += chunk_opened;
        }
        Ok((out, scanned, opened))
    }
}

#[allow(clippy::too_many_arguments)]
async fn eval_column_ordinals_worker<L: FileLoader, T, F>(
    loader: Arc<L>,
    catalog: Arc<FileCatalog>,
    ordinals: Arc<Vec<usize>>,
    size: usize,
    jobs: Arc<workers::Jobs>,
    filter: Arc<FileFilter>,
    columns: Arc<Vec<bool>>,
    cancel: crate::CancelToken,
    classify: Arc<F>,
) -> Result<(Vec<T>, u64, u64), Error>
where
    F: Fn(usize, Option<bool>, &dyn crate::Record, &[Option<bool>]) -> Result<Option<T>, Error>,
{
    let bindings = filter.bindings()?;
    let local_bindings = filter.local_bindings()?;
    let mut truth = vec![None; columns.len()];
    let mut reader = read::Reader::default();
    let mut scratch = L::Scratch::default();
    let mut text = crate::TextScratch::default();
    let mut out = Vec::new();
    let mut scanned = 0u64;
    loop {
        cancel.check()?;
        let Some(i) = jobs.next() else { break };
        let mut rest = &ordinals[i * size..((i + 1) * size).min(ordinals.len())];
        while !rest.is_empty() {
            let window = reader.window(&cancel, &catalog, rest, &jobs).await?;
            let (group, tail) = rest.split_at(window.count);
            for (j, &ordinal) in group.iter().enumerate() {
                cancel.check()?;
                scanned += 1;
                let hit = catalog.hit(ordinal);
                let bytes = window.reader.bytes(j);
                let mut eval_row = |record: &dyn crate::Record| -> Result<(), Error> {
                    let partial = filter.eval_column_inputs(
                        &bindings,
                        &local_bindings,
                        &hit,
                        record,
                        &columns,
                        &mut truth,
                        &mut text,
                    )?;
                    if let Some(item) = classify(ordinal, partial, record, &truth)? {
                        out.push(item);
                    }
                    Ok(())
                };
                if hit.is_raw_fallback {
                    eval_row(&crate::helpers::RawTextRecord::fallback(bytes))?;
                } else {
                    let mut emitted = false;
                    loader.decode(hit.clone(), bytes, &mut scratch, &mut |record| {
                        if emitted {
                            return Err(Error::Reader(
                                "loader decode emitted multiple records".into(),
                            ));
                        }
                        emitted = true;
                        eval_row(record)
                    })?;
                    if !emitted {
                        return Err(Error::Reader("loader decode emitted no record".into()));
                    }
                }
            }
            rest = tail;
        }
    }
    Ok((out, scanned, reader.take_files_opened()))
}

async fn map_ordinals_worker<L: FileLoader, T, F>(
    loader: Arc<L>,
    catalog: Arc<FileCatalog>,
    ordinals: Arc<Vec<usize>>,
    size: usize,
    jobs: Arc<workers::Jobs>,
    cancel: crate::CancelToken,
    map: Arc<F>,
) -> Result<(Vec<T>, u64, u64), Error>
where
    F: Fn(
        usize,
        &FileHit<'_>,
        &dyn crate::Record,
        &mut crate::TextScratch,
    ) -> Result<Option<T>, Error>,
{
    let mut reader = read::Reader::default();
    let mut scratch = L::Scratch::default();
    let mut text = crate::TextScratch::default();
    let mut out = Vec::new();
    let mut scanned = 0u64;
    loop {
        cancel.check()?;
        let Some(i) = jobs.next() else { break };
        let mut rest = &ordinals[i * size..((i + 1) * size).min(ordinals.len())];
        while !rest.is_empty() {
            let window = reader.window(&cancel, &catalog, rest, &jobs).await?;
            let (group, tail) = rest.split_at(window.count);
            for (j, &ordinal) in group.iter().enumerate() {
                cancel.check()?;
                scanned += 1;
                let hit = catalog.hit(ordinal);
                let bytes = window.reader.bytes(j);
                if hit.is_raw_fallback {
                    if let Some(item) = map(
                        ordinal,
                        &hit,
                        &crate::helpers::RawTextRecord::fallback(bytes),
                        &mut text,
                    )? {
                        out.push(item);
                    }
                } else {
                    let mut emitted = false;
                    loader.decode(hit.clone(), bytes, &mut scratch, &mut |record| {
                        if emitted {
                            return Err(Error::Reader(
                                "loader decode emitted multiple records".into(),
                            ));
                        }
                        emitted = true;
                        if let Some(item) = map(ordinal, &hit, record, &mut text)? {
                            out.push(item);
                        }
                        Ok(())
                    })?;
                    if !emitted {
                        return Err(Error::Reader("loader decode emitted no record".into()));
                    }
                }
            }
            rest = tail;
        }
    }
    Ok((out, scanned, reader.take_files_opened()))
}

#[cfg(test)]
#[path = "retainer.test.rs"]
mod tests;
