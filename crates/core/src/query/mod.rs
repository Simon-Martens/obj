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

/// Public syntax tree. Compare retains the original explicit-path, any-occurrence
/// semantics. Predicate implements the prototype's quantified filter operators.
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
    Compare {
        path: Path,
        comparison: Comparison,
        literal: Literal<'a>,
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

/// Ordering by a single scalar path. Input ordinal breaks ties.
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Sort {
    pub path: Path,
    pub direction: SortDirection,
}

/// A conjunction evaluated in caller order, with optional ordering and a page.
///
/// An empty conjunction matches every record. A zero limit still counts all matches.
#[derive(serde::Deserialize, Clone, Debug, Default, Eq, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Query<'a> {
    pub terms: Vec<Term<'a>>,
    pub sort: Option<Sort>,
    pub offset: u64,
    pub limit: Option<u64>,
}

impl Query<'static> {
    /// Parse the membership filter. Sort, offset and limit can be set separately.
    pub fn parse(input: &str) -> Result<Self, Error> {
        Ok(Self {
            terms: vec![parse_filter(input)?],
            ..Self::default()
        })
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
