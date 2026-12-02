# Task: Direct JSON Export for `Record` and Structured Result Deliveries (`obj-core`)

- **Task ID:** `core-json-export`
- **Target Integration Branch:** `integration/core-json-export`
- **Target Integration Worktree:** `../obj-integration-core-json-export`
- **Base Revision:** `main` (`7c32ea504c`)
- **Format Versions:** Unchanged (`SEG_FORMAT_VERSION = 7`, `MANIFEST_FORMAT_VERSION = 10`)
- **Status:** Detailed implementation blueprint ready for authorization. **Do not start implementing until the user explicitly authorizes it.**
- **Repository rules to follow strictly:**
  - Read `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.
  - Never modify anything in `docs/human/`.
  - Never commit to, merge into, or push to `main` / `master`. Work only in `/home/simon/source/obj-integration-core-json-export` on `integration/core-json-export`.
  - Follow `docs/human/coding_style.md` and `docs/human/TIGER_STYLE.md`: every function `<= 70` lines, every line `<= 100` columns, doc-comment every `struct` and `enum` and every non-obvious invariant, all tests in separate `*.test.rs` files, average at least 2 assertions per function, zero `unsafe` code.

---

## 1. Problem & Motivation

`obj-core` delivers structurally parsed results via borrowed `&dyn Record` callbacks (`FileDelivery::Record` / `FileDelivery::BytesAndRecord` yielding `FileResult<'a, 'b>`, and resident `Collection<'a, R>::execute` yielding `Hit<'a, R>` backed by `Records<'a, R>`). Because `obj-core` is format-agnostic, callers (CLI, TUI, HTTP/IPC servers, library users with XML/Markdown/YAML/CSV/SQLite or typed `JsonLoader` collections) cannot assume raw file bytes are valid or canonically typed JSON.

Today, exporting structured deliveries to JSON has three gaps:

1. **Forced conversion to an owned caller/DOM type:** `obj-core` has no direct `&dyn Record` -> JSON exporter. Callers must first convert delivered records into `Value` (`Value::from_record(record)` — allocating a `BTreeMap` tree, `Vec`s, and owned `String`s and reordering object keys alphabetically) or into a caller-defined Rust type, then serialize via `serde_json`.
2. **Numeric precision loss through Serde:** `SerializableValue` converts `Literal::Number` through `i64`/`u64`/`i128`/`u128`/`f64`/string fallback so it works with any Serde serializer, which can drop trailing decimal zeroes (`1.20` -> `1.2`) or convert huge decimals (`1e500`) into JSON strings.
3. **No core streaming delivery primitives:** Every client has to reimplement JSON array / NDJSON framing, hit-envelope serialization, handle-to-JSON loading, and `io::Error` propagation (such as preserving `io::ErrorKind::BrokenPipe`).

**Goal:** Add a zero-DOM, zero-`serde_json`-dependency `export` module in `obj-core` so any delivered `&dyn Record`, `FileResult`, `RawFallbackResult`, `FileCollection` handle, `FileIndex` query, or resident `Collection` query can be streamed directly to RFC 8259 JSON without converting to `Value` or any caller type.

---

## 2. Hard Invariants & Common Pitfalls (Read Before Writing Any Code)

The implementing agent MUST obey every item below without exception:

1. **ZERO `serde_json` dependency in `obj-core` outside `json-helpers` and `[dev-dependencies]`.**
   - Do **not** edit `crates/core/Cargo.toml` dependencies or features.
   - All JSON encoding in `crates/core/src/export/` MUST be written in plain safe Rust using `std::io::Write` (and `serde` only in `export/serde.rs`).
2. **NEVER call `Value::from_record` inside `crates/core/src/export/` or any `export_json` / `write_handle_json` / `SerializableRecord` implementation.**
   - Every export path MUST stream directly from `Record::read(...)` into `writer` (or `serde::Serializer`) in a single pass.
   - Object keys MUST be emitted in the exact order emitted by `Record::read(...)` (NOT sorted into a `BTreeMap`).
3. **NEVER add an `R: Record` bound to `Collection<'a, R>::export_json`.**
   - Look at `crates/core/src/ingestion/direct.rs`: `Collection<'a, R>` supports foreign row types via `Records::with_reader(&rows, &reader)` where `R` does NOT implement `Record`.
   - Always obtain the record view via `let row = self.records.view(hit.ordinal as usize);` and pass `&row` (`impl Record`) to `JsonStreamWriter::write_record(&row)`.
4. **ALWAYS validate `Event::Number(token)` before writing raw bytes.**
   - A buggy custom `Record` implementation might emit `Event::Number("NaN")`, `Event::Number("+1")`, `Event::Number("01")`, or `Event::Number("1,2")`.
   - Validate strict RFC 8259 JSON number grammar with `is_valid_json_number(token)` before calling `writer.write_all(token.as_bytes())`. Reject invalid tokens with `JsonExportError::Record(Error::Number(NumberError::InvalidToken))`.
5. **ALWAYS enforce `crate::model::record::DEPTH_MAX` (`128`).**
   - Both `write_record_at` and `SerializableRecordAt` MUST check `if depth > crate::model::record::DEPTH_MAX { return Err(Error::DepthLimit); }` before descending.
6. **ALWAYS short-circuit `Record::read` immediately on the first error.**
   - Inside `record.read(&mut |event| { ... })`, if writing to `writer` fails with `io::Error` (e.g., `BrokenPipe`) or validation fails, store the `JsonExportError` in a local `Option<JsonExportError>` and immediately return `Ok(ControlFlow::Break(()))` so no further sibling or child callbacks run.
   - Check the stored `Option<JsonExportError>` before returning `record.read`'s result, so an `io::Error` is never lost or converted into `Error::Storage`.
7. **ALWAYS preserve `io::Error` (especially `io::ErrorKind::BrokenPipe`) in `JsonExportError::Io`.**
   - Never pass an `io::Error` through `Error::from(io_err)` (which stringifies it into `Error::Storage`).
8. **ALWAYS handle `hit.is_raw_fallback` in `FileCollection::write_handle_json`.**
   - Mirror `FileCollection::load_value` (`crates/core/src/query/files.rs:170-172`): when `hit.is_raw_fallback` is true, stream `&crate::helpers::RawTextRecord::fallback(&bytes)` directly through `write_record_json_with`.
