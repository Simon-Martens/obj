//! Resolve indexed facts first, then verify each outstanding record once per query.
use super::{
    execute::SegmentHits,
    facet::SegmentScope,
    file_filter::{FileFilter, ResolvedRelations, ScanSort},
    merge, plan,
};
use crate::{
    Error, ExecuteError, FileCollection, FileDelivery, FileLoader, FileQuerySummary, FileResult,
    Query, Value,
    diagnostics::{Explanation, SortRoute},
    ingestion::{
        BuildState, RecordHandle,
        scan::{self, RetainStrategy, ScanOutput},
    },
};
use std::{sync::Arc, time::Instant};

/// One sort term resolved to an in-memory metadata or forward-column source.
enum ForwardSortSource<'a> {
    Metadata(crate::MetadataField),
    Field(&'a crate::storage::field::FieldIndex),
}
const SMALL_INDEXED_SORT_MAX: usize = 256;
const SMALL_INDEXED_MIN_SEGMENTS: usize = 5;
const _: () = assert!(SMALL_INDEXED_SORT_MAX > 0 && SMALL_INDEXED_MIN_SEGMENTS > 1);

/// Bundled request parameters for a file-collection query execution.
pub(super) struct SectionRequest<'a> {
    pub(super) query: Arc<Query<'static>>,
    pub(super) delivery: FileDelivery,
    pub(super) evidence: Option<crate::EvidenceOptions>,
    pub(super) raw: Option<crate::RawQueryOptions>,
    pub(super) cancel: &'a crate::CancelToken,
}

/// Single source of truth for file-query scan sorting, payload retention, and page selection.
enum FileSortPlan<'a> {
    InputOrder,
    Indexed {
        index: usize,
        forward: Option<Vec<ForwardSortSource<'a>>>,
    },
    IndexedPrefix {
        index: usize,
    },
    /// Every sort key is readable in memory (metadata and/or covering forward columns).
    InMemoryKeys(Vec<ForwardSortSource<'a>>),
    MetadataPrefix {
        prefix: usize,
    },
    ComputedScan,
    RelationOrder(&'a dyn super::relation_cache::RelationPage),
}

/// Validated pagination slice `[start .. start + count)` within `total` surviving hits.
#[derive(Clone, Copy)]
struct PageWindow {
    total: u64,
    start: usize,
    count: usize,
}

/// Prepared delivery configuration shared across structured and raw result sections.
struct DeliveryStage<'a> {
    started: Instant,
    delivery: FileDelivery,
    internal: FileDelivery,
    prepared: Option<&'a super::evidence::PreparedEvidence<'a>>,
    raw_evidence: Option<&'a super::evidence::PreparedEvidence<'a>>,
    relations: Option<&'a ResolvedRelations>,
    cancel: &'a crate::CancelToken,
}

impl<'a> FileSortPlan<'a> {
    fn resolve<L: FileLoader>(
        collection: &'a FileCollection<L>,
        route: SortRoute,
        sorts: &[crate::Sort],
        order: Option<&'a dyn super::relation_cache::RelationPage>,
    ) -> Self {
        if let Some(order) = order {
            return Self::RelationOrder(order);
        }
        match route {
            SortRoute::InputOrder => Self::InputOrder,
            SortRoute::Indexed { index } => Self::Indexed {
                index,
                forward: (collection.segments.len() >= SMALL_INDEXED_MIN_SEGMENTS)
                    .then(|| collection.resolve_forward_sorts(sorts))
                    .flatten(),
            },
            SortRoute::IndexedPrefix { index } => Self::IndexedPrefix { index },
            SortRoute::Metadata => Self::InMemoryKeys(
                collection
                    .resolve_forward_sorts(sorts)
                    .expect("metadata sorts resolve in memory"),
            ),
            SortRoute::MetadataPrefix => {
                let prefix = sorts
                    .iter()
                    .take_while(|s| s.path.metadata().is_some())
                    .count();
                assert!(prefix > 0);
                Self::MetadataPrefix { prefix }
            }
            SortRoute::Computed => match collection.resolve_forward_sorts(sorts) {
                Some(sources) => Self::InMemoryKeys(sources),
                None => Self::ComputedScan,
            },
        }
    }

    fn needs_scan_sort(&self) -> bool {
        matches!(self, Self::ComputedScan)
    }

    fn retain_strategy(
        &self,
        query: &Query<'_>,
        delivery: FileDelivery,
        compiled: &Arc<[super::collation::CompiledSort]>,
    ) -> RetainStrategy {
        if matches!(self, Self::RelationOrder(_))
            || !delivery.needs_bytes()
            || query.limit == Some(0)
        {
            return RetainStrategy::None;
        }
        let top_k = query
            .limit
            .and_then(|limit| query.offset.checked_add(limit))
            .and_then(|size| usize::try_from(size).ok())
            .filter(|&size| size <= scan::RETAIN_TOPK_MAX);
        match (self, top_k) {
            (Self::InputOrder, Some(top_k)) => RetainStrategy::InputOrder { top_k },
            (Self::ComputedScan, Some(top_k)) => RetainStrategy::Computed {
                top_k,
                sorts: compiled.clone(),
            },
            _ => RetainStrategy::Bounded,
        }
    }
}

type SelectedPages = (Vec<usize>, Vec<usize>, ScanOutput, FileQuerySummary);

/// Pre-resolved handle to one indexed field column for repeated `O(1)` forward lookups.
#[derive(Clone, Copy)]
pub struct FieldColumn<'a> {
    field: &'a crate::storage::field::FieldIndex,
    catalog: &'a crate::FileCatalog,
}

impl<'a> FieldColumn<'a> {
    /// Read the indexed field value(s) for a live record handle in `O(1)` time without disk I/O.
    ///
    /// Returns `Err` when `handle` is out of bounds or tombstoned.
    pub fn get(&self, handle: RecordHandle) -> Result<crate::IndexedFieldValue, Error> {
        let _ = self.catalog.live_ordinal(handle)?;
        self.field
            .forward_value(handle.segment, handle.slot)?
            .ok_or_else(|| Error::Storage("field column does not cover segment".into()))
    }
}
/// Fluent query runner bound to one [`FileCollection`].
pub struct FileQuery<'col, L: FileLoader> {
    collection: &'col FileCollection<L>,
    query: Arc<Query<'static>>,
    delivery: FileDelivery,
    evidence: Option<crate::EvidenceOptions>,
    raw: Option<crate::RawQueryOptions>,
    cancel: crate::CancelToken,
}

impl<L: FileLoader> FileCollection<L> {
    /// Start a fluent query execution against this file-backed collection.
    /// Defaults to [`FileDelivery::Locator`].
    pub fn query(&self, query: impl Into<Arc<Query<'static>>>) -> FileQuery<'_, L> {
        FileQuery {
            collection: self,
            query: query.into(),
            delivery: FileDelivery::Locator,
            evidence: None,
            raw: None,
            cancel: crate::CancelToken::none(),
        }
    }

    /// Parse a query string and start a fluent query execution against this collection.
    pub fn parse_query(&self, input: &str) -> Result<FileQuery<'_, L>, Error> {
        Ok(self.query(Query::parse(input)?))
    }
}

impl<'col, L: FileLoader> FileQuery<'col, L> {
    /// Set the number of matching records to skip.
    pub fn offset(mut self, offset: u64) -> Self {
        Arc::make_mut(&mut self.query).offset = offset;
        self
    }

    /// Cap the number of records emitted in the page.
    pub fn limit(mut self, limit: u64) -> Self {
        Arc::make_mut(&mut self.query).limit = Some(limit);
        self
    }

