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

/// A dynamically discovered posting and optional flat staging buffer until seal.
#[derive(Clone)]
pub(super) struct DynamicField {
    pub(super) field: FieldSegment,
    builder: Option<FlatFieldBuilder>,
}

/// Sealed dictionaries in settings order, plus optional worker phase measurements.
#[derive(Clone)]
pub(crate) struct SegmentIndexes {
    #[cfg(feature = "file-ingestion")]
    pub(crate) raw_fallback: Option<std::sync::Arc<super::Slots>>,
    pub(crate) seen: super::paths::SeenPathTrie,
    pub(super) dynamic: std::collections::BTreeMap<crate::Path, DynamicField>,
    pub(crate) relation_targets: std::sync::Arc<super::relations::RelationTargets>,
    pub(super) fields: Vec<FieldSegment>,
    text: Option<std::sync::Arc<BigramIndex>>,
    pub(crate) count: u32,
    pub(super) field_ns: u128,
    pub(super) fts_ns: u128,
    finalization_ns: u128,
}

impl SegmentIndexes {
    /// Record a dynamically discovered ID or relation scalar and return added flat staging bytes.
    pub(super) fn dynamic_scalar(
        &mut self,
        path: crate::Path,
        event: crate::Event<'_>,
        element: bool,
        repeated: bool,
        backend: DictionaryBackend,
    ) -> Result<usize, Error> {
        let key = match event {
            crate::Event::Relation { collection, id } => crate::model::ScalarKey::Relation {
                target: std::sync::Arc::make_mut(&mut self.relation_targets).intern(collection)?,
                id: id.into(),
            },
            crate::Event::Id(id) => crate::model::ScalarKey::Id(id.into()),
            _ => unreachable!("only identifiers trigger automatic postings"),
        };
        let slot = super::field::posting_slot(self.count, element);
        let dynamic = self.dynamic.entry(path).or_insert_with(|| {
            let mut field = FieldSegment::new(backend);
            field.partial_presence = true;
            DynamicField {
                field,
                builder: (backend == DictionaryBackend::Flat).then(Default::default),
            }
        });
        let field = &mut dynamic.field;
        field.observe_event(event);
        if element {
            field.mark_container(&crate::model::ScalarKey::NonEmptyArray);
        }
        if repeated {
            field.implicit_array();
        }
        field.mark_present(self.count);
        if let Some(builder) = &mut dynamic.builder {
            let before = builder.staging_bytes();
            builder.push_key(slot, &key);
            let added = builder.staging_bytes() - before;
            assert!(added > 0);
            Ok(added)
        } else {
            field.insert(slot, key)?;
            Ok(0)
        }
    }

    /// Infer the dictionary backend of this segment from existing fields, defaulting to flat.
    pub(crate) fn inferred_backend(&self) -> DictionaryBackend {
        self.fields
            .first()
            .or_else(|| self.dynamic.values().next().map(|d| &d.field))
            .map_or(DictionaryBackend::Flat, FieldSegment::backend)
    }

    /// Append dynamically discovered fields in canonical path order, padding missing paths.
    pub(crate) fn align_dynamic(&mut self, paths: &[crate::Path], backend: DictionaryBackend) {
        let before = self.fields.len();
        for path in paths {
            let field = self
                .dynamic
                .remove(path)
                .map(|d| d.field)
                .unwrap_or_else(|| {
                    let mut field = FieldSegment::new(backend);
                    field.count = self.count;
                    field.partial_presence = true;
                    field.relation_targets = self.relation_targets.clone();
                    field
                });
            self.fields.push(field);
        }
        assert!(self.dynamic.is_empty());
        assert_eq!(self.fields.len(), before + paths.len());
    }

