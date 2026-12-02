//! Logical targets, advertised capabilities and collection-local coverage.

use crate::{
    Error, Path,
    diagnostics::{IndexInventory, ScanReason},
    model::ScalarKey,
    query::term::BoundTerm,
    storage::{Backend, Cursor, Prepared},
};

/// The selection indexed by one logical index instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IndexTarget {
    Field(Path),
    Id(Path),
    Relation { path: Path, targets: Vec<String> },
    WholeRecord,
}

impl IndexTarget {
    /// Field covered by this posting dictionary.
    pub fn field_path(&self) -> Option<&Path> {
        match self {
            Self::Field(path) | Self::Id(path) | Self::Relation { path, .. } => Some(path),
            Self::WholeRecord => None,
        }
    }

    /// Sorted names of collections referenced by this field.
    pub fn relation_targets(&self) -> Option<&[String]> {
        match self {
            Self::Relation { targets, .. } => Some(targets),
            _ => None,
        }
    }
}

/// Preserve configured posting order while upgrading duplicate paths to their strongest kind.
pub(crate) fn merge_index_targets(
    fields: &[Path],
    declared: &[IndexTarget],
) -> Result<Vec<IndexTarget>, Error> {
    let mut out: Vec<_> = fields.iter().cloned().map(IndexTarget::Field).collect();
    for target in declared {
        let path = target
            .field_path()
            .ok_or(Error::InvalidPredicate("expected field target"))?;
        let index = out.iter().position(|v| v.field_path() == Some(path));
        let existing = index.and_then(|i| out.get(i));
        let merged = match (existing, target) {
            (prior, IndexTarget::Relation { targets, .. }) => {
                if targets.iter().any(String::is_empty) {
                    return Err(Error::InvalidPredicate("empty relation collection"));
                }
                let mut names = prior
                    .and_then(IndexTarget::relation_targets)
                    .unwrap_or_default()
                    .to_vec();
                names.extend(targets.iter().cloned());
                names.sort();
                names.dedup();
                IndexTarget::Relation {
                    path: path.clone(),
                    targets: names,
                }
            }
            (Some(old @ IndexTarget::Relation { .. }), _) | (Some(old), IndexTarget::Field(_)) => {
                old.clone()
            }
            _ => target.clone(),
        };
        if let Some(i) = index {
            out[i] = merged;
        } else {
            out.push(merged);
        }
    }
    assert!(out.len() >= fields.len());
    assert!(out.iter().all(|target| target.field_path().is_some()));
    Ok(out)
}

/// Public capabilities and coverage of a logical index.
///
/// Coverage includes each slot in the listed segment prefix, including records
/// whose field is missing. An empty collection covers zero segments and slots.
#[derive(Clone, Debug, Eq, PartialEq)]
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
        self.info.target.field_path() == Some(path)
    }

    pub(crate) fn prepare<'a>(
        &'a self,
        term: &'a BoundTerm<'a>,
    ) -> Result<Prepared<'a>, ScanReason> {
        self.backend.prepare(term)
    }

    pub(crate) fn ordered(&self, segment: usize) -> Result<Cursor<'_, ScalarKey>, Error> {
        assert!(self.info.scalar_order);
        self.backend.ordered(segment)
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
