//! Establish certain and possible matches from indexes before requesting source bytes.
use super::{plan::Plan, term::BoundTerm};
use crate::{
    Error, Query, Record, Term, helpers::TextFinder, index::Index, ingestion::FileHit,
    model::ScalarKey, storage::Slots,
};
use std::{borrow::Cow, sync::Arc};

/// A leaf's posting set in one segment. An absent set requires source verification.
pub(crate) enum Evidence {
    Scan,
    Exact(Slots),
    Candidates(Slots),
}

impl Evidence {
    fn truth(&self, slot: u32) -> Option<bool> {
        match self {
            Self::Scan => None,
            Self::Exact(set) => Some(set.contains(slot)),
            Self::Candidates(set) => {
                if set.contains(slot) {
                    None
                } else {
                    Some(false)
                }
            }
        }
    }
}

/// In a positive conjunction every previous indexed leaf is a necessary condition.
/// A single field posting can be lent directly to the text index.
fn conjunction_input(terms: &[Evidence]) -> Option<Cow<'_, Slots>> {
    let mut sets = terms.iter().filter_map(|term| match term {
        Evidence::Exact(s) | Evidence::Candidates(s) => Some(s),
        Evidence::Scan => None,
    });
    let mut input = Cow::Borrowed(sets.next()?);
    for s in sets {
        if input.is_empty() {
            break;
        }
        input.to_mut().intersect(s);
    }
    Some(input)
}

/// Structure shared by bitmap selection and short-circuit verification of one candidate.
enum Expr {
    All(Vec<Self>),
    Any(Vec<Self>),
    Not(Box<Self>),
    Leaf(usize),
}
impl Expr {
    fn compile(term: &Term, next: &mut usize) -> Self {
        match term {
            Term::And(terms) => Self::All(terms.iter().map(|t| Self::compile(t, next)).collect()),
            Term::Or(terms) => Self::Any(terms.iter().map(|t| Self::compile(t, next)).collect()),
            Term::Not(t) => Self::Not(Box::new(Self::compile(t, next))),
            _ => {
                let i = *next;
                *next += 1;
                Self::Leaf(i)
            }
        }
    }

    fn bounds(&self, evidence: &[Evidence], count: u32) -> (Slots, Slots) {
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
                let mut low = Slots::all(count);
                let mut high = low.clone();
                for term in terms {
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

    fn matches(&self, check: &mut impl FnMut(usize) -> Result<bool, Error>) -> Result<bool, Error> {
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

/// Query-wide immutable state owned by the asynchronous scan workers.
pub(crate) struct FileFilter {
    pub query: Arc<Query<'static>>,
    expr: Expr,
    pub evidence: Vec<Vec<Evidence>>,
    finders: Vec<Option<TextFinder>>,
}
impl FileFilter {
    pub fn new(
        query: Arc<Query<'static>>,
        plan: &Plan<'_>,
        indexes: &[Index],
        segments: usize,
    ) -> Result<Self, Error> {
        let mut next = 0;
        let expr = Expr::All(
            query
                .terms
                .iter()
                .map(|t| Expr::compile(t, &mut next))
                .collect(),
        );
        let positive_conjunction = plan
            .program
            .iter()
            .all(|i| matches!(i, super::plan::Instruction::Leaf(_)));
        let evidence = (0..segments)
            .map(|segment| segment_evidence(plan, indexes, segment, positive_conjunction))
            .collect::<Result<_, _>>()?;
        let finders = plan
            .terms
            .iter()
            .map(|t| match t.predicate {
                BoundTerm::Fts(n) => TextFinder::new(n.literal, n.case).map(Some),
                _ => Ok(None),
            })
            .collect::<Result<_, Error>>()?;
        Ok(Self {
            query,
            expr,
            evidence,
            finders,
        })
    }
    pub fn bindings(&self) -> Result<Vec<BoundTerm<'_>>, Error> {
        Ok(super::plan::bind(&self.query)?.terms)
    }
    pub fn bounds(&self, s: usize, count: u32) -> (Slots, Slots) {
        self.expr.bounds(&self.evidence[s], count)
    }
}

/// Once a necessary term excludes a segment, every row in that conjunction is decided.
fn segment_evidence(
    plan: &Plan<'_>,
    indexes: &[Index],
    segment: usize,
    positive_conjunction: bool,
) -> Result<Vec<Evidence>, Error> {
    let mut terms = Vec::with_capacity(plan.terms.len());
    let mut prefix = 0;
    for term in &plan.terms {
        let proof = match &term.access {
            Ok((index, prepared)) if segment < indexes[*index].info.covered_segments as usize => {
                let input = if positive_conjunction && prepared.accepts_input() {
                    conjunction_input(&terms[prefix..])
                } else {
                    None
                };
                if input.as_deref().is_some_and(Slots::is_empty) {
                    break;
                }
                let slots = prepared
                    .lookup(segment, input.as_deref())?
                    .ok_or_else(|| Error::Storage("missing covered segment".into()))?
                    .into_owned();
                if positive_conjunction && slots.is_empty() {
                    break;
                }
                if input.is_some() {
                    // This result includes the prefix used as input to the index.
                    prefix = terms.len();
                }
                if prepared.needs_verify() {
                    Evidence::Candidates(slots)
                } else {
                    Evidence::Exact(slots)
                }
            }
            _ => Evidence::Scan,
        };
        terms.push(proof);
    }
    terms.resize_with(plan.terms.len(), || Evidence::Exact(Slots::default()));
    Ok(terms)
}

/// Keys required in this scan pass. Suffix scans receive already verified ordinals.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScanSort {
    None,
    All,
    SuffixOnly,
}

/// All residual predicates and the optional sort for one borrowed candidate.
pub struct ScanQuery<'a> {
    pub(crate) filter: &'a FileFilter,
    pub(crate) bindings: &'a [BoundTerm<'a>],
    pub(crate) segment: usize,
    pub(crate) slot: u32,
    pub(crate) sort: ScanSort,
    pub(crate) hit: FileHit<'a>,
}
/// The result of checking a candidate with its optional computed ordering key.
pub struct ScanResult(pub(crate) Option<Result<Box<[Option<ScalarKey>]>, Error>>);

