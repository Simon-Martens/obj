//! Multi-collection query execution, sorted merge, and streaming delivery on [`FileIndex`].
use std::{
    cmp::Ordering,
    ops::ControlFlow::{Break, Continue},
    sync::Arc,
    time::Instant,
};

use crate::{
    CancelToken, Error, Event, EvidenceOptions, ExecuteError, FileCollection, FileDelivery,
    FileIndex, FileLoader, FileQuerySummary, FileResult, IndexLoader, MatchEvidence, Path,
    PathStep, Query, RawFallbackResult, RawQueryOptions, Record, Sort, Target, Value,
    ingestion::{FailureKind, FileHit, scan::compare_key_slices},
    model::ScalarKey,
    storage::field::FieldIndex,
};

use super::{
    collation::CompiledSort,
    pager::page_bounds,
    pipeline, plan,
    relation_cache::{FieldExtractor, relation_prefix},
    request::{self, FileQueryConfig},
};

/// One structured hit delivered from a multi-collection query, tagged with its collection name.
pub struct MultiFileResult<'a, 'b> {
    pub collection: &'a str,
    pub result: FileResult<'a, 'b>,
}

/// One raw fallback hit delivered from a multi-collection query, tagged with its collection name.
pub struct MultiRawFallbackResult<'a, 'b> {
    pub collection: &'a str,
    pub result: RawFallbackResult<'a, 'b>,
}

/// Per-collection counts, timing, and I/O within a [`MultiQuerySummary`].
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize)]
pub struct CollectionQueryStats {
    pub collection: String,
    pub total: u64,
    pub emitted: u64,
    pub raw_total: u64,
    pub raw_emitted: u64,
    pub complete: bool,
    pub elapsed_ns: u128,
    pub candidates_scanned: u64,
    pub scan_files_opened: u64,
    pub delivery_files_opened: u64,
    pub payload_bytes_reused: u64,
    pub payload_bytes_read: u64,
}

impl CollectionQueryStats {
    fn from_summary(collection: &str, summary: &FileQuerySummary, keep_emitted: bool) -> Self {
        Self {
            collection: collection.to_owned(),
            total: summary.total,
            emitted: if keep_emitted { summary.emitted } else { 0 },
            raw_total: summary.raw_total,
            raw_emitted: if keep_emitted { summary.raw_emitted } else { 0 },
            complete: summary.complete,
            elapsed_ns: summary.elapsed_ns,
            candidates_scanned: summary.candidates_scanned,
            scan_files_opened: summary.scan_files_opened,
            delivery_files_opened: summary.delivery_files_opened,
            payload_bytes_reused: summary.payload_bytes_reused,
            payload_bytes_read: summary.payload_bytes_read,
        }
    }
}

/// Aggregated counts, timing, and I/O telemetry for a multi-collection query.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize)]
pub struct MultiQuerySummary {
    pub total: u64,
    pub emitted: u64,
    pub raw_total: u64,
    pub raw_emitted: u64,
    pub complete: bool,
    pub elapsed_ns: u128,
    pub first_hit_ns: Option<u128>,
    pub candidates_scanned: u64,
    pub scan_files_opened: u64,
    pub delivery_files_opened: u64,
    pub payload_bytes_reused: u64,
    pub payload_bytes_read: u64,
    pub per_collection: Vec<CollectionQueryStats>,
}

impl MultiQuerySummary {
    fn from_single(collection: &str, summary: FileQuerySummary) -> Self {
        Self {
            total: summary.total,
            emitted: summary.emitted,
            raw_total: summary.raw_total,
            raw_emitted: summary.raw_emitted,
            complete: summary.complete,
            elapsed_ns: summary.elapsed_ns,
            first_hit_ns: summary.first_hit_ns,
            candidates_scanned: summary.candidates_scanned,
            scan_files_opened: summary.scan_files_opened,
            delivery_files_opened: summary.delivery_files_opened,
            payload_bytes_reused: summary.payload_bytes_reused,
            payload_bytes_read: summary.payload_bytes_read,
            per_collection: vec![CollectionQueryStats::from_summary(
                collection, &summary, true,
            )],
        }
    }

    fn add_io(&mut self, summary: &FileQuerySummary) {
        self.candidates_scanned += summary.candidates_scanned;
        self.scan_files_opened += summary.scan_files_opened;
        self.delivery_files_opened += summary.delivery_files_opened;
        self.payload_bytes_reused += summary.payload_bytes_reused;
        self.payload_bytes_read += summary.payload_bytes_read;
    }

    fn add_collection_io(&mut self, index: usize, summary: &FileQuerySummary) {
        self.add_io(summary);
        let col = &mut self.per_collection[index];
        col.candidates_scanned += summary.candidates_scanned;
        col.scan_files_opened += summary.scan_files_opened;
        col.delivery_files_opened += summary.delivery_files_opened;
        col.payload_bytes_reused += summary.payload_bytes_reused;
        col.payload_bytes_read += summary.payload_bytes_read;
    }

