//! Incremental file updates, file-less in-memory record addition, and metadata-diff `refresh()`.
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, RwLock},
    time::{Instant, SystemTime},
};

use tokio::sync::mpsc;

use super::{
    Discovery, FailedFile, FileCatalog, FileCollection, FileInput, FileLoader, FileVersion,
    RecordHandle,
    build::run_paths,
    catalog::{FileTable, Location, Placement, Routes, Row, Segment, Source},
    live::Publisher,
    persist_codec::{bytes_to_path, content_hash_64},
    relpath::{canonical_key, relative_path_cow},
};
use crate::{
    BuildOptions, Error, Record, Settings, segmentation,
    storage::{SegmentBuilder, SegmentIndexes},
};

const STAT_PARALLEL_THRESHOLD: usize = 256;
const STAT_WORKERS_MAX: usize = 16;

const _: () = {
    assert!(STAT_PARALLEL_THRESHOLD > 0);
    assert!(STAT_WORKERS_MAX > 0);
};

/// Source file path and captured OS metadata returned by [`FileLoader::discover_metadata`]
/// without reading file contents.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredFile {
    /// Absolute or loader-canonical path to the source file.
    pub path: PathBuf,
    /// File length and timestamps read from filesystem metadata.
    pub version: FileVersion,
}

/// Explicit file-level mutations applied atomically via [`FileCollection::apply_changes`].
#[derive(Clone, Debug, Default)]
pub struct FileMutation {
    /// Newly created file paths to ingest (existing paths are treated as updates).
    pub added: Vec<PathBuf>,
    /// Modified file paths whose old slots should be tombstoned and replaced with fresh segments.
    pub updated: Vec<PathBuf>,
    /// Deleted file paths whose slots and failure diagnostics should be removed.
    pub removed: Vec<PathBuf>,
}

/// Counts and wall-clock timing reported by [`FileCollection::apply_changes`],
/// [`FileCollection::add_file`], [`FileCollection::update_file`], and [`FileCollection::refresh`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RefreshSummary {
    /// New files ingested.
    pub files_added: u64,
    /// Existing files whose contents changed and were re-indexed.
    pub files_updated: u64,
    /// Previously tracked files removed from the collection.
    pub files_removed: u64,
    /// Tracked files whose metadata (or content hash) matched with no changes.
    pub files_unchanged: u64,
    /// Files whose `mtime` changed without changing bytes (metadata updated, zero re-indexing).
    pub files_metadata_only: u64,
    /// Added or updated files that failed ingestion and were recorded in `failed_files`.
    pub files_failed: u64,
    /// New record slots appended into fresh delta segments.
    pub records_added: u64,
    /// Previous record slots tombstoned for removed or updated files.
    pub records_deleted: u64,
    /// New sealed delta segments appended to the collection.
    pub segments_added: u32,
    /// Total wall-clock duration of the mutation/refresh in nanoseconds.
    pub elapsed_ns: u128,
}

/// Active non-inline file handle used when normalizing and applying file mutations.
#[derive(Clone, Copy)]
struct ActiveFile {
    id: usize,
}

/// Deduplicated and classified file paths ready for atomic delta ingestion.
struct NormalizedMutation {
    added: Vec<PathBuf>,
    updated: Vec<PathBuf>,
    removed: Vec<PathBuf>,
}

impl NormalizedMutation {
    fn is_empty(&self) -> bool {
        self.added.is_empty() && self.updated.is_empty() && self.removed.is_empty()
    }
}

/// Sealed delta segments and metadata produced by ingesting a batch of paths.
pub(super) struct IngestedDelta {
    seen: crate::storage::paths::SeenPathTrie,
    pub files: FileTable,
    pub chunks: Vec<Arc<Segment>>,
    pub failures: Vec<FailedFile>,
}

/// Sealed inline delta segments for one file-less in-memory payload.
pub(super) struct InlineDelta {
    seen: crate::storage::paths::SeenPathTrie,
    pub source: Source,
    pub segments: Vec<Arc<Segment>>,
    pub count: usize,
    pub range_order: Option<Box<[usize]>>,
}

