//! Exact-range payloads and decoded records borrowed for the duration of one page callback.
use std::fmt;

use super::{FileCatalog, FileHit, read, workers};
use crate::{Error, ExecuteError, Record};
use read::{RetainedEntry, WorkerRetained};

/// Payload delivery mode for [`FileQuery`](crate::FileQuery).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FileDelivery {
    /// Emit only record locators and file metadata (`FileHit`), performing zero delivery I/O.
    #[default]
    Locator,
    /// Emit record locators plus the exact `hit.range` raw bytes (`&[u8]`) for each page hit.
    Bytes,
    /// Emit record locators plus a format-independent decoded [`Record`] for each page hit.
    Record,
    /// Emit record locators plus both raw `hit.range` bytes (`&[u8]`) and decoded [`Record`].
    BytesAndRecord,
}

impl FileDelivery {
    /// True when delivery requires reading or reusing record bytes.
    pub(crate) const fn needs_bytes(self) -> bool {
        !matches!(self, Self::Locator)
    }

    /// True when delivery requires calling `FileLoader::decode` on each delivered hit.
    pub(crate) const fn needs_record(self) -> bool {
        matches!(self, Self::Record | Self::BytesAndRecord)
    }

    /// True when `FileResult.payload` should expose the raw byte slice.
    pub(crate) const fn exposes_bytes(self) -> bool {
        matches!(self, Self::Bytes | Self::BytesAndRecord)
    }
}

/// One page hit yielded by [`FileQuery`](crate::FileQuery).
///
/// `hit` borrows immutable catalog metadata for the collection lifetime `'a` so callers may
/// collect `FileHit<'a>` values across the callback. `payload` borrows the exact `hit.range`
/// bytes when [`FileDelivery::Bytes`] or [`FileDelivery::BytesAndRecord`] is requested, and
/// `record` borrows the decoded structured [`Record`] when [`FileDelivery::Record`] or
/// [`FileDelivery::BytesAndRecord`] is requested.
#[derive(Clone)]
pub struct FileResult<'a, 'b> {
    pub validation: Option<crate::ValidationResult>,
    pub evidence: Option<crate::MatchEvidence>,
    pub hit: FileHit<'a>,
    pub payload: Option<&'b [u8]>,
    pub record: Option<&'b dyn Record>,
}

impl fmt::Debug for FileResult<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileResult")
            .field("hit", &self.hit)
            .field("payload_len", &self.payload.map(<[u8]>::len))
            .field("has_record", &self.record.is_some())
            .finish()
    }
}

/// One raw fallback match, with a diagnostic for whole-file failures.
#[derive(Debug)]
pub struct RawFallbackResult<'a, 'b> {
    pub hit: FileHit<'a>,
    pub payload: Option<&'b [u8]>,
    pub error: Option<&'a str>,
    pub failure_kind: Option<super::FailureKind>,
    pub evidence: Option<crate::MatchEvidence>,
}

/// Owned record metadata independent of snapshot borrows.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OwnedFileHit {
    pub tags: Vec<String>,
    pub is_raw_fallback: bool,
    pub ordinal: u64,
    pub handle: super::RecordHandle,
    pub id: String,
    pub path: std::path::PathBuf,
    pub range: std::ops::Range<u64>,
    pub version: super::FileVersion,
}

impl From<&FileHit<'_>> for OwnedFileHit {
    fn from(hit: &FileHit<'_>) -> Self {
        Self {
            is_raw_fallback: hit.is_raw_fallback,
            ordinal: hit.ordinal,
            handle: hit.handle,
            tags: hit.tags.to_vec(),
            id: hit.id.to_owned(),
            path: hit.path.to_path_buf(),
            range: hit.range.clone(),
            version: hit.version,
        }
    }
}

/// Owned structured hit returned by [`crate::FileQuery::collect`]
/// and [`crate::IndexQuery::collect`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OwnedFileResult {
    pub validation: Option<crate::ValidationResult>,
    pub hit: OwnedFileHit,
    pub payload: Option<Vec<u8>>,
    pub record: Option<crate::Value>,
    pub evidence: Option<crate::MatchEvidence>,
}

impl OwnedFileResult {
    /// Clone borrowed hit metadata, bytes, and decoded record into an owned result.
    pub fn from_borrowed(result: FileResult<'_, '_>) -> Result<Self, Error> {
        Ok(Self {
            hit: OwnedFileHit::from(&result.hit),
            payload: result.payload.map(<[u8]>::to_vec),
            validation: result.validation,
            record: result.record.map(crate::Value::from_record).transpose()?,
            evidence: result.evidence,
        })
    }
}

/// Owned raw fallback hit returned by [`crate::FileQuery::collect`]
/// and [`crate::IndexQuery::collect`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OwnedRawFallbackResult {
    pub hit: OwnedFileHit,
    pub payload: Option<Vec<u8>>,
    pub error: Option<String>,
    pub failure_kind: Option<super::FailureKind>,
    pub evidence: Option<crate::MatchEvidence>,
}

