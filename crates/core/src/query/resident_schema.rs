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
        hits: &[SegmentHits],
        bulk: bool,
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
        if execution.scan_unique() {
            for (s, slots) in self.segments.iter().zip(unique) {
                for slot in slots.iter() {
                    cancel.check_stride(slot as usize)?;
                    execution.count_record(&self.records.view(s.ordinal(slot)))?;
                    execution.summary.candidates_scanned += 1;
                }
            }
        }
        execution.prepare(&scope, unique, bulk, cancel)
    }

    fn inspect_matches(
        &self,
        execution: &mut Execution<'_>,
        hits: &mut [SegmentHits],
        summary: bool,
        cancel: &crate::CancelToken,
    ) -> Result<(), Error> {
        let scans = execution.needs_scan();
        for h in hits {
            let seg = h.segment.index() as usize;
            let bad = execution.indexed_invalid(seg);
            if summary && !scans {
                execution.summarize_segment(seg, &h.slots, &bad);
                continue;
            }
            let mut uncertain = h.slots.clone();
            if !summary {
                uncertain.subtract(&bad);
            }
            let mut invalid = bad;
            if scans {
                for slot in uncertain.iter() {
                    cancel.check_stride(slot as usize)?;
                    let v = self.records.view(h.segment.ordinal(slot));
                    if !execution
                        .inspect(seg, slot, Some(&v), summary, !summary)?
                        .valid
                    {
                        invalid.insert(slot);
                    }
                    execution.summary.candidates_scanned += 1;
                }
            }
            if !summary {
                if execution.options.mode == SchemaMode::ValidOnly {
                    h.slots.subtract(&invalid);
                } else {
                    h.slots = invalid;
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
        self.prepare_schema(&mut execution, &hits, true, &cancel)?;
        self.inspect_matches(&mut execution, &mut hits, true, &cancel)?;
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
        self.prepare_schema(&mut execution, &hits, bulk, cancel)?;
        if bulk {
            self.inspect_matches(&mut execution, &mut hits, false, cancel)?;
        }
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
                execution.inspect(seg, slot, Some(&v), false, false)?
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
