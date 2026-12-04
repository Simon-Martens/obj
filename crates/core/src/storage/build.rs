//! Worker-owned dictionaries for one segment, moved into logical indexes in input order.

use std::time::Instant;

use crate::Records;

use super::{
    bigram::{BigramBuilder, BigramIndex},
    field::{FieldIndex, FieldSegment},
    flat::FlatFieldBuilder,
    text::TextIndex,
};
use crate::{Error, Settings, diagnostics::BuildDiagnostics, index::Index};

/// Sealed dictionaries in settings order, plus optional worker phase measurements.
#[derive(Clone)]
pub(crate) struct SegmentIndexes {
    #[cfg(feature = "file-ingestion")]
    pub(crate) tags: Option<std::sync::Arc<super::tags::TagIndex>>,
    #[cfg(feature = "file-ingestion")]
    pub(crate) raw_fallback: Option<std::sync::Arc<super::Slots>>,
    pub(crate) seen: super::paths::SeenPathTrie,
    pub(crate) relation_targets: std::sync::Arc<super::relations::RelationTargets>,
    pub(super) fields: Vec<FieldSegment>,
    text: Option<std::sync::Arc<BigramIndex>>,
    custom_text: Vec<std::sync::Arc<BigramIndex>>,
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

    pub(crate) fn custom_text_slice(&self) -> &[std::sync::Arc<BigramIndex>] {
        &self.custom_text
    }

