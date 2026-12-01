//! Project validated files in parallel and assign their records to uniform segment jobs.
use super::{
    catalog::{FileExtent, Location, Row, Segment},
    input::Input,
    live::Publisher,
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

pub(super) async fn run<L: FileLoader>(loader: Arc<L>, p: Arc<Publisher>) -> Result<(), Error> {
    let workers = p.options.workers(usize::MAX).max(1);
    run_workers(loader, p, workers, None).await
}

pub(super) async fn run_paths<L: FileLoader>(
    loader: Arc<L>,
    p: Arc<Publisher>,
    paths: Vec<PathBuf>,
) -> Result<(), Error> {
    assert!(!paths.is_empty());
    let workers = p.options.workers(paths.len()).max(1);
    run_workers(loader, p, workers, Some(paths)).await
}
/// Only assignment of projected records and collection of completed segments hold these locks.
struct Shared {
    accumulator: Mutex<Accumulator>,
    queue: Mutex<PublishQueue>,
}
async fn run_workers<L: FileLoader>(
    loader: Arc<L>,
    p: Arc<Publisher>,
    workers: usize,
    paths: Option<Vec<PathBuf>>,
) -> Result<(), Error> {
    let records = p.options.resolve_segment_records()?;
    let bytes = p.options.resolve_segment_bytes()?;
    assert!(records > 0 && bytes > 0);
    let shared = Arc::new(Shared {
        accumulator: Mutex::new(Accumulator::new(records, bytes)),
        queue: Default::default(),
    });
    let (tx, rx) = mpsc::channel(workers * 2);
    let rx = Arc::new(AsyncMutex::new(rx));
    let budget = Arc::new(RwLock::new(()));
    let mut tasks = JoinSet::new();
    for _ in 0..workers {
        tasks.spawn(worker(
            loader.clone(),
            p.clone(),
            rx.clone(),
            budget.clone(),
            shared.clone(),
        ));
    }
    tasks.spawn(async move {
        let discovery = Discovery { tx, workers };
        match paths {
            Some(paths) => discovery.ordered(paths.into_iter()).await,
            None => loader.discover(discovery).await,
        }
    });
    while let Some(outcome) = tasks.join_next().await {
        if let Err(error) = outcome
            .map_err(|e| Error::Storage(e.to_string()))
            .and_then(|r| r)
        {
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
            return Err(error);
        }
    }
    let eof = shared.accumulator.lock().unwrap().finish();
    if let Some((job, close)) = eof {
        let shared = shared.clone();
        tokio::task::spawn_blocking(move || {
            complete_jobs(vec![job], vec![close], &mut None, &p, &shared, workers)
        })
        .await
        .map_err(|e| Error::Storage(e.to_string()))??;
    }
    assert!(shared.queue.lock().unwrap().groups.is_empty());
    Ok(())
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
    fn new(options: BuildOptions) -> Result<Self, Error> {
        Ok(Self {
            tail: vec![],
            parts: vec![],
            tail_bytes: 0,
            field_backend: options.field_backend,
            segment_records: options.resolve_segment_records()?,
            segment_bytes: options.resolve_segment_bytes()?,
        })
    }
    fn rows(&self) -> impl Iterator<Item = &Row> {
        self.parts
            .iter()
            .flat_map(|p| &p.rows)
            .chain(self.tail.iter().map(|r| &r.0))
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
        p: &'a Publisher,
    ) -> Result<(), Error> {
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
            let rows = self.tail.drain(..).map(|(r, v, c)| {
                field_bytes.push(c);
                (r, v)
            });
            let (rows, index) = seal_projected(rows, sealer, p, 1)?;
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
            .any(|r| r[0].0 == r[1].0 && r[0].1 == r[1].1)
        {
            return Err((FailureKind::InvalidRange, "duplicate record range".into()));
        }
        Ok((!sorted).then(|| ranges.into_iter().map(|r| r.2).collect()))
    }

    fn commit(
        &mut self,
        id: usize,
        content_hash: u64,
        range_order: Option<Box<[usize]>>,
        local: &mut LocalBatch,
    ) {
        let tail_len = self.tail.len();
        let count = tail_len + self.parts.iter().map(|p| p.rows.len()).sum::<usize>();
        local.flat_bytes += self.tail_bytes;
        local.has_parts |= !self.parts.is_empty();
        local.rows.append(&mut self.tail);
        local.files.push(LocalFile {
            extent: FileExtent {
                file: id,
                count,
                range_order,
                content_hash: Some(content_hash),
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
    text_scratch: Option<crate::storage::TextWordScratch>,
    publisher: &'a Publisher,
    projector: Projector<'a>,
    sealer: Option<SegmentBuilder<'a>>,
    staging: Staging,
    local: LocalBatch,
}
impl<'a> Worker<'a> {
    fn new(p: &'a Publisher) -> Result<Self, Error> {
        Ok(Self {
            publisher: p,
            text_scratch: None,
            projector: Projector::new(&p.settings),
            sealer: None,
            staging: Staging::new(p.options)?,
            local: LocalBatch::default(),
        })
    }
    fn flush(&mut self, shared: &Shared) -> Result<(), Error> {
        if self.local.files.is_empty() {
            return Ok(());
        }
        // Short runs cost less to apply directly; a batch word can cover at most 64 rows.
        const MIN_TEXT_WORD_ROWS: usize = 8;
        if self.publisher.settings.auto_fts
            && !self.local.has_parts
            && (MIN_TEXT_WORD_ROWS..=u64::BITS as usize).contains(&self.local.rows.len())
        {
            self.local.prepared_text = Some(Projection::prepare_text_word(
                self.text_scratch
                    .get_or_insert_with(crate::storage::TextWordScratch::new),
                &mut self.local.rows,
            ));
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
async fn parse<L: FileLoader>(
    loader: &L,
    src: FileInput<'_>,
    file: (usize, u64),
    scratch: &mut L::Scratch,
    worker: &mut Worker<'_>,
) -> Result<(), Error> {
    let (id, content_hash) = file;
    let p = worker.publisher;
    let staged = &mut worker.staging;
    let path = src.path;
    let version = src.version;
    let bytes = src.bytes;
    debug_assert!(staged.tail.is_empty());
    debug_assert!(staged.parts.is_empty());
    let mut callback_error = None;
    let parsed = loader
        .records(src, scratch, |range, name, value| {
            #[cfg(test)]
            let capacity = staged.tail.capacity();
            let result = (|| {
                if range.start > range.end || range.end > version.len {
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
                        p,
                    )
                }
            })();
            #[cfg(test)]
            if staged.tail.capacity() > capacity {
                p.tail_growth_files.lock().unwrap().push(id);
            }
            if let Err(e) = &result {
                callback_error = Some(e.clone())
            }
            result
        })
        .await;
    let validated = match callback_error.map_or(parsed, Err) {
        Ok(()) => staged.validate(),
        Err(e @ (Error::Storage(_) | Error::Cancelled)) => return Err(e),
        Err(e) => {
            let kind = match e {
                Error::FileSchema(_) => FailureKind::Schema,
                Error::InvalidRecordRange => FailureKind::InvalidRange,
                _ => FailureKind::Parse,
            };
            Err((kind, e.to_string()))
        }
    };
    match validated {
        Ok(order) => {
            staged.commit(id, content_hash, order, &mut worker.local);
            Ok(())
        }
        Err((kind, message)) => {
            staged.clear();
            p.failed(
                id,
                FailedFile::new(path.into(), Some(version), kind, message, Some(bytes)),
            );
            Ok(())
        }
    }
}
async fn worker<L: FileLoader>(
    loader: Arc<L>,
    p: Arc<Publisher>,
    rx: Arc<AsyncMutex<mpsc::Receiver<Vec<PathBuf>>>>,
    budget: Arc<RwLock<()>>,
    shared: Arc<Shared>,
) -> Result<(), Error> {
    let mut input = Input::default();
    let mut scratch = L::Scratch::default();
    let mut worker = Worker::new(&p)?;
    loop {
        let mut paths: input::SourcesBatch = {
            let mut rx = rx.lock().await;
            let Some(paths) = rx.recv().await else { break };
            p.register(paths)?.into()
        };
        while !paths.is_empty() || input.pending() {
            let large = !p.mapped && input.oversized();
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
            let publisher = p.clone();
            (input, paths) = tokio::task::spawn_blocking(move || {
                input.read(&mut paths, &publisher, large)?;
                Ok::<_, Error>((input, paths))
            })
            .await
            .map_err(|e| Error::Storage(e.to_string()))??;
            for f in &input.files {
                parse(
                    &*loader,
                    input.record(f),
                    (f.id, f.content_hash),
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
    Ok(())
}

/// An ordered run of projected or already sealed records.
enum Chunk {
    Projected(Vec<(Row, Projection)>),
    SealedSlice { rows: Vec<Row>, slice: IndexSlice },
}

/// A run of rows that needs dictionary rebasing.
enum MixedSlice {
    Projected(Vec<(Row, Projection)>),
    Sealed { rows: Vec<Row>, slice: IndexSlice },
}

/// Material to seal outside the accumulator lock.
enum SealWork {
    Build(Vec<(Row, Projection)>),
    Ready(Arc<Segment>),
    Repack(Vec<MixedSlice>),
}

/// One destination segment within a file-atomic publication.
struct SealJob {
    group_id: u64,
    slot_in_group: usize,
    work: SealWork,
}

/// All file extents assigned to a completed group.
struct GroupClose {
    group_id: u64,
    total_segments: usize,
    files: Vec<FileExtent>,
}

/// Assigns records to global segment boundaries while preserving complete file extents.
struct Accumulator {
    segment_records: u32,
    segment_bytes: usize,
    group_id: u64,
    group_segments: usize,
    group_files: Vec<FileExtent>,
    fill: Fill,
    pending: Vec<Chunk>,
    pending_rows: usize,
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
        let slot = self.group_segments;
        self.group_segments += 1;
        SealJob {
            group_id: self.group_id,
            slot_in_group: slot,
            work,
        }
    }
    fn close(&mut self) -> GroupClose {
        assert!(self.fill.empty() && self.pending_rows == 0 && self.pending.is_empty());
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
        assert_eq!(self.pending_rows, self.fill.records() as usize);
        assert!(self.fill.bytes() < self.segment_bytes);
        if self.fill.empty() {
            assert!(
                self.pending.is_empty() && self.group_segments == 0 && self.group_files.is_empty()
            );
        }
    }
    fn peel(&mut self) -> SealJob {
        let expected = mem::take(&mut self.pending_rows);
        assert!(expected > 0 && !self.pending.is_empty());
        if self.pending.len() == 1 && matches!(self.pending[0], Chunk::Projected(_)) {
            let Some(Chunk::Projected(rows)) = self.pending.pop() else {
                unreachable!()
            };
            assert_eq!(rows.len(), expected);
            return self.job(SealWork::Build(rows));
        }
        let mut count = 0;
        let slices = self
            .pending
            .drain(..)
            .map(|c| match c {
                Chunk::Projected(rows) => {
                    count += rows.len();
                    MixedSlice::Projected(rows)
                }
                Chunk::SealedSlice { rows, slice } => {
                    count += rows.len();
                    MixedSlice::Sealed { rows, slice }
                }
            })
            .collect();
        assert_eq!(count, expected);
        self.job(SealWork::Repack(slices))
    }
    fn push_piece(&mut self, piece: Piece, jobs: &mut Vec<SealJob>) {
        assert_eq!(piece.rows.len(), piece.field_bytes.len());
        assert_eq!(piece.rows.len(), piece.index.count as usize);
        assert!(piece.index.count > 0 && piece.index.count <= self.segment_records);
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
                rows: piece.rows,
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
                self.pending_rows += len;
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
        let batch_len = local.rows.len();
        let prepared = local.prepared_text.take();
        let mut rows = local.rows.drain(..);
        for file in local.files.drain(..) {
            self.check_file_boundary();
            assert_eq!(
                file.extent.count,
                file.tail_len + file.parts.iter().map(|p| p.rows.len()).sum::<usize>()
            );
            for part in file.parts {
                self.push_piece(part, jobs);
            }
            for (row, mut proj, cost) in rows.by_ref().take(file.tail_len) {
                if !matches!(self.pending.last(), Some(Chunk::Projected(_))) {
                    self.pending.push(Chunk::Projected(Vec::new()));
                }
                let Some(Chunk::Projected(buffer)) = self.pending.last_mut() else {
                    unreachable!()
                };
                let full = self
                    .fill
                    .push(cost, self.segment_records, self.segment_bytes);
                if let Some(word) = &prepared {
                    word_end += 1;
                    // A mixed job seals its projected run independently of preceding sealed
                    // slices. Its builder's word ends at a multiple of 64 within this run.
                    let word_full = (buffer.len() + 1).is_multiple_of(u64::BITS as usize);
                    if usize::from(word_end) == batch_len || word_full || full {
                        proj.attach_text_window(word, word_start, word_end);
                        word_start = word_end;
                    }
                }
                buffer.push((row, proj));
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
        assert!(rows.next().is_none());
        local.flat_bytes = 0;
        local.has_parts = false;
    }
}
/// Sealed slots can arrive in any order before or after their final file extent.
#[derive(Default)]
struct PendingGroup {
    segments: Vec<Option<Arc<Segment>>>,
    ready: usize,
    closed: Option<(usize, Vec<FileExtent>)>,
}

/// Tracks only groups that did not take the single-job publication path.
#[derive(Default)]
struct PublishQueue {
    groups: std::collections::HashMap<u64, PendingGroup>,
}
type Publication = (Vec<Arc<Segment>>, Vec<FileExtent>);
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
        assert_eq!(group.segments.len(), total);
        Some((
            group
                .segments
                .into_iter()
                .map(|s| s.expect("complete group has every segment"))
                .collect(),
            files,
        ))
    }
    fn close(&mut self, close: GroupClose) -> Option<Publication> {
        let group = self.groups.entry(close.group_id).or_default();
        assert!(group.closed.is_none() && group.segments.len() <= close.total_segments);
        group.closed = Some((close.total_segments, close.files));
        self.take_ready(close.group_id)
    }
    fn insert(&mut self, id: u64, slot: usize, segment: Arc<Segment>) -> Option<Publication> {
        let group = self.groups.entry(id).or_default();
        assert!(group.closed.as_ref().is_none_or(|(total, _)| slot < *total));
        if slot >= group.segments.len() {
            group.segments.resize(slot + 1, None);
        }
        assert!(group.segments[slot].replace(segment).is_none());
        group.ready += 1;
        self.take_ready(id)
    }
}
fn seal_projected<'a>(
    rows: impl ExactSizeIterator<Item = (Row, Projection)>,
    sealer: &mut Option<SegmentBuilder<'a>>,
    p: &'a Publisher,
    workers: usize,
) -> Result<(Vec<Row>, SegmentIndexes), Error> {
    assert!(rows.len() > 0);
    let b = sealer.get_or_insert_with(|| {
        SegmentBuilder::new(
            &p.settings,
            DictionaryBackend::from_field_backend(p.options.field_backend),
            p.options.fts_backend,
        )
    });
    let mut index = b.start();
    let mut out = Vec::with_capacity(rows.len());
    for (row, projection) in rows {
        b.apply(&mut index, projection)?;
        out.push(row);
    }
    let index = b.finish_with_workers(index, false, workers);
    assert_eq!(out.len(), index.count as usize);
    Ok((out, index))
}
fn seal_work<'a>(
    work: SealWork,
    sealer: &mut Option<SegmentBuilder<'a>>,
    p: &'a Publisher,
    workers: usize,
) -> Result<Arc<Segment>, Error> {
    let (rows, indexes) = match work {
        SealWork::Ready(seg) => return Ok(seg),
        SealWork::Build(rows) => seal_projected(rows.into_iter(), sealer, p, workers)?,
        SealWork::Repack(parts) => {
            #[cfg(test)]
            p.repack_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut rows = Vec::new();
            let mut slices = Vec::with_capacity(parts.len());
            for part in parts {
                let (mut segment_rows, slice) = match part {
                    MixedSlice::Sealed { rows, slice } => (rows, slice),
                    MixedSlice::Projected(rows) => {
                        let (rows, index) = seal_projected(rows.into_iter(), sealer, p, workers)?;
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
            (rows, repack(slices, count, p.options, workers)?)
        }
    };
    assert_eq!(rows.len(), indexes.count as usize);
    Ok(Arc::new(Segment {
        disk_id: 0,
        rows,
        indexes,
    }))
}
fn complete_jobs<'a>(
    mut jobs: Vec<SealJob>,
    closes: Vec<GroupClose>,
    sealer: &mut Option<SegmentBuilder<'a>>,
    p: &'a Publisher,
    shared: &Shared,
    workers: usize,
) -> Result<(), Error> {
    for close in closes {
        if close.total_segments == 0 {
            assert!(!close.files.is_empty());
            p.publish(vec![], close.files)?;
        } else if close.total_segments == 1
            && let Some(i) = jobs.iter().position(|j| j.group_id == close.group_id)
        {
            let j = jobs.remove(i);
            assert_eq!(j.slot_in_group, 0);
            p.publish(vec![seal_work(j.work, sealer, p, workers)?], close.files)?;
        } else {
            let ready = shared.queue.lock().unwrap().close(close);
            if let Some((segs, files)) = ready {
                p.publish(segs, files)?;
            }
        }
    }
    for job in jobs {
        let seg = seal_work(job.work, sealer, p, workers)?;
        let ready = shared
            .queue
            .lock()
            .unwrap()
            .insert(job.group_id, job.slot_in_group, seg);
        if let Some((segs, files)) = ready {
            p.publish(segs, files)?;
        }
    }
    Ok(())
}
