//! Crate-internal index backends and prepared query probes.
use std::{borrow::Cow, sync::OnceLock};

use super::{
    Cursor, Slots,
    field::FieldIndex,
    text::{TextIndex, TextProbe, TextSource},
};
use crate::{
    Comparison, Error,
    diagnostics::{IndexInventory, ScanReason},
    model::ScalarKey,
    query::term::{BoundTerm, BoundValue},
};

/// One collection-wide index implementation spanning its covered segments.
#[derive(Clone)]
pub(crate) enum Backend {
    Field(FieldIndex),
    Text(TextIndex),
    #[cfg(test)]
    Stub(TestTextBackend),
}

/// Test-only whole-record backend exercising multi-index fallback and exact vs candidate routes.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestTextBackend {
    pub(crate) exact_needle: &'static str,
    pub(crate) exact_slots: Slots,
    pub(crate) candidate_needle: &'static str,
    pub(crate) candidate_slots: Slots,
}

/// One term bound to one backend without heap-allocating lookup or verifier closures.
pub(crate) enum Prepared<'a> {
    TypedPattern {
        index: &'a FieldIndex,
        comparison: Comparison,
        pattern: &'a crate::query::predicate::Pattern,
        universal: bool,
    },
    TextDomain {
        index: &'a FieldIndex,
        comparison: Comparison,
        value: &'a str,
        universal: bool,
    },
    Domain {
        index: &'a FieldIndex,
        ranges: Vec<(std::ops::Bound<ScalarKey>, std::ops::Bound<ScalarKey>)>,
        universal: bool,
    },
    Modifier {
        index: &'a FieldIndex,
        predicate: &'a crate::query::predicate::Predicate<'a>,
    },
    Field {
        index: &'a FieldIndex,
        comparison: Comparison,
        value: &'a BoundValue<'a>,
        key: OnceLock<ScalarKey>,
        verify: bool,
    },
    Text {
        index: &'a TextIndex,
        source: TextSource<'a>,
        probe: OnceLock<TextProbe>,
        verify: bool,
    },
    #[cfg(test)]
    Stub { slots: &'a Slots, verify: bool },
}

impl Backend {
    pub(crate) fn as_field(&self) -> Option<&FieldIndex> {
        if let Self::Field(index) = self {
            Some(index)
        } else {
            None
        }
    }
    pub(crate) fn prepare<'a>(
        &'a self,
        term: &'a BoundTerm<'a>,
    ) -> Result<Prepared<'a>, ScanReason> {
        match self {
            Self::Field(index) => index.prepare(term),
            Self::Text(index) => index.prepare(term),
            #[cfg(test)]
            Self::Stub(stub) => {
                let BoundTerm::Fts(needle) = term else {
                    return Err(ScanReason::UnsupportedComparison);
                };
                if needle.case != crate::CaseSensitivity::Sensitive {
                    return Err(ScanReason::UnsupportedComparison);
                }
                if needle.literal == stub.exact_needle {
                    Ok(Prepared::Stub {
                        slots: &stub.exact_slots,
                        verify: false,
                    })
                } else if needle.literal == stub.candidate_needle {
                    Ok(Prepared::Stub {
                        slots: &stub.candidate_slots,
                        verify: true,
                    })
                } else {
                    Err(ScanReason::UnsupportedComparison)
                }
            }
        }
    }

    pub(crate) fn ordered_range(
        &self,
        segment: usize,
        bounds: super::KeyBounds<'_, ScalarKey>,
    ) -> Result<Cursor<'_, ScalarKey>, Error> {
        match self {
            Self::Field(index) => index.ordered_range(segment, bounds),
            _ => Err(Error::Storage(
                "backend does not provide ordered reads".into(),
            )),
        }
    }

    pub(crate) fn tally(&self, inventory: &mut IndexInventory) -> Result<(), Error> {
        match self {
            Self::Field(index) => index.tally(inventory),
            Self::Text(index) => index.tally(inventory),
            #[cfg(test)]
            Self::Stub(stub) => {
                inventory.distinct_keys = 2;
                inventory.posting_memberships = stub.exact_slots.len() + stub.candidate_slots.len();
                Ok(())
            }
        }
    }
}

impl<'a> Prepared<'a> {
    /// Conservative scalar key bounds implied when this leaf evaluates to true.
    pub(crate) fn sort_bounds(&self) -> Option<super::SortBounds> {
        match self {
            Self::Field {
                comparison,
                value,
                key,
                verify,
                ..
            } => super::field::field_sort_bounds(*comparison, value, key, *verify),
            Self::Domain {
                ranges, universal, ..
            } => (!universal).then(|| super::SortBounds::convex_hull(ranges)),
            Self::TextDomain {
                index,
                comparison,
                value,
                universal,
            } => index.text_domain_sort_bounds(*comparison, value, *universal),
            Self::TypedPattern { .. } | Self::Modifier { .. } | Self::Text { .. } => None,
            #[cfg(test)]
            Self::Stub { .. } => None,
        }
    }

    pub(crate) fn needs_verify(&self) -> bool {
        match self {
            Self::TypedPattern { .. }
            | Self::TextDomain { .. }
            | Self::Modifier { .. }
            | Self::Domain { .. } => false,
            Self::Field { verify, .. } | Self::Text { verify, .. } => *verify,
            #[cfg(test)]
            Self::Stub { verify, .. } => *verify,
        }
    }

    /// Whether lookup incorporates the supplied slot set into its result.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn accepts_input(&self) -> bool {
        match self {
            Self::TypedPattern { .. } | Self::TextDomain { .. } | Self::Domain { .. } => true,
            Self::Modifier { .. } => false,
            Self::Field { comparison, .. } => comparison.is_range(),
            Self::Text { .. } => true,
            #[cfg(test)]
            Self::Stub { .. } => false,
        }
    }

    /// Input bounds the slots useful to the caller. Diagnostics request an unrestricted posting.
    pub(crate) fn lookup(
        &self,
        segment: usize,
        input: Option<&Slots>,
    ) -> Result<Option<Cow<'a, Slots>>, Error> {
        match self {
            Self::TypedPattern {
                index,
                comparison,
                pattern,
                universal,
            } => index.lookup_pattern(segment, *comparison, pattern, *universal, input),
            Self::TextDomain {
                index,
                comparison,
                value,
                universal,
            } => index.lookup_text_domain(segment, *comparison, value, *universal, input),
            Self::Domain {
                index,
                ranges,
                universal,
            } => index.lookup_domain(segment, ranges, *universal, input),
            Self::Modifier { index, predicate } => index.modified(segment, predicate),
            Self::Field {
                index,
                comparison,
                value,
                key,
                ..
            } => index.lookup(segment, *comparison, value, key, input),
            Self::Text {
                index,
                source,
                probe,
                ..
            } => index.lookup(segment, source, probe, input),
            #[cfg(test)]
            Self::Stub { slots, .. } => Ok((segment == 0).then_some(Cow::Borrowed(slots))),
        }
    }
}
