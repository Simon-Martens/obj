//! Construct catalog locators and indexes together as each open file yields records.
use super::{
    catalog::Location,
    read_ahead::{ReadAhead, ReadBudget},
    *,
};

impl<L: FileLoader> FileCollection<L> {
    pub(super) async fn construct(
        loader: L,
        settings: Settings,
        options: BuildOptions,
        mapped: bool,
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
        let budget = Arc::new(ReadBudget::new(workers));
        let work = |jobs| {
            build_worker(
                jobs,
                budget.clone(),
                size,
                loader.clone(),
                sources.clone(),
                settings.clone(),
            )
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

async fn build_worker<L: FileLoader>(
    jobs: Arc<workers::Jobs>,
    budget: Arc<ReadBudget>,
    size: usize,
    loader: Arc<L>,
    sources: Arc<Sources>,
    settings: Arc<Settings>,
) -> Result<Vec<Group>, Error> {
    let mut reads = ReadAhead::new(budget, sources.clone());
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
        reads.start(next..end);
        while next < end {
            let mut batch_input = reads.receive().await?;
            let input = &mut batch_input.input;
            let following = next + input.len();
            if following < end {
                reads.prefetch(input, following..end);
            }
            for slot in 0..input.len() {
                let file = next + slot;
                let src = input.record(&sources, file, slot);
                let len = src.version.len;
                loader
                    .records(src, &mut scratch, |range, id, row| {
                        if range.start > range.end || range.end > len {
                            return Err(Error::Reader(format!(
                                "invalid record range {range:?} in {}",
                                sources.source(file).path.display()
                            )));
                        }
                        builder.add(&mut batch, row, false)?;
                        group.rows.push((
                            Location {
                                file,
                                start: range.start,
                                end: range.end,
                            },
                            Arc::from(id),
                        ));
                        if batch.count == RECORDS_PER_SEGMENT {
                            let full = std::mem::replace(&mut batch, builder.start());
                            group.segments.push(builder.finish(full, false));
                        }
                        Ok(())
                    })
                    .await?;
            }
            next = following;
            reads.recycle(batch_input);
        }
        if batch.count > 0 {
            group.segments.push(builder.finish(batch, false));
        }
        results.push(group);
    }
    Ok(results)
}
