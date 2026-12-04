//! Project validated files in parallel and assign their records to uniform segment jobs.
use super::{
    catalog::{FileExtent, Location, Row, Segment},
    input::Input,
    live::{PublishedSegment, Publisher},
    pack::{Fill, Piece},
    *,
};
use crate::FieldBackend;
use crate::storage::{
    Projection, Projector,
    repack::{IndexSlice, repack},
};
use std::{mem, sync::Mutex};
use tokio::{
    sync::{Mutex as AsyncMutex, RwLock, mpsc},
    task::JoinSet,
};

pub(super) async fn run<L: FileLoader>(
    loader: Arc<L>,
    publisher: Arc<Publisher>,
    limits: (u32, usize),
) -> Result<(), Error> {
    let limit = if publisher.spill.is_some() && publisher.options.max_workers.is_none() {
        default_spill_workers(&publisher.settings, limits)
    } else {
        usize::MAX
    };
    let workers = publisher.options.workers(limit).max(1);
    run_workers(loader, publisher, workers, None, limits).await
}

fn default_spill_workers(settings: &Settings, limits: (u32, usize)) -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    spill_worker_limit(cpus, available_memory_bytes(), settings.auto_fts, limits)
}

/// Derive a dynamic streaming worker cap from CPU count, available memory, FTS mode,
/// and configured segment limits so worker scratch buffers stay bounded without a fixed cap.
pub(super) fn spill_worker_limit(
    cpus: usize,
    available_mem: Option<usize>,
    auto_fts: bool,
    (segment_records, segment_bytes): (u32, usize),
) -> usize {
    const MIB: usize = 1024 * 1024;
    let cpus = cpus.max(1);
    let default_records = crate::segmentation::RECORDS_PER_SEGMENT as usize;
    let record_scale = (segment_records as usize).div_ceil(default_records).max(1);
    let base_bytes = (segment_bytes / 2)
        .max(4 * MIB)
        .saturating_mul(record_scale)
        .saturating_add(4 * MIB);
    let fts_bytes = if auto_fts {
        (4 * MIB).saturating_add((4 * MIB).saturating_mul(record_scale))
    } else {
        0
    };
    let per_worker = base_bytes.saturating_add(fts_bytes).max(1);
    let cpu_budget = (96 * MIB)
        .saturating_add(cpus.saturating_mul(MIB))
        .min(256 * MIB);
    let budget = available_mem.map_or(cpu_budget, |avail| cpu_budget.min(avail / 8));
    (budget / per_worker).clamp(1, cpus)
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_meminfo_available(text: &str) -> Option<usize> {
    let parse_kib = |key: &str| -> Option<usize> {
        let line = text.lines().find(|line| line.starts_with(key))?;
        let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        let bytes = kib.saturating_mul(1024);
        Some(usize::try_from(bytes).unwrap_or(usize::MAX))
    };
    parse_kib("MemAvailable:").or_else(|| parse_kib("MemFree:"))
}

#[cfg(target_os = "linux")]
fn cgroup_v2_headroom(rel: &str) -> Option<usize> {
    let root = Path::new("/sys/fs/cgroup");
    let mut dir = root.join(rel.trim_start_matches('/'));
    let mut best: Option<usize> = None;
    loop {
        if let Ok(raw) = std::fs::read_to_string(dir.join("memory.max"))
            && let Ok(limit) = raw.trim().parse::<u64>()
        {
            let current = std::fs::read_to_string(dir.join("memory.current"))
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(0);
            let headroom = usize::try_from(limit.saturating_sub(current)).unwrap_or(usize::MAX);
            best = Some(best.map_or(headroom, |prev| prev.min(headroom)));
        }
        if dir == root || !dir.pop() || !dir.starts_with(root) {
            break;
        }
    }
    best
}

#[cfg(target_os = "linux")]
fn cgroup_v1_headroom(rel: &str) -> Option<usize> {
    let dir = Path::new("/sys/fs/cgroup/memory").join(rel.trim_start_matches('/'));
    let limit: u64 = std::fs::read_to_string(dir.join("memory.limit_in_bytes"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    if limit >= (1u64 << 60) {
        return None;
    }
    let usage: u64 = std::fs::read_to_string(dir.join("memory.usage_in_bytes"))
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    Some(usize::try_from(limit.saturating_sub(usage)).unwrap_or(usize::MAX))
}

#[cfg(target_os = "linux")]
fn cgroup_available_memory() -> Option<usize> {
    let text = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let mut best: Option<usize> = None;
    for line in text.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(_id), Some(controllers), Some(rel)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let headroom = if controllers.is_empty() {
            cgroup_v2_headroom(rel)
        } else if controllers.split(',').any(|c| c == "memory") {
            cgroup_v1_headroom(rel)
        } else {
            None
        };
        if let Some(bytes) = headroom {
            best = Some(best.map_or(bytes, |prev| prev.min(bytes)));
        }
    }
    best
}

fn available_memory_bytes() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        let host = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|text| parse_meminfo_available(&text));
        let cgroup = cgroup_available_memory();
        match (host, cgroup) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

pub(super) async fn run_paths<L: FileLoader>(
    loader: Arc<L>,
    publisher: Arc<Publisher>,
    paths: Vec<PathBuf>,
) -> Result<(), Error> {
    assert!(!paths.is_empty());
    let workers = publisher.options.workers(paths.len()).max(1);
    let records = publisher.options.resolve_segment_records()?;
    let bytes = publisher.options.resolve_segment_bytes()?;
    run_workers(loader, publisher, workers, Some(paths), (records, bytes)).await
}

/// Only assignment of projected records and collection of completed segments hold these locks.
struct Shared {
    accumulator: Mutex<Accumulator>,
    queue: Mutex<PublishQueue>,
    workers_remaining: std::sync::atomic::AtomicUsize,
    shutdown: crate::CancelToken,
}

/// Streaming builds register long-lived path and file metadata on one thread so that
/// temporary worker allocations can be released independently after sealing.
enum WorkerInput {
    Pending(mpsc::Receiver<Vec<PathBuf>>),
    Registered(mpsc::Receiver<input::SourcesBatch>),
}

impl WorkerInput {
    fn channel(publisher: &Arc<Publisher>, workers: usize) -> (Discovery, Self) {
        let (tx, rx) = if publisher.spill.is_some() {
            let (tx, rx) = mpsc::channel(workers * 2);
            (
                DiscoverySender::Registered(publisher.clone(), tx),
                Self::Registered(rx),
            )
        } else {
            let (tx, rx) = mpsc::channel(workers * 2);
            (DiscoverySender::Paths(tx), Self::Pending(rx))
        };
        (Discovery { tx, workers }, rx)
    }

    async fn receive(
        &mut self,
        publisher: &Publisher,
    ) -> Result<Option<input::SourcesBatch>, Error> {
        publisher.cancel.check()?;
        match self {
            Self::Pending(rx) => rx
                .recv()
                .await
                .map(|batch| publisher.register(batch).map(Into::into))
                .transpose(),
            Self::Registered(rx) => Ok(rx.recv().await),
        }
    }
}

/// Keep each streaming sealer and its scratch buffers on the same thread across batches.
/// Joining these threads on drop also orders staging cleanup after every in-flight write.
#[derive(Default)]
struct SpillWorkers {
    threads: Vec<std::thread::JoinHandle<()>>,
    shutdown: crate::CancelSource,
}

impl SpillWorkers {
    fn spawn(
        &mut self,
        work: impl Future<Output = Result<(), Error>> + Send + 'static,
        tasks: &mut JoinSet<Result<(), Error>>,
    ) -> Result<(), Error> {
        let shutdown = self.shutdown.token();
        let runtime = tokio::runtime::Handle::current();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("catalog-spill".into())
            .spawn(move || {
                let result = runtime.block_on(async move {
                    tokio::select! {
                        () = shutdown.cancelled() => Err(Error::Cancelled),
                        result = work => result,
                    }
                });
                let _ = tx.send(result);
            })?;
        self.threads.push(thread);
        tasks.spawn(async move { rx.await.map_err(|err| Error::Storage(err.to_string()))? });
        Ok(())
    }
}

impl Drop for SpillWorkers {
    fn drop(&mut self) {
        self.shutdown.cancel();
        for thread in self.threads.drain(..) {
            // A panic already closed the worker's result channel and surfaced as a build error.
            let _ = thread.join();
        }
    }
}

async fn run_workers<L: FileLoader>(
    loader: Arc<L>,
    publisher: Arc<Publisher>,
    workers: usize,
    paths: Option<Vec<PathBuf>>,
    (records, bytes): (u32, usize),
) -> Result<(), Error> {
    assert!(records > 0);
    assert!(bytes > 0);
    assert!(workers > 0);
    let mut tasks = JoinSet::new();
    let mut spill_workers = publisher.spill.as_ref().map(|_| SpillWorkers::default());
    let shutdown = spill_workers
        .as_ref()
        .map_or_else(crate::CancelToken::none, |w| w.shutdown.token());
    let shared = Arc::new(Shared {
        accumulator: Mutex::new(Accumulator::new(records, bytes)),
        queue: Default::default(),
        workers_remaining: workers.into(),
        shutdown,
    });
    let (discovery, rx) = WorkerInput::channel(&publisher, workers);
    let rx = Arc::new(AsyncMutex::new(rx));
    let budget = Arc::new(RwLock::new(()));
    for _ in 0..workers {
        let work = worker(
            loader.clone(),
            publisher.clone(),
            rx.clone(),
            budget.clone(),
            shared.clone(),
            (records, bytes),
        );
        if let Some(threads) = &mut spill_workers {
            threads.spawn(work, &mut tasks)?;
        } else {
            tasks.spawn(work);
        }
    }
    tasks.spawn(async move {
        match paths {
            Some(paths) => discovery.ordered(paths.into_iter()).await,
            None => loader.discover(discovery).await,
        }
    });
    drop(rx);
    join_workers(&mut tasks, &publisher.cancel).await?;
    if publisher.spill.is_some() {
        assert!(shared.queue.lock().unwrap().groups.is_empty());
        return Ok(());
    }
    let eof = shared.accumulator.lock().unwrap().finish();
    if let Some((job, close)) = eof {
        let shared = shared.clone();
        tokio::task::spawn_blocking(move || {
            complete_jobs(
                vec![job],
                vec![close],
                &mut None,
                &publisher,
                &shared,
                workers,
            )
        })
        .await
        .map_err(|error| Error::Storage(error.to_string()))??;
    }
    assert!(shared.queue.lock().unwrap().groups.is_empty());
    Ok(())
}

async fn join_workers(
    tasks: &mut JoinSet<Result<(), Error>>,
    cancel: &crate::CancelToken,
) -> Result<(), Error> {
    loop {
        let result = tokio::select! {
            () = cancel.cancelled() => Err(Error::Cancelled),
            outcome = tasks.join_next() => match outcome {
                None => return Ok(()),
                Some(outcome) => outcome.map_err(|e| Error::Storage(e.to_string()))
                    .and_then(|result| result),
            }
        };
        if let Err(error) = result {
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
            return Err(error);
        }
    }
}

/// A single file's validated projections and bounded spills, discarded together on parser error.
struct Staging {
    /// Projected records for the current file. Drained (not taken) on commit to retain capacity!
    tail: Vec<(Row, Projection, usize)>,
    /// Spilled full pieces only when a single file reaches `segment_records` or `segment_bytes`.
    parts: Vec<Piece>,
    /// Cumulative `flat_bytes` of records currently in `tail`.
    tail_bytes: usize,
    field_backend: FieldBackend,
    segment_records: u32,
    segment_bytes: usize,
}

impl Staging {
    fn new(field_backend: FieldBackend, (segment_records, segment_bytes): (u32, usize)) -> Self {
        assert!(segment_records > 0);
        assert!(segment_bytes > 0);
        Self {
            tail: vec![],
            parts: vec![],
            tail_bytes: 0,
            field_backend,
            segment_records,
            segment_bytes,
        }
    }

    fn rows(&self) -> impl Iterator<Item = &Row> {
        self.parts
            .iter()
            .flat_map(|piece| &piece.rows)
            .chain(self.tail.iter().map(|entry| &entry.0))
    }

    fn clear(&mut self) {
        self.tail.clear();
        self.parts.clear();
        self.tail_bytes = 0;
    }

    fn emit<'a>(
        &mut self,
        row: Row,
        projection: Projection,
        sealer: &mut Option<SegmentBuilder<'a>>,
        publisher: &'a Publisher,
    ) -> Result<(), Error> {
        assert!(row.loc.start <= row.loc.end);
        let cost = projection.flat_bytes(self.field_backend);
        self.tail_bytes = self
            .tail_bytes
            .checked_add(cost)
            .expect("file staging bytes overflow");
        self.tail.push((row, projection, cost));
        assert!(self.tail.len() <= self.segment_records as usize);
        if self.tail.len() == self.segment_records as usize || self.tail_bytes >= self.segment_bytes
        {
            let mut field_bytes = Vec::with_capacity(self.tail.len());
            let rows = self.tail.drain(..).map(|(row, projection, cost)| {
                field_bytes.push(cost);
                (row, projection)
            });
            let (rows, index) = seal_projected(rows, sealer, publisher, 1)?;
            assert_eq!(field_bytes.len(), rows.len());
            self.parts.push(Piece {
                rows,
                index,
                field_bytes,
            });
            self.tail_bytes = 0;
        }
        Ok(())
    }

    fn validate(&self) -> Result<Option<Box<[usize]>>, (FailureKind, String)> {
        if self.parts.is_empty() && self.tail.len() <= 1 {
            return Ok(None);
        }
        let mut ranges: Vec<_> = self
            .rows()
            .enumerate()
            .map(|(i, row)| (row.loc.start, row.loc.end, i))
            .collect();
        let sorted = ranges.is_sorted();
        if !sorted {
            ranges.sort_unstable()
        }
        if ranges
            .windows(2)
            .any(|range| range[0].0 == range[1].0 && range[0].1 == range[1].1)
        {
            return Err((FailureKind::InvalidRange, "duplicate record range".into()));
        }
        Ok((!sorted).then(|| ranges.into_iter().map(|range| range.2).collect()))
    }

    fn commit(
        &mut self,
        id: usize,
        content_hash: u64,
        range_order: Option<Box<[usize]>>,
        local: &mut LocalBatch,
    ) {
        assert!(self.tail.len() < self.segment_records as usize);
        assert!(self.tail_bytes < self.segment_bytes);
        let tail_len = self.tail.len();
        let count = tail_len
            + self
                .parts
                .iter()
                .map(|piece| piece.rows.len())
                .sum::<usize>();
        assert!(
            range_order
                .as_ref()
                .is_none_or(|order| order.len() == count)
        );
        local.flat_bytes = local
            .flat_bytes
            .checked_add(self.tail_bytes)
            .expect("local staging bytes overflow");
        local.has_parts |= !self.parts.is_empty();
        local.rows.append(&mut self.tail);
        local.files.push(LocalFile {
            extent: FileExtent {
                failure: None,
                file: id,
                count,
                range_order,
                content_hash,
            },
            parts: mem::take(&mut self.parts),
            tail_len,
        });
        self.tail_bytes = 0;
    }
}