    fn add_collection(&mut self, collection: &str, summary: &FileQuerySummary, keep_emitted: bool) {
        self.total += summary.total;
        self.raw_total += summary.raw_total;
        self.complete &= summary.complete;
        self.add_io(summary);
        self.per_collection.push(CollectionQueryStats::from_summary(
            collection,
            summary,
            keep_emitted,
        ));
    }

    fn assert_per_collection_totals(&self) {
        assert_eq!(
            self.per_collection.iter().map(|c| c.total).sum::<u64>(),
            self.total
        );
        assert_eq!(
            self.per_collection.iter().map(|c| c.emitted).sum::<u64>(),
            self.emitted
        );
        assert_eq!(
            self.per_collection.iter().map(|c| c.raw_total).sum::<u64>(),
            self.raw_total
        );
        assert_eq!(
            self.per_collection
                .iter()
                .map(|c| c.raw_emitted)
                .sum::<u64>(),
            self.raw_emitted
        );
        assert_eq!(
            self.per_collection
                .iter()
                .map(|c| c.candidates_scanned)
                .sum::<u64>(),
            self.candidates_scanned
        );
        assert_eq!(
            self.per_collection
                .iter()
                .map(|c| c.scan_files_opened)
                .sum::<u64>(),
            self.scan_files_opened
        );
        assert_eq!(
            self.per_collection
                .iter()
                .map(|c| c.delivery_files_opened)
                .sum::<u64>(),
            self.delivery_files_opened
        );
        assert_eq!(
            self.per_collection
                .iter()
                .map(|c| c.payload_bytes_reused)
                .sum::<u64>(),
            self.payload_bytes_reused
        );
        assert_eq!(
            self.per_collection
                .iter()
                .map(|c| c.payload_bytes_read)
                .sum::<u64>(),
            self.payload_bytes_read
        );
    }
}

/// Fluent query runner across one or more named collections inside a [`FileIndex`].
pub struct MultiIndexQuery<'idx, 'n, L: IndexLoader> {
    index: &'idx FileIndex<L>,
    collections: &'n [&'n str],
    config: FileQueryConfig,
}

impl<L: IndexLoader> FileIndex<L> {
    /// Start a fluent query across one or more named collections in deterministic order.
    /// Defaults to [`FileDelivery::Locator`].
    pub fn query_many<'idx, 'n>(
        &'idx self,
        collections: &'n [&'n str],
        query: impl Into<Arc<Query<'static>>>,
    ) -> MultiIndexQuery<'idx, 'n, L> {
        MultiIndexQuery {
            index: self,
            collections,
            config: FileQueryConfig::new(query),
        }
    }

    /// Parse a query string and start a fluent query across one or more named collections.
    pub fn parse_query_many<'idx, 'n>(
        &'idx self,
        collections: &'n [&'n str],
        input: &str,
    ) -> Result<MultiIndexQuery<'idx, 'n, L>, Error> {
        Ok(self.query_many(collections, Query::parse(input)?))
    }
}

