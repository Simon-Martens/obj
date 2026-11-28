//! Logical index instances and their segment dictionaries.

pub(crate) mod bigram;
mod inventory;
mod lookup;

use bigram::{BigramBuilder, BigramIndex};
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
    Text {
        segments: Vec<BigramIndex>,
        builder: Option<Box<BigramBuilder>>,
    },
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
            data: Dictionaries::Text {
                segments: Vec::with_capacity(segment_capacity),
                builder: None,
            },
        }
    }

    pub(crate) fn start_segment(&mut self, backend: Backend) {
        assert_eq!(self.segment_count(), self.info.covered_segments as usize);
        match &mut self.data {
            Dictionaries::Field(stores) => stores.push(backend.create()),
            Dictionaries::Text { builder, .. } => *builder = Some(Box::default()),
        }
    }

    pub(crate) fn insert(&mut self, record: &Value, slot: u32) -> Result<(), Error> {
        match (&self.info.target, &mut self.data) {
            (IndexTarget::Field(path), Dictionaries::Field(stores)) => {
                let store = last_store_mut(stores);
                for value in path.select(record) {
                    if matches!(value, Value::Array(_) | Value::Object(_)) {
                        self.info.scalar_order = false;
                    }
                    store.insert(ScalarKey::from_value(value)?, slot)?;
                }
            }
            (
                IndexTarget::WholeRecord,
                Dictionaries::Text {
                    builder: Some(builder),
                    ..
                },
            ) => {
                builder.add_record(slot, crate::query::text::spans(record));
            }
            _ => unreachable!("dictionary family must match its descriptor"),
        }
        Ok(())
    }

    pub(crate) fn seal_segment(&mut self, count: u32, backend: Backend) {
        if let Dictionaries::Text { segments, builder } = &mut self.data {
            let builder = builder.take().expect("start a segment before sealing");
            segments.push(builder.finish(count, backend));
        }
        assert_eq!(
            self.segment_count(),
            self.info.covered_segments as usize + 1
        );
        self.info.covered_segments += 1;
        self.info.covered_slots += u64::from(count);
    }

    fn segment_count(&self) -> usize {
        match &self.data {
            Dictionaries::Field(stores) => stores.len(),
            Dictionaries::Text { segments, .. } => segments.len(),
        }
    }
}

fn last_store_mut<Key: Clone>(stores: &mut [Box<dyn Store<Key>>]) -> &mut dyn Store<Key> {
    stores
        .last_mut()
        .expect("start a segment before inserting")
        .as_mut()
}

#[cfg(test)]
#[path = "index.test.rs"]
mod tests;
