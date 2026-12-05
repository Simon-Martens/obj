//! Shallow value visits. Children are borrowed only for the duration of the callback.
use crate::{Error, PathStep};
use std::ops::ControlFlow::{self, Break, Continue};

/// Reusable zero-allocation sink passed to [`Record::read_fts`].
///
/// Use [`Self::emit`] to pass borrowed slices with zero copies.
/// Use [`Self::buffer`] followed by [`Self::emit_buffer`] to format derived text without
/// per-record heap allocations.
pub struct FtsSink<'a> {
    format: &'a mut String,
    emit: &'a mut dyn FnMut(&str) -> Result<ControlFlow<()>, Error>,
}

impl<'a> FtsSink<'a> {
    pub fn new(
        format: &'a mut String,
        emit: &'a mut dyn FnMut(&str) -> Result<ControlFlow<()>, Error>,
    ) -> Self {
        Self { format, emit }
    }

    /// Emit a borrowed text slice directly with zero copies.
    pub fn emit(&mut self, span: &str) -> Result<ControlFlow<()>, Error> {
        (self.emit)(span)
    }

    /// Clear and return the reusable formatting scratch buffer. Call [`Self::emit_buffer`] next.
    pub fn buffer(&mut self) -> &mut String {
        self.format.clear();
        assert!(self.format.is_empty());
        self.format
    }

    /// Emit the text currently stored in [`Self::buffer`] with zero copies.
    pub fn emit_buffer(&mut self) -> Result<ControlFlow<()>, Error> {
        (self.emit)(self.format.as_str())
    }
}

/// Emit one scalar, or an Array/Object marker followed by its elements/fields in order.
/// Object field names must be unique. Emit decoded Unicode text and valid
/// decimal number tokens. On `Ok(ControlFlow::Break(()))`, stop emitting events for this
/// read and return `Ok(())`. Return visitor errors to the caller. Readers must
/// keep values logically immutable for the entire collection lifetime. Traversal supports
/// up to 128 levels below the root.
///
/// All Serde Serialize types implement this trait. A loader can also implement
/// it directly on its own record type and lend fields from its input buffer.
/// For existing or foreign row types use [crate::Records::with_reader].
/// Use field names for map keys. The Serde adapter also accepts numbers and
/// booleans as map keys and requires finite floating-point values. A Serde
/// map can lend key and value together with serialize_entry. When a serializer
/// provides a transient key separately, the adapter retains it until the value.
pub trait Record {
    /// Emit custom-selected or custom-formatted text spans for one declared custom FTS index.
    ///
    /// Called during indexing only for index names declared in [`crate::Settings::fts_indexes`],
    /// and during default candidate verification only for the queried custom FTS index.
    /// Stop emitting and return `Ok(())` when `sink.emit` or `sink.emit_buffer` returns
    /// `Ok(ControlFlow::Break(()))`.
    fn read_fts(&self, index: &str, sink: &mut FtsSink<'_>) -> Result<(), Error> {
        let _ = (index, sink);
        Ok(())
    }

    /// Mark a malformed record slice for raw full-text indexing and core decoding.
    fn is_raw_fallback(&self) -> bool {
        false
    }

    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error>;
}

/// Requests the next event or ends this shallow read.
pub type Visitor<'a> = dyn FnMut(Event<'_>) -> Result<ControlFlow<()>, Error> + 'a;

