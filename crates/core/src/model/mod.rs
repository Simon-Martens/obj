//! Field selection and keys shared by comparisons and indexes.

mod ip;
mod temporal;
pub use ip::{CidrRange, IpKey};
pub use temporal::{
    DateKey, DatePeriod, DatetimeKey, ResolvedTemporal, TemporalAnchor, TemporalMacro, TimeKey,
    parse_duration_ns,
};
mod literal;
pub(crate) use literal::serialize_number;
mod number;
mod path;
pub(crate) mod record;
pub use literal::{IndexedFieldValue, Literal, SerializableValue, Value, extract_field};
pub use record::{DomainText, Event, FtsSink, Record, Visitor};

#[cfg(any(feature = "file-ingestion", test))]
use crate::Error;

pub(crate) use number::COEFFICIENT_DIGITS_MAX;
pub use number::{NumberError, NumberKey};
pub use path::{Path, PathStep};

/// A posting key for a scalar value or the shape of a container.
///
/// Scalar variants appear in ascending sort order. Nonempty container keys identify
/// candidates for structural comparisons.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum ScalarKey {
    Null,
    Bool(bool),
    Number(NumberKey),
    String(String),
    EmptyArray,
    NonEmptyArray,
    EmptyObject,
    NonEmptyObject,
    Date(DateKey),
    Time(TimeKey),
    Datetime(DatetimeKey),
    Ip(IpKey),
    Id(String),
    Url(String),
    Email(String),
    File(String),
    Directory(String),
    Relation { target: u32, id: String },
}

impl ScalarKey {
    pub(crate) fn is_container(&self) -> bool {
        matches!(
            self,
            Self::EmptyArray | Self::NonEmptyArray | Self::EmptyObject | Self::NonEmptyObject
        )
    }

    /// Normalize typed string-like scalar keys into plain strings for cross-type sorting.
    pub(crate) fn into_sort_key(self) -> Self {
        match self {
            Self::Id(s)
            | Self::Url(s)
            | Self::Email(s)
            | Self::File(s)
            | Self::Directory(s)
            | Self::Relation { id: s, .. } => Self::String(s),
            other => other,
        }
    }
}
#[cfg(any(feature = "file-ingestion", test))]
impl ScalarKey {
    pub(crate) fn from_value(value: &dyn Record) -> Result<Self, Error> {
        Self::from_record_key(value, false)
    }

    /// Sort keys compare identifier text across collections and segments.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn sort_key(value: &dyn Record) -> Result<Self, Error> {
        Self::from_record_key(value, true)
    }

    fn from_record_key(value: &dyn Record, sort: bool) -> Result<Self, Error> {
        use std::ops::ControlFlow::{Break, Continue};

        let mut key = None;
        value.read(&mut |event| {
            key = Some(match event {
                Event::Date(v) => Self::Date(v),
                Event::Time(v) => Self::Time(v),
                Event::Datetime(v) => Self::Datetime(v),
                Event::Ip(v) => Self::Ip(v),
                Event::Relation { id: s, .. }
                | Event::Id(s)
                | Event::Url(s)
                | Event::Email(s)
                | Event::File(s)
                | Event::Directory(s)
                    if sort =>
                {
                    Self::String(s.into())
                }
                Event::Id(s) => Self::Id(s.into()),
                Event::Url(s) => Self::Url(s.into()),
                Event::Email(s) => Self::Email(s.into()),
                Event::File(s) => Self::File(s.into()),
                Event::Directory(s) => Self::Directory(s.into()),
                Event::Relation { .. } => {
                    return Err(Error::Reader(
                        "relation requires segment target table".into(),
                    ));
                }
                Event::Null => Self::Null,
                Event::Bool(v) => Self::Bool(v),
                Event::Text(s) => Self::String(s.to_owned()),
                Event::Number(n) => Self::Number(NumberKey::parse(n)?),
                Event::Array => Self::EmptyArray,
                Event::Object => Self::EmptyObject,
                Event::Element(_) => Self::NonEmptyArray,
                Event::Field(_, _) => Self::NonEmptyObject,
            });
            Ok(match event {
                Event::Element(_) | Event::Field(_, _) => Break(()),
                _ => Continue(()),
            })
        })?;
        key.ok_or_else(|| Error::Reader("record emitted no value".into()))
    }
}

#[cfg(test)]
#[path = "model.test.rs"]
mod tests;
