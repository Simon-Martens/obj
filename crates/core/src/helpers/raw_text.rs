//! Reusable raw-text record adapter and binary-content heuristic.
use crate::{Error, Event, Record, Visitor};

/// Borrowed bytes exposed as a single text scalar. Invalid UTF-8 is replaced on read.
pub struct RawTextRecord<'a> {
    bytes: &'a [u8],
    fallback: bool,
}

impl<'a> RawTextRecord<'a> {
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            fallback: false,
        }
    }

    pub const fn fallback(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            fallback: true,
        }
    }

    pub const fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }
}

impl Record for RawTextRecord<'_> {
    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
        let text = String::from_utf8_lossy(self.bytes);
        let _ = emit(Event::Text(&text))?;
        Ok(())
    }

    fn is_raw_fallback(&self) -> bool {
        self.fallback
    }
}

/// Detect a NUL in the first 8 KiB.
pub fn is_likely_binary(bytes: &[u8]) -> bool {
    let probe = &bytes[..bytes.len().min(8192)];
    #[cfg(feature = "file-ingestion")]
    {
        memchr::memchr(0, probe).is_some()
    }
    #[cfg(not(feature = "file-ingestion"))]
    {
        probe.contains(&0)
    }
}

#[cfg(feature = "file-ingestion")]
#[path = "raw_text_loader.rs"]
mod loader;
#[cfg(feature = "file-ingestion")]
pub use loader::{RawTextLoader, RawTextMode};
