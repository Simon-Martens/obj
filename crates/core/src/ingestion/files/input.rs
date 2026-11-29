//! Open and announce sources on the blocking pool, then borrow reusable bytes during parsing.
use super::{catalog::Source, live::Publisher, read::WINDOW, *};
use std::{collections::VecDeque, fs::File, io::Read};

pub(super) type SourcesBatch = VecDeque<(usize, Arc<Source>)>;
type Pending = (usize, Arc<Source>, File, FileVersion);
enum Span {
    Buffer(Range<usize>),
    Mapping(memmap2::Mmap),
}
/// One opened file and its payload inside the worker's current bounded window.
pub(super) struct Loaded {
    pub id: usize,
    pub source: Arc<Source>,
    span: Span,
}
/// A worker retains normal allocations and a handle that crosses a window boundary.
#[derive(Default)]
pub(super) struct Input {
    bytes: Vec<u8>,
    pub files: Vec<Loaded>,
    pending: Option<Pending>,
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
            path: &f.source.path,
            version: *f.source.version.get().unwrap(),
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
        p: &Publisher,
        large: bool,
    ) -> Result<(), Error> {
        let mut total = 0;
        loop {
            let (id, source, mut file, version) = if let Some(f) = self.pending.take() {
                f
            } else {
                let Some((id, source)) = batch.pop_front() else {
                    break;
                };
                let opened = File::open(&source.path)
                    .and_then(|f| Ok((read::version(&f).map_err(std::io::Error::other)?, f)));
                match opened {
                    Ok((v, f)) => {
                        p.opened(id, &source, v)?;
                        (id, source, f, v)
                    }
                    Err(e) => {
                        p.failed(
                            id,
                            FailedFile::new(
                                source.path.clone(),
                                None,
                                FailureKind::Open,
                                e.to_string(),
                                None,
                            ),
                        );
                        continue;
                    }
                }
            };
            if !large && version.len > WINDOW - total {
                self.pending = Some((id, source, file, version));
                break;
            }
            let len = usize::try_from(version.len)
                .map_err(|_| Error::Storage("file exceeds address space".into()))?;
            let span = if p.mapped && len > 0 {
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
                    self.files.push(Loaded { id, source, span });
                    total += version.len;
                }
                Err(e) => p.failed(
                    id,
                    FailedFile::new(
                        source.path.clone(),
                        Some(version),
                        FailureKind::Read,
                        e.to_string(),
                        None,
                    ),
                ),
            }
            if large {
                break;
            }
        }
        Ok(())
    }
}
