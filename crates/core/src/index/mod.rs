//! Logical targets, advertised capabilities and collection-local coverage.

use crate::{
    Error, Path,
    diagnostics::{IndexInventory, ScanReason},
    model::ScalarKey,
    query::term::BoundTerm,
    storage::{Backend, Cursor, Prepared},
};

/// The logical target covered by one index instance in a collection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IndexTarget {
    /// A structured field index covering values at one [`Path`].
    Field(Path),
    /// The automatic whole-record bigram FTS index (enabled by [`Settings::auto_fts`](crate::Settings::auto_fts)).
    WholeRecord,
    /// A custom named bigram FTS index declared in [`Settings::fts_indexes`](crate::Settings::fts_indexes).
    Fts(String),
}

/// Public capabilities and segment coverage of a logical index.
///
/// Coverage includes every slot in the listed segment prefix, including records whose
/// indexed field is missing. An empty collection covers zero segments and zero slots.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexInfo {
    /// Field path or FTS target covered by this index.
    pub target: IndexTarget,
    /// Whether this index can accelerate exact equality predicates (`=`, `!=`).
    pub equality: bool,
    /// Whether this index can accelerate ordered range predicates (`<`, `<=`, `>`, `>=`).
    pub range: bool,
    /// Whether this index can prune literal substring/FTS predicates via bigrams.
    pub literal_text: bool,
    /// Whether this index can stream slots directly in scalar `SORT BY` order.
    pub scalar_order: bool,
    /// Number of leading segments covered by this index.
    pub covered_segments: u32,
    /// Total number of record slots across `covered_segments`.
    pub covered_slots: u64,
}

/// One collection-wide index couples its metadata to a storage backend.
#[derive(Clone)]
pub(crate) struct Index {
    pub(crate) info: IndexInfo,
    backend: Backend,
}

impl Index {
    pub(crate) fn new(info: IndexInfo, backend: Backend) -> Self {
        Self { info, backend }
    }

    pub(crate) fn field_index(&self) -> Option<&crate::storage::field::FieldIndex> {
        self.backend.as_field()
    }

    pub(crate) fn can_order(&self, path: &Path, segment_count: usize) -> bool {
        if !self.info.scalar_order {
            return false;
        }
        if self.info.covered_segments as usize != segment_count {
            return false;
        }
        matches!(&self.info.target, IndexTarget::Field(field) if field == path)
    }

    pub(crate) fn prepare<'a>(
        &'a self,
        term: &'a BoundTerm<'a>,
    ) -> Result<Prepared<'a>, ScanReason> {
        self.backend.prepare(term)
    }

    pub(crate) fn ordered_range(
        &self,
        segment: usize,
        bounds: crate::storage::KeyBounds<'_, ScalarKey>,
    ) -> Result<Cursor<'_>, Error> {
        assert!(self.info.scalar_order);
        self.backend.ordered_range(segment, bounds)
    }

    pub(crate) fn inventory(&self) -> Result<IndexInventory, Error> {
        let mut inventory = IndexInventory {
            info: self.info.clone(),
            distinct_keys: 0,
            posting_memberships: 0,
            payload_bytes: 0,
        };
        self.backend.tally(&mut inventory)?;
        Ok(inventory)
    }
}

#[cfg(test)]
#[path = "index.test.rs"]
mod tests;
