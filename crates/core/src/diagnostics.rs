//! Optional build, index, and execution observations.

use crate::{IndexInfo, QuerySummary};

/// Timings, counts, and index inventory recorded while building an in-memory [`Collection`](crate::Collection).
///
/// Construction timings exclude inventory collection. All durations are in nanoseconds:
/// `total_ns` measures wall-clock time, whereas `field_ns`, `fts_ns`, and `finalization_ns` sum
/// worker CPU time and may overlap in wall time.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BuildDiagnostics {
    /// Total records indexed.
    pub records: u64,
    /// Number of sealed segments produced.
    pub segments: u32,
    /// Build workers, including the calling thread. Zero for a build with no index work.
    pub workers: usize,
    /// Total wall-clock build time in nanoseconds.
    pub total_ns: u128,
    /// Cumulative worker time spent indexing configured fields, in nanoseconds.
    pub field_ns: u128,
    /// Cumulative worker time spent indexing whole-record and custom FTS, in nanoseconds.
    pub fts_ns: u128,
    /// Cumulative worker time spent sealing segment stores, in nanoseconds.
    pub finalization_ns: u128,
    /// Per-index size and key/posting statistics.
    pub indexes: Vec<IndexInventory>,
}

/// Logical capabilities and storage size breakdown for one built index.
///
/// `distinct_keys` counts unique field keys, folded bigrams, or exact Unicode scalars across the
/// entire index (adjacent and skip-1 occurrences of the same pair are distinct keys).
/// `posting_memberships` and `payload_bytes` are summed across all segment dictionaries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexInventory {
    /// Logical target, supported operations, and segment coverage.
    pub info: IndexInfo,
    /// Total distinct dictionary keys across all covered segments.
    pub distinct_keys: u64,
    /// Total posting-list memberships across all covered segments.
    pub posting_memberships: u64,
    /// Approximate logical key and posting payload bytes across all covered segments.
    pub payload_bytes: u64,
}

/// Planned or observed execution route for one query term.
///
/// Index identifiers (`index`) refer to positions in the collection's index list
/// ([`Collection::indexes`](crate::Collection::indexes)).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccessRoute {
    /// Resolved directly against catalog/file metadata without touching indexes or record payloads.
    Metadata,
    /// Resolved exactly from an index without record verification.
    Exact {
        /// Zero-based position in the collection's index list.
        index: usize,
    },
    /// Narrowed to candidate slots via an index, then verified against each candidate record.
    Candidates {
        /// Zero-based position in the collection's index list.
        index: usize,
    },
    /// Cross-collection relation hop resolved exactly via indexed relation postings.
    RelationExact {
        /// Zero-based position in the collection's index list.
        index: usize,
    },
    /// Cross-collection relation hop narrowed to candidates via indexed relation postings.
    RelationCandidates {
        /// Zero-based position in the collection's index list.
        index: usize,
    },
    /// Cross-collection relation hop requiring a scan over unindexed relation fields.
    RelationScan,
    /// Full scan over remaining candidate slots for the stated [`ScanReason`].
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

/// Reason why a query term could not be satisfied from an index on a segment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScanReason {
    /// The predicate targets a field path not present in [`Settings::fields`](crate::Settings::fields).
    UnindexedPath,
    /// The predicate operator, modifier, or operand type cannot use the field's index directly.
    UnsupportedComparison,
    /// The segment is not covered by the matching index.
    UncoveredSegment,
    /// Whole-record FTS was disabled (`Settings::auto_fts == false`).
    TextIndexDisabled,
    /// The search needle or regex has no indexable bigrams/scalars to prune candidates.
    ShortNeedle,
}

/// Planned ordering strategy applied to matched records before pagination.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SortRoute {
    /// Ordered directly from catalog/file metadata without decoding records.
    Metadata,
    /// Primary sort key comes from metadata; ties intersecting the page decode records.
    MetadataPrefix,
    /// Preserves logical collection input order (no `SORT BY` clause).
    InputOrder,
    /// Streamed directly in ascending/descending order from a covering scalar field index.
    Indexed {
        /// Zero-based position in the collection's index list.
        index: usize,
    },
    /// Primary keys come from the index; page-overlapping ties evaluate remaining sort keys.
    IndexedPrefix {
        /// Zero-based position in the collection's index list.
        index: usize,
    },
    /// Sort keys are extracted and sorted across all matching records.
    Computed,
}

/// Planned access choice for one top-level query term in caller order. Coverage starts at segment 0.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExplainedTerm {
    /// Zero-based index into [`Query::terms`](crate::Query::terms).
    pub term_index: usize,
    /// Planned access method for covered segments.
    pub route: AccessRoute,
    /// Number of leading segments covered by `route`.
    pub covered_segments: u32,
}

/// Static query execution plan returned by `explain()`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Explanation {
    /// Per-term access routes in caller order.
    pub terms: Vec<ExplainedTerm>,
    /// Planned result ordering strategy.
    pub sort: SortRoute,
}

/// Per-term slot counters observed during diagnostic execution.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TermWork {
    /// Surviving slots entering this term.
    pub input_slots: u64,
    /// Posting hits read from the index for this term.
    pub index_hits: u64,
    /// Index candidates verified by reading the underlying record.
    pub candidates_checked: u64,
    /// Index candidates rejected during record verification (false positives).
    pub candidates_rejected: u64,
    /// Records scanned directly without index pruning.
    pub records_scanned: u64,
    /// Surviving slots leaving this term.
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

/// Observed work for one query term on one segment. A skipped term charges zero work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SegmentObservation {
    /// Zero-based index into [`Query::terms`](crate::Query::terms).
    pub term_index: usize,
    /// Zero-based segment index.
    pub segment_index: u32,
    /// Access route used on this segment.
    pub route: AccessRoute,
    /// `true` when zero input slots survived prior terms and this term was short-circuited.
    pub skipped: bool,
    /// Slot and scan counters for this `(term, segment)` evaluation.
    pub work: TermWork,
}

/// Full execution trace, summary, and timings returned by diagnostic query execution.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueryDiagnostics {
    /// Static execution plan selected for the query.
    pub explanation: Explanation,
    /// Fine-grained per-segment, per-term execution observations.
    pub observations: Vec<SegmentObservation>,
    /// Aggregated work counters indexed by term position.
    pub work_by_term: Vec<TermWork>,
    /// Match and emission counts for the query.
    pub summary: QuerySummary,
    /// Wall-clock nanoseconds until the first hit was emitted, if any.
    pub first_hit_ns: Option<u128>,
    /// Total wall-clock execution duration in nanoseconds.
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
