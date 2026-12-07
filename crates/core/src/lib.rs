//! In-memory querying and indexing over direct records or loader-defined file ranges.
//!
//! Pass a slice of Serde values or loader-defined [Record]s. The caller owns
//! the input and supplies decoded text. A hit borrows the original record.
//!
//! The optional `file-ingestion` feature exposes `FileCollection` and `FileLoader`.
//! Build on a Tokio runtime. The loader lists filenames and emits record ranges, IDs and
//! structured values from each opened file. File hits borrow the captured metadata.
//! The `bench_file_ingestion` example implements the three callbacks for plain text.
//!
//! ```
//! use obj_core::{Collection, Path, Query, Settings};
//! use serde::Serialize;
//!
//! #[derive(Serialize)]
//! struct Entry<'a> { title: &'a str, year: u16 }
//!
//! let rows = [Entry { title: "Faust", year: 1808 }];
//! let year = Path::field("year");
//! let catalog = Collection::build(&rows, Settings::new().field(year))?;
//! let query = Query::parse(r#"year = 1808 && ("Faust" || "Goethe")"#)?;
//! catalog.query(&query).for_each(|hit| {
//!     assert!(std::ptr::eq(hit.record, &rows[0]));
//! })?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! [parse_filter] returns a [Term] tree. Callers can also build the tree in Rust
//! or deserialize it with Serde. All three forms use the same execution path.
//!
//! A standalone quoted string is a case-sensitive substring search over each
//! string or number in the record. A comparison such as `title ~ "Fa%st"`
//! searches one field. Use `~i` and `!~i` for Unicode case-insensitive substring comparisons. `%` spans any number of characters and `\%` is literal.
//! `!()` binds before `&&`, which binds before `||`. Paths support dotted keys,
//! bracket-quoted property names, fixed array indexes, `[*]`, and `@root`.
//! A quoted FTS leaf accepts `:i` or `:insensitive` to fold case. A regex leaf such as
//! `/Goethe|Schiller/i` searches each decoded string or number separately. The optional
//! `i`, `m`, and `s` flags select Unicode case-insensitive, multiline, and dot-all modes.
//! Ordinary comparisons require at least one selected element and require every
//! selected element to match. Prefix the operator with `?` to match any element.
//! Missing paths and empty selections have no match. A typed empty-array literal
//! compares the array itself and matches an empty array.
//! Use [parse_filter_with] for value parameters such as `year >= $minimum`.
//! File-backed collections also accept catalog fields such as `@record.id` and `@file.size`.
//! For example, `@file.size >= 4KB SORT BY @file.modified DESC` uses only catalog metadata
//! for filtering and ordering. Use bracket quotes to select a record key such as `["@file"]`.
//! Supply ordering and pagination through [Query] fields.
//!
//! ```
//! use obj_core::{parse_filter, CaseSensitivity, Term};
//! let tree = Term::Fts { index: None, needle: "Faust".into(), case: CaseSensitivity::Sensitive };
//! assert_eq!(tree, parse_filter(r#""Faust""#)?);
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
mod schema;
pub use schema::*;
mod segmentation;
mod storage;

pub use index::{IndexInfo, IndexTarget};

pub use collection::FieldType;
pub use collection::{
    BuildOptions, Collection, FTS_INDEXES_MAX, FTS_NAME_BYTES_MAX, Settings, TAG_BYTES_MAX,
    TAGS_PER_RECORD_MAX, TAGS_PER_SEGMENT_MAX, is_valid_fts_index_name, is_valid_tag,
    validate_tags,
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
    MetadataField, Modifier, ObservedTypes, Operand, Quantifier, Query, QuerySummary, RegexFlags,
    Sort, SortCollation, SortDirection, Target, Term, TextScratch, parse_filter, parse_filter_with,
};

#[cfg(feature = "file-ingestion")]
pub use diagnostics::{FileBuildStats, IndexOpenStats, LoadOrigin};
pub use ingestion::Records;
#[cfg(feature = "file-ingestion")]
pub use ingestion::{
    CacheOptions, CompactPolicy, CompactSummary, DiscoveredFile, FileCatalog, FileCollection,
    FileCollectionWriteGuard, FileDelivery, FileIndex, FileIndexCacheBuilder, FileIndexWriteGuard,
    FileLoader, FileMutation, FilePage, FileQuerySummary, FileResult, IndexLoader, OpenError,
    OwnedFileHit, OwnedFileResult, OwnedRawFallbackResult, RawFallbackResult, RawQueryOptions,
    RecordTags, RefreshSummary, RelationEdge, SharedFileCollection, SharedFileIndex,
};
#[cfg(feature = "file-ingestion")]
pub use query::{
    CollectionQueryStats, FieldColumn, FieldExtractor, FileQuery, IndexQuery, MultiFileResult,
    MultiIndexQuery, MultiQuerySummary, MultiRawFallbackResult,
};