/// Default `FileLoader::discover_metadata` implementation using `discover` + `std::fs::metadata`.
pub(super) async fn default_discover_metadata<L: FileLoader + ?Sized>(
    loader: &L,
) -> Result<Vec<DiscoveredFile>, Error> {
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
    let (tx, mut rx) = mpsc::channel(workers * 2);
    let drain = tokio::spawn(async move {
        let mut paths = Vec::new();
        while let Some(batch) = rx.recv().await {
            paths.extend(batch);
        }
        paths
    });
    let discover_result = loader
        .discover(Discovery {
            tx: super::DiscoverySender::Paths(tx),
            workers,
        })
        .await;
    let paths = drain.await.map_err(|e| Error::Storage(e.to_string()))?;
    discover_result?;
    let total = paths.len();
    let discovered = tokio::task::spawn_blocking(move || stat_paths(paths))
        .await
        .map_err(|e| Error::Storage(e.to_string()))??;
    assert!(discovered.len() <= total);
    Ok(discovered)
}

fn stat_paths(paths: Vec<PathBuf>) -> Result<Vec<DiscoveredFile>, Error> {
    if paths.len() <= STAT_PARALLEL_THRESHOLD {
        return stat_chunk(&paths);
    }
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, STAT_WORKERS_MAX);
    let chunk_size = paths.len().div_ceil(workers).max(1);
    assert!(chunk_size > 0);
    let parts = std::thread::scope(|scope| {
        let handles: Vec<_> = paths
            .chunks(chunk_size)
            .map(|chunk| scope.spawn(move || stat_chunk(chunk)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("stat worker panicked"))
            .collect::<Result<Vec<_>, Error>>()
    })?;
    let mut out = Vec::with_capacity(paths.len());
    for part in parts {
        out.extend(part);
    }
    assert!(out.len() <= paths.len());
    Ok(out)
}

fn stat_chunk(paths: &[PathBuf]) -> Result<Vec<DiscoveredFile>, Error> {
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let modified = meta.modified()?;
        out.push(DiscoveredFile {
            path: path.clone(),
            version: FileVersion {
                len: meta.len(),
                modified,
                created: meta.created().ok(),
            },
        });
    }
    assert!(out.len() <= paths.len());
    Ok(out)
}

pub(super) async fn ingest_paths_into_delta<L: FileLoader>(
    loader: Arc<L>,
    settings: Settings,
    options: BuildOptions,
    path_order: bool,
    paths: Vec<PathBuf>,
) -> Result<IngestedDelta, Error> {
    assert!(!paths.is_empty());
    let publisher = Arc::new(Publisher::new(settings, options, false, path_order));
    publisher
        .unobserved
        .store(true, std::sync::atomic::Ordering::Relaxed);
    run_paths(loader, publisher.clone(), paths).await?;
    let state = publisher.state.lock().unwrap();
    let delta = IngestedDelta {
        seen: publisher.seen.lock().unwrap().clone(),
        files: state.files.clone(),
        chunks: state.chunks.clone(),
        failures: state.failures.clone(),
    };
    assert!(delta.files.len() > 0);
    Ok(delta)
}

pub(super) fn clone_segment_with_file_map(
    segment: &Segment,
    disk_id: u64,
    map_file: impl Fn(usize) -> usize,
) -> Arc<Segment> {
    assert_eq!(segment.rows.len(), segment.indexes.count as usize);
    let rows = match &segment.rows {
        super::mapped_catalog::SegmentRows::Mapped(rows) if disk_id == segment.disk_id => {
            super::mapped_catalog::SegmentRows::Mapped(rows.clone())
        }
        rows => super::mapped_catalog::SegmentRows::Owned(rows.to_owned_remapped(map_file)),
    };
    assert_eq!(rows.len(), segment.rows.len());
    Arc::new(Segment {
        disk_id,
        rows,
        indexes: segment.indexes.clone(),
    })
}

pub(super) fn clone_source_for_revision(
    source: &Source,
    revision: u64,
    first_offset: usize,
) -> Source {
    let placed = source.placed.get().map(|p| {
        OnceLock::from(Placement {
            first: p.first + first_offset,
            count: p.count,
            revision,
            range_order: p.range_order.clone(),
        })
    });
    let failure = source
        .failure
        .get()
        .map(|f| OnceLock::from(Box::new((revision, f.1.clone()))));
    let opened = source.opened.get().map(|_| OnceLock::from(revision));
    let cloned = Source {
        path: source.path.clone(),
        inline_bytes: source.inline_bytes.clone(),
        version: source
            .version
            .get()
            .copied()
            .map(OnceLock::from)
            .unwrap_or_default(),
        content_hash: source
            .content_hash
            .get()
            .copied()
            .map(OnceLock::from)
            .unwrap_or_default(),
        mapping: Default::default(),
        opened: opened.unwrap_or_default(),
        placed: placed.unwrap_or_default(),
        failure: failure.unwrap_or_default(),
    };
    assert_eq!(cloned.path, source.path);
    assert_eq!(cloned.is_inline(), source.is_inline());
    cloned
}