9. **ALWAYS preserve `--no-default-features` compilation.**
   - Gate all `FileResult`, `RawFallbackResult`, `FileCollection`, `FileIndex`, `RecordHandle`, `FileDelivery`, `FileQuerySummary`, and `FailureKind` code strictly behind `#[cfg(feature = "file-ingestion")]`.
   - Core record export (`write_record_json*`, `record_to_json_*`, `SerializableRecord`, `JsonStreamWriter::write_record`, `Collection::export_json`) MUST compile and pass tests under `--no-default-features`.
10. **NEVER alter `SEG_FORMAT_VERSION` (`7`), `MANIFEST_FORMAT_VERSION` (`10`), or any existing storage/index format.**
11. **Do NOT remove `Value`, `Value::from_record`, or `SerializableValue`.**

---

## 3. Exact Module Layout & Public API Surface

### New Files
1. `crates/core/src/export/mod.rs` — module root, public options/error types, and re-exports.
2. `crates/core/src/export/json.rs` — RFC 8259 streaming single-record JSON encoder (`&dyn Record` -> `io::Write` / `String` / `Vec<u8>`).
3. `crates/core/src/export/serde.rs` — zero-DOM `SerializableRecord<'a>(&'a dyn Record)` implementing `serde::Serialize`.
4. `crates/core/src/export/delivery.rs` — `JsonStreamFormat`, `JsonExportOptions`, `JsonStreamWriter<W>`, `FieldMatch` direct JSON writer, and `Collection::export_json*`.
5. `crates/core/src/export/json.test.rs` — comprehensive unit & integration tests (attached via `#[cfg(test)] #[path = "json.test.rs"] mod tests;` in `crates/core/src/export/mod.rs`).

### Modified Files
1. `crates/core/src/lib.rs` — add `pub mod export;` and top-level re-exports:
   ```rust
   pub use export::{
       JsonExportError, JsonExportOptions, JsonOptions, JsonStreamFormat, JsonStreamWriter,
       JsonStyle, RelationJsonMode, SerializableRecord, record_to_json_string,
       record_to_json_string_pretty, record_to_json_string_with, record_to_json_vec,
       write_record_json, write_record_json_pretty, write_record_json_with,
   };
   #[cfg(feature = "file-ingestion")]
   pub use export::{write_file_result_json, write_raw_fallback_result_json};
   ```
2. `crates/core/src/model/literal.rs` — change `fn serialize_number` visibility from private to `pub(crate) fn serialize_number` (line 91) and re-export `pub(crate) use literal::serialize_number;` in `crates/core/src/model/mod.rs`.
3. `crates/core/src/ingestion/files/delivery.rs` — add `FileResult::{write_record_json, record_to_json_string, serializable_record}`.
4. `crates/core/src/query/files.rs` — add `FileCollection::{write_handle_json, load_json_string, export_json}`.
5. `crates/core/src/query/relation.rs` — add `FileIndex::export_json`.
6. `crates/loader-json/src/index.test.rs` — add end-to-end `JsonLoader` + `FileIndex::export_json` / `FileCollection::write_handle_json` tests (including typed `Date`/`Datetime`/`Ip`/`Id`/`Relation` fields and relation queries).

---

## 4. Detailed Implementation Specification

### 4.1 `crates/core/src/export/mod.rs`

Define the shared option/error types here and re-export the submodules cleanly:

```rust
//! Direct zero-DOM JSON export for borrowed [`Record`]s and structured query deliveries.
//!
//! Writes RFC 8259 JSON directly from [`Record::read`] callbacks without materializing an
//! intermediate [`Value`](crate::Value) or depending on `serde_json`.

mod delivery;
mod json;
mod serde;

use std::{error, fmt, io};

pub use delivery::{JsonExportOptions, JsonStreamFormat, JsonStreamWriter};
#[cfg(feature = "file-ingestion")]
pub use delivery::{write_file_result_json, write_raw_fallback_result_json};
pub use json::{
    record_to_json_string, record_to_json_string_pretty, record_to_json_string_with,
    record_to_json_vec, write_record_json, write_record_json_pretty, write_record_json_with,
};
pub use serde::SerializableRecord;

/// Whitespace layout for JSON export.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum JsonStyle {
    /// Single-line compact JSON with no insignificant whitespace.
    #[default]
    Compact,
    /// Multi-line indented JSON using `indent` per nesting level.
    Pretty { indent: &'static str },
}

impl JsonStyle {
    /// Default two-space pretty indentation matching `serde_json::to_writer_pretty`.
    pub const fn pretty() -> Self {
        Self::Pretty { indent: "  " }
    }

    pub(crate) const fn indent(self) -> Option<&'static str> {
        match self {
            Self::Compact => None,
            Self::Pretty { indent } => Some(indent),
        }
    }
}

/// How [`Event::Relation`](crate::Event::Relation) scalars are encoded in JSON.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RelationJsonMode {
    /// Emit `{"collection":"...","id":"..."}` (matches [`SerializableValue`](crate::SerializableValue)).
    #[default]
    Object,
    /// Emit only the target identifier as a JSON string `"..."`.
    IdString,
}

/// Configuration for direct [`Record`](crate::Record) JSON encoding.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct JsonOptions {
    pub style: JsonStyle,
    pub relations: RelationJsonMode,
}

impl JsonOptions {
    /// Compact RFC 8259 JSON with object-encoded relations.
    pub const fn compact() -> Self {
        Self {
            style: JsonStyle::Compact,
            relations: RelationJsonMode::Object,
        }
    }

    /// Two-space indented RFC 8259 JSON with object-encoded relations.
    pub const fn pretty() -> Self {
        Self {
            style: JsonStyle::pretty(),
            relations: RelationJsonMode::Object,
        }
    }
}

/// Failure writing a structured record or delivery stream as JSON.
#[derive(Debug)]
pub enum JsonExportError {
    /// Output writer I/O error (preserves `io::ErrorKind`, such as `BrokenPipe`).
    Io(io::Error),
    /// Record traversal, nesting depth, or number-token validation error from `obj-core`.
    Record(crate::Error),
}

impl From<io::Error> for JsonExportError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<crate::Error> for JsonExportError {
    fn from(error: crate::Error) -> Self {
        Self::Record(error)
    }
}

impl fmt::Display for JsonExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(f),
            Self::Record(err) => err.fmt(f),
        }
    }
}

impl error::Error for JsonExportError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Record(err) => Some(err),
        }
    }
}

#[cfg(test)]
#[path = "json.test.rs"]
mod tests;
```

---

### 4.2 `crates/core/src/export/json.rs`

#### Public Functions (Exact Signatures)
- `pub fn write_record_json<W: io::Write>(record: &dyn Record, writer: &mut W) -> Result<(), JsonExportError>`
  - Calls `write_record_json_with(record, writer, &JsonOptions::compact())`.