    /// Set or clear the page limit.
    pub fn limit_opt(mut self, limit: Option<u64>) -> Self {
        Arc::make_mut(&mut self.query).limit = limit;
        self
    }

    /// Attach bounded match evidence to each emitted hit.
    pub fn evidence(mut self, options: crate::EvidenceOptions) -> Self {
        self.evidence = Some(options);
        self
    }

    /// Optionally attach match evidence to each emitted hit.
    pub fn evidence_opt(mut self, options: Option<crate::EvidenceOptions>) -> Self {
        self.evidence = options;
        self
    }

    /// Attach a cooperative cancellation token.
    pub fn cancel(mut self, cancel: &crate::CancelToken) -> Self {
        self.cancel = cancel.clone();
        self
    }

    /// Select which payloads to deliver.
    pub fn delivery(mut self, delivery: FileDelivery) -> Self {
        self.delivery = delivery;
        self
    }

    /// Include a separately paginated raw fallback section.
    pub fn raw(self, options: crate::RawQueryOptions) -> Self {
        self.raw_opt(Some(options))
    }

    /// Set or disable raw fallback delivery.
    pub fn raw_opt(mut self, options: Option<crate::RawQueryOptions>) -> Self {
        self.raw = options;
        self
    }

    /// Stream structured and raw hits to fallible callbacks.
    pub async fn try_for_each_with_raw<E>(
        self,
        emit: impl for<'b> FnMut(FileResult<'col, 'b>) -> Result<(), E>,
        emit_raw: impl for<'b> FnMut(crate::RawFallbackResult<'col, 'b>) -> Result<(), E>,
    ) -> Result<FileQuerySummary, ExecuteError<E>> {
        self.collection
            .execute_sections_with_relations(
                SectionRequest {
                    query: self.query,
                    delivery: self.delivery,
                    evidence: self.evidence,
                    raw: self.raw,
                    cancel: &self.cancel,
                },
                None,
                None,
                emit,
                emit_raw,
            )
            .await
    }

    /// Stream structured hits to fallible callbacks.
    pub async fn try_for_each<E>(
        self,
        emit: impl for<'b> FnMut(FileResult<'col, 'b>) -> Result<(), E>,
    ) -> Result<FileQuerySummary, ExecuteError<E>> {
        self.try_for_each_with_raw(emit, |_| Ok(())).await
    }

    /// Stream structured and raw hits to infallible callbacks.
    pub async fn for_each_with_raw(
        self,
        mut emit: impl for<'b> FnMut(FileResult<'col, 'b>),
        mut emit_raw: impl for<'b> FnMut(crate::RawFallbackResult<'col, 'b>),
    ) -> Result<FileQuerySummary, Error> {
        match self
            .try_for_each_with_raw(
                |hit| {
                    emit(hit);
                    Ok::<_, std::convert::Infallible>(())
                },
                |hit| {
                    emit_raw(hit);
                    Ok(())
                },
            )
            .await
        {
            Ok(summary) => Ok(summary),
            Err(ExecuteError::Query(error)) => Err(error),
            Err(ExecuteError::Callback(never)) => match never {},
        }
    }

    /// Stream structured hits to infallible callbacks.
    pub async fn for_each(
        self,
        emit: impl for<'b> FnMut(FileResult<'col, 'b>),
    ) -> Result<FileQuerySummary, Error> {
        self.for_each_with_raw(emit, |_| {}).await
    }

    /// Collect the requested page with owned payloads.
    pub async fn collect(self) -> Result<crate::FilePage, Error> {
        let mut hits = Vec::new();
        let mut raw = Vec::new();
        let summary = self
            .try_for_each_with_raw(
                |res| {
                    hits.push(crate::OwnedFileResult::from_borrowed(res)?);
                    Ok(())
                },
                |res| {
                    raw.push(crate::OwnedRawFallbackResult::from_borrowed(res));
                    Ok(())
                },
            )
            .await
            .map_err(|err| match err {
                ExecuteError::Query(e) | ExecuteError::Callback(e) => e,
            })?;
        assert_eq!(hits.len() as u64, summary.emitted);
        assert_eq!(raw.len() as u64, summary.raw_emitted);
        Ok(crate::FilePage { summary, hits, raw })
    }

    /// Count all structured matches.
    pub async fn count(self) -> Result<u64, Error> {
        let summary = self
            .delivery(FileDelivery::Locator)
            .limit(0)
            .evidence_opt(None)
            .raw_opt(None)
            .for_each(|_| {})
            .await?;
        assert_eq!(summary.emitted, 0);
        Ok(summary.total)
    }
}

impl<L: FileLoader> FileCollection<L> {
    /// Covering single-valued `FieldIndex` safe for direct `SORT BY` key extraction.
    pub(super) fn sort_field_index(
        &self,
        path: &crate::Path,
    ) -> Option<&crate::storage::field::FieldIndex> {
        if path.0.contains(&crate::PathStep::Each) {
            return None;
        }
        let field = self.field_column(path)?.field;
        field.is_single_valued_forward().then_some(field)
    }

