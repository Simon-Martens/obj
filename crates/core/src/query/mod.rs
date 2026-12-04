//! Typed requests, resident evaluation, and ordered delivery.

mod cancel;
pub use cancel::{CancelSource, CancelToken};
mod error;
mod evidence;
mod evidence_spans;
mod execute;
pub use evidence::{EvidenceOptions, FieldMatch, MatchEvidence, MatchKind, MatchSpan};
pub use execute::{CollectionPage, CollectionQuery};
mod facet;
pub use facet::{FacetBucket, FacetOrder, FacetPage, FacetRequest, KnownField};
mod merge;
mod parser;
mod plan;
pub(crate) mod predicate;
pub(crate) mod regex;
mod size_literal;
pub use parser::{parse_filter, parse_filter_with};
pub(crate) mod collation;
#[cfg(feature = "file-ingestion")]
mod metadata;
#[cfg(feature = "file-ingestion")]
mod relation;
#[cfg(feature = "file-ingestion")]
mod relation_cache;
pub use collation::{CollationStrength, CompiledCollation, SortCollation};
#[cfg(feature = "file-ingestion")]
pub use relation_cache::FieldExtractor;
mod sort;
pub(crate) mod term;
pub(crate) mod text;
pub use text::TextScratch;

pub(super) const FILTER_DEPTH_MAX: usize = 64;
const _: () = assert!(FILTER_DEPTH_MAX > 0);

use crate::Literal;

use crate::Path;

pub use error::{Error, ExecuteError};

/// Comparison operator applied to values selected by a [`Target`].
#[derive(serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
pub enum Comparison {
    /// Exact equality (`=`).
    Eq,
    /// Inequality (`!=`).
    Ne,
    /// Strictly less than (`<`).
    Lt,
    /// Less than or equal (`<=`).
    Le,
    /// Strictly greater than (`>`).
    Gt,
    /// Greater than or equal (`>=`).
    Ge,
    /// Case-sensitive substring/wildcard match (`~`, where `%` matches any sequence).
    Contains,
    /// Negated case-sensitive substring/wildcard match (`!~`).
    NotContains,
    /// Unicode case-insensitive substring/wildcard match (`~i`).
    ContainsInsensitive,
    /// Negated Unicode case-insensitive substring/wildcard match (`!~i`).
    NotContainsInsensitive,
}

/// Case handling for literal full-text search terms (`Term::Fts`) and facet prefix filters.
#[derive(serde::Deserialize, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CaseSensitivity {
    /// Exact Unicode scalar matching (default).
    #[default]
    Sensitive,
    /// Unicode simple/full case-folded matching (`:i` / `:insensitive`).
    Insensitive,
}

/// Matching options supplied by trailing regex flags on `/pattern/ims`.
#[derive(serde::Deserialize, Clone, Copy, Debug, Default, Eq, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct RegexFlags {
    /// Unicode case-insensitive matching (`i`).
    pub case_insensitive: bool,
    /// Allow `^` and `$` to match line boundaries (`m`).
    pub multi_line: bool,
    /// Allow `.` to match `\n` (`s`).
    pub dot_matches_new_line: bool,
}

/// Quantifier combining multiple values selected from an array traversal.
#[derive(serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
pub enum Quantifier {
    /// Require at least one selected value and require every selected value to match (default).
    All,
    /// Require at least one selected value to match (`?` operator prefix, e.g. `?=`).
    Any,
}

/// Reserved catalog and file metadata fields available on file-backed collections without
/// reading record payloads.
#[derive(serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum MetadataField {
    /// Loader-assigned record identifier (`@record.id`).
    RecordId,
    /// Boolean flag indicating whether the record is a raw-text fallback (`@record.raw`).
    RecordRaw,
    /// Name of the owning collection inside a `FileIndex` or via `with_name` (`@record.collection`).
    RecordCollection,
    /// Zero-based logical record ordinal in the queried snapshot (`@record.ordinal`).
    RecordOrdinal,
    /// Inclusive starting byte offset of the record within its source file (`@record.byte_start`).
    RecordByteStart,
    /// Exclusive ending byte offset of the record within its source file (`@record.byte_end`).
    RecordByteEnd,
    /// Record payload length in bytes (`@record.byte_length`).
    RecordByteLength,
    /// Source file path relative to the active metadata root (`@file.path`).
    FilePath,
    /// Final file name component of the source file (`@file.name`).
    FileName,
    /// Source file size in bytes (`@file.size`).
    FileSize,
    /// Source file last-modified UTC timestamp (`@file.modified`).
    FileModified,
    /// Source file creation UTC timestamp, when available (`@file.created`).
    FileCreated,
}

