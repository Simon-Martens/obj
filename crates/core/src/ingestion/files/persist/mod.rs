//! On-disk segment persistence (`seg_<id>.idx`, `tombstones.bin`, `manifest.bin`) and zero-copy `mmap` open.
mod manifest;
mod segment;
mod stage;

use std::{
    collections::HashSet,
    fmt,
    fs::{self, File},
    io::Read,
    path::Path,
    sync::{Arc, OnceLock, RwLock},
    time::{Instant, SystemTime},
};

use super::{
    BuildState, FileCatalog, FileCollection, FileLoader,
    catalog::{Routes, Segment, Sources},
    mapped_catalog::{MANIFEST_FLAG_HAS_DUPLICATE_IDS, MANIFEST_FLAG_IS_MONOTONIC, wide, word},
    persist_codec::{Cursor, fnv1a_64, push_u32, push_u64, sync_dir, write_atomic},
    relpath::normalize_absolute,
    tombstones::Tombstones,
};
use crate::{
    BuildOptions, Error, Settings, segmentation,
    storage::{
        SegmentIndexes,
        flat::{encode_slots, try_decode_slots},
    },
};

use manifest::{ManifestSchema, ParsedManifest, meta_end, parse_manifest, serialize_manifest};
use segment::{open_mapped_segment, segment_file_path, serialize_segment};
use stage::cleanup_orphaned_segments;
pub(super) use stage::{
    SegmentSpillSink, SpilledSegment, StagedCollectionCache, stage_collection_to_cache,
};

const SEG_MAGIC: &[u8; 8] = b"OBJSEG01";
const TOMB_MAGIC: &[u8; 8] = b"OBJTMB01";
const MANIFEST_MAGIC: &[u8; 8] = b"OBJMNF01";
const TOMB_FORMAT_VERSION: u32 = 1;
const SEG_FORMAT_VERSION: u32 = 11;
const MANIFEST_FORMAT_VERSION: u32 = 14;
const MANIFEST_FLAG_INDEX_FAILED_RAW: u32 = 1 << 3;
/// Stored paths are relative to the loader's source directory rather than the cache directory.
const MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR: u32 = 1 << 2;
/// Discovered field paths in `seen_paths` are exhaustive (`auto_fts` enabled and trie uncapped).
const MANIFEST_FLAG_SEEN_PATHS_COMPLETE: u32 = 1 << 6;
/// Flags that affect the persisted schema and require a matching collection configuration on open.
const MANIFEST_SCHEMA_FLAG_MASK: u32 = 3 | MANIFEST_FLAG_INDEX_FAILED_RAW;
const MANIFEST_KNOWN_FLAG_MASK: u32 = MANIFEST_SCHEMA_FLAG_MASK
    | MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR
    | MANIFEST_FLAG_IS_MONOTONIC
    | MANIFEST_FLAG_HAS_DUPLICATE_IDS
    | MANIFEST_FLAG_SEEN_PATHS_COMPLETE;
pub(super) const SEG_HEADER_BYTES: usize = 32;
const TOMB_HEADER_BYTES: usize = 24;
const MANIFEST_HEADER_BYTES: usize = 128;

const FILE_STATUS_UNPLACED: u8 = 0;
const FILE_STATUS_INDEXED: u8 = 1;
const FILE_STATUS_FAILED: u8 = 2;
const FILE_STATUS_INLINE: u8 = 3;
const FILE_STATUS_FAILED_RAW: u8 = 4;

const _: () = {
    assert!(SEG_HEADER_BYTES == 32);
    assert!(TOMB_HEADER_BYTES == 24);
    assert!(MANIFEST_HEADER_BYTES == 128);
    assert!(TOMB_FORMAT_VERSION == 1);
    assert!(SEG_FORMAT_VERSION == 11);
    assert!(MANIFEST_FORMAT_VERSION == 14);
    assert!(MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR == 4);
    assert!(MANIFEST_FLAG_SEEN_PATHS_COMPLETE == 64);
    assert!(
        (MANIFEST_FLAG_SEEN_PATHS_COMPLETE
            & (MANIFEST_SCHEMA_FLAG_MASK
                | MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR
                | MANIFEST_FLAG_IS_MONOTONIC
                | MANIFEST_FLAG_HAS_DUPLICATE_IDS))
            == 0
    );
};

