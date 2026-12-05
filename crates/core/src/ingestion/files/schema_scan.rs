//! Evaluate residual search predicates and schema obligations on the same decoded window.
use super::{
    scan::{RetainBudget, RetainStrategy, Retainer, ScanOutput},
    *,
};
use crate::{
    query::file_filter::{FileFilter, ScanSort},
    schema::{FsStatCache, ScanBatch, WorkerContext},
};

/// Per-record obligations in one sorted I/O worklist.
#[derive(Clone, Copy)]
pub(crate) struct TaskKind(u8);
impl TaskKind {
    const PENDING: u8 = 1;
    const IN_QUERY: u8 = 2;
    const CHECK: u8 = 4;
    const UNIQUE: u8 = 8;
    const KNOWN_BAD: u8 = 16;

    pub(crate) fn new(
        pending: bool,
        query: bool,
        checks: bool,
        keys: bool,
        known_bad: bool,
    ) -> Self {
        debug_assert!(!pending || query);
        let mut bits = 0;
        for (active, flag) in [
            (pending, Self::PENDING),
            (query, Self::IN_QUERY),
            (checks, Self::CHECK),
            (keys, Self::UNIQUE),
            (known_bad, Self::KNOWN_BAD),
        ] {
            if active {
                bits |= flag;
            }
        }
        let kind = Self(bits);
        debug_assert!(kind.has(Self::IN_QUERY) || kind.has(Self::UNIQUE));
        kind
    }
    fn has(self, flag: u8) -> bool {
        debug_assert!(flag.is_power_of_two() && flag <= Self::KNOWN_BAD);
        self.0 & flag != 0
    }
}

/// Policy shared by workers. Late uniqueness or deferred stat checks decide membership after merge.
pub(crate) struct ScanPolicy {
    pub(crate) summary: bool,
    pub(crate) collection_keys: bool,
    pub(crate) sort: bool,
    pub(crate) strategy: RetainStrategy,
    pub(crate) late: bool,
}

/// Results before query-scoped indexing and duplicate finalization.
pub(crate) struct SchemaScanOutput {
    pub(crate) matched: Vec<usize>,
    pub(crate) batch: Option<ScanBatch>,
    pub(crate) scan: ScanOutput,
}

impl SchemaScanOutput {
    fn new(ctx: &WorkerContext, summary: bool) -> Self {
        Self {
            matched: Vec::new(),
            batch: ctx.plan.as_ref().map(|p| ScanBatch::new(p, summary)),
            scan: Default::default(),
        }
    }
    fn merge(&mut self, other: Self) {
        debug_assert_eq!(self.batch.is_some(), other.batch.is_some());
        if let (Some(a), Some(b)) = (&mut self.batch, other.batch) {
            a.merge(b);
        }
        self.matched.extend(other.matched);
        self.scan.verified.extend(other.scan.verified);
        self.scan.retained.extend(other.scan.retained);
        self.scan.files_opened += other.scan.files_opened;
        self.scan.candidates_scanned += other.scan.candidates_scanned;
        debug_assert!(self.scan.files_opened <= self.scan.candidates_scanned);
    }
}

/// The reader takes contiguous ordinal slices, so tags occupy a parallel byte array.
struct Pass<L> {
    loader: Arc<L>,
    catalog: Arc<FileCatalog>,
    filter: Arc<FileFilter>,
    ctx: Arc<WorkerContext>,
    policy: ScanPolicy,
    ordinals: Vec<usize>,
    kinds: Vec<TaskKind>,
    chunks: Vec<Range<usize>>,
}

impl<L: FileLoader> FileCollection<L> {
    pub(crate) async fn scan_schema_parallel(
        &self,
        ctx: Arc<WorkerContext>,
        filter: Arc<FileFilter>,
        mut work: Vec<(usize, TaskKind)>,
        policy: ScanPolicy,
    ) -> Result<SchemaScanOutput, Error> {
        filter.cancel.check()?;
        let mut out = SchemaScanOutput::new(&ctx, policy.summary);
        if work.is_empty() {
            return Ok(out);
        }
        let location = |(i, _): &(usize, TaskKind)| {
            let r = self.catalog.sources.row_loc(*i);
            (r.file, r.start, r.end)
        };
        if !work.is_sorted_by_key(location) {
            work.sort_by_cached_key(location);
        }
        let size = work.len().div_ceil(self.workers).clamp(1, read::BATCH * 8);
        let chunks = self.file_chunks(&work, size);
        let workers = chunks.len().min(self.workers);
        debug_assert!((1..=self.workers).contains(&workers));
        let share = RetainBudget::default().share(workers);
        let (ordinals, kinds) = work.into_iter().unzip();
        let pass = Arc::new(Pass {
            loader: self.loader.clone(),
            catalog: self.catalog.clone(),
            ctx,
            filter,
            policy,
            ordinals,
            kinds,
            chunks,
        });
        for local in workers::run(&pass.filter.cancel, pass.chunks.len(), workers, |jobs| {
            pass.clone()
                .worker(jobs, Retainer::new(pass.policy.strategy.clone(), share))
        })
        .await?
        {
            out.merge(local);
        }
        debug_assert_eq!(out.scan.candidates_scanned as usize, pass.ordinals.len());
        Ok(out)
    }

