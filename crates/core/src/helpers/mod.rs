//! Loader-side decoding. Keep plain input borrowed. Retain the returned
//! owned text in the loader when escape or entity expansion changes bytes.
//! Enable individual decoders with the `json-helpers`, `xml-helpers`, or `html-helpers` feature.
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
