//! Four readers publish completed file batches. Parsing can finish out of order while each
//! segment builder receives its decoded rows in discovery order.
mod channel;
mod readers;

use super::{build::Group, catalog::Location, input::Input, *};
use channel::Ready;
use readers::{Readers, Window};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    task::JoinSet,
};

const FILES_PER_BATCH: usize = 32;

type Decode<L, R> = fn(&L, FileInput<'_>) -> Result<(Arc<str>, R), Error>;

/// A parser may claim any completed window; its reply goes to the owning segment builder.
struct Job<R> {
    first: usize,
    window: Window,
    reply: oneshot::Sender<Result<Decoded<R>, Error>>,
}

/// Keep decoded values within the same admission budget until their index entries are built.
struct Decoded<R> {
    window: Window,
    rows: Vec<(Arc<str>, R)>,
}

/// Indexing order is established when the feeder publishes a read, independently of parse order.
struct Ordered<R> {
    group: usize,
    first: usize,
    last: bool,
    reply: oneshot::Receiver<Result<Decoded<R>, Error>>,
}

/// File groups are dynamically claimed, with the same boundaries as the original loader.
struct Plan {
    next: AtomicUsize,
    size: usize,
    sources: Arc<Sources>,
}

/// Feeders signal when the final read has been published; indexers return completed groups.
enum Finished {
    Feeder,
    Parser,
    Indexer(Vec<Group>),
}

impl<L: FileLoader> FileCollection<L> {
    /// Build one-record-per-file collections with shared ready batches and ordered segments.
    pub async fn build_single_record_queued<R: Record + Send + 'static>(
        loader: L,
        settings: Settings,
        options: BuildOptions,
        decode: Decode<L, R>,
    ) -> Result<Self, Error> {
        crate::collection::validate_fields(&settings.fields)?;
        let sources = Arc::new(Sources::new(loader.files().await?, false)?);
        let count = sources.files.len();
        let workers = options.workers(count).max(1);
        let loader = Arc::new(loader);
        let settings = Arc::new(settings);
        let mut groups = Vec::new();
        if count > 0 {
            let plan = Arc::new(Plan {
                next: AtomicUsize::new(0),
                size: count
                    .div_ceil(workers)
                    .clamp(1, RECORDS_PER_SEGMENT as usize),
                sources: sources.clone(),
            });
            groups = run(plan, workers, loader.clone(), settings.clone(), decode).await?;
        }
        Self::assemble_groups(loader, settings, options, sources, groups)
    }
}

async fn run<L: FileLoader, R: Record + Send + 'static>(
    plan: Arc<Plan>,
    workers: usize,
    loader: Arc<L>,
    settings: Arc<Settings>,
    decode: Decode<L, R>,
) -> Result<Vec<Group>, Error> {
    let readers = Readers::new(workers)?;
    let cpu = Arc::new(Semaphore::new(workers));
    let shared = Arc::new(Ready::new());
    let mut queues = Vec::with_capacity(workers);
    let mut tasks = JoinSet::new();
    for _ in 0..workers {
        let queue = shared.clone();
        queues.push(queue.clone());
        let (ordered, replies) = mpsc::channel(2);
        let (recycle, buffers) = mpsc::channel(2);
        for _ in 0..2 {
            recycle
                .try_send(Input::default())
                .ok()
                .expect("two input slots");
        }
        tasks.spawn(feed(
            plan.clone(),
            readers.clone(),
            queue.clone(),
            ordered,
            buffers,
            recycle.clone(),
        ));
        tasks.spawn(parse(
            queue,
            loader.clone(),
            plan.sources.clone(),
            decode,
            cpu.clone(),
        ));
        tasks.spawn(index(
            replies,
            settings.clone(),
            cpu.clone(),
            recycle,
            plan.sources.clone(),
        ));
    }
    let mut feeders = workers;
    let mut groups = Vec::new();
    while let Some(task) = tasks.join_next().await {
        match task.map_err(|e| Error::Reader(e.to_string()))?? {
            Finished::Feeder => {
                feeders -= 1;
                if feeders == 0 {
                    for queue in &queues {
                        queue.push(None);
                    }
                }
            }
            Finished::Parser => {}
            Finished::Indexer(done) => groups.extend(done),
        }
    }
    Ok(groups)
}

