//! Concrete four-stage query execution pipeline for standalone and indexed file collections.
//!
//! Stages run strictly top-down without dynamic dispatch or boxed futures:
//! 1. **Prepare & Plan** — freeze clock, prepare evidence, resolve relations (indexed only), plan filter.
//! 2. **Filter & Partition** — evaluate segment bounds, strip raw fallback, scan unverified rows.
//! 3. **Rank & Paginate** — select local or relation-ordered structured page + raw page, complete
//!    deferred relation evidence if requested.
//! 4. **Deliver** — stream payloads, decoded records, and evidence with timing/I/O accounting.
use std::{sync::Arc, time::Instant};

use crate::{
    Error, ExecuteError, FileCollection, FileDelivery, FileIndex, FileLoader, FileQuerySummary,
    FileResult, IndexLoader, Query, RawFallbackResult,
};

use super::{
    evidence::PreparedEvidence,
    file_filter::ResolvedRelations,
    files::{DeliveryStage, ScannedSelection},
    plan,
    relation_cache::RelationRanker,
    request::FileQueryConfig,
};

/// Execute a standalone [`FileCollection`] query through the 4-stage pipeline.
pub(super) async fn execute_standalone<'a, L: FileLoader, E>(
    col: &'a FileCollection<L>,
    config: FileQueryConfig,
    emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    emit_raw: impl for<'b> FnMut(RawFallbackResult<'a, 'b>) -> Result<(), E>,
) -> Result<FileQuerySummary, ExecuteError<E>> {
    standalone_with_lookup(col, config, None, emit, emit_raw).await
}

async fn standalone_with_lookup<'a, L: FileLoader, E>(
    col: &'a FileCollection<L>,
    mut config: FileQueryConfig,
    lookup: Option<&dyn crate::schema::RelationLookup>,
    emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    emit_raw: impl for<'b> FnMut(RawFallbackResult<'a, 'b>) -> Result<(), E>,
) -> Result<FileQuerySummary, ExecuteError<E>> {
    config.cancel.check()?;
    let started = Instant::now();
    let raw_ev_opts = config.raw.as_ref().and_then(|r| r.evidence);
    freeze_evidence_clock(&mut config.query, config.evidence.or(raw_ev_opts));
    let mut validation = config
        .schema
        .as_ref()
        .map(|r| col.schema_execution(r, lookup))
        .transpose()?;
    let (prepared, raw_evidence) = prepare_evidence(&config.query, config.evidence, raw_ev_opts)?;
    let internal = evidence_delivery(config.delivery, prepared.as_ref());
    let bound = prepared.as_ref().or(raw_evidence.as_ref());
    let (route, filter) = col.section_filter(&config.query, bound, None, &config.cancel)?;

    let actual_delivery = schema_delivery(config.delivery, validation.as_ref());
    let internal = schema_delivery(internal, validation.as_ref());
    let selected = select(
        col,
        validation.as_mut(),
        &config,
        route,
        filter.clone(),
        internal,
        false,
    )
    .await?;
    let selection = local_page(col, selected, filter, config.raw.as_ref()).await?;
    let stage = DeliveryStage {
        started,
        delivery: actual_delivery,
        internal,
        prepared: prepared.as_ref(),
        raw_evidence: raw_evidence.as_ref(),
        relations: None,
        cancel: &config.cancel,
    };
    deliver(
        col,
        &stage,
        selection,
        validation,
        config.delivery,
        emit,
        emit_raw,
    )
    .await
}

