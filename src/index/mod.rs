//! Logical index instances and their segment dictionaries.

mod lookup;

use serde_json::Value;

pub(crate) use lookup::Proof;

use crate::{
    Error, Path, PathStep,
    model::ScalarKey,
    storage::{Backend, Store},
};

/// The selection indexed by one logical index instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IndexTarget {
    Field(Path),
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
    postings: Vec<Box<dyn Store<ScalarKey>>>,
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
            postings: Vec::with_capacity(segment_capacity),
        }
    }

    pub(crate) fn start_segment(&mut self, backend: Backend) {
        assert_eq!(self.postings.len(), self.info.covered_segments as usize);
        self.postings.push(backend.create());
    }

    pub(crate) fn insert(&mut self, record: &Value, slot: u32) -> Result<(), Error> {
        let IndexTarget::Field(path) = &self.info.target;
        let store = self
            .postings
            .last_mut()
            .expect("start a segment before inserting");
        for value in path.select(record) {
            if matches!(value, Value::Array(_) | Value::Object(_)) {
                self.info.scalar_order = false;
            }
            store.insert(ScalarKey::from_value(value)?, slot)?;
        }
        Ok(())
    }

    pub(crate) fn seal_segment(&mut self, count: u32) {
        assert_eq!(self.postings.len(), self.info.covered_segments as usize + 1);
        self.info.covered_segments += 1;
        self.info.covered_slots += u64::from(count);
    }
}

#[cfg(test)]
#[path = "index.test.rs"]
mod tests;
