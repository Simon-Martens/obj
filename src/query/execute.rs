use crate::{
    Collection, ExecuteError,
    index::{Index, Proof},
    segmentation::Segment,
    storage::Slots,
};

use super::{Error, Hit, Query, QuerySummary, merge, sort, term::BoundTerm};

/// A bound semantic predicate with the index operation chosen for it.
struct PlannedTerm<'collection, 'query> {
    term: BoundTerm<'query>,
    index: Option<(&'collection Index, Proof)>,
}

/// The exact surviving slots of one segment, in its original coordinates.
pub(super) struct SegmentHits {
    pub(super) segment: Segment,
    pub(super) slots: Slots,
}

impl<'records> Collection<'records> {
    /// Evaluate the conjunction and deliver borrowed records in page order.
    pub fn execute<E>(
        &self,
        query: &Query,
        emit: impl FnMut(Hit<'records>) -> Result<(), E>,
    ) -> Result<QuerySummary, ExecuteError<E>> {
        let terms = query
            .terms
            .iter()
            .map(|term| {
                let term = BoundTerm::bind(term)?;
                let index = self
                    .indexes
                    .iter()
                    .find_map(|index| index.proof(&term).map(|proof| (index, proof)));
                Ok::<_, Error>(PlannedTerm { term, index })
            })
            .collect::<Result<Vec<_>, _>>()?;
        sort::validate(query.sort.as_ref())?;

        let matches = self.select(&terms)?;
        let total = matches.iter().map(|hits| hits.slots.len()).sum();
        match &query.sort {
            Some(sort) => {
                if let Some(index) = self.order_index(sort) {
                    let ordinals = merge::indexed_order(index, matches, sort.direction)?;
                    return self.emit_page(query, total, ordinals, emit);
                }
                let ordinals = sort::computed_order(self.records, input_order(&matches), sort)?;
                self.emit_page(query, total, ordinals.map(Ok), emit)
            }
            None => self.emit_page(query, total, input_order(&matches).map(Ok), emit),
        }
    }

    fn order_index(&self, sort: &super::Sort) -> Option<&Index> {
        self.indexes
            .iter()
            .find(|index| index.can_order(&sort.path, self.segments.len()))
    }

    fn select(&self, terms: &[PlannedTerm<'_, '_>]) -> Result<Vec<SegmentHits>, Error> {
        let mut folded = String::new();
        let mut matches = Vec::with_capacity(self.segments.len());
        for (segment_index, &segment) in self.segments.iter().enumerate() {
            let mut slots = Slots::all(segment.count());
            for plan in terms {
                if slots.is_empty() {
                    break;
                }
                if let Some((index, proof)) = plan.index
                    && let Some(found) = index.lookup(segment_index, &plan.term)?
                {
                    slots.intersect(&found);
                    if proof == Proof::Exact {
                        continue;
                    }
                }
                slots = self.verify(&plan.term, segment, &slots, &mut folded)?;
            }
            matches.push(SegmentHits { segment, slots });
        }
        Ok(matches)
    }

    fn verify(
        &self,
        term: &BoundTerm<'_>,
        segment: Segment,
        slots: &Slots,
        folded: &mut String,
    ) -> Result<Slots, Error> {
        let mut matched = Slots::default();
        for slot in slots.iter() {
            let ordinal = segment.ordinal(slot);
            if term.matches(&self.records[ordinal], folded)? {
                matched.insert(slot);
            }
        }
        Ok(matched)
    }

    fn emit_page<E>(
        &self,
        query: &Query,
        total: u64,
        ordinals: impl Iterator<Item = Result<usize, Error>>,
        mut emit: impl FnMut(Hit<'records>) -> Result<(), E>,
    ) -> Result<QuerySummary, ExecuteError<E>> {
        let offset = query.offset.min(total);
        let remaining = total - offset;
        let count = query.limit.unwrap_or(remaining).min(remaining);
        if count == 0 {
            return Ok(QuerySummary { total, emitted: 0 });
        }
        let mut emitted = 0;
        for (index, ordinal) in ordinals.take((offset + count) as usize).enumerate() {
            let ordinal = ordinal?;
            if (index as u64) < offset {
                continue;
            }
            debug_assert!(ordinal < self.records.len());
            emit(Hit {
                ordinal: ordinal as u64,
                record: &self.records[ordinal],
            })
            .map_err(ExecuteError::Callback)?;
            emitted += 1;
        }
        debug_assert_eq!(emitted, count);
        Ok(QuerySummary { total, emitted })
    }
}

fn input_order(matches: &[SegmentHits]) -> impl Iterator<Item = usize> + '_ {
    matches
        .iter()
        .flat_map(|hits| hits.slots.iter().map(|slot| hits.segment.ordinal(slot)))
}
