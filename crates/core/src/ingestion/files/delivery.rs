//! Exact-range payloads borrowed for the duration of one page callback.
use super::{FileCatalog, FileHit, read, workers};
use crate::ExecuteError;
use read::{RetainedEntry, WorkerRetained};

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
                let loc = self.sources.row(ordinal).loc;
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
        page: &[usize],
        mut workers: Vec<WorkerRetained>,
        summary: &mut FileQuerySummary,
        mut emit: impl FnMut(usize, &[u8]) -> Result<(), ExecuteError<E>>,
    ) -> Result<(), ExecuteError<E>> {
        assert!(!page.is_empty());
        assert_eq!(summary.emitted, page.len() as u64);
        let retained = extract_page_retained(page, &mut workers);
        let mut expected_bytes = 0;
        let mut emit = |pos: usize, bytes: &[u8]| {
            let ordinal = page[pos];
            assert!(!self.tombstones.is_deleted(self.sources.handle(ordinal)));
            let loc = self.sources.row(ordinal).loc;
            assert_eq!(bytes.len() as u64, loc.end - loc.start);
            expected_bytes += loc.end - loc.start;
            emit(ordinal, bytes)
        };

        let mut reader = read::Reader::default();
        let jobs = workers::Jobs::single();
        let mut plan = Vec::new();
        let mut missing = Vec::new();
        let mut pos = 0;
        while pos < page.len() {
            if let Some(hit) = retained.get(pos).and_then(Option::as_ref) {
                let bytes = hit.slice(&workers);
                emit(pos, bytes)?;
                summary.payload_bytes_reused += bytes.len() as u64;
                pos += 1;
                continue;
            }
            self.plan_delivery_window(page, pos, &retained, &mut plan, &mut missing);
            assert!(!missing.is_empty());
            let window = reader.window(self, &missing, &jobs).await?;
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
        summary.delivery_files_opened = reader.take_files_opened();
        assert_eq!(
            summary.payload_bytes_reused + summary.payload_bytes_read,
            expected_bytes
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "page_retained.test.rs"]
mod tests;
