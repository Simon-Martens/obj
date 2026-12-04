//! Shallow value visits. Children are borrowed only for the duration of the callback.
use crate::{Error, PathStep};
use std::ops::ControlFlow::{self, Break, Continue};

/// Reusable zero-allocation sink passed to [`Record::read_fts`].
///
/// `FtsSink` lets loaders feed text into custom named FTS indexes without allocating a
/// `String` per record:
///
/// - Call [`Self::emit`] to borrow an existing `&str` directly with zero copies.
/// - Call [`Self::buffer`] to obtain a cleared reusable `&mut String`, format derived or
///   normalized text into it, and then call [`Self::emit_buffer`].
///
/// Both [`Self::emit`] and [`Self::emit_buffer`] return `Ok(ControlFlow::Break(()))` when
/// the consumer has already matched and needs no further spans; implementations should stop
/// emitting immediately on `Break(())`.
///
/// ```
/// use obj_core::FtsSink;
/// use std::fmt::Write;
/// use std::ops::ControlFlow;
///
/// let mut scratch = String::new();
/// let mut seen = Vec::new();
/// let mut on_span = |span: &str| {
///     seen.push(span.to_owned());
///     Ok(ControlFlow::Continue(()))
/// };
/// let mut sink = FtsSink::new(&mut scratch, &mut on_span);
/// sink.emit("raw-field")?;
/// write!(sink.buffer(), "{}-{}", "prefix", 42).unwrap();
/// sink.emit_buffer()?;
/// assert_eq!(seen, ["raw-field", "prefix-42"]);
/// # Ok::<(), obj_core::Error>(())
/// ```
pub struct FtsSink<'a> {
    format: &'a mut String,
    emit: &'a mut dyn FnMut(&str) -> Result<ControlFlow<()>, Error>,
}

impl<'a> FtsSink<'a> {
    /// Construct a sink backed by a caller-owned reusable `format` buffer and `emit` callback.
    pub fn new(
        format: &'a mut String,
        emit: &'a mut dyn FnMut(&str) -> Result<ControlFlow<()>, Error>,
    ) -> Self {
        Self { format, emit }
    }

    /// Emit a borrowed text slice directly with zero copies.
    ///
    /// Returns `Ok(ControlFlow::Break(()))` when the consumer can stop early (for example,
    /// once a candidate scan has already found a match).
    pub fn emit(&mut self, span: &str) -> Result<ControlFlow<()>, Error> {
        (self.emit)(span)
    }

    /// Clear and return the reusable formatting scratch buffer.
    ///
    /// Write derived or normalized text into the returned `&mut String`, then call
    /// [`Self::emit_buffer`] to emit it without allocating per record.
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

/// Format-independent streaming interface for a record or nested value.
///
/// # Contract
///
/// Implementations of [`Record::read`] must emit either:
/// - a single scalar [`Event`], or
/// - [`Event::Array`] followed by zero or more [`Event::Element`] events in order, or
/// - [`Event::Object`] followed by zero or more [`Event::Field`] events with unique keys.
///
/// Child references passed in [`Event::Element`] and [`Event::Field`] need only live for the
/// duration of the callback invocation. When `emit` returns `Ok(ControlFlow::Break(()))`, stop
/// emitting events for this call and return `Ok(())`. Propagate any `Err` returned by `emit`.
///
/// Emit decoded UTF-8 text and valid decimal number tokens (up to 4,096 significant digits).
/// Traversal supports up to 128 levels below the root ([`Error::DepthLimit`]). Records must
/// remain logically immutable for the lifetime of an in-memory [`Collection`](crate::Collection).
///
/// # Implementations
///
/// - Every `T: serde::Serialize` implements `Record` automatically (map keys may be strings,
///   numbers, or booleans; floating-point values must be finite).
/// - Custom loaders typically implement `Record` directly on a lightweight borrowed view over
///   their parsed file buffer to avoid allocating an intermediate DOM.
/// - For foreign types that cannot implement `Record` directly, wrap a slice with
///   [`Records::with_reader`](crate::Records::with_reader) (and optionally
///   [`Records::with_fts_reader`](crate::Records::with_fts_reader)).
pub trait Record {
    /// Emit custom-selected or custom-formatted text spans for one declared custom FTS index.
    ///
    /// Called during indexing only for index names declared in [`Settings::fts_indexes`](crate::Settings::fts_indexes),
    /// and during candidate verification only for the queried custom FTS index.
    /// Stop emitting and return `Ok(())` when [`FtsSink::emit`] or [`FtsSink::emit_buffer`]
    /// returns `Ok(ControlFlow::Break(()))`.
    ///
    /// The default implementation emits nothing.
    fn read_fts(&self, index: &str, sink: &mut FtsSink<'_>) -> Result<(), Error> {
        let _ = (index, sink);
        Ok(())
    }

