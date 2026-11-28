use serde_json::Value;

use crate::{
    Error, Path,
    index::{Index, IndexInfo},
    segmentation::{self, RECORDS_PER_SEGMENT, Segment},
    storage::Backend,
};

/// The fields to index and whether to build a whole-record text index.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Settings {
    pub fields: Vec<Path>,
    pub auto_fts: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            fields: Vec::new(),
            auto_fts: true,
        }
    }
}

/// An immutable collection borrowing decoded records in input order.
pub struct Collection<'records> {
    pub(crate) records: &'records [Value],
    pub(crate) segments: Vec<Segment>,
    pub(crate) indexes: Vec<Index>,
}

impl<'records> Collection<'records> {
    /// Build a collection over the caller's decoded JSON values.
    pub fn build(records: &'records [Value], settings: Settings) -> Result<Self, Error> {
        Self::build_segmented(records, settings, RECORDS_PER_SEGMENT, Backend::Memory)
    }

    pub(crate) fn build_segmented(
        records: &'records [Value],
        settings: Settings,
        segment_size: u32,
        backend: Backend,
    ) -> Result<Self, Error> {
        validate_fields(&settings.fields)?;
        let segments = segmentation::layout(records.len(), segment_size)?;
        let mut indexes: Vec<_> = settings
            .fields
            .into_iter()
            .map(|path| Index::field(path, segments.len()))
            .collect();

        if settings.auto_fts {
            indexes.push(Index::text(segments.len()));
        }
        if !indexes.is_empty() {
            for segment in &segments {
                build_segment(&mut indexes, &records[segment.ordinals()], backend)?;
            }
        }

        Ok(Self {
            records,
            segments,
            indexes,
        })
    }

    /// Describe configured field indexes followed by whole-record text when enabled.
    pub fn indexes(&self) -> impl ExactSizeIterator<Item = &IndexInfo> {
        self.indexes.iter().map(|index| &index.info)
    }
}

fn validate_fields(fields: &[Path]) -> Result<(), Error> {
    for (index, path) in fields.iter().enumerate() {
        if fields[..index].contains(path) {
            return Err(Error::DuplicateField(path.clone()));
        }
    }
    Ok(())
}

fn build_segment(indexes: &mut [Index], records: &[Value], backend: Backend) -> Result<(), Error> {
    for index in &mut *indexes {
        index.start_segment(backend);
    }
    for (slot, record) in records.iter().enumerate() {
        // A segment count fits u32, so every local slot does too.
        for index in &mut *indexes {
            index.insert(record, slot as u32)?;
        }
    }
    for index in indexes {
        index.seal_segment(records.len() as u32);
    }
    Ok(())
}
