//! Direct records and callback-driven file ingestion.
mod build;
mod direct;
mod dispatch;
pub use direct::Records;
pub(crate) use dispatch::dispatch;

#[cfg(feature = "file-ingestion")]
mod files;
#[cfg(feature = "file-ingestion")]
pub use files::*;
