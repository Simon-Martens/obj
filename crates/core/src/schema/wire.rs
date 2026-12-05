use super::SchemaType;
use serde::Deserialize;

/// JSON accepts unit types as names and parameterized types as tagged objects.
#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum SchemaKind {
    Name(Name),
    Parameterized(Parameterized),
}

/// Unit type names also include the shorthand for an untargeted relation.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Name {
    Any,
    Null,
    Bool,
    Number,
    Integer,
    String,
    Date,
    Time,
    Datetime,
    Ip,
    Id,
    Url,
    Email,
    File,
    Directory,
    Object,
    Array,
    Relation,
}

/// Externally tagged schema types with parameters.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Parameterized {
    Relation { target: Option<String> },
    OneOf(Vec<SchemaType>),
}

impl From<SchemaKind> for SchemaType {
    fn from(kind: SchemaKind) -> Self {
        match kind {
            SchemaKind::Parameterized(Parameterized::Relation { target }) => {
                Self::Relation { target }
            }
            SchemaKind::Parameterized(Parameterized::OneOf(types)) => Self::OneOf(types),
            SchemaKind::Name(name) => match name {
                Name::Any => Self::Any,
                Name::Null => Self::Null,
                Name::Bool => Self::Bool,
                Name::Number => Self::Number,
                Name::Integer => Self::Integer,
                Name::String => Self::String,
                Name::Date => Self::Date,
                Name::Time => Self::Time,
                Name::Datetime => Self::Datetime,
                Name::Ip => Self::Ip,
                Name::Id => Self::Id,
                Name::Url => Self::Url,
                Name::Email => Self::Email,
                Name::File => Self::File,
                Name::Directory => Self::Directory,
                Name::Object => Self::Object,
                Name::Array => Self::Array,
                Name::Relation => Self::Relation { target: None },
            },
        }
    }
}

pub(super) mod path_string {
    use crate::Path;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(path)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<Path, D::Error> {
        Path::parse(&String::deserialize(input)?).map_err(D::Error::custom)
    }
}

pub(super) mod enum_values {
    use crate::Value;
    use serde::{Deserialize, Deserializer, Serializer, ser::SerializeSeq};

    /// Serde's arbitrary-precision JSON number representation preserves decimal enum keys.
    #[derive(serde::Serialize)]
    #[serde(rename = "$serde_json::private::Number")]
    struct ExactNumber<'a> {
        #[serde(rename = "$serde_json::private::Number")]
        token: &'a str,
    }

    pub fn serialize<S: Serializer>(values: &Option<Vec<Value>>, s: S) -> Result<S::Ok, S::Error> {
        let Some(values) = values else {
            return s.serialize_none();
        };
        let mut seq = s.serialize_seq(Some(values.len()))?;
        for value in values {
            if let Value::Number(token) = value {
                crate::model::NumberKey::parse(token).map_err(serde::ser::Error::custom)?;
                seq.serialize_element(&ExactNumber { token })?;
            } else {
                seq.serialize_element(&value.as_serializable())?;
            }
        }
        seq.end()
    }

    /// JSON scalar values including serde_json's lossless representation of large decimals.
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Scalar {
        Null(()),
        Bool(bool),
        Unsigned(u64),
        Signed(i64),
        Exact {
            #[serde(rename = "$serde_json::private::Number")]
            token: String,
        },
        Float(f64),
        Text(String),
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(
        input: D,
    ) -> Result<Option<Vec<Value>>, D::Error> {
        let values = Option::<Vec<Scalar>>::deserialize(input)?;
        Ok(values.map(|values| {
            values
                .into_iter()
                .map(|value| match value {
                    Scalar::Null(()) => Value::Null,
                    Scalar::Bool(v) => Value::Bool(v),
                    Scalar::Unsigned(v) => Value::from(v),
                    Scalar::Signed(v) => Value::from(v),
                    Scalar::Float(v) => Value::Number(v.to_string().into()),
                    Scalar::Exact { token } => Value::Number(token.into()),
                    Scalar::Text(s) => Value::String(s.into()),
                })
                .collect()
        }))
    }
}