impl<'idx, L: IndexLoader> MultiIndexQuery<'idx, '_, L> {
    /// Set the number of matching records to skip.
    pub fn offset(mut self, offset: u64) -> Self {
        self.config.set_offset(offset);
        self
    }

    /// Cap the number of records emitted in the page.
    pub fn limit(mut self, limit: u64) -> Self {
        self.config.set_limit(Some(limit));
        self
    }

    /// Set or clear the page limit.
    pub fn limit_opt(mut self, limit: Option<u64>) -> Self {
        self.config.set_limit(limit);
        self
    }

    /// Attach bounded match evidence to each emitted hit.
    pub fn evidence(mut self, options: EvidenceOptions) -> Self {
        self.config.set_evidence(Some(options));
        self
    }

    /// Optionally attach match evidence to each emitted hit.
    pub fn evidence_opt(mut self, options: Option<EvidenceOptions>) -> Self {
        self.config.set_evidence(options);
        self
    }

    /// Attach a cooperative cancellation token.
    pub fn cancel(mut self, cancel: &CancelToken) -> Self {
        self.config.set_cancel(cancel);
        self
    }

    /// Attach a compiled schema to the query.
    pub fn schema(self, schema: Arc<crate::CompiledSchema>, options: crate::SchemaOptions) -> Self {
        self.schema_opt(Some((schema, options)))
    }
    /// Set or clear runtime validation.
    pub fn schema_opt(
        mut self,
        schema: Option<(Arc<crate::CompiledSchema>, crate::SchemaOptions)>,
    ) -> Self {
        self.config.schemas = None;
        self.config.schema =
            schema.map(|(schema, options)| super::request::SchemaRequest { schema, options });
        self
    }
    /// Apply the named schemas to their respective collections.
    pub fn schemas(
        mut self,
        schemas: std::collections::BTreeMap<String, Arc<crate::CompiledSchema>>,
        options: crate::SchemaOptions,
    ) -> Self {
        self.config.schema = None;
        self.config.schemas = Some(Arc::new(
            schemas
                .into_iter()
                .map(|(name, schema)| {
                    (
                        name,
                        super::request::SchemaRequest {
                            schema,
                            options: options.clone(),
                        },
                    )
                })
                .collect(),
        ));
        self
    }
    /// Select which payloads to deliver.
    pub fn delivery(mut self, delivery: FileDelivery) -> Self {
        self.config.set_delivery(delivery);
        self
    }

    /// Include a separately paginated raw fallback section.
    pub fn raw(mut self, options: RawQueryOptions) -> Self {
        self.config.set_raw(Some(options));
        self
    }

    /// Set or disable raw fallback delivery.
    pub fn raw_opt(mut self, options: Option<RawQueryOptions>) -> Self {
        self.config.set_raw(options);
        self
    }

    /// Stream structured and raw hits to fallible callbacks.
    pub async fn try_for_each_with_raw<E>(
        self,
        emit: impl for<'b> FnMut(MultiFileResult<'idx, 'b>) -> Result<(), E>,
        emit_raw: impl for<'b> FnMut(MultiRawFallbackResult<'idx, 'b>) -> Result<(), E>,
    ) -> Result<MultiQuerySummary, ExecuteError<E>> {
        execute_many(self.index, self.collections, self.config, emit, emit_raw).await
    }

    /// Stream structured hits to fallible callbacks.
    pub async fn try_for_each<E>(
        self,
        emit: impl for<'b> FnMut(MultiFileResult<'idx, 'b>) -> Result<(), E>,
    ) -> Result<MultiQuerySummary, ExecuteError<E>> {
        self.try_for_each_with_raw(emit, |_| Ok(())).await
    }

    /// Stream structured and raw hits to infallible callbacks.
    pub async fn for_each_with_raw(
        self,
        mut emit: impl for<'b> FnMut(MultiFileResult<'idx, 'b>),
        mut emit_raw: impl for<'b> FnMut(MultiRawFallbackResult<'idx, 'b>),
    ) -> Result<MultiQuerySummary, Error> {
        request::unwrap_infallible(
            self.try_for_each_with_raw(
                |hit| {
                    emit(hit);
                    Ok(())
                },
                |hit| {
                    emit_raw(hit);
                    Ok(())
                },
            )
            .await,
        )
    }

    /// Stream structured hits to infallible callbacks.
    pub async fn for_each(
        self,
        emit: impl for<'b> FnMut(MultiFileResult<'idx, 'b>),
    ) -> Result<MultiQuerySummary, Error> {
        self.for_each_with_raw(emit, |_| {}).await
    }

    /// Explain the access and sort plan for each targeted collection in order.
    pub fn explain(&self) -> Result<Vec<(String, crate::diagnostics::Explanation)>, Error> {
        let mut plans = Vec::with_capacity(self.collections.len());
        for &name in self.collections {
            plans.push((
                name.to_owned(),
                self.index.explain(name, &self.config.query)?,
            ));
        }
        assert_eq!(plans.len(), self.collections.len());
        Ok(plans)
    }

    /// Stream matching hits across all targeted collections directly to JSON without `Value`.
    pub async fn export_json<W: std::io::Write>(
        self,
        options: &crate::JsonExportOptions,
        writer: &mut W,
    ) -> Result<MultiQuerySummary, ExecuteError<crate::JsonExportError>> {
        let include_meta =
            options.include_metadata || options.evidence.is_some() || options.locator_only;
        let delivery = if options.locator_only {
            FileDelivery::Locator
        } else {
            FileDelivery::Record
        };
        let mut stream = crate::JsonStreamWriter::new(writer, options.format, options.relations);
        let summary = self
            .delivery(delivery)
            .evidence_opt(options.evidence)
            .try_for_each(|hit| {
                stream.write_file_result(Some(hit.collection), &hit.result, include_meta)
            })
            .await?;
        stream.finish().map_err(ExecuteError::Callback)?;
        Ok(summary)
    }

    /// Count all structured matches across the selected collections.
    pub async fn count(mut self) -> Result<u64, Error> {
        self.config = self.config.into_count_only();
        let summary = self.for_each(|_| {}).await?;
        assert_eq!(summary.emitted, 0);
        Ok(summary.total)
    }
}

/// Resolved target collection in a multi-collection query.
struct TargetCollection<'idx, L: IndexLoader> {
    name: &'idx str,
    col: &'idx FileCollection<L>,
    has_relations: bool,
}