impl OwnedRawFallbackResult {
    /// Clone borrowed raw fallback metadata and bytes into an owned result.
    pub fn from_borrowed(result: RawFallbackResult<'_, '_>) -> Self {
        Self {
            hit: OwnedFileHit::from(&result.hit),
            payload: result.payload.map(<[u8]>::to_vec),
            error: result.error.map(str::to_owned),
            failure_kind: result.failure_kind,
            evidence: result.evidence,
        }
    }
}

/// Owned structured and raw result pages paired with the execution summary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FilePage {
    pub summary: FileQuerySummary,
    pub hits: Vec<OwnedFileResult>,
    pub raw: Vec<OwnedRawFallbackResult>,
}

/// Independent pagination and evidence settings for raw fallback records.
#[derive(Clone, Debug, Default)]
pub struct RawQueryOptions {
    pub offset: u64,
    pub limit: Option<u64>,
    pub evidence: Option<crate::EvidenceOptions>,
}

/// Counts, timings, and file I/O for one completed [query](crate::FileQuery).
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub struct FileQuerySummary {
    /// Exact number of matching fallback records before raw pagination.
    pub raw_total: u64,
    /// Fallback records delivered to the raw callback.
    pub raw_emitted: u64,
    /// Exact number of matching structured records before structured pagination.
    pub total: u64,
    /// Number of hits delivered to the callback (bounded by `offset` and `limit`).
    pub emitted: u64,
    /// Snapshot revision queried (`FileCollection::revision()`).
    pub revision: u64,
    /// Whether this snapshot comes from a completed build (`BuildState::Complete`).
    pub complete: bool,
    /// Total wall-clock duration of `execute` in nanoseconds.
    pub elapsed_ns: u128,
    /// Wall-clock duration in nanoseconds from start of `execute` until the first hit is emitted.
    /// Set when either section emits its first result.
    pub first_hit_ns: Option<u128>,
    /// Number of candidate records verified by `FileLoader::scan` during Phase 1.
    pub candidates_scanned: u64,
    /// Number of `File::open` calls performed during Phase 1 candidate scanning.
    pub scan_files_opened: u64,
    /// Number of `File::open` calls performed during Phase 2 payload delivery.
    pub delivery_files_opened: u64,
    /// Total payload bytes delivered from Phase 1 retained bytes/mappings without a Phase 2 read.
    pub payload_bytes_reused: u64,
    /// Total payload bytes read from disk during Phase 2 delivery.
    pub payload_bytes_read: u64,
}

/// Payload resolved for one position on the output page.
struct PageRetained {
    worker: usize,
    entry: RetainedEntry,
}

impl PageRetained {
    fn slice<'a>(&'a self, workers: &'a [WorkerRetained]) -> &'a [u8] {
        workers[self.worker].slice(&self.entry)
    }
}

fn extract_page_retained(
    page: &[usize],
    workers: &mut [WorkerRetained],
) -> Vec<Option<PageRetained>> {
    if workers.is_empty() {
        return Vec::new();
    }
    let mut arena_used = vec![false; workers.len()];
    let mut retained = Vec::with_capacity(page.len());
    for &ordinal in page {
        retained.push(workers.iter_mut().enumerate().find_map(|(worker, store)| {
            let entry = store.remove(ordinal)?;
            arena_used[worker] |= matches!(entry, RetainedEntry::Arena(_));
            Some(PageRetained { worker, entry })
        }));
    }
    // Drop off-page mappings, owned bytes and unused arenas before any delivery I/O.
    for (store, used) in workers.iter_mut().zip(arena_used) {
        store.clear_entries();
        if !used {
            store.drop_arena();
        }
    }
    retained
}

/// Source of bytes for one page position inside a bounded delivery window.
enum PageSlot {
    Retained(usize),
    Missing { page_pos: usize, slot: usize },
}

impl FileCatalog {
    fn plan_delivery_window(
        &self,
        page: &[usize],
        start: usize,
        retained: &[Option<PageRetained>],
        plan: &mut Vec<PageSlot>,
        missing: &mut Vec<usize>,
    ) {
        plan.clear();
        missing.clear();
        let mut budget = 0;
        for (offset, &ordinal) in page[start..].iter().take(read::BATCH).enumerate() {
            let page_pos = start + offset;
            if retained.get(page_pos).and_then(Option::as_ref).is_some() {
                plan.push(PageSlot::Retained(page_pos));
            } else {
                let loc = self.sources.row_loc(ordinal);
                let Some(next) =
                    read::window_budget(budget, loc.end - loc.start, missing.is_empty())
                else {
                    break;
                };
                plan.push(PageSlot::Missing {
                    page_pos,
                    slot: missing.len(),
                });
                missing.push(ordinal);
                budget = next;
                if budget > read::WINDOW {
                    break;
                }
            }
        }
    }

