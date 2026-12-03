//! Coalesce nearby records into bounded reads, borrowing subranges through the callback.
use super::catalog::{FileVersion, Location, Sources, stale};
use crate::Error;
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    ops::Range,
    path::Path,
    sync::Arc,
};

pub(crate) const WINDOW: u64 = 256 * 1024;
pub(crate) const GAP: u64 = 256;
pub(crate) const BATCH: usize = 64;

/// Allow one oversized record on its own. Each additional read reserves room for coalescing.
pub(crate) fn window_budget(budget: u64, len: u64, first: bool) -> Option<u64> {
    assert!(first || budget <= WINDOW);
    assert!(!first || budget == 0);
    let next = budget
        .saturating_add(len)
        .saturating_add(if first { 0 } else { GAP });
    (first || next <= WINDOW).then_some(next)
}

/// Backing storage for one retained record.
pub(crate) enum RetainedEntry {
    /// Append-only buffered scans pack records into the worker's arena.
    Arena(Range<usize>),
    /// Ranked retention can evict this record and reclaim its storage independently.
    Owned(Box<[u8]>),
    /// Immutable mapped sources share their original file bytes.
    Mapped {
        map: Arc<memmap2::Mmap>,
        range: Range<usize>,
    },
}

impl RetainedEntry {
    /// Only standalone entries own heap bytes independently of the worker's arena.
    pub(super) fn heap_bytes(&self) -> usize {
        match self {
            Self::Owned(bytes) => bytes.len(),
            Self::Arena(_) | Self::Mapped { .. } => 0,
        }
    }

    pub(super) fn is_mapped(&self) -> bool {
        matches!(self, Self::Mapped { .. })
    }
}

/// Retained payloads of one scan worker, keyed by physical record ordinal.
#[derive(Default)]
pub(crate) struct WorkerRetained {
    pub(super) arena: Vec<u8>,
    entries: HashMap<usize, RetainedEntry>,
}

impl WorkerRetained {
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn get(&self, ordinal: usize) -> Option<&RetainedEntry> {
        self.entries.get(&ordinal)
    }

    pub(super) fn insert(&mut self, ordinal: usize, entry: RetainedEntry) -> Option<RetainedEntry> {
        self.entries.insert(ordinal, entry)
    }

    pub(super) fn remove(&mut self, ordinal: usize) -> Option<RetainedEntry> {
        self.entries.remove(&ordinal)
    }

    pub(super) fn slice<'a>(&'a self, entry: &'a RetainedEntry) -> &'a [u8] {
        match entry {
            RetainedEntry::Arena(range) => &self.arena[range.clone()],
            RetainedEntry::Owned(bytes) => bytes,
            RetainedEntry::Mapped { map, range } => &map[range.clone()],
        }
    }

    pub(super) fn clear_entries(&mut self) {
        self.entries = HashMap::new();
    }

    pub(super) fn drop_arena(&mut self) {
        self.arena = Vec::new();
    }

    pub(super) fn heap_bytes(&self) -> usize {
        self.arena.len()
            + self
                .entries
                .values()
                .map(RetainedEntry::heap_bytes)
                .sum::<usize>()
    }

    pub(super) fn mapped_count(&self) -> usize {
        self.entries
            .values()
            .filter(|entry| entry.is_mapped())
            .count()
    }
}

/// One handle and range buffer per worker. A mapping is shared while any worker uses it.
#[derive(Default)]
pub(crate) struct Reader {
    files_opened: u64,
    current: Option<(usize, File, Option<Arc<memmap2::Mmap>>)>,
    buffer: Vec<u8>,
    jobs: Vec<(usize, Location)>,
    spans: Vec<Span>,
    maps: Vec<Arc<memmap2::Mmap>>,
}

pub(super) fn version(file: &File) -> Result<FileVersion, Error> {
    let meta = file.metadata()?;
    Ok(FileVersion {
        len: meta.len(),
        modified: meta.modified()?,
        created: meta.created().ok(),
    })
}

/// Source verification uses length and modification time. Creation time is display metadata.
pub(super) fn verify_version(
    file: &File,
    path: &Path,
    expected: Option<&FileVersion>,
) -> Result<u64, Error> {
    let meta = file.metadata()?;
    let modified = meta.modified()?;
    if expected.is_some_and(|v| v.len == meta.len() && v.modified == modified) {
        Ok(meta.len())
    } else {
        Err(stale(path))
    }
}