- `pub fn write_record_json_pretty<W: io::Write>(record: &dyn Record, writer: &mut W) -> Result<(), JsonExportError>`
  - Calls `write_record_json_with(record, writer, &JsonOptions::pretty())`.
- `pub fn write_record_json_with<W: io::Write>(record: &dyn Record, writer: &mut W, options: &JsonOptions) -> Result<(), JsonExportError>`
  - Calls `write_record_at(record, writer, options, 0, 0)`.
- `pub fn record_to_json_vec(record: &dyn Record, options: &JsonOptions) -> Result<Vec<u8>, Error>`
  - Allocates `let mut out = Vec::new();`, calls `write_record_json_with(record, &mut out, options)`, maps `JsonExportError::Record(e) => Err(e)` and `JsonExportError::Io(e) => Err(Error::from(e))` (in-memory `Vec<u8>` write is infallible).
- `pub fn record_to_json_string_with(record: &dyn Record, options: &JsonOptions) -> Result<String, Error>`
  - Calls `record_to_json_vec(record, options)` then `String::from_utf8(bytes).expect("JSON encoder emits valid UTF-8")`.
- `pub fn record_to_json_string(record: &dyn Record) -> Result<String, Error>`
  - Calls `record_to_json_string_with(record, &JsonOptions::compact())`.
- `pub fn record_to_json_string_pretty(record: &dyn Record) -> Result<String, Error>`
  - Calls `record_to_json_string_with(record, &JsonOptions::pretty())`.

#### Internal Helpers (All `pub(crate)` where reused by `delivery.rs`)

1. **`is_valid_json_number(token: &str) -> bool`** (RFC 8259 §6, zero allocations):
   ```rust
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
   ```
   - Double-check edge cases:
     - `""` -> `false`
     - `"-"` -> `false`
     - `"0"` -> `true`, `"-0"` -> `true`, `"0.0"` -> `true`, `"-0.5e-10"` -> `true`, `"1e500"` -> `true`, `"1.20"` -> `true`
     - `"00"`, `"01"`, `"-01"`, `"+1"`, `".5"`, `"1."`, `"1e"`, `"1e+"`, `"NaN"`, `"Infinity"`, `"1 "` -> `false`.

2. **`write_json_string<W: io::Write>(text: &str, writer: &mut W) -> io::Result<()>`** (chunked fast path):
   ```rust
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
   ```
   - Notice: zero heap allocations, bulk `write_all` on clean UTF-8 chunks, `0x00..=0x1f` uses exact 6-byte stack buffer.

3. **`write_indent<W: io::Write>(writer: &mut W, indent: &str, level: usize) -> io::Result<()>`**:
   ```rust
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
   ```

4. **`write_record_at<W: io::Write>(record: &dyn Record, writer: &mut W, options: &JsonOptions, depth: usize, indent_level: usize) -> Result<(), JsonExportError>`**:
   - **Why both `depth` and `indent_level`?**
     - `depth` tracks logical `Record` nesting depth (starts at `0` for the root of a record, bounded strictly by `crate::model::record::DEPTH_MAX` = `128`).
     - `indent_level` tracks visual pretty-print indentation level (starts at `0` for standalone record export, starts at `1` when `JsonStreamWriter` writes a record inside a pretty JSON array `[\n  {...}\n]`, or `2` when writing `"data"` inside a pretty hit envelope inside a pretty JSON array!).
     - Separating `depth` from `indent_level` guarantees that a record at max legal nesting depth `128` still exports cleanly inside a pretty array or envelope without false `DepthLimit` errors!
   - **Exact state machine inside `write_record_at`:**
     ```rust
     enum Container {
         None,
         Scalar,
         Array { count: usize },
         Object { count: usize },
     }
     ```
     - First check:
       ```rust
       if depth > crate::model::record::DEPTH_MAX {
           return Err(JsonExportError::Record(Error::DepthLimit));
       }
       ```
     - Maintain `let mut state = Container::None;` and `let mut failed: Option<JsonExportError> = None;`.
     - Inside `let read_res = record.read(&mut |event| { ... });`:
       - Match `(&mut state, event)`:
         - `(Container::None, Event::Null)` => write `b"null"`, set `state = Container::Scalar`.
         - `(Container::None, Event::Bool(b))` => write `if b { b"true" } else { b"false" }`, set `state = Container::Scalar`.
         - `(Container::None, Event::Number(n))` =>
           - If `!is_valid_json_number(n)`: store `failed = Some(JsonExportError::Record(Error::Number(NumberError::InvalidToken)))`; return `Ok(Break(()))`.
           - Else write `n.as_bytes()`, set `state = Container::Scalar`.
         - `(Container::None, Event::Text(s) | Event::Id(s))` => `write_json_string(s, writer)`, set `state = Container::Scalar`.
         - `(Container::None, e @ (Event::Date(_) | Event::Time(_) | Event::Datetime(_) | Event::Ip(_)))` =>
           - `let text = e.domain_text().expect("domain event");`
           - Write `b"\""`, `text.as_bytes()`, `b"\""` (all domain spellings are pure safe ASCII with no quotes/backslashes/controls!), set `state = Container::Scalar`.
         - `(Container::None, Event::Relation { collection, id })` =>
           - Call `write_relation(collection, id, writer, options, indent_level)`, set `state = Container::Scalar`.
         - `(Container::None, Event::Array)` => write `b"["`, set `state = Container::Array { count: 0 }`.
         - `(Container::None, Event::Object)` => write `b"{"`, set `state = Container::Object { count: 0 }`.
         - `(Container::Array { count }, Event::Element(child))` =>
           - If `*count > 0`, write `b","`.
           - If `let Some(indent) = options.style.indent()`: write `b"\n"`, `write_indent(writer, indent, indent_level + 1)`.
           - Call `write_record_at(child, writer, options, depth + 1, indent_level + 1)`.
           - `*count += 1`.
         - `(Container::Object { count }, Event::Field(key, child))` =>
           - If `*count > 0`, write `b","`.
           - If `let Some(indent) = options.style.indent()`: write `b"\n"`, `write_indent(writer, indent, indent_level + 1)`.
           - `write_json_string(key, writer)`.
           - Write `if options.style.indent().is_some() { b": " } else { b":" }`.
           - Call `write_record_at(child, writer, options, depth + 1, indent_level + 1)`.
           - `*count += 1`.
         - Any other combination:
           - Store `failed = Some(JsonExportError::Record(Error::Reader(unexpected_event_msg(&state, event).into())))` and return `Ok(Break(()))`, where:
             ```rust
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
             ```
       - Whenever any `write_*` call returns `Err(err)`, store `failed = Some(err.into())` and return `Ok(Break(()))`.
     - After `record.read` returns:
       - If `let Some(err) = failed { return Err(err); }`
       - `read_res?;` (propagates `Error` from the loader/reader)
       - Close container:
         - `Container::None` => `return Err(JsonExportError::Record(Error::Reader("missing record value".into())));`
         - `Container::Scalar` => `Ok(())`
         - `Container::Array { count }` =>
           - If `count > 0`, if `let Some(indent) = options.style.indent()` { write `b"\n"`; `write_indent(writer, indent, indent_level)?;` }
           - `writer.write_all(b"]")?; Ok(())`
         - `Container::Object { count }` =>
           - If `count > 0`, if `let Some(indent) = options.style.indent()` { write `b"\n"`; `write_indent(writer, indent, indent_level)?;` }
           - `writer.write_all(b"}")?; Ok(())`
   - **Exact `write_relation` helper:**
     - `RelationJsonMode::IdString`: `write_json_string(id, writer)?;`
     - `RelationJsonMode::Object`:
       - Compact:
         - `writer.write_all(b"{\"collection\":")?;`
         - `write_json_string(collection, writer)?;`
         - `writer.write_all(b",\"id\":")?;`
         - `write_json_string(id, writer)?;`
         - `writer.write_all(b"}")?;`
       - Pretty (`indent`):
         - `writer.write_all(b"{\n")?;`
         - `write_indent(writer, indent, indent_level + 1)?;`
         - `writer.write_all(b"\"collection\": ")?;`
         - `write_json_string(collection, writer)?;`
         - `writer.write_all(b",\n")?;`
         - `write_indent(writer, indent, indent_level + 1)?;`
         - `writer.write_all(b"\"id\": ")?;`
         - `write_json_string(id, writer)?;`
         - `writer.write_all(b"\n")?;`
         - `write_indent(writer, indent, indent_level)?;`
         - `writer.write_all(b"}")?;`
   - Split helpers cleanly so every function in `export/json.rs` is well under 70 lines!

