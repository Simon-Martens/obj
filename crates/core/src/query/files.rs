//! Resolve indexed facts first, then verify each outstanding record once per query.
use super::{execute::SegmentHits, file_filter::FileFilter, merge, plan};
use crate::{
    Error, ExecuteError, FileCollection, FileDelivery, FileLoader, FileQuerySummary, FileResult,
    Query, SortDirection,
    diagnostics::SortRoute,
    ingestion::{
        BuildState,
        scan::{self, RetainStrategy},
    },
};
use std::{sync::Arc, time::Instant};

impl<L: FileLoader> FileCollection<L> {
    /// Execute an owned query, or share an Arc<Query> across searches. Hits arrive in page order.
    pub async fn execute<'a, E>(
        &'a self,
        query: impl Into<Arc<Query<'static>>>,
        delivery: FileDelivery,
        mut emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<FileQuerySummary, ExecuteError<E>> {
        let started = Instant::now();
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
        let strategy = retain_strategy(&query, plan.sort, delivery);
        let mut scan = self
            .scan_files(filter.clone(), pending, sort, strategy, Default::default())
            .await?;
        let deferred = if defer {
            super::execute::input_order(&hits).collect()
        } else {
            Vec::new()
        };
        for (ordinal, _) in &scan.verified {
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
        let page = match plan.sort {
            _ if count == 0 => Vec::new(),
            SortRoute::InputOrder if total as usize >= self.catalog.len().div_ceil(8) => self
                .catalog
                .input_records()
                .filter(|&i| {
                    let h = self.catalog.sources.handle(i);
                    hits[h.segment].slots.contains(h.slot)
                })
                .skip(start)
                .take(count)
                .collect(),
            SortRoute::InputOrder => {
                let mut rows = super::execute::input_order(&hits).collect::<Vec<_>>();
                rows.sort_by_cached_key(|&i| self.catalog.ordinal(i));
                rows.into_iter().skip(start).take(count).collect()
            }
            SortRoute::Indexed { index } => merge::file_page(
                &self.indexes[index],
                hits,
                query.sort.as_ref().unwrap().direction,
                |i| self.catalog.ordinal(i),
                start,
                count,
            )?,
            SortRoute::Computed => {
                if defer {
                    let second = self
                        .scan_files(filter, deferred, true, strategy, scan.budget_remaining())
                        .await?;
                    scan.verified.extend(second.verified);
                    scan.retained.extend(second.retained);
                    scan.candidates_scanned += second.candidates_scanned;
                    scan.files_opened += second.files_opened;
                }
                let descending =
                    query.sort.as_ref().unwrap().direction == SortDirection::Descending;
                let mut ranks = scan
                    .verified
                    .into_iter()
                    .map(|(i, k)| Ok((k?, i)))
                    .collect::<Result<Vec<_>, Error>>()?;
                ranks.sort_unstable_by(|(a, i), (b, j)| {
                    scan::compare_keys(a.as_ref(), b.as_ref(), descending)
                        .then_with(|| self.catalog.ordinal(*i).cmp(&self.catalog.ordinal(*j)))
                });
                ranks
                    .into_iter()
                    .skip(start)
                    .take(count)
                    .map(|(_, i)| i)
                    .collect()
            }
        };
        let mut summary = FileQuerySummary {
            total,
            emitted: page.len() as u64,
            revision: self.revision(),
            complete: matches!(self.state(), BuildState::Complete),
            elapsed_ns: 0,
            first_hit_ns: None,
            candidates_scanned: scan.candidates_scanned,
            scan_files_opened: scan.files_opened,
            delivery_files_opened: 0,
            payload_bytes_reused: 0,
            payload_bytes_read: 0,
        };
        let mut first_hit_ns = None;
        let mut deliver = |ordinal, payload: Option<&[u8]>| {
            let result = FileResult {
                hit: self.catalog.hit(ordinal),
                payload,
            };
            first_hit_ns.get_or_insert_with(|| started.elapsed().as_nanos());
            emit(result).map_err(ExecuteError::Callback)
        };
        if delivery == FileDelivery::Locator || page.is_empty() {
            drop(scan.retained);
            for ordinal in page {
                deliver(ordinal, None)?;
            }
        } else {
            self.catalog
                .deliver_bytes(&page, scan.retained, &mut summary, |ordinal, bytes| {
                    deliver(ordinal, Some(bytes))
                })
                .await?;
        }
        summary.first_hit_ns = first_hit_ns;
        summary.elapsed_ns = started.elapsed().as_nanos();
        Ok(summary)
    }
}

fn retain_strategy(query: &Query<'_>, route: SortRoute, delivery: FileDelivery) -> RetainStrategy {
    if delivery == FileDelivery::Locator || query.limit == Some(0) {
        return RetainStrategy::None;
    }
    let top_k = query
        .limit
        .and_then(|limit| query.offset.checked_add(limit))
        .and_then(|size| usize::try_from(size).ok())
        .filter(|&size| size <= scan::RETAIN_TOPK_MAX);
    match (route, top_k) {
        (SortRoute::InputOrder, Some(top_k)) => RetainStrategy::InputOrder { top_k },
        (SortRoute::Computed, Some(top_k)) => RetainStrategy::Computed {
            top_k,
            descending: query.sort.as_ref().unwrap().direction == SortDirection::Descending,
        },
        _ => RetainStrategy::Bounded,
    }
}