/// Why opening a persisted index or collection failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OpenError {
    MissingCache,
    IncompatibleVersion,
    SchemaChanged,
    InvalidSettings(String),
    CorruptCache(String),
    Io(String),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCache => write!(f, "persisted cache not found"),
            Self::IncompatibleVersion => write!(f, "incompatible persisted format version"),
            Self::SchemaChanged => write!(
                f,
                "persisted index schema does not match the loader or settings"
            ),
            Self::InvalidSettings(msg) => write!(f, "invalid index settings: {msg}"),
            Self::CorruptCache(msg) => write!(f, "corrupt persisted cache: {msg}"),
            Self::Io(msg) => write!(f, "persisted cache I/O error: {msg}"),
        }
    }
}

impl std::error::Error for OpenError {}

/// Persistence options for [`FileCollection::open`] and [`super::FileIndex::open`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub struct CacheOptions {
    /// Verify full FNV-1a checksums across all segment data blobs on open (touches all pages).
    pub verify_segment_checksums: bool,
    /// Memory-map immutable `seg_*.idx` files via zero-copy `mmap` (`true` by default).
    /// Set `false` to read segment files into owned heap buffers without calling `mmap`.
    pub use_mmap: bool,
}

impl Default for CacheOptions {
    fn default() -> Self {
        Self {
            verify_segment_checksums: false,
            use_mmap: true,
        }
    }
}

fn narrow(n: usize) -> Result<u32, Error> {
    u32::try_from(n).map_err(|_| Error::Storage("manifest section exceeds u32".into()))
}

fn corrupt(error: Error) -> OpenError {
    OpenError::CorruptCache(error.to_string())
}

fn serialize_tombstones(tombstones: &Tombstones) -> Result<Vec<u8>, Error> {
    let segment_count = u32::try_from(tombstones.segment_count())
        .map_err(|_| Error::Storage("segment count exceeds u32".into()))?;
    let mut body = Vec::new();
    let mut removed: Vec<u32> = tombstones
        .removed_files()
        .iter()
        .map(|&id| u32::try_from(id).map_err(|_| Error::Storage("file ID exceeds u32".into())))
        .collect::<Result<Vec<_>, _>>()?;
    removed.sort_unstable();
    push_u32(&mut body, removed.len() as u32);
    for id in removed {
        push_u32(&mut body, id);
    }
    let mut slots_buf = Vec::new();
    let mut encoded = Vec::new();
    for mask in tombstones.per_segment() {
        if mask.is_empty() {
            push_u32(&mut body, 0);
            continue;
        }
        slots_buf.clear();
        slots_buf.extend(mask.iter());
        encoded.clear();
        encode_slots(&slots_buf, &mut encoded);
        push_u32(&mut body, encoded.len() as u32);
        body.extend_from_slice(&encoded);
    }
    let checksum = fnv1a_64(&body);
    let mut out = Vec::with_capacity(TOMB_HEADER_BYTES + body.len());
    out.extend_from_slice(TOMB_MAGIC);
    push_u32(&mut out, TOMB_FORMAT_VERSION);
    push_u32(&mut out, segment_count);
    push_u64(&mut out, checksum);
    assert_eq!(out.len(), TOMB_HEADER_BYTES);
    out.extend_from_slice(&body);
    Ok(out)
}

