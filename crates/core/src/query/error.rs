use std::{error, fmt, io};

use crate::{NumberError, Path};

/// Error returned while building, persisting, refreshing, parsing, or querying a collection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    /// Loader, record reader, or Serde adapter error.
    Reader(String),
    /// A loader-reported validation failure scoped to the current source file.
    FileSchema(String),
    /// A loader emitted an out-of-bounds, inverted, or duplicate byte range within a file, or an
    /// ordinal/array index exceeded supported bounds.
    InvalidRecordRange,
    /// Operation stopped early via a [`CancelToken`](crate::CancelToken) or cancelled `LiveBuild`.
    Cancelled,
    /// An indexed file changed on disk (`len` or `modified`) between indexing and reopening.
    StaleSource(std::path::PathBuf),
    /// Syntax error while parsing a filter, query, or path string.
    FilterSyntax {
        /// Zero-based UTF-8 byte offset where parsing failed.
        offset: usize,
        /// Human-readable description of the syntax error.
        message: String,
    },
    /// Semantically invalid predicate, modifier, collation, or query option.
    InvalidPredicate(&'static str),
    /// Record value nesting or filter expression nesting exceeded the supported depth limit.
    DepthLimit,
    /// [`Settings::fields`](crate::Settings::fields) contained a duplicate field path.
    DuplicateField(Path),
    /// Collection exceeded the maximum `u32::MAX` segment count.
    TooManySegments,
    /// On-disk persistence, I/O, or internal storage format error.
    Storage(String),
    /// Invalid custom FTS index name (violates [`is_valid_fts_index_name`](crate::is_valid_fts_index_name))
    /// or more than [`FTS_INDEXES_MAX`](crate::FTS_INDEXES_MAX) indexes declared.
    InvalidFtsIndex(String),
    /// Duplicate custom FTS index name declared in settings or registered on a loader.
    DuplicateFtsIndex(String),
    /// Query referenced a custom FTS index name not declared on the collection, or a loader
    /// lacked a runtime extractor for a declared custom FTS index.
    UnknownFtsIndex(String),
    /// Literal FTS query or `TextFinder` was given an empty needle string.
    EmptyNeedle,
    /// Invalid or oversized regular expression in an FTS regex leaf.
    InvalidRegex(String),
    /// Range comparison (`<`, `<=`, `>`, `>=`) used an unsupported literal type (such as a container).
    InvalidRangeLiteral,
    /// A `SORT BY` path contained a wildcard array step (`[*]`) that can select multiple values.
    WildcardSort,
    /// A record produced an array or object value at a scalar `SORT BY` path.
    ContainerSortKey {
        /// Logical ordinal of the offending record.
        ordinal: u64,
    },
    /// Invalid or out-of-range decimal number token encountered in a record or query.
    Number(NumberError),
}

impl From<NumberError> for Error {
    fn from(error: NumberError) -> Self {
        Self::Number(error)
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Storage(error.to_string())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FilterSyntax { offset, message } => {
                write!(formatter, "{message} at byte {offset}")
            }
            Self::InvalidPredicate(message) => formatter.write_str(message),
            Self::StaleSource(path) => {
                write!(formatter, "indexed file changed: {}", path.display())
            }
            Self::InvalidRecordRange => formatter.write_str("invalid record range"),
            Self::Cancelled => formatter.write_str("operation cancelled"),
            Self::FileSchema(message) => formatter.write_str(message),
            Self::Reader(message) => formatter.write_str(message),
            Self::DepthLimit => formatter.write_str("record nesting exceeds the supported depth"),
            Self::DuplicateField(path) => write!(formatter, "duplicate field path {path:?}"),
            Self::TooManySegments => formatter.write_str("segment count exceeds u32"),
            Self::Storage(message) => write!(formatter, "index storage error: {message}"),
            Self::InvalidRegex(reason) => write!(formatter, "invalid FTS regex: {reason}"),
            Self::InvalidFtsIndex(name) => write!(formatter, "invalid FTS index name {name:?}"),
            Self::DuplicateFtsIndex(name) => write!(formatter, "duplicate FTS index {name:?}"),
            Self::UnknownFtsIndex(name) => write!(formatter, "unknown FTS index {name:?}"),
            Self::EmptyNeedle => formatter.write_str("text search requires a nonempty needle"),
            Self::InvalidRangeLiteral => {
                formatter.write_str("ranges compare booleans, numbers or strings")
            }
            Self::WildcardSort => formatter.write_str("sort paths require a single selected value"),
            Self::ContainerSortKey { ordinal } => {
                write!(
                    formatter,
                    "record {ordinal} has a container-valued sort key"
                )
            }
            Self::Number(error) => error.fmt(formatter),
        }
    }
}

impl error::Error for Error {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Number(error) => Some(error),
            _ => None,
        }
    }
}

/// Execution failure originating either from the query engine or from a fallible caller callback.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExecuteError<E> {
    /// Engine error during query validation, planning, scanning, sorting, or delivery.
    Query(Error),
    /// Error returned by the caller's hit callback (short-circuiting remaining delivery).
    Callback(E),
}

impl<E> From<Error> for ExecuteError<E> {
    fn from(error: Error) -> Self {
        Self::Query(error)
    }
}

impl<E: fmt::Display> fmt::Display for ExecuteError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Query(error) => error.fmt(formatter),
            Self::Callback(error) => error.fmt(formatter),
        }
    }
}

impl<E: error::Error + 'static> error::Error for ExecuteError<E> {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Query(error) => Some(error),
            Self::Callback(error) => Some(error),
        }
    }
}