    /// Pad trailing dynamic field slots for an older persisted segment to `target_len`.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn pad_dynamic_fields(&mut self, target_len: usize, backend: DictionaryBackend) {
        assert!(self.fields.len() <= target_len);
        assert!(self.dynamic.is_empty());
        while self.fields.len() < target_len {
            let mut field = FieldSegment::new(backend);
            field.count = self.count;
            field.partial_presence = true;
            field.relation_targets = self.relation_targets.clone();
            self.fields.push(field);
        }
        assert_eq!(self.fields.len(), target_len);
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn detach_dynamic(&mut self, base: usize, paths: &[crate::Path]) {
        assert!(self.fields.len() >= base);
        for (path, field) in paths.iter().zip(self.fields.drain(base..)) {
            self.dynamic.insert(
                path.clone(),
                DynamicField {
                    field,
                    builder: None,
                },
            );
        }
    }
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
            dynamic: Default::default(),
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
    dynamic_bytes: usize,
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
            buffers: if backend != DictionaryBackend::Flat {
                vec![String::new(); settings.fields.len()]
            } else {
                Vec::new()
            },
            field_count: settings.fields.len(),
            dynamic_bytes: 0,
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
        bytes + self.dynamic_bytes
    }

    pub(crate) fn empty_indexes(&self) -> SegmentIndexes {
        SegmentIndexes {
            #[cfg(feature = "file-ingestion")]
            raw_fallback: None,
            dynamic: Default::default(),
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
        self.routes.add(
            batch,
            &mut self.buffers,
            &mut self.field_builders,
            &mut self.text,
            record,
            measure,
            self.backend,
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
        assert!(before < u32::MAX);
        assert!(batch.text.is_none());
        let before_bytes = self.staging_bytes();
        let field_backend = if self.backend == DictionaryBackend::Flat {
            crate::FieldBackend::Flat
        } else {
            crate::FieldBackend::BTree
        };
        let expected_cost = row.flat_bytes(field_backend);
        let added_dynamic = row.apply(
            batch,
            &mut self.field_builders,
            &mut self.text,
            self.backend,
        )?;
        self.dynamic_bytes += added_dynamic;
        assert_eq!(batch.count, before + 1);
        assert_eq!(self.staging_bytes() - before_bytes, expected_cost);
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
                field.seal_flat(builder.finish());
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
        for dynamic in batch.dynamic.values_mut() {
            if let Some(mut builder) = dynamic.builder.take() {
                dynamic.field.seal_flat(builder.finish());
            }
            dynamic.field.finish_presence(batch.count);
            dynamic.field.relation_targets = batch.relation_targets.clone();
        }
        self.dynamic_bytes = 0;
        debug_assert!(batch.relation_targets.is_empty() || batch.count > 0);
        for field in &mut batch.fields {
            field.finish_presence(batch.count);
            field.relation_targets = batch.relation_targets.clone();
        }
        let has_text = self.text.is_some();
        batch.text = self.seal_fields_and_text(&mut batch.fields, batch.count, workers);
        for field in batch
            .fields
            .iter_mut()
            .chain(batch.dynamic.values_mut().map(|d| &mut d.field))
        {
            field.finish_order();
        }
        batch.finalization_ns = started.map_or(0, |start| start.elapsed().as_nanos());
        assert_eq!(batch.text.is_some(), has_text);
        assert_eq!(self.staging_bytes(), 0);
        batch
    }
}

impl SegmentIndexes {
    fn dynamic_paths(segments: &[Self]) -> Vec<crate::Path> {
        segments
            .iter()
            .flat_map(|seg| seg.dynamic.keys().cloned())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Rebuild complete postings for dynamically discovered paths in one resident segment.
    fn complete_resident_segment<R>(
        seg: &mut Self,
        records: Records<'_, R>,
        range: &crate::segmentation::SegmentRange,
        paths: &[crate::Path],
        builder: &mut SegmentBuilder<'_>,
    ) -> Result<(), Error> {
        assert!(!paths.is_empty());
        assert_eq!(seg.count as usize, range.ordinals().len());
        let mut batch = builder.start();
        batch.relation_targets = seg.relation_targets.clone();
        for ordinal in range.ordinals() {
            builder.add(&mut batch, &records.view(ordinal), false)?;
        }
        let batch = builder.finish(batch, false);
        assert_eq!(seg.count, batch.count);
        seg.relation_targets = batch.relation_targets;
        for field in &mut seg.fields {
            field.relation_targets = seg.relation_targets.clone();
        }
        for (path, mut field) in paths.iter().zip(batch.fields) {
            // Resident completion visited every record in the segment, so presence is complete.
            field.partial_presence = false;
            seg.dynamic.insert(
                path.clone(),
                DynamicField {
                    field,
                    builder: None,
                },
            );
        }
        Ok(())
    }

    /// Complete dynamically discovered resident postings on a single thread.
    pub(crate) fn complete_resident_fields_serial<R>(
        segments: &mut [Self],
        records: Records<'_, R>,
        ranges: &[crate::segmentation::SegmentRange],
        backend: DictionaryBackend,
    ) -> Result<(), Error> {
        assert_eq!(segments.len(), ranges.len());
        let paths = Self::dynamic_paths(segments);
        if paths.is_empty() {
            return Ok(());
        }
        let settings = Settings {
            fields: paths.clone(),
            auto_fts: false,
        };
        let mut builder = SegmentBuilder::new(&settings, backend, FtsBackend::default());
        builder.routes.discover = false;
        for (seg, range) in segments.iter_mut().zip(ranges) {
            Self::complete_resident_segment(seg, records, range, &paths, &mut builder)?;
        }
        Ok(())
    }

    /// Complete dynamically discovered resident postings in parallel up to `workers`.
    pub(crate) fn complete_resident_fields_parallel<R: Sync>(
        segments: &mut [Self],
        records: Records<'_, R>,
        ranges: &[crate::segmentation::SegmentRange],
        backend: DictionaryBackend,
        workers: usize,
    ) -> Result<(), Error> {
        assert_eq!(segments.len(), ranges.len());
        let paths = Self::dynamic_paths(segments);
        if paths.is_empty() {
            return Ok(());
        }
        let worker_count = workers.max(1).min(segments.len());
        if worker_count <= 1 {
            return Self::complete_resident_fields_serial(segments, records, ranges, backend);
        }
        let settings = Settings {
            fields: paths.clone(),
            auto_fts: false,
        };
        let jobs = std::sync::Mutex::new(Some(segments.iter_mut().zip(ranges)));
        let failure = std::sync::Mutex::new(None);
        let work = || {
            let mut builder = SegmentBuilder::new(&settings, backend, FtsBackend::default());
            builder.routes.discover = false;
            loop {
                let job = jobs.lock().unwrap().as_mut().and_then(Iterator::next);
                let Some((seg, range)) = job else { break };
                if let Err(err) =
                    Self::complete_resident_segment(seg, records, range, &paths, &mut builder)
                {
                    jobs.lock().unwrap().take();
                    let mut guard = failure.lock().unwrap();
                    if guard.is_none() {
                        *guard = Some(err);
                    }
                    break;
                }
            }
        };
        std::thread::scope(|scope| {
            for _ in 1..worker_count {
                scope.spawn(work);
            }
            work();
        });
        if let Some(err) = failure.into_inner().unwrap() {
            return Err(err);
        }
        Ok(())
    }

    pub(crate) fn assemble(
        settings: Settings,
        segments: Vec<Self>,
        report: Option<&mut BuildDiagnostics>,
    ) -> Vec<Index> {
        Self::assemble_targets(settings, &[], segments, report)
    }

    pub(crate) fn assemble_targets(
        settings: Settings,
        declared: &[crate::IndexTarget],
        segments: Vec<Self>,
        mut report: Option<&mut BuildDiagnostics>,
    ) -> Vec<Index> {
        let mut targets = crate::index::merge_index_targets(&settings.fields, declared)
            .expect("validated declaration");
        let paths = Self::dynamic_paths(&segments);
        targets.extend(paths.iter().cloned().map(crate::IndexTarget::Field));
        let mut segments = segments;
        for seg in &mut segments {
            let backend = seg.inferred_backend();
            seg.align_dynamic(&paths, backend);
        }
        let mut fields: Vec<_> = targets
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
            .map(|(target, backend)| backend.seal_observed(target, count))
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
