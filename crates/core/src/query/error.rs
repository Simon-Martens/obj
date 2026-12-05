use std::{error, fmt, io};

use crate::{NumberError, Path};

/// A build or query request that cannot be evaluated.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    Reader(String),
    /// A loader-reported validation failure scoped to the current source.
    FileSchema(String),
    /// The schema contains invalid or incompatible constraints.
    InvalidSchema(String),
    /// A rule requires record access when scanning is disabled.
    SchemaRequiresScan {
        path: Path,
        reason: &'static str,
    },
    InvalidTag(String),
    TooManyTags,
    InvalidRecordRange,
    Cancelled,
    StaleSource(std::path::PathBuf),
    FilterSyntax {
        offset: usize,
        message: String,
    },
    InvalidPredicate(&'static str),
    DepthLimit,
    DuplicateField(Path),
    TooManySegments,
    Storage(String),
    InvalidFtsIndex(String),
    DuplicateFtsIndex(String),
    UnknownFtsIndex(String),
    EmptyNeedle,
    InvalidRegex(String),
    InvalidRangeLiteral,
    WildcardSort,
    ContainerSortKey {
        ordinal: u64,
    },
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
            Self::InvalidSchema(message) => write!(formatter, "invalid schema: {message}"),
            Self::SchemaRequiresScan { path, reason } => {
                write!(
                    formatter,
                    "schema validation at {path} requires scanning: {reason}"
                )
            }
            Self::InvalidTag(tag) => write!(formatter, "invalid record tag {tag:?}"),
            Self::TooManyTags => formatter.write_str("record or segment tag limit exceeded"),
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

/// An execution error from the library or from the hit callback.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExecuteError<E> {
    Query(Error),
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
