use crate::{
    Collection, IndexTarget,
    diagnostics::{AccessRoute, ExplainedTerm, Explanation, ScanReason, SortRoute},
    storage::{Prepared, SortBounds},
};
#[cfg(feature = "file-ingestion")]
use {super::file_filter::Evidence, crate::storage::Slots};

use super::{Error, Query, sort, term::BoundTerm};

pub(super) fn clock(query: &Query) -> i128 {
    query
        .now_utc_ns
        .unwrap_or_else(|| crate::DatetimeKey::from_system_time(std::time::SystemTime::now()).0)
}
/// The validated predicate and the access method for each term, in caller order.
pub(crate) struct Plan<'query> {
    #[cfg(feature = "file-ingestion")]
    pub(super) has_macros: bool,
    #[cfg(feature = "file-ingestion")]
    pub(super) now: i128,
    pub(super) terms: Vec<PlannedTerm<'query>>,
    pub(super) sort_bounds: SortBounds,
    pub(super) sort: SortRoute,
    pub(super) compiled: std::sync::Arc<[super::collation::CompiledSort]>,
    pub(super) expr: &'query FilterExpr,
}

/// A term paired with its index or resident-scan route.
pub(super) struct PlannedTerm<'query> {
    pub(super) predicate: &'query BoundTerm<'query>,
    pub(super) access: Result<(usize, Prepared<'query>), ScanReason>,
}

impl PlannedTerm<'_> {
    fn sort_bounds(&self, index: usize) -> Option<SortBounds> {
        let (source, prepared) = self.access.as_ref().ok()?;
        if *source == index {
            prepared.sort_bounds()
        } else {
            None
        }
    }

    pub(super) fn route(&self) -> AccessRoute {
        if let BoundTerm::Predicate(p) = self.predicate
            && p.catalog_only()
        {
            return AccessRoute::Metadata;
        }
        match &self.access {
            Ok((index, query)) if query.needs_verify() => AccessRoute::Candidates { index: *index },
            Ok((index, _)) => AccessRoute::Exact { index: *index },
            Err(reason) => AccessRoute::Scan(*reason),
        }
    }
}

/// Compiled Boolean filter tree shared by planning, resident execution, and file bounds.
/// Nested `Term::And` nodes are flattened into their enclosing `All`.
#[derive(Clone, Debug)]
pub(super) enum FilterExpr {
    All(Vec<Self>),
    Any(Vec<Self>),
    Not(Box<Self>),
    Leaf(usize),
}

#[cfg(feature = "file-ingestion")]
impl FilterExpr {
    /// True when the root expression is a flat conjunction of positive leaves (no `Not`/`Any`).
    pub(super) fn is_positive_conjunction(&self) -> bool {
        matches!(self, Self::All(nodes) if nodes.iter().all(|n| matches!(n, Self::Leaf(_))))
    }
    pub(super) fn bounds(&self, evidence: &[Evidence], count: u32) -> (Slots, Slots) {
        match self {
            Self::Leaf(i) => match &evidence[*i] {
                Evidence::Scan => (Slots::default(), Slots::all(count)),
                Evidence::Exact(set) => (set.clone(), set.clone()),
                Evidence::Candidates(set) => (Slots::default(), set.clone()),
            },
            Self::Not(child) => {
                let (low, high) = child.bounds(evidence, count);
                let mut certain = Slots::all(count);
                certain.subtract(&high);
                let mut possible = Slots::all(count);
                possible.subtract(&low);
                (certain, possible)
            }
            Self::All(terms) => {
                let Some((first, rest)) = terms.split_first() else {
                    return (Slots::all(count), Slots::all(count));
                };
                let (mut low, mut high) = first.bounds(evidence, count);
                for term in rest {
                    if high.is_empty() {
                        break;
                    }
                    let (l, h) = term.bounds(evidence, count);
                    low.intersect(&l);
                    high.intersect(&h);
                }
                (low, high)
            }
            Self::Any(terms) => {
                let mut low = Slots::default();
                let mut high = Slots::default();
                for term in terms {
                    let (l, h) = term.bounds(evidence, count);
                    low.union(&l);
                    high.union(&h);
                }
                (low, high)
            }
        }
    }

