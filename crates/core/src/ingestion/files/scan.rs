use super::*;
use crate::{model::ScalarKey, query::file_filter::FileFilter};

/// One verified ordinal and its sort key, or an ordering error deferred until paging.
pub(crate) type Verified = (usize, Result<Option<ScalarKey>, Error>);

impl<L: FileLoader> FileCollection<L> {
    pub(crate) async fn scan_files(
        &self,
        filter: Arc<FileFilter>,
        mut ordinals: Vec<usize>,
        sort: bool,
    ) -> Result<Vec<Verified>, Error> {
        if ordinals.is_empty() {
            return Ok(Vec::new());
        }
        let location = |i: &usize| {
            let r = self.catalog.sources.row(*i).loc;
            (r.file, r.start, r.end)
        };
        if !ordinals.is_sorted_by_key(location) {
            ordinals.sort_unstable_by_key(location);
        }
        let size = ordinals
            .len()
            .div_ceil(self.workers)
            .clamp(1, read::BATCH * 8);
        let count = ordinals.len().div_ceil(size);
        let ordinals = Arc::new(ordinals);
        let segments = Arc::new(self.segments.clone());
        let results = workers::run(count, self.workers, |jobs| {
            let (loader, catalog, ordinals, filter, segments) = (
                self.loader.clone(),
                self.catalog.clone(),
                ordinals.clone(),
                filter.clone(),
                segments.clone(),
            );
            async move {
                let bindings = filter.bindings()?;
                let mut reader = read::Reader::default();
                let mut scratch = L::Scratch::default();
                let mut out = Vec::new();
                while let Some(i) = jobs.next() {
                    let mut rest = &ordinals[i * size..((i + 1) * size).min(ordinals.len())];
                    while !rest.is_empty() {
                        let window = reader.window(&catalog.sources, rest, &jobs).await?;
                        let (group, tail) = rest.split_at(window.count);
                        for (j, &ordinal) in group.iter().enumerate() {
                            let segment = segments.partition_point(|s| s.ordinals().end <= ordinal);
                            let slot = (ordinal - segments[segment].ordinals().start) as u32;
                            let request = ScanQuery {
                                filter: &filter,
                                bindings: &bindings,
                                segment,
                                slot,
                                sort,
                                hit: catalog.hit(ordinal),
                            };
                            if let Some(key) = loader
                                .scan(request, window.reader.bytes(j), &mut scratch)
                                .await?
                                .0
                            {
                                out.push((ordinal, key));
                            }
                        }
                        rest = tail;
                    }
                }
                Ok(out)
            }
        })
        .await?;
        Ok(results.into_iter().flatten().collect())
    }
}
