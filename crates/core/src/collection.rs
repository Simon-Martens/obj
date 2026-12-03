use crate::{
    Error, Path, Records,
    index::{Index, IndexInfo},
    segmentation::SegmentRange,
};
use std::{num::NonZeroUsize, thread};

/// Optional semantic interpretation of text at a configured path.
#[derive(
    serde::Deserialize,
    serde::Serialize,
    Clone,
    Copy,
    Debug,
    Default,
    Eq,
    PartialEq,
    Ord,
    PartialOrd,
)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub enum FieldType {
    #[default]
    Auto,
    Date,
    Time,
    Datetime,
    Ip,
    Id,
}
impl FieldType {
    /// Parse a loader-provided string as a native domain scalar.
    pub fn parse_event(self, text: &str) -> Option<crate::Event<'_>> {
        Some(match self {
            Self::Date => crate::Event::Date(crate::DateKey::parse(text)?),
            Self::Time => crate::Event::Time(crate::TimeKey::parse(text)?),
            Self::Datetime => crate::Event::Datetime(crate::DatetimeKey::parse(text)?),
            Self::Ip => crate::Event::Ip(crate::IpKey::parse(text)?),
            Self::Id => crate::Event::Id(text),
            Self::Auto => return None,
        })
    }
}
/// The fields to index and whether to build a whole-record text index.
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq)]
#[serde(default)]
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

impl Settings {
    /// Default settings (no indexed field paths, `auto_fts: true`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Create settings indexing `fields` with `auto_fts: true`.
    pub fn with_fields(fields: impl IntoIterator<Item = Path>) -> Self {
        let mut settings = Self::new();
        for path in fields {
            settings = settings.field(path);
        }
        settings
    }

    /// Add one field path to index (deduplicated, preserving insertion order).
    pub fn field(mut self, path: Path) -> Self {
        if !self.fields.contains(&path) {
            self.fields.push(path);
        }
        self
    }

    /// Parse and add one field path to index.
    pub fn parse_field(self, path: &str) -> Result<Self, Error> {
        Ok(self.field(Path::parse(path)?))
    }

    /// Parse and add multiple field paths to index.
    pub fn parse_fields<I, S>(mut self, paths: I) -> Result<Self, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for path in paths {
            self = self.parse_field(path.as_ref())?;
        }
        Ok(self)
    }

    /// Enable or disable whole-record automatic full-text indexing.
    pub fn auto_fts(mut self, enabled: bool) -> Self {
        self.auto_fts = enabled;
        self
    }
}

/// Physical per-segment dictionary representation for field indexes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FieldBackend {
    /// Direct flat sorted byte arena (`FlatFieldStore`), built without `BTreeMap`.
    #[default]
    Flat,
    /// Legacy in-memory `BTreeMap<ScalarKey, Slots>` backend retained for benchmarking.
    BTree,
}

/// Physical per-segment posting representation for whole-record bigram FTS.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FtsBackend {
    /// Packed sparse LEB128 / dense bitset columns (`Packed`).
    #[default]
    Packed,
    /// Legacy `BTreeMap<u16, Slots>` bigram channels retained for benchmarking.
    BTree,
}

/// Construction limits and backend selection for a single collection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BuildOptions {
    /// Publish readable malformed files as searchable raw records.
    pub index_failed_as_raw_text: bool,
    /// Defaults to available CPUs. Streaming cache builds default to at most six workers
    /// to bound simultaneous parsing, full-text indexing, and serialization buffers.
    pub max_workers: Option<NonZeroUsize>,
    /// Maximum records per sealed segment. `None` uses `RECORDS_PER_SEGMENT` (4,096).
    /// Must be a positive multiple of 64 and at most 65,536.
    pub segment_records: Option<u32>,
    /// Maximum field-staging bytes before sealing a segment early. `None` uses 8 MiB.
    pub segment_bytes: Option<usize>,
    /// Field-index dictionary backend.
    pub field_backend: FieldBackend,
    /// Whole-record bigram FTS storage backend.
    pub fts_backend: FtsBackend,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            index_failed_as_raw_text: true,
            max_workers: None,
            segment_records: None,
            segment_bytes: None,
            field_backend: FieldBackend::default(),
            fts_backend: FtsBackend::default(),
        }
    }
}

impl BuildOptions {
    pub(crate) fn workers(self, segments: usize) -> usize {
        let limit = segments.min(self.max_workers.map_or(usize::MAX, NonZeroUsize::get));
        if limit <= 1 {
            return limit;
        }
        limit.min(thread::available_parallelism().map_or(1, NonZeroUsize::get))
    }

    pub(crate) fn resolve_segment_records(self) -> Result<u32, Error> {
        let records = self
            .segment_records
            .unwrap_or(crate::segmentation::RECORDS_PER_SEGMENT);
        if records == 0
            || !records.is_multiple_of(64)
            || records > crate::segmentation::SEGMENT_RECORDS_MAX
        {
            return Err(Error::Storage(
                "segment_records must be a nonzero multiple of 64 up to 65536".into(),
            ));
        }
        assert!(records.is_multiple_of(64));
        assert!(records <= crate::segmentation::SEGMENT_RECORDS_MAX);
        Ok(records)
    }