    pub(super) fn eval_partial(
        &self,
        check: &mut impl FnMut(usize) -> Result<Option<bool>, Error>,
    ) -> Result<Option<bool>, Error> {
        match self {
            Self::Leaf(i) => check(*i),
            Self::Not(t) => Ok(t.eval_partial(check)?.map(|b| !b)),
            Self::All(ts) => {
                let mut unknown = false;
                for t in ts {
                    match t.eval_partial(check)? {
                        Some(false) => return Ok(Some(false)),
                        Some(true) => {}
                        None => unknown = true,
                    }
                }
                Ok((!unknown).then_some(true))
            }
            Self::Any(ts) => {
                let mut unknown = false;
                for t in ts {
                    match t.eval_partial(check)? {
                        Some(true) => return Ok(Some(true)),
                        Some(false) => {}
                        None => unknown = true,
                    }
                }
                Ok((!unknown).then_some(false))
            }
        }
    }

    pub(super) fn matches(
        &self,
        check: &mut impl FnMut(usize) -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        match self {
            Self::Leaf(i) => check(*i),
            Self::Not(t) => Ok(!t.matches(check)?),
            Self::All(ts) => {
                for t in ts {
                    if !t.matches(check)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Self::Any(ts) => {
                for t in ts {
                    if t.matches(check)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }
}

/// Leaves in source order and the Boolean operations connecting them.
pub(super) struct Bindings<'a> {
    #[cfg(feature = "file-ingestion")]
    has_macros: bool,
    #[cfg(feature = "file-ingestion")]
    now: i128,
    pub(super) terms: Vec<BoundTerm<'a>>,
    pub(super) expr: FilterExpr,
}

pub(super) fn bind<'a>(query: &'a Query) -> Result<Bindings<'a>, Error> {
    bind_query(query, false)
}

#[cfg(feature = "file-ingestion")]
pub(super) fn bind_file<'a>(query: &'a Query) -> Result<Bindings<'a>, Error> {
    bind_query(query, true)
}

const FILE_REQUIRED: Error =
    Error::InvalidPredicate("metadata fields require a file-backed collection");

fn bind_query<'a>(query: &'a Query, file: bool) -> Result<Bindings<'a>, Error> {
    if !file && query.sort.iter().any(|s| s.path.metadata().is_some()) {
        return Err(FILE_REQUIRED);
    }
    bind_terms(&query.terms, file, clock(query))
}

