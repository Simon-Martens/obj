//! In-memory querying and indexing of borrowed JSON records.

mod collection;
pub mod diagnostics;
mod index;
mod model;
mod query;
mod segmentation;
mod storage;

pub use index::{IndexInfo, IndexTarget};

pub use collection::{Collection, Settings};
pub use model::{NumberError, Path, PathStep, Selection};
pub use query::{
    CaseSensitivity, Comparison, Error, ExecuteError, Hit, Query, QuerySummary, Sort,
    SortDirection, Term,
};
