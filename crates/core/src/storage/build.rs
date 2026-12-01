//! Worker-owned dictionaries for one segment, moved into logical indexes in input order.

use std::time::Instant;

use crate::Records;

use super::{
    bigram::{BigramBuilder, BigramIndex},
    field::{FieldIndex, FieldSegment},
    flat::FlatFieldBuilder,
    text::TextIndex,
};
use crate::{
    Error, FtsBackend, Settings, diagnostics::BuildDiagnostics, index::Index,
    storage::DictionaryBackend,
};

/// Sealed dictionaries in settings order, plus optional worker phase measurements.
#[derive(Clone)]
pub(crate) struct SegmentIndexes {
    pub(super) fields: Vec<FieldSegment>,
    text: Option<std::sync::Arc<BigramIndex>>,
    pub(crate) count: u32,
    pub(super) field_ns: u128,
    pub(super) fts_ns: u128,
    finalization_ns: u128,
}

#[cfg(feature = "file-ingestion")]
impl SegmentIndexes {
    pub(crate) fn fields_slice(&self) -> &[FieldSegment] {
        &self.fields
    }

    pub(crate) fn text_ref(&self) -> Option<&BigramIndex> {
        self.text.as_deref()
    }

    pub(crate) fn from_persisted(
        count: u32,
        fields: Vec<FieldSegment>,
        text: Option<std::sync::Arc<BigramIndex>>,
    ) -> Self {
        assert!(count > 0);
        Self {
            fields,
            text,
            count,
            field_ns: 0,
            fts_ns: 0,
            finalization_ns: 0,
        }
    }
}

/// Temporary buffers shared by successive segments on one worker.
pub(crate) struct SegmentBuilder<'a> {
    routes: super::walk::Routes<'a>,
    field_count: usize,
    backend: DictionaryBackend,
    field_builders: Vec<FlatFieldBuilder>,
    text: Option<BigramBuilder>,
}

impl<'a> SegmentBuilder<'a> {
    pub(crate) fn new(
        settings: &'a Settings,
        backend: DictionaryBackend,
        fts_backend: FtsBackend,
    ) -> Self {
        let field_builders = if backend == DictionaryBackend::Flat {
            (0..settings.fields.len())
                .map(|_| FlatFieldBuilder::default())
                .collect()
        } else {
            Vec::new()
        };
        assert!(
            backend != DictionaryBackend::Flat || field_builders.len() == settings.fields.len()
        );
        assert!(backend == DictionaryBackend::Flat || field_builders.is_empty());
        Self {
            routes: super::walk::Routes::new(settings),
            field_count: settings.fields.len(),
            backend,
            field_builders,
            text: settings
                .auto_fts
                .then(|| BigramBuilder::with_backend(fts_backend)),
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

    pub(crate) fn start(&mut self) -> SegmentIndexes {
        for builder in &mut self.field_builders {
            builder.reset();
        }
        if let Some(text) = &mut self.text {
            text.reset();
        }
        assert_eq!(self.staging_bytes(), 0);
        let batch = self.empty_indexes();
        assert_eq!(batch.count, 0);
        batch
    }

    /// Bytes currently staged across flat field builders for the open segment.
    pub(crate) fn staging_bytes(&self) -> usize {
        assert!(self.field_builders.is_empty() || self.field_builders.len() == self.field_count);
        let bytes = self
            .field_builders
            .iter()
            .map(FlatFieldBuilder::staging_bytes)
            .sum();
        assert!(self.backend == DictionaryBackend::Flat || bytes == 0);
        bytes
    }

    pub(crate) fn empty_indexes(&self) -> SegmentIndexes {
        SegmentIndexes {
            fields: (0..self.field_count)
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
        let before = batch.count;
        self.routes.add(
            batch,
            &mut self.field_builders,
            &mut self.text,
            record,
            measure,
        )?;
        batch.count += 1;
        assert_eq!(batch.count, before + 1);
        assert_eq!(batch.fields.len(), self.field_count);
        Ok(())
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn apply(
        &mut self,
        batch: &mut SegmentIndexes,
        row: super::Projection,
    ) -> Result<(), Error> {
        assert_eq!(batch.fields.len(), self.field_count);
        let before = batch.count;
        let before_bytes = self.staging_bytes();
        let field_backend = if self.backend == DictionaryBackend::Flat {
            crate::FieldBackend::Flat
        } else {
            crate::FieldBackend::BTree
        };
        let expected_cost = row.flat_bytes(field_backend);
        row.apply(batch, &mut self.field_builders, &mut self.text)?;
        assert_eq!(batch.count, before + 1);
        assert_eq!(self.staging_bytes() - before_bytes, expected_cost);
        Ok(())
    }
    pub(crate) fn finish(&mut self, batch: SegmentIndexes, measure: bool) -> SegmentIndexes {
        self.finish_with_workers(batch, measure, 1)
    }

    /// The last partial segment may borrow idle workers to finish its independent dictionaries.
    pub(crate) fn finish_with_workers(
        &mut self,
        mut batch: SegmentIndexes,
        measure: bool,
        workers: usize,
    ) -> SegmentIndexes {
        assert_eq!(batch.fields.len(), self.field_count);
        assert!(self.field_builders.is_empty() || self.field_builders.len() == self.field_count);
        let started = measure.then(Instant::now);
        let seal_fields = |fields: &mut [FieldSegment], builders: &mut [FlatFieldBuilder]| {
            for (field, builder) in fields.iter_mut().zip(builders) {
                field.seal_flat(builder.finish());
            }
        };
        let mut finalize_text = || {
            self.text
                .as_mut()
                .map(|builder| std::sync::Arc::new(builder.finish(batch.count)))
        };
        // Small final tails do less sorting work than starting scoped threads would cost.
        const PARALLEL_FINISH_MIN_ROWS: u32 = 512;
        if workers > 1 && batch.count >= PARALLEL_FINISH_MIN_ROWS && !self.field_builders.is_empty()
        {
            let width = self.field_builders.len().div_ceil(workers - 1);
            batch.text = std::thread::scope(|scope| {
                for (fields, builders) in batch
                    .fields
                    .chunks_mut(width)
                    .zip(self.field_builders.chunks_mut(width))
                {
                    scope.spawn(move || seal_fields(fields, builders));
                }
                finalize_text()
            });
        } else {
            seal_fields(&mut batch.fields, &mut self.field_builders);
            batch.text = finalize_text();
        }
        batch.finalization_ns = started.map_or(0, |start| start.elapsed().as_nanos());
        assert_eq!(self.staging_bytes(), 0);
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
