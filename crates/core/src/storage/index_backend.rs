//! Query interface of a complete collection-wide index implementation.
use std::borrow::Cow;

use super::{Cursor, Slots};
use crate::{
    Error, Record,
    diagnostics::{IndexInventory, ScanReason},
    model::ScalarKey,
    query::term::BoundTerm,
};

/// Optional input bounds the slots the caller can use. A backend may ignore it;
/// the caller still intersects its result. None requests the full posting for diagnostics.
type Lookup<'a> =
    dyn Fn(usize, Option<&Slots>) -> Result<Option<Cow<'a, Slots>>, Error> + Send + Sync + 'a;
pub(crate) type Check<'a> =
    dyn Fn(&dyn Record, &mut String) -> Result<bool, Error> + Send + Sync + 'a;

/// One term bound to one backend. The optional record check distinguishes
/// candidate postings from conclusive postings. Preparation can be lazy.
pub(crate) struct Prepared<'a> {
    pub(crate) lookup: Box<Lookup<'a>>,
    pub(crate) check: Option<Box<Check<'a>>>,
}

pub(crate) trait IndexBackend: Send + Sync {
    fn prepare<'a>(&'a self, predicate: &'a BoundTerm<'_>) -> Result<Prepared<'a>, ScanReason>;
    fn ordered(&self, _segment: usize) -> Result<Cursor<'_, ScalarKey>, Error> {
        Err(Error::Storage(
            "backend does not provide ordered reads".into(),
        ))
    }
    fn tally(&self, inventory: &mut IndexInventory) -> Result<(), Error>;
}
