//! Open and announce sources on the blocking pool, then borrow reusable bytes during parsing.
use super::{live::Publisher, persist_codec::content_hash_64, read::WINDOW, *};
use std::{collections::VecDeque, fs::File, io::Read};

pub(super) type SourcesBatch = VecDeque<(usize, Arc<Path>)>;
type Pending = (usize, Arc<Path>, File, FileVersion);
enum Span {
    Buffer(Range<usize>),
    Mapping(memmap2::Mmap),
}
/// One opened file and its payload inside the worker's current bounded window.
pub(super) struct Loaded {
    pub id: usize,
    path: Arc<Path>,
    version: FileVersion,
    pub content_hash: u64,
    span: Span,
}
/// A worker retains normal allocations and a handle that crosses a window boundary.
#[derive(Default)]
pub(super) struct Input {
    bytes: Vec<u8>,
    pub files: Vec<Loaded>,
    pending: Option<Pending>,
    opened: Vec<(usize, FileVersion)>,
}
impl Input {
    pub fn oversized(&self) -> bool {
        self.pending.as_ref().is_some_and(|p| p.3.len > WINDOW)
    }
    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }
    pub fn record<'a>(&'a self, f: &'a Loaded) -> FileInput<'a> {
        let bytes = match &f.span {
            Span::Buffer(r) => &self.bytes[r.clone()],
            Span::Mapping(m) => m,
        };
        FileInput {
            path: &f.path,
            version: f.version,
            bytes,
        }
    }
    pub fn clear(&mut self, large: bool) {
        self.files.clear();
        self.bytes.clear();
        if large {
            self.bytes = Vec::new()
        }
    }

    pub fn read(
        &mut self,
        batch: &mut SourcesBatch,
        publisher: &Publisher,
        large: bool,
    ) -> Result<(), Error> {
        let batch_open_events = publisher
            .batch_open_events
            .load(std::sync::atomic::Ordering::Relaxed);
        assert!(self.opened.is_empty());
        loop {
            let (id, path, mut file, version) = if let Some(f) = self.pending.take() {
                f
            } else {
                let Some((id, path)) = batch.pop_front() else {
                    break;
                };
                let Some(opened) = open_source(id, path, publisher) else {
                    continue;
                };
                if batch_open_events {
                    self.opened.push((id, opened.3));
                } else {
                    publisher.opened(std::iter::once((id, opened.3)))?;
                }
                opened
            };
            if !publisher.mapped && !large && version.len > WINDOW - self.bytes.len() as u64 {
                self.pending = Some((id, path, file, version));
                break;
            }
            let len = usize::try_from(version.len)
                .map_err(|_| Error::Storage("file exceeds address space".into()))?;
            let span = if publisher.mapped && len > 0 {
                // The mapped entry point requires immutable inputs for the lifetime of all reads.
                unsafe { memmap2::MmapOptions::new().len(len).map(&file) }.map(Span::Mapping)
            } else {
                let start = self.bytes.len();
                self.bytes
                    .try_reserve(len)
                    .map_err(|e| Error::Storage(e.to_string()))?;
                self.bytes.resize(start + len, 0);
                file.read_exact(&mut self.bytes[start..])
                    .map(|_| Span::Buffer(start..start + len))
                    .inspect_err(|_| self.bytes.truncate(start))
            };
            match span {
                Ok(span) => {
                    let slice = match &span {
                        Span::Buffer(r) => &self.bytes[r.clone()],
                        Span::Mapping(m) => &m[..],
                    };
                    let content_hash = content_hash_64(slice);
                    self.files.push(Loaded {
                        id,
                        path,
                        version,
                        content_hash,
                        span,
                    });
                }
                Err(e) => {
                    // Record the opened version before the read failure becomes visible.
                    self.announce_opened(publisher)?;
                    publisher.failed(
                        id,
                        FailedFile::new(
                            path,
                            Some(version),
                            FailureKind::Read,
                            e.to_string(),
                            None,
                        ),
                    )
                }
            }
            if large {
                break;
            }
        }
        self.announce_opened(publisher)
    }

    fn announce_opened(&mut self, publisher: &Publisher) -> Result<(), Error> {
        if self.opened.is_empty() {
            return Ok(());
        }
        publisher.opened(self.opened.drain(..))
    }
}

/// Capture the version on the open descriptor and report open failures immediately.
fn open_source(id: usize, path: Arc<Path>, publisher: &Publisher) -> Option<Pending> {
    let opened = File::open(&path).and_then(|file| {
        let version = read::version(&file).map_err(std::io::Error::other)?;
        Ok((file, version))
    });
    match opened {
        Ok((file, version)) => Some((id, path, file, version)),
        Err(error) => {
            publisher.failed(
                id,
                FailedFile::new(path, None, FailureKind::Open, error.to_string(), None),
            );
            None
        }
    }
}
