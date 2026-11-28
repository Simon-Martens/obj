use crate::{
    Collection, IndexTarget,
    diagnostics::{AccessRoute, ExplainedTerm, Explanation, ScanReason, SortRoute},
    storage::Prepared,
};

use super::{Error, Query, sort, term::BoundTerm};

/// The validated predicate and the access method for each term, in caller order.
pub(super) struct Plan<'query> {
    pub(super) terms: Vec<PlannedTerm<'query>>,
    pub(super) sort: SortRoute,
    pub(super) program: &'query [Instruction],
}

/// A term paired with its index or resident-scan route.
pub(super) struct PlannedTerm<'query> {
    pub(super) predicate: &'query BoundTerm<'query>,
    pub(super) access: Result<(usize, Prepared<'query>), ScanReason>,
}

impl PlannedTerm<'_> {
    pub(super) fn route(&self) -> AccessRoute {
        match &self.access {
            Ok((index, query)) if query.check.is_some() => {
                AccessRoute::Candidates { index: *index }
            }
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
    terms: Vec<BoundTerm<'a>>,
    program: Vec<Instruction>,
}

pub(super) fn bind<'a>(query: &'a Query) -> Result<Bindings<'a>, Error> {
    let mut bindings = Bindings::default();
    for term in &query.terms {
        bindings.compile(term, 0)?;
    }
    Ok(bindings)
}
impl<'a> Bindings<'a> {
    fn compile(&mut self, term: &'a super::Term<'_>, depth: usize) -> Result<(), Error> {
        if depth > super::FILTER_DEPTH_MAX {
            return Err(Error::InvalidPredicate("filter nested too deeply"));
        }
        use super::Term;
        use Instruction::{Complement, Save};
        match term {
            Term::And(nodes) => {
                for node in nodes {
                    self.compile(node, depth + 1)?;
                }
            }
            Term::Not(node) => {
                self.program.push(Save);
                self.compile(node, depth + 1)?;
                self.program.push(Complement);
            }
            Term::Or(nodes) => {
                // De Morgan leaves only as-yet-unmatched slots for each next branch.
                self.program.push(Save);
                for node in nodes {
                    self.program.push(Save);
                    self.compile(node, depth + 1)?;
                    self.program.push(Complement);
                }
                self.program.push(Complement);
            }
            _ => {
                self.program.push(Instruction::Leaf(self.terms.len()));
                self.terms.push(BoundTerm::bind(term)?);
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
        let terms = bindings
            .terms
            .iter()
            .map(|predicate| PlannedTerm {
                predicate,
                access: self.choose_access(predicate),
            })
            .collect();
        sort::validate(query.sort.as_ref())?;
        let sort = match &query.sort {
            None => SortRoute::InputOrder,
            Some(sort) => {
                let index = self
                    .indexes
                    .iter()
                    .position(|index| index.can_order(&sort.path, self.segments.len()));
                index.map_or(SortRoute::Computed, |index| SortRoute::Indexed { index })
            }
        };
        Ok(Plan {
            terms,
            sort,
            program: &bindings.program,
        })
    }

    pub(super) fn describe_plan(&self, plan: &Plan<'_>) -> Explanation {
        let terms = plan
            .terms
            .iter()
            .enumerate()
            .map(|(term_index, term)| {
                let covered_segments = term
                    .route()
                    .index()
                    .map_or(0, |index| self.indexes[index].info.covered_segments);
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

    pub(super) fn segment_route(&self, route: AccessRoute, segment: u32) -> AccessRoute {
        match route.index() {
            Some(index) if self.indexes[index].info.covered_segments <= segment => {
                AccessRoute::Scan(ScanReason::UncoveredSegment)
            }
            _ => route,
        }
    }

    fn choose_access<'a>(
        &'a self,
        term: &'a BoundTerm<'_>,
    ) -> Result<(usize, Prepared<'a>), ScanReason> {
        let mut fallback = match term {
            BoundTerm::Compare { .. } => ScanReason::UnindexedPath,
            BoundTerm::Predicate(_) => ScanReason::UnindexedPath,
            BoundTerm::Fts(_) => ScanReason::TextIndexDisabled,
        };
        for (id, index) in self.indexes.iter().enumerate() {
            let matches = match (&index.info.target, term) {
                (IndexTarget::Field(field), BoundTerm::Compare { path, .. }) => field == *path,
                (IndexTarget::Field(field), BoundTerm::Predicate(p)) => field == p.path,
                (IndexTarget::WholeRecord, BoundTerm::Fts(_)) => true,
                _ => false,
            };
            if matches {
                match index.prepare(term) {
                    Ok(prepared) => return Ok((id, prepared)),
                    Err(reason) => fallback = reason,
                }
            }
        }
        Err(fallback)
    }
}
