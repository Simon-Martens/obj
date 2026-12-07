//! Logical targets, advertised capabilities and collection-local coverage.

use crate::{
    Error, Path,
    diagnostics::{IndexInventory, ScanReason},
    model::ScalarKey,
    query::term::BoundTerm,
    storage::{Backend, Cursor, Prepared},
};

/// The selection indexed by one logical index instance.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub enum IndexTarget {
    Field(Path),
    WholeRecord,
    Fts(String),
}

/// Public capabilities and coverage of a logical index.
///
/// Coverage includes each slot in the listed segment prefix, including records
/// whose field is missing. An empty collection covers zero segments and slots.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct IndexInfo {
    pub target: IndexTarget,
    pub equality: bool,
    pub range: bool,
    pub literal_text: bool,
    pub scalar_order: bool,
    pub covered_segments: u32,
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
