//! Resolve indexed facts first, then verify each outstanding record once per query.
use super::{execute::SegmentHits, file_filter::FileFilter, merge, plan};
use crate::{
    Error, ExecuteError, FileCollection, FileLoader, Query, QuerySummary, SortDirection,
    diagnostics::SortRoute, ingestion::FileHit,
};
use std::sync::Arc;

impl<L: FileLoader> FileCollection<L> {
    /// Execute an owned query, or share an Arc<Query> across searches. Hits arrive in page order.
    pub async fn execute<'a, E>(
        &'a self,
        query: impl Into<Arc<Query<'static>>>,
        mut emit: impl FnMut(FileHit<'a>) -> Result<(), E>,
    ) -> Result<QuerySummary, ExecuteError<E>> {
        let query = query.into();
        let bindings = plan::bind(&query)?;
        let plan = plan::plan_indexes(&self.indexes, self.segments.len(), &query, &bindings)?;
        let filter = Arc::new(FileFilter::new(
            query.clone(),
            &plan,
            &self.indexes,
            self.segments.len(),
        )?);
        let mut hits = Vec::with_capacity(self.segments.len());
        let mut pending = Vec::new();
        for (index, &segment) in self.segments.iter().enumerate() {
            let (certain, mut possible) = filter.bounds(index, segment.count());
            possible.subtract(&certain);
            pending.extend(possible.iter().map(|slot| segment.ordinal(slot)));
            hits.push(SegmentHits {
                segment,
                slots: certain,
            });
        }
        let certain: u64 = hits.iter().map(|h| h.slots.len()).sum();
        let sort = matches!(plan.sort, SortRoute::Computed)
            && query.limit != Some(0)
            && certain + pending.len() as u64 > query.offset;
        // Defer opening proven hits for a sort if the requested page might be empty.
        let defer = sort && certain > 0 && certain <= query.offset;
        if sort && !defer {
            pending.extend(super::execute::input_order(&hits));
        }
        let mut verified = self.scan_files(filter.clone(), pending, sort).await?;
        let deferred = if defer {
            super::execute::input_order(&hits).collect()
        } else {
            Vec::new()
        };
        for (ordinal, _) in &verified {
            let i = self
                .segments
                .partition_point(|s| s.ordinals().end <= *ordinal);
            hits[i]
                .slots
                .insert((*ordinal - self.segments[i].ordinals().start) as u32);
        }
        let total: u64 = hits.iter().map(|h| h.slots.len()).sum();
        let start = query.offset.min(total) as usize;
        let count = query.limit.unwrap_or(total).min(total - start as u64) as usize;
        if count > 0 {
            let mut deliver = |i| emit(self.catalog.hit(i)).map_err(ExecuteError::Callback);
            match plan.sort {
                SortRoute::InputOrder if total as usize >= self.catalog.len().div_ceil(8) => {
                    let matches = self.catalog.input_records().filter(|&i| {
                        let h = self.catalog.sources.handle(i);
                        hits[h.segment].slots.contains(h.slot)
                    });
                    for i in matches.skip(start).take(count) {
                        deliver(i)?
                    }
                }
                SortRoute::InputOrder => {
                    let mut rows = super::execute::input_order(&hits).collect::<Vec<_>>();
                    rows.sort_by_cached_key(|&i| self.catalog.ordinal(i));
                    for i in rows.into_iter().skip(start).take(count) {
                        deliver(i)?;
                    }
                }
                SortRoute::Indexed { index } => {
                    let dir = query.sort.as_ref().unwrap().direction;
                    for i in merge::file_page(
                        &self.indexes[index],
                        hits,
                        dir,
                        |i| self.catalog.ordinal(i),
                        start,
                        count,
                    )? {
                        deliver(i)?;
                    }
                }
                SortRoute::Computed => {
                    if defer {
                        verified.extend(self.scan_files(filter, deferred, true).await?);
                    }
                    let mut ranks = verified
                        .into_iter()
                        .map(|(i, k)| Ok((k?, i)))
                        .collect::<Result<Vec<_>, Error>>()?;
                    let descending =
                        query.sort.as_ref().unwrap().direction == SortDirection::Descending;
                    ranks.sort_unstable_by(|(a, i), (b, j)| {
                        match (a, b) {
                            (Some(a), Some(b)) if descending => b.cmp(a),
                            (Some(a), Some(b)) => a.cmp(b),
                            _ => b.is_some().cmp(&a.is_some()),
                        }
                        .then_with(|| self.catalog.ordinal(*i).cmp(&self.catalog.ordinal(*j)))
                    });
                    for (_, i) in ranks.into_iter().skip(start).take(count) {
                        deliver(i)?;
                    }
                }
            }
        }
        Ok(QuerySummary {
            total,
            emitted: count as u64,
        })
    }
}