async fn execute_many<'idx, L: IndexLoader, E>(
    index: &'idx FileIndex<L>,
    names: &[&str],
    mut config: FileQueryConfig,
    mut emit: impl for<'b> FnMut(MultiFileResult<'idx, 'b>) -> Result<(), E>,
    mut emit_raw: impl for<'b> FnMut(MultiRawFallbackResult<'idx, 'b>) -> Result<(), E>,
) -> Result<MultiQuerySummary, ExecuteError<E>> {
    config.cancel.check()?;
    if names.is_empty() {
        return Ok(MultiQuerySummary {
            complete: true,
            ..Default::default()
        });
    }
    let mut targets = Vec::with_capacity(names.len());
    for &name in names {
        let id = index
            .collection_id(name)
            .ok_or(Error::InvalidPredicate("collection is not loaded"))?;
        let canonical = index
            .collection_name(id)
            .ok_or(Error::InvalidPredicate("collection is not loaded"))?;
        let (col, has_relations) = index.query_source(canonical)?;
        targets.push(TargetCollection {
            name: canonical,
            col,
            has_relations,
        });
    }
    for target in &targets {
        if let Some(req) = config.schema_for(target.name) {
            target.col.schema_execution(req, Some(index))?;
        }
    }
    if let [only] = targets.as_slice() {
        let name = only.name;
        if let Some(map) = config.schemas.take() {
            config.schema = map.get(name).cloned();
        }
        let summary = pipeline::execute_indexed(
            index,
            name,
            config,
            |result| {
                emit(MultiFileResult {
                    collection: name,
                    result,
                })
            },
            |result| {
                emit_raw(MultiRawFallbackResult {
                    collection: name,
                    result,
                })
            },
        )
        .await?;
        return Ok(MultiQuerySummary::from_single(name, summary));
    }

    // Freeze clock once so relative temporal bounds see one instant across all collections.
    Arc::make_mut(&mut config.query).now_utc_ns = Some(plan::clock(&config.query));
    if config.query.sort.is_empty() {
        execute_unsorted(index, &targets, config, emit, emit_raw).await
    } else {
        execute_sorted(index, &targets, config, emit, emit_raw).await
    }
}

async fn execute_unsorted<'idx, L: IndexLoader, E>(
    index: &'idx FileIndex<L>,
    targets: &[TargetCollection<'idx, L>],
    config: FileQueryConfig,
    mut emit: impl for<'b> FnMut(MultiFileResult<'idx, 'b>) -> Result<(), E>,
    mut emit_raw: impl for<'b> FnMut(MultiRawFallbackResult<'idx, 'b>) -> Result<(), E>,
) -> Result<MultiQuerySummary, ExecuteError<E>> {
    let started = Instant::now();
    let mut summary = MultiQuerySummary {
        complete: true,
        ..Default::default()
    };
    let mut remaining_query = (*config.query).clone();
    let mut remaining_raw = config.raw;

    for target in targets {
        config.cancel.check()?;
        let before = started.elapsed().as_nanos();
        let sub_cfg = FileQueryConfig {
            schema: config
                .schemas
                .as_ref()
                .map_or_else(|| config.schema.clone(), |m| m.get(target.name).cloned()),
            schemas: None,
            query: Arc::new(remaining_query.clone()),
            delivery: config.delivery,
            evidence: config.evidence,
            raw: remaining_raw.clone(),
            cancel: config.cancel.clone(),
        };
        let name = target.name;
        let s = pipeline::execute_indexed(
            index,
            name,
            sub_cfg,
            |result| {
                emit(MultiFileResult {
                    collection: name,
                    result,
                })
            },
            |result| {
                emit_raw(MultiRawFallbackResult {
                    collection: name,
                    result,
                })
            },
        )
        .await?;
        if let Some(first) = s.first_hit_ns {
            summary.first_hit_ns.get_or_insert(before + first);
        }
        summary.add_collection(name, &s, true);
        summary.emitted += s.emitted;
        summary.raw_emitted += s.raw_emitted;
        remaining_query.offset = remaining_query.offset.saturating_sub(s.total);
        if let Some(limit) = remaining_query.limit.as_mut() {
            *limit = limit.saturating_sub(s.emitted);
        }
        if let Some(raw) = remaining_raw.as_mut() {
            raw.offset = raw.offset.saturating_sub(s.raw_total);
            if let Some(limit) = raw.limit.as_mut() {
                *limit = limit.saturating_sub(s.raw_emitted);
            }
        }
    }
    summary.elapsed_ns = started.elapsed().as_nanos();
    summary.assert_per_collection_totals();
    Ok(summary)
}

/// Borrowed catalog hit retained during global sorted merge before final delivery.
struct LightHit<'idx> {
    validation: Option<crate::ValidationResult>,
    collection: usize,
    hit: FileHit<'idx>,
    evidence: Option<MatchEvidence>,
    error: Option<&'idx str>,
    kind: Option<FailureKind>,
}

/// Sort keys and deterministic `(collection_index, ordinal)` tie-breakers.
struct RankedHit<'idx> {
    keys: Vec<Option<ScalarKey>>,
    collection: usize,
    ordinal: u64,
    item: LightHit<'idx>,
}

/// Deferred relation hop encountered while extracting a sort key from one candidate.
struct PendingHop {
    candidate: usize,
    key: usize,
    relation: Value,
    tail_start: usize,
}

/// Per-sort extraction strategy for one collection's forward-column fast path.
enum ForwardPlan<'idx> {
    Metadata(crate::MetadataField),
    LocalField(&'idx FieldIndex),
    RelationHop {
        field: &'idx FieldIndex,
        tail_start: usize,
    },
}

fn plan_forward_sorts<'idx, L: IndexLoader>(
    col: &'idx FileCollection<L>,
    sorts: &[Sort],
) -> Option<Vec<ForwardPlan<'idx>>> {
    let mut plans = Vec::with_capacity(sorts.len());
    for sort in sorts {
        match &sort.path {
            Target::Metadata(f) => plans.push(ForwardPlan::Metadata(*f)),
            Target::Data(path) => {
                if path.0.iter().any(|s| !matches!(s, PathStep::Key(_))) {
                    return None;
                }
                if let Some(len) = relation_prefix(col, &path.0) {
                    let field = col.pure_relation_field(&Path(path.0[..len].to_vec()))?;
                    plans.push(ForwardPlan::RelationHop {
                        field,
                        tail_start: len,
                    });
                } else {
                    plans.push(ForwardPlan::LocalField(col.sort_field_index(path)?));
                }
            }
        }
    }
    Some(plans)
}

