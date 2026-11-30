//! Stream bounded file batches to workers. Only complete file transactions enter the publisher.
use super::{
    catalog::{FileExtent, Location, Row, Segment},
    input::Input,
    live::Publisher,
    *,
};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio::task::JoinSet;

pub(super) async fn run<L: FileLoader>(loader: Arc<L>, p: Arc<Publisher>) -> Result<(), Error> {
    let workers = p.options.workers(usize::MAX).max(1);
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
    tasks.spawn(async move { loader.discover(Discovery { tx, workers }).await });
    while let Some(result) = tasks.join_next().await {
        let outcome = result
            .map_err(|error| Error::Storage(error.to_string()))
            .and_then(|inner| inner);
        if let Err(error) = outcome {
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
            return Err(error);
        }
    }
    Ok(())
}

/// A segment builder plus unpublished file placements in physical row order.
struct Batch<'a> {
    builder: SegmentBuilder<'a>,
    index: SegmentIndexes,
    rows: Vec<Row>,
    segments: Vec<Arc<Segment>>,
    files: Vec<FileExtent>,
}
impl<'a> Batch<'a> {
    fn new(settings: &'a Settings) -> Self {
        let mut builder = SegmentBuilder::new(settings, DictionaryBackend::Memory);
        let index = builder.start();
        Self {
            builder,
            index,
            rows: vec![],
            segments: vec![],
            files: vec![],
        }
    }
    fn seal(&mut self) {
        if self.rows.is_empty() {
            return;
        }
        // Finishing consumes the current bigram postings before the builder starts another batch.
        let index = std::mem::replace(&mut self.index, self.builder.empty_indexes());
        self.segments.push(Arc::new(Segment {
            rows: std::mem::take(&mut self.rows),
            indexes: self.builder.finish(index, false),
        }));
    }
    fn publish(&mut self, p: &Publisher) -> Result<(), Error> {
        if self.files.is_empty() {
            return Ok(());
        }
        self.seal();
        p.publish(
            std::mem::take(&mut self.segments),
            std::mem::take(&mut self.files),
        )
    }
    fn add(&mut self, row: Row, value: crate::storage::Projection) -> Result<(), Error> {
        self.builder.apply(&mut self.index, value)?;
        self.rows.push(row);
        if self.index.count == RECORDS_PER_SEGMENT {
            self.seal();
        }
        Ok(())
    }
}
/// Worker-owned scratch for one file at a time. Commit and rollback both retain vector capacity.
struct Staging<'a> {
    private: Batch<'a>,
    tail: Vec<(Row, crate::storage::Projection)>,
    parts: Vec<Arc<Segment>>,
}
impl<'a> Staging<'a> {
    fn new(settings: &'a Settings) -> Self {
        Self {
            private: Batch::new(settings),
            tail: Vec::new(),
            parts: Vec::new(),
        }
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
        if self.tail.len() == RECORDS_PER_SEGMENT as usize {
            for (row, value) in self.tail.drain(..) {
                self.private.add(row, value)?;
            }
            self.parts.append(&mut self.private.segments);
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
        order: Option<Box<[usize]>>,
        batch: &mut Batch<'_>,
        p: &Publisher,
    ) -> Result<(), Error> {
        let count = self.parts.len() * RECORDS_PER_SEGMENT as usize + self.tail.len();
        if !self.parts.is_empty() || batch.rows.len() + count > RECORDS_PER_SEGMENT as usize {
            batch.publish(p)?;
        }
        let spanning = !self.parts.is_empty();
        batch.segments.append(&mut self.parts);
        for (row, value) in self.tail.drain(..) {
            batch.add(row, value)?;
        }
        batch.files.push(FileExtent {
            file: id,
            count,
            range_order: order,
        });
        if spanning || !batch.segments.is_empty() {
            batch.publish(p)?;
        }
        Ok(())
    }
}
async fn parse<L: FileLoader>(
    loader: &L,
    src: FileInput<'_>,
    id: usize,
    scratch: &mut L::Scratch,
    batch: &mut Batch<'_>,
    staged: &mut Staging<'_>,
    p: &Publisher,
) -> Result<(), Error> {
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
        Ok(order) => staged.commit(id, order, batch, p),
        Err((kind, message)) => {
            staged.tail.clear();
            staged.parts.clear();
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
) -> Result<(), Error> {
    let mut input = Input::default();
    let mut scratch = L::Scratch::default();
    let mut batch = Batch::new(&p.settings);
    let mut staged = Staging::new(&p.settings);
    let mut first = true;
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
                    f.id,
                    &mut scratch,
                    &mut batch,
                    &mut staged,
                    &p,
                )
                .await?;
            }
            input.clear(large);
        }
        if first && !batch.files.is_empty() {
            batch.publish(&p)?;
            first = false;
        }
    }
    batch.publish(&p)
}
