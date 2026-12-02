use crate::{
    Collection, IndexTarget,
    diagnostics::{AccessRoute, ExplainedTerm, Explanation, ScanReason, SortRoute},
    storage::{Prepared, SortBounds},
};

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
    pub(super) program: &'query [Instruction],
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

/// Segment-local bitmap instructions. Complement is relative to the saved
/// input mask, so rows excluded by an enclosing conjunction cannot reappear.
#[derive(Clone, Copy)]
pub(super) enum Instruction {
    Leaf(usize),
    Save,
    Complement,
}

/// Leaves in source order and the Boolean operations connecting them.
#[derive(Default)]
pub(super) struct Bindings<'a> {
    #[cfg(feature = "file-ingestion")]
    has_macros: bool,
    #[cfg(feature = "file-ingestion")]
    now: i128,
    pub(super) terms: Vec<BoundTerm<'a>>,
    program: Vec<Instruction>,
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
        now,
        ..Default::default()
    };
    for term in terms {
        bindings.compile(term, 0, file, now)?;
    }
    Ok(bindings)
}
impl<'a> Bindings<'a> {
    fn compile<'q>(
        &mut self,
        term: &'a super::Term<'q>,
        depth: usize,
        file: bool,
        now: i128,
    ) -> Result<(), Error> {
        if depth > super::FILTER_DEPTH_MAX {
            return Err(Error::InvalidPredicate("filter nested too deeply"));
        }
        use super::Term;
        use Instruction::{Complement, Save};
        match term {
            Term::And(nodes) => {
                for node in nodes {
                    self.compile(node, depth + 1, file, now)?;
                }
            }
            Term::Not(node) => {
                self.program.push(Save);
                self.compile(node, depth + 1, file, now)?;
                self.program.push(Complement);
            }
            Term::Or(nodes) => {
                // De Morgan leaves only as-yet-unmatched slots for each next branch.
                self.program.push(Save);
                for node in nodes {
                    self.program.push(Save);
                    self.compile(node, depth + 1, file, now)?;
                    self.program.push(Complement);
                }
                self.program.push(Complement);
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
                self.program.push(Instruction::Leaf(self.terms.len()));
                self.terms.push(BoundTerm::bind_with(term, now)?);
            }
        }
        Ok(())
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
    let sort_bounds = derive_sort_bounds(sort, &terms, &bindings.program);
    Ok(Plan {
        sort_bounds,
        #[cfg(feature = "file-ingestion")]
        has_macros: bindings.has_macros,
        #[cfg(feature = "file-ingestion")]
        now: bindings.now,
        compiled,
        terms,
        sort,
        program: &bindings.program,
    })
}

/// NOT and OR enclose their leaves in Save..Complement, so only depth zero implies a bound.
fn derive_sort_bounds(
    sort: SortRoute,
    terms: &[PlannedTerm<'_>],
    program: &[Instruction],
) -> SortBounds {
    let (SortRoute::Indexed { index } | SortRoute::IndexedPrefix { index }) = sort else {
        return SortBounds::Unbounded;
    };
    let mut bounds = SortBounds::Unbounded;
    let mut depth: usize = 0;
    for instruction in program {
        match *instruction {
            Instruction::Save => depth += 1,
            Instruction::Complement => {
                assert!(depth > 0);
                depth -= 1;
            }
            Instruction::Leaf(leaf)
                if depth == 0
                    && let Some(term_bounds) = terms[leaf].sort_bounds(index) =>
            {
                bounds = bounds.intersect(term_bounds);
            }
            Instruction::Leaf(_) => {}
        }
    }
    assert_eq!(depth, 0);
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
        BoundTerm::Regex(_) | BoundTerm::Fts(_) => ScanReason::TextIndexDisabled,
    };
    for (id, index) in indexes.iter().enumerate() {
        let matches = match (&index.info.target, term) {
            (IndexTarget::Field(field), BoundTerm::Predicate(p)) => field == p.path,
            (IndexTarget::WholeRecord, BoundTerm::Regex(_) | BoundTerm::Fts(_)) => true,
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