/// Look up active non-inline file handles only for paths referenced by `mutation`
/// (`O(|mutation|)`).
fn lookup_active_paths(
    catalog: &FileCatalog,
    mutation: &FileMutation,
) -> HashMap<PathBuf, ActiveFile> {
    let table = &catalog.sources.files;
    let mut active = HashMap::new();
    let all_paths = mutation
        .added
        .iter()
        .chain(&mutation.updated)
        .chain(&mutation.removed);
    for path in all_paths {
        if active.contains_key(path) {
            continue;
        }
        let Some(id) = catalog.lookup_path(path) else {
            continue;
        };
        if id >= table.len() || catalog.tombstones.is_file_removed(id) {
            continue;
        }
        if table.is_inline(id) {
            continue;
        }
        if catalog.placement(id).is_some() || table.failure(id, catalog.source_revision).is_some() {
            active.insert(path.clone(), ActiveFile { id });
        }
    }
    assert!(active.len() <= table.len());
    active
}

/// Indexed file whose length matches the catalog but requires a 2-tier content-hash check
/// because its `mtime` changed (e.g. `touch`) or falls in the racy-edit window (`mtime >=
/// saved_at`).
struct HashCandidate {
    id: usize,
    path: PathBuf,
    version: FileVersion,
    expected_hash: u64,
    mtime_changed: bool,
}

/// Outcome of verifying `HashCandidate` bytes on disk before deciding whether to re-index.
#[derive(Default)]
struct VerifiedCandidates {
    metadata_only: Vec<(usize, FileVersion)>,
    racy_unchanged: u64,
    updated: Vec<PathBuf>,
    removed: Vec<PathBuf>,
}

/// Classify one active file against discovered metadata, routing racy/touched same-length files
/// to 2-tier hash verification without opening clean files.
fn classify_active_file(
    id: usize,
    table: &FileTable,
    is_indexed: bool,
    disc: Option<FileVersion>,
    saved_at: Option<SystemTime>,
    mutation: &mut FileMutation,
    candidates: &mut Vec<HashCandidate>,
) -> bool {
    let Some(version) = disc else {
        mutation.removed.push(table.file_path(id).into_owned());
        return false;
    };
    let prev = table.version(id);
    if is_indexed && prev.is_some_and(|p| p.len == version.len) {
        let prev = prev.unwrap();
        let mtime_changed = prev.modified != version.modified;
        let is_racy = saved_at.is_some_and(|t| version.modified >= t);
        if !mtime_changed && !is_racy {
            return true;
        }
        if let Some(expected_hash) = table.content_hash(id) {
            candidates.push(HashCandidate {
                id,
                path: table.file_path(id).into_owned(),
                version,
                expected_hash,
                mtime_changed,
            });
            return false;
        }
    }
    mutation.updated.push(table.file_path(id).into_owned());
    false
}

fn discovered_key<'a>(base_norm: Option<&Path>, path: &'a Path) -> Cow<'a, Path> {
    if let Some(base) = base_norm
        && let Ok(rel) = relative_path_cow(base, path)
    {
        return rel;
    }
    canonical_key(path)
}

fn active_key<'a>(table: &'a FileTable, id: usize, base_norm: Option<&Path>) -> Cow<'a, Path> {
    if let Some(base) = table.base()
        && id < base.file_count()
    {
        return Cow::Borrowed(bytes_to_path(base.raw_path_bytes(id)).expect("valid path"));
    }
    discovered_key(base_norm, &table.delta_source(id).path)
}

