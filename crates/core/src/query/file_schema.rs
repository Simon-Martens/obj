use super::{
    execute::SegmentHits,
    file_filter::FileFilter,
    request::{SchemaRequest, flatten_error},
};
use crate::{
    schema::{Coverage, Execution, RelationLookup},
    storage::Slots,
    *,
};
use std::{sync::Arc, time::Instant};

impl<L: IndexLoader> RelationLookup for FileIndex<L> {
    fn target_exists(&self, collection: &str, id: &str) -> bool {
        self.collection(collection).is_some_and(|c| {
            let mut rows = c.catalog.rows_for_id(id);
            c.catalog.retain_live_structured(&mut rows);
            !rows.is_empty()
        })
    }
}

/// Filter membership already verified by both the search and validation rules.
pub(super) struct Selection {
    pub hits: Vec<SegmentHits>,
    pub scanned: u64,
    pub opened: u64,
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
        filter: Arc<FileFilter>,
        summary: bool,
        cancel: &CancelToken,
    ) -> Result<Option<Selection>, Error> {
        let bulk = summary || ex.options.mode != SchemaMode::Annotate;
        let scoped = ex.has_unique() && ex.options.uniqueness_scope == UniquenessScope::QueryScope;
        if !bulk && !ex.has_unique() {
            ex.prepare(&[], &[], false, cancel)?;
            return Ok(None);
        }
        let mut hits = Vec::new();
        if bulk || scoped {
            let (selected, scan) = self
                .select_live_ordinals_with_relations(filter, true, cancel)
                .await?;
            hits = selected;
            ex.summary.files_opened += scan.files_opened;
            ex.summary.candidates_scanned += scan.candidates_scanned;
        }
        let scope = self
            .segments
            .iter()
            .enumerate()
            .map(|(i, _)| hits.get(i).map_or_else(Slots::default, |h| h.slots.clone()))
            .collect::<Vec<_>>();
        let all;
        let unique = if ex.has_unique() && !scoped {
            all = self
                .segments
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    self.catalog
                        .live_structured_mask(i, s.count())
                        .unwrap_or_else(|| Slots::all(s.count()))
                })
                .collect::<Vec<_>>();
            &all
        } else {
            &scope
        };
        if ex.scan_unique() {
            for (s, slots) in self.segments.iter().zip(unique) {
                let (scanned, opened) = self
                    .schema_read(slots.iter().map(|i| s.ordinal(i)), cancel, |_, _, rec| {
                        ex.count_record(rec)
                    })
                    .await?;
                ex.summary.candidates_scanned += scanned;
                ex.summary.files_opened += opened;
            }
        }
        ex.prepare(&scope, unique, bulk, cancel)?;
        if bulk {
            self.schema_filter(ex, &mut hits, summary, cancel).await?;
        }
        Ok(bulk.then_some(Selection {
            hits,
            scanned: ex.summary.candidates_scanned,
            opened: ex.summary.files_opened,
        }))
    }

    async fn schema_filter(
        &self,
        ex: &mut Execution<'_>,
        hits: &mut [SegmentHits],
        summary: bool,
        cancel: &CancelToken,
    ) -> Result<(), Error> {
        for h in hits {
            cancel.check()?;
            let s = h.segment.index() as usize;
            let mut bad = ex.indexed_invalid(s);
            if summary && !ex.needs_scan() {
                ex.summarize_segment(s, &h.slots, &bad);
                continue;
            }
            if ex.needs_scan() {
                let mut uncertain = h.slots.clone();
                if !summary {
                    uncertain.subtract(&bad);
                }
                let (scanned, opened) = self
                    .schema_read(
                        uncertain.iter().map(|i| h.segment.ordinal(i)),
                        cancel,
                        |seg, slot, record| {
                            if !ex
                                .inspect(seg, slot, Some(record), summary, !summary)?
                                .valid
                            {
                                bad.insert(slot);
                            }
                            Ok(())
                        },
                    )
                    .await?;
                ex.summary.candidates_scanned += scanned;
                ex.summary.files_opened += opened;
            }
            if !summary {
                if ex.options.mode == SchemaMode::InvalidOnly {
                    h.slots = bad;
                } else {
                    h.slots.subtract(&bad);
                }
            }
        }
        Ok(())
    }

    async fn schema_read(
        &self,
        mut ordinals: impl Iterator<Item = usize>,
        cancel: &CancelToken,
        mut emit: impl FnMut(usize, u32, &dyn Record) -> Result<(), Error>,
    ) -> Result<(u64, u64), Error> {
        let mut stats = self.file_summary(0, 0, &Default::default());
        let mut scanned = 0;
        loop {
            let batch: Vec<_> = ordinals.by_ref().take(256).collect();
            if batch.is_empty() {
                break;
            }
            scanned += batch.len() as u64;
            flatten_error(
                self.deliver_page(
                    cancel,
                    &batch,
                    Default::default(),
                    FileDelivery::Record,
                    &mut stats,
                    |r| emit(r.hit.handle.segment, r.hit.handle.slot, r.record.unwrap()),
                )
                .await,
            )?;
        }
        Ok((scanned, stats.delivery_files_opened))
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
        self.schema_selection(&mut ex, filter, true, cancel).await?;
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
        col.schema_selection(&mut ex, filter, false, cancel).await?;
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
        col.schema_selection(&mut ex, filter, true, cancel).await?;
        if let Some(rel) = relations {
            ex.summary.candidates_scanned += rel.scanned;
            ex.summary.files_opened += rel.opened;
        }
        ex.summary.elapsed_ns = start.elapsed().as_nanos();
        Ok(ex.summary)
    }
}
