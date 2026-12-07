//! Asynchronous loader callbacks over borrowed file ranges.
mod build;
mod catalog;
mod compact;
mod delivery;
mod delta;
mod failure;
mod index_store;
mod input;
mod live;
mod mapped_catalog;
mod pack;
mod persist;
mod persist_codec;
mod relpath;
mod row_section;
mod shared;
pub use compact::{CompactPolicy, CompactSummary};
pub use delivery::{
    FileDelivery, FilePage, FileQuerySummary, FileResult, OwnedFileHit, OwnedFileResult,
    OwnedRawFallbackResult, RawFallbackResult, RawQueryOptions,
};
pub use delta::{DiscoveredFile, FileMutation, RefreshSummary};
pub use failure::{FailedFile, FailureKind};
pub(crate) use index_store::CollectionId;
pub use index_store::{FileIndex, FileIndexCacheBuilder, IndexLoader, RelationEdge};
pub use live::{BuildProgress, BuildState, FileChanges, FileEntry, FileStatus, LiveBuild};
pub use persist::{CacheOptions, OpenError};
pub(crate) use relpath::canonical_key;
pub use shared::{
    FileCollectionWriteGuard, FileIndexWriteGuard, SharedFileCollection, SharedFileIndex,
};
mod read;
mod tombstones;
mod workers;

use crate::{
    BuildOptions, Error, Record, Settings,
    index::Index,
    segmentation::{self, SegmentRange},
    storage::{SegmentBuilder, SegmentIndexes},
};

#[cfg(test)]
use crate::segmentation::RECORDS_PER_SEGMENT;
pub use catalog::{FileCatalog, FileHit, FileVersion, RecordHandle, RecordTags, RecordTagsIter};
use std::{
    future::Future,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

/// One opened file with the metadata and bytes shared by all records it emits.
#[derive(Clone, Copy)]
pub struct FileInput<'a> {
    pub path: &'a Path,
    pub version: FileVersion,
    pub bytes: &'a [u8],
}

pub use crate::query::file_filter::{ScanQuery, ScanResult};