/// A structured record field path or a reserved catalog [`MetadataField`].
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq)]
pub enum Target {
    /// Structured field path inside the record body.
    Data(Path),
    /// Reserved catalog or file metadata field (e.g. `@file.size`, `@record.id`).
    Metadata(MetadataField),
}

impl From<Path> for Target {
    fn from(path: Path) -> Self {
        Self::Data(path)
    }
}

impl MetadataField {
    /// Return the canonical query-language spelling (e.g. `"@file.size"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RecordRaw => "@record.raw",
            Self::RecordId => "@record.id",
            Self::RecordCollection => "@record.collection",
            Self::RecordOrdinal => "@record.ordinal",
            Self::RecordByteStart => "@record.byte_start",
            Self::RecordByteEnd => "@record.byte_end",
            Self::RecordByteLength => "@record.byte_length",
            Self::FilePath => "@file.path",
            Self::FileName => "@file.name",
            Self::FileSize => "@file.size",
            Self::FileModified => "@file.modified",
            Self::FileCreated => "@file.created",
        }
    }
    #[cfg(feature = "file-ingestion")]
    pub(super) fn is_timestamp(self) -> bool {
        matches!(self, Self::FileCreated | Self::FileModified)
    }
}

impl Target {
    /// Return the reserved [`MetadataField`] if this target addresses catalog metadata.
    pub fn metadata(&self) -> Option<MetadataField> {
        match self {
            Self::Metadata(field) => Some(*field),
            _ => None,
        }
    }

    /// Return the record [`Path`] if this target addresses a structured data field.
    pub fn data(&self) -> Option<&Path> {
        match self {
            Self::Data(path) => Some(path),
            _ => None,
        }
    }
}

/// Right-hand side of a filter comparison: a constant [`Literal`] or another [`Target`] field.
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq)]
pub enum Operand<'a> {
    /// Constant literal value (or dynamic temporal macro).
    Literal(Literal<'a>),
    /// Another field or metadata target evaluated on the same record.
    Field(#[serde(deserialize_with = "deserialize_target")] Target),
}

/// Transformation applied to selected values before comparison (`:<modifier>`).
#[derive(serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
pub enum Modifier {
    /// Boolean test for whether the target path exists on the record (`:exists`).
    Exists,
    /// Boolean test for whether the selected value is `null` or absent (`:null`).
    Null,
    /// Length of a string (Unicode scalar count), array (element count), or object (field count) (`:length`).
    Length,
    /// Unicode case-folded lowercase text of a string scalar (`:lower`).
    Lower,
}

/// Filter expression tree combining Boolean operators, quantified field predicates, and
/// whole-record or custom named FTS searches.
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub enum Term<'a> {
    /// Conjunction requiring every child term to match (`&&`).
    And(Vec<Self>),
    /// Disjunction requiring at least one child term to match (`||`).
    Or(Vec<Self>),
    /// Logical negation (`!(...)`).
    Not(Box<Self>),
    /// Direct comparison against values selected by `path`.
    Predicate {
        /// Left-hand record path or metadata field.
        #[serde(deserialize_with = "deserialize_target")]
        path: Target,
        /// Comparison operator.
        comparison: Comparison,
        /// Array quantification mode (`All` vs `Any`).
        quantifier: Quantifier,
        /// Right-hand literal or field operand.
        operand: Operand<'a>,
    },
    /// Comparison after transforming `path` with a [`Modifier`] (`:exists`, `:null`, `:length`, `:lower`).
    ModifiedPredicate {
        /// Left-hand record path or metadata field.
        #[serde(deserialize_with = "deserialize_target")]
        path: Target,
        /// Transformation applied before comparing.
        modifier: Modifier,
        /// Comparison operator.
        comparison: Comparison,
        /// Array quantification mode (`All` vs `Any`).
        quantifier: Quantifier,
        /// Right-hand literal or field operand.
        operand: Operand<'a>,
    },
    /// Regular-expression FTS leaf (`/pattern/flags` or `index_name:/pattern/flags`).
    FtsRegex {
        /// Target custom FTS index name, or `None` for the default whole-record FTS index.
        #[serde(default)]
        index: Option<String>,
        /// Rust `regex` pattern string.
        pattern: String,
        /// Optional `i`, `m`, `s` regex flags.
        #[serde(default)]
        flags: RegexFlags,
    },
    /// Literal substring FTS leaf (`"needle"` or `index_name:"needle":i`).
    Fts {
        /// Target custom FTS index name, or `None` for the default whole-record FTS index.
        #[serde(default)]
        index: Option<String>,
        /// Non-empty substring to search for.
        needle: String,
        /// Exact vs. Unicode case-folded matching.
        case: CaseSensitivity,
    },
}