    /// Return `true` when this record is a raw-text fallback emitted for a malformed file.
    ///
    /// Used by the file-ingestion engine to route malformed files through raw full-text indexing
    /// and core fallback decoding when [`BuildOptions::index_failed_as_raw_text`](crate::BuildOptions::index_failed_as_raw_text)
    /// is enabled.
    fn is_raw_fallback(&self) -> bool {
        false
    }

    /// Stream this value's scalar event or container header and immediate children into `emit`.
    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error>;
}

/// Callback passed to [`Record::read`]; returns `Continue(())` to request the next event
/// or `Break(())` to stop the current shallow visit early.
pub type Visitor<'a> = dyn FnMut(Event<'_>) -> Result<ControlFlow<()>, Error> + 'a;

/// One scalar value or shallow container/child event emitted by [`Record::read`].
///
/// Borrowed slices (`&'a str`) and child [`Record`] references live only for the single
/// callback invocation. Decimal number tokens retain their exact source spelling.
#[derive(Clone, Copy)]
pub enum Event<'a> {
    /// Proleptic Gregorian calendar date.
    Date(crate::DateKey),
    /// Wall-clock time of day with nanosecond precision.
    Time(crate::TimeKey),
    /// UTC timestamp with nanosecond precision.
    Datetime(crate::DatetimeKey),
    /// IPv4 or IPv6 address.
    Ip(crate::IpKey),

    /// JSON/domain `null` value.
    Null,
    /// Boolean scalar.
    Bool(bool),
    /// Valid decimal number token (exact source spelling, e.g. `"-12.50"` or `"1e6"`).
    Number(&'a str),
    /// Decoded UTF-8 string scalar.
    Text(&'a str),
    /// Record or field identifier string (indexed with identifier semantics).
    Id(&'a str),
    /// Cross-collection reference pointing to record `id` in `collection`.
    Relation {
        /// Name of the referenced target collection.
        collection: &'a str,
        /// Referenced record identifier in `collection`.
        id: &'a str,
    },
    /// Header announcing an array; followed by zero or more [`Event::Element`] events.
    Array,
    /// Header announcing an object; followed by zero or more [`Event::Field`] events.
    Object,
    /// One element of an array, borrowed as a nested [`Record`].
    Element(&'a dyn Record),
    /// One named field `(key, value)` of an object, with `value` borrowed as a nested [`Record`].
    Field(&'a str, &'a dyn Record),
}

/// Stack-allocated canonical ASCII string for native domain events (`Date`, `Time`, `Datetime`,
/// `Ip`).
///
/// Every canonical domain spelling fits within 64 ASCII bytes, avoiding heap allocation when
/// scanning or formatting domain scalars. Dereferences to `&str`.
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

    /// Borrow the source spelling, including arbitrarily long identifiers.
    pub fn text_span(self) -> Option<&'a str> {
        match self {
            Self::Text(s) | Self::Number(s) | Self::Id(s) | Self::Relation { id: s, .. } => Some(s),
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