/// A complete file's placement and slice into the worker-local projected row buffer.
struct LocalFile {
    extent: FileExtent,
    /// Spilled giant-file pieces (empty for 99.99% of files).
    parts: Vec<Piece>,
    /// Number of rows in `LocalBatch::rows` belonging to this file (after `parts`).
    tail_len: usize,
}

/// A read batch shares one projection buffer across its files.
#[derive(Default)]
struct LocalBatch {
    prepared_text: Option<Arc<crate::storage::ProjectedTextWord>>,
    files: Vec<LocalFile>,
    rows: Vec<(Row, Projection, usize)>,
    flat_bytes: usize,
    has_parts: bool,
}

/// Parsing, giant-file transactions and lazy sealing scratch belonging to one worker.
struct Worker<'a> {
    seen_revision: usize,
    text_scratch: Option<crate::storage::TextWordScratch>,
    publisher: &'a Publisher,
    projector: Projector<'a>,
    sealer: Option<SegmentBuilder<'a>>,
    staging: Staging,
    local: LocalBatch,
}

impl<'a> Worker<'a> {
    fn new(publisher: &'a Publisher, limits: (u32, usize)) -> Self {
        Self {
            publisher,
            text_scratch: None,
            seen_revision: 0,
            projector: Projector::new(&publisher.settings, publisher.relation_targets.clone()),
            sealer: None,
            staging: Staging::new(publisher.options.field_backend, limits),
            local: LocalBatch::default(),
        }
    }

