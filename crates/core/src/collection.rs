use crate::{
    Error, Path, Records,
    index::{Index, IndexInfo},
    segmentation::SegmentRange,
};
use std::{num::NonZeroUsize, thread};

/// Optional semantic interpretation of text at a configured path.
#[derive(serde::Deserialize, serde::Serialize, Clone, Copy, Debug, Default, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub enum FieldType {
    #[default]
    Auto,
    Date,
    Time,
    Datetime,
    Ip,
}
impl FieldType {
    /// Interpret a text sort key under this schema, retaining malformed strings verbatim.
    pub fn sort_value(self, value: crate::Value) -> crate::Value {
        if let crate::Value::String(s) = &value
            && let Some(e) = self.parse_event(s)
        {
            match e {
                crate::Event::Date(v) => return crate::Value::Date(v),
                crate::Event::Time(v) => return crate::Value::Time(v),
                crate::Event::Datetime(v) => return crate::Value::Datetime(v),
                crate::Event::Ip(v) => return crate::Value::Ip(v),
                _ => unreachable!("parsed domain"),
            }
        }
        value
    }
    pub(crate) fn coerce(self, event: crate::Event<'_>) -> crate::Event<'_> {
        match event {
            crate::Event::Text(s) => self.parse_event(s).unwrap_or(event),
            _ => event,
        }
    }

    pub(crate) fn parse_event(self, text: &str) -> Option<crate::Event<'static>> {
        Some(match self {
            Self::Date => crate::Event::Date(crate::DateKey::parse(text)?),
            Self::Time => crate::Event::Time(crate::TimeKey::parse(text)?),
            Self::Datetime => crate::Event::Datetime(crate::DatetimeKey::parse(text)?),
            Self::Ip => crate::Event::Ip(crate::IpKey::parse(text)?),
            Self::Auto => return None,
        })
    }
}
/// The fields to index and whether to build a whole-record text index.
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq)]
#[serde(default)]
pub struct Settings {
    #[serde(default, deserialize_with = "deserialize_field_types")]
    pub field_types: std::collections::BTreeMap<Path, FieldType>,
    pub fields: Vec<Path>,
    pub auto_fts: bool,
}

fn deserialize_field_types<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<std::collections::BTreeMap<Path, FieldType>, D::Error> {
    use serde::Deserialize;
    let fields = std::collections::BTreeMap::<String, FieldType>::deserialize(deserializer)?;
    let mut types = std::collections::BTreeMap::new();
    for (name, ty) in fields {
        let path = name.parse().map_err(serde::de::Error::custom)?;
        if types.insert(path, ty).is_some() {
            return Err(serde::de::Error::custom(format!(
                "duplicate typed path {name}"
            )));
        }
    }
    Ok(types)
}

impl Settings {
    pub fn field_type(&self, path: &Path) -> FieldType {
        self.field_types.get(path).copied().unwrap_or_default()
    }
    pub fn with_field_type(mut self, path: Path, ty: FieldType) -> Self {
        self.field_types.insert(path, ty);
        self
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            field_types: Default::default(),
            fields: Vec::new(),
            auto_fts: true,
        }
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
    /// Defaults to available CPUs. One selects inline construction.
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
    pub(crate) field_types: std::collections::BTreeMap<Path, FieldType>,
    pub(crate) seen_paths: Vec<Path>,
    pub(crate) records: Records<'a, R>,
    pub(crate) segments: Vec<SegmentRange>,
    pub(crate) indexes: Vec<Index>,
}

impl<R> Collection<'_, R> {
    /// Describe configured field indexes followed by whole-record text when enabled.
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