/// Callbacks can run concurrently. Each worker owns its reusable scratch.
pub trait FileLoader: Send + Sync + 'static {
    /// Verify that this loader can populate and scan all declared custom FTS indexes
    /// (for example, that closure-based loaders such as `JsonLoader` have extractors attached).
    fn validate_custom_fts(&self, _fts_indexes: &[String]) -> Result<(), Error> {
        Ok(())
    }

    /// Apply any loader-carried settings overrides (such as `loader_version`) onto `settings`
    /// when reopening a collection inside [`FileIndex::open_with`].
    fn reconcile_reopen_settings(&self, _settings: &mut Settings) {}

    /// Append stable loader schema bytes that affect indexed event types.
    fn schema_fingerprint(&self, _out: &mut Vec<u8>) {}

    /// Default base for metadata paths in standalone collections.
    fn metadata_root(&self) -> Option<&std::path::Path> {
        None
    }
    type Scratch: Default + Send;

    /// Discover sources in bounded batches. Generic loaders define input order by send order.
    fn discover(&self, sender: Discovery) -> impl Future<Output = Result<(), Error>> + Send;

    /// Sort completed sources by path. Other loaders retain discovery order.
    fn path_order(&self) -> bool {
        false
    }

    /// Discover and lend records directly from the opened bytes. Emit absolute file ranges in
    /// ordinal order. Loader IDs may repeat within a file or across files.
    fn records(
        &self,
        input: FileInput<'_>,
        scratch: &mut Self::Scratch,
        emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Discover source files with their current `(len, modified, created)` metadata
    /// without reading file contents. Defaults to calling `discover` + `std::fs::metadata`.
    fn discover_metadata(&self) -> impl Future<Output = Result<Vec<DiscoveredFile>, Error>> + Send {
        delta::default_discover_metadata(self)
    }

    /// Parse an in-memory payload for `FileCollection::add(payload, id)`.
    /// Defaults to calling `records` with a synthetic path derived from `id`.
    fn inline_records(
        &self,
        id: &str,
        input: FileInput<'_>,
        scratch: &mut Self::Scratch,
        emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        let _ = id;
        self.records(input, scratch, emit)
    }

    /// Decode one already-read record slice and lend it as a structured [`Record`].
    /// Invoked during [`FileDelivery::Record`], [`FileDelivery::BytesAndRecord`], and
    /// [`FileCollection::load_value`].
    fn decode(
        &self,
        hit: FileHit<'_>,
        bytes: &[u8],
        scratch: &mut Self::Scratch,
        emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error>;

    /// Decode the candidate once, then evaluate its predicates and ordering using the same record.
    /// Defaults to delegating to [`FileLoader::decode`]; loaders may override for specialized
    /// scans.
    fn scan(
        &self,
        mut query: ScanQuery<'_>,
        bytes: &[u8],
        scratch: &mut Self::Scratch,
    ) -> impl Future<Output = Result<ScanResult, Error>> + Send {
        let text = query.take_scratch().expect("file scan worker");
        let mut outcome = None;
        let result = self.decode(query.hit().clone(), bytes, scratch, &mut |record| {
            outcome = Some(query.evaluate(record, text)?);
            Ok(())
        });
        async move {
            result?;
            outcome.ok_or_else(|| Error::Reader("loader decode emitted no record".into()))
        }
    }
}

/// The streaming writer registers persistent file metadata on the discovery thread.
enum DiscoverySender {
    Paths(tokio::sync::mpsc::Sender<Vec<PathBuf>>),
    Registered(
        Arc<live::Publisher>,
        tokio::sync::mpsc::Sender<input::SourcesBatch>,
    ),
}

/// Bounded source channel; a batch must contain at most 64 paths.
pub struct Discovery {
    tx: DiscoverySender,
    pub(super) workers: usize,
}

impl Discovery {
    /// Feed an already ordered iterator, giving even a small collection concurrent readers.
    pub async fn ordered(
        &self,
        files: impl ExactSizeIterator<Item = PathBuf> + Send,
    ) -> Result<(), Error> {
        let size = files.len().div_ceil(self.workers).clamp(1, read::BATCH);
        let mut files = files;
        while files.len() > 0 {
            self.send(files.by_ref().take(size).collect()).await?;
        }
        Ok(())
    }

    pub async fn send(&self, paths: Vec<PathBuf>) -> Result<(), Error> {
        self.check(&paths)?;
        match &self.tx {
            DiscoverySender::Paths(tx) => tx.send(paths).await.map_err(|_| Error::Cancelled),
            DiscoverySender::Registered(publisher, tx) => {
                let paths = publisher.register(paths)?.into();
                tx.send(paths).await.map_err(|_| Error::Cancelled)
            }
        }
    }

    pub fn blocking_send(&self, paths: Vec<PathBuf>) -> Result<(), Error> {
        self.check(&paths)?;
        match &self.tx {
            DiscoverySender::Paths(tx) => tx.blocking_send(paths).map_err(|_| Error::Cancelled),
            DiscoverySender::Registered(publisher, tx) => {
                let paths = publisher.register(paths)?.into();
                tx.blocking_send(paths).map_err(|_| Error::Cancelled)
            }
        }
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
    pub(crate) name: Option<Arc<str>>,
    pub(crate) path_root: Option<Arc<std::path::Path>>,
    pub(crate) loader: Arc<L>,
    pub(crate) catalog: Arc<FileCatalog>,
    pub(super) settings: Settings,
    pub(super) options: BuildOptions,
    pub(super) cache_options: CacheOptions,
    pub(crate) indexes: Vec<Index>,
    pub(crate) segments: Vec<SegmentRange>,
    pub(crate) workers: usize,
    pub(crate) build_stats: Option<crate::FileBuildStats>,
    state: BuildState,
    failures: Vec<FailedFile>,
}

impl<L> Clone for FileCollection<L> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            path_root: self.path_root.clone(),
            loader: self.loader.clone(),
            catalog: self.catalog.clone(),
            settings: self.settings.clone(),
            options: self.options,
            cache_options: self.cache_options,
            indexes: self.indexes.clone(),
            segments: self.segments.clone(),
            workers: self.workers,
            build_stats: self.build_stats,
            state: self.state.clone(),
            failures: self.failures.clone(),
        }
    }
}