    pub(crate) fn from_persisted(
        count: u32,
        fields: Vec<FieldSegment>,
        text: Option<std::sync::Arc<BigramIndex>>,
        custom_text: Vec<std::sync::Arc<BigramIndex>>,
    ) -> Self {
        assert!(count > 0);
        Self {
            tags: None,
            #[cfg(feature = "file-ingestion")]
            raw_fallback: None,
            relation_targets: Default::default(),
            fields,
            custom_text,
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
    #[cfg(feature = "file-ingestion")]
    tags: super::tags::TagIndexBuilder,
    routes: super::walk::Routes<'a>,
    field_builders: Vec<FlatFieldBuilder>,
    text: Option<BigramBuilder>,
    custom_text: Vec<BigramBuilder>,
    fts_names: &'a [String],
    fts_scratch: String,
}

/// Snapshot of open-segment builder state for per-file rollback.
#[cfg(feature = "file-ingestion")]
pub(crate) struct SegmentCheckpoint {
    count: u32,
    relation_targets_len: usize,
    tags: super::tags::TagIndexCheckpoint,
    had_raw_fallback: bool,
    fields: Vec<super::field::FieldSegmentCheckpoint>,
    flat: Vec<super::flat::FlatFieldCheckpoint>,
    custom_bigrams: Vec<super::bigram::BigramCheckpoint>,
    bigram: Option<super::bigram::BigramCheckpoint>,
}

impl<'a> SegmentBuilder<'a> {
    pub(crate) fn new(settings: &'a Settings) -> Self {
        let field_builders = (0..settings.fields.len())
            .map(|_| FlatFieldBuilder::default())
            .collect();
        Self {
            #[cfg(feature = "file-ingestion")]
            tags: Default::default(),
            routes: super::walk::Routes::new(settings),
            field_builders,
            custom_text: settings
                .fts_indexes
                .iter()
                .map(|_| BigramBuilder::new())
                .collect(),
            fts_names: &settings.fts_indexes,
            fts_scratch: String::new(),
            text: settings.auto_fts.then(BigramBuilder::new),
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
        #[cfg(feature = "file-ingestion")]
        self.tags.reset();
        for builder in &mut self.field_builders {
            builder.reset();
        }
        for builder in &mut self.custom_text {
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
        self.field_builders
            .iter()
            .map(FlatFieldBuilder::staging_bytes)
            .sum()
    }

    pub(crate) fn empty_indexes(&self) -> SegmentIndexes {
        SegmentIndexes {
            #[cfg(feature = "file-ingestion")]
            tags: None,
            #[cfg(feature = "file-ingestion")]
            raw_fallback: None,
            relation_targets: Default::default(),
            fields: (0..self.field_builders.len())
                .map(|_| FieldSegment::new())
                .collect(),
            count: 0,
            custom_text: Vec::new(),
            text: None,
            seen: Default::default(),
            field_ns: 0,
            fts_ns: 0,
            finalization_ns: 0,
        }
    }

    fn feed_custom_fts(
        &mut self,
        batch: &mut SegmentIndexes,
        slot: u32,
        record: &dyn crate::Record,
        measure: bool,
    ) -> Result<(), Error> {
        assert_eq!(self.fts_names.len(), self.custom_text.len());
        if self.custom_text.is_empty() {
            return Ok(());
        }
        let start = measure.then(Instant::now);
        for (name, builder) in self.fts_names.iter().zip(self.custom_text.iter_mut()) {
            let mut emit = |span: &str| {
                builder.add_span(slot, span);
                Ok(std::ops::ControlFlow::Continue(()))
            };
            let mut sink = crate::FtsSink::new(&mut self.fts_scratch, &mut emit);
            record.read_fts(name, &mut sink)?;
            builder.finish_record(slot);
        }
        if let Some(start) = start {
            batch.fts_ns += start.elapsed().as_nanos();
        }
        Ok(())
    }

    pub(crate) fn add(
        &mut self,
        batch: &mut SegmentIndexes,
        record: &dyn crate::Record,
        measure: bool,
    ) -> Result<(), Error> {
        assert!(batch.count < u32::MAX);
        assert!(batch.text.is_none());
        assert!(batch.custom_text.is_empty());
        let before = batch.count;
        let mut seen = std::mem::take(&mut batch.seen);
        let result = self.routes.add(
            batch,
            &mut self.field_builders,
            &mut self.text,
            &mut seen,
            record,
            measure,
        );
        batch.seen = seen;
        result?;
        self.feed_custom_fts(batch, before, record, measure)?;
        batch.count += 1;
        assert_eq!(batch.count, before + 1);
        assert_eq!(batch.fields.len(), self.field_builders.len());
        Ok(())
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn checkpoint(&self, batch: &SegmentIndexes) -> SegmentCheckpoint {
        SegmentCheckpoint {
            count: batch.count,
            relation_targets_len: batch.relation_targets.len(),
            tags: self.tags.checkpoint(),
            had_raw_fallback: batch.raw_fallback.is_some(),
            fields: batch.fields.iter().map(FieldSegment::checkpoint).collect(),
            flat: self
                .field_builders
                .iter()
                .map(FlatFieldBuilder::checkpoint)
                .collect(),
            custom_bigrams: self
                .custom_text
                .iter()
                .map(BigramBuilder::checkpoint)
                .collect(),
            bigram: self.text.as_ref().map(BigramBuilder::checkpoint),
        }
    }
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn rollback(&mut self, batch: &mut SegmentIndexes, cp: SegmentCheckpoint) {
        assert!(cp.count <= batch.count);
        self.tags.rollback(cp.tags);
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
        assert_eq!(self.custom_text.len(), cp.custom_bigrams.len());
        for (builder, checkpoint) in self.custom_text.iter_mut().zip(cp.custom_bigrams) {
            builder.rollback(checkpoint);
        }
        if let (Some(text), Some(bcp)) = (&mut self.text, cp.bigram) {
            text.rollback(bcp);
        }
    }
    #[cfg(feature = "file-ingestion")]
    #[inline]
    pub(crate) fn add_file_record(
        &mut self,
        batch: &mut SegmentIndexes,
        record: &dyn crate::Record,
        seen: &mut super::paths::SeenPathTrie,
        tags: &[&str],
        out_ids: &mut Vec<u32>,
    ) -> Result<(), Error> {
        if tags.is_empty() {
            out_ids.clear();
            return self.index_file_fields(batch, record, seen);
        }
        self.add_tagged_file_record(batch, record, seen, tags, out_ids)
    }

    #[cfg(feature = "file-ingestion")]
    fn add_tagged_file_record(
        &mut self,
        batch: &mut SegmentIndexes,
        record: &dyn crate::Record,
        seen: &mut super::paths::SeenPathTrie,
        tags: &[&str],
        out_ids: &mut Vec<u32>,
    ) -> Result<(), Error> {
        debug_assert!(!record.is_raw_fallback() || tags.is_empty());
        let checkpoint = self.tags.checkpoint();
        self.tags.add_record(batch.count, tags, out_ids)?;
        let result = self.index_file_fields(batch, record, seen);
        if result.is_err() {
            self.tags.rollback(checkpoint);
            out_ids.clear();
        }
        result
    }

    #[cfg(feature = "file-ingestion")]
    fn index_file_fields(
        &mut self,
        batch: &mut SegmentIndexes,
        record: &dyn crate::Record,
        seen: &mut super::paths::SeenPathTrie,
    ) -> Result<(), Error> {
        assert!(batch.count < u32::MAX);
        assert!(batch.text.is_none());
        assert!(batch.custom_text.is_empty());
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
            for builder in &mut self.custom_text {
                builder.finish_record(slot);
            }
            batch.count += 1;
            return Ok(());
        }
        self.routes.add(
            batch,
            &mut self.field_builders,
            &mut self.text,
            seen,
            record,
            false,
        )?;
        self.feed_custom_fts(batch, slot, record, false)?;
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
    ) -> (
        Option<std::sync::Arc<BigramIndex>>,
        Vec<std::sync::Arc<BigramIndex>>,
    ) {
        assert!(workers > 0);
        assert_eq!(self.field_builders.len(), fields.len());
        let has_text = self.text.is_some();
        let custom_len = self.custom_text.len();
        let total_tasks = self.field_builders.len() + usize::from(has_text) + custom_len;
        // Small final tails do less sorting work than starting scoped threads would cost.
        const PARALLEL_FINISH_MIN_ROWS: u32 = 512;
        if workers <= 1 || count < PARALLEL_FINISH_MIN_ROWS || total_tasks <= 1 {
            seal_field_chunk(fields, &mut self.field_builders, count);
            let text = self
                .text
                .as_mut()
                .map(|builder| std::sync::Arc::new(builder.finish(count)));
            let custom = self
                .custom_text
                .iter_mut()
                .map(|builder| std::sync::Arc::new(builder.finish(count)))
                .collect();
            return (text, custom);
        }
        self.seal_fields_and_text_parallel(fields, count, workers)
    }

    fn seal_fields_and_text_parallel(
        &mut self,
        fields: &mut [FieldSegment],
        count: u32,
        workers: usize,
    ) -> (
        Option<std::sync::Arc<BigramIndex>>,
        Vec<std::sync::Arc<BigramIndex>>,
    ) {
        assert!(workers > 1);
        assert_eq!(self.field_builders.len(), fields.len());
        let has_text = self.text.is_some();
        let custom_len = self.custom_text.len();
        let extra = workers.saturating_sub(usize::from(has_text)).max(1);
        let custom_workers = if custom_len == 0 {
            0
        } else if self.field_builders.is_empty() {
            extra.min(custom_len)
        } else {
            ((extra * custom_len) / (custom_len + self.field_builders.len()))
                .max(1)
                .min(custom_len)
        };
        let field_workers = extra
            .saturating_sub(custom_workers)
            .max(usize::from(!self.field_builders.is_empty()))
            .min(self.field_builders.len());
        let mut custom_out: Vec<Option<std::sync::Arc<BigramIndex>>> = vec![None; custom_len];
        let text = std::thread::scope(|scope| {
            let mut rem_custom = self.custom_text.as_mut_slice();
            let mut rem_out = custom_out.as_mut_slice();
            for remaining in (1..=custom_workers).rev() {
                let end = rem_custom.len() - rem_custom.len().div_ceil(remaining);
                let (prefix_b, chunk_b) = rem_custom.split_at_mut(end);
                let (prefix_o, chunk_o) = rem_out.split_at_mut(end);
                rem_custom = prefix_b;
                rem_out = prefix_o;
                if remaining == 1 && !has_text && field_workers == 0 {
                    seal_custom_chunk(chunk_b, chunk_o, count);
                } else {
                    scope.spawn(move || seal_custom_chunk(chunk_b, chunk_o, count));
                }
            }
            let mut rem_fields = fields;
            let mut rem_builders = self.field_builders.as_mut_slice();
            for remaining in (1..=field_workers).rev() {
                let end = rem_fields.len() - rem_fields.len().div_ceil(remaining);
                let (prefix_f, chunk_f) = rem_fields.split_at_mut(end);
                let (prefix_b, chunk_b) = rem_builders.split_at_mut(end);
                rem_fields = prefix_f;
                rem_builders = prefix_b;
                if remaining == 1 && !has_text {
                    seal_field_chunk(chunk_f, chunk_b, count);
                } else {
                    scope.spawn(move || seal_field_chunk(chunk_f, chunk_b, count));
                }
            }
            self.text
                .as_mut()
                .map(|builder| std::sync::Arc::new(builder.finish(count)))
        });
        let custom: Vec<_> = custom_out.into_iter().map(Option::unwrap).collect();
        assert_eq!(custom.len(), custom_len);
        (text, custom)
    }

    /// The last partial segment may borrow idle workers to finish its independent dictionaries.
    pub(crate) fn finish_with_workers(
        &mut self,
        mut batch: SegmentIndexes,
        measure: bool,
        workers: usize,
    ) -> SegmentIndexes {
        assert_eq!(batch.fields.len(), self.field_builders.len());
        assert!(batch.text.is_none());
        assert!(batch.custom_text.is_empty());
        let started = measure.then(Instant::now);
        debug_assert!(batch.relation_targets.is_empty() || batch.count > 0);
        for field in &mut batch.fields {
            field.finish_presence(batch.count);
            field.relation_targets = batch.relation_targets.clone();
        }
        let has_text = self.text.is_some();
        let (text, custom_text) =
            self.seal_fields_and_text(&mut batch.fields, batch.count, workers);
        #[cfg(feature = "file-ingestion")]
        {
            batch.tags = self.tags.finish();
        }
        batch.text = text;
        batch.custom_text = custom_text;
        for field in &mut batch.fields {
            field.finish_order();
        }
        assert_eq!(batch.custom_text.len(), self.custom_text.len());
        batch.finalization_ns = started.map_or(0, |start| start.elapsed().as_nanos());
        assert_eq!(batch.text.is_some(), has_text);
        assert_eq!(self.staging_bytes(), 0);
        batch
    }
}

fn seal_field_chunk(fields: &mut [FieldSegment], builders: &mut [FlatFieldBuilder], count: u32) {
    assert_eq!(fields.len(), builders.len());
    for (field, builder) in fields.iter_mut().zip(builders) {
        field.seal_flat(builder.finish(count));
    }
}

fn seal_custom_chunk(
    builders: &mut [BigramBuilder],
    out: &mut [Option<std::sync::Arc<BigramIndex>>],
    count: u32,
) {
    assert_eq!(builders.len(), out.len());
    for (builder, slot) in builders.iter_mut().zip(out) {
        *slot = Some(std::sync::Arc::new(builder.finish(count)));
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
        let mut custom_texts: Vec<_> = settings
            .fts_indexes
            .into_iter()
            .map(|name| (name, TextIndex(Vec::with_capacity(segments.len()))))
            .collect();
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
            assert_eq!(custom_texts.len(), segment.custom_text.len());
            for ((_, backend), store) in custom_texts.iter_mut().zip(segment.custom_text) {
                backend.0.push(store);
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
        indexes.extend(
            custom_texts
                .into_iter()
                .map(|(name, backend)| backend.seal_target(crate::IndexTarget::Fts(name), count)),
        );
        indexes
    }
}

#[cfg(test)]
#[path = "build.test.rs"]
mod tests;
