//! Resolve indexed facts first, then verify each outstanding record once per query.
use super::{execute::SegmentHits, file_filter::FileFilter, merge, plan};
use crate::{
    Error, ExecuteError, FileCollection, FileDelivery, FileLoader, FileQuerySummary, FileResult,
    Query, SortDirection, Value,
    diagnostics::{Explanation, SortRoute},
    ingestion::{
        BuildState, RecordHandle,
        scan::{self, RetainStrategy, ScanOutput},
    },
};
use std::{sync::Arc, time::Instant};

impl<L: FileLoader> FileCollection<L> {
    /// Read and decode one live record by [`RecordHandle`] into an owned format-independent [`Value`].
    ///
    /// Enforces `FileVersion` stability for on-disk files and works transparently for inline records.
    pub async fn load_value(&self, handle: RecordHandle) -> Result<Value, Error> {
        let (ordinal, bytes) = self.catalog.read_handle_bytes(handle).await?;
        let hit = self.catalog.hit(ordinal);
        let mut scratch = L::Scratch::default();
        let mut value = None;
        self.loader
            .decode(hit, &bytes, &mut scratch, &mut |record| {
                if value.is_some() {
                    return Err(Error::Reader(
                        "loader decode emitted multiple records".into(),
                    ));
                }
                value = Some(Value::from_record(record)?);
                Ok(())
            })?;
        value.ok_or_else(|| Error::Reader("loader decode emitted no record".into()))
    }
    /// Describe planned index and sort routes without performing lookups or disk I/O.
    pub fn explain(&self, query: &Query<'_>) -> Result<Explanation, Error> {
        let bindings = plan::bind(query)?;
        let planned = plan::plan_indexes(&self.indexes, self.segments.len(), query, &bindings)?;
        let explanation = plan::describe_plan(&self.indexes, &planned);
        assert_eq!(
            explanation.sort == SortRoute::InputOrder,
            query.sort.is_none()
        );
        Ok(explanation)
    }
    /// Execute an owned query, or share an Arc<Query> across searches. Hits arrive in page order.
    pub async fn execute<'a, E>(
        &'a self,
        query: impl Into<Arc<Query<'static>>>,
        delivery: FileDelivery,
        emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<FileQuerySummary, ExecuteError<E>> {
        let started = Instant::now();
        let (route, filter) = self.plan_file_query(query.into())?;
        let (hits, mut pending) = self.collect_segment_bounds(&filter);
        let certain: u64 = hits.iter().map(|hit| hit.slots.len()).sum();
        let query = &filter.query;
        let page_possible = query.limit != Some(0) && certain + pending.len() as u64 > query.offset;
        let sort = route == SortRoute::Computed && page_possible;
        // When the certain hits alone cannot fill the offset, wait for the exact count
        // before opening them just to compute sort keys.
        let mut deferred = Vec::new();
        if sort && certain > query.offset {
            pending.extend(super::execute::input_order(&hits));
        } else if sort {
            deferred.extend(super::execute::input_order(&hits));
        }
        let strategy = retain_strategy(query, route, delivery);
        let mut scan = self
            .scan_files(filter.clone(), pending, sort, strategy, Default::default())
            .await?;
        let (total, page) = self
            .select_page(filter, route, hits, deferred, strategy, &mut scan)
            .await?;
        let mut summary = self.file_summary(total, page.len(), &scan);
        let first_hit_ns = self
            .deliver_page(&page, scan, delivery, started, &mut summary, emit)
            .await?;
        summary.first_hit_ns = first_hit_ns;
        assert_eq!(summary.first_hit_ns.is_some(), summary.emitted > 0);
        if !delivery.needs_bytes() {
            assert_eq!(summary.delivery_files_opened, 0);
            assert_eq!(summary.payload_bytes_reused, 0);
            assert_eq!(summary.payload_bytes_read, 0);
        }
        summary.elapsed_ns = started.elapsed().as_nanos();
        Ok(summary)
    }

