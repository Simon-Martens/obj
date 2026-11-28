use crate::{
    Collection, IndexTarget,
    diagnostics::{AccessRoute, ExplainedTerm, Explanation, ScanReason, SortRoute},
    index::{Probe, Proof},
};

use super::{Error, Query, sort, term::BoundTerm};

/// The validated predicate and the access method for each term, in caller order.
pub(super) struct Plan<'query> {
    pub(super) terms: Vec<PlannedTerm<'query>>,
    pub(super) sort: SortRoute,
}

/// A term paired with its index or resident-scan route.
pub(super) struct PlannedTerm<'query> {
    pub(super) predicate: BoundTerm<'query>,
    pub(super) route: AccessRoute,
    pub(super) probe: Probe,
}

impl<R> Collection<'_, R> {
    /// Describe the query routes without performing lookups or resident scans.
    pub fn explain(&self, query: &Query) -> Result<Explanation, Error> {
        let plan = self.plan(query)?;
        Ok(self.describe_plan(&plan))
    }

    pub(super) fn plan<'query>(&self, query: &'query Query) -> Result<Plan<'query>, Error> {
        let terms = query
            .terms
            .iter()
            .map(|term| {
                let predicate = BoundTerm::bind(term)?;
                let route = self.choose_access(&predicate);
                Ok::<_, Error>(PlannedTerm {
                    predicate,
                    route,
                    probe: Probe::default(),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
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
        Ok(Plan { terms, sort })
    }

    pub(super) fn describe_plan(&self, plan: &Plan<'_>) -> Explanation {
        let terms = plan
            .terms
            .iter()
            .enumerate()
            .map(|(term_index, term)| {
                let covered_segments = term
                    .route
                    .index()
                    .map_or(0, |index| self.indexes[index].info.covered_segments);
                ExplainedTerm {
                    term_index,
                    route: term.route,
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

    fn choose_access(&self, term: &BoundTerm<'_>) -> AccessRoute {
        let index = match term {
            BoundTerm::Compare { path, .. } => self.indexes.iter().position(
                |index| matches!(&index.info.target, IndexTarget::Field(field) if field == *path),
            ),
            BoundTerm::Fts(_) => self
                .indexes
                .iter()
                .position(|index| index.info.literal_text),
        };
        let Some(index) = index else {
            let reason = match term {
                BoundTerm::Compare { .. } => ScanReason::UnindexedPath,
                BoundTerm::Fts(_) => ScanReason::TextIndexDisabled,
            };
            return AccessRoute::Scan(reason);
        };
        match self.indexes[index].proof(term) {
            Some(Proof::Exact) => AccessRoute::Exact { index },
            Some(Proof::Candidates) => AccessRoute::Candidates { index },
            None => AccessRoute::Scan(match term {
                BoundTerm::Compare { .. } => ScanReason::UnsupportedComparison,
                BoundTerm::Fts(_) => ScanReason::ShortNeedle,
            }),
        }
    }
}