/// Diff `discovered` metadata against active non-inline catalog sources without opening clean
/// files.
fn diff_discovered_files(
    catalog: &FileCatalog,
    discovered: &[DiscoveredFile],
) -> (FileMutation, Vec<HashCandidate>, u64) {
    let table = &catalog.sources.files;
    let base_norm = table.base().map(|b| b.base_norm());
    let mut disc_map: HashMap<Cow<'_, Path>, (usize, FileVersion, bool)> =
        HashMap::with_capacity(discovered.len());
    for (idx, entry) in discovered.iter().enumerate() {
        disc_map.insert(
            discovered_key(base_norm, entry.path.as_path()),
            (idx, entry.version, false),
        );
    }
    let all_unique = disc_map.len() == discovered.len();
    let mut matched = vec![false; if all_unique { discovered.len() } else { 0 }];
    let saved_at = catalog.saved_at;
    let mut active_count = 0u64;
    let mut mutation = FileMutation::default();
    let mut candidates = Vec::new();
    let mut unchanged = 0u64;
    for id in 0..table.len() {
        if catalog.tombstones.is_file_removed(id) || table.is_inline(id) {
            continue;
        }
        let is_indexed = catalog.placement(id).is_some();
        let is_failed = !is_indexed && table.failure(id, catalog.source_revision).is_some();
        if !is_indexed && !is_failed {
            continue;
        }
        active_count += 1;
        let key = active_key(table, id, base_norm);
        let disc = disc_map.get_mut(&key).map(|entry| {
            entry.2 = true;
            if all_unique {
                matched[entry.0] = true;
            }
            entry.1
        });
        if classify_active_file(
            id,
            table,
            is_indexed,
            disc,
            saved_at,
            &mut mutation,
            &mut candidates,
        ) {
            unchanged += 1;
        }
    }
    for (idx, entry) in discovered.iter().enumerate() {
        let was_seen = if all_unique {
            matched[idx]
        } else {
            disc_map[&discovered_key(base_norm, entry.path.as_path())].2
        };
        if !was_seen {
            mutation.added.push(entry.path.clone());
        }
    }
    assert_eq!(
        unchanged
            + candidates.len() as u64
            + mutation.updated.len() as u64
            + mutation.removed.len() as u64,
        active_count
    );
    (mutation, candidates, unchanged)
}

/// Read only dirty-candidate or racy-edit files and compare their 64-bit content fingerprint.
fn verify_hash_candidates(candidates: Vec<HashCandidate>) -> VerifiedCandidates {
    let total = candidates.len();
    let mut out = VerifiedCandidates::default();
    for cand in candidates {
        match std::fs::read(&cand.path) {
            Ok(bytes)
                if bytes.len() as u64 == cand.version.len
                    && content_hash_64(&bytes) == cand.expected_hash =>
            {
                if cand.mtime_changed {
                    out.metadata_only.push((cand.id, cand.version));
                } else {
                    out.racy_unchanged += 1;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                out.removed.push(cand.path);
            }
            Ok(_) | Err(_) => out.updated.push(cand.path),
        }
    }
    assert_eq!(
        out.metadata_only.len()
            + out.racy_unchanged as usize
            + out.updated.len()
            + out.removed.len(),
        total
    );
    out
}

/// Ensure `routes` has a unique `Arc` owner before mutating so shared snapshots remain isolated.
fn detach_routes(routes: &mut Arc<RwLock<Routes>>) -> &mut Routes {
    if Arc::strong_count(routes) > 1 {
        let cloned = routes.read().unwrap().clone();
        *routes = Arc::new(RwLock::new(cloned));
    }
    assert_eq!(Arc::strong_count(routes), 1);
    Arc::get_mut(routes)
        .expect("unique routes owner")
        .get_mut()
        .expect("unpoisoned routes lock")
}

fn normalize_mutation(
    mutation: FileMutation,
    active: &HashMap<PathBuf, ActiveFile>,
) -> NormalizedMutation {
    let mut write_paths = Vec::new();
    let mut seen_writes = HashSet::new();
    for path in mutation.added.into_iter().chain(mutation.updated) {
        if seen_writes.insert(path.clone()) {
            write_paths.push(path);
        }
    }
    let mut added = Vec::new();
    let mut updated = Vec::new();
    for path in write_paths {
        if active.contains_key(&path) {
            updated.push(path);
        } else {
            added.push(path);
        }
    }
    let mut removed = Vec::new();
    let mut seen_removed = HashSet::new();
    for path in mutation.removed {
        if !seen_writes.contains(&path)
            && active.contains_key(&path)
            && seen_removed.insert(path.clone())
        {
            removed.push(path);
        }
    }
    assert_eq!(seen_writes.len(), added.len() + updated.len());
    assert!(removed.len() <= active.len());
    NormalizedMutation {
        added,
        updated,
        removed,
    }
}

fn tombstone_old_files(
    catalog: &mut FileCatalog,
    failures: &mut Vec<FailedFile>,
    paths: &[PathBuf],
    active: &HashMap<PathBuf, ActiveFile>,
) -> u64 {
    let mut deleted = 0u64;
    let mut removed_paths: HashSet<PathBuf> = HashSet::with_capacity(paths.len());
    for path in paths {
        let info = active[path];
        removed_paths.insert(catalog.sources.files.file_path(info.id).into_owned());
        if let Some(placed) = catalog.placement(info.id) {
            let range = placed.first..placed.first + placed.count;
            deleted += catalog
                .tombstones
                .mark_range(&catalog.sources.ranges, range);
        }
        assert!(catalog.tombstones.mark_file_removed(info.id));
    }
    if !removed_paths.is_empty() {
        failures.retain(|f| !removed_paths.contains(f.path.as_ref()));
    }
    assert!(deleted <= catalog.tombstones.deleted_count());
    deleted
}

fn append_ingested_delta(
    catalog: &mut FileCatalog,
    routes: &mut Routes,
    failures: &mut Vec<FailedFile>,
    delta: IngestedDelta,
) -> Result<(u64, u32), Error> {
    let mut seen = crate::storage::paths::SeenPathTrie::from_paths_and_relations(
        &catalog.seen_paths,
        &catalog.seen_relations,
    );
    seen.merge(&delta.seen);
    catalog.seen_paths = seen.to_paths().into();
    catalog.seen_relations = seen.to_relations().into();
    let base_file_id = catalog.sources.files.len();
    let base_physical = catalog.physical_len();
    let stamp = catalog.source_revision;
    for local_id in 0..delta.files.len() {
        let source =
            clone_source_for_revision(delta.files.delta_source(local_id), stamp, base_physical);
        let new_file_id = catalog.sources.files.len();
        routes.paths.insert(source.path.clone(), new_file_id);
        catalog.sources.files.push_detached(source);
    }
    let mut records_added = 0u64;
    let segments_added = u32::try_from(delta.chunks.len()).map_err(|_| Error::TooManySegments)?;
    for chunk in &delta.chunks {
        let disk_id = catalog.next_segment_id;
        catalog.next_segment_id += 1;
        assert!(disk_id > 0);
        let remapped = clone_segment_with_file_map(chunk, disk_id, |id| id + base_file_id);
        for (physical, slot) in (catalog.physical_len()..).zip(0..remapped.indexes.count) {
            let id = remapped.rows.shared_id(slot);
            if routes.index_id(&id, physical)
                || catalog
                    .sources
                    .files
                    .base()
                    .is_some_and(|base| base.contains_id(&id, &catalog.sources))
            {
                catalog.has_duplicate_ids = true
            }
        }
        records_added += remapped.rows.len() as u64;
        segmentation::append(&mut catalog.sources.ranges, remapped.indexes.count)?;
        catalog.sources.push_chunk(remapped);
        catalog.tombstones.push_segment();
    }
    failures.extend(delta.failures);
    assert_eq!(catalog.sources.chunks.len(), catalog.sources.ranges.len());
    assert_eq!(
        catalog.sources.chunks.len(),
        catalog.tombstones.segment_count()
    );
    Ok((records_added, segments_added))
}

/// Shared open segment for inline additions and multi-source compaction.
pub(super) struct InlineBuilder<'a> {
    builder: SegmentBuilder<'a>,
    index: SegmentIndexes,
    rows: Vec<Row>,
    limits: (u32, usize),
    pub(super) seen: crate::storage::paths::SeenPathTrie,
    pub(super) segments: Vec<Arc<Segment>>,
}

