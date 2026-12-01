//! Loader-side decoding. Keep plain input borrowed. Retain the returned
//! owned text in the loader when escape or entity expansion changes bytes.
//!
//! ```
//! use obj_core::helpers::{html_text, json_from_slice, json_string};
//! use std::borrow::Cow;
//!
//! let plain: &str = json_from_slice(br#""ger""#)?;
//! let escaped = json_string(br#""g\u0065r""#)?;
//! assert_eq!(plain, escaped);
//! assert!(matches!(html_text("Goethe"), Cow::Borrowed(_)));
//! assert_eq!(html_text("A &amp; B"), "A & B");
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
mod decode;
mod serde;
pub use decode::{
    html_attribute, html_text, json_from_slice, json_string, json_unescape, xml_text,
};

#[cfg(test)]
#[path = "decode.test.rs"]
mod tests;

#[cfg(feature = "file-ingestion")]
mod scan;
#[cfg(feature = "file-ingestion")]
pub use scan::{TextFinder, scan_bytes};

mod raw_text;
#[cfg(feature = "file-ingestion")]
pub use raw_text::{RawTextLoader, RawTextMode};
pub use raw_text::{RawTextRecord, is_likely_binary};

#[cfg(test)]
#[path = "raw_text.test.rs"]
mod raw_text_tests;