---

### 4.3 `crates/core/src/export/serde.rs`

Implement zero-DOM `SerializableRecord<'a>(&'a dyn Record)`:

```rust
//! Direct zero-DOM `serde::Serialize` adapter for borrowed [`Record`]s.

use std::ops::ControlFlow::{Break, Continue};

use serde::ser::{Error as SerError, Serialize, SerializeMap, SerializeSeq, Serializer};

use crate::{Error, Event, Record, model};

/// Borrowed `serde::Serialize` adapter streaming a [`Record`] without materializing a [`Value`](crate::Value).
///
/// Mirrors [`SerializableValue`](crate::SerializableValue) scalar and relation encoding while
/// preserving source field order and avoiding intermediate DOM allocations.
#[derive(Clone, Copy)]
pub struct SerializableRecord<'a>(pub &'a dyn Record);

impl Serialize for SerializableRecord<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SerializableRecordAt {
            record: self.0,
            depth: 0,
        }
        .serialize(serializer)
    }
}

/// Depth-tracked internal serializer so nested records respect `DEPTH_MAX`.
struct SerializableRecordAt<'a> {
    record: &'a dyn Record,
    depth: usize,
}

enum SerState<S: Serializer> {
    Init(S),
    Seq(S::SerializeSeq),
    Map(S::SerializeMap),
    Done(Result<S::Ok, S::Error>),
    /// Transient placeholder while moving `Serializer` out of `Init`.
    Transition,
}
```

Exact serialization rules in `impl Serialize for SerializableRecordAt<'_>`:
1. If `self.depth > model::record::DEPTH_MAX`, return `Err(S::Error::custom(Error::DepthLimit))`.
2. Initialize `let mut state = SerState::Init(serializer);` and `let mut record_err: Option<Error> = None;`.
3. Call `self.record.read(&mut |event| { ... })`:
   - In `SerState::Init`: replace `state` with `SerState::Transition` via `std::mem::replace`, extract `ser`, and match `event`:
     - `Event::Null` => `state = SerState::Done(ser.serialize_unit());`
     - `Event::Bool(v)` => `state = SerState::Done(ser.serialize_bool(v));`
     - `Event::Number(n)` => `state = SerState::Done(model::serialize_number(n, ser));`
     - `Event::Text(s) | Event::Id(s)` => `state = SerState::Done(ser.serialize_str(s));`
     - `e @ (Event::Date(_) | Event::Time(_) | Event::Datetime(_) | Event::Ip(_))` => `let text = e.domain_text().expect("domain event"); state = SerState::Done(ser.serialize_str(&text));`
     - `Event::Relation { collection, id }` => serialize 2-entry map (`"collection"`, `"id"`), set `state = SerState::Done(res)`.
     - `Event::Array` => `match ser.serialize_seq(None) { Ok(seq) => state = SerState::Seq(seq), Err(err) => { state = SerState::Done(Err(err)); return Ok(Break(())); } }`
     - `Event::Object` => `match ser.serialize_map(None) { Ok(map) => state = SerState::Map(map), Err(err) => { state = SerState::Done(Err(err)); return Ok(Break(())); } }`
     - `Event::Element(_)` => `record_err = Some(Error::Reader("unexpected element".into())); return Ok(Break(()));`
     - `Event::Field(_, _)` => `record_err = Some(Error::Reader("unexpected field".into())); return Ok(Break(()));`
   - In `SerState::Seq(seq)`:
     - `Event::Element(child)` => `if let Err(err) = seq.serialize_element(&SerializableRecordAt { record: child, depth: self.depth + 1 }) { state = SerState::Done(Err(err)); return Ok(Break(())); }`
     - Other event => `record_err = Some(Error::Reader("unexpected event inside array".into())); return Ok(Break(()));`
   - In `SerState::Map(map)`:
     - `Event::Field(key, child)` => `if let Err(err) = map.serialize_entry(key, &SerializableRecordAt { record: child, depth: self.depth + 1 }) { state = SerState::Done(Err(err)); return Ok(Break(())); }`
     - Other event => `record_err = Some(Error::Reader("unexpected event inside object".into())); return Ok(Break(()));`
   - In `SerState::Done(_)`:
     - Any extra event => `record_err = Some(Error::Reader("unexpected trailing record event".into())); return Ok(Break(()));`
