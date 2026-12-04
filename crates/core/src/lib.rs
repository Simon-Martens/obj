//! Embedded indexing and querying over in-memory records or file-backed collections.
//!
//! `obj-core` is the format-agnostic query and storage engine behind `obj`. Callers either
//! index in-memory slices of records via [`Collection`], or implement `ingestion::FileLoader`
//! (with the default `file-ingestion` feature) to index, persist, refresh, and query collections
//! stored on disk via `FileCollection` and `FileIndex`.
//!
//! # Architecture Overview
//!
//! - **Data model ([`Record`], [`Event`], [`Path`], [`Literal`], [`FtsSink`]):** Records stream
//!   shallow typed events directly from the caller's representation with zero intermediate DOM
//!   allocation. Any `serde::Serialize` type implements [`Record`] automatically; loaders and
//!   custom types can implement [`Record`] directly (or adapt foreign types via [`Records`]).
//! - **Indexing ([`Settings`], [`BuildOptions`], [`IndexInfo`]):** Collections are partitioned
//!   into bounded segments (default 4,096 records). Each configured [`Settings::fields`] path
//!   builds exact scalar/range/forward-column indexes; [`Settings::auto_fts`] builds a
//!   whole-record bigram FTS index; [`Settings::fts_indexes`] builds up to [`FTS_INDEXES_MAX`]
//!   loader-defined custom named bigram FTS indexes.
//! - **Querying ([`Query`], [`Term`], [`parse_filter`], [`parse_filter_with`]):** Queries combine
//!   structured field comparisons, wildcard/regex matching, whole-record and custom named FTS
//!   terms, domain literals (dates, times, datetimes, temporal macros, IPs, CIDRs), metadata
//!   predicates, ordering, collation, pagination, facets, match evidence, and diagnostics.
//! - **File ingestion (`file-ingestion` feature):** Implement `FileLoader` (and optionally
//!   `IndexLoader` for multi-collection `FileIndex` persistence) to ingest files on Tokio,
//!   persist caches to disk with [`Settings::loader_version`] invalidation, stream incremental
//!   progress via `LiveBuild`, refresh changed files, and compact tombstoned segments.
//!
//! # Cargo Feature Flags
//!
//! - `file-ingestion` *(default)* — enables async file-backed collections (`FileCollection`,
//!   `FileIndex`, `FileLoader`, `IndexLoader`, `LiveBuild`, cache persistence, refresh,
//!   compaction, and `helpers::RawTextLoader`).
//! - `json-helpers` — enables `helpers::json_from_slice`, `helpers::json_string`, and
//!   `helpers::json_unescape`.
//! - `xml-helpers` — enables `helpers::xml_text`.
//! - `html-helpers` — enables `helpers::html_text` and `helpers::html_attribute`.
//!
//! # Quick Start: In-Memory Collection
//!
//! Pass a slice of `serde::Serialize` values or custom [`Record`]s. The caller owns the input;
//! each [`Hit`] borrows the original record.
//!
//! ```
//! use obj_core::{Collection, Path, Query, Settings};
//! use serde::Serialize;
//!
//! #[derive(Serialize)]
//! struct Entry<'a> {
//!     title: &'a str,
//!     year: u16,
//! }
//!
//! let rows = [
//!     Entry { title: "Faust", year: 1808 },
//!     Entry { title: "Die Räuber", year: 1781 },
//! ];
//! let settings = Settings::new().field(Path::field("year"));
//! let catalog = Collection::build(&rows, settings)?;
//! let query = Query::parse(r#"year = 1808 && ("Faust" || "Goethe")"#)?;
//! let mut hits = Vec::new();
//! catalog.query(&query).for_each(|hit| {
//!     hits.push(hit.record);
//! })?;
//! assert_eq!(hits.len(), 1);
//! assert!(std::ptr::eq(hits[0], &rows[0]));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Custom Named FTS Indexes
//!
//! In addition to whole-record automatic FTS (`"term"`), a collection can declare up to
//! [`FTS_INDEXES_MAX`] named bigram FTS indexes via [`Settings::fts_index`]. Records feed custom
//! selected or normalized text into each named index through [`Record::read_fts`] (or
//! [`Records::with_fts_reader`]) using a reusable zero-allocation [`FtsSink`], and queries target
//! them with `index_name:"term"` or `index_name:/regex/`.
//!
//! ```
//! use obj_core::{Collection, Error, Event, FtsSink, Query, Record, Settings, Visitor};
//! use std::fmt::Write;
//!
//! struct Contact<'a> {
//!     name: &'a str,
//!     phone: &'a str,
//! }
//!
//! impl Record for Contact<'_> {
//!     fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
//!         if emit(Event::Object)?.is_continue()
//!             && emit(Event::Field("name", &self.name))?.is_continue()
//!         {
//!             let _ = emit(Event::Field("phone", &self.phone))?;
//!         }
//!         Ok(())
//!     }
//!
//!     fn read_fts(&self, index: &str, sink: &mut FtsSink<'_>) -> Result<(), Error> {
//!         if index == "digits" {
//!             let buf = sink.buffer();
//!             for ch in self.phone.chars().filter(char::is_ascii_digit) {
//!                 let _ = write!(buf, "{ch}");
//!             }
//!             let _ = sink.emit_buffer()?;
//!         }
//!         Ok(())
//!     }
//! }
//!
//! let contacts = [Contact { name: "Ada", phone: "+1 (555) 010-99" }];
//! let settings = Settings::new().fts_index("digits");
//! let catalog = Collection::build(&contacts, settings)?;
//! let query = Query::parse(r#"digits:"555010""#)?;
//! assert_eq!(catalog.query(&query).collect()?.hits.len(), 1);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Query Language Reference
//!
//! [`Query::parse`] parses a complete query (`filter`, optional `SORT BY`, optional pagination);
//! [`parse_filter`] and [`parse_filter_with`] parse filter expressions into a [`Term`] tree.
//! Callers can also construct [`Query`] and [`Term`] values directly in Rust or deserialize them
//! with Serde — all three paths execute identically.
//!
//! - **Boolean logic:** `!(...)` binds tighter than `&&`, which binds tighter than `||`.
//! - **Paths ([`Path`]):** Dotted keys (`author.name`), bracket-quoted property names
//!   (`["@file"]`, `data["a.b"]`), fixed array indexes (`items[0]`), wildcard array traversal
//!   (`items[*].tag`), and root (`@root`).
//! - **Comparisons ([`Comparison`]):** `=`, `!=`, `<`, `<=`, `>`, `>=`, substring/wildcard `~`,
//!   `!~`, and Unicode case-insensitive `~i`, `!~i` (where `%` spans any number of characters and
//!   `\%` is a literal `%`).
//! - **Quantifiers ([`Quantifier`]):** Ordinary comparisons require at least one selected value
//!   and require *every* selected value to match. Prefix the operator with `?` (e.g.
//!   `tags[*] ?= "rust"`) to match if *any* selected value matches. Missing paths and empty
//!   selections do not match scalar comparisons; comparing against a typed empty-array literal
//!   (`[]`) compares the array itself.
//! - **Modifiers ([`Modifier`]):** Append `:exists`, `:null`, `:length`, or `:lower` to a target
//!   field path (for example `tags:length >= 2`, `title:lower = "faust"`, or `email:exists = true`).
//! - **Full-text search (FTS):**
//!   - Default whole-record FTS: `"Faust"`, `"faust":i` (or `:insensitive`), and regex leaves
//!     `/Goethe|Schiller/ims` search every string, number, identifier, and domain scalar in the
//!     record.
//!   - Named custom FTS: `index_name:"term"`, `index_name:"term":i`, `index_name:/regex/ims`
//!     search only the spans emitted by [`Record::read_fts`] for `index_name`. Querying an
//!     undeclared index fails fast with [`Error::UnknownFtsIndex`].
//! - **Domain literals & macros:** Bare dates (`2025-01-15`), year-month periods (`2025-01`),
//!   times (`09:30`, `09:30:00`), UTC/offset datetimes (`2025-01-15T09:30:00Z`), IP/CIDR literals
//!   (`10.0.0.1`, `10.0.0.0/8`), byte sizes (`4KB`, `10MiB`), and PocketBase-style UTC temporal
//!   macros (`@now - 7d`, `@today`, `@thisMonth`, `@year`, etc.).
//! - **Parameters:** Use [`parse_filter_with`] or [`Query::parse_with`] to bind `$name`
//!   placeholders to [`Literal`] values safely without string interpolation.
//! - **Catalog metadata (file-backed collections):** Filter and sort by `@record.id`,
//!   `@record.raw`, `@record.collection`, `@record.ordinal`, `@record.byte_start`,
//!   `@record.byte_end`, `@record.byte_length`, `@file.path`, `@file.name`, `@file.size`,
//!   `@file.modified`, and `@file.created` without re-reading file payloads. Use bracket quotes
//!   (`["@file"]`) to access a literal record field starting with `@`.
//! - **Ordering (`SORT BY`):** Specify one or more [`Sort`] keys with `ASC`/`DESC` and optional
//!   [`SortCollation`].
//!
//! ```
//! use obj_core::{parse_filter, CaseSensitivity, Term};
//!
//! let tree = Term::Fts {
//!     index: None,
//!     needle: "Faust".into(),
//!     case: CaseSensitivity::Sensitive,
//! };
//! assert_eq!(tree, parse_filter(r#""Faust""#)?);
//!
//! let named = Term::Fts {
//!     index: Some("phonetic".into()),
//!     needle: "fst".into(),
//!     case: CaseSensitivity::Insensitive,
//! };
//! assert_eq!(named, parse_filter(r#"phonetic:"fst":i"#)?);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