impl<'a> InlineBuilder<'a> {
    pub(super) fn new(settings: &'a Settings, options: BuildOptions) -> Result<Self, Error> {
        let mut builder = SegmentBuilder::new(settings);
        let index = builder.start();
        Ok(Self {
            builder,
            index,
            rows: Vec::new(),
            seen: Default::default(),
            segments: Vec::new(),
            limits: (
                options.resolve_segment_records()?,
                options.resolve_segment_bytes()?,
            ),
        })
    }

    pub(super) fn seal(&mut self) {
        if self.rows.is_empty() {
            return;
        }
        let index = std::mem::replace(&mut self.index, self.builder.empty_indexes());
        self.segments.push(Arc::new(Segment {
            disk_id: 0,
            rows: super::mapped_catalog::SegmentRows::Owned(std::mem::take(&mut self.rows)),
            indexes: self.builder.finish(index, false),
        }));
    }

    pub(super) async fn parse<L: FileLoader>(
        &mut self,
        loader: &L,
        scratch: &mut L::Scratch,
        input: FileInput<'_>,
        file: usize,
        id: &str,
    ) -> Result<(usize, Option<Box<[usize]>>), Error> {
        let mut ranges = Vec::new();
        let len = input.version.len;
        let mut callback_error = None;
        let parsed = loader
            .inline_records(id, input, scratch, |range, name, record| {
                let result = (|| {
                    if range.start > range.end || range.end > len {
                        return Err(Error::InvalidRecordRange);
                    }
                    self.builder
                        .add_file_record(&mut self.index, record, &mut self.seen)?;
                    ranges.push((range.start, range.end));
                    self.rows.push(Row {
                        id: name.into(),
                        loc: Location {
                            file,
                            start: range.start,
                            end: range.end,
                        },
                    });
                    if self.index.count == self.limits.0
                        || self.builder.staging_bytes() >= self.limits.1
                    {
                        self.seal();
                    }
                    Ok(())
                })();
                if let Err(error) = &result {
                    callback_error = Some(error.clone());
                }
                result
            })
            .await;
        callback_error.map_or(parsed, Err)?;
        Ok((ranges.len(), validate_record_ranges(&ranges)?))
    }
}

