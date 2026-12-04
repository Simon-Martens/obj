//! JSON export for borrowed records and structured query deliveries.

mod delivery;
pub use delivery::{JsonExportOptions, JsonStreamFormat, JsonStreamWriter};
#[cfg(feature = "file-ingestion")]
mod envelope;
#[cfg(feature = "file-ingestion")]
pub use envelope::{write_file_result_json, write_raw_fallback_result_json};
mod json;
mod serde;

use std::{error, fmt, io};

pub use json::{
    record_to_json_string, record_to_json_string_pretty, record_to_json_string_with,
    record_to_json_vec, write_record_json, write_record_json_pretty, write_record_json_with,
};
pub use serde::SerializableRecord;

/// Whitespace layout for JSON export.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum JsonStyle {
    /// Single-line compact JSON with no insignificant whitespace.
    #[default]
    Compact,
    /// Multi-line indented JSON using `indent` per nesting level.
    Pretty {
        /// Indentation sequence emitted once per nesting level (e.g. `"  "` or `"\t"`).
        indent: &'static str,
    },
}

impl JsonStyle {
    /// Default two-space pretty indentation.
    pub const fn pretty() -> Self {
        Self::Pretty { indent: "  " }
    }

    pub(crate) const fn indent(self) -> Option<&'static str> {
        match self {
            Self::Compact => None,
            Self::Pretty { indent } => Some(indent),
        }
    }
}

/// How [`Event::Relation`](crate::Event::Relation) scalars are encoded in JSON.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RelationJsonMode {
    /// Emit `{"collection":"...","id":"..."}`.
    #[default]
    Object,
    /// Emit only the target identifier as a JSON string `"..."`.
    IdString,
}

/// Configuration for direct [`Record`](crate::Record) JSON encoding.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct JsonOptions {
    /// Compact vs. pretty-printed whitespace formatting.
    pub style: JsonStyle,
    /// Encoding used for [`Event::Relation`](crate::Event::Relation) values.
    pub relations: RelationJsonMode,
}

impl JsonOptions {
    /// Compact RFC 8259 JSON with object-encoded relations.
    pub const fn compact() -> Self {
        Self {
            style: JsonStyle::Compact,
            relations: RelationJsonMode::Object,
        }
    }

    /// Two-space indented RFC 8259 JSON with object-encoded relations.
    pub const fn pretty() -> Self {
        Self {
            style: JsonStyle::pretty(),
            relations: RelationJsonMode::Object,
        }
    }
}

/// Failure writing a structured record or delivery stream as JSON.
#[derive(Debug)]
pub enum JsonExportError {
    /// Output writer I/O error (preserves `io::ErrorKind`, such as `BrokenPipe`).
    Io(io::Error),
    /// Record traversal, nesting depth, or number-token validation error from `obj-core`.
    Record(crate::Error),
}

impl From<io::Error> for JsonExportError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<crate::Error> for JsonExportError {
    fn from(error: crate::Error) -> Self {
        Self::Record(error)
    }
}

impl fmt::Display for JsonExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(f),
            Self::Record(err) => err.fmt(f),
        }
    }
}

impl error::Error for JsonExportError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Record(err) => Some(err),
        }
    }
}

#[cfg(test)]
#[path = "json.test.rs"]
mod tests;