/// Recheck the open descriptor on a short read, which can indicate concurrent truncation.
pub(super) fn read_exact(
    file: &mut File,
    buffer: &mut [u8],
    path: &Path,
    expected: Option<&FileVersion>,
) -> Result<(), Error> {
    if let Err(error) = file.read_exact(buffer) {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            verify_version(file, path, expected)?;
        }
        return Err(error.into());
    }
    Ok(())
}

impl Reader {
    pub(crate) fn take_files_opened(&mut self) -> u64 {
        std::mem::take(&mut self.files_opened)
    }

    /// Empty slices need no backing mapping, including empty records in nonempty mapped files.
    fn retained_mapping(&self, span: Span) -> Option<RetainedEntry> {
        let index = span.map?;
        (span.start != span.end).then(|| RetainedEntry::Mapped {
            map: self.maps[index].clone(),
            range: span.start..span.end,
        })
    }

    pub(super) fn retain_owned(&self, slot: usize) -> RetainedEntry {
        assert!(slot < self.spans.len());
        self.retained_mapping(self.spans[slot])
            .unwrap_or_else(|| RetainedEntry::Owned(self.bytes(slot).into()))
    }

    pub(super) fn retain_into_arena(&self, slot: usize, arena: &mut Vec<u8>) -> RetainedEntry {
        assert!(slot < self.spans.len());
        self.retained_mapping(self.spans[slot]).unwrap_or_else(|| {
            let start = arena.len();
            arena.extend_from_slice(self.bytes(slot));
            RetainedEntry::Arena(start..arena.len())
        })
    }

    fn open(
        &mut self,
        index: usize,
        sources: &Sources,
        path: &Path,
        version: &FileVersion,
    ) -> Result<(), Error> {
        let file = File::open(path)?;
        self.files_opened += 1;
        let len = verify_version(&file, path, Some(version))?;
        let map = if sources.mapped && len > 0 {
            let mut cache = sources.files.delta_source(index).mapping.lock().unwrap();
            if let Some(map) = cache.upgrade() {
                Some(map)
            } else {
                // SAFETY: build_mapped requires immutable file contents and identity.
                let map = Arc::new(unsafe {
                    memmap2::MmapOptions::new()
                        .len(
                            usize::try_from(len)
                                .map_err(|_| Error::Reader("file exceeds address space".into()))?,
                        )
                        .map(&file)?
                });
                *cache = Arc::downgrade(&map);
                Some(map)
            }
        } else {
            None
        };
        self.current = Some((index, file, map));
        Ok(())
    }

    pub(crate) async fn window<'reader, 'job>(
        &'reader mut self,
        cancel: &crate::CancelToken,
        catalog: &Arc<super::FileCatalog>,
        ordinals: &[usize],
        jobs: &'job super::workers::Jobs,
    ) -> Result<Window<'reader, 'job>, Error> {
        cancel.check()?;
        let sources = &catalog.sources;
        self.jobs.clear();
        self.maps.clear();
        self.buffer.clear();
        let mut budget = 0u64;
        for (slot, &i) in ordinals.iter().take(BATCH).enumerate() {
            let row = sources.row_loc(i);
            let len = row.end - row.start;
            let Some(next) = window_budget(budget, len, slot == 0) else {
                break;
            };
            self.jobs.push((slot, row));
            budget = next;
            if budget > WINDOW {
                break; // The first, oversized record has an exclusive window.
            }
        }
        let count = self.jobs.len();
        let large = !sources.mapped && budget > WINDOW;
        // Reserve once before reading any payload, so growing the batch never moves file bytes.
        if !large && !sources.mapped {
            self.buffer.reserve(budget as usize);
        }
        cancel.check()?;
        let exclusive = if large {
            Some(jobs.budget.write().await)
        } else {
            None
        };
        let shared = if large {
            None
        } else {
            Some(jobs.budget.read().await)
        };
        cancel.check()?;
        let blocking_cancel = cancel.clone();
        let mut reader = std::mem::take(self);
        let catalog = catalog.clone();
        *self = tokio::task::spawn_blocking(move || {
            reader.fill_batch(&catalog.sources, &blocking_cancel)?;
            Ok::<_, Error>(reader)
        })
        .await
        .map_err(|e| Error::Reader(e.to_string()))??;
        Ok(Window {
            reader: self,
            count,
            _exclusive: exclusive,
            _shared: shared,
        })
    }

