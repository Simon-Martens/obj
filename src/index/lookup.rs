use std::{borrow::Cow, ops::Bound};

use crate::{
    Comparison, Error,
    model::ScalarKey,
    query::term::BoundTerm,
    storage::{Cursor, KeyBounds, Slots},
};

use super::{Index, IndexTarget};

/// Whether a lookup returns final matches or candidates needing verification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Proof {
    Exact,
    Candidates,
}

impl Index {
    pub(crate) fn proof(&self, term: &BoundTerm<'_>) -> Option<Proof> {
        let BoundTerm::Compare {
            path,
            comparison,
            key,
            ..
        } = term
        else {
            return None;
        };
        if !matches!(&self.info.target, IndexTarget::Field(indexed) if indexed == *path) {
            return None;
        }
        match comparison {
            Comparison::Ne => None,
            Comparison::Eq
                if matches!(key, ScalarKey::NonEmptyArray | ScalarKey::NonEmptyObject) =>
            {
                Some(Proof::Candidates)
            }
            _ => Some(Proof::Exact),
        }
    }

    /// Return all matching slots in this dictionary or no result for an uncovered segment.
    pub(crate) fn lookup(
        &self,
        segment_index: usize,
        term: &BoundTerm<'_>,
    ) -> Result<Option<Cow<'_, Slots>>, Error> {
        let Some(store) = self.postings.get(segment_index) else {
            return Ok(None);
        };
        debug_assert!(self.proof(term).is_some());
        let BoundTerm::Compare {
            comparison, key, ..
        } = term
        else {
            unreachable!("field access requires a bound comparison");
        };

        if *comparison == Comparison::Eq {
            let slots = store
                .get(key)?
                .unwrap_or_else(|| Cow::Owned(Slots::default()));
            return Ok(Some(slots));
        }
        let mut slots = Slots::default();
        for entry in store.range(range_bounds(key, *comparison))? {
            slots.union(&entry?.slots);
        }
        Ok(Some(Cow::Owned(slots)))
    }

    pub(crate) fn ordered(&self, segment_index: usize) -> Result<Cursor<'_, ScalarKey>, Error> {
        assert!(self.info.scalar_order);
        let store = &self.postings[segment_index];
        Ok(store.range((Bound::Unbounded, Bound::Unbounded))?)
    }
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
