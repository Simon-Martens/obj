//! Logical index instances and their segment dictionaries.

pub(crate) mod bigram;
mod build;
mod inventory;
mod lookup;

use bigram::BigramIndex;
pub(crate) use build::SegmentIndexes;

pub(crate) use lookup::Proof;

use crate::{Path, PathStep, model::ScalarKey, storage::Store};

/// The selection indexed by one logical index instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IndexTarget {
    Field(Path),
    WholeRecord,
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

/// One index owns a dictionary for each segment in its collection.
pub(crate) struct Index {
    pub(crate) info: IndexInfo,
    data: Dictionaries,
}

enum Dictionaries {
    Field(Vec<Box<dyn Store<ScalarKey>>>),
    Text(Vec<BigramIndex>),
}

impl Index {
    pub(crate) fn can_order(&self, path: &Path, segment_count: usize) -> bool {
        if !self.info.scalar_order {
            return false;
        }
        if self.info.covered_segments as usize != segment_count {
            return false;
        }
        matches!(&self.info.target, IndexTarget::Field(indexed) if indexed == path)
    }

    pub(crate) fn field(path: Path, segment_capacity: usize) -> Self {
        let scalar_order = !path.0.contains(&PathStep::Each);
        Self {
            info: IndexInfo {
                target: IndexTarget::Field(path),
                equality: true,
                range: true,
                literal_text: false,
                scalar_order,
                covered_segments: 0,
                covered_slots: 0,
            },
            data: Dictionaries::Field(Vec::with_capacity(segment_capacity)),
        }
    }

    pub(crate) fn text(segment_capacity: usize) -> Self {
        Self {
            info: IndexInfo {
                target: IndexTarget::WholeRecord,
                equality: false,
                range: false,
                literal_text: true,
                scalar_order: false,
                covered_segments: 0,
                covered_slots: 0,
            },
            data: Dictionaries::Text(Vec::with_capacity(segment_capacity)),
        }
    }
}

#[cfg(test)]
#[path = "index.test.rs"]
mod tests;