pub(super) fn validate_record_ranges(rows: &[(u64, u64)]) -> Result<Option<Box<[usize]>>, Error> {
    if rows.len() <= 1 {
        return Ok(None);
    }
    let mut ranges: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(i, &(start, end))| (start, end, i))
        .collect();
    let sorted = ranges.is_sorted();
    if !sorted {
        ranges.sort_unstable();
    }
    if ranges
        .windows(2)
        .any(|w| w[0].0 == w[1].0 && w[0].1 == w[1].1)
    {
        return Err(Error::InvalidRecordRange);
    }
    assert_eq!(ranges.len(), rows.len());
    Ok((!sorted).then(|| ranges.into_iter().map(|r| r.2).collect()))
}

pub(super) async fn build_inline_delta<L: FileLoader>(
    loader: &L,
    settings: &Settings,
    options: BuildOptions,
    file_id: usize,
    id: &str,
    path: Arc<Path>,
    bytes: Arc<[u8]>,
) -> Result<InlineDelta, Error> {
    let version = FileVersion {
        len: bytes.len() as u64,
        modified: SystemTime::UNIX_EPOCH,
        created: None,
    };
    let mut builder = InlineBuilder::new(settings, options)?;
    let input = FileInput {
        path: &path,
        version,
        bytes: &bytes,
    };
    let (count, range_order) = builder
        .parse(loader, &mut L::Scratch::default(), input, file_id, id)
        .await?;
    builder.seal();
    let source = Source::new_inline(path, bytes);
    assert!(source.version.set(version).is_ok());
    Ok(InlineDelta {
        seen: builder.seen,
        source,
        segments: builder.segments,
        count,
        range_order,
    })
}

impl<L: FileLoader> FileCollection<L> {
    pub(super) fn require_unmapped(&self) -> Result<(), Error> {
        if self.catalog.sources.mapped {
            return Err(Error::Reader(
                "incremental updates are not supported on build_mapped collections".into(),
            ));
        }
        assert!(!self.catalog.sources.mapped);
        Ok(())
    }

    pub(super) fn rebuild_indexes(&mut self) {
        self.segments = self.catalog.sources.ranges.clone();
        self.indexes = SegmentIndexes::assemble(
            self.settings.clone(),
            self.catalog
                .sources
                .chunks
                .iter()
                .map(|s| s.indexes.clone())
                .collect(),
            None,
        );
        assert_eq!(self.segments.len(), self.catalog.sources.chunks.len());
        assert_eq!(self.segments.len(), self.catalog.tombstones.segment_count());
    }

    /// Apply added, updated, and removed files atomically by tombstoning old slots
    /// and appending fresh sealed delta segment(s) for added/updated files.
    pub async fn apply_changes(&mut self, mutation: FileMutation) -> Result<RefreshSummary, Error> {
        let started = Instant::now();
        self.require_unmapped()?;
        let active = lookup_active_paths(&self.catalog, &mutation);
        let norm = normalize_mutation(mutation, &active);
        if norm.is_empty() {
            return Ok(RefreshSummary {
                elapsed_ns: started.elapsed().as_nanos(),
                ..Default::default()
            });
        }
        let to_ingest: Vec<PathBuf> = norm.added.iter().chain(&norm.updated).cloned().collect();
        let ingested = if to_ingest.is_empty() {
            None
        } else {
            Some(
                ingest_paths_into_delta(
                    self.loader.clone(),
                    self.settings.clone(),
                    self.options,
                    self.catalog.path_order,
                    to_ingest,
                )
                .await?,
            )
        };
        let mut summary = self.commit_file_delta(&norm, &active, ingested)?;
        summary.elapsed_ns = started.elapsed().as_nanos();
        Ok(summary)
    }