4. After `self.record.read(...)`:
   - If `let Some(err) = record_err { return Err(S::Error::custom(err)); }`
   - If `let Err(err) = read_res { return Err(S::Error::custom(err)); }`
   - Match `state`:
     - `SerState::Done(res)` => `res`
     - `SerState::Seq(seq)` => `seq.end()`
     - `SerState::Map(map)` => `map.end()`
     - `SerState::Init(_) | SerState::Transition` => `Err(S::Error::custom(Error::Reader("missing record value".into())))`

---

### 4.4 `crates/core/src/export/delivery.rs`

#### Exact Public Types

```rust
/// Framing format for multi-record JSON export streams.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum JsonStreamFormat {
    /// Single compact RFC 8259 JSON array (`[r1,r2,...]`, or `[]` when empty).
    #[default]
    JsonArray,
    /// Single two-space pretty-printed RFC 8259 JSON array (`[\n  ...\n]\n`, or `[]\n`).
    JsonArrayPretty,
    /// Newline-delimited compact JSON (one item + `\n` per record; empty stream writes 0 bytes).
    Ndjson,
}

/// Options for high-level query-to-JSON export methods on collections and indexes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct JsonExportOptions {
    pub format: JsonStreamFormat,
    pub relations: RelationJsonMode,
    /// When true, wrap each file hit in a metadata envelope (`collection`, `id`, `ordinal`,
    /// `path`, `byte_start`, `byte_end`, `size`, `modified_ms`, `data`, optional `matches`).
    /// When false, emit each structured record payload directly.
    pub include_metadata: bool,
    /// Optional match evidence options. When `Some`, evidence is computed and included in
    /// hit envelopes (and forces metadata envelope output on file exports).
    pub evidence: Option<crate::EvidenceOptions>,
}
```

#### Exact `JsonStreamWriter<W: io::Write>` API & Exact Wire Format

```rust
/// Stateful streaming writer emitting a sequence of structured records or file hits as JSON.
///
/// Designed to be driven directly inside [`Collection::execute`](crate::Collection::execute),
/// [`FileCollection::execute`](crate::FileCollection::execute), or
/// [`FileIndex::execute`](crate::FileIndex::execute) callbacks without buffering hits or
/// converting records into [`Value`](crate::Value).
pub struct JsonStreamWriter<W: io::Write> {
    writer: W,
    format: JsonStreamFormat,
    relations: RelationJsonMode,
    count: u64,
    started: bool,
}
```

Methods:
1. `pub fn new(writer: W, format: JsonStreamFormat, relations: RelationJsonMode) -> Self`
   - `count: 0`, `started: false`.
2. `pub fn count(&self) -> u64 { self.count }`
3. Internal item framing (`begin_item(&mut self) -> io::Result<()>` and `end_item(&mut self) -> io::Result<()>`):
   - `JsonStreamFormat::JsonArray`:
     - `begin_item`: if `!self.started` { write `b"["`; `self.started = true;` } else { write `b","`; }
     - `end_item`: no-op.
     - `finish`: if `!self.started` { write `b"[]"`; } else { write `b"]"`; }
   - `JsonStreamFormat::JsonArrayPretty`:
     - `begin_item`: if `!self.started` { write `b"[\n  "`; `self.started = true;` } else { write `b",\n  "`; }
     - `end_item`: no-op.
     - `finish`: if `!self.started` { write `b"[]\n"`; } else { write `b"\n]\n"`; }
   - `JsonStreamFormat::Ndjson`:
     - `begin_item`: no-op.
     - `end_item`: write `b"\n"`.
     - `finish`: no-op (0 items -> 0 bytes).
   - Item `JsonOptions` and base `indent_level`:
     - `JsonArray` / `Ndjson`: `JsonOptions { style: JsonStyle::Compact, relations: self.relations }`, `indent_level = 0`.
     - `JsonArrayPretty`: `JsonOptions { style: JsonStyle::pretty(), relations: self.relations }`, `indent_level = 1`.
4. `pub fn write_record(&mut self, record: &dyn Record) -> Result<(), JsonExportError>`:
   - `self.begin_item()?;`
   - `write_record_at(record, &mut self.writer, &self.item_options(), 0, self.item_indent())?;`
   - `self.end_item()?;`
   - `self.count += 1;`
   - `Ok(())`
5. `pub fn finish(mut self) -> Result<W, JsonExportError>`:
   - Closes array per rules above and returns `Ok(self.writer)`.
6. **`#[cfg(feature = "file-ingestion")]` `pub fn write_file_result(&mut self, collection: Option<&str>, result: &FileResult<'_, '_>, include_metadata: bool) -> Result<(), JsonExportError>`**:
   - If `!include_metadata`:
     - `let record = result.record.ok_or_else(|| Error::Reader("file result has no decoded record".into()))?;`
     - `return self.write_record(record);`
   - If `include_metadata`:
     - `self.begin_item()?;`
     - Write a JSON object at `self.item_indent()` with exact field order:
       1. `"collection"`: `<string>` — **only if `collection.is_some()`**
       2. `"id"`: `<string>` (`result.hit.id`)
       3. `"ordinal"`: `<u64>` (`result.hit.ordinal`)
       4. `"path"`: `<string>` (`&result.hit.path.to_string_lossy()`)
       5. `"byte_start"`: `<u64>` (`result.hit.range.start`)
       6. `"byte_end"`: `<u64>` (`result.hit.range.end`)
       7. `"size"`: `<u64>` (`result.hit.version.len`)
       8. `"modified_ms"`: `<u128>` (`result.hit.version.modified.duration_since(UNIX_EPOCH).map_or(0u128, |d| d.as_millis())`)
       9. `"data"`: streamed directly via `write_record_at(record, &mut self.writer, &opts, 0, base_indent + 1)` — **only if `let Some(record) = result.record`**
       10. `"raw"`: `write_json_string(&String::from_utf8_lossy(bytes), ...)` — **only if `result.record.is_none()` AND `let Some(bytes) = result.payload`**
       11. `"matches"`: JSON array of `FieldMatch` objects — **only if `let Some(ev) = &result.evidence`**
       12. `"matches_truncated"`: `true`/`false` (`ev.truncated`) — **only if `let Some(ev) = &result.evidence`**
     - `self.end_item()?;`
     - `self.count += 1;`