/// A scalar value or a borrowed child. Decimal text retains its source spelling.
#[derive(Clone, Copy)]
pub enum Event<'a> {
    Date(crate::DateKey),
    Time(crate::TimeKey),
    Datetime(crate::DatetimeKey),
    Ip(crate::IpKey),

    Null,
    Bool(bool),
    Number(&'a str),
    Text(&'a str),
    Id(&'a str),
    Url(&'a str),
    Email(&'a str),
    File(&'a str),
    Directory(&'a str),
    Relation { collection: &'a str, id: &'a str },
    Array,
    Object,
    Element(&'a dyn Record),
    Field(&'a str, &'a dyn Record),
}

/// Every domain spelling fits in 64 ASCII bytes, including an out-of-calendar i128.
pub struct DomainText {
    bytes: [u8; 64],
    len: usize,
}

impl std::fmt::Write for DomainText {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let end = self.len + s.len();
        self.bytes
            .get_mut(self.len..end)
            .ok_or(std::fmt::Error)?
            .copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

impl std::ops::Deref for DomainText {
    type Target = str;
    fn deref(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len]).expect("formatted UTF-8")
    }
}

impl<'a> Event<'a> {
    /// An absent target leaves the original string untyped.
    pub fn relation(collection: Option<&'a str>, id: &'a str) -> Self {
        match collection {
            Some(collection) if !collection.is_empty() => Self::Relation { collection, id },
            _ => Self::Text(id),
        }
    }

    /// Borrow the source spelling, including arbitrarily long identifiers and typed strings.
    pub fn text_span(self) -> Option<&'a str> {
        match self {
            Self::Text(s)
            | Self::Number(s)
            | Self::Id(s)
            | Self::Url(s)
            | Self::Email(s)
            | Self::File(s)
            | Self::Directory(s)
            | Self::Relation { id: s, .. } => Some(s),
            _ => None,
        }
    }

    /// Borrow string-like scalar text (plain strings, typed string scalars, and relation IDs).
    pub(crate) fn string_text(self) -> Option<&'a str> {
        match self {
            Self::Text(s)
            | Self::Id(s)
            | Self::Url(s)
            | Self::Email(s)
            | Self::File(s)
            | Self::Directory(s)
            | Self::Relation { id: s, .. } => Some(s),
            _ => None,
        }
    }

    /// Format a native domain event into a stack-backed canonical string.
    pub fn domain_text(self) -> Option<DomainText> {
        use std::fmt::Write;
        let mut text = DomainText {
            bytes: [0; 64],
            len: 0,
        };
        match self {
            Self::Date(v) => write!(text, "{v}"),
            Self::Time(v) => write!(text, "{v}"),
            Self::Datetime(v) => write!(text, "{v}"),
            Self::Ip(v) => write!(text, "{v}"),
            _ => return None,
        }
        .expect("domain spelling fits");
        Some(text)
    }
    pub(crate) fn domain_key(self) -> Option<super::ScalarKey> {
        Some(match self {
            Self::Date(v) => super::ScalarKey::Date(v),
            Self::Time(v) => super::ScalarKey::Time(v),
            Self::Datetime(v) => super::ScalarKey::Datetime(v),
            Self::Ip(v) => super::ScalarKey::Ip(v),
            _ => return None,
        })
    }
}

/// Nested visits can enter caller-provided Serde code. Cap call depth explicitly.
pub(crate) const DEPTH_MAX: usize = 128;
const _: () = assert!(DEPTH_MAX > 0);

pub(crate) fn select(
    record: &dyn Record,
    path: &[PathStep],
    implicit_array: &mut bool,
    emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
) -> Result<(), Error> {
    if path.len() > DEPTH_MAX {
        return Err(Error::DepthLimit);
    }
    let Some((step, rest)) = path.split_first() else {
        return emit(record);
    };
    let mut position = 0u64;
    record.read(&mut |event| {
        match (step, event) {
            (PathStep::Key(key), Event::Field(name, child)) if key == name => {
                select(child, rest, implicit_array, emit)?;
                return Ok(Break(()));
            }
            (PathStep::Key(_), Event::Array) => {
                *implicit_array = true;
                return Ok(Break(()));
            }
            (PathStep::Index(index), Event::Element(child)) => {
                position += 1;
                if position == u64::from(*index) + 1 {
                    select(child, rest, implicit_array, emit)?;
                    return Ok(Break(()));
                }
            }
            (PathStep::Each, Event::Element(child)) => select(child, rest, implicit_array, emit)?,
            (PathStep::Each | PathStep::Index(_), Event::Object) => return Ok(Break(())),
            _ => {}
        }
        Ok(Continue(()))
    })
}

/// Visit text and numeric spellings until the consumer finds a match.
pub(crate) fn any_span(
    record: &dyn Record,
    depth: usize,
    visit: &mut dyn FnMut(&str) -> bool,
) -> Result<bool, Error> {
    if depth > DEPTH_MAX {
        return Err(Error::DepthLimit);
    }
    let mut found = false;
    record.read(&mut |event| {
        match event {
            e if let Some(span) = e.text_span() => found = visit(span),
            e if let Some(text) = e.domain_text() => found = visit(&text),
            Event::Field(_, child) | Event::Element(child)
                if any_span(child, depth + 1, visit)? =>
            {
                found = true;
                return Ok(Break(()));
            }
            _ => {}
        }
        Ok(Continue(()))
    })?;
    Ok(found)
}

#[cfg(test)]
#[path = "record.test.rs"]
pub(crate) mod tests;
