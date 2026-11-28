use crate::{Collection, ExecuteError};

use super::{Error, Hit, Query, QuerySummary, sort, term::BoundTerm};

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
            .map(BoundTerm::bind)
            .collect::<Result<Vec<_>, _>>()?;
        sort::validate(query.sort.as_ref())?;
        let matches = self.scan(&terms)?;
        let total = matches.len() as u64;
        let ordinals = matches.into_iter();
        match &query.sort {
            Some(sort) => {
                let ordered = sort::computed_order(self.records, ordinals, sort)?;
                self.emit_page(query, total, ordered, emit)
            }
            None => self.emit_page(query, total, ordinals, emit),
        }
    }

    fn scan(&self, terms: &[BoundTerm<'_>]) -> Result<Vec<usize>, Error> {
        let mut matches = Vec::new();
        let mut folded = String::new();
        for segment in &self.segments {
            debug_assert_eq!(segment.ordinals().len(), segment.count() as usize);
            'records: for ordinal in segment.ordinals() {
                for term in terms {
                    if !term.matches(&self.records[ordinal], &mut folded)? {
                        continue 'records;
                    }
                }
                matches.push(ordinal);
            }
        }
        Ok(matches)
    }

    fn emit_page<E>(
        &self,
        query: &Query,
        total: u64,
        ordinals: impl Iterator<Item = usize>,
        mut emit: impl FnMut(Hit<'records>) -> Result<(), E>,
    ) -> Result<QuerySummary, ExecuteError<E>> {
        let offset = query.offset.min(total);
        let remaining = total - offset;
        let count = query.limit.unwrap_or(remaining).min(remaining);
        let mut emitted = 0;
        // The total came from this slice, so offset and count both fit usize.
        for ordinal in ordinals.skip(offset as usize).take(count as usize) {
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
