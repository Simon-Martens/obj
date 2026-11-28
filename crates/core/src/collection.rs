use std::time::Instant;

use serde_json::Value;

use crate::{
    Error, Path,
    diagnostics::BuildDiagnostics,
    index::{Index, IndexInfo},
    model::ScalarKey,
    segmentation::{self, RECORDS_PER_SEGMENT, Segment},
    storage::{Memory, Writer},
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
        Self::construct::<Memory<_>, Memory<_>>(records, settings, RECORDS_PER_SEGMENT, None)
    }

    /// Build with phase timings and a logical payload inventory.
    pub fn build_with_diagnostics(
        records: &'records [Value],
        settings: Settings,
    ) -> Result<(Self, BuildDiagnostics), Error> {
        let started = Instant::now();
        let mut report = BuildDiagnostics::default();
        let collection = Self::construct::<Memory<_>, Memory<_>>(
            records,
            settings,
            RECORDS_PER_SEGMENT,
            Some(&mut report),
        )?;
        report.total_ns = started.elapsed().as_nanos();
        report.records = records.len() as u64;
        report.segments = collection.segments.len() as u32;
        report.indexes = collection
            .indexes
            .iter()
            .map(Index::inventory)
            .collect::<Result<_, _>>()?;
        Ok((collection, report))
    }

    #[cfg(test)]
    pub(crate) fn build_segmented(
        records: &'records [Value],
        settings: Settings,
        segment_size: u32,
        backend: crate::storage::Backend,
    ) -> Result<Self, Error> {
        use crate::storage::{Backend, Sorted};

        match backend {
            Backend::Memory => {
                Self::construct::<Memory<_>, Memory<_>>(records, settings, segment_size, None)
            }
            Backend::Sorted => {
                Self::construct::<Sorted<_>, Sorted<_>>(records, settings, segment_size, None)
            }
        }
    }

    fn construct<Field: Writer<ScalarKey>, Text: Writer<u64>>(
        records: &'records [Value],
        settings: Settings,
        segment_size: u32,
        mut report: Option<&mut BuildDiagnostics>,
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
                build_segment::<Field, Text>(
                    &mut indexes,
                    &records[segment.ordinals()],
                    report.as_deref_mut(),
                )?;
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

fn build_segment<Field: Writer<ScalarKey>, Text: Writer<u64>>(
    indexes: &mut [Index],
    records: &[Value],
    mut report: Option<&mut BuildDiagnostics>,
) -> Result<(), Error> {
    let mut writers: Vec<_> = indexes
        .iter()
        .map(Index::start_segment::<Field, Text>)
        .collect();
    for (slot, record) in records.iter().enumerate() {
        // A segment count fits u32, so every local slot does too.
        for (index, writer) in indexes.iter_mut().zip(&mut writers) {
            let started = report.is_some().then(Instant::now);
            index.insert(writer, record, slot as u32)?;
            if let (Some(started), Some(report)) = (started, report.as_deref_mut()) {
                let elapsed = started.elapsed().as_nanos();
                if index.info.literal_text {
                    report.fts_ns += elapsed;
                } else {
                    report.field_ns += elapsed;
                }
            }
        }
    }
    let started = report.is_some().then(Instant::now);
    for (index, writer) in indexes.iter_mut().zip(writers) {
        index.seal_segment(writer, records.len() as u32);
    }
    if let (Some(started), Some(report)) = (started, report) {
        report.finalization_ns += started.elapsed().as_nanos();
    }
    Ok(())
}
