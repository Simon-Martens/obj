//! Stream bounded file batches to workers. Only complete file transactions enter the publisher.
use super::{
    catalog::{FileExtent, Location, Row, Segment},
    input::Input,
    live::Publisher,
    *,
};
use std::collections::HashSet;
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
        result.map_err(|e| Error::Storage(e.to_string()))??;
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
        let builder = SegmentBuilder::new(settings, DictionaryBackend::Memory);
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
        let index = std::mem::replace(&mut self.index, self.builder.start());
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
/// Borrowed records are consumed during emit; full private parts may be sealed before parse returns.
struct Staging {
    tail: Vec<(Row, crate::storage::Projection)>,
    parts: Vec<Arc<Segment>>,
}
impl Staging {
    fn rows(&self) -> impl Iterator<Item = &Row> + Clone {
        self.parts
            .iter()
            .flat_map(|s| s.rows.iter())
            .chain(self.tail.iter().map(|r| &r.0))
    }
    fn emit(&mut self, private: &mut Batch<'_>, row: Row, value: &dyn Record) -> Result<(), Error> {
        self.tail
            .push((row, private.builder.project(&mut private.index, value)?));
        if self.tail.len() == RECORDS_PER_SEGMENT as usize {
            for (row, value) in self.tail.drain(..) {
                private.add(row, value)?;
            }
            self.parts.append(&mut private.segments);
        }
        Ok(())
    }
    fn validate(&self) -> Result<Option<Box<[usize]>>, (FailureKind, String)> {
        if self.parts.is_empty() && self.tail.len() <= 1 {
            return Ok(None);
        }
        let mut ids = HashSet::new();
        let mut ranges = Vec::new();
        for (i, row) in self.rows().enumerate() {
            if !ids.insert(&row.id) {
                return Err((
                    FailureKind::DuplicateId,
                    format!("duplicate record ID {}", row.id),
                ));
            }
            ranges.push((row.loc.start, row.loc.end, i));
        }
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
}
async fn parse<L: FileLoader>(
    loader: &L,
    src: FileInput<'_>,
    id: usize,
    scratch: &mut L::Scratch,
    batch: &mut Batch<'_>,
    private: &mut Batch<'_>,
    p: &Publisher,
) -> Result<(), Error> {
    let path = src.path;
    let version = src.version;
    let bytes = src.bytes;
    let mut staged = Staging {
        parts: vec![],
        tail: vec![],
    };
    let mut callback_error = None;
    let parsed = loader
        .records(src, scratch, |range, name, value| {
            let result = if range.start > range.end || range.end > version.len {
                Err(Error::InvalidRecordRange)
            } else {
                staged.emit(
                    private,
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
            if let Err(e) = &result {
                callback_error = Some(e.clone())
            }
            result
        })
        .await;
    let reject = |kind, message: String| {
        p.failed(
            id,
            FailedFile::new(path.into(), Some(version), kind, message, Some(bytes)),
        );
    };
    if let Err(e) = callback_error.map_or(parsed, Err) {
        if matches!(e, Error::Storage(_) | Error::Cancelled) {
            return Err(e);
        }
        let kind = match e {
            Error::FileSchema(_) => FailureKind::Schema,
            Error::InvalidRecordRange => FailureKind::InvalidRange,
            _ => FailureKind::Parse,
        };
        reject(kind, e.to_string());
        return Ok(());
    }
    let order = match staged.validate() {
        Ok(o) => o,
        Err((k, msg)) => {
            reject(k, msg);
            return Ok(());
        }
    };
    if let Err(msg) = p.admit(id, staged.rows().map(|r| r.id.clone())) {
        reject(FailureKind::DuplicateId, msg);
        return Ok(());
    }
    let count = staged.parts.len() * RECORDS_PER_SEGMENT as usize + staged.tail.len();
    if !staged.parts.is_empty() || batch.rows.len() + count > RECORDS_PER_SEGMENT as usize {
        batch.publish(p)?;
    }
    let spanning = !staged.parts.is_empty();
    batch.segments.append(&mut staged.parts);
    for (row, value) in staged.tail {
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
async fn worker<L: FileLoader>(
    loader: Arc<L>,
    p: Arc<Publisher>,
    rx: Arc<Mutex<mpsc::Receiver<Vec<PathBuf>>>>,
    budget: Arc<RwLock<()>>,
) -> Result<(), Error> {
    let mut input = Input::default();
    let mut scratch = L::Scratch::default();
    let mut batch = Batch::new(&p.settings);
    let mut private = Batch::new(&p.settings);
    let mut first = true;
    loop {
        let mut paths: input::SourcesBatch = {
            let mut rx = rx.lock().await;
            let Some(paths) = rx.recv().await else { break };
            p.register(paths)?.into()
        };
        while !paths.is_empty() || input.pending() {
            let large = input.oversized();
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
                    &mut private,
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