    fn fill_batch(&mut self, sources: &Sources, cancel: &crate::CancelToken) -> Result<(), Error> {
        let order = |&(_, r): &(usize, Location)| (r.file, r.start);
        if !self.jobs.is_sorted_by_key(order) {
            self.jobs.sort_unstable_by_key(order);
        }
        self.spans.resize(self.jobs.len(), Span::default());
        let mut begin = 0;
        while begin < self.jobs.len() {
            cancel.check()?;
            let row = self.jobs[begin].1;

            let mut end = row.end;
            let mut next = begin + 1;
            while let Some((_, r)) = self.jobs.get(next) {
                if r.file != row.file || r.start > end.saturating_add(GAP) {
                    break;
                }
                end = end.max(r.end);
                next += 1;
            }
            let mapped = self
                .fill(cancel, row, end, sources)
                .map_err(|error| match error {
                    Error::Storage(s) => Error::Storage(format!(
                        "{} [{}..{end}]: {s}",
                        sources.files.file_path(row.file).display(),
                        row.start
                    )),
                    e => e,
                })?;
            let base = if mapped {
                row.start as usize
            } else {
                self.buffer.len() - (end - row.start) as usize
            };
            for (i, &(slot, r)) in self.jobs[begin..next].iter().enumerate() {
                cancel.check_stride(i)?;
                let start = base + (r.start - row.start) as usize;
                self.spans[slot] = Span {
                    start,
                    end: start + (r.end - r.start) as usize,
                    map: mapped.then(|| self.maps.len() - 1),
                };
            }
            begin = next;
        }
        Ok(())
    }

    pub(crate) fn bytes(&self, slot: usize) -> &[u8] {
        let span = self.spans[slot];
        let buffer = match span.map {
            Some(i) => &self.maps[i][..],
            None => &self.buffer,
        };
        &buffer[span.start..span.end]
    }

    fn fill(
        &mut self,
        cancel: &crate::CancelToken,
        row: Location,
        end: u64,
        sources: &Sources,
    ) -> Result<bool, Error> {
        if let Some(inline) = sources.files.inline_bytes(row.file) {
            let start_off = usize::try_from(row.start)
                .map_err(|_| Error::Reader("range exceeds address space".into()))?;
            let end_off = usize::try_from(end)
                .map_err(|_| Error::Reader("range exceeds address space".into()))?;
            if end_off > inline.len() {
                return Err(Error::Reader(format!(
                    "{}: range ends at {end_off}, length {}",
                    sources.files.file_path(row.file).display(),
                    inline.len()
                )));
            }
            assert!(start_off <= end_off);
            self.buffer.extend_from_slice(&inline[start_off..end_off]);
            return Ok(false);
        }
        let path = sources.files.file_path(row.file);
        let known = sources.files.version(row.file).unwrap();
        let fresh = self.current.as_ref().is_none_or(|(i, _, _)| *i != row.file);
        if fresh {
            cancel.check()?;
            self.open(row.file, sources, &path, &known)?;
        }
        let (_, file, map) = self.current.as_mut().unwrap();
        if end > known.len {
            return Err(Error::Reader(format!(
                "{}: range ends at {end}, length {}",
                sources.files.file_path(row.file).display(),
                known.len
            )));
        }
        if let Some(map) = map {
            if self.maps.last().is_none_or(|last| !Arc::ptr_eq(last, map)) {
                self.maps.push(map.clone());
            }
            Ok(true)
        } else {
            let length = usize::try_from(end - row.start)
                .map_err(|_| Error::Reader("range exceeds address space".into()))?;
            let start = self.buffer.len();
            self.buffer
                .try_reserve(length)
                .map_err(|e| Error::Reader(e.to_string()))?;
            if !fresh || row.start != 0 {
                cancel.check()?;
                file.seek(SeekFrom::Start(row.start))?;
            }
            self.buffer.resize(start + length, 0);
            cancel.check()?;
            if let Err(error) = read_exact(file, &mut self.buffer[start..], &path, Some(&known)) {
                self.buffer.truncate(start);
                return Err(error);
            }
            Ok(false)
        }
    }
}

/// The memory budget is held until all callbacks borrowing this window have completed.
pub(crate) struct Window<'a, 'job> {
    pub reader: &'a mut Reader,
    pub count: usize,
    _exclusive: Option<tokio::sync::RwLockWriteGuard<'job, ()>>,
    _shared: Option<tokio::sync::RwLockReadGuard<'job, ()>>,
}

/// Byte offsets into one reusable read buffer or a shared mapping.
#[derive(Clone, Copy, Default)]
struct Span {
    start: usize,
    end: usize,
    map: Option<usize>,
}

// Release exceptionally large allocations before another worker acquires the exclusive budget.
impl Drop for Window<'_, '_> {
    fn drop(&mut self) {
        if self._exclusive.is_some() {
            self.reader.buffer = Vec::new();
        }
    }
}
