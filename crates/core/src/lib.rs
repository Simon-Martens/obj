//! In-memory querying and indexing of borrowed records.
//!
//! Pass a slice of Serde values or loader-defined [Record]s. The caller owns
//! the input and supplies decoded text. A hit borrows the original record.
//!
//! ```
//! use obj_core::{Collection, Comparison, Path, PathStep, Query, Settings, Term};
//! use serde::Serialize;
//!
//! #[derive(Serialize)]
//! struct Entry<'a> { title: &'a str, year: u16 }
//!
//! let rows = [Entry { title: "Faust", year: 1808 }];
//! let year = Path(vec![PathStep::Key("year".into())]);
//! let catalog = Collection::build(&rows, Settings {
//!     fields: vec![year.clone()], auto_fts: true,
//! })?;
//! let query = Query {
//!     terms: vec![Term::Compare { path: year, comparison: Comparison::Eq, literal: 1808.into() }],
//!     ..Query::default()
//! };
//! catalog.execute(&query, |hit| {
//!     assert!(std::ptr::eq(hit.record, &rows[0]));
//!     Ok::<_, std::convert::Infallible>(())
//! })?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

mod collection;
pub mod diagnostics;
pub mod helpers;
mod index;
mod ingestion;
mod model;
mod query;
mod segmentation;
mod storage;

pub use index::{IndexInfo, IndexTarget};

pub use collection::{BuildOptions, Collection, Settings};
pub use model::{Event, Literal, NumberError, Path, PathStep, Record, Records, Visitor};
pub use query::{
    CaseSensitivity, Comparison, Error, ExecuteError, Hit, Query, QuerySummary, Sort,
    SortDirection, Term,
};
