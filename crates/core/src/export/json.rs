use super::{JsonExportError, JsonOptions, RelationJsonMode};
use crate::{Error, Event, NumberError, Record};
use std::{
    io::{self, Write},
    ops::ControlFlow::{Break, Continue},
};

/// Validate strict RFC 8259 JSON number grammar without allocating.
pub(crate) fn is_valid_json_number(token: &str) -> bool {
    let bytes = token.as_bytes();
    let mut i = 0;
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    // Integer part: "0" or ([1-9] [0-9]*)
    match bytes.get(i) {
        Some(&b'0') => i += 1,
        Some(b'1'..=b'9') => {
            i += 1;
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
        _ => return false,
    }
    // Optional fraction: "." 1*DIGIT
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    // Optional exponent: ("e" | "E") ["+" | "-"] 1*DIGIT
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    i == bytes.len()
}
/// Write `text` as a quoted, RFC 8259 escaped JSON string using bulk slices for clean spans.
pub(crate) fn write_json_string<W: io::Write>(text: &str, writer: &mut W) -> io::Result<()> {
    writer.write_all(b"\"")?;
    let bytes = text.as_bytes();
    let mut start = 0usize;
    for (idx, &byte) in bytes.iter().enumerate() {
        let escaped: &[u8] = match byte {
            b'"' => b"\\\"",
            b'\\' => b"\\\\",
            0x08 => b"\\b",
            0x0c => b"\\f",
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            b'\t' => b"\\t",
            0x00..=0x1f => {
                if start < idx {
                    writer.write_all(&bytes[start..idx])?;
                }
                write_unicode_control(byte, writer)?;
                start = idx + 1;
                continue;
            }
            _ => continue,
        };
        if start < idx {
            writer.write_all(&bytes[start..idx])?;
        }
        writer.write_all(escaped)?;
        start = idx + 1;
    }
    if start < bytes.len() {
        writer.write_all(&bytes[start..])?;
    }
    writer.write_all(b"\"")
}

fn write_unicode_control<W: io::Write>(byte: u8, writer: &mut W) -> io::Result<()> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    assert!(byte < 0x20);
    let buf = [
        b'\\',
        b'u',
        b'0',
        b'0',
        HEX[(byte >> 4) as usize],
        HEX[(byte & 0x0f) as usize],
    ];
    writer.write_all(&buf)
}
pub(crate) fn write_indent<W: io::Write>(
    writer: &mut W,
    indent: &str,
    level: usize,
) -> io::Result<()> {
    for _ in 0..level {
        writer.write_all(indent.as_bytes())?;
    }
    Ok(())
}
/// Tracks the first event and the number of children already emitted.
enum Container {
    None,
    Scalar,
    Array { count: usize },
    Object { count: usize },
}
fn unexpected_event_msg(state: &Container, event: Event<'_>) -> &'static str {
    match (state, event) {
        (_, Event::Element(_)) => "unexpected element",
        (_, Event::Field(_, _)) => "unexpected field",
        (Container::Array { .. }, _) => "unexpected event inside array",
        (Container::Object { .. }, _) => "unexpected event inside object",
        (Container::Scalar, _) => "unexpected trailing record event",
        (Container::None, _) => "unexpected record event",
    }
}

/// Write compact JSON in the record's original field order.
pub fn write_record_json<W: Write>(
    record: &dyn Record,
    writer: &mut W,
) -> Result<(), JsonExportError> {
    write_record_json_with(record, writer, &JsonOptions::compact())
}
/// Write indented JSON with two spaces per level.
pub fn write_record_json_pretty<W: Write>(
    record: &dyn Record,
    writer: &mut W,
) -> Result<(), JsonExportError> {
    write_record_json_with(record, writer, &JsonOptions::pretty())
}
/// Ensure any pretty indentation string consists solely of RFC 8259 whitespace.
pub(super) fn validate_options(options: &JsonOptions) -> Result<(), JsonExportError> {
    if options
        .style
        .indent()
        .is_some_and(|s| !s.bytes().all(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r')))
    {
        return Err(Error::Reader("JSON indentation must be whitespace".into()).into());
    }
    Ok(())
}

/// Write a single borrowed record using the selected whitespace and relation encoding.
pub fn write_record_json_with<W: Write>(
    record: &dyn Record,
    writer: &mut W,
    options: &JsonOptions,
) -> Result<(), JsonExportError> {
    validate_options(options)?;
    write_record_at(record, writer, options, 0, 0)
}
/// Encode directly to a byte vector.
pub fn record_to_json_vec(record: &dyn Record, options: &JsonOptions) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    write_record_json_with(record, &mut out, options).map_err(|e| match e {
        JsonExportError::Record(e) => e,
        JsonExportError::Io(e) => Error::from(e),
    })?;
    Ok(out)
}
/// Encode directly to UTF-8 text with the requested layout.
pub fn record_to_json_string_with(
    record: &dyn Record,
    options: &JsonOptions,
) -> Result<String, Error> {
    Ok(String::from_utf8(record_to_json_vec(record, options)?).expect("JSON encoder emits UTF-8"))
}
/// Encode compact JSON to a string.
pub fn record_to_json_string(record: &dyn Record) -> Result<String, Error> {
    record_to_json_string_with(record, &JsonOptions::compact())
}
/// Encode pretty JSON to a string.
pub fn record_to_json_string_pretty(record: &dyn Record) -> Result<String, Error> {
    record_to_json_string_with(record, &JsonOptions::pretty())
}
fn newline(w: &mut impl Write, options: &JsonOptions, level: usize) -> io::Result<()> {
    if let Some(indent) = options.style.indent() {
        w.write_all(b"\n")?;
        write_indent(w, indent, level)?;
    }
    Ok(())
}
fn colon(w: &mut impl Write, options: &JsonOptions) -> io::Result<()> {
    w.write_all(if options.style.indent().is_some() {
        b": "
    } else {
        b":"
    })
}
fn write_relation(
    collection: &str,
    id: &str,
    w: &mut impl Write,
    options: &JsonOptions,
    level: usize,
) -> io::Result<()> {
    if options.relations == RelationJsonMode::IdString {
        return write_json_string(id, w);
    }
    w.write_all(b"{")?;
    newline(w, options, level + 1)?;
    w.write_all(br#""collection""#)?;
    colon(w, options)?;
    write_json_string(collection, w)?;
    w.write_all(b",")?;
    newline(w, options, level + 1)?;
    w.write_all(br#""id""#)?;
    colon(w, options)?;
    write_json_string(id, w)?;
    newline(w, options, level)?;
    w.write_all(b"}")
}
fn first(
    event: Event<'_>,
    w: &mut impl Write,
    opts: &JsonOptions,
    level: usize,
) -> Result<Container, JsonExportError> {
    match event {
        Event::Null => w.write_all(b"null")?,
        Event::Bool(b) => w.write_all(if b { b"true" } else { b"false" })?,
        Event::Text(s)
        | Event::Id(s)
        | Event::Url(s)
        | Event::Email(s)
        | Event::File(s)
        | Event::Directory(s) => write_json_string(s, w)?,
        Event::Number(n) => {
            if !is_valid_json_number(n) {
                return Err(Error::Number(NumberError::InvalidToken).into());
            }
            w.write_all(n.as_bytes())?;
        }
        Event::Relation { collection, id } => write_relation(collection, id, w, opts, level)?,
        Event::Array => {
            w.write_all(b"[")?;
            return Ok(Container::Array { count: 0 });
        }
        Event::Object => {
            w.write_all(b"{")?;
            return Ok(Container::Object { count: 0 });
        }
        Event::Element(_) | Event::Field(..) => {
            return Err(Error::Reader(unexpected_event_msg(&Container::None, event).into()).into());
        }
        Event::Date(_) | Event::Time(_) | Event::Datetime(_) | Event::Ip(_) => {
            write_json_string(&event.domain_text().expect("domain event"), w)?
        }
    }
    Ok(Container::Scalar)
}
pub(crate) fn write_record_at(
    record: &dyn Record,
    w: &mut impl Write,
    opts: &JsonOptions,
    depth: usize,
    level: usize,
) -> Result<(), JsonExportError> {
    if depth > crate::model::record::DEPTH_MAX {
        return Err(Error::DepthLimit.into());
    }
    let mut state = Container::None;
    let mut failed = None;
    let read = record.read(&mut |event| {
        let result = (|| -> Result<(), JsonExportError> {
            let (count, key, child) = match (&mut state, event) {
                (Container::None, e) => {
                    state = first(e, w, opts, level)?;
                    return Ok(());
                }
                (Container::Array { count }, Event::Element(child)) => (count, None, child),
                (Container::Object { count }, Event::Field(key, child)) => {
                    (count, Some(key), child)
                }
                _ => return Err(Error::Reader(unexpected_event_msg(&state, event).into()).into()),
            };
            if *count > 0 {
                w.write_all(b",")?;
            }
            newline(w, opts, level + 1)?;
            if let Some(key) = key {
                write_json_string(key, w)?;
                colon(w, opts)?;
            }
            write_record_at(child, w, opts, depth + 1, level + 1)?;
            *count += 1;
            Ok(())
        })();
        if let Err(e) = result {
            failed = Some(e);
            return Ok(Break(()));
        }
        Ok(Continue(()))
    });
    if let Some(e) = failed {
        return Err(e);
    }
    read?;
    let (count, end) = match state {
        Container::None => return Err(Error::Reader("missing record value".into()).into()),
        Container::Scalar => return Ok(()),
        Container::Array { count } => (count, b']'),
        Container::Object { count } => (count, b'}'),
    };
    if count > 0 {
        newline(w, opts, level)?;
    }
    w.write_all(&[end])?;
    Ok(())
}