/// Compile membership independently of ordering for dictionary scopes.
pub(super) fn bind_terms<'a>(
    terms: &'a [super::Term<'_>],
    file: bool,
    now: i128,
) -> Result<Bindings<'a>, Error> {
    let mut bindings = Bindings {
        #[cfg(feature = "file-ingestion")]
        has_macros: false,
        #[cfg(feature = "file-ingestion")]
        now,
        terms: Vec::new(),
        expr: FilterExpr::All(Vec::new()),
    };
    let mut root = Vec::with_capacity(terms.len());
    bindings.compile_conjunction(terms, 0, file, now, &mut root)?;
    bindings.expr = FilterExpr::All(root);
    Ok(bindings)
}
impl<'a> Bindings<'a> {
    fn compile_conjunction<'q>(
        &mut self,
        terms: &'a [super::Term<'q>],
        depth: usize,
        file: bool,
        now: i128,
        out: &mut Vec<FilterExpr>,
    ) -> Result<(), Error> {
        for term in terms {
            if let super::Term::And(nodes) = term {
                if depth > super::FILTER_DEPTH_MAX {
                    return Err(Error::InvalidPredicate("filter nested too deeply"));
                }
                self.compile_conjunction(nodes, depth + 1, file, now, out)?;
            } else {
                out.push(self.compile_node(term, depth, file, now)?);
            }
        }
        Ok(())
    }
    fn compile_node<'q>(
        &mut self,
        term: &'a super::Term<'q>,
        depth: usize,
        file: bool,
        now: i128,
    ) -> Result<FilterExpr, Error> {
        if depth > super::FILTER_DEPTH_MAX {
            return Err(Error::InvalidPredicate("filter nested too deeply"));
        }
        use super::Term;
        match term {
            Term::And(nodes) => {
                let mut flat = Vec::with_capacity(nodes.len());
                self.compile_conjunction(nodes, depth + 1, file, now, &mut flat)?;
                Ok(FilterExpr::All(flat))
            }
            Term::Not(node) => Ok(FilterExpr::Not(Box::new(self.compile_node(
                node,
                depth + 1,
                file,
                now,
            )?))),
            Term::Or(nodes) => {
                let mut branches = Vec::with_capacity(nodes.len());
                for node in nodes {
                    branches.push(self.compile_node(node, depth + 1, file, now)?);
                }
                Ok(FilterExpr::Any(branches))
            }
            _ => {
                if !file
                    && let Term::Predicate { path, operand, .. }
                    | Term::ModifiedPredicate { path, operand, .. } = term
                    && (path.metadata().is_some()
                        || matches!(operand, super::Operand::Field(t) if t.metadata().is_some()))
                {
                    return Err(FILE_REQUIRED);
                }
                #[cfg(feature = "file-ingestion")]
                {
                    self.has_macros |= matches!(
                        term,
                        Term::Predicate {
                            operand: super::Operand::Literal(crate::Literal::TemporalMacro(_)),
                            ..
                        }
                    );
                }
                let idx = self.terms.len();
                self.terms.push(BoundTerm::bind_with(term, now)?);
                Ok(FilterExpr::Leaf(idx))
            }
        }
    }
}

impl<R> Collection<'_, R> {
    /// Describe the query routes without performing lookups or resident scans.
    pub fn explain(&self, query: &Query) -> Result<Explanation, Error> {
        let terms = bind(query)?;
        let plan = self.plan(query, &terms)?;
        Ok(self.describe_plan(&plan))
    }

    pub(super) fn plan<'a>(
        &'a self,
        query: &Query,
        bindings: &'a Bindings<'a>,
    ) -> Result<Plan<'a>, Error> {
        plan_indexes(&self.indexes, self.segments.len(), query, bindings)
    }

    pub(super) fn describe_plan(&self, plan: &Plan<'_>) -> Explanation {
        describe_plan(&self.indexes, plan)
    }

    pub(super) fn segment_route(&self, route: AccessRoute, segment: u32) -> AccessRoute {
        match route.index() {
            Some(index) if self.indexes[index].info.covered_segments <= segment => {
                AccessRoute::Scan(ScanReason::UncoveredSegment)
            }
            _ => route,
        }
    }
}

pub(super) fn describe_plan(indexes: &[crate::index::Index], plan: &Plan<'_>) -> Explanation {
    let terms = plan
        .terms
        .iter()
        .enumerate()
        .map(|(term_index, term)| {
            let covered_segments = term
                .route()
                .index()
                .map_or(0, |index| indexes[index].info.covered_segments);
            ExplainedTerm {
                term_index,
                route: term.route(),
                covered_segments,
            }
        })
        .collect();
    Explanation {
        terms,
        sort: plan.sort,
    }
}