impl<L: FileLoader> FileCollection<L> {
    /// Set the name exposed by `@record.collection` in this snapshot.
    pub fn with_name(mut self, name: impl Into<Arc<str>>) -> Self {
        self.name = Some(name.into());
        self
    }
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
    pub fn with_path_root(mut self, root: impl AsRef<std::path::Path>) -> Self {
        self.set_path_root(root);
        self
    }
    /// Override the loader's default base for relative metadata paths.
    pub fn set_path_root(&mut self, root: impl AsRef<Path>) {
        self.path_root = Some(relpath::metadata_root(root.as_ref()));
    }

    /// Explicit path root override configured via [`Self::set_path_root`] or [`Self::with_path_root`].
    pub fn path_root(&self) -> Option<&Path> {
        self.path_root.as_deref()
    }

    /// Build options passed when constructing or opening this collection.
    pub fn build_options(&self) -> BuildOptions {
        self.options
    }

    /// Number of sealed segments currently backing this collection.
    pub fn segments_len(&self) -> u32 {
        u32::try_from(self.segments.len()).expect("segment count fits u32")
    }

    /// True when discovered field paths are guaranteed exhaustive (neither capped nor `auto_fts == false`).
    pub fn seen_paths_complete(&self) -> bool {
        self.catalog.seen_paths_complete
    }

    /// Build or cache-open telemetry captured when this collection snapshot was created.
    pub fn build_stats(&self) -> Option<crate::FileBuildStats> {
        self.build_stats
    }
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