impl Term<'_> {
    /// Own borrowed literals so the expression can be passed to file workers.
    pub fn into_owned(self) -> Result<Term<'static>, Error> {
        self.owned_filter_term(0)
    }

    pub(super) fn owned_filter_term(&self, depth: usize) -> Result<Term<'static>, Error> {
        if depth > FILTER_DEPTH_MAX {
            return Err(Error::DepthLimit);
        }
        fn operand(o: &Operand<'_>) -> Result<Operand<'static>, Error> {
            Ok(match o {
                Operand::Field(f) => Operand::Field(f.clone()),
                Operand::Literal(Literal::DatePeriod(v)) => {
                    Operand::Literal(Literal::DatePeriod(*v))
                }
                Operand::Literal(Literal::TemporalMacro(v)) => {
                    Operand::Literal(Literal::TemporalMacro(*v))
                }
                Operand::Literal(Literal::Cidr(v)) => Operand::Literal(Literal::Cidr(*v)),
                Operand::Literal(v) => Operand::Literal(crate::Value::from_record(v)?),
            })
        }
        let children = |ts: &[Self]| {
            ts.iter()
                .map(|t| t.owned_filter_term(depth + 1))
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(match self {
            Self::And(ts) => Term::And(children(ts)?),
            Self::Or(ts) => Term::Or(children(ts)?),
            Self::Not(t) => Term::Not(Box::new(t.owned_filter_term(depth + 1)?)),
            Self::Predicate {
                path,
                comparison,
                quantifier,
                operand: o,
            } => Term::Predicate {
                path: path.clone(),
                comparison: *comparison,
                quantifier: *quantifier,
                operand: operand(o)?,
            },
            Self::ModifiedPredicate {
                path,
                comparison,
                quantifier,
                modifier,
                operand: o,
            } => Term::ModifiedPredicate {
                path: path.clone(),
                comparison: *comparison,
                quantifier: *quantifier,
                modifier: *modifier,
                operand: operand(o)?,
            },
            Self::FtsRegex {
                pattern,
                flags,
                index,
            } => Term::FtsRegex {
                index: index.clone(),
                pattern: pattern.clone(),
                flags: *flags,
            },
            Self::Fts {
                needle,
                case,
                index,
            } => Term::Fts {
                index: index.clone(),
                needle: needle.clone(),
                case: *case,
            },
        })
    }
}

/// Ordering direction for present scalar values. Missing and null values always sort last.
#[derive(serde::Deserialize, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SortDirection {
    /// Lowest value first (`ASC`, default).
    #[default]
    Ascending,
    /// Highest value first (`DESC`).
    Descending,
}

/// One scalar ordering key. Logical input ordinal breaks ties after the final key.
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Sort {
    /// Optional locale-aware Unicode collation applied when comparing string scalars.
    #[serde(default)]
    pub collation: Option<SortCollation>,
    /// Field path or metadata target providing the sort key.
    #[serde(deserialize_with = "deserialize_target")]
    pub path: Target,
    /// Ascending or descending direction.
    pub direction: SortDirection,
}

fn deserialize_target<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Target, D::Error> {
    /// Sort specifications accept a query path string or the original sequence of path steps.
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum SortPath {
        Tagged(Target),
        Steps(Path),
        Text(String),
    }
    match <SortPath as serde::Deserialize>::deserialize(d)? {
        SortPath::Tagged(target) => Ok(target),
        SortPath::Steps(path) => Ok(path.into()),
        SortPath::Text(text) => text.parse().map_err(serde::de::Error::custom),
    }
}

/// Top-level query request: conjunction of filter [`Term`]s, optional [`Sort`] keys, pagination,
/// and optional pinned UTC clock for temporal macros.
///
/// An empty `terms` list matches every live record. Setting `limit: Some(0)` still computes the
/// exact total match count while emitting zero hits.
#[derive(serde::Deserialize, Clone, Debug, Default, Eq, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Query<'a> {
    /// Optional pinned UTC timestamp in nanoseconds since the Unix epoch used to resolve
    /// relative temporal macros (`@now`, `@today`, etc.). Defaults to current wall-clock time.
    #[serde(default)]
    pub now_utc_ns: Option<i128>,
    /// Top-level filter terms combined with logical `AND` in caller order.
    pub terms: Vec<Term<'a>>,
    /// Ordered sort keys applied before pagination (empty preserves logical input order).
    #[serde(default, deserialize_with = "deserialize_sort")]
    pub sort: Vec<Sort>,
    /// Number of leading matches to skip before emitting hits.
    pub offset: u64,
    /// Maximum number of hits to emit (`None` emits all remaining matches).
    pub limit: Option<u64>,
}

