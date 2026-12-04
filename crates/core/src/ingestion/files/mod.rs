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
pub use catalog::{FileCatalog, FileHit, FileVersion, RecordHandle};
use std::{
    future::Future,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

/// One opened source file with its captured metadata and full byte slice.
///
/// Passed to [`FileLoader::records`] and [`FileLoader::inline_records`]. All records emitted
/// from a single call share this `path`, `version`, and `bytes` buffer.
#[derive(Clone, Copy)]
pub struct FileInput<'a> {
    /// Source file path (or synthetic `<memory>/<id>` path for inline records).
    pub path: &'a Path,
    /// File length and timestamps captured from the opened file handle.
    pub version: FileVersion,
    /// Full file contents lent from a reusable worker buffer (or memory mapping).
    pub bytes: &'a [u8],
}

pub use crate::query::file_filter::{ScanQuery, ScanResult};

/// Format-specific ingestion, decoding, and candidate-scanning contract for [`FileCollection`].
///
/// Implement `FileLoader` to plug any on-disk file format (JSON, CSV, XML, Parquet, custom
/// binary logs, etc.) into `obj-core`'s indexing, caching, refresh, compaction, and query engine.
///
/// # Concurrency & Zero-Allocation Design
///
/// - Callbacks may execute concurrently across worker threads/tasks. Each worker owns one
///   reusable [`FileLoader::Scratch`] instance and passes `&mut Self::Scratch` into `records`,
///   `inline_records`, `decode`, and `scan` so parsers can reuse arena/layout buffers across
///   files without per-record heap allocation.
/// - **Single read, single parse:** During indexing, [`FileLoader::records`] receives the already
///   read `input.bytes` once and streams each record as `&dyn Record` (supporting both
///   [`Record::read`] and [`Record::read_fts`] on the same parsed view). During candidate
///   verification, [`FileLoader::scan`] receives the exact record byte slice once and evaluates
///   all predicates and sort keys on the same parsed view.
///
/// # Minimal Implementation
///
/// Only four items are required: [`Self::Scratch`], [`Self::discover`], [`Self::records`], and
/// [`Self::decode`]. The default [`Self::scan`] delegates directly to [`Self::decode`] and
/// evaluates all structured predicates, whole-record FTS, and custom named FTS terms via
/// [`ScanQuery::evaluate`]. Override [`Self::scan`] only when you want a specialized fast path
/// (for example, raw-span substring matching) using [`ScanQuery::evaluate_with_text`] and
/// [`crate::helpers::scan_fts`].
///
/// # Persistence & Custom FTS Hooks
///
/// - Override [`Self::schema_fingerprint`] if loader-level options (such as typed-field or
///   relation mappings) alter emitted [`Event`](crate::Event) types so persisted caches detect
///   schema drift on reopen.
/// - Override [`Self::validate_custom_fts`] if custom FTS indexes require runtime extractors to
///   be registered on the loader before building or reopening a cache.
/// - Override [`Self::reconcile_reopen_settings`] if the loader carries its own
///   [`Settings::loader_version`] override for [`FileIndex::open_with`].
///
/// # Example: Custom Loader with Named FTS and Fast Scan
///
/// ```no_run
/// use obj_core::{
///     BuildOptions, Error, Event, FileCollection, FileLoader, FtsSink, Query, Record, Settings,
///     Visitor,
///     helpers::{TextFinder, scan_fts, scan_str},
///     ingestion::{Discovery, FileHit, FileInput, ScanQuery, ScanResult},
/// };
/// use std::ops::Range;
/// use std::path::PathBuf;
///
/// struct KvLoader {
///     files: Vec<PathBuf>,
/// }
///
/// struct KvRecord<'a> {
///     key: &'a str,
///     value: &'a str,
/// }
///
/// impl Record for KvRecord<'_> {
///     fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
///         if emit(Event::Object)?.is_continue()
///             && emit(Event::Field("key", &self.key))?.is_continue()
///         {
///             let _ = emit(Event::Field("value", &self.value))?;
///         }
///         Ok(())
///     }
///
///     fn read_fts(&self, index: &str, sink: &mut FtsSink<'_>) -> Result<(), Error> {
///         if index == "keys" {
///             let _ = sink.emit(self.key)?;
///         }
///         Ok(())
///     }
/// }
///
/// fn parse_kv(bytes: &[u8]) -> Result<KvRecord<'_>, Error> {
///     let text = std::str::from_utf8(bytes).map_err(|e| Error::Reader(e.to_string()))?;
///     let (key, value) = text.split_once('=').unwrap_or((text, ""));
///     Ok(KvRecord { key: key.trim(), value: value.trim() })
/// }
///
/// impl FileLoader for KvLoader {
///     type Scratch = ();
///
///     async fn discover(&self, sender: Discovery) -> Result<(), Error> {
///         sender.ordered(self.files.clone().into_iter()).await
///     }
///
///     async fn records(
///         &self,
///         input: FileInput<'_>,
///         _scratch: &mut (),
///         mut emit: impl FnMut(Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
///     ) -> Result<(), Error> {
///         let rec = parse_kv(input.bytes)?;
///         emit(0..input.version.len, rec.key, &rec)
///     }
///
///     fn decode(
///         &self,
///         _hit: FileHit<'_>,
///         bytes: &[u8],
///         _scratch: &mut (),
///         emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
///     ) -> Result<(), Error> {
///         let rec = parse_kv(bytes)?;
///         emit(&rec)
///     }
///
///     async fn scan(
///         &self,
///         mut query: ScanQuery<'_>,
///         bytes: &[u8],
///         _scratch: &mut (),
///     ) -> Result<ScanResult, Error> {
///         let text = query.take_scratch().expect("scan worker scratch");
///         let rec = parse_kv(bytes)?;
///         query.evaluate_with_text(&rec, text, |index, finder: &TextFinder, buf| match index {
///             None => Ok(scan_str(finder, rec.key, buf.fold_mut())
///                 || scan_str(finder, rec.value, buf.fold_mut())),
///             Some(name) => scan_fts(&rec, name, finder, buf),
///         })
///     }
/// }
/// ```
pub trait FileLoader: Send + Sync + 'static {
    /// Verify that this loader can populate and scan every custom FTS index listed in
    /// `fts_indexes`.
    ///
    /// Called eagerly before building, streaming to cache, or opening a persisted collection.
    /// Closure-based loaders (such as `JsonLoader`) use this hook to fail fast with
    /// [`Error::UnknownFtsIndex`] (or [`OpenError::SchemaChanged`] on reopen) when a declared
    /// custom FTS index has no matching runtime extractor attached.
    fn validate_custom_fts(&self, _fts_indexes: &[String]) -> Result<(), Error> {
        Ok(())
    }

    /// Apply loader-carried settings overrides (such as [`Settings::loader_version`]) onto
    /// `settings` when reopening a collection inside [`FileIndex::open_with`].
    fn reconcile_reopen_settings(&self, _settings: &mut Settings) {}

    /// Append deterministic loader-schema bytes that affect indexed event types (for example,
    /// typed-field or relation declarations) into `out`.
    ///
    /// Included in the persisted manifest schema hash so reopening a cache whose loader schema
    /// changed fails fast with [`OpenError::SchemaChanged`].
    fn schema_fingerprint(&self, _out: &mut Vec<u8>) {}

    /// Optional default root directory used to format relative `@file.path` metadata in
    /// standalone [`FileCollection`] snapshots.
    fn metadata_root(&self) -> Option<&std::path::Path> {
        None
    }

    /// Per-worker reusable scratch space passed to `records`, `inline_records`, `decode`, and
    /// `scan`. Use `()` if your loader needs no scratch buffers.
    type Scratch: Default + Send;

    /// Discover source files and send them in bounded batches (at most 64 paths per batch)
    /// through `sender`.
    ///
    /// When [`Self::path_order`] is `false`, discovery send order defines logical input order.
    fn discover(&self, sender: Discovery) -> impl Future<Output = Result<(), Error>> + Send;

    /// Return `true` to sort completed files deterministically by path for logical input order.
    ///
    /// When `false` (the default), logical input order follows discovery send order.
    fn path_order(&self) -> bool {
        false
    }

    /// Parse one opened file and lend each record directly from `input.bytes`.
    ///
    /// Call `emit(byte_range, record_id, record)` in logical ordinal order within the file.
    /// `byte_range` must satisfy `range.start <= range.end <= input.version.len` and be unique
    /// within the file; `record_id` may repeat within or across files.
    fn records(
        &self,
        input: FileInput<'_>,
        scratch: &mut Self::Scratch,
        emit: impl FnMut(Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Discover source files together with their current [`FileVersion`] metadata without
    /// reading file contents.
    ///
    /// Used by [`FileCollection::refresh`]. Defaults to running [`Self::discover`] followed by
    /// parallel `std::fs::metadata` calls.
    fn discover_metadata(&self) -> impl Future<Output = Result<Vec<DiscoveredFile>, Error>> + Send {
        delta::default_discover_metadata(self)
    }

    /// Parse an in-memory payload for [`FileCollection::add`].
    ///
    /// Defaults to calling [`Self::records`] with a synthetic `<memory>/<id>` path.
    fn inline_records(
        &self,
        id: &str,
        input: FileInput<'_>,
        scratch: &mut Self::Scratch,
        emit: impl FnMut(Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        let _ = id;
        self.records(input, scratch, emit)
    }

    /// Decode one already-read record byte slice and lend it as a structured [`Record`].
    ///
    /// Invoked during [`FileDelivery::Record`], [`FileDelivery::BytesAndRecord`],
    /// [`FileCollection::load_value`], and the default [`FileLoader::scan`] implementation.
    fn decode(
        &self,
        hit: FileHit<'_>,
        bytes: &[u8],
        scratch: &mut Self::Scratch,
        emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error>;

    /// Verify a candidate record and extract any deferred sort keys from `bytes` in a single pass.
    ///
    /// The default implementation delegates to [`FileLoader::decode`] and calls
    /// [`ScanQuery::evaluate`], which handles structured predicates, whole-record FTS, and custom
    /// named FTS via [`Record::read_fts`]. Override this only to provide a faster text-matching
    /// callback via [`ScanQuery::evaluate_with_text`].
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

/// Bounded channel passed to [`FileLoader::discover`] for streaming discovered file paths.
///
/// Each batch sent via [`Self::send`] or [`Self::blocking_send`] must contain at most 64 paths.
pub struct Discovery {
    tx: DiscoverySender,
    pub(super) workers: usize,
}

impl Discovery {
    /// Stream an `ExactSizeIterator` of paths in worker-balanced batches (at most 64 paths each),
    /// giving even small collections concurrent reader parallelism.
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

    /// Asynchronously enqueue a batch of at most 64 paths, applying backpressure when full.
    ///
    /// Returns [`Error::Reader`] if `paths.len() > 64`, or [`Error::Cancelled`] if the build was
    /// cancelled.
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

    /// Synchronously enqueue a batch of at most 64 paths from a dedicated OS thread or
    /// `spawn_blocking` task.
    ///
    /// Returns [`Error::Reader`] if `paths.len() > 64`, or [`Error::Cancelled`] if the build was
    /// cancelled.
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

/// Immutable, `Arc`-backed file collection holding search indexes, catalog metadata, and its
/// [`FileLoader`].
///
/// Cloning a `FileCollection` is an `O(1)` copy-on-write snapshot so concurrent queries can run
/// against one snapshot while another clone is refreshed, compacted, or mutated.
pub struct FileCollection<L> {
    pub(crate) name: Option<Arc<str>>,
    pub(crate) path_root: Option<Arc<std::path::Path>>,
    pub(crate) loader: Arc<L>,
    pub(crate) catalog: Arc<FileCatalog>,
    pub(super) settings: Settings,
    pub(super) options: BuildOptions,
    pub(crate) indexes: Vec<Index>,
    pub(crate) segments: Vec<SegmentRange>,
    pub(crate) workers: usize,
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
            indexes: self.indexes.clone(),
            segments: self.segments.clone(),
            workers: self.workers,
            state: self.state.clone(),
            failures: self.failures.clone(),
        }
    }
}

impl<L: FileLoader> FileCollection<L> {
    /// Set the collection name exposed by `@record.collection` in this snapshot.
    pub fn with_name(mut self, name: impl Into<Arc<str>>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Return the collection name exposed by `@record.collection`, if configured.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Builder variant of [`Self::set_path_root`] overriding the base directory used for
    /// relative `@file.path` metadata.
    pub fn with_path_root(mut self, root: impl AsRef<std::path::Path>) -> Self {
        self.set_path_root(root);
        self
    }

    /// Override the loader's default base directory used to format relative `@file.path` metadata.
    pub fn set_path_root(&mut self, root: impl AsRef<Path>) {
        self.path_root = Some(relpath::metadata_root(root.as_ref()));
    }

    /// Start an asynchronous [`LiveBuild`] session on the current Tokio runtime.
    ///
    /// Callers can subscribe to progress updates and query intermediate snapshots while ingestion
    /// is still running, or await [`LiveBuild::finish`] for the completed collection.
    pub fn start(
        loader: L,
        settings: Settings,
        options: BuildOptions,
    ) -> Result<LiveBuild<L>, Error> {
        LiveBuild::start(loader, settings, options, false)
    }

    /// Build completion state recorded when this snapshot was captured.
    pub fn state(&self) -> &BuildState {
        &self.state
    }

    /// Monotonic snapshot revision, incremented on segment publication, refresh, deletion, and
    /// compaction.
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

    /// Diagnostics for files that failed to open, read, parse, or emit valid records.
    pub fn failed_files(&self) -> &[FailedFile] {
        &self.failures
    }

    /// Search readable failed files for literal substring `term` (with case sensitivity `case`).
    ///
    /// Uses raw fallback FTS postings when [`BuildOptions::index_failed_as_raw_text`] is enabled,
    /// or per-file bigram pruning plus direct file verification otherwise.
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

    /// Borrow the immutable [`FileCatalog`] for this snapshot (record counts, ID lookups, handles).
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

    /// Describe all logical indexes built for this collection: configured field indexes,
    /// followed by whole-record FTS (when enabled) and custom named FTS indexes.
    pub fn indexes(&self) -> impl ExactSizeIterator<Item = &crate::IndexInfo> {
        self.indexes.iter().map(|i| &i.info)
    }
}

pub(crate) mod scan;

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
