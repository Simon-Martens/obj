use super::{
    execute::SegmentHits, file_filter::FileFilter, files::FileSortPlan, request::SchemaRequest,
};
use crate::ingestion::{
    scan::{RetainStrategy, ScanOutput},
    schema_scan::{ScanPolicy, TaskKind},
};
use crate::{
    schema::{Coverage, Execution, RelationLookup},
    storage::Slots,
    *,
};
use std::{sync::Arc, time::Instant};

/// Live catalog handles shared by all schema workers in an execution.
#[derive(Clone)]
struct CatalogRelations(Arc<std::collections::BTreeMap<String, Arc<crate::FileCatalog>>>);

impl RelationLookup for CatalogRelations {
    fn snapshot(&self) -> Arc<dyn RelationLookup> {
        Arc::new(self.clone())
    }
    fn target_exists(&self, collection: &str, id: &str) -> bool {
        self.0
            .get(collection)
            .is_some_and(|c| catalog_has_id(c, id))
    }
}
fn catalog_has_id(c: &crate::FileCatalog, id: &str) -> bool {
    let mut rows = c.rows_for_id(id);
    debug_assert!(rows.iter().all(|i| *i < c.physical_len()));
    c.retain_live_structured(&mut rows);
    debug_assert!(
        rows.iter()
            .all(|i| c.is_live_structured(c.sources.handle(*i)))
    );
    !rows.is_empty()
}
impl<L: IndexLoader> RelationLookup for FileIndex<L> {
    fn snapshot(&self) -> Arc<dyn RelationLookup> {
        Arc::new(CatalogRelations(Arc::new(
            self.collections()
                .map(|(name, c)| (name.to_owned(), c.catalog.clone()))
                .collect(),
        )))
    }
    fn target_exists(&self, collection: &str, id: &str) -> bool {
        self.collection(collection)
            .is_some_and(|c| catalog_has_id(&c.catalog, id))
    }
}

/// Filter membership already verified by both the search and validation rules.
pub(super) struct Selection {
    pub hits: Vec<SegmentHits>,
    pub scan: ScanOutput,
}

fn retain_schema_hits(hits: &mut [SegmentHits], bad: Vec<Slots>, mode: SchemaMode) {
    debug_assert_eq!(hits.len(), bad.len());
    debug_assert_ne!(mode, SchemaMode::Annotate);
    for (hit, invalid) in hits.iter_mut().zip(bad) {
        if mode == SchemaMode::ValidOnly {
            hit.slots.subtract(&invalid);
        } else {
            hit.slots = invalid;
        }
    }
}

/// Candidate masks before residual search predicates, and the optional wider uniqueness scope.
struct ScanScope {
    hits: Vec<SegmentHits>,
    candidate: Vec<Slots>,
    unknown: Vec<Slots>,
    all: Vec<Slots>,
    pending: bool,
}

type QueryRetain = (crate::diagnostics::SortRoute, FileDelivery, bool);
fn scan_policy<L: FileLoader>(
    collection: &FileCollection<L>,
    filter: &FileFilter,
    retain: Option<QueryRetain>,
    summary: bool,
    collection_keys: bool,
    late: bool,
) -> ScanPolicy {
    debug_assert!(!summary || retain.is_none());
    let (sort, mut strategy) = retain.map_or(
        (false, RetainStrategy::None),
        |(route, delivery, related)| {
            let p = FileSortPlan::resolve(collection, route, &filter.query.sort, related);
            (
                p.needs_scan_sort() && filter.query.limit != Some(0),
                p.retain_strategy(&filter.query, delivery, &filter.compiled),
            )
        },
    );
    if late && !matches!(strategy, RetainStrategy::None) {
        strategy = RetainStrategy::Bounded;
    }
    debug_assert!(!summary || matches!(strategy, RetainStrategy::None));
    ScanPolicy {
        summary,
        collection_keys,
        sort,
        strategy,
        late,
    }
}