fn load_tombstones(
    path: &Path,
    segment_counts: &[u32],
    file_count: usize,
) -> Result<Tombstones, Error> {
    let bytes = fs::read(path)?;
    if bytes.len() < TOMB_HEADER_BYTES {
        return Err(Error::Storage("tombstones.bin shorter than header".into()));
    }
    let mut cursor = Cursor::new(&bytes, 0);
    if cursor.read_bytes(8)? != TOMB_MAGIC || cursor.read_u32()? != TOMB_FORMAT_VERSION {
        return Err(Error::Storage("invalid tombstones magic or version".into()));
    }
    let seg_count = cursor.read_u32()? as usize;
    let stored_checksum = cursor.read_u64()?;
    if seg_count != segment_counts.len() || fnv1a_64(&bytes[TOMB_HEADER_BYTES..]) != stored_checksum
    {
        return Err(Error::Storage(
            "tombstones count or checksum mismatch".into(),
        ));
    }
    let removed_len = cursor.read_u32()? as usize;
    let mut removed_files = HashSet::with_capacity(removed_len);
    for _ in 0..removed_len {
        let id = cursor.read_u32()? as usize;
        if id >= file_count {
            return Err(Error::Storage("removed file ID out of bounds".into()));
        }
        removed_files.insert(id);
    }
    let mut per_segment = Vec::with_capacity(seg_count);
    for &limit in segment_counts {
        let encoded_len = cursor.read_u32()? as usize;
        if encoded_len == 0 {
            per_segment.push(crate::storage::Slots::default());
        } else {
            let slice = cursor.read_bytes(encoded_len)?;
            per_segment.push(try_decode_slots(slice, limit)?);
        }
    }
    if cursor.remaining() != 0 {
        return Err(Error::Storage("trailing bytes in tombstones.bin".into()));
    }
    assert_eq!(per_segment.len(), segment_counts.len());
    Ok(Tombstones::from_persisted(per_segment, removed_files))
}

/// Section buffers for the fixed-width manifest catalog, in on-disk order.
#[derive(Default)]

/// Opened segment chunks, ranges, populated ID/path routes, and precomputed file order.
struct MappedSegments {
    chunks: Vec<Arc<Segment>>,
    ranges: Vec<segmentation::SegmentRange>,
}