    fn commit_file_delta(
        &mut self,
        norm: &NormalizedMutation,
        active: &HashMap<PathBuf, ActiveFile>,
        ingested: Option<IngestedDelta>,
    ) -> Result<RefreshSummary, Error> {
        let files_failed = ingested.as_ref().map_or(0, |d| d.failures.len() as u64);
        let to_tombstone: Vec<PathBuf> =
            norm.removed.iter().chain(&norm.updated).cloned().collect();
        let catalog = Arc::make_mut(&mut self.catalog);
        let records_deleted =
            tombstone_old_files(catalog, &mut self.failures, &to_tombstone, active);
        let mut routes_arc = std::mem::take(&mut catalog.routes);
        let (records_added, segments_added) = match ingested {
            Some(delta) => {
                let routes = detach_routes(&mut routes_arc);
                append_ingested_delta(catalog, routes, &mut self.failures, delta)?
            }
            None => (0, 0),
        };
        catalog.routes = routes_arc;
        catalog.bases = OnceLock::new();
        catalog.revision += 1;
        catalog.saved_at = Some(SystemTime::now());
        self.rebuild_indexes();
        assert_eq!(self.segments.len(), self.catalog.sources.chunks.len());
        Ok(RefreshSummary {
            files_added: norm.added.len() as u64,
            files_updated: norm.updated.len() as u64,
            files_removed: norm.removed.len() as u64,
            files_unchanged: 0,
            files_metadata_only: 0,
            files_failed,
            records_added,
            records_deleted,
            segments_added,
            elapsed_ns: 0,
        })
    }

    /// Convenience wrapper: add a single new file (or update it if already indexed).
    pub async fn add_file(&mut self, path: impl Into<PathBuf>) -> Result<RefreshSummary, Error> {
        let path = path.into();
        assert!(!path.as_os_str().is_empty());
        self.apply_changes(FileMutation {
            added: vec![path],
            ..Default::default()
        })
        .await
    }

    /// Convenience wrapper: re-ingest an existing file into a delta segment and tombstone its old
    /// slots.
    pub async fn update_file(&mut self, path: impl Into<PathBuf>) -> Result<RefreshSummary, Error> {
        let path = path.into();
        assert!(!path.as_os_str().is_empty());
        self.apply_changes(FileMutation {
            updated: vec![path],
            ..Default::default()
        })
        .await
    }

    /// Walk the loader's sources via `discover_metadata`, diff `(len, modified)` against the
    /// catalog
    /// with racy-edit (`mtime >= saved_at`) and 2-tier content-hash verification, and call
    /// `apply_changes` only for genuinely added, modified, or removed files.
    /// Never calls `File::open()` on clean unchanged files.
    pub async fn refresh(&mut self) -> Result<RefreshSummary, Error> {
        let started = Instant::now();
        let refresh_wall = SystemTime::now();
        self.require_unmapped()?;
        let discovered = self.loader.discover_metadata().await?;
        let (mut mutation, candidates, unchanged) =
            diff_discovered_files(&self.catalog, &discovered);
        let verified = if candidates.is_empty() {
            VerifiedCandidates::default()
        } else {
            tokio::task::spawn_blocking(move || verify_hash_candidates(candidates))
                .await
                .map_err(|e| Error::Storage(e.to_string()))?
        };
        let metadata_only = verified.metadata_only.len() as u64;
        if !verified.metadata_only.is_empty() || verified.racy_unchanged > 0 {
            let catalog = Arc::make_mut(&mut self.catalog);
            if !verified.metadata_only.is_empty() {
                catalog
                    .sources
                    .files
                    .update_versions(&verified.metadata_only);
            }
            if catalog.saved_at.is_none_or(|prev| refresh_wall > prev) {
                catalog.saved_at = Some(refresh_wall);
            }
        }
        mutation.updated.extend(verified.updated);
        mutation.removed.extend(verified.removed);
        let mut summary = self.apply_changes(mutation).await?;
        summary.files_unchanged = unchanged + verified.racy_unchanged;
        summary.files_metadata_only = metadata_only;
        summary.elapsed_ns = started.elapsed().as_nanos();
        assert!(summary.files_unchanged >= unchanged);
        Ok(summary)
    }