    async fn deliver_page<'a, E>(
        &'a self,
        page: &[usize],
        scan: ScanOutput,
        delivery: FileDelivery,
        started: Instant,
        summary: &mut FileQuerySummary,
        mut emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<Option<u128>, ExecuteError<E>> {
        if !delivery.needs_bytes() || page.is_empty() {
            drop(scan.retained);
            let mut first_hit_ns = None;
            for &ordinal in page {
                assert!(
                    !self
                        .catalog
                        .tombstones
                        .is_deleted(self.catalog.sources.handle(ordinal))
                );
                let hit = self.catalog.hit(ordinal);
                first_hit_ns.get_or_insert_with(|| started.elapsed().as_nanos());
                emit(FileResult {
                    hit,
                    payload: None,
                    record: None,
                })
                .map_err(ExecuteError::Callback)?;
            }
            return Ok(first_hit_ns);
        }
        if !delivery.needs_record() {
            let mut first_hit_ns = None;
            self.catalog
                .deliver_bytes(page, scan.retained, summary, |ordinal, bytes| {
                    let hit = self.catalog.hit(ordinal);
                    first_hit_ns.get_or_insert_with(|| started.elapsed().as_nanos());
                    emit(FileResult {
                        hit,
                        payload: Some(bytes),
                        record: None,
                    })
                    .map_err(ExecuteError::Callback)
                })
                .await?;
            return Ok(first_hit_ns);
        }
        self.deliver_decoded_page(page, scan, delivery.exposes_bytes(), started, summary, emit)
            .await
    }

    async fn deliver_decoded_page<'a, E>(
        &'a self,
        page: &[usize],
        scan: ScanOutput,
        expose_bytes: bool,
        started: Instant,
        summary: &mut FileQuerySummary,
        mut emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<Option<u128>, ExecuteError<E>> {
        assert!(!page.is_empty());
        let mut first_hit_ns = None;
        let mut scratch = L::Scratch::default();
        self.catalog
            .deliver_bytes(page, scan.retained, summary, |ordinal, bytes| {
                let hit = self.catalog.hit(ordinal);
                let mut callback_err: Option<E> = None;
                let mut emitted = false;
                let decode_res =
                    self.loader
                        .decode(hit.clone(), bytes, &mut scratch, &mut |record| {
                            if emitted {
                                return Err(Error::Reader(
                                    "loader decode emitted multiple records".into(),
                                ));
                            }
                            emitted = true;
                            first_hit_ns.get_or_insert_with(|| started.elapsed().as_nanos());
                            match emit(FileResult {
                                hit: hit.clone(),
                                payload: expose_bytes.then_some(bytes),
                                record: Some(record),
                            }) {
                                Ok(()) => Ok(()),
                                Err(err) => {
                                    callback_err = Some(err);
                                    Err(Error::Cancelled)
                                }
                            }
                        });
                if let Some(err) = callback_err {
                    return Err(ExecuteError::Callback(err));
                }
                decode_res?;
                if !emitted {
                    return Err(Error::Reader("loader decode emitted no record".into()).into());
                }
                Ok(())
            })
            .await?;
        assert!(first_hit_ns.is_some());
        Ok(first_hit_ns)
    }

    fn plan_file_query(
        &self,
        query: Arc<Query<'static>>,
    ) -> Result<(SortRoute, Arc<FileFilter>), Error> {
        let bindings = plan::bind(&query)?;
        let segments = self.segments.len();
        let plan = plan::plan_indexes(&self.indexes, segments, &query, &bindings)?;
        let filter = FileFilter::new(query.clone(), &plan, &self.indexes, segments)?;
        assert_eq!(filter.evidence.len(), segments);
        assert_eq!(query.sort.is_none(), plan.sort == SortRoute::InputOrder);
        Ok((plan.sort, Arc::new(filter)))
    }

    fn collect_segment_bounds(&self, filter: &FileFilter) -> (Vec<SegmentHits>, Vec<usize>) {
        let mut hits = Vec::with_capacity(self.segments.len());
        let mut pending = Vec::new();
        for (index, &segment) in self.segments.iter().enumerate() {
            let (mut certain, mut possible) = filter.bounds(index, segment.count());
            let deleted = self.catalog.tombstones.segment(index);
            if !deleted.is_empty() {
                certain.subtract(deleted);
                possible.subtract(deleted);
            }
            possible.subtract(&certain);
            pending.extend(possible.iter().map(|slot| segment.ordinal(slot)));
            hits.push(SegmentHits {
                segment,
                slots: certain,
            });
        }
        assert_eq!(hits.len(), self.segments.len());
        assert!(pending.len() <= self.catalog.len());
        (hits, pending)
    }

