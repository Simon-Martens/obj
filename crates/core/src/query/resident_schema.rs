use super::*;
use crate::{
    CompiledSchema, SchemaMode, SchemaOptions, SchemaSummary, UniquenessScope,
    schema::{Coverage, Execution},
};

impl<'a, R> Collection<'a, R> {
    fn schema_execution<'b>(
        &'b self,
        schema: &'b CompiledSchema,
        options: &'b SchemaOptions,
    ) -> Result<Execution<'b>, Error> {
        Execution::new(
            schema,
            options,
            Coverage {
                indexes: &self.indexes,
                segments: self.segments.len(),
                complete_paths: self
                    .seen_paths_complete
                    .then_some(self.seen_paths.as_slice()),
                relations: false,
            },
            None,
            None,
        )
    }

    fn prepare_schema(
        &self,
        execution: &mut Execution<'_>,
        hits: &mut [SegmentHits],
        bulk: bool,
        summary: bool,
        cancel: &crate::CancelToken,
    ) -> Result<(), Error> {
        let scope: Vec<_> = hits.iter().map(|h| h.slots.clone()).collect();
        let all;
        let unique = if execution.has_unique()
            && execution.options.uniqueness_scope == UniquenessScope::Collection
        {
            all = self
                .segments
                .iter()
                .map(|s| Slots::all(s.count()))
                .collect::<Vec<_>>();
            &all
        } else {
            &scope
        };
        execution.prepare(&scope, unique, bulk, cancel)?;
        let mut batch = execution
            .scan_plan
            .as_ref()
            .map(|p| crate::schema::ScanBatch::new(p, summary));
        if let Some(b) = &mut batch {
            let keys = execution.scan_unique();
            for (i, seg) in self.segments.iter().enumerate() {
                let mut work = if bulk {
                    scope[i].clone()
                } else {
                    Slots::default()
                };
                if !summary {
                    work.subtract(&execution.indexed_invalid(i));
                }
                let checks = work.clone();
                if keys {
                    work.union(&unique[i]);
                }
                for slot in work.iter() {
                    cancel.check_stride(slot as usize)?;
                    execution.scan_record(
                        b,
                        &self.records.view(seg.ordinal(slot)),
                        (i, slot),
                        checks.contains(slot),
                        keys && unique[i].contains(slot),
                    )?;
                    execution.summary.candidates_scanned += 1;
                }
            }
        }
        let invalid = execution.finish_scan(&scope, batch, summary);
        if bulk && !summary {
            for (h, bad) in hits.iter_mut().zip(invalid) {
                if execution.options.mode == SchemaMode::ValidOnly {
                    h.slots.subtract(&bad);
                } else {
                    h.slots = bad;
                }
            }
        }
        Ok(())
    }

    /// Validate every live resident record matching the optional query's filter.
    pub fn validate(
        &self,
        schema: &CompiledSchema,
        options: &SchemaOptions,
        query: Option<&Query<'_>>,
    ) -> Result<SchemaSummary, Error> {
        let start = Instant::now();
        let cancel = crate::CancelToken::none();
        let mut execution = self.schema_execution(schema, options)?;
        let all = Query::default();
        let query = query.unwrap_or(&all);
        let terms = bind(query)?;
        let plan = self.plan(query, &terms)?;
        let mut hits = self.select(&cancel, &plan, None)?;
        self.prepare_schema(&mut execution, &mut hits, true, true, &cancel)?;
        execution.summary.elapsed_ns = start.elapsed().as_nanos();
        Ok(execution.summary)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_schema<E>(
        &self,
        query: &Query,
        schema: &CompiledSchema,
        options: &SchemaOptions,
        evidence: Option<crate::EvidenceOptions>,
        trace: Option<&mut Trace>,
        cancel: &crate::CancelToken,
        mut emit: impl FnMut(Hit<'a, R>) -> Result<(), E>,
    ) -> Result<QuerySummary, ExecuteError<E>> {
        cancel.check()?;
        let mut execution = self.schema_execution(schema, options)?;
        let terms = bind(query)?;
        let plan = self.plan(query, &terms)?;
        let mut hits = self.select(cancel, &plan, trace)?;
        let bulk = options.mode != SchemaMode::Annotate;
        self.prepare_schema(&mut execution, &mut hits, bulk, false, cancel)?;
        let evidence = evidence
            .map(|o| crate::query::evidence::PreparedEvidence::new(query, o, false))
            .transpose()?;
        self.rank_matches(cancel, query, &plan, hits, |mut hit| {
            let ordinal = hit.ordinal as usize;
            let seg = self
                .segments
                .partition_point(|s| s.ordinals().end <= ordinal);
            let slot = (ordinal - self.segments[seg].ordinals().start) as u32;
            let v = self.records.view(ordinal);
            hit.validation = Some(if options.mode == SchemaMode::ValidOnly {
                crate::ValidationResult::valid()
            } else {
                execution.inspect(seg, slot, Some(&v))?
            });
            if let Some(e) = &evidence {
                hit.evidence = Some(e.resident(&v)?);
            }
            emit(hit).map_err(ExecuteError::Callback)
        })
        .map_err(|e| match e {
            ExecuteError::Query(e) => ExecuteError::Query(e),
            ExecuteError::Callback(e) => e,
        })
    }
}