/// Result of walking one sort path on a decoded record before async relation resolution.
enum ExtractedKey {
    Missing,
    Key(ScalarKey),
    Hop(Value, usize),
}

/// Walk `steps` on a decoded record, returning either a scalar/container key or a relation hop.
fn extract_record_sort_key(
    row: &dyn Record,
    steps: &[PathStep],
    depth: usize,
) -> Result<ExtractedKey, Error> {
    let Some((step, rest)) = steps.split_first() else {
        return Ok(ExtractedKey::Key(ScalarKey::sort_key(row)?));
    };
    let mut out = ExtractedKey::Missing;
    let mut index = 0u64;
    row.read(&mut |event| {
        let child = match (event, step) {
            (Event::Relation { collection, id }, _) => {
                out = ExtractedKey::Hop(
                    Value::Relation {
                        collection: collection.to_owned().into(),
                        id: id.to_owned().into(),
                    },
                    depth,
                );
                return Ok(Break(()));
            }
            (Event::Field(name, child), PathStep::Key(key)) if name == key => child,
            (Event::Array | Event::Element(_), PathStep::Key(_)) => return Ok(Break(())),
            (Event::Element(child), PathStep::Index(target)) => {
                if index == u64::from(*target) {
                    child
                } else {
                    index += 1;
                    return Ok(Continue(()));
                }
            }
            (_, PathStep::Each) => return Err(Error::WildcardSort),
            _ => return Ok(Continue(())),
        };
        out = extract_record_sort_key(child, rest, depth + 1)?;
        Ok(Break(()))
    })?;
    Ok(out)
}

