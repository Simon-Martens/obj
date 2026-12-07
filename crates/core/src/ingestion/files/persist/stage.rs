//! Streaming spill-to-disk staging directory and two-phase cache promotion.
use std::{
    collections::HashSet,
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use super::{
    CacheOptions,
    manifest::{
        CatalogWriter, ManifestHeaderInputs, ManifestSchema, assemble_manifest_bytes,
        encode_failed_files_with_lookup,
    },
    narrow, open_collection_with_base,
    segment::{open_segment_rows_only, segment_file_path, serialize_segment},
    serialize_tombstones,
};
use crate::ingestion::files::{
    BuildState, FileCollection, FileLoader,
    catalog::{Routes, Segment},
    mapped_catalog::{FILE_ENTRY_BYTES, MANIFEST_FLAG_HAS_DUPLICATE_IDS},
    persist_codec::{fnv1a_64, push_u32, push_u64, sync_dir},
    relpath::normalize_absolute,
    tombstones::Tombstones,
};
use crate::{BuildOptions, Error, Settings, segmentation};

/// Compact metadata retained in RAM after a sealed segment is spilled to disk.
pub(in super::super) struct SpilledSegment {
    pub(in super::super) disk_id: u64,
    pub(in super::super) count: u32,
    /// `fnv1a_64(row.id.as_bytes())` per slot (`0..count`), computed before dropping `rows`.
    pub(in super::super) row_hashes: Vec<u64>,
}

/// Thread-safe worker sink writing sealed segments into a private staging directory.
/// Automatically deletes `stage_dir` on drop unless [`Self::mark_promoted`] was called.
pub(in super::super) struct SegmentSpillSink {
    stage_dir: PathBuf,
    next_disk_id: std::sync::atomic::AtomicU64,
    promoted: std::sync::atomic::AtomicBool,
}

/// Staged collection cache ready for two-phase promotion into `cache_dir`.
/// Automatically cleans up its staging directory on drop unless promoted.
pub(in super::super) struct StagedCollectionCache {
    pub(in super::super) cache_dir: PathBuf,
    pub(in super::super) created_cache_dir: bool,
    writer: Option<File>,
    pub(in super::super) sink: Arc<SegmentSpillSink>,
    pub(in super::super) segment_ids: Vec<u64>,
    pub(in super::super) build_stats: Option<crate::FileBuildStats>,
}

impl SegmentSpillSink {
    /// Discard a provisional segment when its source file fails validation.
    pub(in super::super) fn discard_spilled(&self, disk_id: u64) {
        let _ = fs::remove_file(segment_file_path(&self.stage_dir, disk_id));
    }

    pub(in super::super) fn new(cache_dir: &Path, collection_uid: u64) -> Result<Self, Error> {
        assert_ne!(collection_uid, 0);
        let first = max_existing_segment_id(cache_dir)?
            .checked_add(1)
            .ok_or_else(|| Error::Storage("segment ID overflow".into()))?;
        let stage_dir = cache_dir.join(format!(".build-{collection_uid:016x}"));
        if stage_dir.exists() {
            fs::remove_dir_all(&stage_dir)?;
        }
        fs::create_dir(&stage_dir)?;
        Ok(Self {
            stage_dir,
            next_disk_id: first.into(),
            promoted: false.into(),
        })
    }

    pub(in super::super) fn spill_segment(
        &self,
        segment: &Segment,
    ) -> Result<SpilledSegment, Error> {
        use std::sync::atomic::Ordering;
        let count = segment.indexes.count;
        assert_eq!(segment.rows.len(), count as usize);
        let disk_id = self
            .next_disk_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| Error::Storage("segment ID overflow".into()))?;
        let row_hashes = (0..count)
            .map(|slot| fnv1a_64(segment.rows.id(slot).as_bytes()))
            .collect();
        write_staged_file(
            &segment_file_path(&self.stage_dir, disk_id),
            &serialize_segment(segment)?,
        )?;
        Ok(SpilledSegment {
            disk_id,
            count,
            row_hashes,
        })
    }

    pub(in super::super) fn next_segment_id(&self) -> u64 {
        self.next_disk_id.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(in super::super) fn stage_dir(&self) -> &Path {
        &self.stage_dir
    }

    pub(in super::super) fn mark_promoted(&self) {
        self.promoted
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

impl Drop for SegmentSpillSink {
    fn drop(&mut self) {
        if !self.promoted.load(std::sync::atomic::Ordering::Acquire) {
            let _ = fs::remove_dir_all(&self.stage_dir);
        }
    }
}

impl Drop for StagedCollectionCache {
    fn drop(&mut self) {
        if !self
            .sink
            .promoted
            .load(std::sync::atomic::Ordering::Acquire)
        {
            let _ = fs::remove_dir_all(self.sink.stage_dir());
            self.writer.take();
            if self.created_cache_dir {
                let _ = fs::remove_dir(&self.cache_dir);
            }
        }
    }
}
fn write_staged_file(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    use std::io::Write;
    let mut file = File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn detect_spilled_duplicate_ids(
    id_index: &[(u64, u32)],
    segments: &[(u64, u32)],
    ranges: &[segmentation::SegmentRange],
    stage_dir: &Path,
) -> Result<bool, Error> {
    let mut cache: std::collections::HashMap<
        usize,
        crate::ingestion::files::mapped_catalog::MappedRows,
    > = std::collections::HashMap::new();
    for group in id_index.chunk_by(|a, b| a.0 == b.0) {
        if group.len() <= 1 {
            continue;
        }
        let mut seen: HashSet<String> = HashSet::with_capacity(group.len());
        for &(_, physical) in group {
            let phys = physical as usize;
            let seg_idx = ranges.partition_point(|r| r.ordinals().end <= phys);
            let slot = (phys - ranges[seg_idx].ordinals().start) as u32;
            let rows = match cache.entry(seg_idx) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    let (disk_id, count) = segments[seg_idx];
                    let path = segment_file_path(stage_dir, disk_id);
                    e.insert(open_segment_rows_only(&path, count)?)
                }
            };
            if !seen.insert(rows.id(slot).to_owned()) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Build state required to write a staged manifest after the workers have stopped.
struct SpilledManifestInputs<'a> {
    loader_version: &'a str,
    header: ManifestHeaderInputs,
    base_norm: &'a Path,
    state: crate::ingestion::files::live::State,
    seen: &'a crate::storage::paths::SeenPathTrie,
    routes_paths: Arc<RwLock<Routes>>,
    id_index: Vec<(u64, u32)>,
    has_duplicate_ids: bool,
}

impl StagedCollectionCache {
    fn write_staged_manifest(
        sink: &SegmentSpillSink,
        inputs: SpilledManifestInputs<'_>,
    ) -> Result<(), Error> {
        let SpilledManifestInputs {
            loader_version,
            header,
            base_norm,
            state,
            seen,
            routes_paths,
            id_index,
            has_duplicate_ids,
        } = inputs;
        let segments = &state.spilled_segments;
        let tombstones = serialize_tombstones(&Tombstones::new(segments.len()))?;
        write_staged_file(&sink.stage_dir().join("tombstones.bin"), &tombstones)?;
        let mut meta = Vec::new();
        push_u64(&mut meta, sink.next_segment_id());
        push_u32(&mut meta, narrow(segments.len())?);
        for &(disk_id, count) in segments {
            push_u64(&mut meta, disk_id);
            push_u32(&mut meta, count);
        }
        {
            let routes = routes_paths.read().unwrap();
            encode_failed_files_with_lookup(
                &state.failures,
                base_norm,
                |p| {
                    routes.paths.get(p).copied().or_else(|| {
                        crate::ingestion::files::relpath::needs_lexical_cleanup(p)
                            .then(|| crate::ingestion::files::relpath::normalize_lexical(p))
                            .and_then(|path| routes.paths.get(path.as_path()).copied())
                    })
                },
                &mut meta,
            )?;
        }
        drop(routes_paths);
        let (seen_paths, seen_path_types) = seen.to_paths_and_types();
        assert_eq!(seen_paths.len(), seen_path_types.len());
        crate::ingestion::files::persist_codec::encode_settings_fields(&seen_paths, &mut meta)?;
        crate::ingestion::files::persist_codec::encode_seen_path_types(
            &seen_path_types,
            &mut meta,
        )?;
        crate::ingestion::files::persist_codec::encode_seen_relations(
            &seen.to_relations(),
            &mut meta,
        )?;
        crate::ingestion::files::persist_codec::encode_str(loader_version, &mut meta)?;
        let mut writer = CatalogWriter {
            files: Vec::with_capacity(state.files.len() * FILE_ENTRY_BYTES),
            path_index: Vec::with_capacity(state.files.len()),
            paths: Vec::with_capacity(state.files.len() * 32),
            flags: if has_duplicate_ids {
                MANIFEST_FLAG_HAS_DUPLICATE_IDS
            } else {
                0
            },
            id_index,
            ..CatalogWriter::default()
        };
        for file in 0..state.files.len() {
            writer.add_file(&state.files, state.revision, false, file, base_norm)?;
        }
        writer.path_index.sort_unstable();
        let order = state
            .final_bases
            .as_deref()
            .expect("completed build has order");
        writer.encode_order_from(&state.files, state.revision, order, writer.id_index.len())?;
        // Release source pages and absolute paths before allocating the final manifest.
        drop(state);
        let bytes = assemble_manifest_bytes(header, meta, writer)?;
        write_staged_file(&sink.stage_dir().join("manifest.bin"), &bytes)?;
        sync_dir(sink.stage_dir())
    }
}

impl StagedCollectionCache {
    pub(in super::super) fn promote_segments(&self) -> Result<(), Error> {
        for &id in &self.segment_ids {
            let from = segment_file_path(self.sink.stage_dir(), id);
            let to = segment_file_path(&self.cache_dir, id);
            fs::rename(from, to)?;
        }
        sync_dir(&self.cache_dir)
    }

    pub(in super::super) fn promote_metadata_and_cleanup(&self) -> Result<(), Error> {
        for name in ["tombstones.bin", "manifest.bin"] {
            fs::rename(self.sink.stage_dir().join(name), self.cache_dir.join(name))?;
        }
        sync_dir(&self.cache_dir)?;
        fs::remove_dir(self.sink.stage_dir())?;
        self.sink.mark_promoted();
        let live_ids = self.segment_ids.iter().copied().collect();
        cleanup_orphaned_segments(&self.cache_dir, &live_ids)
    }
}

pub(super) fn cleanup_orphaned_segments(
    cache_dir: &Path,
    live_ids: &HashSet<u64>,
) -> Result<(), Error> {
    for entry in fs::read_dir(cache_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(".build-") && entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            let _ = fs::remove_dir_all(entry.path());
            continue;
        }
        if name.ends_with(".tmp") {
            let _ = fs::remove_file(entry.path());
            continue;
        }
        if let Some(rest) = name.strip_prefix("seg_")
            && let Some(stem) = rest.strip_suffix(".idx")
            && let Ok(id) = stem.parse::<u64>()
            && !live_ids.contains(&id)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
    assert!(cache_dir.is_dir());
    Ok(())
}

fn open_staged_cache(
    cache_dir: &Path,
    collection_uid: u64,
) -> Result<StagedCollectionCache, Error> {
    let created_cache_dir = !cache_dir.exists();
    fs::create_dir_all(cache_dir)?;
    let cleanup_dir = || {
        if created_cache_dir {
            let _ = fs::remove_dir(cache_dir);
        }
    };
    let writer = crate::ingestion::files::persist_codec::cache_writer(cache_dir)
        .inspect_err(|_| cleanup_dir())?;
    let sink = match SegmentSpillSink::new(cache_dir, collection_uid) {
        Ok(sink) => Arc::new(sink),
        Err(error) => {
            drop(writer);
            cleanup_dir();
            return Err(error);
        }
    };
    Ok(StagedCollectionCache {
        cache_dir: cache_dir.to_owned(),
        created_cache_dir,
        writer: Some(writer),
        sink,
        segment_ids: Vec::new(),
        build_stats: None,
    })
}

pub(in super::super) async fn stage_collection_to_cache<L: FileLoader>(
    loader: Arc<L>,
    settings: Settings,
    options: BuildOptions,
    cache_dir: &Path,
    base_dir: &Path,
    relative_to_source_dir: bool,
    cancel: &crate::CancelToken,
) -> Result<StagedCollectionCache, Error> {
    cancel.check()?;
    if cache_dir.as_os_str().is_empty() {
        return Err(Error::Storage("empty cache directory".into()));
    }
    crate::collection::validate_settings(&settings)?;
    loader.validate_custom_fts(&settings.fts_indexes)?;
    let limits = (
        options.resolve_segment_records()?,
        options.resolve_segment_bytes()?,
    );
    let base_norm = normalize_absolute(base_dir)?;
    let collection_uid = crate::ingestion::files::live::next_collection_uid();
    let mut staged = open_staged_cache(cache_dir, collection_uid)?;
    let schema = ManifestSchema::new(
        &*loader,
        &settings,
        loader.path_order(),
        options.index_failed_as_raw_text,
    );
    let publisher = Arc::new(crate::ingestion::files::live::Publisher::new_spilled(
        settings,
        options,
        loader.path_order(),
        collection_uid,
        staged.sink.clone(),
        cancel.clone(),
    ));
    if let Err(error) = crate::ingestion::files::build::run(loader, publisher.clone(), limits).await
    {
        publisher.end(if error == Error::Cancelled {
            BuildState::Cancelled
        } else {
            BuildState::Failed(error.clone())
        });
        return Err(error);
    }
    cancel.check()?;
    publisher.end(BuildState::Complete);
    finish_staged_collection(
        publisher,
        &mut staged,
        schema,
        &base_norm,
        relative_to_source_dir,
        cancel,
    )?;
    Ok(staged)
}

fn finish_staged_collection(
    publisher: Arc<crate::ingestion::files::live::Publisher>,
    staged: &mut StagedCollectionCache,
    schema: ManifestSchema,
    base_norm: &Path,
    relative_to_source_dir: bool,
    cancel: &crate::CancelToken,
) -> Result<(), Error> {
    let publisher = Arc::try_unwrap(publisher).ok().expect("workers joined");
    let mut state = publisher.state.into_inner().unwrap();
    let seen = publisher.seen.into_inner().unwrap();
    let mut id_index = std::mem::take(&mut state.spilled_id_index);
    id_index.sort_unstable();
    cancel.check()?;
    let has_duplicate_ids = detect_spilled_duplicate_ids(
        &id_index,
        &state.spilled_segments,
        &state.ranges,
        staged.sink.stage_dir(),
    )?;
    staged.segment_ids = state.spilled_segments.iter().map(|&(id, _)| id).collect();
    staged.build_stats = state.build_stats;
    let header = ManifestHeaderInputs {
        schema,
        saved_at: state.completed_at.unwrap(),
        relative_to_source_dir,
        seen_paths_complete: publisher.settings.auto_fts && seen.is_complete(),
        file_count: state.files.len(),
        collection_uid: state.collection_uid,
        revision: state.revision,
    };
    StagedCollectionCache::write_staged_manifest(
        &staged.sink,
        SpilledManifestInputs {
            loader_version: &publisher.settings.loader_version,
            header,
            base_norm,
            state,
            seen: &seen,
            routes_paths: publisher.routes,
            id_index,
            has_duplicate_ids,
        },
    )?;
    Ok(())
}

impl<L: FileLoader> FileCollection<L> {
    /// Build a collection while streaming each sealed segment directly to `cache_dir`, then
    /// reopen it via zero-copy `mmap` (`CacheOptions`). Preexisting cache files in `cache_dir`
    /// remain untouched on staging failure or cancellation before promotion.
    pub async fn build_to_cache(
        loader: L,
        settings: Settings,
        options: BuildOptions,
        cache_dir: impl AsRef<Path>,
        cache_options: CacheOptions,
        cancel: &crate::CancelToken,
    ) -> Result<Self, Error> {
        let started = std::time::Instant::now();
        let dir = cache_dir.as_ref();
        let loader = Arc::new(loader);
        let staged = stage_collection_to_cache(
            loader.clone(),
            settings.clone(),
            options,
            dir,
            dir,
            false,
            cancel,
        )
        .await?;
        cancel.check()?;
        staged.promote_segments()?;
        staged.promote_metadata_and_cleanup()?;
        let mut reopened =
            open_collection_with_base(loader, &settings, options, dir, dir, false, cache_options)
                .map_err(|e| Error::Storage(e.to_string()))?;
        if let Some(mut stats) = staged.build_stats {
            stats.total_ns = started.elapsed().as_nanos();
            stats.cache_bytes_mapped = reopened.build_stats.map_or(0, |s| s.cache_bytes_mapped);
            reopened.build_stats = Some(stats);
        }
        drop(staged);
        Ok(reopened)
    }
}

/// Scan `cache_dir` for existing `seg_<id>.idx` files and return the highest ID (`0` if none
/// or if `cache_dir` does not exist yet).
fn max_existing_segment_id(cache_dir: &Path) -> Result<u64, Error> {
    let entries = match fs::read_dir(cache_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err.into()),
    };
    let mut max_id = 0u64;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(name) = name.to_str()
            && let Some(rest) = name.strip_prefix("seg_")
            && let Some(stem) = rest.strip_suffix(".idx")
            && let Ok(id) = stem.parse::<u64>()
        {
            max_id = max_id.max(id);
        }
    }
    Ok(max_id)
}
