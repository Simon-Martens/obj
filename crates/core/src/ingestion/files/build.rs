//! Construct catalog locators and indexes together as each open file yields records.
use super::{catalog::Location, input::Input, *};

type Emit<'a> = dyn FnMut(Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send + 'a;
type Decode<L> =
    fn(&L, FileInput<'_>, &mut <L as FileLoader>::Scratch, &mut Emit<'_>) -> Result<(), Error>;
type LocalBuild<L> = (WorkerRead, Decode<L>);

impl<L: FileLoader> FileCollection<L> {
    pub(super) async fn construct(
        loader: L,
        settings: Settings,
        options: BuildOptions,
        mapped: bool,
        local: Option<LocalBuild<L>>,
    ) -> Result<Self, Error> {
        crate::collection::validate_fields(&settings.fields)?;
        let sources = Arc::new(Sources::new(loader.files().await?, mapped)?);
        let count = sources.files.len();
        let workers = options.workers(count).max(1);
        let size = count
            .div_ceil(workers)
            .clamp(1, RECORDS_PER_SEGMENT as usize);
        let loader = Arc::new(loader);
        let settings = Arc::new(settings);
        // A blocking task cannot be aborted mid-read. Stop it at the next input window.
        let lifetime = Arc::new(());
        let work = |jobs| {
            let sources = sources.clone();
            let settings = settings.clone();
            let loader = loader.clone();
            let active = Arc::downgrade(&lifetime);
            async move {
                let worker = build_worker(jobs, size, loader, sources, settings, local, active);
                if local.is_some() {
                    let runtime = tokio::runtime::Handle::current();
                    tokio::task::spawn_blocking(move || runtime.block_on(worker))
                        .await
                        .map_err(|e| Error::Reader(e.to_string()))?
                } else {
                    worker.await
                }
            }
        };
        let mut groups: Vec<_> = workers::run(count.div_ceil(size), workers, work)
            .await?
            .into_iter()
            .flatten()
            .collect();
        groups.sort_unstable_by_key(|g| g.index);
        let count = groups.iter().map(|g| g.rows.len()).sum();
        let mut segments = Vec::new();
        let mut built = Vec::new();
        for group in &mut groups {
            for segment in group.segments.drain(..) {
                segmentation::append(&mut segments, segment.count)?;
                built.push(segment);
            }
        }
        let sources = Arc::into_inner(sources).expect("all source workers joined");
        let catalog = Arc::new(FileCatalog::new(
            sources,
            count,
            groups.into_iter().flat_map(|g| g.rows),
        )?);
        let indexes = SegmentIndexes::assemble(Arc::unwrap_or_clone(settings), built, None);
        Ok(Self {
            loader,
            catalog,
            indexes,
            segments,
            workers: options.workers(count).max(1),
        })
    }
}
/// Results of a contiguous group of files. One file may fill several index segments.
struct Group {
    index: usize,
    rows: Vec<(Location, Arc<str>)>,
    segments: Vec<SegmentIndexes>,
}

impl Group {
    fn emitter<'a>(
        &'a mut self,
        builder: &'a mut SegmentBuilder<'_>,
        batch: &'a mut SegmentIndexes,
        file: usize,
        path: &'a Path,
        len: u64,
    ) -> impl FnMut(Range<u64>, &str, &dyn Record) -> Result<(), Error> + 'a {
        move |range, id, row| {
            if range.start > range.end || range.end > len {
                return Err(Error::Reader(format!(
                    "invalid record range {range:?} in {}",
                    path.display()
                )));
            }
            builder.add(batch, row, false)?;
            self.rows.push((
                Location {
                    file,
                    start: range.start,
                    end: range.end,
                },
                Arc::from(id),
            ));
            if batch.count == RECORDS_PER_SEGMENT {
                let full = std::mem::replace(batch, builder.start());
                self.segments.push(builder.finish(full, false));
            }
            Ok(())
        }
    }
}

async fn build_worker<L: FileLoader>(
    jobs: Arc<workers::Jobs>,
    size: usize,
    loader: Arc<L>,
    sources: Arc<Sources>,
    settings: Arc<Settings>,
    local: Option<LocalBuild<L>>,
    active: std::sync::Weak<()>,
) -> Result<Vec<Group>, Error> {
    let mut input = Input::default();
    let mut scratch = L::Scratch::default();
    let mut builder = SegmentBuilder::new(&settings, DictionaryBackend::Memory);
    let mut results = Vec::new();
    while let Some(index) = jobs.next() {
        let mut group = Group {
            index,
            rows: Vec::with_capacity(size),
            segments: Vec::new(),
        };
        let mut batch = builder.start();
        let mut next = index * size;
        let end = (next + size).min(sources.files.len());
        while next < end {
            let large = input.oversized();
            let _budget = input::budget(&jobs, large).await;
            if local.is_some() && active.strong_count() == 0 {
                return Err(Error::Reader("worker-local build cancelled".into()));
            }
            let window_end = (next + read::BATCH).min(end);
            loop {
                match local {
                    None => input.read(&sources, next..end, large).await?,
                    Some((WorkerRead::Batch, _)) => input.read_here(&sources, next..end, large)?,
                    Some((WorkerRead::File, _)) => {
                        input.read_here(&sources, next..next + 1, large)?
                    }
                }
                for slot in 0..input.len() {
                    let file = next + slot;
                    let src = input.record(&sources, file, slot);
                    let mut emit =
                        group.emitter(&mut builder, &mut batch, file, src.path, src.version.len);
                    match local {
                        Some((_, decode)) => decode(&loader, src, &mut scratch, &mut emit)?,
                        None => loader.records(src, &mut scratch, emit).await?,
                    }
                }
                next += input.len();
                input.clear(large);
                if !matches!(local, Some((WorkerRead::File, _)))
                    || large
                    || next == window_end
                    || input.oversized()
                {
                    break;
                }
            }
        }
        if batch.count > 0 {
            group.segments.push(builder.finish(batch, false));
        }
        results.push(group);
    }
    Ok(results)
}
