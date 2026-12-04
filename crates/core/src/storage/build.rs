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
    #[cfg(feature = "file-ingestion")]
    pub(crate) raw_fallback: Option<std::sync::Arc<super::Slots>>,
    pub(crate) seen: super::paths::SeenPathTrie,
    pub(crate) relation_targets: std::sync::Arc<super::relations::RelationTargets>,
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
            raw_fallback: None,
            relation_targets: Default::default(),
            fields,
            text,
            count,
            seen: Default::default(),
            field_ns: 0,
            fts_ns: 0,
            finalization_ns: 0,
        }
    }
}

/// Temporary buffers shared by successive segments on one worker.
pub(crate) struct SegmentBuilder<'a> {
    routes: super::walk::Routes<'a>,
    buffers: Vec<String>,
    field_count: usize,
    backend: DictionaryBackend,
    field_builders: Vec<FlatFieldBuilder>,
    text: Option<BigramBuilder>,
}

/// Snapshot of open-segment builder state for per-file rollback.
#[cfg(feature = "file-ingestion")]
pub(crate) struct SegmentCheckpoint {
    count: u32,
    relation_targets_len: usize,
    had_raw_fallback: bool,
    fields: Vec<super::field::FieldSegmentCheckpoint>,
    flat: Vec<super::flat::FlatFieldCheckpoint>,
    bigram: Option<super::bigram::BigramCheckpoint>,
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
            buffers: if backend != DictionaryBackend::Flat {
                vec![String::new(); settings.fields.len()]
            } else {
                Vec::new()
            },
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
        assert!(u32::try_from(records.rows.len()).is_ok());
        let mut batch = self.start();
        for slot in 0..records.rows.len() {
            self.add(&mut batch, &records.view(slot), measure)?;
        }
        assert_eq!(batch.count as usize, records.rows.len());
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
        let bytes: usize = self
            .field_builders
            .iter()
            .map(FlatFieldBuilder::staging_bytes)
            .sum();
        assert!(self.backend == DictionaryBackend::Flat || bytes == 0);
        bytes
    }

    pub(crate) fn empty_indexes(&self) -> SegmentIndexes {
        SegmentIndexes {
            #[cfg(feature = "file-ingestion")]
            raw_fallback: None,
            relation_targets: Default::default(),
            fields: (0..self.field_count)
                .map(|_| FieldSegment::new(self.backend))
                .collect(),
            count: 0,
            text: None,
            seen: Default::default(),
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
        assert!(batch.count < u32::MAX);
        assert!(batch.text.is_none());
        let before = batch.count;
        let mut seen = std::mem::take(&mut batch.seen);
        let result = self.routes.add(
            batch,
            &mut self.buffers,
            &mut self.field_builders,
            &mut self.text,
            &mut seen,
            record,
            measure,
        );
        batch.seen = seen;
        result?;
        batch.count += 1;
        assert_eq!(batch.count, before + 1);
        assert_eq!(batch.fields.len(), self.field_count);
        Ok(())
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn checkpoint(&self, batch: &SegmentIndexes) -> SegmentCheckpoint {
        SegmentCheckpoint {
            count: batch.count,
            relation_targets_len: batch.relation_targets.len(),
            had_raw_fallback: batch.raw_fallback.is_some(),
            fields: batch.fields.iter().map(FieldSegment::checkpoint).collect(),
            flat: self
                .field_builders
                .iter()
                .map(FlatFieldBuilder::checkpoint)
                .collect(),
            bigram: self.text.as_ref().map(BigramBuilder::checkpoint),
        }
    }
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn rollback(&mut self, batch: &mut SegmentIndexes, cp: SegmentCheckpoint) {
        assert!(cp.count <= batch.count);
        batch.count = cp.count;
        std::sync::Arc::make_mut(&mut batch.relation_targets).truncate(cp.relation_targets_len);
        if !cp.had_raw_fallback {
            batch.raw_fallback = None;
        } else if let Some(raw) = &mut batch.raw_fallback {
            std::sync::Arc::get_mut(raw)
                .expect("single builder")
                .truncate_from(cp.count);
        }
        for (field, fcp) in batch.fields.iter_mut().zip(cp.fields) {
            field.rollback(fcp, cp.count);
        }
        for (fb, fcp) in self.field_builders.iter_mut().zip(cp.flat) {
            fb.rollback(fcp);
        }
        if let (Some(text), Some(bcp)) = (&mut self.text, cp.bigram) {
            text.rollback(bcp);
        }
    }
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn add_file_record(
        &mut self,
        batch: &mut SegmentIndexes,
        record: &dyn crate::Record,
        seen: &mut super::paths::SeenPathTrie,
    ) -> Result<(), Error> {
        assert!(batch.count < u32::MAX);
        assert!(batch.text.is_none());
        let slot = batch.count;
        if record.is_raw_fallback() {
            std::sync::Arc::get_mut(
                batch
                    .raw_fallback
                    .get_or_insert_with(|| std::sync::Arc::new(super::Slots::default())),
            )
            .expect("single builder")
            .insert(slot);
            if let Some(text) = &mut self.text {
                record.read(&mut |event| {
                    if let crate::Event::Text(span) = event {
                        text.add_span(slot, span);
                    }
                    Ok(std::ops::ControlFlow::Break(()))
                })?;
                text.finish_record(slot);
            }
            batch.count += 1;
            return Ok(());
        }
        self.routes.add(
            batch,
            &mut self.buffers,
            &mut self.field_builders,
            &mut self.text,
            seen,
            record,
            false,
        )?;
        batch.count += 1;
        Ok(())
    }

    pub(crate) fn finish(&mut self, batch: SegmentIndexes, measure: bool) -> SegmentIndexes {
        self.finish_with_workers(batch, measure, 1)
    }

    fn seal_fields_and_text(
        &mut self,
        fields: &mut [FieldSegment],
        count: u32,
        workers: usize,
    ) -> Option<std::sync::Arc<BigramIndex>> {
        assert!(workers > 0);
        assert!(self.field_builders.is_empty() || self.field_builders.len() == fields.len());
        let seal_chunk = |fields: &mut [FieldSegment], builders: &mut [FlatFieldBuilder]| {
            if !builders.is_empty() {
                assert_eq!(fields.len(), builders.len());
            }
            for (field, builder) in fields.iter_mut().zip(builders) {
                field.seal_flat(builder.finish(count));
            }
        };
        let has_text = self.text.is_some();
        let mut finalize_text = || {
            self.text
                .as_mut()
                .map(|builder| std::sync::Arc::new(builder.finish(count)))
        };
        // Small final tails do less sorting work than starting scoped threads would cost.
        const PARALLEL_FINISH_MIN_ROWS: u32 = 512;
        if workers <= 1 || count < PARALLEL_FINISH_MIN_ROWS || self.field_builders.is_empty() {
            seal_chunk(fields, &mut self.field_builders);
            return finalize_text();
        }
        let field_workers = (workers - usize::from(has_text)).min(self.field_builders.len());
        std::thread::scope(|scope| {
            let mut rem_fields = fields;
            let mut rem_builders = self.field_builders.as_mut_slice();
            // Give each remaining worker a share. Without text the caller owns the first chunk.
            for remaining in (1..=field_workers).rev() {
                let end = rem_fields.len() - rem_fields.len().div_ceil(remaining);
                let (prefix_fields, chunk_fields) = rem_fields.split_at_mut(end);
                let (prefix_builders, chunk_builders) = rem_builders.split_at_mut(end);
                rem_fields = prefix_fields;
                rem_builders = prefix_builders;
                if remaining == 1 && !has_text {
                    seal_chunk(chunk_fields, chunk_builders);
                } else {
                    scope.spawn(move || seal_chunk(chunk_fields, chunk_builders));
                }
            }
            finalize_text()
        })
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
        assert!(batch.text.is_none());
        let started = measure.then(Instant::now);
        debug_assert!(batch.relation_targets.is_empty() || batch.count > 0);
        for field in &mut batch.fields {
            field.finish_presence(batch.count);
            field.relation_targets = batch.relation_targets.clone();
        }
        let has_text = self.text.is_some();
        batch.text = self.seal_fields_and_text(&mut batch.fields, batch.count, workers);
        for field in &mut batch.fields {
            field.finish_order();
        }
        batch.finalization_ns = started.map_or(0, |start| start.elapsed().as_nanos());
        assert_eq!(batch.text.is_some(), has_text);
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
