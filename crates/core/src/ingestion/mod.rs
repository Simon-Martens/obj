//! Record ingestion: in-memory slice adapters and async file-backed loaders.
//!
//! Two ingestion paths feed `obj-core` collections:
//!
//! - **In-memory ([`Records`]):** Zero-copy views over an existing `&[R]` slice, either via
//!   `R: Record` (including any `serde::Serialize` type) or via borrowed reader closures
//!   ([`Records::with_reader`] and [`Records::with_fts_reader`]).
//! - **File-backed (`file-ingestion` feature):** Implement `FileLoader` (and optionally
//!   `IndexLoader` for multi-collection `FileIndex` stores) to discover files, parse them once per
//!   worker using reusable `Scratch` buffers, persist zero-copy `mmap`-backed caches, stream live
//!   build progress (`LiveBuild`), incrementally refresh changed files, and compact tombstones.
mod build;
mod direct;
mod dispatch;
pub use direct::Records;
pub(crate) use dispatch::dispatch;

#[cfg(feature = "file-ingestion")]
mod files;
#[cfg(feature = "file-ingestion")]
pub use files::*;
