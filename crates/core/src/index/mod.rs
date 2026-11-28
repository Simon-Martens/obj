//! Logical index instances and their segment dictionaries.

pub(crate) mod bigram;
mod fts;
mod inventory;
mod lookup;

use serde_json::Value;

pub(crate) use lookup::Proof;

use crate::{
    Error, Path, PathStep,
    model::ScalarKey,
    storage::{Store, Writer},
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
    Text(Vec<Box<dyn Store<u64>>>),
}

/// The concrete writer for one logical index during ingestion of a segment.
pub(crate) enum SegmentWriter<Field, Text> {
    Field(Field),
    Text(Text),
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

    pub(crate) fn start_segment<Field: Writer<ScalarKey>, Text: Writer<u64>>(
        &self,
    ) -> SegmentWriter<Field, Text> {
        match self.data {
            Dictionaries::Field(_) => SegmentWriter::Field(Field::empty()),
            Dictionaries::Text(_) => SegmentWriter::Text(Text::empty()),
        }
    }

    pub(crate) fn insert<Field: Writer<ScalarKey>, Text: Writer<u64>>(
        &mut self,
        writer: &mut SegmentWriter<Field, Text>,
        record: &Value,
        slot: u32,
    ) -> Result<(), Error> {
        match (&self.info.target, writer) {
            (IndexTarget::Field(path), SegmentWriter::Field(store)) => {
                for value in path.select(record) {
                    if matches!(value, Value::Array(_) | Value::Object(_)) {
                        self.info.scalar_order = false;
                    }
                    store.insert(ScalarKey::from_value(value)?, slot)?;
                }
            }
            (IndexTarget::WholeRecord, SegmentWriter::Text(store)) => {
                fts::insert(store, record, slot)?;
            }
            _ => unreachable!("dictionary family must match its descriptor"),
        }
        Ok(())
    }

    pub(crate) fn seal_segment<Field: Writer<ScalarKey>, Text: Writer<u64>>(
        &mut self,
        writer: SegmentWriter<Field, Text>,
        count: u32,
    ) {
        match (&mut self.data, writer) {
            (Dictionaries::Field(stores), SegmentWriter::Field(store)) => {
                stores.push(Box::new(store))
            }
            (Dictionaries::Text(stores), SegmentWriter::Text(store)) => {
                stores.push(Box::new(store))
            }
            _ => unreachable!("writer must match its index"),
        }
        self.info.covered_segments += 1;
        self.info.covered_slots += u64::from(count);
    }
}

#[cfg(test)]
#[path = "index.test.rs"]
mod tests;