    fn flush(&mut self, shared: &Shared) -> Result<(), Error> {
        assert!(self.local.prepared_text.is_none());
        if self.local.files.is_empty() {
            assert!(self.local.rows.is_empty());
            assert_eq!(self.local.flat_bytes, 0);
            return Ok(());
        }

        if self.publisher.settings.auto_fts
            && !self.local.has_parts
            && Projection::TEXT_WORD_ROWS.contains(&self.local.rows.len())
        {
            self.local.prepared_text = Some(Projection::prepare_text_word(
                self.text_scratch
                    .get_or_insert_with(crate::storage::TextWordScratch::new),
                &mut self.local.rows,
            ));
        }
        if self.seen_revision != self.projector.seen.revision() {
            self.publisher
                .seen
                .lock()
                .unwrap()
                .merge(&self.projector.seen);
            self.seen_revision = self.projector.seen.revision();
        }
        let mut jobs = Vec::new();
        let mut closes = Vec::new();
        shared
            .accumulator
            .lock()
            .unwrap()
            .push_local(&mut self.local, &mut jobs, &mut closes);
        complete_jobs(jobs, closes, &mut self.sealer, self.publisher, shared, 1)
    }
}

fn classify_parse_error(error: Error) -> (FailureKind, String) {
    let kind = match error {
        Error::FileSchema(_) => FailureKind::Schema,
        Error::InvalidRecordRange => FailureKind::InvalidRange,
        _ => FailureKind::Parse,
    };
    (kind, error.to_string())
}

