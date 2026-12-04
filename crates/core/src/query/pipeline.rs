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
    ExecuteError, FileCollection, FileIndex, FileLoader, FileQuerySummary, FileResult, IndexLoader,
    RawFallbackResult,
};

use super::{
    evidence::PreparedEvidence,
    files::{DeliveryStage, ScannedSelection},
    plan,
    relation_cache::RelationRanker,
    request::FileQueryConfig,
};

/// Execute a standalone [`FileCollection`] query through the 4-stage pipeline.
pub(super) async fn execute_standalone<'a, L: FileLoader, E>(
    col: &'a FileCollection<L>,
    mut config: FileQueryConfig,
    emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    emit_raw: impl for<'b> FnMut(RawFallbackResult<'a, 'b>) -> Result<(), E>,
) -> Result<FileQuerySummary, ExecuteError<E>> {
    config.cancel.check()?;
    let started = Instant::now();
    let raw_opts = config.raw.as_ref().and_then(|r| r.evidence);
    freeze_evidence_clock(&mut config.query, config.evidence.or(raw_opts));
    let prepare = |opts| PreparedEvidence::new(&config.query, opts, true);
    let prepared = config.evidence.map(prepare).transpose()?;
    let raw_evidence = raw_opts.map(prepare).transpose()?;
    let internal = evidence_delivery(config.delivery, prepared.as_ref());
    let bound = prepared.as_ref().or(raw_evidence.as_ref());
    let (route, filter) = col.section_filter(&config.query, bound, None, &config.cancel)?;

    let ScannedSelection {
        sort_plan,
        hits,
        deferred,
        strategy,
        mut scan,
        raw_hits,
        raw_total,
    } = col
        .scan_stage(route, filter.clone(), internal, config.raw.as_ref(), false)
        .await?;

    let raw_page = match config.raw.as_ref() {
        Some(options) if !raw_hits.is_empty() => col.raw_page(raw_hits, &filter, options)?,
        _ => Vec::new(),
    };
    let (total, page) = col
        .select_local_page(filter, &sort_plan, hits, deferred, strategy, &mut scan)
        .await?;
    let mut summary = col.file_summary(total, page.len(), &scan);
    summary.raw_total = raw_total;
    summary.raw_emitted = raw_page.len() as u64;

    let stage = DeliveryStage {
        started,
        delivery: config.delivery,
        internal,
        prepared: prepared.as_ref(),
        raw_evidence: raw_evidence.as_ref(),
        relations: None,
        cancel: &config.cancel,
    };
    col.deliver_sections(&stage, (page, raw_page, scan, summary), emit, emit_raw)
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
        return execute_standalone(col, config, emit, emit_raw).await;
    }

    let started = Instant::now();
    Arc::make_mut(&mut config.query).now_utc_ns = Some(plan::clock(&config.query));
    let raw_opts = config.raw.as_ref().and_then(|r| r.evidence);
    let with_evidence = config.evidence.is_some() || raw_opts.is_some();
    let mut relations = index
        .resolve(col, &config.query, 0, with_evidence, &config.cancel)
        .await?;
    let related_sort = index.has_relation_sort(col, &config.query);

    let prepare = |opts| PreparedEvidence::new(&config.query, opts, true);
    let prepared = config.evidence.map(prepare).transpose()?;
    let raw_evidence = raw_opts.map(prepare).transpose()?;
    let internal = evidence_delivery(
        config.delivery,
        prepared
            .as_ref()
            .filter(|p| !p.catalog_with_relations(&relations)),
    );
    let bound = prepared.as_ref().or(raw_evidence.as_ref());
    let (route, filter) =
        col.section_filter(&config.query, bound, Some(&relations), &config.cancel)?;

    let ScannedSelection {
        sort_plan,
        hits,
        deferred,
        strategy,
        mut scan,
        raw_hits,
        raw_total,
    } = col
        .scan_stage(
            route,
            filter.clone(),
            internal,
            config.raw.as_ref(),
            related_sort,
        )
        .await?;

    let raw_page = match config.raw.as_ref() {
        Some(options) if !raw_hits.is_empty() => col.raw_page(raw_hits, &filter, options)?,
        _ => Vec::new(),
    };
    let ranker = RelationRanker { index, source: col };
    let (total, page) = if related_sort {
        ranker.rank(&filter, &hits, &mut scan).await?
    } else {
        col.select_local_page(filter, &sort_plan, hits, deferred, strategy, &mut scan)
            .await?
    };

    if (prepared.is_some() || raw_evidence.is_some()) && relations.deferred.is_some() {
        let mut delivered = Vec::new();
        if prepared.is_some() {
            delivered.extend_from_slice(&page);
        }
        if raw_evidence.is_some() {
            delivered.extend_from_slice(&raw_page);
        }
        ranker
            .complete_evidence(&mut relations, &delivered, &config.cancel)
            .await?;
    }

    let mut summary = col.file_summary(total, page.len(), &scan);
    summary.raw_total = raw_total;
    summary.raw_emitted = raw_page.len() as u64;
    summary.scan_files_opened += relations.opened;
    summary.candidates_scanned += relations.scanned;

    let stage = DeliveryStage {
        started,
        delivery: config.delivery,
        internal,
        prepared: prepared.as_ref(),
        raw_evidence: raw_evidence.as_ref(),
        relations: Some(&relations),
        cancel: &config.cancel,
    };
    col.deliver_sections(&stage, (page, raw_page, scan, summary), emit, emit_raw)
        .await
}

/// Evidence and planning must see one instant even when both result sections request evidence.
fn freeze_evidence_clock(
    query: &mut Arc<crate::Query<'static>>,
    options: Option<crate::EvidenceOptions>,
) {
    if query.now_utc_ns.is_none() && options.is_some() {
        Arc::make_mut(query).now_utc_ns =
            Some(crate::DatetimeKey::from_system_time(std::time::SystemTime::now()).0);
    }
}

fn evidence_delivery(
    delivery: crate::FileDelivery,
    prepared: Option<&PreparedEvidence<'_>>,
) -> crate::FileDelivery {
    if prepared.is_none_or(|p| p.catalog_only()) || delivery.needs_record() {
        delivery
    } else if delivery.exposes_bytes() {
        crate::FileDelivery::BytesAndRecord
    } else {
        crate::FileDelivery::Record
    }
}