async fn execute_sorted<'idx, L: IndexLoader, E>(
    index: &'idx FileIndex<L>,
    targets: &[TargetCollection<'idx, L>],
    config: FileQueryConfig,
    mut emit: impl for<'b> FnMut(MultiFileResult<'idx, 'b>) -> Result<(), E>,
    mut emit_raw: impl for<'b> FnMut(MultiRawFallbackResult<'idx, 'b>) -> Result<(), E>,
) -> Result<MultiQuerySummary, ExecuteError<E>> {
    let started = Instant::now();
    let compiled = super::sort::validate(&config.query.sort)?;
    let query = &config.query;
    let sub_query = Arc::new(Query {
        offset: 0,
        limit: query.limit.map(|lim| query.offset.saturating_add(lim)),
        ..(**query).clone()
    });
    let sub_raw_base = config.raw.as_ref().map(|r| RawQueryOptions {
        offset: 0,
        limit: r.limit.map(|lim| r.offset.saturating_add(lim)),
        evidence: None,
    });

    let mut summary = MultiQuerySummary {
        complete: true,
        ..Default::default()
    };
    let mut struct_candidates: Vec<RankedHit<'idx>> = Vec::new();
    let mut raw_candidates: Vec<RankedHit<'idx>> = Vec::new();
    let mut extractor = index.field_extractor();

    for (ci, target) in targets.iter().enumerate() {
        config.cancel.check()?;
        let col = target.col;
        let has_rel_filter = target.has_relations && index.relation_filters(col, query)?;
        let sub_evidence = has_rel_filter.then_some(config.evidence).flatten();
        let sub_raw = sub_raw_base.as_ref().map(|base| {
            let mut r = base.clone();
            if has_rel_filter {
                r.evidence = config.raw.as_ref().and_then(|orig| orig.evidence);
            }
            r
        });
        let forward_plans = plan_forward_sorts(col, &query.sort);
        let sub_delivery = if sub_query.limit == Some(0) || forward_plans.is_some() {
            FileDelivery::Locator
        } else {
            FileDelivery::Record
        };
        let meta = col.metadata_context();
        let mut pending_hops: Vec<PendingHop> = Vec::new();
        let mut scratch = Vec::new();
        let schema = config.schema_for(target.name);
        let sub_cfg = FileQueryConfig {
            schema: schema
                .filter(|r| r.options.mode != crate::SchemaMode::Annotate)
                .cloned(),
            schemas: None,
            query: sub_query.clone(),
            delivery: sub_delivery,
            evidence: sub_evidence,
            raw: sub_raw,
            cancel: config.cancel.clone(),
        };
        let s = pipeline::execute_indexed(
            index,
            target.name,
            sub_cfg,
            |res| {
                let candidate = struct_candidates.len();
                let keys = if let Some(plans) = &forward_plans {
                    extract_forward_keys(
                        plans,
                        &meta,
                        &res.hit,
                        candidate,
                        &mut pending_hops,
                        &mut scratch,
                    )?
                } else {
                    extract_decoded_keys(
                        &query.sort,
                        &meta,
                        &res.hit,
                        res.record,
                        candidate,
                        &mut pending_hops,
                    )?
                };
                struct_candidates.push(RankedHit {
                    keys,
                    collection: ci,
                    ordinal: res.hit.ordinal,
                    item: LightHit {
                        collection: ci,
                        hit: res.hit,
                        evidence: res.evidence,
                        validation: res.validation,
                        error: None,
                        kind: None,
                    },
                });
                Ok::<_, Error>(())
            },
            |res| {
                let keys = extract_raw_keys(&query.sort, &meta, &res.hit)?;
                raw_candidates.push(RankedHit {
                    keys,
                    collection: ci,
                    ordinal: res.hit.ordinal,
                    item: LightHit {
                        collection: ci,
                        hit: res.hit,
                        evidence: res.evidence,
                        validation: None,
                        error: res.error,
                        kind: res.failure_kind,
                    },
                });
                Ok::<_, Error>(())
            },
        )
        .await
        .map_err(|e| match e {
            ExecuteError::Query(err) | ExecuteError::Callback(err) => ExecuteError::Query(err),
        })?;
        summary.add_collection(target.name, &s, false);
        let hop_scanned_before = extractor.candidates_scanned();
        let hop_opened_before = extractor.files_opened();
        resolve_pending_hops(
            &mut extractor,
            &query.sort,
            pending_hops,
            &mut struct_candidates,
            &config.cancel,
        )
        .await?;
        let hop_scanned = extractor.candidates_scanned() - hop_scanned_before;
        let hop_opened = extractor.files_opened() - hop_opened_before;
        summary.candidates_scanned += hop_scanned;
        summary.scan_files_opened += hop_opened;
        summary.per_collection[ci].candidates_scanned += hop_scanned;
        summary.per_collection[ci].scan_files_opened += hop_opened;
    }

    let cmp = |a: &RankedHit<'_>, b: &RankedHit<'_>| {
        compare_key_slices(&a.keys, &b.keys, &compiled)
            .then_with(|| a.collection.cmp(&b.collection))
            .then_with(|| a.ordinal.cmp(&b.ordinal))
    };
    super::pager::sort_cancellable_by(&config.cancel, &mut struct_candidates, cmp)?;
    super::pager::sort_cancellable_by(&config.cancel, &mut raw_candidates, cmp)?;
    validate_tied_keys(&struct_candidates, query, &compiled, &config.cancel)?;

    let struct_bounds = page_bounds(struct_candidates.len() as u64, query.offset, query.limit);
    let mut struct_page: Vec<LightHit<'idx>> = struct_candidates
        .into_iter()
        .skip(struct_bounds.start)
        .take(struct_bounds.count)
        .map(|r| r.item)
        .collect();

    let mut raw_page: Vec<LightHit<'idx>> = if let Some(raw_opts) = config.raw.as_ref() {
        let raw_bounds = page_bounds(raw_candidates.len() as u64, raw_opts.offset, raw_opts.limit);
        raw_candidates
            .into_iter()
            .skip(raw_bounds.start)
            .take(raw_bounds.count)
            .map(|r| r.item)
            .collect()
    } else {
        Vec::new()
    };

    attach_deferred_evidence(
        targets,
        query,
        &mut struct_page,
        &mut raw_page,
        config.evidence,
        config.raw.as_ref().and_then(|r| r.evidence),
        &config.cancel,
        &mut summary,
    )
    .await?;

    let mut annotations = Vec::new();
    if config.schemas.is_some() || config.schema.is_some() {
        for (ci, target) in targets.iter().enumerate() {
            let req = config
                .schema_for(target.name)
                .filter(|r| r.options.mode == crate::SchemaMode::Annotate);
            let mut execution = None;
            if let Some(req) = req
                && struct_page.iter().any(|e| e.collection == ci)
            {
                let ex = index
                    .prepare_annotation(target.name, req, query, &config.cancel)
                    .await?;
                summary.scan_files_opened += ex.summary.files_opened;
                summary.candidates_scanned += ex.summary.candidates_scanned;
                summary.per_collection[ci].scan_files_opened += ex.summary.files_opened;
                summary.per_collection[ci].candidates_scanned += ex.summary.candidates_scanned;
                execution = Some(ex);
            }
            annotations.push(execution);
        }
    }
    for entry in struct_page {
        config.cancel.check()?;
        let target = &targets[entry.collection];
        let name = target.name;
        let mut annotation = annotations
            .get_mut(entry.collection)
            .and_then(Option::as_mut);
        let delivery = super::pipeline::schema_delivery(config.delivery, annotation.as_deref());
        let (bytes, opened) = deliver_single_hit(
            target.col,
            entry.hit,
            entry.evidence,
            entry.validation,
            delivery,
            |mut result| {
                if let Some(ex) = annotation.as_mut() {
                    result.validation = Some(ex.inspect(
                        result.hit.handle.segment,
                        result.hit.handle.slot,
                        result.record,
                    )?);
                    if !config.delivery.needs_record() {
                        result.record = None;
                    }
                }
                emit(MultiFileResult {
                    collection: name,
                    result,
                })
                .map_err(ExecuteError::Callback)
            },
        )
        .await
        .map_err(|e| match e {
            ExecuteError::Query(e) => ExecuteError::Query(e),
            ExecuteError::Callback(e) => e,
        })?;
        summary.payload_bytes_read += bytes;
        summary.delivery_files_opened += u64::from(opened);
        summary.emitted += 1;
        let col_stats = &mut summary.per_collection[entry.collection];
        col_stats.payload_bytes_read += bytes;
        col_stats.delivery_files_opened += u64::from(opened);
        col_stats.emitted += 1;
        summary
            .first_hit_ns
            .get_or_insert_with(|| started.elapsed().as_nanos());
    }

    for entry in raw_page {
        config.cancel.check()?;
        let col_index = entry.collection;
        let target = &targets[col_index];
        let name = target.name;
        let (bytes, opened) =
            deliver_single_raw_hit(target.col, entry, config.delivery, |result| {
                emit_raw(MultiRawFallbackResult {
                    collection: name,
                    result,
                })
            })
            .await?;
        summary.payload_bytes_read += bytes;
        summary.delivery_files_opened += u64::from(opened);
        summary.raw_emitted += 1;
        let col_stats = &mut summary.per_collection[col_index];
        col_stats.payload_bytes_read += bytes;
        col_stats.delivery_files_opened += u64::from(opened);
        col_stats.raw_emitted += 1;
        summary
            .first_hit_ns
            .get_or_insert_with(|| started.elapsed().as_nanos());
    }

    summary.elapsed_ns = started.elapsed().as_nanos();
    summary.assert_per_collection_totals();
    Ok(summary)
}