7. **`#[cfg(feature = "file-ingestion")]` `pub fn write_raw_fallback_result(&mut self, collection: Option<&str>, result: &RawFallbackResult<'_, '_>) -> Result<(), JsonExportError>`**:
   - `self.begin_item()?;`
   - Write a JSON object at `self.item_indent()` with exact field order:
     1. `"collection"` (if `Some`)
     2. `"id"`
     3. `"ordinal"`
     4. `"path"`
     5. `"byte_start"`
     6. `"byte_end"`
     7. `"size"`
     8. `"modified_ms"`
     9. `"raw"` (UTF-8 lossy string, only if `result.payload.is_some()`)
     10. `"error"` (only if `result.error.is_some()`)
     11. `"failure_kind"` (only if `let Some(kind) = result.failure_kind`, using exact strings: `FailureKind::Open => "open"`, `Read => "read"`, `Parse => "parse"`, `Schema => "schema"`, `InvalidRange => "invalid_range"`)
     12. `"matches"` and `"matches_truncated"` (only if `result.evidence.is_some()`)
   - `self.end_item()?;`
   - `self.count += 1;`
8. **Exact `write_matches` helper (matching `FieldMatch` Serde schema 100%):**
   - For each `m: &crate::FieldMatch`:
     - `"target"`: `write_json_string(&m.target.to_string(), ...)`
     - `"term_index"`: `m.term_index`
     - `"kind"`: `MatchKind::Fts => "fts"`, `Regex => "regex"`, `Predicate => "predicate"`, `Modifier => "modifier"`
     - `"value"`: `null` if `None`, else `write_json_string(v, ...)`
     - `"value_start"`: integer, **omitted when `m.value_start == 0`** (matches `#[serde(default, skip_serializing_if = "is_zero")]`)
     - `"spans"`: JSON array of `{"start": s.start, "end": s.end}` objects
   - Also expose public single-hit envelope writers (calling the exact same internal `write_file_result_at` / `write_raw_fallback_result_at` with `indent_level = 0`):
     - `#[cfg(feature = "file-ingestion")] pub fn write_file_result_json<W: io::Write>(collection: Option<&str>, result: &FileResult<'_, '_>, writer: &mut W, options: &JsonOptions) -> Result<(), JsonExportError>`
     - `#[cfg(feature = "file-ingestion")] pub fn write_raw_fallback_result_json<W: io::Write>(collection: Option<&str>, result: &RawFallbackResult<'_, '_>, writer: &mut W, options: &JsonOptions) -> Result<(), JsonExportError>`

#### Exact High-Level Collection & Delivery Methods

1. **On `Collection<'a, R>` (`crates/core/src/export/delivery.rs`, always compiled):**
   ```rust
   impl<'a, R> crate::Collection<'a, R> {
       /// Execute `query` and stream every matching record directly as JSON without
       /// materializing [`Value`](crate::Value).
       pub fn export_json<W: io::Write>(
           &self,
           query: &crate::Query,
           options: &JsonExportOptions,
           writer: &mut W,
       ) -> Result<crate::QuerySummary, crate::ExecuteError<JsonExportError>> {
           self.export_json_cancellable(query, options, &crate::CancelToken::none(), writer)
       }

       /// Execute `query` with cooperative cancellation and stream matching records as JSON.
       pub fn export_json_cancellable<W: io::Write>(
           &self,
           query: &crate::Query,
           options: &JsonExportOptions,
           cancel: &crate::CancelToken,
           writer: &mut W,
       ) -> Result<crate::QuerySummary, crate::ExecuteError<JsonExportError>> {
           let mut stream = JsonStreamWriter::new(writer, options.format, options.relations);
           let summary = self.execute_cancellable(query, cancel, |hit| {
               let row = self.records.view(hit.ordinal as usize);
               stream.write_record(&row)
           })?;
           stream.finish().map_err(crate::ExecuteError::Callback)?;
           Ok(summary)
       }
   }
   ```
   - Notice: if `execute_cancellable` fails (query error, cancel, or callback I/O error), `stream.finish()` is NOT called.

2. **On `FileResult<'a, 'b>` (`crates/core/src/ingestion/files/delivery.rs`):**
   ```rust
   impl<'a, 'b> FileResult<'a, 'b> {
       /// Stream this hit's decoded [`Record`] directly as RFC 8259 JSON without allocating a [`Value`](crate::Value).
       pub fn write_record_json<W: std::io::Write>(
           &self,
           writer: &mut W,
           options: &crate::JsonOptions,
       ) -> Result<(), crate::JsonExportError> {
           let record = self
               .record
               .ok_or_else(|| Error::Reader("file result has no decoded record".into()))?;
           crate::write_record_json_with(record, writer, options)
       }

       /// Encode this hit's decoded [`Record`] directly to a JSON `String`.
       pub fn record_to_json_string(&self, options: &crate::JsonOptions) -> Result<String, Error> {
           let record = self
               .record
               .ok_or_else(|| Error::Reader("file result has no decoded record".into()))?;
           crate::record_to_json_string_with(record, options)
       }

       /// Borrow this hit's decoded [`Record`] as a zero-DOM `serde::Serialize` adapter.
       pub fn serializable_record(&self) -> Option<crate::SerializableRecord<'b>> {
           self.record.map(crate::SerializableRecord)
       }
   }
   ```

3. **On `FileCollection<L>` (`crates/core/src/query/files.rs`, right after `load_value`):**
   ```rust
   /// Read and decode one live record by [`RecordHandle`] and stream it directly to JSON
   /// without materializing a [`Value`].
   ///
   /// Enforces `FileVersion` stability for on-disk files and handles raw fallback records.
   pub async fn write_handle_json<W: std::io::Write>(
       &self,
       handle: RecordHandle,
       writer: &mut W,
       options: &crate::JsonOptions,
   ) -> Result<(), crate::JsonExportError> {
       let (ordinal, bytes) = self.catalog.read_handle_bytes(handle).await?;
       let hit = self.catalog.hit(ordinal);
       if hit.is_raw_fallback {
           return crate::write_record_json_with(
               &crate::helpers::RawTextRecord::fallback(&bytes),
               writer,
               options,
           );
       }
       let mut scratch = L::Scratch::default();
       let mut emitted = false;
       let mut write_err: Option<crate::JsonExportError> = None;
       let decode_res = self.loader.decode(hit, &bytes, &mut scratch, &mut |record| {
           if emitted {
               return Err(Error::Reader(
                   "loader decode emitted multiple records".into(),
               ));
           }
           emitted = true;
           if let Err(err) = crate::write_record_json_with(record, writer, options) {
               write_err = Some(err);
               return Err(Error::Reader("json export failed".into()));
           }
           Ok(())
       });
       if let Some(err) = write_err {
           return Err(err);
       }
       decode_res?;
       if !emitted {
           return Err(Error::Reader("loader decode emitted no record".into()).into());
       }
       Ok(())
   }

   /// Read and decode one live record by [`RecordHandle`] directly into a JSON `String`.
   pub async fn load_json_string(
       &self,
       handle: RecordHandle,
       options: &crate::JsonOptions,
   ) -> Result<String, Error> {
       let mut bytes = Vec::new();
       self.write_handle_json(handle, &mut bytes, options)
           .await
           .map_err(|err| match err {
               crate::JsonExportError::Record(e) => e,
               crate::JsonExportError::Io(e) => Error::from(e),
           })?;
       Ok(String::from_utf8(bytes).expect("JSON encoder emits valid UTF-8"))
   }

   /// Execute `query` with `FileDelivery::Record` and stream matching results directly to JSON.
   pub async fn export_json<W: std::io::Write>(
       &self,
       query: impl Into<Arc<Query<'static>>>,
       options: &crate::JsonExportOptions,
       cancel: &crate::CancelToken,
       writer: &mut W,
   ) -> Result<FileQuerySummary, ExecuteError<crate::JsonExportError>> {
       let include_meta = options.include_metadata || options.evidence.is_some();
       let col_name = self.name.as_deref();
       let mut stream =
           crate::JsonStreamWriter::new(writer, options.format, options.relations);
       let summary = self
           .execute_sections_with_relations(
               query.into(),
               None,
               None,
               FileDelivery::Record,
               options.evidence,
               None,
               cancel,
               |res| stream.write_file_result(col_name, &res, include_meta),
               |_| Ok(()),
           )
           .await?;
       stream.finish().map_err(ExecuteError::Callback)?;
       Ok(summary)
   }
   ```