    /// Keep adjacent ranges of one source file on the same reader across window boundaries.
    fn file_chunks(&self, work: &[(usize, TaskKind)], size: usize) -> Vec<Range<usize>> {
        debug_assert!(size > 0 && !work.is_empty());
        let mut start = 0;
        let mut chunks = Vec::with_capacity(work.len().div_ceil(size));
        while start < work.len() {
            let mut end = (start + size).min(work.len());
            if end < work.len() {
                let file = self.catalog.sources.row_loc(work[end - 1].0).file;
                end += work[end..]
                    .partition_point(|(i, _)| self.catalog.sources.row_loc(*i).file == file);
            }
            chunks.push(start..end);
            start = end;
        }
        debug_assert_eq!(chunks.last().unwrap().end, work.len());
        chunks
    }
}

/// Buffers and accumulators owned by one scan worker.
struct Worker<L: FileLoader> {
    fs: FsStatCache,
    text: crate::TextScratch,
    scratch: L::Scratch,
    retain: Retainer,
    out: SchemaScanOutput,
}
impl<L: FileLoader> Pass<L> {
    async fn worker(
        self: Arc<Self>,
        jobs: Arc<workers::Jobs>,
        retain: Retainer,
    ) -> Result<SchemaScanOutput, Error> {
        let mut state = Worker::<L> {
            out: SchemaScanOutput::new(&self.ctx, self.policy.summary),
            fs: FsStatCache::worker(self.ctx.fs.clone()),
            text: Default::default(),
            scratch: Default::default(),
            retain,
        };
        let mut reader = read::Reader::default();
        let bindings = self.filter.bindings()?;
        let local = self.filter.local_bindings()?;
        while let Some(chunk) = jobs.next() {
            let Range { mut start, end } = self.chunks[chunk];
            while start < end {
                let window = reader
                    .window(
                        &self.filter.cancel,
                        &self.catalog,
                        &self.ordinals[start..end],
                        &jobs,
                    )
                    .await?;
                debug_assert!((1..=end - start).contains(&window.count));
                for j in 0..window.count {
                    self.filter.cancel.check()?;
                    let ordinal = self.ordinals[start + j];
                    let kind = self.kinds[start + j];
                    let hit = self.catalog.hit(ordinal);
                    let pending = kind.has(TaskKind::PENDING);
                    let sort = match (pending, self.policy.sort) {
                        (true, true) => ScanSort::All,
                        (false, true) => ScanSort::SuffixOnly(0),
                        _ => ScanSort::None,
                    };
                    let request = ScanQuery {
                        worker_text: None,
                        filter: &self.filter,
                        bindings: &bindings,
                        local_bindings: &local,
                        segment: hit.handle.segment,
                        slot: hit.handle.slot,
                        sort,
                        hit,
                    };
                    self.decode(&request, kind, ordinal, window.reader, j, &mut state)?;
                }
                start += window.count;
                state.out.scan.candidates_scanned += window.count as u64;
            }
        }
        state.out.scan.files_opened = reader.take_files_opened();
        debug_assert!(state.out.scan.files_opened <= state.out.scan.candidates_scanned);
        if !state.retain.retained.is_empty() {
            state.out.scan.retained.push(state.retain.retained);
        }
        Ok(state.out)
    }

    fn decode(
        &self,
        request: &ScanQuery<'_>,
        kind: TaskKind,
        ordinal: usize,
        reader: &read::Reader,
        j: usize,
        state: &mut Worker<L>,
    ) -> Result<(), Error> {
        debug_assert!(!request.hit.is_raw_fallback);
        let mut emitted = false;
        self.loader.decode(
            request.hit.clone(),
            reader.bytes(j),
            &mut state.scratch,
            &mut |record| {
                if emitted {
                    return Err(Error::Reader("loader emitted multiple records".into()));
                }
                emitted = true;
                let key = if !kind.has(TaskKind::IN_QUERY) {
                    None
                } else if kind.has(TaskKind::PENDING) || self.policy.sort {
                    request.evaluate(record, &mut state.text)?.0
                } else {
                    Some(Ok(Box::default()))
                };
                let matched = key.is_some();
                let mut bad = kind.has(TaskKind::KNOWN_BAD);
                if let Some(batch) = &mut state.out.batch {
                    let checks = matched && kind.has(TaskKind::CHECK);
                    let keys =
                        kind.has(TaskKind::UNIQUE) && (matched || self.policy.collection_keys);
                    bad |= self.ctx.record(
                        batch,
                        &mut state.fs,
                        record,
                        (request.segment, request.slot),
                        checks,
                        keys,
                    )?;
                }
                if let Some(key) = key {
                    if kind.has(TaskKind::PENDING) {
                        state.out.matched.push(ordinal);
                    }
                    if self.retain_candidate(bad) {
                        state.retain.consider(
                            ordinal,
                            request.hit.ordinal as usize,
                            &key,
                            reader,
                            j,
                            self.catalog.sources.mapped,
                        );
                        state.out.scan.verified.push((ordinal, key));
                    }
                }
                Ok(())
            },
        )?;
        if !emitted {
            return Err(Error::Reader("loader emitted no record".into()));
        }
        Ok(())
    }

    fn retain_candidate(&self, bad: bool) -> bool {
        !self.policy.summary
            && match self.ctx.options.mode {
                crate::SchemaMode::ValidOnly => !bad,
                crate::SchemaMode::InvalidOnly => bad || self.policy.late,
                crate::SchemaMode::Annotate => true,
            }
    }
}