pub(super) fn plan_indexes<'a>(
    indexes: &'a [crate::index::Index],
    segment_count: usize,
    query: &Query,
    bindings: &'a Bindings<'a>,
) -> Result<Plan<'a>, Error> {
    for predicate in &bindings.terms {
        if let Some(name) = predicate.fts_index() {
            let exists = indexes
                .iter()
                .any(|idx| matches!(&idx.info.target, IndexTarget::Fts(target) if target == name));
            if !exists {
                return Err(Error::UnknownFtsIndex(name.to_owned()));
            }
        }
    }
    let terms: Vec<_> = bindings
        .terms
        .iter()
        .map(|predicate| PlannedTerm {
            predicate,
            access: choose_access(indexes, predicate),
        })
        .collect();
    let compiled = sort::validate(&query.sort)?.into();
    let sort = match query.sort.first() {
        None => SortRoute::InputOrder,
        Some(sort) if sort.path.metadata().is_some() => {
            if query.sort.iter().all(|s| s.path.metadata().is_some()) {
                SortRoute::Metadata
            } else {
                SortRoute::MetadataPrefix
            }
        }
        Some(sort) if sort.collation.is_some() => SortRoute::Computed,
        Some(sort) => {
            let index = indexes.iter().position(|index| {
                index.can_order(sort.path.data().expect("data sort"), segment_count)
            });
            match index {
                None => SortRoute::Computed,
                Some(index) if query.sort.len() == 1 => SortRoute::Indexed { index },
                Some(index) => SortRoute::IndexedPrefix { index },
            }
        }
    };
    let sort_bounds = derive_sort_bounds(sort, &terms, &bindings.expr);
    Ok(Plan {
        sort_bounds,
        #[cfg(feature = "file-ingestion")]
        has_macros: bindings.has_macros,
        #[cfg(feature = "file-ingestion")]
        now: bindings.now,
        compiled,
        terms,
        sort,
        expr: &bindings.expr,
    })
}

/// Only top-level conjunctive leaves imply a valid bound on the sorted index.
fn derive_sort_bounds(sort: SortRoute, terms: &[PlannedTerm<'_>], expr: &FilterExpr) -> SortBounds {
    let (SortRoute::Indexed { index } | SortRoute::IndexedPrefix { index }) = sort else {
        return SortBounds::Unbounded;
    };
    let FilterExpr::All(nodes) = expr else {
        return SortBounds::Unbounded;
    };
    let mut bounds = SortBounds::Unbounded;
    for node in nodes {
        if let FilterExpr::Leaf(leaf) = *node
            && let Some(term_bounds) = terms[leaf].sort_bounds(index)
        {
            bounds = bounds.intersect(term_bounds);
        }
    }
    bounds
}

fn choose_access<'a>(
    indexes: &'a [crate::index::Index],
    term: &'a BoundTerm<'_>,
) -> Result<(usize, Prepared<'a>), ScanReason> {
    if matches!(term, BoundTerm::Predicate(p) if p.has_metadata()) {
        return Err(ScanReason::UnindexedPath);
    }
    let mut fallback = match term {
        BoundTerm::Predicate(_) => ScanReason::UnindexedPath,
        BoundTerm::Regex { .. } | BoundTerm::Fts(_) => ScanReason::TextIndexDisabled,
    };
    for (id, index) in indexes.iter().enumerate() {
        let matches = match (&index.info.target, term) {
            (IndexTarget::Field(field), BoundTerm::Predicate(p)) => field == p.path,
            (IndexTarget::WholeRecord, BoundTerm::Regex { .. } | BoundTerm::Fts(_)) => {
                term.fts_index().is_none()
            }
            (IndexTarget::Fts(name), _) => term.fts_index() == Some(name.as_str()),
            _ => false,
        };
        if matches {
            match index.prepare(term) {
                Ok(prepared) => return Ok((id, prepared)),
                // Mixed native/text fields evaluate quoted literals against both families.
                // Keep the scanner route selected by the field dictionary.
                Err(reason)
                    if matches!(term, BoundTerm::Predicate(p)
                    if matches!(p.literal(), Some(super::term::BoundValue::Text(_))))
                        && index
                            .field_index()
                            .is_some_and(|field| field.domain_flags != 0) =>
                {
                    return Err(reason);
                }
                Err(reason) => fallback = reason,
            }
        }
    }
    if matches!(term, BoundTerm::Predicate(_)) {
        for (id, index) in indexes.iter().enumerate() {
            if index.info.target == IndexTarget::WholeRecord
                && let Ok(prepared) = index.prepare(term)
            {
                assert!(prepared.needs_verify());
                return Ok((id, prepared));
            }
        }
    }
    Err(fallback)
}
