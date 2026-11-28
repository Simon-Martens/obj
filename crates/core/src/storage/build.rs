//! Worker-owned dictionaries for one segment, moved into logical indexes in input order.

use std::time::Instant;

use crate::Records;

use super::{
    bigram::{BigramBuilder, BigramIndex},
    field::{FieldIndex, FieldSegment},
    text::TextIndex,
};
use crate::{
    Error, Settings, diagnostics::BuildDiagnostics, index::Index, storage::DictionaryBackend,
};

/// Sealed dictionaries in settings order, plus optional worker phase measurements.
pub(crate) struct SegmentIndexes {
    fields: Vec<FieldSegment>,
    text: Option<BigramIndex>,
    count: u32,
    field_ns: u128,
    fts_ns: u128,
    finalization_ns: u128,
}

impl SegmentIndexes {
    pub(crate) fn build<R>(
        records: Records<'_, R>,
        settings: &Settings,
        backend: DictionaryBackend,
        measure: bool,
    ) -> Result<Self, Error> {
        let mut fields: Vec<_> = settings
            .fields
            .iter()
            .map(|_| FieldSegment::new(backend))
            .collect();
        let mut text = settings.auto_fts.then(|| BigramBuilder::new(backend));
        let (mut field_ns, mut fts_ns) = (0, 0);
        for slot in 0..records.rows.len() {
            let record = records.view(slot);
            let slot = slot as u32;
            if !fields.is_empty() {
                let started = measure.then(Instant::now);
                for (field, path) in fields.iter_mut().zip(&settings.fields) {
                    field.add(path, slot, &record)?;
                }
                if let Some(started) = started {
                    field_ns += started.elapsed().as_nanos();
                }
            }
            if let Some(text) = &mut text {
                let started = measure.then(Instant::now);
                text.add_record(slot, &record)?;
                if let Some(started) = started {
                    fts_ns += started.elapsed().as_nanos();
                }
            }
        }
        let count = records.rows.len() as u32;
        let started = measure.then(Instant::now);
        let text = text.map(|builder| builder.finish(count));
        let finalization_ns = started.map_or(0, |start| start.elapsed().as_nanos());
        Ok(Self {
            fields,
            text,
            count,
            field_ns,
            fts_ns,
            finalization_ns,
        })
    }

    /// Transfer worker-owned dictionaries in segment order. Only the storage
    /// factory knows which implementation supplies each configured target.
    pub(crate) fn assemble(
        settings: Settings,
        segments: Vec<Self>,
        mut report: Option<&mut BuildDiagnostics>,
    ) -> Vec<Index> {
        let mut fields: Vec<_> = settings
            .fields
            .into_iter()
            .map(|path| (path, FieldIndex::new(segments.len())))
            .collect();
        let mut text = TextIndex(Vec::with_capacity(if settings.auto_fts {
            segments.len()
        } else {
            0
        }));
        let mut count = 0;
        for segment in segments {
            assert_eq!(fields.len(), segment.fields.len());
            for ((_, index), field) in fields.iter_mut().zip(segment.fields) {
                index.push(field);
            }
            assert_eq!(settings.auto_fts, segment.text.is_some());
            if let Some(store) = segment.text {
                text.0.push(store);
            }
            count += u64::from(segment.count);
            if let Some(report) = report.as_deref_mut() {
                report.field_ns += segment.field_ns;
                report.fts_ns += segment.fts_ns;
                report.finalization_ns += segment.finalization_ns;
            }
        }
        let mut indexes: Vec<_> = fields
            .into_iter()
            .map(|(path, backend)| backend.seal(path, count))
            .collect();
        if settings.auto_fts {
            indexes.push(text.seal(count));
        }
        indexes
    }
}

#[cfg(test)]
#[path = "build.test.rs"]
mod tests;
