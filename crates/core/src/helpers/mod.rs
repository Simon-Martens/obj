//! Reusable building blocks for custom [`FileLoader`](crate::ingestion) authors:
//!
//! - **Scanning & custom FTS verification (`file-ingestion` feature):** `TextFinder`, `scan_str`,
//!   `scan_bytes`, and `scan_fts` implement the engine's exact literal and regex matching rules
//!   (including Unicode case folding and custom [`Record::read_fts`](crate::Record::read_fts)
//!   verification) with reusable scratch buffers.
//! - **Plain-text ingestion:** [`RawTextRecord`], [`is_likely_binary`], and (with
//!   `file-ingestion`) `RawTextLoader` / `RawTextMode` for indexing whole plain-text files or
//!   newline-delimited lines.
//! - **Zero-copy text decoders (optional features):** Enable `json-helpers`, `xml-helpers`, or
//!   `html-helpers` to decode escaped strings/entities while borrowing unescaped input slices.
#[cfg(any(
    feature = "json-helpers",
    feature = "xml-helpers",
    feature = "html-helpers"
))]
mod decode;
mod serde;

#[cfg(feature = "xml-helpers")]
pub use decode::xml_text;
#[cfg(feature = "html-helpers")]
pub use decode::{html_attribute, html_text};
#[cfg(feature = "json-helpers")]
pub use decode::{json_from_slice, json_string, json_unescape};

#[cfg(feature = "file-ingestion")]
mod scan;
#[cfg(feature = "file-ingestion")]
pub use scan::{TextFinder, scan_bytes, scan_fts, scan_str};

mod raw_text;
#[cfg(feature = "file-ingestion")]
pub use raw_text::{RawTextLoader, RawTextMode};
pub use raw_text::{RawTextRecord, is_likely_binary};

#[cfg(test)]
#[path = "raw_text.test.rs"]
mod raw_text_tests;