mod collection;
pub mod diagnostics;
pub mod export;
pub use export::*;
pub mod helpers;
mod index;
pub mod ingestion;
mod model;
mod query;
mod segmentation;
mod storage;

pub use index::{IndexInfo, IndexTarget};

pub use collection::FieldType;
pub use collection::{
    BuildOptions, Collection, FTS_INDEXES_MAX, FTS_NAME_BYTES_MAX, Settings,
    is_valid_fts_index_name,
};
pub use model::{
    CidrRange, DateKey, DatePeriod, DatetimeKey, IpKey, ResolvedTemporal, TemporalAnchor,
    TemporalMacro, TimeKey, parse_duration_ns,
};
pub use model::{
    DomainText, Event, FtsSink, IndexedFieldValue, Literal, NumberError, Path, PathStep, Record,
    SerializableValue, Value, Visitor, extract_field,
};
pub use query::{
    CancelSource, CancelToken, CaseSensitivity, CollationStrength, CollectionPage, CollectionQuery,
    Comparison, CompiledCollation, Error, EvidenceOptions, ExecuteError, FacetBucket, FacetOrder,
    FacetPage, FacetRequest, FieldMatch, Hit, KnownField, MatchEvidence, MatchKind, MatchSpan,
    MetadataField, Modifier, Operand, Quantifier, Query, QuerySummary, RegexFlags, Sort,
    SortCollation, SortDirection, Target, Term, TextScratch, parse_filter, parse_filter_with,
};

pub use ingestion::Records;
#[cfg(feature = "file-ingestion")]
pub use ingestion::{
    CacheOptions, CompactPolicy, CompactSummary, DiscoveredFile, FileCatalog, FileCollection,
    FileDelivery, FileIndex, FileIndexCacheBuilder, FileLoader, FileMutation, FilePage,
    FileQuerySummary, FileResult, IndexLoader, OpenError, OwnedFileHit, OwnedFileResult,
    OwnedRawFallbackResult, RawFallbackResult, RawQueryOptions, RefreshSummary, RelationEdge,
};
#[cfg(feature = "file-ingestion")]
pub use query::{FieldColumn, FieldExtractor, FileQuery, IndexQuery};
