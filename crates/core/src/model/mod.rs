//! JSON field selection and keys shared by comparisons and indexes.

mod number;
mod path;
pub(crate) mod tree;

use serde_json::Value;

pub use number::{NumberError, NumberKey};
pub use path::{Path, PathStep, Selection};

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
    /// Construct the key of a selected value. Missing selections have no key.
    pub fn from_value(value: &Value) -> Result<Self, NumberError> {
        Ok(match value {
            Value::Null => Self::Null,
            Value::Bool(value) => Self::Bool(*value),
            Value::Number(value) => Self::Number(NumberKey::from_number(value)?),
            Value::String(value) => Self::String(value.clone()),
            Value::Array(values) if values.is_empty() => Self::EmptyArray,
            Value::Array(_) => Self::NonEmptyArray,
            Value::Object(fields) if fields.is_empty() => Self::EmptyObject,
            Value::Object(_) => Self::NonEmptyObject,
        })
    }
}

#[cfg(test)]
#[path = "model.test.rs"]
mod tests;
