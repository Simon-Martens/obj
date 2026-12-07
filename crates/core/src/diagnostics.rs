//! Optional build, index, and execution observations.

use crate::{IndexInfo, QuerySummary};

/// How a [`FileCollection`](crate::FileCollection) snapshot was initially loaded.
#[cfg(feature = "file-ingestion")]
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadOrigin {
    /// Built in memory from source files.
    Built,
    /// Opened from an existing persisted cache.
    OpenedCache,
    /// Streamed directly from source files to a cache directory and reopened.
    BuiltToCache,
}

/// Build or cache-open telemetry captured when a [`FileCollection`](crate::FileCollection) is created.
#[cfg(feature = "file-ingestion")]
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub struct FileBuildStats {
    pub origin: LoadOrigin,
    /// Wall-clock duration in nanoseconds for the build or cache open.
    pub total_ns: u128,
    /// Discovery phase wall-clock duration in nanoseconds (`0` when opened from cache).
    pub discover_ns: u128,
    pub files_discovered: u64,
    pub files_indexed: u64,
    pub files_failed: u64,
    pub records: u64,
    pub segments: u32,
    pub workers: u32,
    /// Total source bytes read during ingestion (`0` on cache open).
    pub source_bytes_read: u64,
    /// Total persisted cache bytes mapped or loaded (`0` on pure in-memory build).
    pub cache_bytes_mapped: u64,
}

/// Summary timing captured when opening a multi-collection [`FileIndex`](crate::FileIndex).
#[cfg(feature = "file-ingestion")]
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub struct IndexOpenStats {
    pub total_ns: u128,
    pub collections_loaded: u32,
}

/// Construction time excludes inventory collection. All durations are in nanoseconds.
/// `total_ns` measures wall time. Field, FTS and finalization times sum work across
/// workers and may overlap in wall time.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize)]
pub struct BuildDiagnostics {
    pub records: u64,
    pub segments: u32,
    /// Build workers, including the calling thread. Zero for a build with no index work.
    pub workers: usize,
    pub total_ns: u128,
    pub field_ns: u128,
    pub fts_ns: u128,
    pub finalization_ns: u128,
    pub indexes: Vec<IndexInventory>,
}

/// Distinct keys count unique field keys, folded bigrams, or exact Unicode scalars across the entire index.
///
/// Adjacent and skip-1 occurrences of the same pair are distinct keys.
/// Memberships and payload bytes are summed across segment dictionaries. Each
/// stored entry contributes its logical key bytes and stored posting bytes.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct IndexInventory {
    pub info: IndexInfo,
    pub distinct_keys: u64,
    pub posting_memberships: u64,
    pub payload_bytes: u64,
}

/// The access method for a term. Index identifiers are positions in the collection inventory.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub enum AccessRoute {
    Metadata,
    Exact { index: usize },
    Candidates { index: usize },
    RelationExact { index: usize },
    RelationCandidates { index: usize },
    RelationScan,
    Scan(ScanReason),
}

impl AccessRoute {
    pub(crate) fn index(self) -> Option<usize> {
        match self {
            Self::Exact { index }
            | Self::Candidates { index }
            | Self::RelationExact { index }
            | Self::RelationCandidates { index } => Some(index),
            Self::Metadata | Self::RelationScan | Self::Scan(_) => None,
        }
    }
}

/// The reason a segment needs resident predicate evaluation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub enum ScanReason {
    UnindexedPath,
    UnsupportedComparison,
    UncoveredSegment,
    TextIndexDisabled,
    ShortNeedle,
}

/// How exact matches will be ordered before paging.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub enum SortRoute {
    Metadata,
    MetadataPrefix,
    InputOrder,
    Indexed {
        index: usize,
    },
    /// Primary keys come from the index. Page-overlapping ties use the remaining keys.
    IndexedPrefix {
        index: usize,
    },
    Computed,
}

/// Access choice for a term in caller order. Coverage starts at segment zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub struct ExplainedTerm {
    pub term_index: usize,
    pub route: AccessRoute,
    pub covered_segments: u32,
}

/// The planned access for covered segments and the result order.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct Explanation {
    pub terms: Vec<ExplainedTerm>,
    pub sort: SortRoute,
}

/// Work observed for a term before and after filtering the incoming slots.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize)]
pub struct TermWork {
    pub input_slots: u64,
    pub index_hits: u64,
    pub candidates_checked: u64,
    pub candidates_rejected: u64,
    pub records_scanned: u64,
    pub output_slots: u64,
}

impl TermWork {
    fn add(&mut self, other: Self) {
        self.input_slots += other.input_slots;
        self.index_hits += other.index_hits;
        self.candidates_checked += other.candidates_checked;
        self.candidates_rejected += other.candidates_rejected;
        self.records_scanned += other.records_scanned;
        self.output_slots += other.output_slots;
    }
}

/// One term's work in a segment. A skipped term charges zero work.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub struct SegmentObservation {
    pub term_index: usize,
    pub segment_index: u32,
    pub route: AccessRoute,
    pub skipped: bool,
    pub work: TermWork,
}

/// Actual work and delivery times from a successful diagnostic execution.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct QueryDiagnostics {
    pub explanation: Explanation,
    pub observations: Vec<SegmentObservation>,
    pub work_by_term: Vec<TermWork>,
    pub summary: QuerySummary,
    pub first_hit_ns: Option<u128>,
    pub total_ns: u128,
}

/// Optional observations retained during one execution.
pub(crate) struct Trace {
    observations: Vec<SegmentObservation>,
    work_by_term: Vec<TermWork>,
}

impl Trace {
    pub(crate) fn new(terms: usize) -> Self {
        Self {
            observations: Vec::new(),
            work_by_term: vec![TermWork::default(); terms],
        }
    }

    pub(crate) fn observe(&mut self, observation: SegmentObservation) {
        self.work_by_term[observation.term_index].add(observation.work);
        self.observations.push(observation);
    }

    pub(crate) fn finish(
        self,
        explanation: Explanation,
        summary: QuerySummary,
        first_hit_ns: Option<u128>,
        total_ns: u128,
    ) -> QueryDiagnostics {
        QueryDiagnostics {
            explanation,
            summary,
            first_hit_ns,
            total_ns,
            observations: self.observations,
            work_by_term: self.work_by_term,
        }
    }
}
