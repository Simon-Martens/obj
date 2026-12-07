//! Index borrowed file records directly into worker-local segments.
use super::{
    catalog::{FileExtent, Location, Segment},
    input::Input,
    live::{PublishedSegment, Publisher},
    pack::Piece,
    row_section::{RowSectionBuilder, RowSectionCheckpoint},
    *,
};
use crate::storage::{
    SegmentCheckpoint,
    paths::SeenPathTrie,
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
    spill_worker_limit(
        cpus,
        available_memory_bytes(),
        usize::from(settings.auto_fts) + settings.fts_indexes.len(),
        limits,
    )
}

/// Derive a dynamic streaming worker cap from CPU count, available memory, FTS mode,
/// and configured segment limits so worker scratch buffers stay bounded without a fixed cap.
pub(super) fn spill_worker_limit(
    cpus: usize,
    available_mem: Option<usize>,
    fts_count: usize,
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
    let fts_bytes =
        fts_count.saturating_mul((4 * MIB).saturating_add((4 * MIB).saturating_mul(record_scale)));
    let per_worker = base_bytes.saturating_add(fts_bytes).max(1);
    // Direct FTS ingestion benefits from more parallelism when memory is available.
    let budget_per_cpu = if fts_count > 0 { 3 * MIB } else { MIB };
    let cpu_budget = (96 * MIB)
        .saturating_add(cpus.saturating_mul(budget_per_cpu))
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

/// A worker's final partial segment and its ordered file extents.
struct TailPiece {
    piece: Piece,
    files: Vec<FileExtent>,
}

/// Workers share only cancellation and EOF coordination.
struct Shared {
    tails: Mutex<Vec<TailPiece>>,
    empty_files: Mutex<Vec<FileExtent>>,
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
    publisher.workers_used.store(
        u32::try_from(workers).unwrap_or(u32::MAX),
        std::sync::atomic::Ordering::Relaxed,
    );
    let mut tasks = JoinSet::new();
    let mut spill_workers = publisher.spill.as_ref().map(|_| SpillWorkers::default());
    let shutdown = spill_workers
        .as_ref()
        .map_or_else(crate::CancelToken::none, |w| w.shutdown.token());
    let shared = Arc::new(Shared {
        tails: Default::default(),
        empty_files: Default::default(),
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
    let discover_pub = publisher.clone();
    tasks.spawn(async move {
        let discover_start = std::time::Instant::now();
        let result = match paths {
            Some(paths) => discovery.ordered(paths.into_iter()).await,
            None => loader.discover(discovery).await,
        };
        let elapsed = u64::try_from(discover_start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        discover_pub
            .discover_ns
            .store(elapsed, std::sync::atomic::Ordering::Relaxed);
        result
    });
    drop(rx);
    join_workers(&mut tasks, &publisher.cancel).await?;
    if publisher.spill.is_some() {
        assert!(shared.tails.lock().unwrap().is_empty());
        assert!(shared.empty_files.lock().unwrap().is_empty());
        return Ok(());
    }
    tokio::task::spawn_blocking(move || publish_eof_tails(&shared, &publisher, workers))
        .await
        .map_err(|error| Error::Storage(error.to_string()))?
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

fn classify_parse_error(error: Error) -> (FailureKind, String) {
    let kind = match error {
        Error::FileSchema(_) => FailureKind::Schema,
        Error::InvalidRecordRange => FailureKind::InvalidRange,
        _ => FailureKind::Parse,
    };
    (kind, error.to_string())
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
    let mut worker = WorkerSegment::new(&publisher, limits);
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
                parse_file(
                    &*loader,
                    input.record(file),
                    (file.id, file.content_hash),
                    &mut scratch,
                    &mut worker,
                    &shared,
                )
                .await?;
            }
            input.clear(large);
        }
    }
    finish_worker(&shared, &mut worker, &publisher)
}

/// A sealed prefix shared by completed files and the current unvalidated file.
struct MixedSegment {
    piece: Piece,
    committed_end_slot: u32,
    committed_files: Vec<FileExtent>,
}

/// Full segments held until all rows of their files can be published together.
enum PendingSegments {
    Memory(Vec<Piece>),
    Streaming(Vec<PublishedSegment>),
}

impl PendingSegments {
    fn new(publisher: &Publisher) -> Self {
        if publisher.spill.is_some() {
            Self::Streaming(Vec::new())
        } else {
            Self::Memory(Vec::new())
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Memory(v) => v.is_empty(),
            Self::Streaming(v) => v.is_empty(),
        }
    }

    fn push(&mut self, piece: Piece, publisher: &Publisher, shared: &Shared) -> Result<(), Error> {
        match self {
            Self::Memory(v) => v.push(piece),
            Self::Streaming(v) => v.push(publish_segment(
                Arc::new(segment(piece)),
                publisher,
                shared,
            )?),
        }
        Ok(())
    }

    fn append(&mut self, other: Self) {
        match (self, other) {
            (Self::Memory(a), Self::Memory(mut b)) => a.append(&mut b),
            (Self::Streaming(a), Self::Streaming(mut b)) => a.append(&mut b),
            _ => unreachable!("worker publication mode is fixed"),
        }
    }

    fn take_published(&mut self) -> Vec<PublishedSegment> {
        match self {
            Self::Memory(pieces) => pieces
                .drain(..)
                .map(|p| PublishedSegment::InMemory(Arc::new(segment(p))))
                .collect(),
            Self::Streaming(v) => mem::take(v),
        }
    }
}

/// Open segment and reusable index builders owned by one parsing worker.
struct WorkerSegment<'a> {
    publisher: &'a Publisher,
    seen: SeenPathTrie,
    seen_revision: usize,
    builder: Option<SegmentBuilder<'a>>,
    batch: Option<SegmentIndexes>,
    rows: RowSectionBuilder,
    tag_ids: Vec<u32>,
    row_field_bytes: Vec<usize>,
    pending_segments: PendingSegments,
    committed_files: Vec<FileExtent>,
    segment_records: u32,
    segment_bytes: usize,
}

impl<'a> WorkerSegment<'a> {
    fn new(publisher: &'a Publisher, (segment_records, segment_bytes): (u32, usize)) -> Self {
        Self {
            publisher,
            seen: Default::default(),
            seen_revision: 0,
            builder: None,
            batch: None,
            rows: RowSectionBuilder::default(),
            tag_ids: Vec::new(),
            row_field_bytes: Vec::new(),
            pending_segments: PendingSegments::new(publisher),
            committed_files: Vec::new(),
            segment_records,
            segment_bytes,
        }
    }

    fn add(
        &mut self,
        id: &str,
        loc: Location,
        tags: &[&str],
        record: &dyn Record,
    ) -> Result<(), Error> {
        let builder = self
            .builder
            .get_or_insert_with(|| SegmentBuilder::new(&self.publisher.settings));
        let index = self.batch.get_or_insert_with(|| builder.start());
        let before = builder.staging_bytes();
        builder.add_file_record(index, record, &mut self.seen, tags, &mut self.tag_ids)?;
        self.rows.push(id, loc, &self.tag_ids)?;
        let bytes = builder.staging_bytes() - before;
        self.row_field_bytes.push(bytes);
        Ok(())
    }

    fn is_full(&self) -> bool {
        self.rows.len() == self.segment_records as usize
            || self
                .builder
                .as_ref()
                .is_some_and(|b| b.staging_bytes() >= self.segment_bytes)
    }

    fn sync_seen(&mut self) {
        if self.seen_revision != self.seen.revision() {
            self.publisher.seen.lock().unwrap().merge(&self.seen);
            self.seen_revision = self.seen.revision();
        }
    }

    fn checkpoint(&self) -> Option<SegmentCheckpoint> {
        self.builder
            .as_ref()
            .zip(self.batch.as_ref())
            .map(|(b, idx)| b.checkpoint(idx))
    }

    fn rollback(&mut self, cp: Option<SegmentCheckpoint>, rows_cp: Option<RowSectionCheckpoint>) {
        if let Some(rows_cp) = rows_cp {
            self.rows.rollback(rows_cp);
            self.row_field_bytes.truncate(rows_cp.count());
        } else {
            self.rows.clear();
            self.row_field_bytes.clear();
        }
        if let (Some(b), Some(idx)) = (&mut self.builder, &mut self.batch) {
            if let Some(cp) = cp {
                b.rollback(idx, cp);
            } else {
                *idx = b.start();
            }
        }
    }

    fn publish_pending(&mut self) -> Result<(), Error> {
        self.publisher.publish(
            self.pending_segments.take_published(),
            mem::take(&mut self.committed_files),
        )
    }

    fn seal_open(&mut self) -> Result<Piece, Error> {
        assert!(!self.rows.is_empty());
        let builder = self.builder.as_mut().expect("open builder");
        let index = self
            .batch
            .replace(builder.empty_indexes())
            .expect("open batch");
        let index = builder.finish_with_workers(index, false, 1);
        assert_eq!(self.rows.len(), index.count as usize);
        assert_eq!(self.rows.len(), self.row_field_bytes.len());
        let rows = self.rows.seal(index.tags.is_some())?;
        Ok(Piece {
            rows,
            index,
            field_bytes: mem::take(&mut self.row_field_bytes),
        })
    }
}

fn segment(piece: Piece) -> Segment {
    Segment {
        disk_identity: None,
        disk_id: 0,
        rows: piece.rows,
        indexes: piece.index,
    }
}

fn publish_segment(
    segment: Arc<Segment>,
    publisher: &Publisher,
    shared: &Shared,
) -> Result<PublishedSegment, Error> {
    shared.shutdown.check()?;
    publisher.cancel.check()?;
    if let Some(sink) = &publisher.spill {
        Ok(PublishedSegment::Spilled(sink.spill_segment(&segment)?))
    } else {
        Ok(PublishedSegment::InMemory(segment))
    }
}

/// A file's provisional segments, rollback boundary and emitted byte ranges.
struct FileBuild {
    file_start_row: usize,
    mixed: Option<MixedSegment>,
    segments: PendingSegments,
    first_range: Option<(u64, u64)>,
    ranges: Vec<(u64, u64)>,
    count: usize,
}

impl FileBuild {
    fn new(file_start_row: usize, publisher: &Publisher) -> Self {
        Self {
            file_start_row,
            mixed: None,
            segments: PendingSegments::new(publisher),
            first_range: None,
            ranges: Vec::new(),
            count: 0,
        }
    }

    fn emit(
        &mut self,
        ws: &mut WorkerSegment<'_>,
        shared: &Shared,
        (id, loc): (&str, Location),
        tags: &[&str],
        value: &dyn Record,
        len: u64,
    ) -> Result<(), Error> {
        shared.shutdown.check()?;
        ws.publisher.cancel.check()?;
        let range = (loc.start, loc.end);
        if range.0 > range.1 || range.1 > len {
            return Err(Error::InvalidRecordRange);
        }
        ws.add(id, loc, tags, value)?;
        if self.count == 0 {
            self.first_range = Some(range);
        } else {
            self.ranges.extend(self.first_range.take());
            self.ranges.push(range);
        }
        self.count += 1;
        if ws.is_full() {
            let piece = ws.seal_open()?;
            if !ws.committed_files.is_empty() {
                assert!(self.mixed.is_none());
                self.mixed = Some(MixedSegment {
                    piece,
                    committed_end_slot: self.file_start_row as u32,
                    committed_files: mem::take(&mut ws.committed_files),
                });
            } else {
                self.segments.push(piece, ws.publisher, shared)?;
            }
        }
        Ok(())
    }

    fn discard(&mut self, publisher: &Publisher) {
        if let (Some(sink), PendingSegments::Streaming(segments)) =
            (&publisher.spill, &mut self.segments)
        {
            for seg in segments.drain(..) {
                if let PublishedSegment::Spilled(s) = seg {
                    sink.discard_spilled(s.disk_id);
                }
            }
        }
    }
}

async fn parse_file<L: FileLoader>(
    loader: &L,
    source: FileInput<'_>,
    (id, content_hash): (usize, u64),
    scratch: &mut L::Scratch,
    ws: &mut WorkerSegment<'_>,
    shared: &Shared,
) -> Result<(), Error> {
    let mut file = FileBuild::new(ws.rows.len(), ws.publisher);
    let seen = ws.seen.checkpoint();
    let checkpoint = ws.checkpoint();
    let rows_cp = ws.rows.checkpoint();
    let mut callback_error = None;
    let parsed = loader
        .records(source, scratch, |range, name, tags, value| {
            if let Some(error) = &callback_error {
                return Err(Error::clone(error));
            }
            let loc = Location {
                file: id,
                start: range.start,
                end: range.end,
            };
            let result = file.emit(ws, shared, (name, loc), tags, value, source.version.len);
            if let Err(error) = &result {
                callback_error = Some(error.clone());
            }
            result
        })
        .await;
    let result = callback_error
        .map_or(parsed, Err)
        .and_then(|()| super::delta::validate_record_ranges(&file.ranges));
    match result {
        Ok(range_order) => {
            let extent = FileExtent {
                file: id,
                count: file.count,
                content_hash,
                range_order,
                failure: None,
            };
            commit_file(ws, shared, file, extent)
        }
        Err(error @ (Error::Storage(_) | Error::Cancelled)) => {
            file.discard(ws.publisher);
            Err(error)
        }
        Err(error) => {
            ws.seen.rollback(seen);
            rollback_and_fail(ws, shared, file, checkpoint, rows_cp)?;
            emit_raw_fallback(
                ws,
                shared,
                (id, content_hash),
                source,
                loader.metadata_root(),
                classify_parse_error(error),
            )
        }
    }
}

fn commit_file(
    ws: &mut WorkerSegment<'_>,
    shared: &Shared,
    file: FileBuild,
    extent: FileExtent,
) -> Result<(), Error> {
    if file.mixed.is_none() && file.segments.is_empty() {
        ws.committed_files.push(extent);
        return flush_full_if_ready(ws, shared);
    }
    ws.sync_seen();
    if let Some(mixed) = file.mixed {
        ws.pending_segments
            .push(mixed.piece, ws.publisher, shared)?;
        ws.committed_files.extend(mixed.committed_files);
    }
    ws.pending_segments.append(file.segments);
    ws.committed_files.push(extent);
    if ws.rows.is_empty() {
        ws.publish_pending()?;
    }
    Ok(())
}

fn flush_full_if_ready(ws: &mut WorkerSegment<'_>, shared: &Shared) -> Result<(), Error> {
    if ws.is_full() {
        ws.sync_seen();
        let piece = ws.seal_open()?;
        ws.pending_segments.push(piece, ws.publisher, shared)?;
        ws.publish_pending()?;
    }
    Ok(())
}

#[cold]
fn rollback_and_fail(
    ws: &mut WorkerSegment<'_>,
    shared: &Shared,
    mut file: FileBuild,
    checkpoint: Option<SegmentCheckpoint>,
    rows_cp: RowSectionCheckpoint,
) -> Result<(), Error> {
    let crossed = !file.segments.is_empty();
    file.discard(ws.publisher);
    let Some(mixed) = file.mixed else {
        // A checkpoint for the old segment cannot be applied to a different open segment.
        ws.rollback(
            if crossed { None } else { checkpoint },
            (!crossed).then_some(rows_cp),
        );
        return Ok(());
    };
    ws.rollback(None, None);
    ws.sync_seen();
    ws.committed_files = mixed.committed_files;
    if mixed.committed_end_slot == 0 {
        return ws.publish_pending();
    }
    let mut piece = mixed.piece;
    let mut rows = RowSectionBuilder::default();
    rows.append_from_mapped(&piece.rows, 0..mixed.committed_end_slot, |id| id)?;
    piece
        .field_bytes
        .truncate(mixed.committed_end_slot as usize);
    let slice = IndexSlice {
        range: 0..mixed.committed_end_slot,
        index: piece.index,
    };
    let (indexes, remaps) = repack(vec![slice], mixed.committed_end_slot, 1)?;
    rows.remap_tags(
        &[mixed.committed_end_slot as usize],
        &remaps,
        indexes.tags.as_deref(),
    );
    piece.rows = rows.seal(indexes.tags.is_some())?;
    piece.index = indexes;
    ws.pending_segments.push(piece, ws.publisher, shared)?;
    ws.publish_pending()
}

#[cold]
fn emit_raw_fallback(
    ws: &mut WorkerSegment<'_>,
    shared: &Shared,
    (id, content_hash): (usize, u64),
    source: FileInput<'_>,
    root: Option<&Path>,
    (kind, message): (FailureKind, String),
) -> Result<(), Error> {
    let FileInput {
        path,
        version,
        bytes,
    } = source;
    if !ws.publisher.options.index_failed_as_raw_text {
        ws.publisher.failed(
            id,
            FailedFile::new(path.into(), Some(version), kind, message, Some(bytes)),
        );
        return Ok(());
    }
    let name = root
        .and_then(|root| path.strip_prefix(root).ok())
        .unwrap_or_else(|| path.file_name().map(Path::new).unwrap_or(path));
    let loc = Location {
        file: id,
        start: 0,
        end: version.len,
    };
    ws.add(
        name.to_string_lossy().as_ref(),
        loc,
        &[],
        &crate::helpers::RawTextRecord::fallback(bytes),
    )?;
    ws.committed_files.push(FileExtent {
        file: id,
        count: 1,
        content_hash,
        range_order: None,
        failure: Some(Box::new(FailedFile::new(
            path.into(),
            Some(version),
            kind,
            message,
            None,
        ))),
    });
    flush_full_if_ready(ws, shared)
}

fn finish_worker(
    shared: &Shared,
    ws: &mut WorkerSegment<'_>,
    publisher: &Publisher,
) -> Result<(), Error> {
    shared.shutdown.check()?;
    publisher.cancel.check()?;
    ws.sync_seen();
    if !ws.rows.is_empty() {
        let piece = ws.seal_open()?;
        match &mut ws.pending_segments {
            PendingSegments::Streaming(v) if !v.is_empty() => {
                ws.pending_segments.push(piece, publisher, shared)?;
                ws.publish_pending()?;
            }
            pending => {
                // Append the entire worker group under one lock to keep file extents contiguous.
                let mut tails = shared.tails.lock().unwrap();
                if let PendingSegments::Memory(pieces) = pending {
                    tails.extend(pieces.drain(..).map(|piece| TailPiece {
                        piece,
                        files: Vec::new(),
                    }));
                }
                tails.push(TailPiece {
                    piece,
                    files: mem::take(&mut ws.committed_files),
                });
            }
        }
    } else {
        debug_assert!(ws.pending_segments.is_empty());
        shared
            .empty_files
            .lock()
            .unwrap()
            .append(&mut ws.committed_files);
    }
    if publisher.spill.is_some()
        && shared
            .workers_remaining
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel)
            == 1
    {
        publish_eof_tails(shared, publisher, 1)?;
    }
    Ok(())
}

fn publish_eof_tails(shared: &Shared, publisher: &Publisher, workers: usize) -> Result<(), Error> {
    shared.shutdown.check()?;
    publisher.cancel.check()?;
    let mut tails = mem::take(&mut *shared.tails.lock().unwrap());
    let mut files = mem::take(&mut *shared.empty_files.lock().unwrap());
    let segments = if tails.len() == 1 {
        let tail = tails.pop().expect("single tail");
        files.extend(tail.files);
        vec![Arc::new(segment(tail.piece))]
    } else if tails.is_empty() {
        Vec::new()
    } else {
        let mut pieces = Vec::with_capacity(tails.len());
        for tail in tails {
            files.extend(tail.files);
            pieces.push(tail.piece);
        }
        super::pack::segments(pieces, publisher.options, workers)?
    };
    if files.is_empty() {
        return Ok(());
    }
    let published = segments
        .into_iter()
        .map(|seg| publish_segment(seg, publisher, shared))
        .collect::<Result<_, _>>()?;
    publisher.publish(published, files)
}
