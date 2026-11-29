//! Asynchronous loader callbacks over borrowed file ranges.
mod build;
mod catalog;
mod failure;
mod input;
mod live;
pub use failure::{FailedFile, FailureKind};
pub use live::{BuildProgress, BuildState, FileChanges, FileEntry, FileStatus, LiveBuild};
mod read;
mod workers;

use crate::{
    BuildOptions, Error, Record, Settings,
    index::Index,
    segmentation::{self, RECORDS_PER_SEGMENT, SegmentRange},
    storage::{DictionaryBackend, SegmentBuilder, SegmentIndexes},
};

pub use catalog::{FileCatalog, FileHit, FileVersion, RecordHandle};
use std::{
    future::Future,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

/// One opened file with the metadata and bytes shared by all records it emits.
pub struct FileInput<'a> {
    pub path: &'a Path,
    pub version: FileVersion,
    pub bytes: &'a [u8],
}

pub use crate::query::file_filter::{ScanQuery, ScanResult};

/// Callbacks can run concurrently. Each worker owns its reusable scratch.
pub trait FileLoader: Send + Sync + 'static {
    type Scratch: Default + Send;
    /// List source paths in ordinal order. The service opens each path and captures its metadata.
    fn files(&self) -> impl Future<Output = Result<Vec<PathBuf>, Error>> + Send;
    /// Emit bounded batches as discovery advances. Legacy loaders can supply ordered paths.
    fn discover(&self, sender: Discovery) -> impl Future<Output = Result<(), Error>> + Send {
        async move {
            let files = self.files().await?;
            // Small inputs can exercise all available workers.
            let size = files.len().div_ceil(sender.workers).clamp(1, read::BATCH);
            let mut iter = files.into_iter();
            loop {
                let batch: Vec<_> = iter.by_ref().take(size).collect();
                if batch.is_empty() {
                    break;
                }
                sender.send(batch).await?;
            }
            Ok(())
        }
    }
    /// Sort completed sources by path. Other loaders retain discovery order.
    fn path_order(&self) -> bool {
        false
    }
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

/// Bounded source channel; a batch must contain at most 64 paths.
pub struct Discovery {
    pub(super) tx: tokio::sync::mpsc::Sender<Vec<PathBuf>>,
    pub(super) workers: usize,
}
impl Discovery {
    pub async fn send(&self, paths: Vec<PathBuf>) -> Result<(), Error> {
        self.check(&paths)?;
        self.tx.send(paths).await.map_err(|_| Error::Cancelled)
    }
    pub fn blocking_send(&self, paths: Vec<PathBuf>) -> Result<(), Error> {
        self.check(&paths)?;
        self.tx.blocking_send(paths).map_err(|_| Error::Cancelled)
    }
    fn check(&self, paths: &[PathBuf]) -> Result<(), Error> {
        if paths.len() > read::BATCH {
            return Err(Error::Reader("discovery batch exceeds 64 paths".into()));
        }
        Ok(())
    }
}
/// Immutable search indexes, loader and file catalog for one collection.
pub struct FileCollection<L> {
    pub(crate) loader: Arc<L>,
    pub(crate) catalog: Arc<FileCatalog>,
    pub(crate) indexes: Vec<Index>,
    pub(crate) segments: Vec<SegmentRange>,
    pub(crate) workers: usize,
    state: BuildState,
    failures: Vec<FailedFile>,
}

impl<L: FileLoader> FileCollection<L> {
    pub fn start(
        loader: L,
        settings: Settings,
        options: BuildOptions,
    ) -> Result<LiveBuild<L>, Error> {
        LiveBuild::start(loader, settings, options, false)
    }
    pub fn state(&self) -> &BuildState {
        &self.state
    }
    pub fn revision(&self) -> u64 {
        self.catalog.revision
    }
    pub fn failed_files(&self) -> &[FailedFile] {
        &self.failures
    }
    pub async fn search_failed(
        &self,
        term: &str,
        case: crate::CaseSensitivity,
    ) -> Result<Vec<FailedFile>, Error> {
        let files = self.failures.clone();
        let term = term.to_owned();
        tokio::task::spawn_blocking(move || failure::search(&files, &term, case))
            .await
            .map_err(|e| Error::Storage(e.to_string()))?
    }
    /// Build on the current Tokio runtime, lending whole files from reusable worker buffers.
    /// Length and modification time are captured at open. Keep sources stable during a read.
    /// A later query that needs source bytes checks their version when reopening the file.
    pub async fn build(
        loader: L,
        settings: Settings,
        options: BuildOptions,
    ) -> Result<Self, Error> {
        Self::start(loader, settings, options)?.finish().await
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
        async move {
            LiveBuild::start(loader, settings, options, true)?
                .finish()
                .await
        }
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
