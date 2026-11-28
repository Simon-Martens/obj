//! Owned query constants. Record ingestion never constructs a Literal.
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use super::{Event, NumberKey, Record, Visitor};
use crate::Error;

/// Format-independent query literal. Numeric tokens retain exact decimal precision.
#[derive(serde::Deserialize, Debug, Clone, Eq, PartialEq)]
pub enum Literal<'a> {
    Null,
    Bool(bool),
    Number(Cow<'a, str>),
    String(Cow<'a, str>),
    Array(Vec<Literal<'a>>),
    Object(BTreeMap<String, Literal<'a>>),
}

impl Record for Literal<'_> {
    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
        match self {
            Self::Null => emit(Event::Null),
            Self::Bool(b) => emit(Event::Bool(*b)),
            Self::String(s) => emit(Event::Text(s)),
            Self::Number(n) => emit(Event::Number(n)),
            Self::Array(items) => {
                emit(Event::Array)?;
                for item in items {
                    emit(Event::Element(item))?;
                }
                Ok(())
            }
            Self::Object(fields) => {
                emit(Event::Object)?;
                for (k, v) in fields {
                    emit(Event::Field(k, v))?;
                }
                Ok(())
            }
        }
    }
}

impl Literal<'static> {
    /// Collect an owned query constant from a loader or Serialize value.
    pub fn from_record(record: &dyn Record) -> Result<Self, Error> {
        Self::collect(record, 0)
    }

    fn collect(record: &dyn Record, depth: usize) -> Result<Self, Error> {
        if depth > super::record::DEPTH_MAX {
            return Err(Error::DepthLimit);
        }
        let mut result = None;
        record.read(&mut |event| {
            match event {
                Event::Null => result = Some(Self::Null),
                Event::Bool(b) => result = Some(Self::Bool(b)),
                Event::Number(n) => result = Some(Self::Number(Cow::Owned(n.to_owned()))),
                Event::Text(s) => result = Some(Self::String(Cow::Owned(s.to_owned()))),
                Event::Array => result = Some(Self::Array(Vec::new())),
                Event::Object => result = Some(Self::Object(BTreeMap::new())),
                Event::Element(v) => {
                    if let Some(Self::Array(a)) = &mut result {
                        a.push(Self::collect(v, depth + 1)?);
                    } else {
                        return Err(Error::Reader("unexpected element".into()));
                    }
                }
                Event::Field(k, v) => {
                    if let Some(Self::Object(o)) = &mut result {
                        o.insert(k.into(), Self::collect(v, depth + 1)?);
                    } else {
                        return Err(Error::Reader("unexpected field".into()));
                    }
                }
            }
            Ok(())
        })?;
        result.ok_or_else(|| Error::Reader("missing literal".into()))
    }
}

impl Literal<'_> {
    pub(crate) fn validate(&self, depth: usize) -> Result<(), Error> {
        if depth > super::record::DEPTH_MAX {
            return Err(Error::DepthLimit);
        }
        match self {
            Self::Number(n) => {
                NumberKey::parse(n)?;
            }
            Self::Array(a) => {
                for v in a {
                    v.validate(depth + 1)?;
                }
            }
            Self::Object(o) => {
                for v in o.values() {
                    v.validate(depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Compare children as they are visited. Object field order is immaterial.
    pub(crate) fn equals(&self, record: &dyn Record) -> Result<bool, Error> {
        let mut equal = true;
        let mut children = 0;
        let mut seen = BTreeSet::new();
        record.read(&mut |event| {
            if !equal {
                return Ok(());
            }
            equal = match (self, event) {
                (Self::Null, Event::Null)
                | (Self::Array(_), Event::Array)
                | (Self::Object(_), Event::Object) => true,
                (Self::Bool(a), Event::Bool(b)) => *a == b,
                (Self::String(a), Event::Text(b)) => a == b,
                (Self::Number(a), Event::Number(b)) => NumberKey::parse(a)? == NumberKey::parse(b)?,
                (Self::Array(a), Event::Element(v)) => {
                    children += 1;
                    match a.get(children - 1) {
                        Some(item) => item.equals(v)?,
                        None => false,
                    }
                }
                (Self::Object(o), Event::Field(k, v)) => {
                    children += 1;
                    match o.get_key_value(k) {
                        Some((name, item)) => seen.insert(name) && item.equals(v)?,
                        None => false,
                    }
                }
                _ => false,
            };
            Ok(())
        })?;
        Ok(equal
            && match self {
                Self::Array(a) => a.len() == children,
                Self::Object(o) => o.len() == children,
                _ => true,
            })
    }
}

impl<'a> From<&'a str> for Literal<'a> {
    fn from(s: &'a str) -> Self {
        Self::String(Cow::Borrowed(s))
    }
}
impl From<String> for Literal<'_> {
    fn from(s: String) -> Self {
        Self::String(Cow::Owned(s))
    }
}
impl From<bool> for Literal<'_> {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}
macro_rules! integer_literals {
    ($($t:ty),*) => {$(impl From<$t> for Literal<'_> {
        fn from(value:$t)->Self { Self::Number(Cow::Owned(value.to_string())) }
    })*}
}
integer_literals!(
    u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize
);