async fn parse<L: FileLoader>(
    loader: &L,
    source: FileInput<'_>,
    file: (usize, u64),
    scratch: &mut L::Scratch,
    worker: &mut Worker<'_>,
) -> Result<(), Error> {
    let (id, content_hash) = file;
    let publisher = worker.publisher;
    let staged = &mut worker.staging;
    debug_assert!(staged.tail.is_empty());
    debug_assert!(staged.parts.is_empty());
    let seen = worker.projector.seen.checkpoint();
    let mut callback_error = None;
    let parsed = loader
        .records(source, scratch, |range, name, value| {
            #[cfg(test)]
            let capacity = staged.tail.capacity();
            let result = (|| {
                if range.start > range.end || range.end > source.version.len {
                    Err(Error::InvalidRecordRange)
                } else {
                    staged.emit(
                        Row {
                            id: name.into(),
                            loc: Location {
                                file: id,
                                start: range.start,
                                end: range.end,
                            },
                        },
                        worker.projector.project(value)?,
                        &mut worker.sealer,
                        publisher,
                    )
                }
            })();
            #[cfg(test)]
            if staged.tail.capacity() > capacity {
                publisher.tail_growth_files.lock().unwrap().push(id);
            }
            if let Err(error) = &result {
                callback_error = Some(error.clone())
            }
            result
        })
        .await;
    let validated = match callback_error.map_or(parsed, Err) {
        Ok(()) => staged.validate(),
        Err(error @ (Error::Storage(_) | Error::Cancelled)) => return Err(error),
        Err(error) => Err(classify_parse_error(error)),
    };
    match validated {
        Ok(order) => {
            staged.commit(id, content_hash, order, &mut worker.local);
            Ok(())
        }
        Err((kind, message)) => {
            worker.projector.seen.rollback(seen);
            staged.clear();
            stage_failure(worker, file, source, loader.metadata_root(), kind, message)?;
            Ok(())
        }
    }
}

