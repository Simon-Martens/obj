use std::{ops::Range, time::Instant};

use crate::{
    Collection, ExecuteError,
    diagnostics::{AccessRoute, QueryDiagnostics, SegmentObservation, SortRoute, TermWork, Trace},
    segmentation::SegmentRange,
    storage::Slots,
};

use super::{
    Error, Hit, Query, QuerySummary, merge,
    plan::{Instruction, Plan, PlannedTerm, bind},
    sort,
};

/// The exact surviving slots of one segment, in its original coordinates.
pub(super) struct SegmentHits {
    pub(super) segment: SegmentRange,
    pub(super) slots: Slots,
}

impl<'a, R> Collection<'a, R> {
    /// Evaluate the conjunction and deliver borrowed records in page order.
    pub fn execute<E>(
        &self,
        query: &Query,
        emit: impl FnMut(Hit<'a, R>) -> Result<(), E>,
    ) -> Result<QuerySummary, ExecuteError<E>> {
        self.execute_cancellable(query, &crate::CancelToken::none(), emit)
    }

    /// Execute with request-scoped cooperative cancellation.
    pub fn execute_cancellable<E>(
        &self,
        query: &Query,
        cancel: &crate::CancelToken,
        emit: impl FnMut(Hit<'a, R>) -> Result<(), E>,
    ) -> Result<QuerySummary, ExecuteError<E>> {
        cancel.check()?;
        let terms = bind(query)?;
        cancel.check()?;
        let plan = self.plan(query, &terms)?;
        self.execute_plan(cancel, query, &plan, None, emit)
    }

    /// Explain membership for a resident input ordinal.
    pub fn collect_evidence(
        &self,
        query: &Query,
        ordinal: u64,
        options: &crate::EvidenceOptions,
    ) -> Result<crate::MatchEvidence, Error> {
        if ordinal >= self.records.rows.len() as u64 {
            return Err(Error::InvalidRecordRange);
        }
        super::evidence::PreparedEvidence::new(query, *options, false)?
            .resident(&self.records.view(ordinal as usize))
    }
    /// Attach bounded evidence to the emitted page.
    pub fn execute_with_evidence<E>(
        &self,
        query: &Query,
        options: crate::EvidenceOptions,
        emit: impl FnMut(Hit<'a, R>) -> Result<(), E>,
    ) -> Result<QuerySummary, ExecuteError<E>> {
        self.execute_with_evidence_cancellable(query, options, &crate::CancelToken::none(), emit)
    }

    /// Attach evidence with request-scoped cooperative cancellation.
    pub fn execute_with_evidence_cancellable<E>(
        &self,
        query: &Query,
        options: crate::EvidenceOptions,
        cancel: &crate::CancelToken,
        mut emit: impl FnMut(Hit<'a, R>) -> Result<(), E>,
    ) -> Result<QuerySummary, ExecuteError<E>> {
        cancel.check()?;
        let prepared = super::evidence::PreparedEvidence::new(query, options, false)?;
        if query.sort.iter().any(|s| s.path.metadata().is_some()) {
            return Err(Error::InvalidPredicate(
                "metadata fields require a file-backed collection",
            )
            .into());
        }
        let plan = self.plan(query, &prepared.bound)?;
        self.execute_plan(cancel, query, &plan, None, |mut hit| {
            hit.evidence = Some(prepared.resident(&self.records.view(hit.ordinal as usize))?);
            emit(hit).map_err(ExecuteError::Callback)
        })
        .map_err(|e| match e {
            ExecuteError::Query(e) => ExecuteError::Query(e),
            ExecuteError::Callback(e) => e,
        })
    }

    /// Execute through the same access routes and record the actual work.
    pub fn execute_with_diagnostics<E>(
        &self,
        query: &Query,
        emit: impl FnMut(Hit<'a, R>) -> Result<(), E>,
    ) -> Result<QueryDiagnostics, ExecuteError<E>> {
        self.execute_with_diagnostics_cancellable(query, &crate::CancelToken::none(), emit)
    }

    /// Execute with request-scoped cooperative cancellation.
    pub fn execute_with_diagnostics_cancellable<E>(
        &self,
        query: &Query,
        cancel: &crate::CancelToken,
        mut emit: impl FnMut(Hit<'a, R>) -> Result<(), E>,
    ) -> Result<QueryDiagnostics, ExecuteError<E>> {
        cancel.check()?;
        let started = Instant::now();
        let terms = bind(query)?;
        cancel.check()?;
        let plan = self.plan(query, &terms)?;
        let mut trace = Trace::new(plan.terms.len());
        let mut first_hit_ns = None;
        let summary = self.execute_plan(cancel, query, &plan, Some(&mut trace), |hit| {
            if first_hit_ns.is_none() {
                first_hit_ns = Some(started.elapsed().as_nanos());
            }
            emit(hit)
        })?;
        let elapsed_ns = started.elapsed().as_nanos();
        Ok(trace.finish(self.describe_plan(&plan), summary, first_hit_ns, elapsed_ns))
    }

    fn execute_plan<E>(
        &self,
        cancel: &crate::CancelToken,
        query: &Query,
        plan: &Plan<'_>,
        trace: Option<&mut Trace>,
        emit: impl FnMut(Hit<'a, R>) -> Result<(), E>,
    ) -> Result<QuerySummary, ExecuteError<E>> {
        cancel.check()?;
        let matches = self.select(cancel, plan, trace)?;
        cancel.check()?;
        let total: u64 = matches.iter().map(|hits| hits.slots.len()).sum();
        let start = query.offset.min(total);
        let count = query.limit.unwrap_or(total).min(total - start);
        let page = start..start + count;
        if page.is_empty() {
            return Ok(QuerySummary { total, emitted: 0 });
        }
        match plan.sort {
            SortRoute::InputOrder => {
                self.emit_page(cancel, page, total, input_order(&matches).map(Ok), emit)
            }
            SortRoute::Indexed { index } => {
                let direction = query.sort[0].direction;
                let ordinals = merge::indexed_order(
                    cancel,
                    &self.indexes[index],
                    &plan.sort_bounds,
                    matches,
                    direction,
                )?;
                self.emit_page(cancel, page, total, ordinals, emit)
            }
            SortRoute::IndexedPrefix { index } => {
                let ordinals = self.prefix_ordinals(
                    cancel,
                    index,
                    &plan.sort_bounds,
                    matches,
                    &query.sort,
                    &plan.compiled,
                    start as usize,
                    count as usize,
                )?;
                self.emit_page(cancel, 0..count, total, ordinals.into_iter().map(Ok), emit)
            }
            SortRoute::Metadata | SortRoute::MetadataPrefix => unreachable!("file-only sort"),
            SortRoute::Computed => {
                let end = page.end as usize;
                assert!(end > 0);
                let ordinals = sort::computed_order(
                    cancel,
                    self.records,
                    input_order(&matches),
                    &query.sort,
                    &plan.compiled,
                    end,
                )?;
                self.emit_page(cancel, page, total, ordinals, emit)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn prefix_ordinals(
        &self,
        cancel: &crate::CancelToken,
        index: usize,
        sort_bounds: &crate::storage::SortBounds,
        matches: Vec<SegmentHits>,
        sorts: &[crate::Sort],
        compiled: &[super::collation::CompiledSort],
        start: usize,
        count: usize,
    ) -> Result<Vec<usize>, Error> {
        let mut ordinals = Vec::with_capacity(count);
        for bucket in merge::prefix_buckets(
            cancel,
            &self.indexes[index],
            sort_bounds,
            matches,
            sorts[0].direction,
            start,
            count,
        )? {
            cancel.check()?;
            // A singleton has no tie to resolve, so its suffix is never read.
            if bucket.ordinals.len() == 1 {
                ordinals.push(bucket.ordinals[0]);
                continue;
            }
            let order = sort::computed_order(
                cancel,
                self.records,
                bucket.ordinals.into_iter(),
                &sorts[1..],
                &compiled[1..],
                bucket.skip + bucket.take,
            )?;
            for ordinal in order.skip(bucket.skip) {
                ordinals.push(ordinal?);
            }
        }
        Ok(ordinals)
    }

    pub(super) fn select(
        &self,
        cancel: &crate::CancelToken,
        plan: &Plan<'_>,
        mut trace: Option<&mut Trace>,
    ) -> Result<Vec<SegmentHits>, Error> {
        let mut folded = String::new();
        let mut matches = Vec::with_capacity(self.segments.len());
        let mut saved = Vec::new();
        for &segment in &self.segments {
            cancel.check()?;
            let mut hits = SegmentHits {
                segment,
                slots: Slots::all(segment.count()),
            };
            for instruction in plan.program {
                cancel.check()?;
                let term_index = match *instruction {
                    Instruction::Save => {
                        saved.push(hits.slots.clone());
                        continue;
                    }
                    Instruction::Complement => {
                        let mut input = saved.pop().expect("balanced compiled filter");
                        input.subtract(&hits.slots);
                        hits.slots = input;
                        continue;
                    }
                    Instruction::Leaf(i) => i,
                };
                let plan = &plan.terms[term_index];
                let route = self.segment_route(plan.route(), segment.index());
                let skipped = hits.slots.is_empty();
                if let Some(trace) = trace.as_deref_mut() {
                    let mut work = TermWork::default();
                    if !skipped {
                        work.input_slots = hits.slots.len();
                        self.apply(cancel, plan, route, &mut hits, &mut folded, Some(&mut work))?;
                        work.output_slots = hits.slots.len();
                    }
                    trace.observe(SegmentObservation {
                        term_index,
                        segment_index: segment.index(),
                        route,
                        skipped,
                        work,
                    });
                } else {
                    if skipped {
                        continue;
                    }
                    self.apply(cancel, plan, route, &mut hits, &mut folded, None)?;
                }
            }
            debug_assert!(saved.is_empty());
            matches.push(hits);
        }
        Ok(matches)
    }

    fn apply(
        &self,
        cancel: &crate::CancelToken,
        plan: &PlannedTerm<'_>,
        route: AccessRoute,
        hits: &mut SegmentHits,
        folded: &mut String,
        mut work: Option<&mut TermWork>,
    ) -> Result<(), Error> {
        if route.index().is_some() {
            let (_, prepared) = plan
                .access
                .as_ref()
                .expect("indexed route has a prepared lookup");
            // Diagnostic index_hits counts the unrestricted per-segment posting.
            let input = (work.is_none() && hits.slots.len() < u64::from(hits.segment.count()))
                .then_some(&hits.slots);
            let slots = prepared
                .lookup(hits.segment.index() as usize, input)?
                .ok_or_else(|| {
                    Error::Storage("index backend has no data for a covered segment".into())
                })?;
            if let Some(work) = work.as_deref_mut() {
                work.index_hits = slots.len();
            }
            if hits.slots.len() == u64::from(hits.segment.count()) {
                hits.slots = slots.into_owned();
            } else {
                hits.slots.intersect(&slots);
            }
            if !prepared.needs_verify() {
                return Ok(());
            }
        }
        let matched = self.verify(cancel, plan.predicate, hits.segment, &hits.slots, folded)?;
        if let Some(work) = work {
            match route {
                AccessRoute::Scan(_) | AccessRoute::RelationScan => {
                    work.records_scanned = hits.slots.len()
                }
                AccessRoute::Candidates { .. } | AccessRoute::RelationCandidates { .. } => {
                    work.candidates_checked = hits.slots.len();
                    work.candidates_rejected = work.candidates_checked - matched.len();
                }
                AccessRoute::Metadata
                | AccessRoute::Exact { .. }
                | AccessRoute::RelationExact { .. } => {
                    unreachable!("exact lookups skip verification")
                }
            }
        }
        hits.slots = matched;
        Ok(())
    }

    fn verify(
        &self,
        cancel: &crate::CancelToken,
        predicate: &super::term::BoundTerm<'_>,
        segment: SegmentRange,
        slots: &Slots,
        folded: &mut String,
    ) -> Result<Slots, Error> {
        let mut matched = Slots::default();
        for (i, slot) in slots.iter().enumerate() {
            cancel.check_stride(i)?;
            let ordinal = segment.ordinal(slot);
            if predicate.matches(&self.records.view(ordinal), folded)? {
                matched.insert(slot);
            }
        }
        Ok(matched)
    }

    fn emit_page<E>(
        &self,
        cancel: &crate::CancelToken,
        page: Range<u64>,
        total: u64,
        ordinals: impl Iterator<Item = Result<usize, Error>>,
        mut emit: impl FnMut(Hit<'a, R>) -> Result<(), E>,
    ) -> Result<QuerySummary, ExecuteError<E>> {
        if page.is_empty() {
            return Ok(QuerySummary { total, emitted: 0 });
        }
        let mut emitted = 0;
        for (index, ordinal) in ordinals.take(page.end as usize).enumerate() {
            cancel.check()?;
            let ordinal = ordinal?;
            if (index as u64) < page.start {
                continue;
            }
            debug_assert!(ordinal < self.records.rows.len());
            emit(Hit {
                ordinal: ordinal as u64,
                record: &self.records.rows[ordinal],
                evidence: None,
            })
            .map_err(ExecuteError::Callback)?;
            emitted += 1;
        }
        cancel.check()?;
        assert_eq!(emitted, page.end - page.start);
        Ok(QuerySummary { total, emitted })
    }
}

pub(super) fn input_order(matches: &[SegmentHits]) -> impl Iterator<Item = usize> + '_ {
    matches
        .iter()
        .flat_map(|hits| hits.slots.iter().map(|slot| hits.segment.ordinal(slot)))
}
