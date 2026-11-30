//! Exact-range payloads borrowed for the duration of one page callback.
use super::{FileCatalog, FileHit, read, workers};
use crate::ExecuteError;
use read::RetainedPayload;
use std::collections::HashMap;

/// Payload delivery mode for [`FileCollection::execute`](crate::FileCollection::execute).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FileDelivery {
    /// Emit only record locators and file metadata (`FileHit`), performing zero delivery I/O.
    #[default]
    Locator,
    /// Emit record locators plus the exact `hit.range` bytes (`&[u8]`) for each page hit.
    Bytes,
}

/// One page hit yielded by [`FileCollection::execute`](crate::FileCollection::execute).
///
/// `hit` borrows immutable catalog metadata for the collection lifetime `'a` so callers may
/// collect `FileHit<'a>` values across the callback. `payload` borrows the exact `hit.range`
/// bytes for the callback lifetime `'b` when [`FileDelivery::Bytes`] is requested, and is
/// `None` when [`FileDelivery::Locator`] is requested.
#[derive(Clone, Debug)]
pub struct FileResult<'a, 'b> {
    pub hit: FileHit<'a>,
    pub payload: Option<&'b [u8]>,
}

/// Counts, timings, and file I/O for one completed [query](crate::FileCollection::execute).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileQuerySummary {
    /// Exact total matches across the snapshot, including matches outside the requested page.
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
    /// `None` when `emitted == 0`.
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

/// A page slot holds retained bytes or points into the next reader window.
enum PageSlot<'a> {
    Retained(usize, &'a [u8]),
    Missing(usize, usize),
}

impl FileCatalog {
    pub(crate) async fn deliver_bytes<E>(
        &self,
        mut page: &[usize],
        mut maps: Vec<HashMap<usize, RetainedPayload>>,
        summary: &mut FileQuerySummary,
        mut emit: impl FnMut(usize, &[u8]) -> Result<(), ExecuteError<E>>,
    ) -> Result<(), ExecuteError<E>> {
        let mut retained = HashMap::new();
        for ordinal in page.iter() {
            if let Some(payload) = maps.iter_mut().find_map(|map| map.remove(ordinal)) {
                retained.insert(*ordinal, payload);
            }
        }
        // Release off-page bytes and mappings before opening another source.
        drop(maps);

        let mut reader = read::Reader::default();
        let jobs = workers::Jobs::single();
        let mut plan = Vec::new();
        let mut missing = Vec::new();
        while let Some((&ordinal, rest)) = page.split_first() {
            if let Some(payload) = retained.get(&ordinal) {
                let bytes = payload.as_slice();
                emit(ordinal, bytes)?;
                summary.payload_bytes_reused += bytes.len() as u64;
                page = rest;
                continue;
            }

            plan.clear();
            missing.clear();
            let mut budget = 0;
            for &ordinal in page.iter().take(read::BATCH) {
                if let Some(payload) = retained.get(&ordinal) {
                    plan.push(PageSlot::Retained(ordinal, payload.as_slice()));
                } else {
                    let loc = self.sources.row(ordinal).loc;
                    let Some(next) =
                        read::window_budget(budget, loc.end - loc.start, missing.is_empty())
                    else {
                        break;
                    };
                    budget = next;
                    plan.push(PageSlot::Missing(ordinal, missing.len()));
                    missing.push(ordinal);
                }
            }
            // A window begins with a missing hit. Even an oversized first record fits alone.
            let window = reader.window(&self.sources, &missing, &jobs).await?;
            assert_eq!(window.count, missing.len());
            for slot in &plan {
                match *slot {
                    PageSlot::Retained(ordinal, bytes) => {
                        emit(ordinal, bytes)?;
                        summary.payload_bytes_reused += bytes.len() as u64;
                    }
                    PageSlot::Missing(ordinal, slot) => {
                        let bytes = window.reader.bytes(slot);
                        emit(ordinal, bytes)?;
                        summary.payload_bytes_read += bytes.len() as u64;
                    }
                }
            }
            page = &page[plan.len()..];
        }
        summary.delivery_files_opened = reader.take_files_opened();
        Ok(())
    }
}
