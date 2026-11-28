//! In-memory querying and indexing of borrowed JSON records.

mod collection;
mod model;
mod query;

pub use collection::{Collection, Settings};
pub use model::{NumberError, Path, PathStep, Selection};
pub use query::{
    CaseSensitivity, Comparison, Error, ExecuteError, Hit, Query, QuerySummary, Sort,
    SortDirection, Term,
};