4. **On `FileIndex<L>` (`crates/core/src/query/relation.rs`, right after `execute_with_raw_cancellable`):**
   ```rust
   /// Execute `query` on collection `name` with `FileDelivery::Record` and stream results
   /// directly to JSON (supporting relation queries and optional match evidence).
   pub async fn export_json<W: std::io::Write>(
       &self,
       name: &str,
       query: impl Into<Arc<Query<'static>>>,
       options: &crate::JsonExportOptions,
       cancel: &crate::CancelToken,
       writer: &mut W,
   ) -> Result<FileQuerySummary, ExecuteError<crate::JsonExportError>> {
       let include_meta = options.include_metadata || options.evidence.is_some();
       let mut stream =
           crate::JsonStreamWriter::new(writer, options.format, options.relations);
       let summary = self
           .execute_sections(
               name,
               query.into(),
               FileDelivery::Record,
               options.evidence,
               None,
               cancel,
               |res| stream.write_file_result(Some(name), &res, include_meta),
               |_| Ok(()),
           )
           .await?;
       stream.finish().map_err(ExecuteError::Callback)?;
       Ok(summary)
   }
   ```

---

## 5. Exact Test Matrix (Required Tests & Assertions)

### 5.1 `crates/core/src/export/json.test.rs`

Implement ALL of the following tests:

