//! Typed requests, resident evaluation, and ordered delivery.

mod error;
mod execute;
mod merge;
mod plan;
mod sort;
pub(crate) mod term;
pub(crate) mod text;

use crate::Literal;

use crate::Path;

pub use error::{Error, ExecuteError};

/// A comparison applied to the values selected by a path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Comparison {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Case handling for whole-record literal text search.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CaseSensitivity {
    #[default]
    Sensitive,
    Insensitive,
}

/// One predicate in a conjunction. A comparison matches any selected occurrence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Term<'a> {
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
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SortDirection {
    #[default]
    Ascending,
    Descending,
}

/// Ordering by a single scalar path. Input ordinal breaks ties.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Sort {
    pub path: Path,
    pub direction: SortDirection,
}

/// A conjunction evaluated in caller order, with optional ordering and a page.
///
/// An empty conjunction matches every record. A zero limit still counts all matches.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Query<'a> {
    pub terms: Vec<Term<'a>>,
    pub sort: Option<Sort>,
    pub offset: u64,
    pub limit: Option<u64>,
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
