use std::{ops::Range, time::Instant};

use crate::{
    Collection, ExecuteError,
    diagnostics::{AccessRoute, QueryDiagnostics, SegmentObservation, SortRoute, TermWork, Trace},
    segmentation::SegmentRange,
    storage::Slots,
};

use super::{
    Error, Hit, Query, QuerySummary, merge,
    plan::{FilterExpr, Plan, PlannedTerm, bind},
    sort,
};

/// Page of borrowed resident hits paired with its exact query summary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollectionPage<'a, R> {
    pub summary: QuerySummary,
    pub hits: Vec<Hit<'a, R>>,
}

/// Fluent query runner bound to a resident [`Collection`].
pub struct CollectionQuery<'col, 'rec, 'q, R> {
    collection: &'col Collection<'rec, R>,
    query: std::borrow::Cow<'q, Query<'q>>,
    schema: Option<(&'q crate::CompiledSchema, crate::SchemaOptions)>,
    evidence: Option<crate::EvidenceOptions>,
    cancel: crate::CancelToken,
}

impl<'rec, R> Collection<'rec, R> {
    /// Start a fluent query execution against this resident collection.
    pub fn query<'col, 'q>(&'col self, query: &'q Query<'q>) -> CollectionQuery<'col, 'rec, 'q, R> {
        CollectionQuery {
            collection: self,
            query: std::borrow::Cow::Borrowed(query),
            schema: None,
            evidence: None,
            cancel: crate::CancelToken::none(),
        }
    }

    /// Parse a query string and start a fluent query execution against this collection.
    pub fn parse_query<'col>(
        &'col self,
        input: &str,
    ) -> Result<CollectionQuery<'col, 'rec, 'static, R>, Error> {
        Ok(CollectionQuery {
            collection: self,
            query: std::borrow::Cow::Owned(Query::parse(input)?),
            schema: None,
            evidence: None,
            cancel: crate::CancelToken::none(),
        })
    }
}

impl<'col, 'rec, 'q, R> CollectionQuery<'col, 'rec, 'q, R> {
    /// Set the number of matching records to skip.
    pub fn offset(mut self, offset: u64) -> Self {
        self.query.to_mut().offset = offset;
        self
    }

    /// Cap the number of records emitted in the page.
    pub fn limit(mut self, limit: u64) -> Self {
        self.query.to_mut().limit = Some(limit);
        self
    }

    /// Set or clear the page limit.
    pub fn limit_opt(mut self, limit: Option<u64>) -> Self {
        self.query.to_mut().limit = limit;
        self
    }

