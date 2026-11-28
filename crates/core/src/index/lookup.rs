use std::{borrow::Cow, ops::Bound};

use crate::{
    Comparison, Error,
    model::ScalarKey,
    query::term::BoundTerm,
    storage::{Cursor, KeyBounds, Slots, Store},
};

use super::{Dictionaries, Index, IndexTarget};

/// Whether a lookup returns final matches or candidates needing verification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Proof {
    Exact,
    Candidates,
}

/// Per-term lookup preparation shared across segments and populated on first use.
#[derive(Default)]
pub(crate) struct Probe {
    grams: std::cell::OnceCell<Vec<u64>>,
}

impl Index {
    pub(crate) fn proof(&self, term: &BoundTerm<'_>) -> Option<Proof> {
        match (&self.info.target, term) {
            (
                IndexTarget::Field(indexed),
                BoundTerm::Compare {
                    path,
                    comparison,
                    key,
                    ..
                },
            ) if indexed == *path => field_proof(*comparison, key),
            (IndexTarget::WholeRecord, BoundTerm::Fts(needle))
                if needle.folded().chars().nth(1).is_some() =>
            {
                Some(Proof::Candidates)
            }
            _ => None,
        }
    }

    /// Return all matching slots in this dictionary or no result for an uncovered segment.
    pub(crate) fn lookup(
        &self,
        segment_index: usize,
        term: &BoundTerm<'_>,
        probe: &Probe,
    ) -> Result<Option<Cow<'_, Slots>>, Error> {
        debug_assert!(self.proof(term).is_some());
        match (&self.data, term) {
            (
                Dictionaries::Field(stores),
                BoundTerm::Compare {
                    comparison, key, ..
                },
            ) => {
                let Some(store) = stores.get(segment_index) else {
                    return Ok(None);
                };
                Ok(Some(field_probe(store.as_ref(), *comparison, key)?))
            }
            (Dictionaries::Text(segments), BoundTerm::Fts(needle)) => {
                Ok(segments.get(segment_index).map(|index| {
                    index.candidates(
                        probe
                            .grams
                            .get_or_init(|| super::bigram::query_keys(needle.folded())),
                    )
                }))
            }
            _ => unreachable!("planning must select a compatible index"),
        }
    }

    pub(crate) fn ordered(&self, segment_index: usize) -> Result<Cursor<'_, ScalarKey>, Error> {
        assert!(self.info.scalar_order);
        let Dictionaries::Field(stores) = &self.data else {
            unreachable!("only field dictionaries provide scalar ordering");
        };
        Ok(stores[segment_index].range((Bound::Unbounded, Bound::Unbounded))?)
    }
}

fn field_proof(comparison: Comparison, key: &ScalarKey) -> Option<Proof> {
    match comparison {
        Comparison::Ne => None,
        Comparison::Eq if matches!(key, ScalarKey::NonEmptyArray | ScalarKey::NonEmptyObject) => {
            Some(Proof::Candidates)
        }
        _ => Some(Proof::Exact),
    }
}

fn field_probe<'index>(
    store: &'index dyn Store<ScalarKey>,
    comparison: Comparison,
    key: &ScalarKey,
) -> Result<Cow<'index, Slots>, Error> {
    if comparison == Comparison::Eq {
        return Ok(store
            .get(key)?
            .unwrap_or_else(|| Cow::Owned(Slots::default())));
    }
    let mut slots = Slots::default();
    for entry in store.range(range_bounds(key, comparison))? {
        slots.union(&entry?.slots);
    }
    Ok(Cow::Owned(slots))
}

fn range_bounds(key: &ScalarKey, comparison: Comparison) -> KeyBounds<'_, ScalarKey> {
    use Bound::{Excluded, Included};

    // The enum order puts every number between true and the empty string.
    // The empty string starts its own key range.
    static EMPTY_STRING: ScalarKey = ScalarKey::String(String::new());
    let (first, last) = match key {
        ScalarKey::Number(_) => (Excluded(&ScalarKey::Bool(true)), Excluded(&EMPTY_STRING)),
        ScalarKey::String(_) => (Included(&EMPTY_STRING), Excluded(&ScalarKey::EmptyArray)),
        _ => unreachable!("bind restricts ranges to numbers and strings"),
    };
    match comparison {
        Comparison::Lt => (first, Excluded(key)),
        Comparison::Le => (first, Included(key)),
        Comparison::Gt => (Excluded(key), last),
        Comparison::Ge => (Included(key), last),
        Comparison::Eq | Comparison::Ne => unreachable!("range access requires a range comparison"),
    }
}
