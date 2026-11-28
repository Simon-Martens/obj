use std::{num::NonZeroUsize, thread, time::Instant};

use serde_json::Value;

use crate::{
    Error, Path,
    diagnostics::BuildDiagnostics,
    index::{Index, IndexInfo, SegmentIndexes},
    ingestion,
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

/// Limits parallel construction for a single collection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BuildOptions {
    /// Defaults to available CPUs. One selects inline construction.
    pub max_workers: Option<NonZeroUsize>,
}

impl BuildOptions {
    fn workers(self, segments: usize) -> usize {
        let limit = segments.min(self.max_workers.map_or(usize::MAX, NonZeroUsize::get));
        if limit <= 1 {
            return limit;
        }
        limit.min(thread::available_parallelism().map_or(1, NonZeroUsize::get))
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
        Self::build_with_options(records, settings, BuildOptions::default())
    }

    /// Build on scoped workers, respecting a per-build worker cap.
    pub fn build_with_options(
        records: &'records [Value],
        settings: Settings,
        options: BuildOptions,
    ) -> Result<Self, Error> {
        Self::construct(
            records,
            settings,
            RECORDS_PER_SEGMENT,
            Backend::Memory,
            options,
            None,
        )
    }

    /// Build with phase timings and a logical payload inventory.
    pub fn build_with_diagnostics(
        records: &'records [Value],
        settings: Settings,
    ) -> Result<(Self, BuildDiagnostics), Error> {
        Self::build_with_diagnostics_and_options(records, settings, BuildOptions::default())
    }

    /// Measure wall time and summed worker phase times for a capped build.
    pub fn build_with_diagnostics_and_options(
        records: &'records [Value],
        settings: Settings,
        options: BuildOptions,
    ) -> Result<(Self, BuildDiagnostics), Error> {
        let started = Instant::now();
        let mut report = BuildDiagnostics::default();
        let collection = Self::construct(
            records,
            settings,
            RECORDS_PER_SEGMENT,
            Backend::Memory,
            options,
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
        backend: Backend,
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
        records: &'records [Value],
        settings: Settings,
        segment_size: u32,
        backend: Backend,
        options: BuildOptions,
        mut report: Option<&mut BuildDiagnostics>,
    ) -> Result<Self, Error> {
        validate_fields(&settings.fields)?;
        let segments = segmentation::layout(records.len(), segment_size)?;
        let has_indexes = settings.auto_fts || !settings.fields.is_empty();
        let measure = report.is_some();
        let (built, workers) = if has_indexes {
            ingestion::dispatch(&segments, options.workers(segments.len()), |segment| {
                SegmentIndexes::build(&records[segment.ordinals()], &settings, backend, measure)
            })?
        } else {
            (Vec::new(), 0)
        };
        if let Some(report) = report.as_deref_mut() {
            report.workers = workers;
        }
        let mut indexes: Vec<_> = settings
            .fields
            .into_iter()
            .map(|path| Index::field(path, segments.len()))
            .collect();

        if settings.auto_fts {
            indexes.push(Index::text(segments.len()));
        }
        for segment in built {
            segment.append_to(&mut indexes, report.as_deref_mut());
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