    /// Attach a runtime schema before ranking or to the delivered page.
    pub fn schema(
        mut self,
        schema: &'q crate::CompiledSchema,
        options: crate::SchemaOptions,
    ) -> Self {
        self.schema = Some((schema, options));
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

    /// Execute and stream hits to a fallible callback.
    pub fn try_for_each<E>(
        self,
        emit: impl FnMut(Hit<'rec, R>) -> Result<(), E>,
    ) -> Result<QuerySummary, ExecuteError<E>> {
        let query = self.query.as_ref();
        if let Some((schema, options)) = self.schema {
            return self.collection.execute_schema(
                query,
                schema,
                &options,
                self.evidence,
                None,
                &self.cancel,
                emit,
            );
        }
        match self.evidence {
            Some(options) => {
                self.collection
                    .execute_with_evidence_inner(query, options, &self.cancel, emit)
            }
            None => self.collection.execute_inner(query, &self.cancel, emit),
        }
    }

    /// Execute and stream hits to an infallible callback.
    pub fn for_each(self, mut emit: impl FnMut(Hit<'rec, R>)) -> Result<QuerySummary, Error> {
        match self.try_for_each(|hit| {
            emit(hit);
            Ok::<_, std::convert::Infallible>(())
        }) {
            Ok(summary) => Ok(summary),
            Err(ExecuteError::Query(err)) => Err(err),
            Err(ExecuteError::Callback(never)) => match never {},
        }
    }

    /// Execute and collect the page of borrowed hits plus exact summary.
    pub fn collect(self) -> Result<CollectionPage<'rec, R>, Error> {
        let mut hits = Vec::new();
        let summary = self.for_each(|hit| hits.push(hit))?;
        assert_eq!(hits.len() as u64, summary.emitted);
        Ok(CollectionPage { summary, hits })
    }

    /// Count all matching records without emitting any page hits.
    pub fn count(self) -> Result<u64, Error> {
        let summary = self.limit(0).evidence_opt(None).for_each(|_| {})?;
        assert_eq!(summary.emitted, 0);
        Ok(summary.total)
    }

    /// Execute with full diagnostics and stream hits to a fallible callback.
    ///
    /// # Panics
    /// Panics if match evidence is enabled.
    pub fn try_diagnostics<E>(
        self,
        emit: impl FnMut(Hit<'rec, R>) -> Result<(), E>,
    ) -> Result<QueryDiagnostics, ExecuteError<E>> {
        assert!(
            self.evidence.is_none(),
            "diagnostics cannot be combined with evidence"
        );
        if let Some((schema, options)) = self.schema {
            let start = Instant::now();
            let query = self.query.as_ref();
            let explanation = self.collection.explain(query)?;
            let mut trace = Trace::new(explanation.terms.len());
            let mut emit = emit;
            let mut first = None;
            let summary = self.collection.execute_schema(
                query,
                schema,
                &options,
                None,
                Some(&mut trace),
                &self.cancel,
                |hit| {
                    first.get_or_insert_with(|| start.elapsed().as_nanos());
                    emit(hit)
                },
            )?;
            return Ok(trace.finish(explanation, summary, first, start.elapsed().as_nanos()));
        }
        self.collection
            .execute_with_diagnostics_inner(self.query.as_ref(), &self.cancel, emit)
    }

    /// Execute with full diagnostics and stream hits to an infallible callback.
    ///
    /// # Panics
    /// Panics if match evidence is enabled.
    pub fn diagnostics(
        self,
        mut emit: impl FnMut(Hit<'rec, R>),
    ) -> Result<QueryDiagnostics, Error> {
        match self.try_diagnostics(|hit| {
            emit(hit);
            Ok::<_, std::convert::Infallible>(())
        }) {
            Ok(diag) => Ok(diag),
            Err(ExecuteError::Query(err)) => Err(err),
            Err(ExecuteError::Callback(never)) => match never {},
        }
    }
}

/// The exact surviving slots of one segment, in its original coordinates.
pub(crate) struct SegmentHits {
    pub(crate) segment: SegmentRange,
    pub(crate) slots: Slots,
}

impl<'a, R> Collection<'a, R> {
    /// Execute with request-scoped cooperative cancellation.
    fn execute_inner<E>(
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

    /// Attach evidence with request-scoped cooperative cancellation.
    fn execute_with_evidence_inner<E>(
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

    /// Execute with request-scoped cooperative cancellation.
    fn execute_with_diagnostics_inner<E>(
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
        self.rank_matches(cancel, query, plan, matches, emit)
    }
    fn rank_matches<E>(
        &self,
        cancel: &crate::CancelToken,
        query: &Query,
        plan: &Plan<'_>,
        matches: Vec<SegmentHits>,
        emit: impl FnMut(Hit<'a, R>) -> Result<(), E>,
    ) -> Result<QuerySummary, ExecuteError<E>> {
        let total: u64 = matches.iter().map(|hits| hits.slots.len()).sum();
        let bounds = super::pager::page_bounds(total, query.offset, query.limit);
        let page = bounds.start as u64..bounds.end() as u64;
        let start = bounds.start as u64;
        let count = bounds.count as u64;
        if bounds.is_empty() {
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
                let buckets = merge::prefix_buckets(
                    cancel,
                    &self.indexes[index],
                    &plan.sort_bounds,
                    matches,
                    query.sort[0].direction,
                    start as usize,
                    count as usize,
                )?;
                let ordinals = self.prefix_ordinals(
                    cancel,
                    buckets,
                    &query.sort,
                    &plan.compiled,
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

    fn prefix_ordinals(
        &self,
        cancel: &crate::CancelToken,
        buckets: Vec<merge::PrefixBucket>,
        sorts: &[crate::Sort],
        compiled: &[super::collation::CompiledSort],
        count: usize,
    ) -> Result<Vec<usize>, Error> {
        let mut ordinals = Vec::with_capacity(count);
        for bucket in buckets {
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
        let mut folded = super::TextScratch::default();
        let mut matches = Vec::with_capacity(self.segments.len());
        for &segment in &self.segments {
            let mut eval = SegmentEval {
                collection: self,
                cancel,
                plan,
                segment,
                folded: &mut folded,
                trace: trace.as_deref_mut(),
            };
            let slots = eval.eval_expr(plan.expr, Slots::all(segment.count()))?;
            let hits = SegmentHits { segment, slots };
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
        folded: &mut super::TextScratch,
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
        folded: &mut super::TextScratch,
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
                validation: None,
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

/// State shared by all filter nodes evaluated against one resident segment.
struct SegmentEval<'a, 'rec, 'q, R> {
    collection: &'a Collection<'rec, R>,
    cancel: &'a crate::CancelToken,
    plan: &'a Plan<'q>,
    segment: SegmentRange,
    folded: &'a mut super::TextScratch,
    trace: Option<&'a mut Trace>,
}

impl<R> SegmentEval<'_, '_, '_, R> {
    fn eval_expr(&mut self, expr: &FilterExpr, mut input: Slots) -> Result<Slots, Error> {
        self.cancel.check()?;
        match expr {
            FilterExpr::Leaf(i) => return self.eval_leaf(*i, input),
            FilterExpr::All(nodes) => {
                for node in nodes {
                    input = self.eval_expr(node, input)?;
                }
            }
            FilterExpr::Not(child) => {
                let hits = self.eval_expr(child, input.clone())?;
                input.subtract(&hits);
            }
            FilterExpr::Any(nodes) => {
                // A later branch observes only the slots earlier branches left unmatched.
                let mut remaining = input.clone();
                for node in nodes {
                    let matched = self.eval_expr(node, remaining.clone())?;
                    remaining.subtract(&matched);
                }
                input.subtract(&remaining);
            }
        }
        Ok(input)
    }

    fn eval_leaf(&mut self, term_index: usize, input: Slots) -> Result<Slots, Error> {
        let term = &self.plan.terms[term_index];
        let segment = self.segment;
        let route = self.collection.segment_route(term.route(), segment.index());
        let skipped = input.is_empty();
        let mut hits = SegmentHits {
            segment,
            slots: input,
        };
        let mut work = TermWork::default();
        if !skipped {
            if self.trace.is_some() {
                work.input_slots = hits.slots.len();
            }
            self.collection.apply(
                self.cancel,
                term,
                route,
                &mut hits,
                self.folded,
                self.trace.as_ref().map(|_| &mut work),
            )?;
        }
        if let Some(trace) = self.trace.as_deref_mut() {
            work.output_slots = hits.slots.len();
            trace.observe(SegmentObservation {
                term_index,
                segment_index: segment.index(),
                route,
                skipped,
                work,
            });
        }
        Ok(hits.slots)
    }
}

#[path = "resident_schema.rs"]
mod resident_schema;
