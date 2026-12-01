//! Typed requests, resident evaluation, and ordered delivery.

mod error;
mod execute;
mod merge;
mod parser;
mod plan;
mod predicate;
mod size_literal;
pub use parser::{parse_filter, parse_filter_with};
mod sort;
pub(crate) mod term;
pub(crate) mod text;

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

/// How an operator combines the values selected from an array.
#[derive(serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
pub enum Quantifier {
    All,
    Any,
}

/// Right-hand side of a filter comparison.
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq)]
pub enum Operand<'a> {
    Literal(Literal<'a>),
    Field(Path),
}

/// Boolean expressions over quantified field predicates and full-text searches.
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub enum Term<'a> {
    And(Vec<Self>),
    Or(Vec<Self>),
    Not(Box<Self>),
    Predicate {
        path: Path,
        comparison: Comparison,
        quantifier: Quantifier,
        operand: Operand<'a>,
    },
    Fts {
        needle: String,
        case: CaseSensitivity,
    },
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
    #[serde(deserialize_with = "deserialize_sort_path")]
    pub path: Path,
    pub direction: SortDirection,
}

fn deserialize_sort_path<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Path, D::Error> {
    /// Sort specifications accept a query path string or the original sequence of path steps.
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum SortPath {
        Steps(Path),
        Text(String),
    }
    match <SortPath as serde::Deserialize>::deserialize(d)? {
        SortPath::Steps(path) => Ok(path),
        SortPath::Text(text) => text.parse().map_err(serde::de::Error::custom),
    }
}

/// A conjunction evaluated in caller order, with optional ordering and a page.
///
/// An empty conjunction matches every record. A zero limit still counts all matches.
#[derive(serde::Deserialize, Clone, Debug, Default, Eq, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Query<'a> {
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
    /// Parse a filter and/or trailing `SORT BY <path> [ASC|DESC], ...` clause with `$name` parameters.
    pub fn parse_with(
        input: &str,
        parameter: impl Fn(&str) -> Option<Literal<'a>>,
    ) -> Result<Self, Error> {
        parser::parse_query_with(input, parameter)
    }
}

/// A result borrowing the original record for its input lifetime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Hit<'a, R> {
    pub ordinal: u64,
    pub record: &'a R,
}

/// Counts from a successful query. The exact total includes matches outside the page.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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
