//! Construction over a borrowed slice, including the single-threaded non-Sync path.
use crate::{
    BuildOptions, Collection, Error, Records, Settings,
    collection::validate_fields,
    diagnostics::BuildDiagnostics,
    index::Index,
    ingestion,
    segmentation::{self, SegmentRange},
    storage::{DictionaryBackend, SegmentBuilder, SegmentIndexes},
};
use std::time::Instant;

impl<'a, R: Sync> Collection<'a, R> {
    /// Build a collection over the caller's records.
    pub fn build(records: impl Into<Records<'a, R>>, settings: Settings) -> Result<Self, Error> {
        Self::build_with_options(records, settings, BuildOptions::default())
    }

    /// Build on scoped workers, respecting a per-build worker cap.
    pub fn build_with_options(
        records: impl Into<Records<'a, R>>,
        settings: Settings,
        options: BuildOptions,
    ) -> Result<Self, Error> {
        let segment_records = options.resolve_segment_records()?;
        let _ = options.resolve_segment_bytes()?;
        assert!(segment_records > 0);
        assert!(segment_records.is_multiple_of(64));
        Self::construct(
            records,
            settings,
            segment_records,
            DictionaryBackend::from_field_backend(options.field_backend),
            options,
            None,
        )
    }

    /// Build with phase timings and a logical payload inventory.
    pub fn build_with_diagnostics(
        records: impl Into<Records<'a, R>>,
        settings: Settings,
    ) -> Result<(Self, BuildDiagnostics), Error> {
        Self::build_with_diagnostics_and_options(records, settings, BuildOptions::default())
    }

    /// Measure wall time and summed worker phase times for a capped build.
    pub fn build_with_diagnostics_and_options(
        records: impl Into<Records<'a, R>>,
        settings: Settings,
        options: BuildOptions,
    ) -> Result<(Self, BuildDiagnostics), Error> {
        let segment_records = options.resolve_segment_records()?;
        let _ = options.resolve_segment_bytes()?;
        assert!(segment_records > 0);
        assert!(segment_records.is_multiple_of(64));
        Self::measure_build(|report| {
            Self::construct(
                records,
                settings,
                segment_records,
                DictionaryBackend::from_field_backend(options.field_backend),
                options,
                Some(report),
            )
        })
    }

    #[cfg(test)]
    pub(crate) fn build_segmented(
        records: impl Into<Records<'a, R>>,
        settings: Settings,
        segment_size: u32,
        backend: DictionaryBackend,
    ) -> Result<Self, Error> {
        Self::construct(
            records,
            settings,
            segment_size,
            backend,
            BuildOptions::default(),
            None,
        )
    }

    pub(crate) fn construct(
        records: impl Into<Records<'a, R>>,
        settings: Settings,
        segment_size: u32,
        backend: DictionaryBackend,
        options: BuildOptions,
        report: Option<&mut BuildDiagnostics>,
    ) -> Result<Self, Error> {
        let resolved_records = options.resolve_segment_records()?;
        let resolved_bytes = options.resolve_segment_bytes()?;
        assert!(resolved_records > 0);
        assert!(resolved_bytes > 0);
        let records = records.into();
        Self::construct_with(
            records,
            settings,
            segment_size,
            report,
            |segments, settings, measure| {
                let (mut built, workers) = ingestion::dispatch(
                    segments,
                    options.workers(segments.len()),
                    || SegmentBuilder::new(settings, backend, options.fts_backend),
                    |builder, segment| builder.build(records.range(segment.ordinals()), measure),
                )?;
                SegmentIndexes::complete_resident_fields_parallel(
                    &mut built, records, segments, backend, workers,
                )?;
                Ok((built, workers))
            },
        )
    }
}

impl<'a, R> Collection<'a, R> {
    /// Build on the current thread, including records that cannot be shared across threads.
    pub fn build_serial(
        records: impl Into<Records<'a, R>>,
        settings: Settings,
    ) -> Result<Self, Error> {
        Self::serial(records, settings, None)
    }

    /// Collect the same phase timings and inventory for a single-threaded build.
    pub fn build_serial_with_diagnostics(
        records: impl Into<Records<'a, R>>,
        settings: Settings,
    ) -> Result<(Self, BuildDiagnostics), Error> {
        Self::measure_build(|report| Self::serial(records, settings, Some(report)))
    }

    fn serial(
        records: impl Into<Records<'a, R>>,
        settings: Settings,
        report: Option<&mut BuildDiagnostics>,
    ) -> Result<Self, Error> {
        let options = BuildOptions::default();
        let segment_records = options.resolve_segment_records()?;
        let backend = DictionaryBackend::from_field_backend(options.field_backend);
        let records = records.into();
        assert!(segment_records > 0);
        assert!(segment_records.is_multiple_of(64));
        Self::construct_with(
            records,
            settings,
            segment_records,
            report,
            |segments, settings, measure| {
                let mut builder = SegmentBuilder::new(settings, backend, options.fts_backend);
                let mut built = segments
                    .iter()
                    .map(|s| builder.build(records.range(s.ordinals()), measure))
                    .collect::<Result<Vec<_>, _>>()?;
                SegmentIndexes::complete_resident_fields_serial(
                    &mut built, records, segments, backend,
                )?;
                Ok((built, 1))
            },
        )
    }

    fn measure_build(
        build: impl FnOnce(&mut BuildDiagnostics) -> Result<Self, Error>,
    ) -> Result<(Self, BuildDiagnostics), Error> {
        let started = Instant::now();
        let mut report = BuildDiagnostics::default();
        let collection = build(&mut report)?;
        report.total_ns = started.elapsed().as_nanos();
        report.records = collection.records.rows.len() as u64;
        report.segments = collection.segments.len() as u32;
        report.indexes = collection
            .indexes
            .iter()
            .map(Index::inventory)
            .collect::<Result<_, _>>()?;
        Ok((collection, report))
    }

    fn construct_with(
        records: Records<'a, R>,
        settings: Settings,
        segment_size: u32,
        mut report: Option<&mut BuildDiagnostics>,
        build: impl FnOnce(
            &[SegmentRange],
            &Settings,
            bool,
        ) -> Result<(Vec<SegmentIndexes>, usize), Error>,
    ) -> Result<Self, Error> {
        validate_fields(&settings.fields)?;
        let segments = segmentation::layout(records.rows.len(), segment_size)?;
        let measure = report.is_some();
        let (built, workers) = if !segments.is_empty() {
            build(&segments, &settings, measure)?
        } else {
            (Vec::new(), 0)
        };
        if let Some(report) = report.as_deref_mut() {
            report.workers = workers;
        }
        let mut seen = crate::storage::paths::SeenPathTrie::default();
        for seg in &built {
            seen.merge(&seg.seen);
        }
        let indexes = SegmentIndexes::assemble(settings, built, report);
        Ok(Self {
            seen_paths: seen.to_paths(),
            records,
            segments,
            indexes,
        })
    }
}
