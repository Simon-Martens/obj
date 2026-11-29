//! Read whole sources for ingestion. A pending handle carries its single metadata observation
//! across a batch boundary, including admission to the oversized-file budget.
use super::{
    FileInput,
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
            version: *sources.source(file).version.get().expect("opened source"),
            bytes,
        }
    }

    pub fn oversized(&self) -> bool {
        self.pending.as_ref().is_some_and(|(_, v)| v.len > WINDOW)
    }

    pub fn clear(&mut self, oversized: bool) {
        self.spans.clear();
        self.bytes.clear();
        if oversized {
            self.bytes = Vec::new();
        }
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
            if !oversized && !sources.mapped && range.len() > 1 {
                input
                    .bytes
                    .try_reserve(WINDOW as usize)
                    .map_err(|e| Error::Reader(e.to_string()))?;
            }
            let mut payload = 0u64;
            for i in range.take(BATCH) {
                let source = sources.source(i);
                let (mut file, v) = match input.pending.take() {
                    Some(opened) => opened,
                    None => {
                        #[cfg(all(target_os = "macos", feature = "macos-limit-opens"))]
                        let permit = open_permit();
                        let f = File::open(&source.path)?;
                        #[cfg(all(target_os = "macos", feature = "macos-limit-opens"))]
                        drop(permit);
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
                let span = if sources.mapped && len != 0 {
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

/// Share four slots across ingestion workers. Only the blocking pool waits for a slot.
#[cfg(all(target_os = "macos", feature = "macos-limit-opens"))]
fn open_permit() -> tokio::sync::SemaphorePermit<'static> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    SLOTS.try_acquire().unwrap_or_else(|_| {
        tokio::runtime::Handle::current()
            .block_on(SLOTS.acquire())
            .expect("ingestion open semaphore is never closed")
    })
}
