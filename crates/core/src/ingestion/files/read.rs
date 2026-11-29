//! Coalesce nearby records into bounded reads, borrowing subranges through the callback.
use super::catalog::{FileVersion, Location, Source, Sources, stale};
use crate::Error;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
    sync::Arc,
};

pub(super) const WINDOW: u64 = 256 * 1024;
const GAP: u64 = 256;
pub(super) const BATCH: usize = 64;

/// One handle and range buffer per worker. A mapping is shared while any worker uses it.
#[derive(Default)]
pub(super) struct Reader {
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

impl Reader {
    fn open(&mut self, index: usize, source: &Source, mapped: bool) -> Result<(), Error> {
        let file = File::open(&source.path)?;
        let len = verify_version(&file, &source.path, source.version.get())?;
        let map = if mapped && len > 0 {
            let mut cache = source.mapping.lock().unwrap();
            if let Some(map) = cache.upgrade() {
                Some(map)
            } else {
                // build_mapped requires immutable file identity and contents for the collection lifetime.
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

    pub(super) async fn window<'reader, 'job>(
        &'reader mut self,
        sources: &Arc<Sources>,
        ordinals: &[usize],
        jobs: &'job super::workers::Jobs,
    ) -> Result<Window<'reader, 'job>, Error> {
        self.jobs.clear();
        self.maps.clear();
        self.buffer.clear();
        let mut budget = 0u64;
        for (slot, &i) in ordinals.iter().take(BATCH).enumerate() {
            let row = sources.row(i).loc;
            let len = row.end - row.start;
            let next = budget
                .saturating_add(len)
                .saturating_add(if slot == 0 { 0 } else { GAP });
            if slot > 0 && next > WINDOW {
                break;
            }
            self.jobs.push((slot, row));
            budget = next;
        }
        let count = self.jobs.len();
        let large = budget > WINDOW;
        // Reserve once before reading any payload, so growing the batch never moves file bytes.
        if !large && !sources.mapped {
            self.buffer.reserve(budget as usize);
        }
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
        let mut reader = std::mem::take(self);
        let sources = sources.clone();
        *self = tokio::task::spawn_blocking(move || {
            reader.fill_batch(&sources)?;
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

    fn fill_batch(&mut self, sources: &Sources) -> Result<(), Error> {
        let order = |&(_, r): &(usize, Location)| (r.file, r.start);
        if !self.jobs.is_sorted_by_key(order) {
            self.jobs.sort_unstable_by_key(order);
        }
        self.spans.resize(self.jobs.len(), Span::default());
        let mut begin = 0;
        while begin < self.jobs.len() {
            let row = self.jobs[begin].1;
            let source = sources.source(row.file);
            let mut end = row.end;
            let mut next = begin + 1;
            while let Some((_, r)) = self.jobs.get(next) {
                if r.file != row.file || r.start > end.saturating_add(GAP) {
                    break;
                }
                end = end.max(r.end);
                next += 1;
            }
            self.fill(row, end, source, sources.mapped)
                .map_err(|error| match error {
                    Error::Storage(s) => Error::Storage(format!(
                        "{} [{}..{end}]: {s}",
                        source.path.display(),
                        row.start
                    )),
                    e => e,
                })?;
            let mapped = self.current.as_ref().unwrap().2.is_some();
            let base = if mapped {
                row.start as usize
            } else {
                self.buffer.len() - (end - row.start) as usize
            };
            for &(slot, r) in &self.jobs[begin..next] {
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

    pub(super) fn bytes(&self, slot: usize) -> &[u8] {
        let span = self.spans[slot];
        let buffer = match span.map {
            Some(i) => &self.maps[i][..],
            None => &self.buffer,
        };
        &buffer[span.start..span.end]
    }

    fn fill(
        &mut self,
        row: Location,
        end: u64,
        source: &Source,
        mapped: bool,
    ) -> Result<(), Error> {
        let fresh = self.current.as_ref().is_none_or(|(i, _, _)| *i != row.file);
        if fresh {
            self.open(row.file, source, mapped)?;
        }
        let (_, file, map) = self.current.as_mut().unwrap();
        let known = source.version.get().unwrap();
        if end > known.len {
            return Err(Error::Reader(format!(
                "{}: range ends at {end}, length {}",
                source.path.display(),
                known.len
            )));
        }
        if let Some(map) = map {
            self.maps.push(map.clone());
        } else {
            let length = usize::try_from(end - row.start)
                .map_err(|_| Error::Reader("range exceeds address space".into()))?;
            let start = self.buffer.len();
            self.buffer
                .try_reserve(length)
                .map_err(|e| Error::Reader(e.to_string()))?;
            self.buffer.resize(start + length, 0);
            if !fresh || row.start != 0 {
                file.seek(SeekFrom::Start(row.start))?;
            }
            file.read_exact(&mut self.buffer[start..])?;
        }
        Ok(())
    }
}

/// The memory budget is held until all callbacks borrowing this window have completed.
pub(super) struct Window<'a, 'job> {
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