#[cold]
fn stage_failure(
    worker: &mut Worker<'_>,
    (id, content_hash): (usize, u64),
    source: FileInput<'_>,
    root: Option<&Path>,
    kind: FailureKind,
    message: String,
) -> Result<(), Error> {
    let FileInput {
        path,
        version,
        bytes,
    } = source;
    let publisher = worker.publisher;
    if !publisher.options.index_failed_as_raw_text {
        publisher.failed(
            id,
            FailedFile::new(path.into(), Some(version), kind, message, Some(bytes)),
        );
    } else {
        let name = root
            .and_then(|root| path.strip_prefix(root).ok())
            .unwrap_or_else(|| path.file_name().map(Path::new).unwrap_or(path));
        let row = Row {
            id: name.to_string_lossy().as_ref().into(),
            loc: Location {
                file: id,
                start: 0,
                end: version.len,
            },
        };
        let projection = worker
            .projector
            .project(&crate::helpers::RawTextRecord::fallback(bytes))?;
        worker
            .staging
            .emit(row, projection, &mut worker.sealer, publisher)?;
        worker
            .staging
            .commit(id, content_hash, None, &mut worker.local);
        worker.local.files.last_mut().unwrap().extent.failure = Some(Box::new(FailedFile::new(
            path.into(),
            Some(version),
            kind,
            message,
            None,
        )));
    }
    Ok(())
}

async fn worker<L: FileLoader>(
    loader: Arc<L>,
    publisher: Arc<Publisher>,
    rx: Arc<AsyncMutex<WorkerInput>>,
    budget: Arc<RwLock<()>>,
    shared: Arc<Shared>,
    limits: (u32, usize),
) -> Result<(), Error> {
    let mut input = Input::default();
    let mut scratch = L::Scratch::default();
    let mut worker = Worker::new(&publisher, limits);
    loop {
        let Some(mut paths) = rx.lock().await.receive(&publisher).await? else {
            break;
        };
        while !paths.is_empty() || input.pending() {
            let large = !publisher.mapped && input.oversized();
            let _shared = if large {
                None
            } else {
                Some(budget.read().await)
            };
            let _large = if large {
                Some(budget.write().await)
            } else {
                None
            };
            if publisher.spill.is_some() {
                input.read(&mut paths, &publisher, large)?;
            } else {
                let publisher = publisher.clone();
                (input, paths) = tokio::task::spawn_blocking(move || {
                    input.read(&mut paths, &publisher, large)?;
                    Ok::<_, Error>((input, paths))
                })
                .await
                .map_err(|error| Error::Storage(error.to_string()))??;
            }
            for file in &input.files {
                shared.shutdown.check()?;
                worker.publisher.cancel.check()?;
                parse(
                    &*loader,
                    input.record(file),
                    (file.id, file.content_hash),
                    &mut scratch,
                    &mut worker,
                )
                .await?;
                if worker.local.has_parts
                    || worker.local.rows.len() >= worker.staging.segment_records as usize
                    || worker.local.flat_bytes >= worker.staging.segment_bytes
                {
                    worker.flush(&shared)?;
                }
            }
            worker.flush(&shared)?;
            input.clear(large);
        }
    }
    if publisher.spill.is_some() {
        finish_spill_worker(&shared, &mut worker.sealer, &publisher)?;
    }
    Ok(())
}