    /// Index an in-memory payload directly into a sealed delta segment without a backing disk file.
    ///
    /// Uses [`FileLoader::inline_records`] to parse `payload` and retains `payload` in memory so
    /// `FileLoader::scan` and `FileDelivery::Bytes` work without filesystem I/O.
    /// Returns the [`RecordHandle`]s of the newly indexed records.
    pub async fn add(
        &mut self,
        payload: impl Into<Vec<u8>>,
        id: impl Into<Arc<str>>,
    ) -> Result<Vec<RecordHandle>, Error> {
        self.require_unmapped()?;
        let id: Arc<str> = id.into();
        let bytes: Arc<[u8]> = Arc::from(payload.into());
        let path: Arc<Path> = Arc::from(PathBuf::from(format!("<memory>/{id}")));
        let next_file_id = self.catalog.sources.files.len();
        let delta = build_inline_delta(
            &*self.loader,
            &self.settings,
            self.options,
            next_file_id,
            &id,
            path,
            bytes,
        )
        .await?;
        self.commit_inline_delta(delta)
    }

    /// Synchronously index one in-memory [`Record`] and its raw `payload` bytes into a sealed delta
    /// segment without touching the filesystem.
    pub fn add_record(
        &mut self,
        id: impl Into<Arc<str>>,
        payload: impl Into<Vec<u8>>,
        record: &dyn Record,
    ) -> Result<RecordHandle, Error> {
        self.require_unmapped()?;
        let id: Arc<str> = id.into();
        let bytes: Arc<[u8]> = Arc::from(payload.into());
        let version = FileVersion {
            len: bytes.len() as u64,
            modified: SystemTime::UNIX_EPOCH,
            created: None,
        };
        let path: Arc<Path> = Arc::from(PathBuf::from(format!("<memory>/{id}")));
        let next_file_id = self.catalog.sources.files.len();
        let mut builder = SegmentBuilder::new(&self.settings);
        let mut index = builder.start();
        builder.add(&mut index, record, false)?;
        let segment = Arc::new(Segment {
            disk_id: 0,
            rows: super::mapped_catalog::SegmentRows::Owned(vec![Row {
                id,
                loc: Location {
                    file: next_file_id,
                    start: 0,
                    end: version.len,
                },
            }]),
            indexes: builder.finish(index, false),
        });
        let source = Source::new_inline(path, bytes);
        assert!(source.version.set(version).is_ok());
        let handles = self.commit_inline_delta(InlineDelta {
            seen: segment.indexes.seen.clone(),
            source,
            segments: vec![segment],
            count: 1,
            range_order: None,
        })?;
        assert_eq!(handles.len(), 1);
        Ok(handles[0])
    }

    fn commit_inline_delta(&mut self, delta: InlineDelta) -> Result<Vec<RecordHandle>, Error> {
        let catalog = Arc::make_mut(&mut self.catalog);
        let mut seen = crate::storage::paths::SeenPathTrie::from_paths_and_relations(
            &catalog.seen_paths,
            &catalog.seen_relations,
        );
        seen.merge(&delta.seen);
        catalog.seen_paths = seen.to_paths().into();
        catalog.seen_relations = seen.to_relations().into();
        let base_physical = catalog.physical_len();
        let stamp = catalog.source_revision;
        assert!(delta.source.opened.set(stamp).is_ok());
        assert!(
            delta
                .source
                .placed
                .set(Placement {
                    first: base_physical,
                    count: delta.count,
                    revision: stamp,
                    range_order: delta.range_order,
                })
                .is_ok()
        );
        catalog.sources.files.push_detached(delta.source);
        let mut routes_arc = std::mem::take(&mut catalog.routes);
        let routes = detach_routes(&mut routes_arc);
        let mut handles = Vec::with_capacity(delta.count);
        for mut segment in delta.segments {
            let disk_id = catalog.next_segment_id;
            catalog.next_segment_id += 1;
            Arc::get_mut(&mut segment)
                .expect("fresh inline segment has one owner")
                .disk_id = disk_id;
            assert!(segment.disk_id > 0);
            let seg_idx = catalog.sources.chunks.len();
            for (physical, slot) in (catalog.physical_len()..).zip(0..segment.indexes.count) {
                let id = segment.rows.shared_id(slot);
                if routes.index_id(&id, physical)
                    || catalog
                        .sources
                        .files
                        .base()
                        .is_some_and(|base| base.contains_id(&id, &catalog.sources))
                {
                    catalog.has_duplicate_ids = true
                }
                handles.push(RecordHandle {
                    segment: seg_idx,
                    slot,
                });
            }
            segmentation::append(&mut catalog.sources.ranges, segment.indexes.count)?;
            catalog.sources.push_chunk(segment);
            catalog.tombstones.push_segment();
        }
        catalog.routes = routes_arc;
        catalog.bases = OnceLock::new();
        catalog.revision += 1;
        self.rebuild_indexes();
        assert_eq!(handles.len(), delta.count);
        Ok(handles)
    }
}
