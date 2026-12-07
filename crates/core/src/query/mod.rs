//! Typed requests, resident evaluation, and ordered delivery.

mod cancel;
pub use cancel::{CancelSource, CancelToken};
mod error;
mod evidence;
mod evidence_spans;
pub(crate) mod execute;
pub use evidence::{EvidenceOptions, FieldMatch, MatchEvidence, MatchKind, MatchSpan};
pub use execute::{CollectionPage, CollectionQuery};
mod facet;
pub use facet::{FacetBucket, FacetOrder, FacetPage, FacetRequest, KnownField, ObservedTypes};
mod merge;
#[cfg(feature = "file-ingestion")]
mod multi;
mod pager;
mod parser;
#[cfg(feature = "file-ingestion")]
mod pipeline;
mod plan;
pub(crate) mod predicate;
pub(crate) mod regex;
#[cfg(feature = "file-ingestion")]
mod request;
mod size_literal;
pub use parser::{parse_filter, parse_filter_with};
pub(crate) mod collation;
#[cfg(feature = "file-ingestion")]
pub(crate) mod metadata;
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

/// A comparison applied to the values selected by a path.
#[derive(serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
pub enum Comparison {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Contains,
    NotContains,
    ContainsInsensitive,
    NotContainsInsensitive,
}

/// Case handling for whole-record literal text search.
#[derive(serde::Deserialize, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CaseSensitivity {
    #[default]
    Sensitive,
    Insensitive,
}

/// Matching options supplied by the trailing regex flags.
#[derive(serde::Deserialize, Clone, Copy, Debug, Default, Eq, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct RegexFlags {
    pub case_insensitive: bool,
    pub multi_line: bool,
    pub dot_matches_new_line: bool,
}

/// How an operator combines the values selected from an array.
#[derive(serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
pub enum Quantifier {
    All,
    Any,
}

/// Built-in file catalog and collection fields.
#[derive(serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum MetadataField {
    RecordId,
    RecordTags,
    RecordRaw,
    RecordCollection,
    RecordOrdinal,
    RecordByteStart,
    RecordByteEnd,
    RecordByteLength,
    FilePath,
    FileName,
    FileSize,
    FileModified,
    FileCreated,
}

/// A record traversal or a reserved catalog field.
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq)]
pub enum Target {
    Data(Path),
    Metadata(MetadataField),
}

impl From<Path> for Target {
    fn from(path: Path) -> Self {
        Self::Data(path)
    }
}

impl MetadataField {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RecordTags => "@record.tags",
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
    pub fn metadata(&self) -> Option<MetadataField> {
        match self {
            Self::Metadata(field) => Some(*field),
            _ => None,
        }
    }

    /// Return the record path of a data field.
    pub fn data(&self) -> Option<&Path> {
        match self {
            Self::Data(path) => Some(path),
            _ => None,
        }
    }
}

/// Right-hand side of a filter comparison.
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq)]
pub enum Operand<'a> {
    Literal(Literal<'a>),
    Field(#[serde(deserialize_with = "deserialize_target")] Target),
}

/// Transformation applied to selected values before comparison.
#[derive(serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
pub enum Modifier {
    Exists,
    Null,
    Length,
    Lower,
}

/// Boolean expressions over quantified field predicates and full-text searches.
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub enum Term<'a> {
    And(Vec<Self>),
    Or(Vec<Self>),
    Not(Box<Self>),
    Predicate {
        #[serde(deserialize_with = "deserialize_target")]
        path: Target,
        comparison: Comparison,
        quantifier: Quantifier,
        operand: Operand<'a>,
    },
    ModifiedPredicate {
        #[serde(deserialize_with = "deserialize_target")]
        path: Target,
        modifier: Modifier,
        comparison: Comparison,
        quantifier: Quantifier,
        operand: Operand<'a>,
    },
    FtsRegex {
        #[serde(default)]
        index: Option<String>,
        pattern: String,
        #[serde(default)]
        flags: RegexFlags,
    },
    Fts {
        #[serde(default)]
        index: Option<String>,
        needle: String,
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

/// Direction of present values. Missing values follow all present values.
#[derive(serde::Deserialize, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SortDirection {
    #[default]
    Ascending,
    Descending,
}

/// One scalar ordering key. Input ordinal breaks ties after the final key.
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Sort {
    #[serde(default)]
    pub collation: Option<SortCollation>,
    #[serde(deserialize_with = "deserialize_target")]
    pub path: Target,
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

/// A conjunction evaluated in caller order, with optional ordering and a page.
///
/// An empty conjunction matches every record. A zero limit still counts all matches.
#[derive(serde::Deserialize, Clone, Debug, Default, Eq, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Query<'a> {
    #[serde(default)]
    pub now_utc_ns: Option<i128>,
    pub terms: Vec<Term<'a>>,
    #[serde(default, deserialize_with = "deserialize_sort")]
    pub sort: Vec<Sort>,
    pub offset: u64,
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

/// A result borrowing the original record for its input lifetime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Hit<'a, R> {
    pub validation: Option<crate::ValidationResult>,
    pub ordinal: u64,
    pub record: &'a R,
    pub evidence: Option<MatchEvidence>,
}

/// Counts from a successful query. The exact total includes matches outside the page.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub struct QuerySummary {
    pub total: u64,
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
pub use multi::{
    CollectionQueryStats, MultiFileResult, MultiIndexQuery, MultiQuerySummary,
    MultiRawFallbackResult,
};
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

#[cfg(feature = "file-ingestion")]
mod file_schema;