fn finish_spill_worker<'a>(
    shared: &Shared,
    sealer: &mut Option<SegmentBuilder<'a>>,
    publisher: &'a Publisher,
) -> Result<(), Error> {
    shared.shutdown.check()?;
    if shared
        .workers_remaining
        .fetch_sub(1, std::sync::atomic::Ordering::AcqRel)
        == 1
    {
        // The last worker owns the remaining jobs and can reuse its sealer's scratch space.
        let eof = shared.accumulator.lock().unwrap().finish();
        if let Some((job, close)) = eof {
            complete_jobs(vec![job], vec![close], sealer, publisher, shared, 1)?;
        }
    }
    Ok(())
}

/// An ordered run of projected or already sealed records.
enum Chunk {
    Projected(Vec<(Row, Projection)>),
    SealedSlice { rows: Vec<Row>, slice: IndexSlice },
}

/// Material to seal outside the accumulator lock.
enum SealWork {
    Build(Vec<(Row, Projection)>),
    Ready(Arc<Segment>),
    Repack(Vec<Chunk>),
}

/// One destination segment within a file-atomic publication.
struct SealJob {
    group_id: u64,
    slot_in_group: u32,
    work: SealWork,
}

/// All file extents assigned to a completed group.
struct GroupClose {
    group_id: u64,
    total_segments: u32,
    files: Vec<FileExtent>,
}

/// Assigns records to global segment boundaries while preserving complete file extents.
struct Accumulator {
    segment_records: u32,
    segment_bytes: usize,
    group_id: u64,
    group_segments: u32,
    group_files: Vec<FileExtent>,
    fill: Fill,
    pending: Vec<Chunk>,
    pending_rows: u32,
}

impl Accumulator {
    fn new(segment_records: u32, segment_bytes: usize) -> Self {
        Self {
            segment_records,
            segment_bytes,
            group_id: 0,
            group_segments: 0,
            group_files: vec![],
            fill: Fill::default(),
            pending: vec![],
            pending_rows: 0,
        }
    }

    fn job(&mut self, work: SealWork) -> SealJob {
        assert!(self.group_segments < u32::MAX);
        let slot = self.group_segments;
        self.group_segments += 1;
        SealJob {
            group_id: self.group_id,
            slot_in_group: slot,
            work,
        }
    }

    fn close(&mut self) -> GroupClose {
        assert!(self.fill.empty());
        assert!(self.pending_rows == 0);
        assert!(self.pending.is_empty());
        assert!(!self.group_files.is_empty());
        let close = GroupClose {
            group_id: self.group_id,
            total_segments: mem::take(&mut self.group_segments),
            files: mem::take(&mut self.group_files),
        };
        self.group_id += 1;
        close
    }

    fn finish(&mut self) -> Option<(SealJob, GroupClose)> {
        if self.pending.is_empty() {
            self.check_file_boundary();
            return None;
        }
        let job = self.peel();
        self.fill = Fill::default();
        Some((job, self.close()))
    }

    fn check_file_boundary(&self) {
        assert_eq!(self.pending_rows, self.fill.records());
        assert!(self.fill.bytes() < self.segment_bytes);
        if self.fill.empty() {
            assert!(self.pending.is_empty());
            assert!(self.group_segments == 0);
            assert!(self.group_files.is_empty());
        }
    }

    fn peel(&mut self) -> SealJob {
        let expected = mem::take(&mut self.pending_rows);
        assert!(expected > 0);
        assert!(!self.pending.is_empty());
        if self.pending.len() == 1 && matches!(self.pending[0], Chunk::Projected(_)) {
            let Some(Chunk::Projected(rows)) = self.pending.pop() else {
                unreachable!()
            };
            assert_eq!(rows.len(), expected as usize);
            return self.job(SealWork::Build(rows));
        }
        let slices = mem::take(&mut self.pending);
        let count: usize = slices
            .iter()
            .map(|chunk| match chunk {
                Chunk::Projected(rows) => rows.len(),
                Chunk::SealedSlice { rows, .. } => rows.len(),
            })
            .sum();
        assert_eq!(count, expected as usize);
        self.job(SealWork::Repack(slices))
    }