1. **`record_json_encodes_all_scalar_domain_and_container_events`**:
   - Use a custom non-`Serialize` `Record` struct emitting every `Event` variant: `Null`, `Bool(true)`, `Bool(false)`, `Number("-0")`, `Number("1.20")`, `Number("1e500")`, `Number("1234567890123456789012345678901234567890")`, `Text` (with `"`, `\`, `\b`, `\f`, `\n`, `\r`, `\t`, `\x00`, `\x1f`, `"München"`, `"🎭"`), `Date`, `Time`, `Datetime`, `Ip` (v4 & v6), `Id("rec-42")`, `Relation { collection: "authors", id: "a1" }`, nested `Array`, empty `Array`, nested `Object`, empty `Object`.
   - Assert compact output parses via `serde_json::from_str` AND exact substrings `"1.20"` and `1e500` appear as unquoted raw JSON numbers (not `"1.2"` or `"\"1e500\""`).
   - Assert both `RelationJsonMode::Object` (`{"collection":"authors","id":"a1"}`) and `RelationJsonMode::IdString` (`"a1"`).
2. **`record_json_preserves_source_object_key_order`**:
   - Custom `Record` emitting keys in non-alphabetical order: `"z"`, `"a"`, `"m"`.
   - Assert exact string output is `{"z":1,"a":2,"m":3}` (proving zero `BTreeMap` DOM conversion!).
3. **`record_json_pretty_indentation_matches_serde_json`**:
   - Compare `record_to_json_string_pretty` against `serde_json::to_string_pretty` on nested objects, nested arrays, empty arrays `[]`, empty objects `{}`, and `RelationJsonMode::Object`. Assert exact byte-for-byte equality!
4. **`record_json_rejects_invalid_numbers_depth_and_malformed_sequences`**:
   - Invalid numbers: `""`, `"-"`, `"+1"`, `"01"`, `"-01"`, `".5"`, `"1."`, `"1e"`, `"1e+"`, `"NaN"`, `"Infinity"`, `"1 2"`, `"1,2"` -> all return `Error::Number(NumberError::InvalidToken)`.
   - Valid numbers: `"0"`, `"-0"`, `"0.0"`, `"1e0"`, `"1E+5"`, `"-42.05e-3"` -> all succeed.
   - Empty `Record` (0 events) -> `Error::Reader(_)`.
   - Stray `Event::Element` at root or inside object -> `Error::Reader(_)`.
   - Stray `Event::Field` at root or inside array -> `Error::Reader(_)`.
   - Trailing scalar after scalar -> `Error::Reader(_)`.
   - Nested array of depth `DEPTH_MAX + 1` -> `Error::DepthLimit`.
5. **`record_json_preserves_broken_pipe_and_stops_early`**:
   - Custom `io::Write` that returns `Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))` after `N` bytes, combined with a `Record` that counts emitted fields in an `AtomicUsize` (or `Cell<usize>`).
   - Assert error matches `JsonExportError::Io(e) if e.kind() == io::ErrorKind::BrokenPipe` AND emitted field count is strictly less than total fields (confirming `ControlFlow::Break(())` short-circuit).
6. **`serializable_record_matches_serializable_value_and_preserves_order`**:
   - Test `serde_json::to_string(&SerializableRecord(&custom_rec))` on custom non-`Serialize` `Record` with all event variants, relations, domain types, nested arrays/objects, and depth limit error.
   - Assert key order is preserved and parsed JSON equals `SerializableValue` on the same record.
7. **`json_stream_writer_frames_arrays_pretty_arrays_ndjson_and_empty_streams`**:
   - Test 0 items, 1 item, and 3 items under `JsonArray`, `JsonArrayPretty`, and `Ndjson`.
   - Assert exact bytes:
     - 0 items: `[]` (`JsonArray`), `[]\n` (`JsonArrayPretty`), `""` (`Ndjson`).
     - 2 items under `JsonArrayPretty`: exact indentation of root elements (`2` spaces) and nested fields (`4` spaces) matching `serde_json::to_string_pretty`.
   - Assert `writer.count()` matches written items.
8. **`collection_export_json_works_with_custom_with_reader_non_record_type`**:
   - Build resident `Collection::build(Records::with_reader(&rows, &reader), Settings::default())` where `struct ForeignRow(u32, &'static str)` does NOT implement `Record` or `Serialize`.
   - Call `collection.export_json(&query, &opts, &mut out)` and verify exact JSON output for `JsonArray`, `JsonArrayPretty`, and `Ndjson`.
9. **`file_result_and_evidence_envelope_match_serde_schema`** (`#[cfg(feature = "file-ingestion")]`):
   - Run `FileCollection::export_json` with `include_metadata: true` and `evidence: Some(EvidenceOptions::default())` on a collection with multi-word FTS matches (including non-zero `value_start` snippet offsets!).
   - Parse output with `serde_json::from_str`, and verify `"matches"` deserializes cleanly into `Vec<FieldMatch>` and equals `serde_json::to_value(&expected_evidence.matches)` byte-for-byte!
   - Also test `write_raw_fallback_result` with `FailureKind::Parse` and verify `"failure_kind": "parse"`, `"error"`, and `"raw"`.
   - Test `FileCollection::write_handle_json` and `load_json_string` on both normal records and raw fallback records.

### 5.2 `crates/loader-json/src/index.test.rs`

Add test **`file_index_export_json_streams_typed_and_relation_queries`**:
- Build a 2-collection `JsonIndex` (`docs` with `field_types`: `created -> Datetime`, `ip -> Ip`, `id -> Id`, and `relations`: `entry -> "entries"`; `entries` with `title`).
- Call `index.export_json("docs", Query::parse(r#"entry.title = "Faust""#).unwrap(), &opts, &CancelToken::none(), &mut buf).await`.
- Verify:
  - Compact `JsonArray`, `JsonArrayPretty`, and `Ndjson` outputs parse as valid JSON.
  - Typed fields emit canonical RFC 3339 datetime, canonical IP, and relation (`Object` vs `IdString` per `RelationJsonMode`).
  - `include_metadata: true` with `evidence: Some(...)` emits `"collection": "docs"`, `"data"`, `"matches"`, and `"matches_truncated"`.
  - Pre-cancelled `CancelToken` returns `Err(ExecuteError::Query(Error::Cancelled))` and writes 0 bytes.

---

## 6. Incremental Commit Plan

1. **Commit 1 (`feat(core): add zero-DOM RFC 8259 Record JSON writer and SerializableRecord`):**
   - `crates/core/src/model/literal.rs`, `crates/core/src/model/mod.rs`
   - `crates/core/src/export/mod.rs`, `crates/core/src/export/json.rs`, `crates/core/src/export/serde.rs`, `crates/core/src/export/json.test.rs` (unit tests for Steps 1-2)
   - Push immediately after commit.
2. **Commit 2 (`feat(core): add JsonStreamWriter and Collection/FileCollection/FileIndex JSON export`):**
   - `crates/core/src/export/delivery.rs`, `crates/core/src/lib.rs`
   - `crates/core/src/ingestion/files/delivery.rs`, `crates/core/src/query/files.rs`, `crates/core/src/query/relation.rs`
   - Remaining tests in `crates/core/src/export/json.test.rs` and `crates/loader-json/src/index.test.rs`
   - Push immediately after commit.

---

## 7. Verification Plan

### Required Commands (ALL must pass with 0 warnings)
```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo clippy -p obj-core --no-default-features -- -D warnings
cargo clippy -p obj-core --features file-ingestion -- -D warnings
cargo test --workspace --all-targets --all-features
cargo test -p obj-core --no-default-features
cargo test -p obj-core --features file-ingestion
cargo test --workspace --doc --all-features
```

### Required Dependency Audit (MUST print `CLEAN` for all 3 checks)
```bash
cargo tree -p obj-core --no-default-features --edges normal | grep -E "serde_json|quick-xml|htmlize" || echo "CLEAN"
cargo tree -p obj-core --features file-ingestion,locale-sort --edges normal | grep -E "serde_json|quick-xml|htmlize" || echo "CLEAN"
rg "serde_json|quick_xml|htmlize" crates/core/src --glob '!*.test.rs' --glob '!helpers/**' || echo "CLEAN"
```

### Benchmarks
Run existing Musenalm benchmark (`cargo run --release -p obj-loader-json --example bench_musenalm_json`) against base revision to confirm zero regression in core query/index paths, and record wall-time of `FileCollection::export_json` vs `Value::from_record` + `serde_json::to_writer` on `examples/musenalm` (`--fts "Goethe"` across matching hits) in the implementation report.

## Implementation report

Completed core-json-export on 2026-12-02 in `integration/core-json-export`, based on
`735420ae14`. Commits `68dccc735d` and `419b9c22aa` implement record encoding, the Serde
adapter, stream framing, hit envelopes, handle delivery and query export. One agent worked in
`/home/simon/source/obj-integration-core-json-export`, retained for review. The CLI task stacks
on this implementation. The envelope writer lives in its own file under the export module.
Evidence uses the existing FieldMatch serialization schema through its streaming Record adapter.

All eight commands in the verification plan passed. The workspace ran 417 tests, obj-core ran
179 unit tests without default features and 330 with file-ingestion, and all doctests passed.
Both normal-dependency tree checks were clean. The specified source glob also matched existing
helper files when run from the repository root. Repeating it with `!**/helpers/**` correctly
excluded those files and returned CLEAN. No dependencies or persistence formats changed.

Three paired release runs of bench_musenalm_json on the i9-13900K, Rust 1.100.0, passed all
480 query checks on each revision. Median combined query-pass time was 2158 ms on base and
2221 ms on integration. The ranges overlapped (2146–2280 ms and 2094–2295 ms). The benchmark
does not exercise the new exporter. There were no changes to the existing query execution path.

A temporary release example built a FileCollection over examples/musenalm/data/contents and
exported every match of the quoted FTS query "Goethe". It compared direct compact array output
with FileDelivery::Record, Value::from_record and serialization via as_serializable into the
same reusable vector. All 424 parsed rows agreed. After one warm-up, median wall time over three
passes was 3.30 ms for direct export and 3.68 ms for materialization and serialization.