/// Execute a named [`FileIndex`] query through the same 4-stage pipeline, resolving cross-collection
/// relations and relation-ordered sorting concretely when needed.
pub(super) async fn execute_indexed<'a, L: IndexLoader, E>(
    index: &'a FileIndex<L>,
    name: &str,
    mut config: FileQueryConfig,
    emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    emit_raw: impl for<'b> FnMut(RawFallbackResult<'a, 'b>) -> Result<(), E>,
) -> Result<FileQuerySummary, ExecuteError<E>> {
    config.cancel.check()?;
    let (col, has_relations) = index.query_source(name)?;
    if !has_relations || !index.relation_query(col, &config.query)? {
        return standalone_with_lookup(col, config, Some(index), emit, emit_raw).await;
    }

    let mut validation = config
        .schema
        .as_ref()
        .map(|r| col.schema_execution(r, Some(index)))
        .transpose()?;
    let started = Instant::now();
    Arc::make_mut(&mut config.query).now_utc_ns = Some(plan::clock(&config.query));
    let raw_ev_opts = config.raw.as_ref().and_then(|r| r.evidence);
    let with_evidence = config.evidence.is_some() || raw_ev_opts.is_some();
    let mut relations = index
        .resolve(col, &config.query, 0, with_evidence, &config.cancel)
        .await?;
    let related_sort = index.has_relation_sort(col, &config.query);

    let (prepared, raw_evidence) = prepare_evidence(&config.query, config.evidence, raw_ev_opts)?;
    let internal = evidence_delivery(
        config.delivery,
        prepared
            .as_ref()
            .filter(|p| !p.catalog_with_relations(&relations)),
    );
    let bound = prepared.as_ref().or(raw_evidence.as_ref());
    let (route, filter) =
        col.section_filter(&config.query, bound, Some(&relations), &config.cancel)?;

    let actual_delivery = schema_delivery(config.delivery, validation.as_ref());
    let internal = schema_delivery(internal, validation.as_ref());
    let selected = select(
        col,
        validation.as_mut(),
        &config,
        route,
        filter.clone(),
        internal,
        related_sort,
    )
    .await?;
    let selection = relation_page(
        RelationRanker { index, source: col },
        selected,
        filter,
        &config,
        &mut relations,
        related_sort,
        (prepared.is_some(), raw_evidence.is_some()),
    )
    .await?;
    let stage = DeliveryStage {
        started,
        delivery: actual_delivery,
        internal,
        prepared: prepared.as_ref(),
        raw_evidence: raw_evidence.as_ref(),
        relations: Some(&relations),
        cancel: &config.cancel,
    };
    deliver(
        col,
        &stage,
        selection,
        validation,
        config.delivery,
        emit,
        emit_raw,
    )
    .await
}

type PreparedPair<'a> = (Option<PreparedEvidence<'a>>, Option<PreparedEvidence<'a>>);

fn prepare_evidence<'a>(
    query: &'a Query<'static>,
    structured: Option<crate::EvidenceOptions>,
    raw: Option<crate::EvidenceOptions>,
) -> Result<PreparedPair<'a>, Error> {
    let build = |opts| PreparedEvidence::new(query, opts, true);
    Ok((
        structured.map(build).transpose()?,
        raw.map(build).transpose()?,
    ))
}

fn select_raw_page<L: FileLoader>(
    col: &FileCollection<L>,
    raw_hits: Vec<usize>,
    filter: &super::file_filter::FileFilter,
    raw: Option<&crate::RawQueryOptions>,
) -> Result<Vec<usize>, Error> {
    match raw {
        Some(options) if !raw_hits.is_empty() => col.raw_page(raw_hits, filter, options),
        _ => Ok(Vec::new()),
    }
}

fn assemble_summary<L: FileLoader>(
    col: &FileCollection<L>,
    total: u64,
    emitted: usize,
    raw_total: u64,
    raw_emitted: usize,
    scan: &crate::ingestion::scan::ScanOutput,
    relations: Option<&ResolvedRelations>,
) -> FileQuerySummary {
    let mut summary = col.file_summary(total, emitted, scan);
    summary.raw_total = raw_total;
    summary.raw_emitted = raw_emitted as u64;
    if let Some(rel) = relations {
        summary.scan_files_opened += rel.opened;
        summary.candidates_scanned += rel.scanned;
    }
    summary
}

/// Evidence and planning must see one instant even when both result sections request evidence.
fn freeze_evidence_clock(query: &mut Arc<Query<'static>>, options: Option<crate::EvidenceOptions>) {
    if query.now_utc_ns.is_none() && options.is_some() {
        Arc::make_mut(query).now_utc_ns =
            Some(crate::DatetimeKey::from_system_time(std::time::SystemTime::now()).0);
    }
}

fn evidence_delivery(
    delivery: FileDelivery,
    prepared: Option<&PreparedEvidence<'_>>,
) -> FileDelivery {
    if prepared.is_none_or(|p| p.catalog_only()) || delivery.needs_record() {
        delivery
    } else if delivery.exposes_bytes() {
        FileDelivery::BytesAndRecord
    } else {
        FileDelivery::Record
    }
}

pub(super) fn schema_delivery(
    delivery: FileDelivery,
    ex: Option<&crate::schema::Execution<'_>>,
) -> FileDelivery {
    if ex.is_some_and(|e| e.needs_scan() && e.options.mode != crate::SchemaMode::ValidOnly)
        && !delivery.needs_record()
    {
        if delivery.exposes_bytes() {
            FileDelivery::BytesAndRecord
        } else {
            FileDelivery::Record
        }
    } else {
        delivery
    }
}