    fn push_piece(&mut self, piece: Piece, jobs: &mut Vec<SealJob>) {
        assert_eq!(piece.rows.len(), piece.field_bytes.len());
        assert_eq!(piece.rows.len(), piece.index.count as usize);
        assert!(piece.index.count > 0);
        assert!(piece.index.count <= self.segment_records);
        if self.fill.empty() {
            assert!(
                piece.index.count == self.segment_records
                    || piece.field_bytes.iter().sum::<usize>() >= self.segment_bytes
            );
            debug_assert!(
                piece.field_bytes[..piece.field_bytes.len() - 1]
                    .iter()
                    .sum::<usize>()
                    < self.segment_bytes
            );
            jobs.push(self.job(SealWork::Ready(Arc::new(Segment {
                disk_id: 0,
                rows: super::mapped_catalog::SegmentRows::Owned(piece.rows),
                indexes: piece.index,
            }))));
            return;
        }
        let mut rows = piece.rows.into_iter();
        let mut first = 0;
        for (i, cost) in piece.field_bytes.into_iter().enumerate() {
            let full = self
                .fill
                .push(cost, self.segment_records, self.segment_bytes);
            let end = i as u32 + 1;
            if full || end == piece.index.count {
                let len = (end - first) as usize;
                let rows = rows.by_ref().take(len).collect::<Vec<_>>();
                assert_eq!(rows.len(), len);
                self.pending.push(Chunk::SealedSlice {
                    rows,
                    slice: IndexSlice {
                        index: piece.index.clone(),
                        range: first..end,
                    },
                });
                self.pending_rows += end - first;
                first = end;
            }
            if full {
                jobs.push(self.peel());
            }
        }
    }

    fn push_local(
        &mut self,
        local: &mut LocalBatch,
        jobs: &mut Vec<SealJob>,
        closes: &mut Vec<GroupClose>,
    ) {
        let mut word_start: u8 = 0;
        let mut word_end: u8 = 0;
        assert!(!local.files.is_empty());
        let batch_len = local.rows.len();
        let prepared = local.prepared_text.take();
        if prepared.is_some() {
            assert!(!local.has_parts);
        }
        let mut rows = local.rows.drain(..);
        for file in local.files.drain(..) {
            self.check_file_boundary();
            assert_eq!(
                file.extent.count,
                file.tail_len
                    + file
                        .parts
                        .iter()
                        .map(|piece| piece.rows.len())
                        .sum::<usize>()
            );
            for part in file.parts {
                self.push_piece(part, jobs);
            }
            for (row, projection, cost) in rows.by_ref().take(file.tail_len) {
                if !matches!(self.pending.last(), Some(Chunk::Projected(_))) {
                    self.pending.push(Chunk::Projected(Vec::new()));
                }
                let Some(Chunk::Projected(buffer)) = self.pending.last_mut() else {
                    unreachable!()
                };
                let full = self
                    .fill
                    .push(cost, self.segment_records, self.segment_bytes);
                buffer.push((row, projection));
                if let Some(word) = &prepared {
                    word_end += 1;
                    if usize::from(word_end) == batch_len || full {
                        // Only the first row owns this segment-local slice of the prepared batch.
                        let first = buffer.len() - usize::from(word_end - word_start);
                        buffer[first]
                            .1
                            .attach_text_window(word, word_start, word_end);
                        word_start = word_end;
                    }
                }
                self.pending_rows += 1;
                if full {
                    jobs.push(self.peel());
                }
            }
            self.group_files.push(file.extent);
            if self.fill.empty() {
                closes.push(self.close());
            }
            self.check_file_boundary();
        }
        if prepared.is_some() {
            assert_eq!(usize::from(word_start), batch_len);
        }
        assert!(rows.next().is_none());
        local.flat_bytes = 0;
        local.has_parts = false;
    }
}

/// Sealed slots can arrive in any order before or after their final file extent.
#[derive(Default)]
struct PendingGroup {
    segments: Vec<Option<PublishedSegment>>,
    ready: u32,
    closed: Option<(u32, Vec<FileExtent>)>,
}

/// Tracks only groups that did not take the single-job publication path.
#[derive(Default)]
struct PublishQueue {
    groups: std::collections::HashMap<u64, PendingGroup>,
}

type Publication = (Vec<PublishedSegment>, Vec<FileExtent>);

impl PublishQueue {
    fn take_ready(&mut self, id: u64) -> Option<Publication> {
        let group = &self.groups[&id];
        let (total, _) = group.closed.as_ref()?;
        assert!(group.ready <= *total);
        if group.ready != *total {
            return None;
        }
        let group = self.groups.remove(&id).unwrap();
        let (total, files) = group.closed.unwrap();
        assert_eq!(group.segments.len(), total as usize);
        Some((
            group
                .segments
                .into_iter()
                .map(|segment| segment.expect("complete group has every segment"))
                .collect(),
            files,
        ))
    }

    fn close(&mut self, close: GroupClose) -> Option<Publication> {
        let group = self.groups.entry(close.group_id).or_default();
        assert!(close.total_segments > 0);
        assert!(group.closed.is_none());
        assert!(group.segments.len() <= close.total_segments as usize);
        assert!(group.ready <= close.total_segments);
        group.closed = Some((close.total_segments, close.files));
        self.take_ready(close.group_id)
    }