    pub(crate) async fn deliver_bytes<E>(
        self: &std::sync::Arc<Self>,
        cancel: &crate::CancelToken,
        page: &[usize],
        mut workers: Vec<WorkerRetained>,
        summary: &mut FileQuerySummary,
        mut emit: impl FnMut(usize, &[u8]) -> Result<(), ExecuteError<E>>,
    ) -> Result<(), ExecuteError<E>> {
        assert!(!page.is_empty());
        let prior_bytes = summary.payload_bytes_reused + summary.payload_bytes_read;
        let retained = extract_page_retained(page, &mut workers);
        let mut expected_bytes = 0;
        let mut emit = |pos: usize, bytes: &[u8]| {
            let ordinal = page[pos];
            assert!(!self.tombstones.is_deleted(self.sources.handle(ordinal)));
            let loc = self.sources.row_loc(ordinal);
            assert_eq!(bytes.len() as u64, loc.end - loc.start);
            expected_bytes += loc.end - loc.start;
            cancel.check()?;
            emit(ordinal, bytes)
        };

        let mut reader = read::Reader::default();
        let jobs = workers::Jobs::single();
        let mut plan = Vec::new();
        let mut missing = Vec::new();
        let mut pos = 0;
        while pos < page.len() {
            cancel.check()?;
            if let Some(hit) = retained.get(pos).and_then(Option::as_ref) {
                let bytes = hit.slice(&workers);
                emit(pos, bytes)?;
                summary.payload_bytes_reused += bytes.len() as u64;
                pos += 1;
                continue;
            }
            self.plan_delivery_window(page, pos, &retained, &mut plan, &mut missing);
            assert!(!missing.is_empty());
            let window = reader.window(cancel, self, &missing, &jobs).await?;
            assert_eq!(window.count, missing.len());
            for slot in &plan {
                match *slot {
                    PageSlot::Retained(pos) => {
                        let bytes = retained[pos].as_ref().unwrap().slice(&workers);
                        emit(pos, bytes)?;
                        summary.payload_bytes_reused += bytes.len() as u64;
                    }
                    PageSlot::Missing { page_pos, slot } => {
                        let bytes = window.reader.bytes(slot);
                        emit(page_pos, bytes)?;
                        summary.payload_bytes_read += bytes.len() as u64;
                    }
                }
            }
            pos += plan.len();
        }
        summary.delivery_files_opened += reader.take_files_opened();
        assert_eq!(
            summary.payload_bytes_reused + summary.payload_bytes_read,
            prior_bytes + expected_bytes
        );
        Ok(())
    }

    /// Resolve a live handle to its ordinal in this snapshot.
    pub(crate) fn live_ordinal(&self, handle: super::RecordHandle) -> Result<usize, Error> {
        let range = self
            .sources
            .ranges
            .get(handle.segment)
            .ok_or_else(|| Error::Storage("record handle segment out of bounds".into()))?;
        if handle.slot >= range.count() || self.tombstones.is_deleted(handle) {
            return Err(Error::Storage("record handle is not live".into()));
        }
        Ok(range.ordinal(handle.slot))
    }

    /// Read the exact byte slice for a live handle, enforcing version stability.
    pub(crate) async fn read_handle_bytes(
        self: &std::sync::Arc<Self>,
        handle: super::RecordHandle,
    ) -> Result<(usize, Vec<u8>), Error> {
        let ordinal = self.live_ordinal(handle)?;
        let loc = self.sources.row_loc(ordinal);
        let mut reader = read::Reader::default();
        let jobs = workers::Jobs::single();
        let window = reader
            .window(&crate::CancelToken::none(), self, &[ordinal], &jobs)
            .await?;
        assert_eq!(window.count, 1);
        let bytes = window.reader.bytes(0);
        assert_eq!(bytes.len() as u64, loc.end - loc.start);
        Ok((ordinal, bytes.to_vec()))
    }
}

#[cfg(test)]
#[path = "page_retained.test.rs"]
mod tests;

impl<'a, 'b> FileResult<'a, 'b> {
    /// Stream this hit's decoded [`Record`] directly as RFC 8259 JSON without allocating a [`Value`](crate::Value).
    pub fn write_record_json<W: std::io::Write>(
        &self,
        writer: &mut W,
        options: &crate::JsonOptions,
    ) -> Result<(), crate::JsonExportError> {
        let record = self
            .record
            .ok_or_else(|| Error::Reader("file result has no decoded record".into()))?;
        crate::write_record_json_with(record, writer, options)
    }

    /// Encode this hit's decoded [`Record`] directly to a JSON `String`.
    pub fn record_to_json_string(&self, options: &crate::JsonOptions) -> Result<String, Error> {
        let record = self
            .record
            .ok_or_else(|| Error::Reader("file result has no decoded record".into()))?;
        crate::record_to_json_string_with(record, options)
    }

    /// Borrow this hit's decoded [`Record`] as a zero-DOM `serde::Serialize` adapter.
    pub fn serializable_record(&self) -> Option<crate::SerializableRecord<'b>> {
        self.record.map(crate::SerializableRecord)
    }
}
