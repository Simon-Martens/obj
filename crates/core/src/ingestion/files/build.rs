//! Stream bounded file batches to workers. Only complete file transactions enter the publisher.
use super::{
    catalog::{FileExtent, Location, Row},
    input::Input,
    live::Publisher,
    pack::{Fill, Output, Piece},
    *,
};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio::task::JoinSet;

pub(super) async fn run<L: FileLoader>(loader: Arc<L>, p: Arc<Publisher>) -> Result<(), Error> {
    let workers = p.options.workers(usize::MAX).max(1);
    run_workers(loader, p, workers, None).await
}

/// Ingest a finite list using the same packing and publication rules as discovery.
pub(super) async fn run_paths<L: FileLoader>(
    loader: Arc<L>,
    p: Arc<Publisher>,
    paths: Vec<PathBuf>,
) -> Result<(), Error> {
    assert!(!paths.is_empty());
    let segment_records = p.options.resolve_segment_records()? as usize;
    let workers = p
        .options
        .workers(paths.len().div_ceil(segment_records))
        .max(1);
    run_workers(loader, p, workers, Some(paths)).await
}

async fn run_workers<L: FileLoader>(
    loader: Arc<L>,
    p: Arc<Publisher>,
    workers: usize,
    paths: Option<Vec<PathBuf>>,
) -> Result<(), Error> {
    let (tx, rx) = mpsc::channel(workers * 2);
    let rx = Arc::new(Mutex::new(rx));
    let budget = Arc::new(RwLock::new(()));
    let mut tasks = JoinSet::new();
    for _ in 0..workers {
        tasks.spawn(worker(
            loader.clone(),
            p.clone(),
            rx.clone(),
            budget.clone(),
        ));
    }
    tasks.spawn(async move {
        let discovery = Discovery { tx, workers };
        if let Some(paths) = paths {
            discovery.ordered(paths.into_iter()).await?;
        } else {
            loader.discover(discovery).await?;
        }
        Ok(Output::default())
    });
    let mut tails = Output::default();
    while let Some(result) = tasks.join_next().await {
        match result
            .map_err(|error| Error::Storage(error.to_string()))
            .and_then(|inner| inner)
        {
            Ok(mut tail) => {
                tails.files.append(&mut tail.files);
                tails.pieces.append(&mut tail.pieces);
            }
            Err(error) => {
                tasks.abort_all();
                while tasks.join_next().await.is_some() {}
                return Err(error);
            }
        }
    }
    tails.publish(&p, workers)
}

/// A segment builder plus unpublished file placements in physical row order.
struct Batch<'a> {
    builder: SegmentBuilder<'a>,
    index: SegmentIndexes,
    rows: Vec<Row>,
    segments: Vec<Piece>,
    costs: Vec<usize>,
    staging_bytes: usize,
    fill: Fill,
    files: Vec<FileExtent>,
    segment_records: u32,
    segment_bytes: usize,
}
impl<'a> Batch<'a> {
    fn new(settings: &'a Settings, options: BuildOptions) -> Self {
        let segment_records = options
            .resolve_segment_records()
            .expect("BuildOptions validated before starting workers");
        let segment_bytes = options
            .resolve_segment_bytes()
            .expect("BuildOptions validated before starting workers");
        assert!(segment_records > 0);
        assert!(options.segment_records.is_some() || segment_records == RECORDS_PER_SEGMENT);
        assert!(segment_bytes > 0);
        let backend = DictionaryBackend::from_field_backend(options.field_backend);
        let mut builder = SegmentBuilder::new(settings, backend, options.fts_backend);
        let index = builder.start();
        Self {
            builder,
            index,
            rows: vec![],
            segments: vec![],
            costs: vec![],
            staging_bytes: 0,
            fill: Fill::default(),
            files: vec![],
            segment_records,
            segment_bytes,
        }
    }
    fn clear(&mut self) {
        self.rows.clear();
        self.segments.clear();
        self.files.clear();
        self.costs.clear();
        self.staging_bytes = 0;
        self.fill = Fill::default();
        self.index = self.builder.start();
        assert!(self.rows.is_empty());
        assert_eq!(self.index.count, 0);
    }
    fn seal(&mut self) {
        if self.rows.is_empty() {
            return;
        }
        assert_eq!(self.rows.len(), self.index.count as usize);
        // Finishing consumes the current postings before the builder starts another batch.
        let index = std::mem::replace(&mut self.index, self.builder.empty_indexes());
        self.staging_bytes = 0;
        self.segments.push(Piece {
            field_bytes: std::mem::take(&mut self.costs),
            rows: std::mem::take(&mut self.rows),
            index: self.builder.finish(index, false),
        });
        assert!(self.rows.is_empty());
    }
    fn take(&mut self) -> Output {
        self.seal();
        self.fill = Fill::default();
        Output {
            pieces: std::mem::take(&mut self.segments),
            files: std::mem::take(&mut self.files),
        }
    }
    fn add(&mut self, row: Row, value: crate::storage::Projection) -> Result<(), Error> {
        self.builder.apply(&mut self.index, value)?;
        let bytes = self.builder.staging_bytes();
        let cost = bytes - self.staging_bytes;
        self.staging_bytes = bytes;
        self.costs.push(cost);
        self.fill
            .push(cost, self.segment_records, self.segment_bytes);
        self.rows.push(row);
        assert_eq!(self.rows.len(), self.index.count as usize);
        assert!(self.index.count <= self.segment_records);
        if self.index.count == self.segment_records || bytes >= self.segment_bytes {
            self.seal();
        }
        Ok(())
    }
}
/// Worker-owned scratch for one file at a time. Commit and rollback both retain vector capacity.
struct Staging<'a> {
    private: Batch<'a>,
    tail: Vec<(Row, crate::storage::Projection)>,
    parts: Vec<Piece>,
    segment_records: u32,
}
impl<'a> Staging<'a> {
    fn new(settings: &'a Settings, options: BuildOptions) -> Self {
        let private = Batch::new(settings, options);
        let segment_records = private.segment_records;
        assert!(segment_records > 0);
        assert!(private.rows.is_empty());
        Self {
            private,
            tail: Vec::new(),
            parts: Vec::new(),
            segment_records,
        }
    }