    fn insert(&mut self, id: u64, slot: u32, segment: PublishedSegment) -> Option<Publication> {
        let group = self.groups.entry(id).or_default();
        assert!(group.closed.as_ref().is_none_or(|(total, _)| slot < *total));
        let slot = slot as usize;
        if slot >= group.segments.len() {
            group.segments.resize_with(slot + 1, || None);
        }
        assert!(group.segments[slot].replace(segment).is_none());
        group.ready += 1;
        self.take_ready(id)
    }
}

fn seal_projected<'a>(
    rows: impl ExactSizeIterator<Item = (Row, Projection)>,
    sealer: &mut Option<SegmentBuilder<'a>>,
    publisher: &'a Publisher,
    workers: usize,
) -> Result<(Vec<Row>, SegmentIndexes), Error> {
    assert!(workers > 0);
    assert!(rows.len() > 0);
    let builder = sealer.get_or_insert_with(|| {
        SegmentBuilder::new(
            &publisher.settings,
            DictionaryBackend::from_field_backend(publisher.options.field_backend),
            publisher.options.fts_backend,
        )
    });
    let mut index = builder.start();
    let mut out = Vec::with_capacity(rows.len());
    for (row, projection) in rows {
        builder.apply(&mut index, projection, &publisher.relation_targets)?;
        out.push(row);
    }
    let index = builder.finish_with_workers(index, false, workers);
    assert_eq!(out.len(), index.count as usize);
    Ok((out, index))
}

fn seal_work<'a>(
    work: SealWork,
    sealer: &mut Option<SegmentBuilder<'a>>,
    publisher: &'a Publisher,
    workers: usize,
) -> Result<PublishedSegment, Error> {
    let segment = match work {
        SealWork::Ready(segment) => segment,
        SealWork::Build(rows) => {
            let (rows, indexes) = seal_projected(rows.into_iter(), sealer, publisher, workers)?;
            assert_eq!(rows.len(), indexes.count as usize);
            Arc::new(Segment {
                disk_id: 0,
                rows: super::mapped_catalog::SegmentRows::Owned(rows),
                indexes,
            })
        }
        SealWork::Repack(parts) => repack_work(parts, sealer, publisher, workers)?,
    };
    if let Some(sink) = &publisher.spill {
        publisher.cancel.check()?;
        return Ok(PublishedSegment::Spilled(sink.spill_segment(&segment)?));
    }
    Ok(PublishedSegment::InMemory(segment))
}

fn repack_work<'a>(
    parts: Vec<Chunk>,
    sealer: &mut Option<SegmentBuilder<'a>>,
    publisher: &'a Publisher,
    workers: usize,
) -> Result<Arc<Segment>, Error> {
    #[cfg(test)]
    publisher
        .repack_calls
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut rows = Vec::new();
    let mut slices = Vec::with_capacity(parts.len());
    for part in parts {
        let (mut segment_rows, slice) = match part {
            Chunk::SealedSlice { rows, slice } => (rows, slice),
            Chunk::Projected(rows) => {
                let (rows, index) = seal_projected(rows.into_iter(), sealer, publisher, workers)?;
                (
                    rows,
                    IndexSlice {
                        range: 0..index.count,
                        index,
                    },
                )
            }
        };
        rows.append(&mut segment_rows);
        slices.push(slice);
    }
    let count = u32::try_from(rows.len()).expect("segment count fits u32");
    let indexes = repack(slices, count, publisher.options, workers)?;
    Ok(Arc::new(Segment {
        disk_id: 0,
        rows: super::mapped_catalog::SegmentRows::Owned(rows),
        indexes,
    }))
}

fn complete_jobs<'a>(
    mut jobs: Vec<SealJob>,
    closes: Vec<GroupClose>,
    sealer: &mut Option<SegmentBuilder<'a>>,
    publisher: &'a Publisher,
    shared: &Shared,
    workers: usize,
) -> Result<(), Error> {
    for close in closes {
        if close.total_segments == 0 {
            assert!(!close.files.is_empty());
            publisher.publish(vec![], close.files)?;
        } else if close.total_segments == 1
            && let Some(i) = jobs.iter().position(|job| job.group_id == close.group_id)
        {
            shared.shutdown.check()?;
            let job = jobs.remove(i);
            assert_eq!(job.slot_in_group, 0);
            publisher.publish(
                vec![seal_work(job.work, sealer, publisher, workers)?],
                close.files,
            )?;
        } else {
            let ready = shared.queue.lock().unwrap().close(close);
            if let Some((segments, files)) = ready {
                publisher.publish(segments, files)?;
            }
        }
    }
    for job in jobs {
        shared.shutdown.check()?;
        let segment = seal_work(job.work, sealer, publisher, workers)?;
        let ready = shared
            .queue
            .lock()
            .unwrap()
            .insert(job.group_id, job.slot_in_group, segment);
        if let Some((segments, files)) = ready {
            publisher.publish(segments, files)?;
        }
    }
    Ok(())
}