impl<L: FileLoader> FileCollection<L> {
    pub(super) fn schema_execution<'a>(
        &'a self,
        req: &'a SchemaRequest,
        lookup: Option<&'a dyn RelationLookup>,
    ) -> Result<Execution<'a>, Error> {
        Execution::new(
            &req.schema,
            &req.options,
            Coverage {
                indexes: &self.indexes,
                segments: self.segments.len(),
                complete_paths: self
                    .catalog
                    .seen_paths_complete
                    .then_some(&self.catalog.seen_paths),
                relations: lookup.is_some(),
            },
            self.loader.metadata_root(),
            lookup,
        )
    }

    pub(super) async fn schema_selection(
        &self,
        ex: &mut Execution<'_>,
        schema: &Arc<CompiledSchema>,
        filter: Arc<FileFilter>,
        summary: bool,
        retain: Option<QueryRetain>,
        cancel: &CancelToken,
    ) -> Result<Option<Selection>, Error> {
        let bulk = summary || ex.options.mode != SchemaMode::Annotate;
        if !bulk && !ex.has_unique() {
            ex.prepare(&[], &[], false, cancel)?;
            return Ok(None);
        }
        let collection_keys =
            ex.has_unique() && ex.options.uniqueness_scope == UniquenessScope::Collection;
        let ScanScope {
            mut hits,
            candidate,
            unknown,
            all,
            pending,
        } = self.scan_scope(&filter, collection_keys)?;
        let unique = if collection_keys { &all } else { &candidate };
        if summary && !pending && !ex.needs_scan() {
            ex.prepare(&candidate, unique, true, cancel)?;
            ex.finish_scan(&candidate, None, true);
            debug_assert_eq!(ex.summary.files_opened, 0);
            return Ok(Some(Selection {
                hits,
                scan: ScanOutput::default(),
            }));
        }
        let deferred = ex.prepare_phase_a(&candidate, unique, pending, bulk, cancel)?;
        let late = deferred.iter().any(|b| *b) || ex.scan_unique();
        let policy = scan_policy(self, &filter, retain, summary, collection_keys, late);
        let work = self.schema_work(ex, &mut hits, &unknown, &candidate, &all, &policy);
        let mut out = self
            .scan_selection(ex, schema, filter, work, policy)
            .await?;
        for ordinal in out.matched {
            let h = self.catalog.sources.handle(ordinal);
            hits[h.segment].slots.insert(h.slot);
        }
        let scope: Vec<_> = hits.iter().map(|h| h.slots.clone()).collect();
        ex.prepare_phase_b(
            &scope,
            if collection_keys { &all } else { &scope },
            bulk,
            &deferred,
            cancel,
        )?;
        let bad = ex.finish_scan(&scope, out.batch, summary);
        if bulk && !summary {
            retain_schema_hits(&mut hits, bad, ex.options.mode);
        }
        out.scan.verified.retain(|(ord, _)| {
            let h = self.catalog.sources.handle(*ord);
            hits[h.segment].slots.contains(h.slot)
        });
        ex.summary.candidates_scanned += out.scan.candidates_scanned;
        ex.summary.files_opened += out.scan.files_opened;
        Ok(Some(Selection {
            hits,
            scan: out.scan,
        }))
    }

    async fn scan_selection(
        &self,
        ex: &mut Execution<'_>,
        schema: &Arc<CompiledSchema>,
        filter: Arc<FileFilter>,
        work: Vec<(usize, TaskKind)>,
        policy: ScanPolicy,
    ) -> Result<crate::ingestion::schema_scan::SchemaScanOutput, Error> {
        debug_assert!(work.len() <= self.catalog.len());
        let count = work.len();
        let out = if ex.needs_scan() {
            let ctx = Arc::new(ex.worker_context(schema.clone()));
            let out = self
                .scan_schema_parallel(ctx.clone(), filter, work, policy)
                .await?;
            ex.restore_cache(Arc::into_inner(ctx).expect("all scan workers joined"));
            out
        } else {
            let ordinals = work.into_iter().map(|(i, _)| i).collect();
            let sort = if policy.sort {
                super::file_filter::ScanSort::All
            } else {
                super::file_filter::ScanSort::None
            };
            let scan = self
                .scan_files(filter, ordinals, sort, policy.strategy, Default::default())
                .await?;
            crate::ingestion::schema_scan::SchemaScanOutput {
                matched: scan.verified.iter().map(|(i, _)| *i).collect(),
                scan,
                batch: None,
            }
        };
        debug_assert_eq!(out.scan.candidates_scanned, count as u64);
        Ok(out)
    }

    fn scan_scope(&self, filter: &FileFilter, collection_keys: bool) -> Result<ScanScope, Error> {
        let (mut hits, mut pending) = self.collect_segment_bounds(filter)?;
        self.catalog.split_raw_segment_hits(&mut hits, None);
        self.catalog.retain_live_structured(&mut pending);
        if hits.is_empty() {
            hits.extend(self.segments.iter().map(|&segment| SegmentHits {
                segment,
                slots: Slots::default(),
            }));
        }
        let mut candidate: Vec<_> = hits.iter().map(|h| h.slots.clone()).collect();
        let mut unknown = vec![Slots::default(); hits.len()];
        for &ordinal in &pending {
            let h = self.catalog.sources.handle(ordinal);
            unknown[h.segment].insert(h.slot);
            candidate[h.segment].insert(h.slot);
        }
        let all: Vec<_> = if collection_keys {
            self.segments
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    self.catalog
                        .live_structured_mask(i, s.count())
                        .unwrap_or_else(|| Slots::all(s.count()))
                })
                .collect()
        } else {
            Vec::new()
        };
        debug_assert_eq!(hits.len(), candidate.len());
        Ok(ScanScope {
            hits,
            candidate,
            unknown,
            all,
            pending: !pending.is_empty(),
        })
    }

    fn schema_work(
        &self,
        ex: &Execution<'_>,
        hits: &mut [SegmentHits],
        pending: &[Slots],
        candidate: &[Slots],
        all: &[Slots],
        policy: &ScanPolicy,
    ) -> Vec<(usize, TaskKind)> {
        debug_assert_eq!(hits.len(), pending.len());
        debug_assert_eq!(candidate.len(), hits.len());
        let mut work = Vec::new();
        let bulk = policy.summary || ex.options.mode != SchemaMode::Annotate;
        let keys = ex.scan_unique();
        let scoped = ex.has_unique() && !policy.collection_keys;
        for (s, h) in hits.iter_mut().enumerate() {
            let bad = ex.indexed_invalid(s);
            let mut query = candidate[s].clone();
            if !policy.summary && !scoped {
                match ex.options.mode {
                    SchemaMode::ValidOnly => {
                        query.subtract(&bad);
                        h.slots.subtract(&bad);
                    }
                    SchemaMode::InvalidOnly if !ex.needs_scan() && !policy.late => {
                        query.intersect(&bad);
                        h.slots.intersect(&bad);
                    }
                    _ => {}
                }
            }
            let mut checks = if bulk && ex.needs_scan() {
                query.clone()
            } else {
                Slots::default()
            };
            if !policy.summary {
                checks.subtract(&bad);
            }
            let mut read = pending[s].intersected_with(&query);
            read.union(&checks);
            if keys {
                read.union(if policy.collection_keys {
                    &all[s]
                } else {
                    &query
                });
            }
            debug_assert!(read.len() <= h.segment.count().into());
            for slot in read.iter() {
                let kind = TaskKind::new(
                    pending[s].contains(slot) && query.contains(slot),
                    query.contains(slot),
                    checks.contains(slot),
                    keys,
                    bad.contains(slot),
                );
                work.push((h.segment.ordinal(slot), kind));
            }
        }
        work
    }

    /// Validate structured records in an optional search scope.
    pub async fn validate(
        &self,
        schema: Arc<CompiledSchema>,
        options: SchemaOptions,
        query: Option<Arc<Query<'static>>>,
        cancel: &CancelToken,
    ) -> Result<SchemaSummary, Error> {
        let start = Instant::now();
        let req = SchemaRequest { schema, options };
        let mut ex = self.schema_execution(&req, None)?;
        let (_, filter) = self.section_filter(&query.unwrap_or_default(), None, None, cancel)?;
        self.schema_selection(&mut ex, &req.schema, filter, true, None, cancel)
            .await?;
        ex.summary.elapsed_ns = start.elapsed().as_nanos();
        Ok(ex.summary)
    }
}