async fn feed<R: Send + 'static>(
    plan: Arc<Plan>,
    readers: Readers,
    queue: Arc<Ready<Job<R>>>,
    ordered: mpsc::Sender<Ordered<R>>,
    mut buffers: mpsc::Receiver<Input>,
    recycle: mpsc::Sender<Input>,
) -> Result<Finished, Error> {
    let files = plan.sources.files.len();
    let mut pending = None;
    loop {
        let group = plan.next.fetch_add(1, Ordering::Relaxed);
        if group >= files.div_ceil(plan.size) {
            break;
        }
        let mut first = group * plan.size;
        let end = (first + plan.size).min(files);
        while first < end {
            let mut input = buffers.recv().await.expect("feeder owns a return sender");
            input.swap_pending(&mut pending);
            let batch_end = end.min(first + FILES_PER_BATCH);
            let mut window = readers
                .read(input, plan.sources.clone(), first..batch_end)
                .await?;
            window.input.swap_pending(&mut pending);
            let next = first + window.input.len();
            if next == first {
                // Discovery of an oversized file consumed no payload. Return the ordinary
                // permit before retrying the same ordinal with the exclusive permit.
                debug_assert!(pending.is_some());
                recycle
                    .try_send(window.input)
                    .ok()
                    .expect("one free return slot");
                continue;
            }
            let (reply, receive) = oneshot::channel();
            queue.push(Some(Job {
                first,
                window,
                reply,
            }));
            if ordered
                .send(Ordered {
                    group,
                    first,
                    last: next == end,
                    reply: receive,
                })
                .await
                .is_err()
            {
                // The indexer reports the original file/decode error through the join set.
                return Ok(Finished::Feeder);
            }
            first = next;
        }
        debug_assert!(pending.is_none());
    }
    Ok(Finished::Feeder)
}

async fn parse<L: FileLoader, R: Record + Send + 'static>(
    queue: Arc<Ready<Job<R>>>,
    loader: Arc<L>,
    sources: Arc<Sources>,
    decode: Decode<L, R>,
    cpu: Arc<Semaphore>,
) -> Result<Finished, Error> {
    while let Some(job) = queue.pop().await {
        let permit = cpu.acquire().await.expect("open CPU budget");
        let input = &job.window.input;
        let rows: Result<Vec<_>, _> = (0..input.len())
            .map(|slot| decode(&loader, input.record(&sources, job.first + slot, slot)))
            .collect();
        drop(permit);
        let _ = job.reply.send(rows.map(|rows| Decoded {
            window: job.window,
            rows,
        }));
    }
    Ok(Finished::Parser)
}

async fn index<R: Record + Send + 'static>(
    mut replies: mpsc::Receiver<Ordered<R>>,
    settings: Arc<Settings>,
    cpu: Arc<Semaphore>,
    recycle: mpsc::Sender<Input>,
    sources: Arc<Sources>,
) -> Result<Finished, Error> {
    let mut builder = SegmentBuilder::new(&settings, DictionaryBackend::Memory);
    let mut batch = builder.start();
    let mut rows = Vec::new();
    let mut groups = Vec::new();
    while let Some(ordered) = replies.recv().await {
        let mut decoded = ordered
            .reply
            .await
            .map_err(|_| Error::Reader("parse interrupted".into()))??;
        let permit = cpu.acquire().await.expect("open CPU budget");
        for (slot, (id, row)) in decoded.rows.into_iter().enumerate() {
            let file = ordered.first + slot;
            let len = sources.source(file).version.get().expect("opened file").len;
            builder.add(&mut batch, &row, false)?;
            rows.push((
                Location {
                    file,
                    start: 0,
                    end: len,
                },
                id,
            ));
        }
        if ordered.last {
            // Each file contributes exactly one row; group size is at most one segment.
            let full = std::mem::replace(&mut batch, builder.start());
            groups.push(Group {
                index: ordered.group,
                rows: std::mem::take(&mut rows),
                segments: vec![builder.finish(full, false)],
            });
        }
        drop(permit);
        decoded.window.input.clear(decoded.window.oversized);
        // A finished feeder may already have dropped its return channel.
        let _ = recycle.try_send(decoded.window.input);
    }
    Ok(Finished::Indexer(groups))
}