fn open_segments_parallel(
    segments: &[(u64, u32)],
    settings: &Settings,
    file_count: usize,
    cache_dir: &Path,
    cache_options: CacheOptions,
) -> Result<Vec<Arc<Segment>>, OpenError> {
    if segments.len() <= 4 {
        return segments
            .iter()
            .map(|&(disk_id, count)| {
                let seg_path = segment_file_path(cache_dir, disk_id);
                open_mapped_segment(
                    &seg_path,
                    disk_id,
                    count,
                    settings,
                    file_count,
                    cache_options,
                )
                .map_err(|e| OpenError::CorruptCache(e.to_string()))
            })
            .collect();
    }
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(segments.len())
        .min(16);
    let chunk_size = segments.len().div_ceil(workers).max(1);
    assert!(chunk_size > 0);
    let parts = std::thread::scope(|scope| {
        let handles: Vec<_> = segments
            .chunks(chunk_size)
            .map(|slice| {
                scope.spawn(move || {
                    slice
                        .iter()
                        .map(|&(disk_id, count)| {
                            let seg_path = segment_file_path(cache_dir, disk_id);
                            open_mapped_segment(
                                &seg_path,
                                disk_id,
                                count,
                                settings,
                                file_count,
                                cache_options,
                            )
                            .map_err(|e| OpenError::CorruptCache(e.to_string()))
                        })
                        .collect::<Result<Vec<_>, _>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("segment open worker panicked"))
            .collect::<Result<Vec<_>, _>>()
    })?;
    let mut out = Vec::with_capacity(segments.len());
    for part in parts {
        out.extend(part);
    }
    assert_eq!(out.len(), segments.len());
    Ok(out)
}

fn map_manifest_segments(
    manifest: &ParsedManifest,
    settings: &Settings,
    cache_dir: &Path,
    cache_options: CacheOptions,
) -> Result<MappedSegments, OpenError> {
    let chunks = open_segments_parallel(
        &manifest.segments,
        settings,
        manifest.files.len(),
        cache_dir,
        cache_options,
    )?;
    let mut ranges = Vec::with_capacity(chunks.len());
    for chunk in &chunks {
        segmentation::append(&mut ranges, chunk.indexes.count).map_err(corrupt)?;
    }
    Ok(MappedSegments { chunks, ranges })
}

#[allow(clippy::too_many_arguments)] // Carry the exact loader options validated during open.
fn assemble_opened_collection<L: FileLoader>(
    loader: Arc<L>,
    settings: &Settings,
    options: BuildOptions,
    cache_options: CacheOptions,
    path_order: bool,
    manifest: ParsedManifest,
    tombstones: Tombstones,
    mapped: MappedSegments,
    open_total_ns: u128,
) -> FileCollection<L> {
    let indexes = SegmentIndexes::assemble(
        settings.clone(),
        mapped.chunks.iter().map(|s| s.indexes.clone()).collect(),
        None,
    );
    let segments = mapped.ranges.clone();
    assert_eq!(segments.len(), tombstones.segment_count());
    assert_ne!(manifest.collection_uid, 0);
    let cache_bytes_mapped = manifest.manifest_bytes
        + mapped
            .chunks
            .iter()
            .map(|c| c.disk_identity.map_or(0, |(len, _)| len))
            .sum::<u64>();
    let files_discovered = manifest.files.len() as u64;
    let files_failed = manifest.failures.len() as u64;
    let files_indexed = files_discovered.saturating_sub(files_failed);
    assert_eq!(files_indexed + files_failed, files_discovered);
    let physical = segments.last().map_or(0, |r| r.ordinals().end as u64);
    let live_records = physical.saturating_sub(tombstones.deleted_count());
    let workers_used = u32::try_from(options.workers(usize::MAX).max(1)).unwrap_or(u32::MAX);
    let build_stats = Some(crate::FileBuildStats {
        origin: crate::LoadOrigin::OpenedCache,
        total_ns: open_total_ns,
        discover_ns: 0,
        files_discovered,
        files_indexed,
        files_failed,
        records: live_records,
        segments: u32::try_from(segments.len()).expect("segment count fits u32"),
        workers: workers_used,
        source_bytes_read: 0,
        cache_bytes_mapped,
    });
    FileCollection {
        name: None,
        path_root: None,
        loader,
        settings: settings.clone(),
        options,
        cache_options,
        indexes,
        segments,
        workers: options.workers(usize::MAX).max(1),
        build_stats,
        state: BuildState::Complete,
        failures: manifest.failures,
        catalog: Arc::new(FileCatalog {
            seen_paths_complete: manifest.seen_paths_complete,
            seen_paths: manifest.seen_paths,
            seen_path_types: manifest.seen_path_types,
            seen_relations: manifest.seen_relations,
            has_duplicate_ids: manifest.files.base().unwrap().has_duplicate_ids(),
            sources: Sources::new(manifest.files, mapped.chunks, mapped.ranges, false),
            routes: Arc::new(RwLock::new(Routes::default())),
            revision: manifest.revision,
            source_revision: manifest.revision,
            next_segment_id: manifest.next_segment_id,
            collection_uid: manifest.collection_uid,
            saved_at: Some(manifest.saved_at),
            path_order,
            bases: OnceLock::new(),
            tombstones,
        }),
    }
}

pub(super) fn open_collection_with_base<L: FileLoader>(
    loader: Arc<L>,
    settings: &Settings,
    options: BuildOptions,
    cache_dir: &Path,
    base_dir: &Path,
    relative_to_source_dir: bool,
    cache_options: CacheOptions,
) -> Result<FileCollection<L>, OpenError> {
    let started = Instant::now();
    crate::collection::validate_settings(settings)
        .map_err(|e| OpenError::InvalidSettings(e.to_string()))?;
    loader
        .validate_custom_fts(&settings.fts_indexes)
        .map_err(|_| OpenError::SchemaChanged)?;
    options
        .resolve_segment_records()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    options
        .resolve_segment_bytes()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    let base_norm = normalize_absolute(base_dir).map_err(|e| OpenError::Io(e.to_string()))?;
    let path_order = loader.path_order();
    let manifest = parse_manifest(
        &settings.loader_version,
        ManifestSchema::new(
            loader.as_ref(),
            settings,
            path_order,
            options.index_failed_as_raw_text,
        ),
        &cache_dir.join("manifest.bin"),
        &base_norm,
        relative_to_source_dir,
        cache_options,
    )?;
    let segment_counts: Vec<u32> = manifest.segments.iter().map(|&(_, c)| c).collect();
    let tombstones = load_tombstones(
        &cache_dir.join("tombstones.bin"),
        &segment_counts,
        manifest.files.len(),
    )
    .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    let mapped = map_manifest_segments(&manifest, settings, cache_dir, cache_options)?;
    Ok(assemble_opened_collection(
        loader,
        settings,
        options,
        cache_options,
        path_order,
        manifest,
        tombstones,
        mapped,
        started.elapsed().as_nanos(),
    ))
}

impl<L: FileLoader> FileCollection<L> {
    fn write_cache_files(
        &self,
        cache_dir: &Path,
        base_dir: &Path,
        relative_to_source_dir: bool,
    ) -> Result<SystemTime, Error> {
        assert!(cache_dir.is_dir());
        let base_norm = normalize_absolute(base_dir)?;
        let existing_uid = read_existing_collection_uid(&cache_dir.join("manifest.bin"));
        let overwrite_segments = existing_uid != Some(self.catalog.collection_uid);
        let saved_at = SystemTime::now();
        let mut live_ids = HashSet::with_capacity(self.catalog.sources.chunks.len());
        let mut wrote_segment = false;
        for segment in &self.catalog.sources.chunks {
            assert!(segment.disk_id > 0);
            live_ids.insert(segment.disk_id);
            let path = segment_file_path(cache_dir, segment.disk_id);
            wrote_segment |= write_segment_if_changed(&path, segment, overwrite_segments)?;
        }
        if wrote_segment {
            sync_dir(cache_dir)?;
        }
        let tomb_bytes = serialize_tombstones(&self.catalog.tombstones)?;
        write_atomic(&cache_dir.join("tombstones.bin"), &tomb_bytes)?;
        let manifest_bytes = serialize_manifest(
            &self.settings.loader_version,
            ManifestSchema::new(
                self.loader(),
                &self.settings,
                self.catalog.path_order,
                self.options.index_failed_as_raw_text,
            ),
            &self.catalog,
            &self.failures,
            saved_at,
            &base_norm,
            relative_to_source_dir,
        )?;
        write_atomic(&cache_dir.join("manifest.bin"), &manifest_bytes)?;
        sync_dir(cache_dir)?;
        cleanup_orphaned_segments(cache_dir, &live_ids)?;
        assert!(cache_dir.join("manifest.bin").exists());
        Ok(saved_at)
    }

    pub(super) fn save_with_base(
        &self,
        cache_dir: &Path,
        base_dir: &Path,
        relative_to_source_dir: bool,
    ) -> Result<SystemTime, Error> {
        assert!(!cache_dir.as_os_str().is_empty());
        fs::create_dir_all(cache_dir)?;
        let _writer = super::persist_codec::cache_writer(cache_dir)?;
        self.write_cache_files(cache_dir, base_dir, relative_to_source_dir)
    }

    pub(super) fn reopen_saved(
        &self,
        cache_dir: &Path,
        base_dir: &Path,
        relative_to_source_dir: bool,
    ) -> Result<Self, Error> {
        assert!(self.cache_options.use_mmap);
        assert!(cache_dir.join("manifest.bin").is_file());
        let remap_options = CacheOptions {
            verify_segment_checksums: false,
            use_mmap: true,
        };
        let mut reopened = open_collection_with_base(
            self.loader.clone(),
            &self.settings,
            self.options,
            cache_dir,
            base_dir,
            relative_to_source_dir,
            remap_options,
        )
        .map_err(|e| Error::Storage(e.to_string()))?;
        reopened.name = self.name.clone();
        reopened.path_root = self.path_root.clone();
        reopened.state = self.state.clone();
        reopened.cache_options = self.cache_options;
        assert_eq!(reopened.catalog.collection_uid, self.catalog.collection_uid);
        assert_eq!(reopened.catalog.revision, self.catalog.revision);
        Ok(reopened)
    }

    /// Persist any unsaved sealed segments, tombstones, and manifest into `cache_dir` with full
    /// `fsync` durability. Creates `cache_dir` if absent; existing immutable segments for the
    /// same collection lineage are reused without rewriting when their header and length match.
    ///
    /// When `cache_options().use_mmap` is `true` (the default), replaces the live in-memory
    /// segments and catalog with zero-copy `mmap` views of the saved cache before releasing the
    /// cache directory lock, freeing heap delta and catalog memory. On Windows, re-saving into
    /// a directory whose `manifest.bin` is currently memory-mapped requires `use_mmap: false` or
    /// dropping mapped snapshots first.
    pub fn save(&mut self, cache_dir: impl AsRef<Path>) -> Result<(), Error> {
        let dir = cache_dir.as_ref();
        if dir.as_os_str().is_empty() {
            return Err(Error::Storage("empty cache directory".into()));
        }
        fs::create_dir_all(dir)?;
        let _writer = super::persist_codec::cache_writer(dir)?;
        let saved_at = self.write_cache_files(dir, dir, false)?;
        if self.cache_options.use_mmap {
            let reopened = self.reopen_saved(dir, dir, false)?;
            *self = reopened;
        } else {
            Arc::make_mut(&mut self.catalog).saved_at = Some(saved_at);
        }
        assert!(dir.join("manifest.bin").exists());
        Ok(())
    }

    /// Cache opening and post-save remapping options for this collection.
    pub fn cache_options(&self) -> CacheOptions {
        self.cache_options
    }

    /// Synchronously open a persisted collection from `cache_dir` via zero-copy `mmap`, resolving
    /// stored relative paths against `cache_dir`. Returns an explicit [`OpenError`] on missing,
    /// incompatible, schema-mismatched, or corrupt caches without rebuilding.
    pub fn open(
        loader: L,
        settings: Settings,
        options: BuildOptions,
        cache_dir: impl AsRef<Path>,
        cache_options: CacheOptions,
    ) -> Result<Self, OpenError> {
        let dir = cache_dir.as_ref();
        if dir.as_os_str().is_empty() {
            return Err(OpenError::MissingCache);
        }
        open_collection_with_base(
            Arc::new(loader),
            &settings,
            options,
            dir,
            dir,
            false,
            cache_options,
        )
    }

    /// Active indexed schema for this collection.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Timestamp recorded when this collection was last saved, built, or refreshed.
    pub fn saved_at(&self) -> Option<SystemTime> {
        self.catalog.saved_at
    }

    /// Loader used to decode this collection and its persisted schema.
    pub fn loader(&self) -> &L {
        &self.loader
    }

    pub(super) fn path_order(&self) -> bool {
        self.catalog.path_order
    }
}

/// Compare the fixed header on the same open file whose length we inspected.
fn matches_existing_segment(
    path: &Path,
    expected_len: u64,
    expected_header: &[u8; SEG_HEADER_BYTES],
) -> bool {
    assert!(expected_len >= SEG_HEADER_BYTES as u64);
    assert_eq!(&expected_header[..8], SEG_MAGIC);
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    if !file.metadata().is_ok_and(|meta| meta.len() == expected_len) {
        return false;
    }
    let mut header = [0; SEG_HEADER_BYTES];
    file.read_exact(&mut header).is_ok() && header == *expected_header
}

/// Divergent snapshots can allocate the same disk ID to different segment contents.
fn write_segment_if_changed(
    path: &Path,
    segment: &Segment,
    overwrite: bool,
) -> Result<bool, Error> {
    assert!(segment.disk_id > 0);
    if !overwrite
        && let Some((len, header)) = &segment.disk_identity
        && matches_existing_segment(path, *len, header)
    {
        return Ok(false);
    }
    let bytes = serialize_segment(segment)?;
    assert!(bytes.len() >= SEG_HEADER_BYTES);
    if !overwrite
        && segment.disk_identity.is_none()
        && matches_existing_segment(
            path,
            bytes.len() as u64,
            bytes[..SEG_HEADER_BYTES].try_into().unwrap(),
        )
    {
        return Ok(false);
    }
    write_atomic(path, &bytes)?;
    Ok(true)
}

fn read_existing_collection_uid(path: &Path) -> Option<u64> {
    let mut file = File::open(path).ok()?;
    let mut header = [0; MANIFEST_HEADER_BYTES];
    file.read_exact(&mut header).ok()?;
    if &header[..8] != MANIFEST_MAGIC || word(&header, 8) != MANIFEST_FORMAT_VERSION {
        return None;
    }
    let end = meta_end(&header)?;
    if end as u64 > file.metadata().ok()?.len() {
        return None;
    }
    let mut meta = vec![0; end - MANIFEST_HEADER_BYTES];
    file.read_exact(&mut meta).ok()?;
    let uid = wide(&header, 112);
    (fnv1a_64(&meta) == wide(&header, 40) && uid != 0).then_some(uid)
}