    /// Covering single-valued relation `FieldIndex` with no inline non-empty objects.
    pub(super) fn pure_relation_field(
        &self,
        path: &crate::Path,
    ) -> Option<&crate::storage::field::FieldIndex> {
        let field = self.sort_field_index(path)?;
        let is_rel = field.domain_flags & crate::storage::field::DOMAIN_RELATION != 0;
        (is_rel && !field.has_non_empty_object()).then_some(field)
    }
    fn resolve_forward_sorts(&self, sorts: &[crate::Sort]) -> Option<Vec<ForwardSortSource<'_>>> {
        let mut out = Vec::with_capacity(sorts.len());
        for sort in sorts {
            match &sort.path {
                crate::Target::Metadata(field) => out.push(ForwardSortSource::Metadata(*field)),
                crate::Target::Data(path) => {
                    out.push(ForwardSortSource::Field(self.sort_field_index(path)?));
                }
            }
        }
        Some(out)
    }

    fn extract_forward_sort_keys(
        &self,
        sources: &[ForwardSortSource<'_>],
        metadata: &super::metadata::Metadata,
        physical: usize,
        scratch: &mut Vec<crate::model::ScalarKey>,
    ) -> Result<(u64, Vec<Option<crate::model::ScalarKey>>), Error> {
        let handle = self.catalog.sources.handle(physical);
        let ordinal = self.catalog.ordinal(physical) as u64;
        let mut hit = None;
        let mut keys = Vec::with_capacity(sources.len());
        for source in sources {
            let key = match source {
                ForwardSortSource::Metadata(field) => metadata.key(
                    *field,
                    hit.get_or_insert_with(|| self.catalog.hit(physical)),
                )?,
                ForwardSortSource::Field(field) => {
                    field.forward_sort_key(handle.segment, handle.slot, ordinal, scratch)?
                }
            };
            keys.push(key);
        }
        assert_eq!(keys.len(), sources.len());
        Ok((ordinal, keys))
    }
    /// Resolve an indexed field path once for repeated `O(1)` forward lookups across live handles.
    ///
    /// Returns `None` if `path` has no covering field index on this collection.
    pub fn field_column(&self, path: &crate::Path) -> Option<FieldColumn<'_>> {
        let index = self.indexes.iter().find(|idx| {
            idx.info.covered_segments as usize == self.segments.len()
                && matches!(&idx.info.target, crate::IndexTarget::Field(p) if p == path)
        })?;
        let field = index.field_index()?;
        Some(FieldColumn {
            field,
            catalog: &self.catalog,
        })
    }

    /// Read an indexed field's value(s) for a live record directly from the segment forward column.
    ///
    /// Returns `Ok(None)` when `path` is not indexed on `handle.segment`.
    /// Returns `Err` when `handle` is out of bounds or tombstoned.
    pub fn indexed_field_value(
        &self,
        handle: RecordHandle,
        path: &crate::Path,
    ) -> Result<Option<crate::IndexedFieldValue>, Error> {
        let _ = self.catalog.live_ordinal(handle)?;
        let Some(index) = self
            .indexes
            .iter()
            .find(|idx| matches!(&idx.info.target, crate::IndexTarget::Field(p) if p == path))
        else {
            return Ok(None);
        };
        let Some(field) = index.field_index() else {
            return Ok(None);
        };
        field.forward_value(handle.segment, handle.slot)
    }
    /// Count live records for every tag in descending frequency and then name order.
    pub fn tag_counts_sync(&self) -> Vec<(String, u64)> {
        self.count_tags(|seg, posting| {
            posting.len() - posting.intersect_len(self.catalog.tombstones.segment(seg))
        })
    }
    fn count_tags(
        &self,
        mut live: impl FnMut(usize, &crate::storage::Slots) -> u64,
    ) -> Vec<(String, u64)> {
        let mut counts = std::collections::BTreeMap::new();
        for seg in 0..self.segments.len() {
            let Some(tags) = self.catalog.tag_index(seg) else {
                continue;
            };
            for (name, posting) in tags.directory().names().iter().zip(tags.postings()) {
                let count = live(seg, posting);
                if count > 0 {
                    *counts.entry(name.as_ref()).or_insert(0u64) += count;
                }
            }
        }
        let mut counts: Vec<_> = counts
            .into_iter()
            .map(|(name, count)| (name.to_owned(), count))
            .collect();
        counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        counts
    }
    /// Count tags among live records matching the membership filter.
    pub async fn tag_counts(&self, query: Option<&Query<'_>>) -> Result<Vec<(String, u64)>, Error> {
        self.tag_counts_cancellable(query, &crate::CancelToken::none())
            .await
    }
    /// Count tags with request-scoped cancellation.
    pub async fn tag_counts_cancellable(
        &self,
        query: Option<&Query<'_>>,
        cancel: &crate::CancelToken,
    ) -> Result<Vec<(String, u64)>, Error> {
        cancel.check()?;
        let Some(query) = query.filter(|q| !q.terms.is_empty()) else {
            return Ok(self.tag_counts_sync());
        };
        let hits = self.facet_filter_hits(query, cancel).await?.0;
        Ok(self.count_tags(|seg, posting| posting.intersect_len(&hits[seg].slots)))
    }
    /// Enumerate observed and configured paths in path order.
    pub fn known_fields(&self) -> Vec<crate::KnownField> {
        super::facet::known(&self.indexes, &self.catalog.seen_paths, self.segments.len())
    }
    /// Count live records for each scalar in a covering dictionary.
    pub async fn facets(&self, req: &crate::FacetRequest<'_>) -> Result<crate::FacetPage, Error> {
        self.facets_cancellable(req, &crate::CancelToken::none())
            .await
    }
    /// Count live records with request-scoped cancellation.
    pub async fn facets_cancellable(
        &self,
        req: &crate::FacetRequest<'_>,
        cancel: &crate::CancelToken,
    ) -> Result<crate::FacetPage, Error> {
        cancel.check()?;
        let field = super::facet::resolve(&self.indexes, self.segments.len(), &req.path)?;
        if let Some(query) = req.query {
            self.scoped_facets(field, query, req, cancel).await
        } else {
            self.unscoped_facets(field, req, cancel)
        }
    }

    async fn scoped_facets(
        &self,
        field: &crate::storage::field::FieldIndex,
        query: &Query<'_>,
        req: &crate::FacetRequest<'_>,
        cancel: &crate::CancelToken,
    ) -> Result<crate::FacetPage, Error> {
        let (hits, scan) = self.facet_filter_hits(query, cancel).await?;
        super::facet::enumerate_facets(
            field,
            hits.iter().map(|h| SegmentScope::Mask(&h.slots)),
            req,
            cancel,
            scan.candidates_scanned,
        )
    }

    async fn facet_filter_hits(
        &self,
        query: &Query<'_>,
        cancel: &crate::CancelToken,
    ) -> Result<(Vec<SegmentHits>, ScanOutput), Error> {
        let terms = query
            .terms
            .iter()
            .map(|term| term.owned_filter_term(0))
            .collect::<Result<_, _>>()?;
        let (_, filter) = self.plan_file_query(
            Arc::new(Query {
                terms,
                now_utc_ns: query.now_utc_ns,
                ..Default::default()
            }),
            cancel,
        )?;
        self.select_live_ordinals_with_relations(filter, false, cancel)
            .await
    }
    pub(super) async fn select_live_ordinals_with_relations(
        &self,
        filter: Arc<FileFilter>,
        structured_only: bool,
        cancel: &crate::CancelToken,
    ) -> Result<(Vec<SegmentHits>, ScanOutput), Error> {
        let (mut hits, mut pending) = self.collect_segment_bounds(&filter)?;
        if structured_only && self.catalog.has_raw_fallback() {
            self.partition_certain(&mut hits, None);
            pending.retain(|ordinal| {
                !self
                    .catalog
                    .is_raw_fallback(self.catalog.sources.handle(*ordinal))
            });
        }
        let scan = if pending.is_empty() {
            ScanOutput::default()
        } else {
            self.scan_files(
                filter,
                pending,
                ScanSort::None,
                RetainStrategy::None,
                Default::default(),
            )
            .await?
        };
        for (i, (ordinal, _)) in scan.verified.iter().enumerate() {
            cancel.check_stride(i)?;
            let handle = self.catalog.sources.handle(*ordinal);
            hits[handle.segment].slots.insert(handle.slot);
        }
        Ok((hits, scan))
    }

    fn unscoped_facets(
        &self,
        field: &crate::storage::field::FieldIndex,
        req: &crate::FacetRequest<'_>,
        cancel: &crate::CancelToken,
    ) -> Result<crate::FacetPage, Error> {
        let masks = self
            .segments
            .iter()
            .enumerate()
            .map(|(i, seg)| {
                let deleted = self.catalog.tombstones.segment(i);
                (!deleted.is_empty()).then(|| {
                    let mut live = crate::storage::Slots::all(seg.count());
                    live.subtract(deleted);
                    live
                })
            })
            .collect::<Vec<_>>();
        super::facet::enumerate_facets(
            field,
            masks
                .iter()
                .map(|m| m.as_ref().map_or(SegmentScope::All, SegmentScope::Mask)),
            req,
            cancel,
            0,
        )
    }
    pub(super) fn metadata_context(&self) -> super::metadata::Metadata {
        super::metadata::Metadata {
            name: self.name.clone(),
            root: self
                .path_root
                .clone()
                .or_else(|| self.loader.metadata_root().map(Into::into)),
        }
    }
    /// Read a scalar metadata field from a hit in this collection.
    pub fn metadata_value(
        &self,
        field: crate::MetadataField,
        hit: &crate::ingestion::FileHit<'_>,
    ) -> Result<Value, Error> {
        Value::from_record(&self.metadata_context().value(field, hit))
    }
    /// Read the exact, version-checked byte range of a live record.
    pub async fn load_raw_bytes(&self, handle: RecordHandle) -> Result<Vec<u8>, Error> {
        Ok(self.load_raw_bytes_with_io(handle).await?.0)
    }

    /// Read one live range and report whether its source required opening a file.
    pub async fn load_raw_bytes_with_io(
        &self,
        handle: RecordHandle,
    ) -> Result<(Vec<u8>, bool), Error> {
        let (ordinal, bytes) = self.catalog.read_handle_bytes(handle).await?;
        Ok((bytes, !self.catalog.is_inline_ordinal(ordinal)))
    }

    /// Read and decode one live record by [`RecordHandle`] into an owned format-independent [`Value`].
    ///
    /// Enforces `FileVersion` stability for on-disk files and works transparently for inline records.
    pub async fn load_value(&self, handle: RecordHandle) -> Result<Value, Error> {
        let (ordinal, bytes) = self.catalog.read_handle_bytes(handle).await?;
        let hit = self.catalog.hit(ordinal);
        if hit.is_raw_fallback {
            return Value::from_record(&crate::helpers::RawTextRecord::fallback(&bytes));
        }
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
    /// Read and decode one live record by [`RecordHandle`] and stream it directly to JSON
    /// without materializing a [`Value`].
    ///
    /// Enforces `FileVersion` stability for on-disk files and handles raw fallback records.
    pub async fn write_handle_json<W: std::io::Write>(
        &self,
        handle: RecordHandle,
        writer: &mut W,
        options: &crate::JsonOptions,
    ) -> Result<(), crate::JsonExportError> {
        let (ordinal, bytes) = self.catalog.read_handle_bytes(handle).await?;
        let hit = self.catalog.hit(ordinal);
        if hit.is_raw_fallback {
            return crate::write_record_json_with(
                &crate::helpers::RawTextRecord::fallback(&bytes),
                writer,
                options,
            );
        }
        let mut scratch = L::Scratch::default();
        let mut emitted = false;
        let mut write_err: Option<crate::JsonExportError> = None;
        let decode_res = self
            .loader
            .decode(hit, &bytes, &mut scratch, &mut |record| {
                if emitted {
                    return Err(Error::Reader(
                        "loader decode emitted multiple records".into(),
                    ));
                }
                emitted = true;
                if let Err(err) = crate::write_record_json_with(record, writer, options) {
                    write_err = Some(err);
                    return Err(Error::Reader("json export failed".into()));
                }
                Ok(())
            });
        if let Some(err) = write_err {
            return Err(err);
        }
        decode_res?;
        if !emitted {
            return Err(Error::Reader("loader decode emitted no record".into()).into());
        }
        Ok(())
    }

    /// Read and decode one live record by [`RecordHandle`] directly into a JSON `String`.
    pub async fn load_json_string(
        &self,
        handle: RecordHandle,
        options: &crate::JsonOptions,
    ) -> Result<String, Error> {
        let mut bytes = Vec::new();
        self.write_handle_json(handle, &mut bytes, options)
            .await
            .map_err(|err| match err {
                crate::JsonExportError::Record(e) => e,
                crate::JsonExportError::Io(e) => Error::from(e),
            })?;
        Ok(String::from_utf8(bytes).expect("JSON encoder emits valid UTF-8"))
    }

    /// Execute `query` with `FileDelivery::Record` and stream matching results directly to JSON.
    pub async fn export_json<W: std::io::Write>(
        &self,
        query: impl Into<Arc<Query<'static>>>,
        options: &crate::JsonExportOptions,
        cancel: &crate::CancelToken,
        writer: &mut W,
    ) -> Result<FileQuerySummary, ExecuteError<crate::JsonExportError>> {
        let include_meta = options.include_metadata || options.evidence.is_some();
        let col_name = self.name.as_deref();
        let mut stream = crate::JsonStreamWriter::new(writer, options.format, options.relations);
        let summary = self
            .query(query)
            .delivery(FileDelivery::Record)
            .evidence_opt(options.evidence)
            .cancel(cancel)
            .try_for_each(|res| stream.write_file_result(col_name, &res, include_meta))
            .await?;
        stream.finish().map_err(ExecuteError::Callback)?;
        Ok(summary)
    }

    /// Compute evidence for one live handle on this snapshot.
    pub async fn collect_evidence(
        &self,
        query: &Query<'_>,
        handle: RecordHandle,
        options: &crate::EvidenceOptions,
    ) -> Result<crate::MatchEvidence, Error> {
        let prepared = super::evidence::PreparedEvidence::new(query, *options, true)?;
        let hit = self.catalog.hit(self.catalog.live_ordinal(handle)?);
        let meta = self.metadata_context();
        if prepared.catalog_only() {
            return prepared.file(&Value::Null, &meta, &hit);
        }
        let (_, bytes) = self.catalog.read_handle_bytes(handle).await?;
        if hit.is_raw_fallback {
            return prepared.file(
                &crate::helpers::RawTextRecord::fallback(&bytes),
                &meta,
                &hit,
            );
        }
        let mut evidence = None;
        self.loader.decode(
            hit.clone(),
            &bytes,
            &mut L::Scratch::default(),
            &mut |row| {
                if evidence.is_some() {
                    return Err(Error::Reader(
                        "loader decode emitted multiple records".into(),
                    ));
                }
                evidence = Some(prepared.file(row, &meta, &hit)?);
                Ok(())
            },
        )?;
        evidence.ok_or_else(|| Error::Reader("loader decode emitted no record".into()))
    }
    /// Explain an already paginated set of snapshot handles, binding the query once.
    /// Delivery I/O is reported separately for callers that merge multiple collections.
    pub async fn collect_page_evidence<E>(
        &self,
        query: &Query<'_>,
        handles: &[RecordHandle],
        options: crate::EvidenceOptions,
        cancel: &crate::CancelToken,
        mut emit: impl FnMut(crate::MatchEvidence) -> Result<(), E>,
    ) -> Result<FileQuerySummary, ExecuteError<E>> {
        cancel.check()?;
        let prepared = super::evidence::PreparedEvidence::new(query, options, true)?;
        let page = handles
            .iter()
            .map(|h| self.catalog.live_ordinal(*h))
            .collect::<Result<Vec<_>, _>>()?;
        let meta = self.metadata_context();
        let delivery = if prepared.catalog_only() {
            FileDelivery::Locator
        } else {
            FileDelivery::Record
        };
        let started = Instant::now();
        let mut first_hit_ns = None;
        let scan = ScanOutput::default();
        let mut summary = self.file_summary(0, 0, &scan);
        summary.total = page.len() as u64;
        summary.emitted = summary.total;
        self.deliver_page(cancel, &page, scan, delivery, &mut summary, |res| {
            first_hit_ns.get_or_insert_with(|| started.elapsed().as_nanos());
            emit(prepared.file(res.record.unwrap_or(&Value::Null), &meta, &res.hit)?)
                .map_err(ExecuteError::Callback)
        })
        .await
        .map_err(|e| match e {
            ExecuteError::Query(e) => ExecuteError::Query(e),
            ExecuteError::Callback(e) => e,
        })?;
        summary.first_hit_ns = first_hit_ns;
        summary.elapsed_ns = started.elapsed().as_nanos();
        Ok(summary)
    }

    /// Describe planned index and sort routes without performing lookups or disk I/O.
    pub fn explain(&self, query: &Query<'_>) -> Result<Explanation, Error> {
        let bindings = plan::bind_file(query)?;
        let planned = plan::plan_indexes(&self.indexes, self.segments.len(), query, &bindings)?;
        let explanation = plan::describe_plan(&self.indexes, &planned);
        assert_eq!(
            explanation.sort == SortRoute::InputOrder,
            query.sort.is_empty()
        );
        Ok(explanation)
    }
    pub(super) async fn execute_sections_with_relations<'a, E>(
        &'a self,
        SectionRequest {
            mut query,
            delivery,
            evidence,
            raw,
            cancel,
        }: SectionRequest<'_>,
        mut relations: Option<&mut ResolvedRelations>,
        order: Option<&dyn super::relation_cache::RelationPage>,
        emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
        emit_raw: impl for<'b> FnMut(crate::RawFallbackResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<FileQuerySummary, ExecuteError<E>> {
        cancel.check()?;
        let started = Instant::now();
        let raw_opts = raw.as_ref().and_then(|r| r.evidence);
        freeze_evidence_clock(&mut query, evidence.or(raw_opts));
        let prepare = |opts| super::evidence::PreparedEvidence::new(&query, opts, true);
        let prepared = evidence.map(prepare).transpose()?;
        let raw_evidence = raw_opts.map(prepare).transpose()?;
        let internal = evidence_delivery(
            delivery,
            prepared.as_ref().filter(|p| {
                !relations
                    .as_deref()
                    .is_some_and(|r| p.catalog_with_relations(r))
            }),
        );
        let bound = prepared.as_ref().or(raw_evidence.as_ref());
        let (route, filter) = self.section_filter(&query, bound, relations.as_deref(), cancel)?;
        let (page, raw_page, scan, mut summary) = self
            .select_sections(
                route,
                filter,
                internal,
                raw.as_ref(),
                order.filter(|p| p.orders()),
            )
            .await?;
        if let (Some(ctx), Some(rel)) = (order, relations.as_deref_mut())
            && (prepared.is_some() || raw_evidence.is_some())
            && rel.deferred.is_some()
        {
            let mut delivered = Vec::new();
            if prepared.is_some() {
                delivered.extend_from_slice(&page);
            }
            if raw_evidence.is_some() {
                delivered.extend_from_slice(&raw_page);
            }
            ctx.complete_evidence(rel, &delivered, cancel).await?;
        }
        let relations = relations.as_deref();
        if let Some(rel) = relations {
            summary.scan_files_opened += rel.opened;
            summary.candidates_scanned += rel.scanned;
        }
        let stage = DeliveryStage {
            started,
            delivery,
            internal,
            prepared: prepared.as_ref(),
            raw_evidence: raw_evidence.as_ref(),
            relations,
            cancel,
        };
        self.deliver_sections(&stage, (page, raw_page, scan, summary), emit, emit_raw)
            .await
    }

    async fn deliver_sections<'a, E>(
        &'a self,
        stage: &DeliveryStage<'_>,
        selection: SelectedPages,
        mut emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
        mut emit_raw: impl for<'b> FnMut(crate::RawFallbackResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<FileQuerySummary, ExecuteError<E>> {
        let DeliveryStage {
            cancel,
            started,
            internal,
            delivery,
            prepared,
            relations,
            ..
        } = *stage;
        let (page, raw_page, mut scan, mut summary) = selection;
        let meta = self.metadata_context();
        let mut first = None;
        let raw_scan = if page.is_empty() {
            std::mem::take(&mut scan)
        } else {
            ScanOutput::default()
        };
        self.deliver_page(cancel, &page, scan, internal, &mut summary, |mut result| {
            first.get_or_insert_with(|| started.elapsed().as_nanos());
            attach_evidence(&mut result, prepared, relations, &meta, delivery)?;
            emit(result).map_err(ExecuteError::Callback)
        })
        .await
        .map_err(flatten_callback)?;
        if !raw_page.is_empty() {
            self.deliver_raw_page(stage, &raw_page, raw_scan, &mut summary, |hit| {
                first.get_or_insert_with(|| started.elapsed().as_nanos());
                emit_raw(hit)
            })
            .await?;
        }
        cancel.check()?;
        summary.first_hit_ns = first;
        summary.elapsed_ns = started.elapsed().as_nanos();
        Ok(summary)
    }

    async fn deliver_raw_page<'a, E>(
        &'a self,
        stage: &DeliveryStage<'_>,
        page: &[usize],
        scan: ScanOutput,
        summary: &mut FileQuerySummary,
        mut emit_raw: impl for<'b> FnMut(crate::RawFallbackResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<(), ExecuteError<E>> {
        let meta = self.metadata_context();
        let DeliveryStage {
            delivery,
            raw_evidence,
            relations,
            cancel,
            ..
        } = *stage;
        let bytes = delivery.needs_bytes()
            || raw_evidence.is_some_and(|p| {
                !relations.map_or_else(|| p.catalog_only(), |r| p.catalog_with_relations(r))
            });
        let mode = if bytes {
            FileDelivery::Bytes
        } else {
            FileDelivery::Locator
        };
        self.deliver_page(cancel, page, scan, mode, summary, |res| {
            let record = crate::helpers::RawTextRecord::fallback(res.payload.unwrap_or_default());
            let evidence = raw_evidence
                .map(|p| p.file_with_relations(&record, &meta, &res.hit, relations))
                .transpose()?;
            let failure = self
                .catalog
                .raw_failure(self.catalog.live_ordinal(res.hit.handle)?);
            emit_raw(crate::RawFallbackResult {
                hit: res.hit,
                payload: res.payload.filter(|_| delivery.needs_bytes()),
                error: failure.map(|f| f.message.as_ref()),
                failure_kind: failure.map(|f| f.kind),
                evidence,
            })
            .map_err(ExecuteError::Callback)
        })
        .await
        .map_err(flatten_callback)
    }

    async fn select_sections(
        &self,
        route: SortRoute,
        filter: Arc<FileFilter>,
        delivery: FileDelivery,
        raw: Option<&crate::RawQueryOptions>,
        order: Option<&dyn super::relation_cache::RelationPage>,
    ) -> Result<SelectedPages, Error> {
        let (mut hits, mut pending) = self.collect_segment_bounds(&filter)?;
        let mut raw_hits = Vec::new();
        let collect_raw = raw.is_some_and(|options| options.limit != Some(0));
        let has_raw = self.catalog.has_raw_fallback();
        let mut raw_total = 0;
        if has_raw {
            raw_total = self.partition_certain(&mut hits, collect_raw.then_some(&mut raw_hits));
        }
        let certain: u64 = hits.iter().map(|hit| hit.slots.len()).sum();
        let query = &filter.query;
        let sort_plan = FileSortPlan::resolve(self, route, &query.sort, order);
        let (sort, deferred) = scan_order(query, &sort_plan, certain, &hits, &mut pending);
        let strategy = sort_plan.retain_strategy(query, delivery, &filter.compiled);
        let mut scan = self
            .scan_files(
                filter.clone(),
                pending,
                sort,
                strategy.clone(),
                Default::default(),
            )
            .await?;
        if has_raw {
            self.partition_verified(
                &mut scan,
                &mut raw_total,
                collect_raw.then_some(&mut raw_hits),
            );
        }
        let raw_page = match raw {
            Some(options) if !raw_hits.is_empty() => self.raw_page(raw_hits, &filter, options)?,
            _ => Vec::new(),
        };
        let (total, page) = self
            .select_page(filter, &sort_plan, hits, deferred, strategy, &mut scan)
            .await?;
        let mut summary = self.file_summary(total, page.len(), &scan);
        summary.raw_total = raw_total;
        summary.raw_emitted = raw_page.len() as u64;
        Ok((page, raw_page, scan, summary))
    }

    fn partition_verified(
        &self,
        scan: &mut ScanOutput,
        raw_total: &mut u64,
        mut raw_hits: Option<&mut Vec<usize>>,
    ) {
        scan.verified.retain(|(ordinal, _)| {
            if self
                .catalog
                .is_raw_fallback(self.catalog.sources.handle(*ordinal))
            {
                *raw_total += 1;
                if let Some(rows) = raw_hits.as_mut() {
                    rows.push(*ordinal);
                }
                false
            } else {
                true
            }
        });
    }

    fn partition_certain(
        &self,
        hits: &mut [SegmentHits],
        mut rows: Option<&mut Vec<usize>>,
    ) -> u64 {
        let mut total = 0;
        for (i, h) in hits.iter_mut().enumerate() {
            if let Some(mask) = self.catalog.raw_slots(i) {
                if let Some(rows) = rows.as_mut() {
                    let matched = h.slots.intersected_with(mask);
                    total += matched.len();
                    rows.extend(matched.iter().map(|slot| h.segment.ordinal(slot)));
                } else {
                    total += h.slots.intersect_len(mask);
                }
                h.slots.subtract(mask);
            }
        }
        total
    }

    fn raw_page(
        &self,
        rows: Vec<usize>,
        filter: &FileFilter,
        options: &crate::RawQueryOptions,
    ) -> Result<Vec<usize>, Error> {
        let sorts: Vec<_> = filter
            .query
            .sort
            .iter()
            .zip(filter.compiled.iter())
            .filter(|(s, _)| s.path.metadata().is_some())
            .collect();
        let mut ranks = Vec::with_capacity(rows.len());
        for (i, ordinal) in rows.into_iter().enumerate() {
            filter.cancel.check_stride(i)?;
            let hit = self.catalog.hit(ordinal);
            let keys = sorts
                .iter()
                .map(|(s, _)| filter.metadata.key(s.path.metadata().unwrap(), &hit))
                .collect::<Result<Vec<_>, _>>()?;
            ranks.push((keys, hit.ordinal, ordinal));
        }
        ranks.sort_unstable_by(|a, b| {
            for (i, (_, cmp)) in sorts.iter().enumerate() {
                let order =
                    scan::compare_key_slices(&a.0[i..=i], &b.0[i..=i], std::slice::from_ref(*cmp));
                if !order.is_eq() {
                    return order;
                }
            }
            a.1.cmp(&b.1)
        });
        Ok(ranks
            .into_iter()
            .skip(options.offset.try_into().unwrap_or(usize::MAX))
            .take(
                options
                    .limit
                    .and_then(|n| n.try_into().ok())
                    .unwrap_or(usize::MAX),
            )
            .map(|(_, _, i)| i)
            .collect())
    }

    async fn deliver_page<'a, E>(
        &'a self,
        cancel: &crate::CancelToken,
        page: &[usize],
        scan: ScanOutput,
        delivery: FileDelivery,
        summary: &mut FileQuerySummary,
        mut emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<(), ExecuteError<E>> {
        cancel.check()?;
        if !delivery.needs_bytes() || page.is_empty() {
            drop(scan.retained);

            for &ordinal in page {
                cancel.check()?;
                assert!(
                    !self
                        .catalog
                        .tombstones
                        .is_deleted(self.catalog.sources.handle(ordinal))
                );
                let hit = self.catalog.hit(ordinal);

                emit(FileResult {
                    evidence: None,
                    hit,
                    payload: None,
                    record: None,
                })
                .map_err(ExecuteError::Callback)?;
            }
            return Ok(());
        }
        if !delivery.needs_record() {
            self.catalog
                .deliver_bytes(cancel, page, scan.retained, summary, |ordinal, bytes| {
                    let hit = self.catalog.hit(ordinal);

                    emit(FileResult {
                        evidence: None,
                        hit,
                        payload: Some(bytes),
                        record: None,
                    })
                    .map_err(ExecuteError::Callback)
                })
                .await?;
            return Ok(());
        }
        self.deliver_decoded_page(cancel, page, scan, delivery.exposes_bytes(), summary, emit)
            .await
    }

    async fn deliver_decoded_page<'a, E>(
        &'a self,
        cancel: &crate::CancelToken,
        page: &[usize],
        scan: ScanOutput,
        expose_bytes: bool,
        summary: &mut FileQuerySummary,
        mut emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<(), ExecuteError<E>> {
        assert!(!page.is_empty());

        let mut scratch = L::Scratch::default();
        self.catalog
            .deliver_bytes(cancel, page, scan.retained, summary, |ordinal, bytes| {
                let hit = self.catalog.hit(ordinal);
                if hit.is_raw_fallback {
                    let record = crate::helpers::RawTextRecord::fallback(bytes);
                    return emit(FileResult {
                        hit,
                        payload: expose_bytes.then_some(bytes),
                        record: Some(&record),
                        evidence: None,
                    })
                    .map_err(ExecuteError::Callback);
                }
                let mut callback_err: Option<E> = None;
                let mut emitted = false;
                cancel.check()?;
                let decode_res =
                    self.loader
                        .decode(hit.clone(), bytes, &mut scratch, &mut |record| {
                            cancel.check()?;
                            if emitted {
                                return Err(Error::Reader(
                                    "loader decode emitted multiple records".into(),
                                ));
                            }
                            emitted = true;

                            match emit(FileResult {
                                evidence: None,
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
        Ok(())
    }

    fn section_filter(
        &self,
        query: &Arc<Query<'static>>,
        prepared: Option<&super::evidence::PreparedEvidence<'_>>,
        relations: Option<&ResolvedRelations>,
        cancel: &crate::CancelToken,
    ) -> Result<(SortRoute, Arc<FileFilter>), Error> {
        if let Some(p) = prepared {
            self.plan_bound_query(
                query,
                &p.bound,
                relations.unwrap_or(&ResolvedRelations::default()),
                cancel,
            )
        } else if let Some(rel) = relations {
            self.plan_bound_query(query, &plan::bind_file(query)?, rel, cancel)
        } else {
            self.plan_file_query(query.clone(), cancel)
        }
    }

    fn plan_file_query(
        &self,
        query: Arc<Query<'static>>,
        cancel: &crate::CancelToken,
    ) -> Result<(SortRoute, Arc<FileFilter>), Error> {
        let bindings = plan::bind_file(&query)?;
        self.plan_bound_query(&query, &bindings, &ResolvedRelations::default(), cancel)
    }
    pub(super) fn plan_bound_query(
        &self,
        query: &Arc<Query<'static>>,
        bindings: &plan::Bindings,
        relations: &ResolvedRelations,
        cancel: &crate::CancelToken,
    ) -> Result<(SortRoute, Arc<FileFilter>), Error> {
        cancel.check()?;
        let segments = self.segments.len();
        let plan = plan::plan_indexes(&self.indexes, segments, query, bindings)?;
        let filter = FileFilter::new_with_relations(query.clone(), &plan, self, relations, cancel)?;

        assert_eq!(query.sort.is_empty(), plan.sort == SortRoute::InputOrder);
        Ok((plan.sort, Arc::new(filter)))
    }

    pub(super) fn collect_segment_bounds(
        &self,
        filter: &FileFilter,
    ) -> Result<(Vec<SegmentHits>, Vec<usize>), Error> {
        if filter.collection_excluded {
            return Ok((Vec::new(), Vec::new()));
        }
        let mut hits = Vec::with_capacity(self.segments.len());
        let mut pending = Vec::new();
        for (index, &segment) in self.segments.iter().enumerate() {
            filter.cancel.check()?;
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
        Ok((hits, pending))
    }

    fn file_summary(&self, total: u64, emitted: usize, scan: &ScanOutput) -> FileQuerySummary {
        assert!(total <= self.catalog.len() as u64);
        assert!(emitted as u64 <= total);
        FileQuerySummary {
            raw_total: 0,
            raw_emitted: 0,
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
        sort_plan: &FileSortPlan<'_>,
        mut hits: Vec<SegmentHits>,
        deferred: Vec<usize>,
        strategy: RetainStrategy,
        scan: &mut ScanOutput,
    ) -> Result<(u64, Vec<usize>), Error> {
        filter.cancel.check()?;
        debug_assert!(deferred.is_empty() || sort_plan.needs_scan_sort());
        self.include_verified_hits(&mut hits, scan, &filter.cancel)?;
        if let FileSortPlan::RelationOrder(order) = sort_plan {
            return order.page(&filter, &hits, scan).await;
        }
        let total = hits.iter().map(|hit| hit.slots.len()).sum();
        let query = &filter.query;
        let start = query.offset.min(total) as usize;
        let count = query.limit.unwrap_or(total).min(total - start as u64) as usize;
        if count == 0 {
            return Ok((total, Vec::new()));
        }
        assert!(start < total as usize);
        let window = PageWindow {
            total,
            start,
            count,
        };
        let page = match sort_plan {
            FileSortPlan::InputOrder => self.input_order_page(&hits, window),
            FileSortPlan::Indexed {
                forward: Some(sources),
                ..
            } if total as usize <= SMALL_INDEXED_SORT_MAX => {
                self.in_memory_sort_page(&filter, &hits, sources, window)?
            }
            FileSortPlan::InMemoryKeys(sources) => {
                self.in_memory_sort_page(&filter, &hits, sources, window)?
            }
            FileSortPlan::Indexed { index, .. } => merge::file_page(
                &filter.cancel,
                &self.indexes[*index],
                &filter.sort_bounds,
                hits,
                query.sort[0].direction,
                self.catalog.is_monotonic(),
                |ordinal| self.catalog.ordinal(ordinal),
                start,
                count,
            )?,
            FileSortPlan::IndexedPrefix { index } => {
                self.indexed_prefix_page(filter, *index, hits, window, strategy, scan)
                    .await?
            }
            FileSortPlan::MetadataPrefix { prefix } => {
                self.metadata_prefix_page(filter, *prefix, &hits, window, strategy, scan)
                    .await?
            }
            FileSortPlan::RelationOrder(_) => unreachable!(),
            FileSortPlan::ComputedScan => {
                self.computed_sort_page(filter, deferred, strategy, scan, window)
                    .await?
            }
        };
        assert_eq!(page.len(), count);
        Ok((total, page))
    }

    fn include_verified_hits(
        &self,
        hits: &mut [SegmentHits],
        scan: &ScanOutput,
        cancel: &crate::CancelToken,
    ) -> Result<(), Error> {
        for (i, (ordinal, _)) in scan.verified.iter().enumerate() {
            cancel.check_stride(i)?;
            let handle = self.catalog.sources.handle(*ordinal);
            hits[handle.segment].slots.insert(handle.slot);
        }
        Ok(())
    }

    async fn indexed_prefix_page(
        &self,
        filter: Arc<FileFilter>,
        index: usize,
        hits: Vec<SegmentHits>,
        window: PageWindow,
        strategy: RetainStrategy,
        scan: &mut ScanOutput,
    ) -> Result<Vec<usize>, Error> {
        let PageWindow { start, count, .. } = window;
        let buckets = merge::prefix_buckets(
            &filter.cancel,
            &self.indexes[index],
            &filter.sort_bounds,
            hits,
            filter.query.sort[0].direction,
            start,
            count,
        )?;
        self.prefix_page(filter, buckets, 1, strategy, scan).await
    }

    async fn computed_sort_page(
        &self,
        filter: Arc<FileFilter>,
        deferred: Vec<usize>,
        strategy: RetainStrategy,
        scan: &mut ScanOutput,
        window: PageWindow,
    ) -> Result<Vec<usize>, Error> {
        let PageWindow { start, count, .. } = window;
        let cancel = filter.cancel.clone();
        let compiled = filter.compiled.clone();
        if !deferred.is_empty() {
            let second = self
                .scan_files(
                    filter,
                    deferred,
                    ScanSort::All,
                    strategy,
                    scan.budget_remaining(),
                )
                .await?;
            scan.verified.extend(second.verified);
            scan.retained.extend(second.retained);
            scan.candidates_scanned += second.candidates_scanned;
            scan.files_opened += second.files_opened;
        }
        self.computed_page(
            &cancel,
            std::mem::take(&mut scan.verified),
            &compiled,
            start,
            count,
        )
    }

    fn input_order_page(&self, hits: &[SegmentHits], window: PageWindow) -> Vec<usize> {
        let total = window.total as usize;
        let PageWindow { start, count, .. } = window;
        assert!(count > 0);
        let end = start + count;
        assert!(end <= total);
        if self.catalog.is_monotonic() {
            let page = monotonic_input_page(hits, start, count);
            debug_assert!(page.is_sorted_by_key(|&p| self.catalog.ordinal(p)));
            return page;
        }
        let physical_len = self.catalog.physical_len();
        if total >= physical_len.div_ceil(8) {
            return self
                .try_stream_input_page(hits, start, count, None)
                .expect("unbounded stream collects full page");
        }
        // Estimate probes needed to find `end` matches when walking logical catalog order.
        let expected_probes = (end as u128).saturating_mul(physical_len as u128) / (total as u128);
        if expected_probes < (total as u128) / 2 {
            // Cap probes so late-clustered matches bail out and fall back to O(total) selection.
            let budget = (total / 2).max(end.saturating_mul(4)).min(physical_len);
            if let Some(page) = self.try_stream_input_page(hits, start, count, Some(budget)) {
                return page;
            }
        }
        let physical = super::execute::input_order(hits);
        merge::select_logical_page(physical, total, start, count, |p| self.catalog.ordinal(p))
    }

    fn try_stream_input_page(
        &self,
        hits: &[SegmentHits],
        start: usize,
        count: usize,
        budget: Option<usize>,
    ) -> Option<Vec<usize>> {
        assert!(count > 0);
        let mut page = Vec::with_capacity(count);
        let mut skipped = 0usize;
        for (step, (physical, handle)) in self.catalog.input_record_handles().enumerate() {
            if budget.is_some_and(|limit| step >= limit) {
                return None;
            }
            if !hits[handle.segment].slots.contains(handle.slot) {
                continue;
            }
            if skipped < start {
                skipped += 1;
                continue;
            }
            page.push(physical);
            if page.len() == count {
                return Some(page);
            }
        }
        assert_eq!(page.len(), count);
        Some(page)
    }

    async fn metadata_prefix_page(
        &self,
        filter: Arc<FileFilter>,
        prefix: usize,
        hits: &[SegmentHits],
        window: PageWindow,
        strategy: RetainStrategy,
        scan: &mut ScanOutput,
    ) -> Result<Vec<usize>, Error> {
        let total = window.total as usize;
        let PageWindow { start, count, .. } = window;
        let query = &filter.query;
        let compiled = &filter.compiled[..prefix];
        let mut rows = Vec::with_capacity(total);
        for (i, physical) in super::execute::input_order(hits).enumerate() {
            filter.cancel.check_stride(i)?;
            let hit = self.catalog.hit(physical);
            let keys = filter.metadata.sort_keys(&query.sort[..prefix], &hit)?;
            rows.push((keys, hit.ordinal, physical));
        }
        filter.cancel.check()?;
        rows.sort_unstable_by(|a, b| {
            scan::compare_key_slices(&a.0, &b.0, compiled).then(a.1.cmp(&b.1))
        });
        let mut buckets = Vec::new();
        let mut base = 0;
        for group in rows.chunk_by(|a, b| scan::compare_key_slices(&a.0, &b.0, compiled).is_eq()) {
            let end = base + group.len();
            if end > start {
                let skip = start.saturating_sub(base);
                buckets.push(merge::PrefixBucket {
                    ordinals: group.iter().map(|r| r.2).collect(),
                    skip,
                    take: end.min(start + count) - base - skip,
                });
            }
            if end >= start + count {
                break;
            }
            base = end;
        }
        self.prefix_page(filter, buckets, prefix, strategy, scan)
            .await
    }

    async fn prefix_page(
        &self,
        filter: Arc<FileFilter>,
        buckets: Vec<merge::PrefixBucket>,
        prefix: usize,
        strategy: RetainStrategy,
        scan: &mut ScanOutput,
    ) -> Result<Vec<usize>, Error> {
        let cancel = filter.cancel.clone();
        let tied: Vec<_> = buckets
            .iter()
            .filter(|b| b.ordinals.len() > 1)
            .flat_map(|b| b.ordinals.iter().copied())
            .collect();
        let compiled = filter.compiled.clone();
        let keys = if let Some(sources) = self.resolve_forward_sorts(&filter.query.sort[prefix..]) {
            let mut scratch = Vec::new();
            let mut map = std::collections::HashMap::with_capacity(tied.len());
            for (i, physical) in tied.into_iter().enumerate() {
                cancel.check_stride(i)?;
                let (_, row_keys) = self.extract_forward_sort_keys(
                    &sources,
                    &filter.metadata,
                    physical,
                    &mut scratch,
                )?;
                map.insert(physical, row_keys.into_boxed_slice());
            }
            map
        } else {
            let suffix = self
                .scan_files(
                    filter,
                    tied,
                    ScanSort::SuffixOnly(prefix),
                    strategy,
                    scan.budget_remaining(),
                )
                .await?;
            scan.candidates_scanned += suffix.candidates_scanned;
            scan.files_opened += suffix.files_opened;
            scan.retained.extend(suffix.retained);
            suffix
                .verified
                .into_iter()
                .map(|(i, k)| Ok((i, k?)))
                .collect::<Result<std::collections::HashMap<_, _>, Error>>()?
        };
        let mut page = Vec::with_capacity(buckets.iter().map(|b| b.take).sum());
        for mut bucket in buckets {
            cancel.check()?;
            // Singleton groups require no suffix read, including for locator delivery.
            if bucket.ordinals.len() > 1 {
                bucket.ordinals.sort_unstable_by(|a, b| {
                    scan::compare_key_slices(&keys[a], &keys[b], &compiled[prefix..])
                        .then_with(|| self.catalog.ordinal(*a).cmp(&self.catalog.ordinal(*b)))
                });
            }
            page.extend_from_slice(&bucket.ordinals[bucket.skip..bucket.skip + bucket.take]);
        }
        Ok(page)
    }

    fn in_memory_sort_page(
        &self,
        filter: &FileFilter,
        hits: &[SegmentHits],
        sources: &[ForwardSortSource<'_>],
        window: PageWindow,
    ) -> Result<Vec<usize>, Error> {
        let total = window.total as usize;
        let PageWindow { start, count, .. } = window;
        assert!(count > 0 && start + count <= total);
        let mut ranks = Vec::with_capacity(total);
        let mut scratch = Vec::new();
        for (i, n) in super::execute::input_order(hits).enumerate() {
            filter.cancel.check_stride(i)?;
            let (logical, keys) =
                self.extract_forward_sort_keys(sources, &filter.metadata, n, &mut scratch)?;
            ranks.push((keys, logical, n));
        }
        assert_eq!(ranks.len(), total);
        let cmp = |a: &(Vec<Option<crate::model::ScalarKey>>, u64, usize),
                   b: &(Vec<Option<crate::model::ScalarKey>>, u64, usize)| {
            scan::compare_key_slices(&a.0, &b.0, &filter.compiled).then_with(|| a.1.cmp(&b.1))
        };
        let end = start + count;
        if end < total {
            ranks.select_nth_unstable_by(end - 1, cmp);
            ranks.truncate(end);
        }
        if start > 0 {
            ranks.select_nth_unstable_by(start, cmp);
        }
        ranks[start..end].sort_unstable_by(cmp);
        filter.cancel.check()?;
        let page: Vec<_> = ranks[start..end].iter().map(|row| row.2).collect();
        assert_eq!(page.len(), count);
        Ok(page)
    }

    fn computed_page(
        &self,
        cancel: &crate::CancelToken,
        verified: Vec<scan::Verified>,
        compiled: &[super::collation::CompiledSort],
        start: usize,
        count: usize,
    ) -> Result<Vec<usize>, Error> {
        assert!(count > 0);
        assert!(start + count <= verified.len());
        let mut ranks = verified
            .into_iter()
            .enumerate()
            .map(|(i, (physical, key))| {
                cancel.check_stride(i)?;
                Ok((key?, self.catalog.ordinal(physical), physical))
            })
            .collect::<Result<Vec<_>, Error>>()?;
        cancel.check()?;
        ranks.sort_unstable_by(|(left, left_order, _), (right, right_order, _)| {
            scan::compare_key_slices(left, right, compiled)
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

/// Evidence and planning must see one instant even when both result sections request evidence.
fn freeze_evidence_clock(query: &mut Arc<Query<'static>>, options: Option<crate::EvidenceOptions>) {
    if query.now_utc_ns.is_none() && options.is_some() {
        Arc::make_mut(query).now_utc_ns =
            Some(crate::DatetimeKey::from_system_time(std::time::SystemTime::now()).0);
    }
}

fn scan_order(
    query: &Query,
    sort_plan: &FileSortPlan<'_>,
    certain: u64,
    hits: &[SegmentHits],
    pending: &mut Vec<usize>,
) -> (ScanSort, Vec<usize>) {
    let page_possible = query.limit != Some(0) && certain + pending.len() as u64 > query.offset;
    let sort = if sort_plan.needs_scan_sort() && page_possible {
        ScanSort::All
    } else {
        ScanSort::None
    };
    // When the certain hits alone cannot fill the offset, wait for the exact count
    // before opening them just to compute sort keys.
    let mut deferred = Vec::new();
    if sort == ScanSort::All && certain > query.offset {
        pending.extend(super::execute::input_order(hits));
    } else if sort == ScanSort::All {
        deferred.extend(super::execute::input_order(hits));
    }
    (sort, deferred)
}

fn attach_evidence(
    result: &mut FileResult,
    prepared: Option<&super::evidence::PreparedEvidence<'_>>,
    relations: Option<&ResolvedRelations>,
    meta: &super::metadata::Metadata,
    delivery: FileDelivery,
) -> Result<(), Error> {
    if let Some(p) = prepared {
        result.evidence = Some(p.file_with_relations(
            result.record.unwrap_or(&Value::Null),
            meta,
            &result.hit,
            relations,
        )?);
        if !delivery.needs_record() {
            result.record = None;
        }
    }
    Ok(())
}

fn evidence_delivery(
    delivery: FileDelivery,
    prepared: Option<&super::evidence::PreparedEvidence<'_>>,
) -> FileDelivery {
    if prepared.is_none_or(|p| p.catalog_only()) || delivery.needs_record() {
        delivery
    } else if delivery.exposes_bytes() {
        FileDelivery::BytesAndRecord
    } else {
        FileDelivery::Record
    }
}

fn flatten_callback<E>(err: ExecuteError<ExecuteError<E>>) -> ExecuteError<E> {
    match err {
        ExecuteError::Query(e) => ExecuteError::Query(e),
        ExecuteError::Callback(e) => e,
    }
}

fn monotonic_input_page(hits: &[SegmentHits], start: usize, count: usize) -> Vec<usize> {
    assert!(count > 0);
    let mut page = Vec::with_capacity(count);
    let mut skip = start;
    for seg in hits {
        let len = seg.slots.len() as usize;
        if skip >= len {
            skip -= len;
            continue;
        }
        for slot in seg.slots.iter().skip(skip) {
            page.push(seg.segment.ordinal(slot));
            if page.len() == count {
                return page;
            }
        }
        skip = 0;
    }
    assert_eq!(page.len(), count);
    page
}