fn deserialize_sort<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<Sort>, D::Error> {
    /// Accepted representations of a non-null sort specification.
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum SortSpec {
        One(Sort),
        Many(Vec<Sort>),
    }
    Ok(
        match <Option<SortSpec> as serde::Deserialize>::deserialize(deserializer)? {
            None => Vec::new(),
            Some(SortSpec::One(sort)) => vec![sort],
            Some(SortSpec::Many(sorts)) => sorts,
        },
    )
}

impl Query<'static> {
    /// Parse a membership filter and/or trailing `SORT BY <path> [ASC|DESC], ...` clause.
    /// Offset and limit can be set separately.
    pub fn parse(input: &str) -> Result<Self, Error> {
        parser::parse_query_with(input, |_| None)
    }
}

impl<'a> Query<'a> {
    /// Set the number of matching records to skip before emitting the page.
    pub fn offset(mut self, offset: u64) -> Self {
        self.offset = offset;
        self
    }

    /// Cap the number of records emitted in the page.
    pub fn limit(mut self, limit: u64) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Set or clear the page limit (`None` emits all matches after `offset`).
    pub fn limit_opt(mut self, limit: Option<u64>) -> Self {
        self.limit = limit;
        self
    }

    /// Pin the UTC nanosecond clock used by relative temporal macros (`@now`, `@today`).
    pub fn now_utc_ns(mut self, now_utc_ns: i128) -> Self {
        self.now_utc_ns = Some(now_utc_ns);
        self
    }

    /// Append an FTS term to the conjunction. Pass `None` for the default whole-record index
    /// or `Some(name)` for a declared custom FTS index.
    pub fn with_fts(
        mut self,
        needle: impl Into<String>,
        case: CaseSensitivity,
        index: Option<&str>,
    ) -> Self {
        self.terms.push(Term::Fts {
            needle: needle.into(),
            case,
            index: index.map(str::to_owned),
        });
        self
    }

    /// Append an FTS regex term to the conjunction. Pass `None` for the default whole-record
    /// index or `Some(name)` for a declared custom FTS index.
    pub fn with_fts_regex(
        mut self,
        pattern: impl Into<String>,
        flags: RegexFlags,
        index: Option<&str>,
    ) -> Self {
        self.terms.push(Term::FtsRegex {
            pattern: pattern.into(),
            flags,
            index: index.map(str::to_owned),
        });
        self
    }

    /// Append a sort key.
    pub fn with_sort(mut self, sort: Sort) -> Self {
        self.sort.push(sort);
        self
    }

    /// Parse a filter and/or trailing `SORT BY <path> [ASC|DESC], ...` clause with `$name` parameters.
    pub fn parse_with(
        input: &str,
        parameter: impl Fn(&str) -> Option<Literal<'a>>,
    ) -> Result<Self, Error> {
        parser::parse_query_with(input, parameter)
    }
}

/// One matching record yielded from an in-memory [`Collection`](crate::Collection), borrowing
/// the original input element for its lifetime `'a`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Hit<'a, R> {
    /// Zero-based index of this record in the input slice.
    pub ordinal: u64,
    /// Reference to the original input record.
    pub record: &'a R,
    /// Bounded match highlights when requested via [`CollectionQuery::evidence`].
    pub evidence: Option<MatchEvidence>,
}

/// Exact match and emission counts returned by an in-memory [`CollectionQuery`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QuerySummary {
    /// Exact total number of matching records across the entire collection before pagination.
    pub total: u64,
    /// Number of hits delivered to the caller (bounded by `offset` and `limit`).
    pub emitted: u64,
}

#[cfg(test)]
#[path = "query.test.rs"]
mod tests;

#[cfg(test)]
#[path = "postings.test.rs"]
mod postings_tests;

#[cfg(test)]
#[path = "fts.test.rs"]
mod fts_tests;

#[cfg(test)]
#[path = "diagnostics.test.rs"]
mod diagnostics_tests;

#[cfg(test)]
#[path = "filter.test.rs"]
mod filter_tests;

#[cfg(feature = "file-ingestion")]
pub(crate) mod file_filter;
#[cfg(feature = "file-ingestion")]
mod files;
#[cfg(feature = "file-ingestion")]
pub use files::{FieldColumn, FileQuery};
#[cfg(feature = "file-ingestion")]
pub use relation::IndexQuery;

#[cfg(test)]
#[path = "metadata.test.rs"]
mod metadata_tests;

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Data(p) => p.fmt(f),
            Self::Metadata(m) => f.write_str(m.as_str()),
        }
    }
}