    fn clear(&mut self) {
        self.tail.clear();
        self.parts.clear();
        self.private.clear();
        assert!(self.tail.is_empty());
        assert!(self.parts.is_empty());
    }

    fn rows(&self) -> impl Iterator<Item = &Row> {
        self.parts
            .iter()
            .flat_map(|s| s.rows.iter())
            .chain(self.tail.iter().map(|r| &r.0))
    }
    fn emit(&mut self, row: Row, value: &dyn Record) -> Result<(), Error> {
        let projected = self
            .private
            .builder
            .project(&mut self.private.index, value)?;
        self.tail.push((row, projected));
        assert!(self.tail.len() <= self.segment_records as usize);
        if self.tail.len() == self.segment_records as usize {
            for (row, value) in self.tail.drain(..) {
                self.private.add(row, value)?;
            }
            // Seal any remainder left after an early byte-budget seal inside the drain.
            self.private.seal();
            self.parts.append(&mut self.private.segments);
            assert!(self.private.rows.is_empty());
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
        order: Option<Box<[usize]>>,
        batch: &mut Batch<'_>,
        p: &Publisher,
    ) -> Result<(), Error> {
        assert!(self.private.rows.is_empty());
        // Sum actual sealed part lengths because byte-budget sealing can seal parts early.
        let count = self.parts.iter().map(|s| s.rows.len()).sum::<usize>() + self.tail.len();
        if !self.parts.is_empty() {
            // Preserve row order across the independently staged private segments.
            // Any internal partial pieces are repacked before publication.
            batch.seal();
            for part in &self.parts {
                for &cost in &part.field_bytes {
                    batch
                        .fill
                        .push(cost, batch.segment_records, batch.segment_bytes);
                }
            }
            batch.segments.append(&mut self.parts);
        }
        for (row, value) in self.tail.drain(..) {
            batch.add(row, value)?;
        }
        assert!(self.tail.is_empty());
        batch.files.push(FileExtent {
            file: id,
            count,
            range_order: order,
            content_hash: Some(content_hash),
        });
        // Publish only at a complete file and segment boundary. A spanning file
        // retains all its sealed parts until its final segment can be published.
        if batch.fill.empty() {
            batch.take().publish(p, 1)?;
        }
        Ok(())
    }
}
async fn parse<L: FileLoader>(
    loader: &L,
    src: FileInput<'_>,
    file: (usize, u64),
    scratch: &mut L::Scratch,
    batch: &mut Batch<'_>,
    staged: &mut Staging<'_>,
    p: &Publisher,
) -> Result<(), Error> {
    let (id, content_hash) = file;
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
            let result = if range.start > range.end || range.end > version.len {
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
                    value,
                )
            };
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
        Ok(order) => staged.commit(id, content_hash, order, batch, p),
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
    rx: Arc<Mutex<mpsc::Receiver<Vec<PathBuf>>>>,
    budget: Arc<RwLock<()>>,
) -> Result<Output, Error> {
    let mut input = Input::default();
    let mut scratch = L::Scratch::default();
    let mut batch = Batch::new(&p.settings, p.options);
    let mut staged = Staging::new(&p.settings, p.options);
    assert!(batch.segment_records > 0);
    assert!(batch.segment_bytes > 0);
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
                    &mut batch,
                    &mut staged,
                    &p,
                )
                .await?;
            }
            input.clear(large);
        }
    }
    tokio::task::yield_now().await;
    Ok(batch.take())
}
