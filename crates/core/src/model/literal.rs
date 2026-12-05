//! Owned format-independent values and query constants. Record ingestion never constructs a Literal.
use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    ops::ControlFlow::{Break, Continue},
};

use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};

use super::{Event, NumberKey, Path, PathStep, Record, Visitor};
use crate::Error;

/// Owned format-independent structured record value preserving exact decimal numbers.
pub type Value = Literal<'static>;

/// Format-independent value or query literal. Numeric tokens retain exact decimal precision.
#[derive(serde::Deserialize, Debug, Clone, Eq, PartialEq)]
pub enum Literal<'a> {
    Date(crate::DateKey),
    Time(crate::TimeKey),
    Datetime(crate::DatetimeKey),
    Ip(crate::IpKey),
    DatePeriod(crate::DatePeriod),
    TemporalMacro(crate::TemporalMacro),
    Cidr(crate::CidrRange),

    Null,
    Bool(bool),
    Number(Cow<'a, str>),
    String(Cow<'a, str>),
    Id(Cow<'a, str>),
    Url(Cow<'a, str>),
    Email(Cow<'a, str>),
    File(Cow<'a, str>),
    Directory(Cow<'a, str>),
    Relation {
        collection: Cow<'a, str>,
        id: Cow<'a, str>,
    },
    Array(Vec<Literal<'a>>),
    Object(BTreeMap<String, Literal<'a>>),
}

/// Borrowed `serde::Serialize` adapter for [`Literal`] / [`Value`].
///
/// Numbers use native Serde integers through 128 bits, then finite `f64` values.
/// Tokens outside those ranges serialize as strings.
/// Kept as a wrapper so `Literal` retains its direct zero-overhead `impl Record` without
/// conflicting with the blanket `impl<T: Serialize> Record for T`.
pub struct SerializableValue<'a, 'b>(&'a Literal<'b>);

impl Serialize for SerializableValue<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Literal::Date(v) => serializer.serialize_str(&v.format()),
            Literal::Time(v) => serializer.serialize_str(&v.format()),
            Literal::Datetime(v) => serializer.serialize_str(&v.format()),
            Literal::Ip(v) => serializer.serialize_str(&v.format()),
            Literal::DatePeriod(v) => {
                serializer.serialize_str(&format!("{}/{}", v.start.format(), v.end.format()))
            }
            Literal::Cidr(v) => {
                serializer.serialize_str(&format!("{}/{}", v.net.format(), v.prefix_len))
            }
            Literal::TemporalMacro(v) => serializer.collect_str(v),
            Literal::Null => serializer.serialize_unit(),
            Literal::Bool(v) => serializer.serialize_bool(*v),
            Literal::Number(n) => serialize_number(n, serializer),
            Literal::String(s)
            | Literal::Id(s)
            | Literal::Url(s)
            | Literal::Email(s)
            | Literal::File(s)
            | Literal::Directory(s) => serializer.serialize_str(s),
            Literal::Relation { collection, id } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("collection", collection)?;
                map.serialize_entry("id", id)?;
                map.end()
            }
            Literal::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(&SerializableValue(item))?;
                }
                seq.end()
            }
            Literal::Object(fields) => {
                let mut map = serializer.serialize_map(Some(fields.len()))?;
                for (k, v) in fields {
                    map.serialize_entry(k, &SerializableValue(v))?;
                }
                map.end()
            }
        }
    }
}

pub(crate) fn serialize_number<S: Serializer>(
    token: &str,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if let Ok(value) = token.parse::<i64>() {
        serializer.serialize_i64(value)
    } else if let Ok(value) = token.parse::<u64>() {
        serializer.serialize_u64(value)
    } else if let Ok(value) = token.parse::<i128>() {
        serializer.serialize_i128(value)
    } else if let Ok(value) = token.parse::<u128>() {
        serializer.serialize_u128(value)
    } else if let Some(value) = token.parse::<f64>().ok().filter(|v| v.is_finite()) {
        serializer.serialize_f64(value)
    } else {
        serializer.serialize_str(token)
    }
}

impl<'b> Literal<'b> {
    /// Borrow this value as a `serde::Serialize` adapter.
    pub fn as_serializable(&self) -> SerializableValue<'_, 'b> {
        SerializableValue(self)
    }
}

impl Record for Literal<'_> {
    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
        match self {
            Self::Date(v) => emit(Event::Date(*v)).map(|_| ()),
            Self::Time(v) => emit(Event::Time(*v)).map(|_| ()),
            Self::Datetime(v) => emit(Event::Datetime(*v)).map(|_| ()),
            Self::Ip(v) => emit(Event::Ip(*v)).map(|_| ()),
            Self::DatePeriod(_) | Self::Cidr(_) | Self::TemporalMacro(_) => Err(
                Error::InvalidPredicate("query expression is not a record value"),
            ),
            Self::Null => emit(Event::Null).map(|_| ()),
            Self::Bool(value) => emit(Event::Bool(*value)).map(|_| ()),
            Self::Id(id) => emit(Event::Id(id)).map(|_| ()),
            Self::Url(url) => emit(Event::Url(url)).map(|_| ()),
            Self::Email(email) => emit(Event::Email(email)).map(|_| ()),
            Self::File(file) => emit(Event::File(file)).map(|_| ()),
            Self::Directory(dir) => emit(Event::Directory(dir)).map(|_| ()),
            Self::Relation { collection, id } => {
                emit(Event::relation(Some(collection), id)).map(|_| ())
            }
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
                Event::Date(v) => result = Some(Self::Date(v)),
                Event::Time(v) => result = Some(Self::Time(v)),
                Event::Datetime(v) => result = Some(Self::Datetime(v)),
                Event::Ip(v) => result = Some(Self::Ip(v)),
                Event::Null => result = Some(Self::Null),
                Event::Bool(b) => result = Some(Self::Bool(b)),
                Event::Number(n) => result = Some(Self::Number(Cow::Owned(n.to_owned()))),
                Event::Text(s) => result = Some(Self::String(Cow::Owned(s.to_owned()))),
                Event::Id(id) => result = Some(Self::Id(id.to_owned().into())),
                Event::Url(url) => result = Some(Self::Url(url.to_owned().into())),
                Event::Email(email) => result = Some(Self::Email(email.to_owned().into())),
                Event::File(file) => result = Some(Self::File(file.to_owned().into())),
                Event::Directory(dir) => result = Some(Self::Directory(dir.to_owned().into())),
                Event::Relation { collection, id } => {
                    result = Some(Self::Relation {
                        collection: collection.to_owned().into(),
                        id: id.to_owned().into(),
                    })
                }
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
    /// Look up a nested value along `path` (`PathStep::Each` selects the first element).
    pub fn get(&self, path: &Path) -> Option<&Self> {
        let mut current = self;
        for step in &path.0 {
            match step {
                PathStep::Key(key) => {
                    let Self::Object(fields) = current else {
                        return None;
                    };
                    current = fields.get(key)?;
                }
                PathStep::Index(idx) => {
                    let Self::Array(items) = current else {
                        return None;
                    };
                    current = items.get(*idx as usize)?;
                }
                PathStep::Each => {
                    let Self::Array(items) = current else {
                        return None;
                    };
                    current = items.first()?;
                }
            }
        }
        Some(current)
    }

    /// Text used when comparing or collating string-like scalar values.
    pub fn scalar_text(&self) -> Option<&str> {
        match self {
            Self::String(s)
            | Self::Id(s)
            | Self::Url(s)
            | Self::Email(s)
            | Self::File(s)
            | Self::Directory(s)
            | Self::Relation { id: s, .. } => Some(s),
            _ => None,
        }
    }

    /// Compare two optional scalar values in engine sort order (missing/null/containers last).
    pub fn compare_scalar(left: Option<&Self>, right: Option<&Self>, descending: bool) -> Ordering {
        let rank = |v: Option<&Self>| match v {
            Some(Self::Bool(_)) => 0u8,
            Some(Self::Number(_)) => 1,
            Some(
                Self::String(_)
                | Self::Id(_)
                | Self::Url(_)
                | Self::Email(_)
                | Self::File(_)
                | Self::Directory(_)
                | Self::Relation { .. },
            ) => 2,
            Some(Self::Date(_)) => 3,
            Some(Self::Time(_)) => 4,
            Some(Self::Datetime(_)) => 5,
            Some(Self::Ip(_)) => 6,
            _ => 7,
        };
        let (ra, rb) = (rank(left), rank(right));
        if ra == 7 && rb == 7 {
            return Ordering::Equal;
        }
        if ra == 7 {
            return Ordering::Greater;
        }
        if rb == 7 {
            return Ordering::Less;
        }
        let ord = if ra != rb {
            ra.cmp(&rb)
        } else {
            match (left.unwrap(), right.unwrap()) {
                (Self::Date(a), Self::Date(b)) => a.cmp(b),
                (Self::Time(a), Self::Time(b)) => a.cmp(b),
                (Self::Datetime(a), Self::Datetime(b)) => a.cmp(b),
                (Self::Ip(a), Self::Ip(b)) => a.cmp(b),
                (Self::Bool(a), Self::Bool(b)) => a.cmp(b),
                (Self::Number(a), Self::Number(b)) => {
                    match (NumberKey::parse(a), NumberKey::parse(b)) {
                        (Ok(ka), Ok(kb)) => ka.cmp(&kb),
                        _ => a.cmp(b),
                    }
                }
                (a, b) if ra == 2 => a.scalar_text().cmp(&b.scalar_text()),
                _ => Ordering::Equal,
            }
        };
        if descending { ord.reverse() } else { ord }
    }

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
                    (Self::Date(a), Event::Date(b)) => *a == b,
                    (Self::Time(a), Event::Time(b)) => *a == b,
                    (Self::Datetime(a), Event::Datetime(b)) => *a == b,
                    (Self::Ip(a), Event::Ip(b)) => *a == b,
                    (Self::Bool(left), Event::Bool(right)) => *left == right,
                    (
                        Self::Relation {
                            collection: a,
                            id: x,
                        },
                        Event::Relation {
                            collection: b,
                            id: y,
                        },
                    ) => a == b && x == y,
                    (
                        value,
                        Event::Id(right)
                        | Event::Url(right)
                        | Event::Email(right)
                        | Event::File(right)
                        | Event::Directory(right)
                        | Event::Text(right)
                        | Event::Relation { id: right, .. },
                    ) => value.scalar_text() == Some(right),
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

/// Extract one field from a streaming [`Record`] along `path` without materializing sibling fields.
///
/// For objects with duplicate keys, this returns the first matching field encountered (unlike
/// [`Value::from_record`], which inserts into a `BTreeMap` and retains the last value).
pub fn extract_field(record: &dyn Record, path: &Path) -> Result<Option<Value>, Error> {
    extract_steps(record, &path.0, 0)
}

fn extract_steps(
    record: &dyn Record,
    steps: &[PathStep],
    depth: usize,
) -> Result<Option<Value>, Error> {
    if depth > super::record::DEPTH_MAX {
        return Err(Error::DepthLimit);
    }
    let Some((first, rest)) = steps.split_first() else {
        return Value::from_record(record).map(Some);
    };
    let mut found = None;
    let mut index = 0u32;
    record.read(&mut |event| {
        match (first, event) {
            (PathStep::Key(target), Event::Field(name, child)) if name == target => {
                found = extract_steps(child, rest, depth + 1)?;
                return Ok(Break(()));
            }
            (PathStep::Index(target), Event::Element(child)) => {
                let current = index;
                index += 1;
                if current == *target {
                    found = extract_steps(child, rest, depth + 1)?;
                    return Ok(Break(()));
                }
            }
            (PathStep::Each, Event::Element(child)) => {
                found = extract_steps(child, rest, depth + 1)?;
                return Ok(Break(()));
            }
            (PathStep::Key(_), Event::Object)
            | (PathStep::Index(_) | PathStep::Each, Event::Array)
            | (PathStep::Key(_), Event::Field(_, _)) => {}
            _ => return Ok(Break(())),
        }
        Ok(Continue(()))
    })?;
    Ok(found)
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

/// Result of an `O(1)` forward lookup of an indexed field for one record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IndexedFieldValue {
    /// The field is absent on this record.
    Missing,
    /// Exact single scalar value (or exact empty container `[]` / `{}`).
    Scalar(Value),
    /// Distinct indexed scalar values for a multivalued or terminal-array field,
    /// in sorted dictionary key order.
    Multiple(Vec<Value>),
    /// The field holds a non-empty container whose contents are not stored in this scalar index.
    Container,
}

impl IndexedFieldValue {
    /// Borrow the value when this lookup resolved to a single scalar (or empty container).
    pub fn as_scalar(&self) -> Option<&Value> {
        match self {
            Self::Scalar(value) => Some(value),
            _ => None,
        }
    }

    /// True when the indexed field was absent on this record.
    pub fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }
}