fn extract_forward_keys(
    plans: &[ForwardPlan<'_>],
    meta: &super::metadata::Metadata,
    hit: &FileHit<'_>,
    candidate: usize,
    pending_hops: &mut Vec<PendingHop>,
    scratch: &mut Vec<ScalarKey>,
) -> Result<Vec<Option<ScalarKey>>, Error> {
    let h = hit.handle;
    let mut keys = Vec::with_capacity(plans.len());
    for (key_idx, plan) in plans.iter().enumerate() {
        let key = match plan {
            ForwardPlan::Metadata(f) => meta.key(*f, hit)?,
            ForwardPlan::LocalField(field) => field.forward_merge_sort_key(
                h.segment,
                h.slot,
                hit.ordinal,
                key_idx == 0,
                scratch,
            )?,
            ForwardPlan::RelationHop { field, tail_start } => {
                if let Some((collection, id)) =
                    field.forward_relation_hop(h.segment, h.slot, scratch)?
                {
                    pending_hops.push(PendingHop {
                        candidate,
                        key: key_idx,
                        relation: Value::Relation {
                            collection: collection.to_owned().into(),
                            id: id.to_owned().into(),
                        },
                        tail_start: *tail_start,
                    });
                }
                None
            }
        };
        keys.push(key);
    }
    Ok(keys)
}

fn extract_decoded_keys(
    sorts: &[Sort],
    meta: &super::metadata::Metadata,
    hit: &FileHit<'_>,
    row: Option<&dyn Record>,
    candidate: usize,
    pending_hops: &mut Vec<PendingHop>,
) -> Result<Vec<Option<ScalarKey>>, Error> {
    let mut keys = Vec::with_capacity(sorts.len());
    for (key_idx, sort) in sorts.iter().enumerate() {
        let key = match &sort.path {
            Target::Metadata(f) => meta.key(*f, hit)?,
            Target::Data(path) => match row {
                Some(row) => match extract_record_sort_key(row, &path.0, 0)? {
                    ExtractedKey::Missing => None,
                    ExtractedKey::Key(key) => Some(key),
                    ExtractedKey::Hop(relation, tail_start) => {
                        pending_hops.push(PendingHop {
                            candidate,
                            key: key_idx,
                            relation,
                            tail_start,
                        });
                        None
                    }
                },
                None => None,
            },
        };
        keys.push(key);
    }
    Ok(keys)
}

fn extract_raw_keys(
    sorts: &[Sort],
    meta: &super::metadata::Metadata,
    hit: &FileHit<'_>,
) -> Result<Vec<Option<ScalarKey>>, Error> {
    sorts
        .iter()
        .map(|sort| match &sort.path {
            Target::Metadata(f) => meta.key(*f, hit),
            Target::Data(_) => Ok(None),
        })
        .collect()
}

async fn resolve_pending_hops<L: IndexLoader>(
    extractor: &mut FieldExtractor<'_, L>,
    sorts: &[Sort],
    hops: Vec<PendingHop>,
    candidates: &mut [RankedHit<'_>],
    cancel: &CancelToken,
) -> Result<(), Error> {
    for hop in hops {
        let path = sorts[hop.key].path.data().expect("relation sort path");
        let resolved = extractor
            .resolve_projected(&hop.relation, &path.0[hop.tail_start..], cancel)
            .await?;
        candidates[hop.candidate].keys[hop.key] = match resolved {
            Some(v) => Some(ScalarKey::sort_key(&v)?),
            None => None,
        };
    }
    Ok(())
}

fn validate_tied_keys(
    ranked: &[RankedHit<'_>],
    query: &Query<'_>,
    compiled: &[CompiledSort],
    cancel: &CancelToken,
) -> Result<(), Error> {
    if query.sort.len() <= 1 {
        return Ok(());
    }
    let bounds = page_bounds(ranked.len() as u64, query.offset, query.limit);
    let start = bounds.start;
    let page_end = bounds.end();
    let mut group_start = 0;
    for group in ranked.chunk_by(|a, b| {
        compare_key_slices(&a.keys[..1], &b.keys[..1], &compiled[..1]) == Ordering::Equal
    }) {
        let group_end = group_start + group.len();
        if group_start < page_end && group_end > start && group.len() > 1 {
            for (i, row) in group.iter().enumerate() {
                cancel.check_stride(i)?;
                if row
                    .keys
                    .iter()
                    .skip(1)
                    .any(|key| key.as_ref().is_some_and(ScalarKey::is_container))
                {
                    return Err(Error::ContainerSortKey {
                        ordinal: row.ordinal,
                    });
                }
            }
        }
        group_start = group_end;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn attach_deferred_evidence<'a, L: IndexLoader>(
    targets: &[TargetCollection<'_, L>],
    query: &Query<'static>,
    hits: &mut [LightHit<'a>],
    raw: &mut [LightHit<'a>],
    struct_opts: Option<EvidenceOptions>,
    raw_opts: Option<EvidenceOptions>,
    cancel: &CancelToken,
    summary: &mut MultiQuerySummary,
) -> Result<(), Error> {
    if struct_opts.is_none() && raw_opts.is_none() {
        return Ok(());
    }
    for (ci, target) in targets.iter().enumerate() {
        for (page, opts) in [(&mut *hits, struct_opts), (&mut *raw, raw_opts)] {
            let Some(opts) = opts else { continue };
            let (handles, mut slots): (Vec<_>, Vec<_>) = page
                .iter_mut()
                .filter(|h| h.collection == ci && h.evidence.is_none())
                .map(|h| (h.hit.handle, &mut h.evidence))
                .unzip();
            if handles.is_empty() {
                continue;
            }
            let mut iter = slots.iter_mut();
            let s = target
                .col
                .collect_page_evidence(query, &handles, opts, cancel, |e| {
                    **iter.next().expect("one result per handle") = Some(e);
                    Ok::<_, Error>(())
                })
                .await
                .map_err(|e| match e {
                    ExecuteError::Query(err) | ExecuteError::Callback(err) => err,
                })?;
            summary.add_collection_io(ci, &s);
        }
    }
    Ok(())
}

async fn deliver_single_hit<'a, L: FileLoader, E>(
    col: &'a FileCollection<L>,
    hit: FileHit<'a>,
    mut evidence: Option<MatchEvidence>,
    mut validation: Option<crate::ValidationResult>,
    delivery: FileDelivery,
    mut emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
) -> Result<(u64, bool), ExecuteError<E>> {
    if !delivery.needs_bytes() {
        emit(FileResult {
            validation: validation.take(),
            hit,
            evidence,
            payload: None,
            record: None,
        })
        .map_err(ExecuteError::Callback)?;
        return Ok((0, false));
    }
    let (bytes, opened) = col.load_raw_bytes_with_io(hit.handle).await?;
    let payload = delivery.exposes_bytes().then_some(bytes.as_slice());
    if !delivery.needs_record() {
        emit(FileResult {
            validation: validation.take(),
            hit,
            evidence,
            payload,
            record: None,
        })
        .map_err(ExecuteError::Callback)?;
        return Ok((bytes.len() as u64, opened));
    }
    let mut callback_err: Option<E> = None;
    let mut emitted = false;
    let mut scratch = L::Scratch::default();
    let decoded = col
        .loader()
        .decode(hit.clone(), &bytes, &mut scratch, &mut |record| {
            if emitted {
                return Err(Error::Reader(
                    "loader decode emitted multiple records".into(),
                ));
            }
            emitted = true;
            match emit(FileResult {
                validation: validation.take(),
                hit: hit.clone(),
                evidence: evidence.take(),
                payload,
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
    decoded?;
    if !emitted {
        return Err(Error::Reader("loader decode emitted no record".into()).into());
    }
    Ok((bytes.len() as u64, opened))
}

async fn deliver_single_raw_hit<'a, L: FileLoader, E>(
    col: &'a FileCollection<L>,
    entry: LightHit<'a>,
    delivery: FileDelivery,
    mut emit: impl for<'b> FnMut(RawFallbackResult<'a, 'b>) -> Result<(), E>,
) -> Result<(u64, bool), ExecuteError<E>> {
    let (bytes, opened) = if delivery == FileDelivery::Locator {
        (None, false)
    } else {
        let (bytes, opened) = col.load_raw_bytes_with_io(entry.hit.handle).await?;
        (Some(bytes), opened)
    };
    emit(RawFallbackResult {
        hit: entry.hit,
        payload: bytes.as_deref(),
        error: entry.error,
        failure_kind: entry.kind,
        evidence: entry.evidence,
    })
    .map_err(ExecuteError::Callback)?;
    Ok((bytes.as_ref().map_or(0, |b| b.len() as u64), opened))
}

#[cfg(test)]
#[path = "multi.test.rs"]
mod tests;
