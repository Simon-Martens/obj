//! Read whole sources in bounded windows. Carry an open handle across a window
//! boundary with its observed version or, for streaming reads, its consumed prefix.
use super::{
    FileInput, FileMode,
    catalog::{FileVersion, Sources},
    read::{BATCH, WINDOW, version},
    workers::Jobs,
};
use crate::Error;
use std::{fs::File, io::Read, ops::Range, sync::Arc};

/// Bytes lent to record callbacks until all callbacks in this batch return.
enum Span {
    Buffer(Range<usize>),
    Mapping(memmap2::Mmap),
}

/// Bounded reusable input storage for one build worker.
#[derive(Default)]
pub(super) struct Input {
    bytes: Vec<u8>,
    spans: Vec<Span>,
    pending: Option<(File, FileVersion)>,
    // A filename-only read can discover a window boundary only after reading past it.
    partial: Option<(File, Vec<u8>)>,
}

impl Input {
    pub fn len(&self) -> usize {
        self.spans.len()
    }

    pub fn record<'a>(&'a self, sources: &'a Sources, file: usize, slot: usize) -> FileInput<'a> {
        let bytes = match &self.spans[slot] {
            Span::Buffer(range) => &self.bytes[range.clone()],
            Span::Mapping(map) => &map[..],
        };
        FileInput {
            path: &sources.source(file).path,
            version: sources.source(file).version.get().copied(),
            bytes,
        }
    }

    pub fn oversized(&self) -> bool {
        self.pending.as_ref().is_some_and(|(_, v)| v.len > WINDOW)
            || self
                .partial
                .as_ref()
                .is_some_and(|(_, bytes)| bytes.len() > WINDOW as usize)
    }

    pub fn clear(&mut self, oversized: bool) {
        self.spans.clear();
        self.bytes.clear();
        if oversized {
            self.bytes = Vec::new();
        }
    }

    /// Detect EOF without asking the filesystem for a length hint. If a file crosses
    /// the window, carry the handle and consumed prefix into the next budget interval.
    fn read_filenames(
        &mut self,
        sources: &Sources,
        range: Range<usize>,
        oversized: bool,
    ) -> Result<(), Error> {
        let mut block = [0u8; 8192];
        for i in range.take(BATCH) {
            let start = self.bytes.len();
            let mut file = if let Some((file, prefix)) = self.partial.take() {
                debug_assert_eq!(start, 0);
                self.bytes = prefix;
                file
            } else {
                File::open(&sources.source(i).path)?
            };
            loop {
                let limit = if oversized {
                    block.len()
                } else {
                    block.len().min(WINDOW as usize + 1 - self.bytes.len())
                };
                let n = match file.read(&mut block[..limit]) {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    result => result?,
                };
                if n == 0 {
                    break;
                }
                self.bytes
                    .try_reserve(n)
                    .map_err(|e| Error::Reader(e.to_string()))?;
                self.bytes.extend_from_slice(&block[..n]);
                if !oversized && self.bytes.len() > WINDOW as usize {
                    self.partial = Some((file, self.bytes.split_off(start)));
                    return Ok(());
                }
            }
            self.spans.push(Span::Buffer(start..self.bytes.len()));
            if oversized || self.bytes.len() == WINDOW as usize {
                break;
            }
        }
        Ok(())
    }

    pub async fn read(
        &mut self,
        sources: &Arc<Sources>,
        range: Range<usize>,
        oversized: bool,
    ) -> Result<(), Error> {
        let mut input = std::mem::take(self);
        let sources = sources.clone();
        *self = tokio::task::spawn_blocking(move || {
            // Reserve before the first payload so later files cannot move earlier bytes.
            if !oversized && sources.mode != FileMode::Mapped && range.len() > 1 {
                input
                    .bytes
                    .try_reserve(WINDOW as usize)
                    .map_err(|e| Error::Reader(e.to_string()))?;
            }
            if sources.mode == FileMode::FilenameOnly {
                input.read_filenames(&sources, range, oversized)?;
                return Ok(input);
            }
            let mut payload = 0u64;
            for i in range.take(BATCH) {
                let source = sources.source(i);
                let (mut file, v) = match input.pending.take() {
                    Some(opened) => opened,
                    None => {
                        let f = File::open(&source.path)?;
                        let v = version(&f)?;
                        source
                            .version
                            .set(v)
                            .expect("one ingestion owner per source");
                        (f, v)
                    }
                };
                if !oversized && v.len > WINDOW - payload {
                    input.pending = Some((file, v));
                    break;
                }
                let len = usize::try_from(v.len)
                    .map_err(|_| Error::Reader("file exceeds address space".into()))?;
                let span = if sources.mode == FileMode::Mapped && len != 0 {
                    // The build_mapped contract keeps the input immutable. Supplying the observed
                    // length also avoids a second metadata call inside memmap2.
                    Span::Mapping(unsafe { memmap2::MmapOptions::new().len(len).map(&file)? })
                } else {
                    let start = input.bytes.len();
                    input
                        .bytes
                        .try_reserve(len)
                        .map_err(|e| Error::Reader(e.to_string()))?;
                    input.bytes.resize(start + len, 0);
                    file.read_exact(&mut input.bytes[start..])?;
                    Span::Buffer(start..start + len)
                };
                input.spans.push(span);
                payload += v.len;
                if oversized {
                    break;
                }
            }
            Ok::<_, Error>(input)
        })
        .await
        .map_err(|e| Error::Reader(e.to_string()))??;
        Ok(())
    }
}

/// Hold the shared or exclusive byte budget while file bytes are being loaded and consumed.
pub(super) async fn budget(
    jobs: &Jobs,
    large: bool,
) -> (
    Option<tokio::sync::RwLockReadGuard<'_, ()>>,
    Option<tokio::sync::RwLockWriteGuard<'_, ()>>,
) {
    if large {
        (None, Some(jobs.budget.write().await))
    } else {
        (Some(jobs.budget.read().await), None)
    }
}