async fn deliver<'a, L: FileLoader, E>(
    col: &'a FileCollection<L>,
    stage: &DeliveryStage<'_>,
    mut selection: super::files::SelectedPages,
    validation: Option<crate::schema::Execution<'_>>,
    delivery: FileDelivery,
    emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    mut emit_raw: impl for<'b> FnMut(RawFallbackResult<'a, 'b>) -> Result<(), E>,
) -> Result<FileQuerySummary, ExecuteError<E>> {
    if let Some(ex) = validation.as_ref()
        && ex.options.mode == crate::SchemaMode::Annotate
    {
        selection.3.candidates_scanned += ex.summary.candidates_scanned;
        selection.3.scan_files_opened += ex.summary.files_opened;
    }
    if let Some(mut ex) = validation {
        let mut emit = emit;
        return col
            .deliver_sections(
                stage,
                selection,
                |mut r| {
                    r.validation = Some(if ex.options.mode == crate::SchemaMode::ValidOnly {
                        crate::ValidationResult::valid()
                    } else {
                        ex.inspect(
                            r.hit.handle.segment,
                            r.hit.handle.slot,
                            r.record,
                            false,
                            false,
                        )?
                    });
                    if !delivery.needs_record() {
                        r.record = None;
                    }
                    emit(r).map_err(ExecuteError::Callback)
                },
                |r| emit_raw(r).map_err(ExecuteError::Callback),
            )
            .await
            .map_err(|e| match e {
                ExecuteError::Query(e) => ExecuteError::Query(e),
                ExecuteError::Callback(e) => e,
            });
    }
    col.deliver_sections(stage, selection, emit, emit_raw).await
}

#[allow(clippy::too_many_arguments)]
async fn select<'a, L: FileLoader>(
    col: &'a FileCollection<L>,
    validation: Option<&mut crate::schema::Execution<'_>>,
    config: &FileQueryConfig,
    route: crate::diagnostics::SortRoute,
    filter: Arc<super::file_filter::FileFilter>,
    delivery: FileDelivery,
    related_sort: bool,
) -> Result<ScannedSelection<'a>, Error> {
    let selected = if let Some(ex) = validation {
        col.schema_selection(ex, filter.clone(), false, &config.cancel)
            .await?
    } else {
        None
    };
    col.scan_stage(
        route,
        filter,
        delivery,
        config.raw.as_ref(),
        related_sort,
        selected,
    )
    .await
}

async fn local_page<L: FileLoader>(
    col: &FileCollection<L>,
    selected: ScannedSelection<'_>,
    filter: Arc<super::file_filter::FileFilter>,
    raw: Option<&crate::RawQueryOptions>,
) -> Result<super::files::SelectedPages, Error> {
    let ScannedSelection {
        sort_plan,
        hits,
        deferred,
        strategy,
        mut scan,
        raw_hits,
        raw_total,
    } = selected;
    let raw_page = select_raw_page(col, raw_hits, &filter, raw)?;
    let (total, page) = col
        .select_local_page(filter, &sort_plan, hits, deferred, strategy, &mut scan)
        .await?;
    let summary = assemble_summary(
        col,
        total,
        page.len(),
        raw_total,
        raw_page.len(),
        &scan,
        None,
    );
    Ok((page, raw_page, scan, summary))
}

async fn relation_page<L: IndexLoader>(
    ranker: RelationRanker<'_, L>,
    selected: ScannedSelection<'_>,
    filter: Arc<super::file_filter::FileFilter>,
    config: &FileQueryConfig,
    relations: &mut ResolvedRelations,
    related_sort: bool,
    evidence: (bool, bool),
) -> Result<super::files::SelectedPages, Error> {
    let col = ranker.source;
    let ScannedSelection {
        sort_plan,
        hits,
        deferred,
        strategy,
        mut scan,
        raw_hits,
        raw_total,
    } = selected;
    let raw_page = select_raw_page(col, raw_hits, &filter, config.raw.as_ref())?;
    let (total, page) = if related_sort {
        ranker.rank(&filter, &hits, &mut scan).await?
    } else {
        col.select_local_page(filter, &sort_plan, hits, deferred, strategy, &mut scan)
            .await?
    };

    if (evidence.0 || evidence.1) && relations.deferred.is_some() {
        let mut delivered = Vec::new();
        if evidence.0 {
            delivered.extend_from_slice(&page);
        }
        if evidence.1 {
            delivered.extend_from_slice(&raw_page);
        }
        ranker
            .complete_evidence(relations, &delivered, &config.cancel)
            .await?;
    }

    let summary = assemble_summary(
        col,
        total,
        page.len(),
        raw_total,
        raw_page.len(),
        &scan,
        Some(relations),
    );
    Ok((page, raw_page, scan, summary))
}
