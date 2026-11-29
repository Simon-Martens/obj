//! Field selection and keys shared by comparisons and indexes.

mod literal;
mod number;
mod path;
mod source;
pub use source::Records;
pub(crate) mod record;
pub use literal::Literal;
pub use record::{Event, Record, Visitor};

use crate::Error;

pub use number::{NumberError, NumberKey};
pub use path::{Path, PathStep};

/// A posting key for a scalar value or the shape of a container.
///
/// Scalar variants appear in ascending sort order. Nonempty container keys identify
/// candidates for structural comparisons.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ScalarKey {
    Null,
    Bool(bool),
    Number(NumberKey),
    String(String),
    EmptyArray,
    NonEmptyArray,
    EmptyObject,
    NonEmptyObject,
}

impl ScalarKey {
    pub(crate) fn from_value(value: &dyn Record, text: &mut String) -> Result<Self, Error> {
        let mut key = None;
        value.read(&mut |event| {
            key = Some(match event {
                Event::Null => Self::Null,
                Event::Bool(v) => Self::Bool(v),
                Event::Text(s) if text.capacity() == 0 => Self::String(s.to_owned()),
                Event::Text(s) => {
                    text.clear();
                    text.push_str(s);
                    Self::String(std::mem::take(text))
                }
                Event::Number(n) => Self::Number(NumberKey::parse(n)?),
                Event::Array => Self::EmptyArray,
                Event::Object => Self::EmptyObject,
                Event::Element(_) => Self::NonEmptyArray,
                Event::Field(_, _) => Self::NonEmptyObject,
            });
            Ok(())
        })?;
        key.ok_or_else(|| Error::Reader("record emitted no value".into()))
    }
}

#[cfg(test)]
#[path = "model.test.rs"]
mod tests;