    fn file_summary(&self, total: u64, emitted: usize, scan: &ScanOutput) -> FileQuerySummary {
        assert!(total <= self.catalog.len() as u64);
        assert!(emitted as u64 <= total);
        FileQuerySummary {
            total,
            emitted: emitted as u64,
            revision: self.revision(),
            complete: matches!(self.state(), BuildState::Complete),
            elapsed_ns: 0,
            first_hit_ns: None,
            candidates_scanned: scan.candidates_scanned,
            scan_files_opened: scan.files_opened,
            delivery_files_opened: 0,
            payload_bytes_reused: 0,
            payload_bytes_read: 0,
        }
    }

    async fn select_page(
        &self,
        filter: Arc<FileFilter>,
        route: SortRoute,
        mut hits: Vec<SegmentHits>,
        deferred: Vec<usize>,
        strategy: RetainStrategy,
        scan: &mut ScanOutput,
    ) -> Result<(u64, Vec<usize>), Error> {
        for (ordinal, _) in &scan.verified {
            let handle = self.catalog.sources.handle(*ordinal);
            hits[handle.segment].slots.insert(handle.slot);
        }
        let total = hits.iter().map(|hit| hit.slots.len()).sum();
        let query = &filter.query;
        let start = query.offset.min(total) as usize;
        let count = query.limit.unwrap_or(total).min(total - start as u64) as usize;
        if count == 0 {
            return Ok((total, Vec::new()));
        }
        assert!(start < total as usize);
        let page = match route {
            SortRoute::InputOrder if total as usize >= self.catalog.physical_len().div_ceil(8) => {
                self.catalog
                    .input_record_handles()
                    .filter(|&(_, handle)| hits[handle.segment].slots.contains(handle.slot))
                    .map(|(physical, _)| physical)
                    .skip(start)
                    .take(count)
                    .collect()
            }
            SortRoute::InputOrder => {
                let mut rows = super::execute::input_order(&hits).collect::<Vec<_>>();
                rows.sort_by_cached_key(|&ordinal| self.catalog.ordinal(ordinal));
                rows.into_iter().skip(start).take(count).collect()
            }
            SortRoute::Indexed { index } => merge::file_page(
                &self.indexes[index],
                hits,
                query.sort.as_ref().unwrap().direction,
                |ordinal| self.catalog.ordinal(ordinal),
                start,
                count,
            )?,
            SortRoute::Computed => {
                let descending =
                    query.sort.as_ref().unwrap().direction == SortDirection::Descending;
                if !deferred.is_empty() {
                    let second = self
                        .scan_files(filter, deferred, true, strategy, scan.budget_remaining())
                        .await?;
                    scan.verified.extend(second.verified);
                    scan.retained.extend(second.retained);
                    scan.candidates_scanned += second.candidates_scanned;
                    scan.files_opened += second.files_opened;
                }
                self.computed_page(std::mem::take(&mut scan.verified), descending, start, count)?
            }
        };
        assert_eq!(page.len(), count);
        Ok((total, page))
    }

    fn computed_page(
        &self,
        verified: Vec<scan::Verified>,
        descending: bool,
        start: usize,
        count: usize,
    ) -> Result<Vec<usize>, Error> {
        assert!(count > 0);
        assert!(start + count <= verified.len());
        let mut ranks = verified
            .into_iter()
            .map(|(physical, key)| Ok((key?, self.catalog.ordinal(physical), physical)))
            .collect::<Result<Vec<_>, Error>>()?;
        ranks.sort_unstable_by(|(left, left_order, _), (right, right_order, _)| {
            scan::compare_keys(left.as_ref(), right.as_ref(), descending)
                .then_with(|| left_order.cmp(right_order))
        });
        Ok(ranks
            .into_iter()
            .skip(start)
            .take(count)
            .map(|(_, _, physical)| physical)
            .collect())
    }
}

fn retain_strategy(query: &Query<'_>, route: SortRoute, delivery: FileDelivery) -> RetainStrategy {
    if !delivery.needs_bytes() || query.limit == Some(0) {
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
