//! Owned query constants. Record ingestion never constructs a Literal.
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    ops::ControlFlow::{Break, Continue},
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
            Self::Null => emit(Event::Null).map(|_| ()),
            Self::Bool(value) => emit(Event::Bool(*value)).map(|_| ()),
            Self::String(text) => emit(Event::Text(text)).map(|_| ()),
            Self::Number(number) => emit(Event::Number(number)).map(|_| ()),
            Self::Array(items) => {
                if emit(Event::Array)?.is_continue() {
                    for item in items {
                        if emit(Event::Element(item))?.is_break() {
                            break;
                        }
                    }
                }
                Ok(())
            }
            Self::Object(fields) => {
                if emit(Event::Object)?.is_continue() {
                    for (name, value) in fields {
                        if emit(Event::Field(name, value))?.is_break() {
                            break;
                        }
                    }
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
            Ok(Continue(()))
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
        self.equals_at(record, 0)
    }

    fn equals_at(&self, record: &dyn Record, depth: usize) -> Result<bool, Error> {
        if depth > super::record::DEPTH_MAX {
            return Err(Error::DepthLimit);
        }
        let mut header_seen = false;
        let mut equal = true;
        let mut children = 0;
        let mut seen = BTreeSet::new();
        record.read(&mut |event| {
            equal = if !header_seen {
                header_seen = true;
                match (self, event) {
                    (Self::Null, Event::Null)
                    | (Self::Array(_), Event::Array)
                    | (Self::Object(_), Event::Object) => true,
                    (Self::Bool(left), Event::Bool(right)) => *left == right,
                    (Self::String(left), Event::Text(right)) => left == right,
                    (Self::Number(left), Event::Number(right)) => {
                        // A field operand can come directly from a reader. Validate even a tie.
                        let right_key = NumberKey::parse(right)?;
                        left.as_ref() == right || NumberKey::parse(left)? == right_key
                    }
                    _ => false,
                }
            } else {
                children += 1;
                match (self, event) {
                    (Self::Array(items), Event::Element(child)) => match items.get(children - 1) {
                        Some(item) => item.equals_at(child, depth + 1)?,
                        None => false,
                    },
                    (Self::Object(fields), Event::Field(key, child)) => {
                        match fields.get_key_value(key) {
                            Some((name, item)) => {
                                seen.insert(name) && item.equals_at(child, depth + 1)?
                            }
                            None => false,
                        }
                    }
                    _ => false,
                }
            };
            Ok(if equal { Continue(()) } else { Break(()) })
        })?;
        Ok(header_seen
            && equal
            && match self {
                Self::Array(items) => items.len() == children,
                Self::Object(fields) => fields.len() == children,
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