impl<L: IndexLoader> FileIndex<L> {
    pub(super) async fn prepare_annotation<'a>(
        &'a self,
        collection: &str,
        req: &'a SchemaRequest,
        query: &Arc<Query<'static>>,
        cancel: &CancelToken,
    ) -> Result<Execution<'a>, Error> {
        let (col, has_relations) = self.query_source(collection)?;
        let mut ex = col.schema_execution(req, Some(self))?;
        let scoped = ex.has_unique() && req.options.uniqueness_scope == UniquenessScope::QueryScope;
        let empty = Arc::default();
        let query = if scoped { query } else { &empty };
        let relations = if scoped && has_relations && self.relation_query(col, query)? {
            Some(self.resolve(col, query, 0, false, cancel).await?)
        } else {
            None
        };
        let (_, filter) = col.section_filter(query, None, relations.as_ref(), cancel)?;
        col.schema_selection(&mut ex, &req.schema, filter, false, None, cancel)
            .await?;
        if let Some(rel) = relations {
            ex.summary.candidates_scanned += rel.scanned;
            ex.summary.files_opened += rel.opened;
        }
        Ok(ex)
    }

    /// Validate a collection with relation targets resolved against this index snapshot.
    pub async fn validate(
        &self,
        collection: &str,
        schema: Arc<CompiledSchema>,
        options: SchemaOptions,
        query: Option<Arc<Query<'static>>>,
        cancel: &CancelToken,
    ) -> Result<SchemaSummary, Error> {
        let start = Instant::now();
        let (col, has_relations) = self.query_source(collection)?;
        let req = SchemaRequest { schema, options };
        let mut ex = col.schema_execution(&req, Some(self))?;
        let mut query = query.unwrap_or_default();
        Arc::make_mut(&mut query).now_utc_ns = Some(super::plan::clock(&query));
        let relations = if has_relations && self.relation_query(col, &query)? {
            Some(self.resolve(col, &query, 0, false, cancel).await?)
        } else {
            None
        };
        let (_, filter) = col.section_filter(&query, None, relations.as_ref(), cancel)?;
        col.schema_selection(&mut ex, &req.schema, filter, true, None, cancel)
            .await?;
        if let Some(rel) = relations {
            ex.summary.candidates_scanned += rel.scanned;
            ex.summary.files_opened += rel.opened;
        }
        ex.summary.elapsed_ns = start.elapsed().as_nanos();
        Ok(ex.summary)
    }
}
