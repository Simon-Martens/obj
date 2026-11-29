//! Asynchronous loader callbacks over borrowed file ranges.
mod build;
mod catalog;
mod read;
mod workers;

use crate::{
    BuildOptions, Error, Query, Record, Settings, Term,
    helpers::TextFinder,
    index::Index,
    segmentation::{self, RECORDS_PER_SEGMENT, SegmentRange},
    storage::{DictionaryBackend, SegmentBuilder, SegmentIndexes},
};
use catalog::Sources;
pub use catalog::{Discovery, FileCatalog, FileHit, FileVersion};
use std::{future::Future, ops::Range, path::Path, sync::Arc};

/// One record's exact source window, valid across awaits in the receiving callback.
pub struct FileInput<'a> {
    pub path: &'a Path,
    pub range: Range<u64>,
    pub bytes: &'a [u8],
}

/// A zero-copy view of candidates in a bounded file batch.
pub struct Candidates<'a> {
    catalog: &'a FileCatalog,
    ordinals: &'a [usize],
    reader: &'a read::Reader,
}
impl Candidates<'_> {
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (FileHit<'_>, &[u8])> {
        self.ordinals
            .iter()
            .enumerate()
            .map(|(slot, &i)| (self.catalog.hit(i), self.reader.bytes(slot)))
    }
}

/// The whole request and the leaf being verified. Structured loaders can use matches_record.
pub struct ScanQuery<'a> {
    pub query: &'a Query<'a>,
    pub term: &'a Term<'a>,
    pub text: Option<&'a TextFinder>,
    pub(crate) bound: &'a crate::query::term::BoundTerm<'a>,
}
impl ScanQuery<'_> {
    pub fn matches_record(&self, record: &dyn Record, scratch: &mut String) -> Result<bool, Error> {
        self.bound.matches(record, scratch)
    }
}

/// Format-specific discovery, parsing and verification. Scratch belongs to one worker.
/// The generic sink result makes successful opening supply exactly one structured record.
/// The same loader can be called simultaneously from multiple Tokio workers.
pub trait FileLoader: Send + Sync + 'static {
    type Scratch: Default + Send;
    /// Emit an exact range for each record. Sink insertion order determines ordinal order.
    fn discover(&self, out: &mut Discovery) -> impl Future<Output = Result<(), Error>> + Send;
    /// Lend the parsed record and its unique collection-local ID to the sink. Computed sorts
    /// can call this again for the same locator and require the same ID.
    fn open<T: Send>(
        &self,
        input: FileInput<'_>,
        scratch: &mut Self::Scratch,
        emit: impl FnOnce(&str, &dyn Record) -> Result<T, Error> + Send,
    ) -> impl Future<Output = Result<T, Error>> + Send;
    /// Confirm the current leaf for each candidate. Set the corresponding flag for each match.
    /// Unset flags reject candidates. Use the same decoded values and case rules as ingestion.
    fn scan(
        &self,
        query: ScanQuery<'_>,
        candidates: Candidates<'_>,
        scratch: &mut Self::Scratch,
        matched: &mut [bool],
    ) -> impl Future<Output = Result<(), Error>> + Send;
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
    /// Build on the current Tokio runtime, reading ordinary files into reusable worker buffers.
    pub async fn build(
        loader: L,
        settings: Settings,
        options: BuildOptions,
    ) -> Result<Self, Error> {
        Self::construct(loader, settings, options, false).await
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
        Self::construct(loader, settings, options, true)
    }

    pub fn catalog(&self) -> &FileCatalog {
        &self.catalog
    }
    pub fn indexes(&self) -> impl ExactSizeIterator<Item = &crate::IndexInfo> {
        self.indexes.iter().map(|i| &i.info)
    }
}

impl Sources {
    fn input<'a>(&'a self, i: usize, bytes: &'a [u8]) -> FileInput<'a> {
        let row = self.rows()[i];
        FileInput {
            path: &self.source(row.file).path,
            range: row.start..row.end,
            bytes,
        }
    }
}

mod scan;

#[cfg(test)]
#[path = "files.test.rs"]
mod tests;