    /// File metadata and statuses as of this snapshot, including empty and failed sources.
    pub fn files(&self) -> impl Iterator<Item = FileEntry> + '_ {
        let len = self.catalog.sources.files.len();
        (0..len).filter_map(|i| self.catalog.file_entry(i))
    }

    /// Look up the current status of one disk file in this snapshot.
    pub fn file_entry(&self, path: &Path) -> Option<FileEntry> {
        let file = self.catalog.lookup_path(path)?;
        (file < self.catalog.sources.files.len())
            .then(|| self.catalog.file_entry(file))
            .flatten()
    }

    /// Logically delete one record by its stable handle.
    /// Returns `true` if the handle existed and was live, `false` if out of range or already
    /// deleted.
    pub fn delete_handle(&mut self, handle: RecordHandle) -> bool {
        let Some(range) = self.segments.get(handle.segment) else {
            return false;
        };
        if handle.slot >= range.count() {
            return false;
        }
        let catalog = Arc::make_mut(&mut self.catalog);
        let before = catalog.tombstones.deleted_count();
        let deleted = catalog.tombstones.mark_deleted(handle, range.count());
        if deleted {
            catalog.revision += 1;
            assert_eq!(catalog.tombstones.deleted_count(), before + 1);
        } else {
            assert_eq!(catalog.tombstones.deleted_count(), before);
        }
        deleted
    }

    /// Logically delete all live records matching `id`.
    /// Returns the number of newly deleted records (0 if none exist or all were already deleted).
    pub fn delete_by_id(&mut self, id: &str) -> u64 {
        let rows = self.catalog.rows_for_id(id);
        if rows.is_empty() {
            return 0;
        }
        let catalog = Arc::make_mut(&mut self.catalog);
        let before = catalog.tombstones.deleted_count();
        let mut newly_deleted = 0u64;
        for row in rows {
            let handle = catalog.sources.handle(row);
            let slots = catalog.sources.ranges[handle.segment].count();
            if catalog.tombstones.mark_deleted(handle, slots) {
                newly_deleted += 1;
            }
        }
        if newly_deleted > 0 {
            catalog.revision += 1;
        }
        assert_eq!(catalog.tombstones.deleted_count(), before + newly_deleted);
        newly_deleted
    }

    /// Logically delete an entire indexed or failed file and all records it emitted.
    /// Returns the number of newly deleted records (`None` if `path` is not an active file).
    pub fn remove_file(&mut self, path: impl AsRef<Path>) -> Option<u64> {
        let path = path.as_ref();
        let file = self.catalog.lookup_path(path)?;
        if file >= self.catalog.sources.files.len() || self.catalog.tombstones.is_file_removed(file)
        {
            return None;
        }
        let placed = self
            .catalog
            .placement(file)
            .map(|p| p.first..p.first + p.count);
        let failed = self
            .catalog
            .sources
            .files
            .failure(file, self.catalog.source_revision)
            .is_some();
        if placed.is_none() && !failed {
            return None;
        }
        let catalog = Arc::make_mut(&mut self.catalog);
        let newly_deleted = placed.map_or(0, |range| {
            catalog
                .tombstones
                .mark_range(&catalog.sources.ranges, range)
        });
        assert!(catalog.tombstones.mark_file_removed(file));
        catalog.revision += 1;
        if failed {
            let path = catalog.sources.files.file_path(file);
            self.failures
                .retain(|entry| entry.path.as_ref() != path.as_ref());
        }
        Some(newly_deleted)
    }

    /// Number of tombstoned (logically deleted) record slots still present in sealed segments.
    pub fn deleted_records(&self) -> u64 {
        let deleted = self.catalog.tombstones.deleted_count();
        assert!(deleted <= self.catalog.physical_len() as u64);
        deleted
    }

    pub fn failed_files(&self) -> &[FailedFile] {
        &self.failures
    }

    pub async fn search_failed(
        &self,
        term: &str,
        case: crate::CaseSensitivity,
    ) -> Result<Vec<FailedFile>, Error> {
        if term.is_empty() {
            return Err(Error::EmptyNeedle);
        }
        if !self.options.index_failed_as_raw_text {
            let files = self.failures.clone();
            let term = term.to_owned();
            return tokio::task::spawn_blocking(move || failure::search(&files, &term, case))
                .await
                .map_err(|e| Error::Storage(e.to_string()))?;
        }
        if !self.failures.iter().any(FailedFile::searchable) {
            return Ok(Vec::new());
        }
        let mut matched = std::collections::HashSet::new();
        let mut query = crate::Query::parse("@record.raw = true")?;
        query.terms.push(crate::Term::Fts {
            index: None,
            needle: term.to_owned(),
            case,
        });
        // Byte delivery also validates versions when a one-codepoint posting proves a match.
        self.query(query)
            .delivery(FileDelivery::Bytes)
            .raw(RawQueryOptions::default())
            .for_each_with_raw(
                |_| {},
                |result| {
                    if result.error.is_some() {
                        matched.insert(result.hit.path.into_owned());
                    }
                },
            )
            .await?;
        Ok(self
            .failures
            .iter()
            .filter(|f| matched.contains(f.path.as_ref()))
            .cloned()
            .collect())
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

    /// Start a live build backed by file mappings on the current Tokio runtime.
    /// # Safety
    /// Every discovered file must remain immutable throughout construction, queries,
    /// and any in-flight file reads after cancellation.
    pub unsafe fn start_mapped(
        loader: L,
        settings: Settings,
        options: BuildOptions,
    ) -> Result<LiveBuild<L>, Error> {
        LiveBuild::start(loader, settings, options, true)
    }

    /// Build using file mappings. The caller must control all writers to these inputs.
    /// # Safety
    /// Every discovered path must identify immutable contents throughout construction,
    /// queries, and in-flight file reads after cancellation. Use immutable snapshot paths.
    pub async unsafe fn build_mapped(
        loader: L,
        settings: Settings,
        options: BuildOptions,
    ) -> Result<Self, Error> {
        // The caller guarantees the same immutable inputs required by start_mapped.
        unsafe { Self::start_mapped(loader, settings, options) }?
            .finish()
            .await
    }

    pub fn catalog(&self) -> &FileCatalog {
        &self.catalog
    }

    /// Read live segment-local postings for the supplied identifiers in one target collection.
    #[allow(dead_code)] // Consumed by the next cross-collection planner.
    pub(crate) fn relation_slots(
        &self,
        path: &crate::Path,
        collection: &str,
        ids: &[&str],
    ) -> Result<Vec<crate::storage::Slots>, Error> {
        self.relation_slots_cancellable(path, collection, ids, &crate::CancelToken::none())
    }

    pub(crate) fn relation_slots_cancellable<S: AsRef<str>>(
        &self,
        path: &crate::Path,
        collection: &str,
        ids: &[S],
        cancel: &crate::CancelToken,
    ) -> Result<Vec<crate::storage::Slots>, Error> {
        self.relation_rows(path, collection, Some(ids), cancel)
    }

    /// Read live segment-local postings for all references to one collection.
    #[allow(dead_code)] // Consumed by the next cross-collection planner.
    pub(crate) fn relation_target_slots(
        &self,
        path: &crate::Path,
        collection: &str,
    ) -> Result<Vec<crate::storage::Slots>, Error> {
        self.relation_rows::<&str>(path, collection, None, &crate::CancelToken::none())
    }

    fn relation_rows<S: AsRef<str>>(
        &self,
        path: &crate::Path,
        collection: &str,
        ids: Option<&[S]>,
        cancel: &crate::CancelToken,
    ) -> Result<Vec<crate::storage::Slots>, Error> {
        let field = self
            .indexes
            .iter()
            .find(|i| matches!(&i.info.target, crate::IndexTarget::Field(p) if p == path))
            .and_then(|i| i.field_index())
            .ok_or(Error::InvalidPredicate("field is not indexed"))?;
        let mut rows = field.relation_rows(collection, ids, cancel)?;
        for (i, slots) in rows.iter_mut().enumerate() {
            slots.subtract(self.catalog.tombstones.segment(i));
        }
        Ok(rows)
    }

    /// Indexed field paths that have observed identifier (`Event::Id`) values.
    pub fn id_fields(&self) -> impl Iterator<Item = &crate::Path> {
        self.indexes.iter().filter_map(|i| match &i.info.target {
            crate::IndexTarget::Field(path) if i.field_index().is_some_and(|f| f.has_ids()) => {
                Some(path)
            }
            _ => None,
        })
    }

    /// Observed relation paths (indexed and unindexed) with their sorted target collection names.
    pub fn relations(&self) -> impl Iterator<Item = (&crate::Path, &[String])> {
        let indexed = self.indexes.iter().filter_map(|i| match &i.info.target {
            crate::IndexTarget::Field(path) => {
                let targets = i.field_index()?.relation_targets();
                (!targets.is_empty()).then_some((path, targets))
            }
            crate::IndexTarget::WholeRecord | crate::IndexTarget::Fts(_) => None,
        });
        let unindexed =
            self.catalog
                .seen_relations
                .iter()
                .filter_map(|(path, targets)| {
                    let is_indexed = self.indexes.iter().any(
                        |i| matches!(&i.info.target, crate::IndexTarget::Field(p) if p == path),
                    );
                    (!is_indexed && !targets.is_empty()).then_some((path, targets.as_slice()))
                });
        indexed.chain(unindexed)
    }

    pub fn indexes(&self) -> impl ExactSizeIterator<Item = &crate::IndexInfo> {
        self.indexes.iter().map(|i| &i.info)
    }

    /// Exact distinct-key, posting-membership, and byte-size inventory for every index.
    pub fn inventory(&self) -> Result<Vec<crate::diagnostics::IndexInventory>, Error> {
        self.indexes
            .iter()
            .map(crate::index::Index::inventory)
            .collect()
    }
}

pub(crate) mod scan;
pub(crate) mod schema_scan;

#[cfg(test)]
#[path = "files.test.rs"]
mod tests;

#[cfg(test)]
#[path = "publication.test.rs"]
mod publication_tests;

#[cfg(test)]
#[path = "tombstones.test.rs"]
mod tombstone_tests;

#[cfg(test)]
#[path = "delta.test.rs"]
mod delta_tests;

#[cfg(test)]
#[path = "persist.test.rs"]
mod persist_tests;

#[cfg(test)]
#[path = "index_store.test.rs"]
mod index_store_tests;

#[cfg(test)]
#[path = "shared.test.rs"]
mod shared_tests;
