//! Asynchronous loader callbacks over borrowed file ranges.
mod build;
mod catalog;
mod input;
mod read;
mod workers;

use crate::{
    BuildOptions, Error, Record, Settings,
    index::Index,
    segmentation::{self, RECORDS_PER_SEGMENT, SegmentRange},
    storage::{DictionaryBackend, SegmentBuilder, SegmentIndexes},
};
use catalog::Sources;
pub use catalog::{FileCatalog, FileHit, FileVersion};
use std::{
    future::Future,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

/// How the loader reads a source and whether it captures a version.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FileMode {
    Buffered,
    Mapped,
    FilenameOnly,
}

/// One opened file with bytes shared by all records it emits.
pub struct FileInput<'a> {
    pub path: &'a Path,
    /// Present for versioned builds.
    pub version: Option<FileVersion>,
    pub bytes: &'a [u8],
}

pub use crate::query::file_filter::{ScanQuery, ScanResult};

/// Callbacks can run concurrently. Each worker owns its reusable scratch.
pub trait FileLoader: Send + Sync + 'static {
    type Scratch: Default + Send;
    /// List source paths in ordinal order. The service opens each path to read its records.
    fn files(&self) -> impl Future<Output = Result<Vec<PathBuf>, Error>> + Send;
    /// Discover and lend records directly from the opened bytes. Emit absolute file ranges in
    /// ordinal order.
    fn records(
        &self,
        input: FileInput<'_>,
        scratch: &mut Self::Scratch,
        emit: impl FnMut(Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
    ) -> impl Future<Output = Result<(), Error>> + Send;
    /// Decode the candidate once, then evaluate its predicates and ordering using the same record.
    fn scan(
        &self,
        query: ScanQuery<'_>,
        bytes: &[u8],
        scratch: &mut Self::Scratch,
    ) -> impl Future<Output = Result<ScanResult, Error>> + Send;
}

/// Immutable search indexes, loader and file catalog for one collection.
pub struct FileCollection<L> {
    pub(crate) loader: Arc<L>,
    pub(crate) catalog: Arc<FileCatalog>,
    pub(crate) indexes: Vec<Index>,
    pub(crate) segments: Vec<SegmentRange>,
    pub(crate) workers: usize,
}

impl<L: FileLoader> FileCollection<L> {
    /// Build on the current Tokio runtime, lending whole files from reusable worker buffers.
    /// Length and modification time are captured at open. Keep sources stable during a read.
    /// A later query that needs source bytes checks their version when reopening the file.
    pub async fn build(
        loader: L,
        settings: Settings,
        options: BuildOptions,
    ) -> Result<Self, Error> {
        Self::construct(loader, settings, options, FileMode::Buffered).await
    }

    /// Build from buffered reads to EOF, retaining only the source path as file metadata.
    /// Record IDs and byte ranges are still indexed. Keep inputs stable for the lifetime
    /// of this collection: reopens cannot detect edits without a recorded version.
    pub async fn build_filename_only(
        loader: L,
        settings: Settings,
        options: BuildOptions,
    ) -> Result<Self, Error> {
        Self::construct(loader, settings, options, FileMode::FilenameOnly).await
    }

    /// Build using file mappings. The caller must control all writers to these inputs.
    /// # Safety
    /// Every discovered path must identify immutable contents throughout construction,
    /// queries, and in-flight file reads after cancellation. Use immutable snapshot paths.
    pub unsafe fn build_mapped(
        loader: L,
        settings: Settings,
        options: BuildOptions,
    ) -> impl Future<Output = Result<Self, Error>> {
        Self::construct(loader, settings, options, FileMode::Mapped)
    }

    pub fn catalog(&self) -> &FileCatalog {
        &self.catalog
    }
    pub fn indexes(&self) -> impl ExactSizeIterator<Item = &crate::IndexInfo> {
        self.indexes.iter().map(|i| &i.info)
    }
}

mod scan;

#[cfg(test)]
#[path = "files.test.rs"]
mod tests;
