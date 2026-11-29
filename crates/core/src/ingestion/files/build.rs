//! Assemble worker-built indexes and catalog entries in discovery order.
use super::*;

impl<L: FileLoader> FileCollection<L> {
    pub(super) async fn construct(
        loader: L,
        settings: Settings,
        options: BuildOptions,
        mapped: bool,
    ) -> Result<Self, Error> {
        crate::collection::validate_fields(&settings.fields)?;
        let mut discovery = Discovery::default();
        loader.discover(&mut discovery).await?;
        let sources = Arc::new(Sources { discovery, mapped });
        let count = sources.rows().len();
        let workers = options.workers(count).max(1);
        let size = count
            .div_ceil(workers)
            .clamp(1, RECORDS_PER_SEGMENT as usize) as u32;
        let segments = Arc::new(segmentation::layout(count, size)?);
        let loader = Arc::new(loader);
        let settings = Arc::new(settings);
        let work = |jobs| {
            build_worker(
                jobs,
                segments.clone(),
                loader.clone(),
                sources.clone(),
                settings.clone(),
            )
        };
        let mut results: Vec<_> = workers::run(segments.len(), workers, work)
            .await?
            .into_iter()
            .flatten()
            .collect();
        results.sort_unstable_by_key(|r| r.0);
        let mut ids = Vec::with_capacity(count);
        let built = results
            .into_iter()
            .map(|(_, segment, local)| {
                ids.extend(local);
                segment
            })
            .collect();
        let catalog = Arc::new(FileCatalog::new(sources, ids)?);
        let indexes = SegmentIndexes::assemble(Arc::unwrap_or_clone(settings), built, None);
        Ok(Self {
            loader,
            catalog,
            indexes,
            segments: Arc::unwrap_or_clone(segments),
            workers,
        })
    }
}

/// Finished segment and its input-ordered record IDs.
type BuiltSegment = (usize, SegmentIndexes, Vec<Arc<str>>);

async fn build_worker<L: FileLoader>(
    jobs: Arc<workers::Jobs>,
    segments: Arc<Vec<SegmentRange>>,
    loader: Arc<L>,
    sources: Arc<Sources>,
    settings: Arc<Settings>,
) -> Result<Vec<BuiltSegment>, Error> {
    let mut reader = read::Reader::default();
    let mut scratch = L::Scratch::default();
    let mut builder = SegmentBuilder::new(&settings, DictionaryBackend::Memory);
    let mut results = Vec::new();
    let mut ordinals = Vec::with_capacity(read::BATCH);
    while let Some(i) = jobs.next() {
        let mut batch = builder.start();
        let range = segments[i].ordinals();
        let mut ids = Vec::with_capacity(range.len());
        for chunk in range.step_by(read::BATCH) {
            ordinals.clear();
            ordinals.extend(chunk..(chunk + read::BATCH).min(segments[i].ordinals().end));
            let mut rest = ordinals.as_slice();
            while !rest.is_empty() {
                let window = reader.window(&sources, rest, &jobs).await?;
                let (group, tail) = rest.split_at(window.count);
                for (slot, &ordinal) in group.iter().enumerate() {
                    let input = sources.input(ordinal, window.reader.bytes(slot));
                    ids.push(
                        loader
                            .open(input, &mut scratch, |id, record| {
                                builder.add(&mut batch, record, false)?;
                                Ok(Arc::<str>::from(id))
                            })
                            .await?,
                    );
                }
                rest = tail;
            }
        }
        results.push((i, builder.finish(batch, false), ids));
    }
    Ok(results)
}
