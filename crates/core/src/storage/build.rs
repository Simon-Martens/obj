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

/// Temporary buffers shared by successive segments on one worker.
pub(crate) struct SegmentBuilder<'a> {
    field_buffers: Vec<(&'a crate::Path, String)>,
    backend: DictionaryBackend,
    text: Option<BigramBuilder>,
}

impl<'a> SegmentBuilder<'a> {
    pub(crate) fn new(settings: &'a Settings, backend: DictionaryBackend) -> Self {
        Self {
            field_buffers: settings
                .fields
                .iter()
                .map(|path| (path, String::new()))
                .collect(),
            backend,
            text: settings.auto_fts.then(|| BigramBuilder::new(backend)),
        }
    }

    pub(crate) fn build<R>(
        &mut self,
        records: Records<'_, R>,
        measure: bool,
    ) -> Result<SegmentIndexes, Error> {
        let mut batch = self.start();
        for slot in 0..records.rows.len() {
            self.add(&mut batch, &records.view(slot), measure)?;
        }
        Ok(self.finish(batch, measure))
    }

    pub(crate) fn start(&self) -> SegmentIndexes {
        SegmentIndexes {
            fields: self
                .field_buffers
                .iter()
                .map(|_| FieldSegment::new(self.backend))
                .collect(),
            count: 0,
            text: None,
            field_ns: 0,
            fts_ns: 0,
            finalization_ns: 0,
        }
    }

    pub(crate) fn add(
        &mut self,
        batch: &mut SegmentIndexes,
        record: &dyn crate::Record,
        measure: bool,
    ) -> Result<(), Error> {
        let slot = batch.count;
        if !batch.fields.is_empty() {
            let started = measure.then(Instant::now);
            for (field, (path, buffer)) in batch.fields.iter_mut().zip(&mut self.field_buffers) {
                field.add(path, slot, record, buffer)?;
            }
            if let Some(started) = started {
                batch.field_ns += started.elapsed().as_nanos();
            }
        }
        if let Some(text) = &mut self.text {
            let started = measure.then(Instant::now);
            text.add_record(slot, record)?;
            if let Some(started) = started {
                batch.fts_ns += started.elapsed().as_nanos();
            }
        }

        batch.count += 1;
        Ok(())
    }

    pub(crate) fn finish(&mut self, mut batch: SegmentIndexes, measure: bool) -> SegmentIndexes {
        let started = measure.then(Instant::now);
        batch.text = self
            .text
            .as_mut()
            .map(|builder| builder.finish(batch.count));
        batch.finalization_ns = started.map_or(0, |start| start.elapsed().as_nanos());
        batch
    }
}

impl SegmentIndexes {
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