    pub(crate) fn resolve_segment_bytes(self) -> Result<usize, Error> {
        let bytes = self
            .segment_bytes
            .unwrap_or(crate::segmentation::SEGMENT_BYTES_MAX);
        if bytes == 0 {
            return Err(Error::Storage("segment_bytes must be nonzero".into()));
        }
        assert!(bytes > 0);
        Ok(bytes)
    }
}

/// An immutable collection borrowing decoded records in input order.
pub struct Collection<'a, R> {
    pub(crate) seen_paths: Vec<Path>,
    pub(crate) seen_relations: Vec<(Path, Vec<String>)>,
    pub(crate) records: Records<'a, R>,
    pub(crate) segments: Vec<SegmentRange>,
    pub(crate) indexes: Vec<Index>,
}

impl<R> Collection<'_, R> {
    /// Read an indexed field's value(s) for `ordinal` directly from the segment forward column.
    ///
    /// Returns `Ok(None)` when `path` is not covered by a field index on `ordinal`'s segment.
    /// Returns `Err(Error::InvalidRecordRange)` when `ordinal` is out of bounds.
    pub fn indexed_field_value(
        &self,
        ordinal: u64,
        path: &Path,
    ) -> Result<Option<crate::IndexedFieldValue>, Error> {
        if ordinal >= self.records.rows.len() as u64 {
            return Err(Error::InvalidRecordRange);
        }
        let Some(index) = self
            .indexes
            .iter()
            .find(|idx| matches!(&idx.info.target, crate::IndexTarget::Field(p) if p == path))
        else {
            return Ok(None);
        };
        let Some(field) = index.field_index() else {
            return Ok(None);
        };
        let ord = ordinal as usize;
        let seg_idx = self.segments.partition_point(|s| s.ordinals().end <= ord);
        let seg = self.segments[seg_idx];
        let slot = u32::try_from(ord - seg.ordinals().start).expect("slot fits u32");
        field.forward_value(seg_idx, slot)
    }
    /// Describe configured field indexes followed by whole-record text when enabled.
    /// Read live segment-local postings for the supplied identifiers in one target collection.
    #[allow(dead_code)] // Consumed by the next cross-collection planner.
    pub(crate) fn relation_slots(
        &self,
        path: &crate::Path,
        collection: &str,
        ids: &[&str],
    ) -> Result<Vec<crate::storage::Slots>, Error> {
        self.relation_rows(path, collection, Some(ids))
    }

    /// Read live segment-local postings for all references to one collection.
    #[allow(dead_code)] // Consumed by the next cross-collection planner.
    pub(crate) fn relation_target_slots(
        &self,
        path: &crate::Path,
        collection: &str,
    ) -> Result<Vec<crate::storage::Slots>, Error> {
        self.relation_rows(path, collection, None)
    }

    fn relation_rows(
        &self,
        path: &crate::Path,
        collection: &str,
        ids: Option<&[&str]>,
    ) -> Result<Vec<crate::storage::Slots>, Error> {
        let field = self
            .indexes
            .iter()
            .find(|i| matches!(&i.info.target, crate::IndexTarget::Field(p) if p == path))
            .and_then(|i| i.field_index())
            .ok_or(Error::InvalidPredicate("field is not indexed"))?;
        field.relation_rows(collection, ids, &crate::CancelToken::none())
    }

    /// Indexed field paths that have observed identifier (`Event::Id`) values.
    pub fn id_fields(&self) -> impl Iterator<Item = &crate::Path> {
        self.indexes.iter().filter_map(|i| match &i.info.target {
            crate::IndexTarget::Field(path) if i.field_index().is_some_and(|f| f.has_ids()) => {
                Some(path)
            }
            _ => None,
        })
    }

    /// Observed relation paths (indexed and unindexed) with their sorted target collection names.
    pub fn relations(&self) -> impl Iterator<Item = (&crate::Path, &[String])> {
        let indexed = self.indexes.iter().filter_map(|i| match &i.info.target {
            crate::IndexTarget::Field(path) => {
                let targets = i.field_index()?.relation_targets();
                (!targets.is_empty()).then_some((path, targets))
            }
            crate::IndexTarget::WholeRecord => None,
        });
        let unindexed = self.seen_relations.iter().filter_map(|(path, targets)| {
            let is_indexed = self
                .indexes
                .iter()
                .any(|i| matches!(&i.info.target, crate::IndexTarget::Field(p) if p == path));
            (!is_indexed && !targets.is_empty()).then_some((path, targets.as_slice()))
        });
        indexed.chain(unindexed)
    }

    pub fn indexes(&self) -> impl ExactSizeIterator<Item = &IndexInfo> {
        self.indexes.iter().map(|index| &index.info)
    }
}

pub(crate) fn validate_fields(fields: &[Path]) -> Result<(), Error> {
    for (index, path) in fields.iter().enumerate() {
        if path.0.len() > crate::model::record::DEPTH_MAX {
            return Err(Error::DepthLimit);
        }
        if fields[..index].contains(path) {
            return Err(Error::DuplicateField(path.clone()));
        }
    }
    Ok(())
}
