//! Open and announce sources on the blocking pool, then borrow reusable bytes during parsing.
use super::{live::Publisher, persist_codec::content_hash_64, read::WINDOW, *};
use std::{collections::VecDeque, fs::File, io::Read};

pub(super) type SourcesBatch = VecDeque<(usize, Arc<Path>)>;

type Pending = (usize, Arc<Path>, File, FileVersion);

/// Mapped files own their bytes while buffered files share the current read window.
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
        self.pending
            .as_ref()
            .is_some_and(|source| source.3.len > WINDOW)
    }

    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn record<'a>(&'a self, file: &'a Loaded) -> FileInput<'a> {
        let bytes = match &file.span {
            Span::Buffer(range) => {
                assert!(range.start <= range.end);
                assert!(range.end <= self.bytes.len());
                &self.bytes[range.clone()]
            }
            Span::Mapping(mapping) => mapping,
        };
        assert_eq!(bytes.len() as u64, file.version.len);
        FileInput {
            path: &file.path,
            version: file.version,
            bytes,
        }
    }

    pub fn clear(&mut self, large: bool) {
        assert!(self.opened.is_empty());
        if large {
            assert!(self.files.len() <= 1);
        }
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
        assert!(self.files.is_empty());
        assert!(self.bytes.is_empty());
        if large {
            assert!(self.oversized());
            assert!(!publisher.mapped);
        }
        let unobserved = publisher
            .unobserved
            .load(std::sync::atomic::Ordering::Relaxed);
        assert!(self.opened.is_empty());
        loop {
            let Some((id, path, mut file, version)) =
                self.next_source(batch, publisher, unobserved)?
            else {
                break;
            };
            if !publisher.mapped && !large && version.len > WINDOW - self.bytes.len() as u64 {
                self.pending = Some((id, path, file, version));
                break;
            }
            let span = self.load_payload(&mut file, version.len, publisher.mapped)?;
            match span {
                Ok(span) => {
                    let slice = match &span {
                        Span::Buffer(range) => &self.bytes[range.clone()],
                        Span::Mapping(mapping) => &mapping[..],
                    };
                    assert_eq!(slice.len() as u64, version.len);
                    let content_hash = content_hash_64(slice);
                    self.files.push(Loaded {
                        id,
                        path,
                        version,
                        content_hash,
                        span,
                    });
                }
                Err(error) => {
                    // Record the opened version before the read failure becomes visible.
                    self.announce_opened(publisher)?;
                    publisher.failed(
                        id,
                        FailedFile::new(
                            path,
                            Some(version),
                            FailureKind::Read,
                            error.to_string(),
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

    fn next_source(
        &mut self,
        batch: &mut SourcesBatch,
        publisher: &Publisher,
        unobserved: bool,
    ) -> Result<Option<Pending>, Error> {
        if let Some(source) = self.pending.take() {
            assert!(self.opened.is_empty());
            return Ok(Some(source));
        }
        while let Some((id, path)) = batch.pop_front() {
            if let Some(opened) = open_source(id, path, publisher) {
                assert_eq!(opened.0, id);
                if unobserved {
                    self.opened.push((id, opened.3));
                } else {
                    publisher.opened(std::iter::once((id, opened.3)))?;
                }
                return Ok(Some(opened));
            }
        }
        assert!(batch.is_empty());
        assert!(self.pending.is_none());
        Ok(None)
    }

    fn load_payload(
        &mut self,
        file: &mut File,
        length: u64,
        mapped: bool,
    ) -> Result<std::io::Result<Span>, Error> {
        let len = usize::try_from(length)
            .map_err(|_| Error::Storage("file exceeds address space".into()))?;
        let span = if mapped && len > 0 {
            // The mapped entry point requires immutable inputs for the lifetime of all reads.
            unsafe { memmap2::MmapOptions::new().len(len).map(&*file) }.map(Span::Mapping)
        } else {
            let start = self.bytes.len();
            self.bytes
                .try_reserve(len)
                .map_err(|error| Error::Storage(error.to_string()))?;
            self.bytes.resize(start + len, 0);
            file.read_exact(&mut self.bytes[start..])
                .map(|_| Span::Buffer(start..start + len))
                .inspect_err(|_| self.bytes.truncate(start))
        };
        if let Ok(Span::Buffer(range)) = &span {
            assert_eq!(range.len(), len);
            assert_eq!(range.end, self.bytes.len());
        }
        Ok(span)
    }

    fn announce_opened(&mut self, publisher: &Publisher) -> Result<(), Error> {
        if self.opened.is_empty() {
            return Ok(());
        }
        let result = publisher.opened(self.opened.drain(..));
        assert!(self.opened.is_empty());
        result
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