impl ScanQuery<'_> {
    pub fn query(&self) -> &Query<'_> {
        &self.filter.query
    }
    pub fn hit(&self) -> &FileHit<'_> {
        &self.hit
    }

    /// Evaluate all remaining conditions on this decoded record and extract a key if it matches.
    pub fn evaluate(&self, row: &dyn Record, scratch: &mut String) -> Result<ScanResult, Error> {
        self.evaluate_terms(row, |i| self.bindings[i].matches(row, scratch))
    }

    /// Use a format-specific SIMD text scanner over the same decoded record.
    pub fn evaluate_with_text(
        &self,
        row: &dyn Record,
        scratch: &mut String,
        mut text: impl FnMut(&TextFinder, &mut String) -> Result<bool, Error>,
    ) -> Result<ScanResult, Error> {
        self.evaluate_terms(row, |i| match &self.filter.finders[i] {
            Some(f) => text(f, scratch),
            None => self.bindings[i].matches(row, scratch),
        })
    }
    fn evaluate_terms(
        &self,
        row: &dyn Record,
        mut term: impl FnMut(usize) -> Result<bool, Error>,
    ) -> Result<ScanResult, Error> {
        if self.sort != ScanSort::SuffixOnly
            && !self
                .filter
                .expr
                .matches(
                    &mut |i| match self.filter.evidence[self.segment][i].truth(self.slot) {
                        Some(yes) => Ok(yes),
                        None => term(i),
                    },
                )?
        {
            return Ok(ScanResult(None));
        }
        let sorts = match self.sort {
            ScanSort::None => &[][..],
            ScanSort::All => &self.filter.query.sort,
            ScanSort::SuffixOnly => &self.filter.query.sort[1..],
        };
        // Keep errors until pagination establishes that ordering is required.
        let keys = sorts
            .iter()
            .map(|sort| {
                let mut key = None;
                sort.path.visit(row, |value| {
                    let scalar = ScalarKey::from_value(value)?;
                    if scalar >= ScalarKey::EmptyArray {
                        return Err(Error::ContainerSortKey {
                            ordinal: self.hit.ordinal,
                        });
                    }
                    key = Some(scalar);
                    Ok(())
                })?;
                Ok(key)
            })
            .collect();
        Ok(ScanResult(Some(keys)))
    }
}
