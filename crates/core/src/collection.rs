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
    Url,
    Email,
    File,
    Directory,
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
            Self::Url => crate::Event::Url(text),
            Self::Email => crate::Event::Email(text),
            Self::File => crate::Event::File(text),
            Self::Directory => crate::Event::Directory(text),
            Self::Auto => return None,
        })
    }
}
/// Maximum number of custom named FTS bigram indexes per collection.
pub const FTS_INDEXES_MAX: usize = 32;
/// Maximum UTF-8 byte length of a custom FTS index name.
pub const FTS_NAME_BYTES_MAX: usize = 64;

const _: () = {
    assert!(FTS_INDEXES_MAX > 0);
    assert!(FTS_NAME_BYTES_MAX > 0);
};

/// Indexed field paths, whole-record FTS toggle, named custom FTS indexes, and loader version.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub fields: Vec<Path>,
    pub auto_fts: bool,
    pub fts_indexes: Vec<String>,
    pub loader_version: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            fields: Vec::new(),
            auto_fts: true,
            fts_indexes: Vec::new(),
            loader_version: String::new(),
        }
    }
}

impl Settings {
    /// Declare an additional named bigram FTS index (deduplicated, preserving insertion order).
    pub fn fts_index(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        if !self.fts_indexes.contains(&name) {
            self.fts_indexes.push(name);
        }
        self
    }

    /// Set an arbitrary-length loader version string stored in the manifest.
    /// Reopening a persisted cache with a different version returns `OpenError::SchemaChanged`.
    pub fn loader_version(mut self, version: impl Into<String>) -> Self {
        self.loader_version = version.into();
        self
    }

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

/// Construction limits for a single collection.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub struct BuildOptions {
    /// Publish readable malformed files as searchable raw records.
    pub index_failed_as_raw_text: bool,
    /// Defaults to available CPUs. Streaming cache builds scale the default worker count
    /// dynamically from available CPUs, available memory, and segment/FTS settings.
    pub max_workers: Option<NonZeroUsize>,
    /// Maximum records per sealed segment. `None` uses `RECORDS_PER_SEGMENT` (4,096).
    /// Must be a positive multiple of 64 and at most 65,536.
    pub segment_records: Option<u32>,
    /// Maximum field-staging bytes before sealing a segment early. `None` uses 8 MiB.
    pub segment_bytes: Option<usize>,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            index_failed_as_raw_text: true,
            max_workers: None,
            segment_records: None,
            segment_bytes: None,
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
    pub(crate) seen_paths_complete: bool,
    pub(crate) seen_paths: Vec<Path>,
    pub(crate) seen_path_types: Vec<crate::ObservedTypes>,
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
            crate::IndexTarget::WholeRecord | crate::IndexTarget::Fts(_) => None,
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

/// Custom FTS index names must be non-empty ASCII identifiers up to `FTS_NAME_BYTES_MAX` bytes,
/// starting with an ASCII letter or `_` and containing only ASCII alphanumerics, `_`, or `-`.
/// This matches the `index_name:"Term"` query syntax 1-to-1 with zero ambiguity.
pub fn is_valid_fts_index_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > FTS_NAME_BYTES_MAX {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn validate_settings(settings: &Settings) -> Result<(), Error> {
    validate_fields(&settings.fields)?;
    if settings.fts_indexes.len() > FTS_INDEXES_MAX {
        return Err(Error::InvalidFtsIndex(format!(
            "cannot declare more than {FTS_INDEXES_MAX} custom FTS indexes"
        )));
    }
    for (index, name) in settings.fts_indexes.iter().enumerate() {
        if !is_valid_fts_index_name(name) {
            return Err(Error::InvalidFtsIndex(name.clone()));
        }
        if settings.fts_indexes[..index].contains(name) {
            return Err(Error::DuplicateFtsIndex(name.clone()));
        }
    }
    if u32::try_from(settings.loader_version.len()).is_err() {
        return Err(Error::Storage("loader_version exceeds u32 bytes".into()));
    }
    assert!(settings.fts_indexes.len() <= FTS_INDEXES_MAX);
    assert!(u32::try_from(settings.loader_version.len()).is_ok());
    Ok(())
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

/// Maximum UTF-8 byte length of one record tag.
pub const TAG_BYTES_MAX: usize = 128;
/// Maximum number of tags attached to a single emitted record.
pub const TAGS_PER_RECORD_MAX: usize = 64;
/// Maximum number of distinct tags interned inside one segment.
pub const TAGS_PER_SEGMENT_MAX: usize = 65_536;

const _: () = {
    assert!(TAG_BYTES_MAX > 0);
    assert!(TAGS_PER_RECORD_MAX > 0);
    assert!(TAGS_PER_SEGMENT_MAX > 0);
    assert!(TAGS_PER_SEGMENT_MAX <= u32::MAX as usize);
};

/// Return `true` when `tag` is non-empty, within `TAG_BYTES_MAX`, and has no ASCII control bytes.
pub fn is_valid_tag(tag: &str) -> bool {
    !tag.is_empty() && tag.len() <= TAG_BYTES_MAX && !tag.bytes().any(|b| b < 0x20)
}

/// Validate a slice of record tags before ingestion or loader configuration.
pub fn validate_tags(tags: &[&str]) -> Result<(), Error> {
    if tags.len() > TAGS_PER_RECORD_MAX {
        return Err(Error::TooManyTags);
    }
    for &tag in tags {
        if !is_valid_tag(tag) {
            return Err(Error::InvalidTag(tag.to_owned()));
        }
    }
    assert!(tags.len() <= TAGS_PER_RECORD_MAX);
    Ok(())
}
