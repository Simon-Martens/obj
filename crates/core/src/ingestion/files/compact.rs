//! Segment compaction that reuses clean base segments without reopening untouched files.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, RwLock},
    time::Instant,
};

use super::{
    FailedFile, FileCatalog, FileCollection, FileInput, FileLoader, FileVersion,
    catalog::{FileTable, Location, Placement, Routes, Row, Segment, Source},
    delta::{
        IngestedDelta, clone_segment_with_file_map, clone_source_for_revision,
        ingest_paths_into_delta, validate_inline_ranges,
    },
    tombstones::Tombstones,
};
use crate::{
    BuildOptions, Error, Settings, segmentation,
    storage::{DictionaryBackend, SegmentBuilder},
};

/// Thresholds controlling when [`FileCollection::compact`] rewrites segments.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompactPolicy {
    /// Rewrite any segment whose deleted ratio `deleted / total` meets or exceeds this fraction.
    pub min_deleted_ratio: f64,
    /// Merge small segments when more than this many have fewer than `segment_records / 2` live
    /// rows.
    pub max_small_segments: usize,
}

impl Default for CompactPolicy {
    fn default() -> Self {
        Self {
            min_deleted_ratio: 0.20,
            max_small_segments: 8,
        }
    }
}

/// Work performed by [`FileCollection::compact`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CompactSummary {
    pub segments_before: u32,
    pub segments_after: u32,
    pub segments_reused: u32,
    pub segments_rebuilt: u32,
    pub tombstones_reclaimed: u64,
    pub elapsed_ns: u128,
}

/// One live file-less inline source belonging to a dirty segment.
struct DirtyInlineSource {
    id: Arc<str>,
    path: Arc<Path>,
    bytes: Arc<[u8]>,
    deleted_ranges: Vec<(u64, u64)>,
}

/// Live file-backed and inline sources belonging to dirty segments that must be rebuilt.
struct DirtyInputs {
    disk_paths: Vec<PathBuf>,
    disk_deleted_ranges: HashMap<PathBuf, Vec<(u64, u64)>>,
    inline_sources: Vec<DirtyInlineSource>,
}

/// Fresh catalog structures assembled while compacting clean and rebuilt segments.
struct CompactedState {
    files: FileTable,
    chunks: Vec<Arc<Segment>>,
    ranges: Vec<segmentation::SegmentRange>,
    tombstones: Tombstones,
    routes: Routes,
    failures: Vec<FailedFile>,
    revision: u64,
    next_segment_id: u64,
}

/// Reconcile the boundaries between reused, disk-rebuilt and inline-rebuilt segments.
/// Physical row order is unchanged, so file extents and ID routes retain their coordinates.
fn pack_compacted(
    state: &mut CompactedState,
    options: BuildOptions,
    reused: u32,
) -> Result<u32, Error> {
    let records = options.resolve_segment_records()?;
    // The last reused segment can share a new boundary with the rebuilt suffix.
    assert!(reused as usize <= state.chunks.len());
    assert_eq!(state.ranges.len(), state.chunks.len());
    let scan_from = (reused as usize).saturating_sub(1);
    let scan_end = state.chunks.len().saturating_sub(1);
    if scan_from >= scan_end {
        return Ok(reused);
    }
    let Some(offset) = state.chunks[scan_from..scan_end]
        .iter()
        .position(|segment| segment.indexes.count < records)
    else {
        return Ok(reused);
    };
    let start = scan_from + offset;
    assert!(start < scan_end);
    let old_ranges = state.ranges.split_off(start);
    let (pieces, original_ids) = extract_pieces(state, start, options)?;
    let old_tombstones = std::mem::take(&mut state.tombstones);
    let mut deleted = old_ranges
        .iter()
        .enumerate()
        .flat_map(|(i, range)| {
            old_tombstones
                .segment(start + i)
                .iter()
                .map(move |slot| range.ordinal(slot))
        })
        .peekable();
    let mut masks = old_tombstones.per_segment()[..start].to_vec();
    let mut still_reused = start.min(reused as usize);
    let mut original = 0;
    for mut segment in super::pack::segments(pieces, options, options.workers(old_ranges.len()))? {
        segmentation::append(&mut state.ranges, segment.indexes.count)?;
        let range = state.ranges.last().unwrap().ordinals();
        while old_ranges[original].ordinals().end <= range.start {
            original += 1;
        }
        let same = range == old_ranges[original].ordinals();
        let destination = Arc::get_mut(&mut segment).unwrap();
        if same {
            destination.disk_id = original_ids[original];
            still_reused += usize::from(start + original < reused as usize);
        } else {
            destination.disk_id = state.next_segment_id;
            state.next_segment_id += 1;
        }
        let mut mask = crate::storage::Slots::default();
        while let Some(pos) = deleted.next_if(|&pos| pos < range.end) {
            mask.insert((pos - range.start) as u32);
        }
        masks.push(mask);
        state.chunks.push(segment);
    }
    assert!(deleted.next().is_none());
    state.tombstones = Tombstones::from_persisted(masks, old_tombstones.removed_files().clone());
    Ok(still_reused as u32)
}

fn extract_pieces(
    state: &mut CompactedState,
    start: usize,
    options: BuildOptions,
) -> Result<(Vec<super::pack::Piece>, Vec<u64>), Error> {
    assert!(start < state.chunks.len());
    let mut pieces = Vec::with_capacity(state.chunks.len() - start);
    let mut original_ids = Vec::with_capacity(state.chunks.len() - start);
    for chunk in state.chunks.drain(start..) {
        let segment = Arc::try_unwrap(chunk)
            .ok()
            .expect("unpublished compacted segment has one owner");
        original_ids.push(segment.disk_id);
        pieces.push(super::pack::Piece {
            // Sealed postings retain distinct memberships after duplicate staging entries collapse.
            field_bytes: crate::storage::repack::field_costs(
                &segment.indexes,
                options.field_backend,
            )?,
            index: segment.indexes,
            rows: segment.rows,
        });
    }
    assert_eq!(pieces.len(), original_ids.len());
    Ok((pieces, original_ids))
}

fn classify_segments(
    catalog: &FileCatalog,
    segment_records: u32,
    policy: CompactPolicy,
) -> Vec<bool> {
    let ranges = &catalog.sources.ranges;
    let small_limit = (segment_records / 2).max(1);
    let mut small_count = 0usize;
    for (segment_index, range) in ranges.iter().enumerate() {
        let total = range.count();
        let live = total - catalog.tombstones.segment(segment_index).len() as u32;
        if live > 0 && live < small_limit {
            small_count += 1;
        }
    }
    let merge_small = small_count > policy.max_small_segments;
    let mut dirty = vec![false; ranges.len()];
    for (segment_index, range) in ranges.iter().enumerate() {
        let total = range.count();
        let deleted = catalog.tombstones.segment(segment_index).len() as u32;
        let live = total - deleted;
        let ratio = if total == 0 {
            0.0
        } else {
            f64::from(deleted) / f64::from(total)
        };
        dirty[segment_index] =
            live == 0 || ratio >= policy.min_deleted_ratio || (merge_small && live < small_limit);
    }
    propagate_spanning_files(catalog, &mut dirty);
    assert_eq!(dirty.len(), ranges.len());
    dirty
}

fn propagate_spanning_files(catalog: &FileCatalog, dirty: &mut [bool]) {
    let ranges = &catalog.sources.ranges;
    let mut spanning = Vec::new();
    for file in 0..catalog.sources.files.len() {
        let Some(placement) = catalog.placement(file) else {
            continue;
        };
        if placement.count == 0 {
            continue;
        }
        let first_segment = ranges.partition_point(|range| range.ordinals().end <= placement.first);
        let last_segment = ranges
            .partition_point(|range| range.ordinals().end < placement.first + placement.count);
        assert!(first_segment <= last_segment);
        assert!(last_segment < dirty.len());
        if first_segment != last_segment {
            spanning.push((first_segment, last_segment));
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for &(first_segment, last_segment) in &spanning {
            let slice = &mut dirty[first_segment..=last_segment];
            if slice.iter().any(|&d| d) && slice.iter().any(|&d| !d) {
                slice.fill(true);
                changed = true;
            }
        }
    }
    assert!(spanning.iter().all(|&(a, b)| {
        let slice = &dirty[a..=b];
        slice.iter().all(|&d| d) || slice.iter().all(|&d| !d)
    }));
}

fn collect_dirty_inputs(catalog: &FileCatalog, dirty: &[bool]) -> DirtyInputs {
    let ranges = &catalog.sources.ranges;
    let mut disk_paths = Vec::new();
    let mut disk_deleted_ranges = HashMap::new();
    let mut inline_sources = Vec::new();
    for file in 0..catalog.sources.files.len() {
        let Some(placement) = catalog.placement(file) else {
            continue;
        };
        if placement.count == 0 {
            continue;
        }
        let segment_index = ranges.partition_point(|range| range.ordinals().end <= placement.first);
        if !dirty[segment_index] {
            continue;
        }
        let deleted_ranges = collect_file_deleted_ranges(
            catalog,
            placement.first..placement.first + placement.count,
        );
        if deleted_ranges.len() == placement.count {
            continue;
        }
        let source = &catalog.sources.files[file];
        if let Some(bytes) = &source.inline_bytes {
            let live_id =
                first_live_id(catalog, placement.first..placement.first + placement.count);
            inline_sources.push(DirtyInlineSource {
                id: live_id,
                path: source.path.clone(),
                bytes: bytes.clone(),
                deleted_ranges,
            });
        } else {
            let path = source.path.to_path_buf();
            if !deleted_ranges.is_empty() {
                disk_deleted_ranges.insert(path.clone(), deleted_ranges);
            }
            disk_paths.push(path);
        }
    }
    assert!(disk_deleted_ranges.len() <= disk_paths.len());
    DirtyInputs {
        disk_paths,
        disk_deleted_ranges,
        inline_sources,
    }
}

fn collect_file_deleted_ranges(
    catalog: &FileCatalog,
    range: std::ops::Range<usize>,
) -> Vec<(u64, u64)> {
    let mut deleted = Vec::new();
    for physical in range.clone() {
        let handle = catalog.sources.handle(physical);
        if catalog.tombstones.is_deleted(handle) {
            let loc = catalog.sources.row(physical).loc;
            deleted.push((loc.start, loc.end));
        }
    }
    assert!(deleted.len() <= range.len());
    deleted
}

fn first_live_id(catalog: &FileCatalog, range: std::ops::Range<usize>) -> Arc<str> {
    for physical in range {
        let handle = catalog.sources.handle(physical);
        if !catalog.tombstones.is_deleted(handle) {
            return catalog.sources.row(physical).id.clone();
        }
    }
    unreachable!("dirty inline source had at least one live record")
}

fn append_clean_segments(
    old: &FileCatalog,
    dirty: &[bool],
    state: &mut CompactedState,
) -> Result<(u32, HashMap<usize, usize>), Error> {
    let mut file_map: HashMap<usize, usize> = HashMap::new();
    let mut file_first: HashMap<usize, usize> = HashMap::new();
    let mut reused = 0u32;
    for (segment_index, &is_dirty) in dirty.iter().enumerate() {
        if is_dirty {
            continue;
        }
        let old_segment = &old.sources.chunks[segment_index];
        let segment_base = state.ranges.last().map_or(0, |range| range.ordinals().end);
        for (slot, row) in old_segment.rows.iter().enumerate() {
            let old_file = row.loc.file;
            file_first.entry(old_file).or_insert(segment_base + slot);
            if let std::collections::hash_map::Entry::Vacant(entry) = file_map.entry(old_file) {
                let new_file = state.files.len();
                entry.insert(new_file);
                let src = clone_clean_source(
                    &old.sources.files[old_file],
                    file_first[&old_file],
                    state.revision,
                );
                if old.tombstones.is_file_removed(old_file) {
                    assert!(state.tombstones.mark_file_removed(new_file));
                } else if !src.is_inline() {
                    state.routes.paths.insert(src.path.clone(), new_file);
                }
                state.files.push(src);
            }
        }
        // Preserve existing `disk_id` only when every row's file ID is unchanged so saved `.idx`
        // files remain exact; assign a fresh `disk_id` if file IDs shifted.
        let file_ids_unchanged = old_segment
            .rows
            .iter()
            .all(|row| file_map[&row.loc.file] == row.loc.file);
        let disk_id = if file_ids_unchanged && old_segment.disk_id > 0 {
            old_segment.disk_id
        } else {
            let id = state.next_segment_id;
            state.next_segment_id += 1;
            id
        };
        let remapped = clone_segment_with_file_map(old_segment, disk_id, |id| file_map[&id]);
        for (physical, row) in (segment_base..).zip(&remapped.rows) {
            state.routes.index_id(&row.id, physical);
        }
        segmentation::append(&mut state.ranges, remapped.indexes.count)?;
        state.chunks.push(remapped);
        state
            .tombstones
            .push_mask(old.tombstones.segment(segment_index).clone());
        reused += 1;
    }
    assert_eq!(state.chunks.len(), reused as usize);
    Ok((reused, file_map))
}

fn clone_clean_source(source: &Source, new_first: usize, revision: u64) -> Source {
    let placed = source.placed.get().map(|placement| {
        OnceLock::from(Placement {
            first: new_first,
            count: placement.count,
            revision,
            range_order: placement.range_order.clone(),
        })
    });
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
        opened: OnceLock::from(revision),
        placed: placed.unwrap_or_default(),
        failure: source
            .failure
            .get()
            .map(|f| OnceLock::from(Box::new((revision, f.1.clone()))))
            .unwrap_or_default(),
    };
    assert_eq!(cloned.path, source.path);
    assert!(cloned.placed.get().is_some());
    cloned
}

fn append_rebuilt_disk_delta(
    delta: super::delta::IngestedDelta,
    deleted_ranges: &HashMap<PathBuf, Vec<(u64, u64)>>,
    state: &mut CompactedState,
) -> Result<u32, Error> {
    let base_file = state.files.len();
    let base_physical = state.ranges.last().map_or(0, |range| range.ordinals().end);
    for local_id in 0..delta.files.len() {
        let src = clone_source_for_revision(&delta.files[local_id], state.revision, base_physical);
        let new_file = state.files.len();
        state.routes.paths.insert(src.path.clone(), new_file);
        state.files.push(src);
    }
    let rebuilt = u32::try_from(delta.chunks.len()).map_err(|_| Error::TooManySegments)?;
    for chunk in &delta.chunks {
        let disk_id = state.next_segment_id;
        state.next_segment_id += 1;
        let remapped = clone_segment_with_file_map(chunk, disk_id, |id| id + base_file);
        let segment_index = state.chunks.len();
        let segment_base = state.ranges.last().map_or(0, |range| range.ordinals().end);
        for (physical, row) in (segment_base..).zip(&remapped.rows) {
            state.routes.index_id(&row.id, physical);
        }
        let count = remapped.indexes.count;
        segmentation::append(&mut state.ranges, count)?;
        state.tombstones.push_segment();
        apply_partial_range_tombstones(
            &remapped,
            segment_index,
            &state.files,
            deleted_ranges,
            &mut state.tombstones,
        );
        state.chunks.push(remapped);
    }
    assert_eq!(state.chunks.len(), state.tombstones.segment_count());
    Ok(rebuilt)
}

fn apply_partial_range_tombstones(
    segment: &Segment,
    segment_index: usize,
    files: &FileTable,
    deleted_ranges: &HashMap<PathBuf, Vec<(u64, u64)>>,
    tombstones: &mut Tombstones,
) {
    if deleted_ranges.is_empty() {
        return;
    }
    let count = segment.indexes.count;
    for (slot, row) in segment.rows.iter().enumerate() {
        let path: &Path = &files[row.loc.file].path;
        if let Some(ranges) = deleted_ranges.get(path)
            && ranges.contains(&(row.loc.start, row.loc.end))
        {
            tombstones.mark_deleted(
                super::RecordHandle {
                    segment: segment_index,
                    slot: slot as u32,
                },
                count,
            );
        }
    }
    assert!(tombstones.segment(segment_index).len() <= u64::from(count));
}

/// One rebuilt inline source plus its extent and preserved partial tombstones.
struct RebuiltInlineSource {
    source: Source,
    first: usize,
    count: usize,
    range_order: Option<Box<[usize]>>,
    deleted_ranges: Vec<(u64, u64)>,
}

/// Re-indexed inline sources packed together into shared sealed segments.
struct PackedInlineDelta {
    sources: Vec<RebuiltInlineSource>,
    segments: Vec<Arc<Segment>>,
}

async fn stage_inline_source<L: FileLoader>(
    loader: &L,
    scratch: &mut L::Scratch,
    projector: &mut crate::storage::Projector<'_>,
    local_file: usize,
    item: &DirtyInlineSource,
) -> Result<(FileVersion, Vec<(Row, crate::storage::Projection)>), Error> {
    let version = FileVersion {
        len: item.bytes.len() as u64,
        modified: std::time::SystemTime::UNIX_EPOCH,
        created: None,
    };
    let mut staged = Vec::new();
    let input = FileInput {
        path: &item.path,
        version,
        bytes: &item.bytes,
    };
    loader
        .inline_records(&item.id, input, scratch, |range, emitted_id, record| {
            let projected = projector.project(record)?;
            staged.push((
                Row {
                    id: emitted_id.into(),
                    loc: Location {
                        file: local_file,
                        start: range.start,
                        end: range.end,
                    },
                },
                projected,
            ));
            Ok(())
        })
        .await?;
    assert_eq!(version.len, item.bytes.len() as u64);
    Ok((version, staged))
}

async fn rebuild_inline_sources<L: FileLoader>(
    loader: &L,
    settings: &Settings,
    options: BuildOptions,
    sources: Vec<DirtyInlineSource>,
) -> Result<PackedInlineDelta, Error> {
    let segment_records = options.resolve_segment_records()?;
    let segment_bytes = options.resolve_segment_bytes()?;
    let backend = DictionaryBackend::from_field_backend(options.field_backend);
    let mut builder = SegmentBuilder::new(settings, backend, options.fts_backend);
    let mut index = builder.start();
    let shared_targets = crate::storage::relations::SharedRelationTargets::default();
    let mut projector = crate::storage::Projector::new(settings, shared_targets.clone());
    let mut scratch = L::Scratch::default();
    let mut batch_rows = Vec::new();
    let mut segments = Vec::new();
    let mut out_sources = Vec::with_capacity(sources.len());
    let mut physical = 0usize;
    for (local_file, item) in sources.into_iter().enumerate() {
        let (version, staged) =
            stage_inline_source(loader, &mut scratch, &mut projector, local_file, &item).await?;
        let range_order = validate_inline_ranges(&staged)?;
        let first = physical;
        let count = staged.len();
        for (row, projected) in staged {
            builder.apply(&mut index, projected, &shared_targets)?;
            batch_rows.push(row);
            physical += 1;
            if index.count == segment_records || builder.staging_bytes() >= segment_bytes {
                let finished = std::mem::replace(&mut index, builder.empty_indexes());
                segments.push(Arc::new(Segment {
                    disk_id: 0,
                    rows: std::mem::take(&mut batch_rows),
                    indexes: builder.finish(finished, false),
                }));
            }
        }
        let source = Source::new_inline(item.path, item.bytes);
        assert!(source.version.set(version).is_ok());
        out_sources.push(RebuiltInlineSource {
            source,
            first,
            count,
            range_order,
            deleted_ranges: item.deleted_ranges,
        });
    }
    if !batch_rows.is_empty() {
        segments.push(Arc::new(Segment {
            disk_id: 0,
            rows: batch_rows,
            indexes: builder.finish(index, false),
        }));
    }
    assert!(segments.iter().all(|segment| !segment.rows.is_empty()));
    Ok(PackedInlineDelta {
        sources: out_sources,
        segments,
    })
}

fn append_rebuilt_inline_batch(
    delta: PackedInlineDelta,
    state: &mut CompactedState,
) -> Result<u32, Error> {
    let base_file = state.files.len();
    let base_physical = state.ranges.last().map_or(0, |range| range.ordinals().end);
    let mut deleted_by_file: HashMap<usize, Vec<(u64, u64)>> = HashMap::new();
    for item in delta.sources {
        let new_file = state.files.len();
        assert!(item.source.opened.set(state.revision).is_ok());
        assert!(
            item.source
                .placed
                .set(Placement {
                    first: base_physical + item.first,
                    count: item.count,
                    revision: state.revision,
                    range_order: item.range_order,
                })
                .is_ok()
        );
        if !item.deleted_ranges.is_empty() {
            deleted_by_file.insert(new_file, item.deleted_ranges);
        }
        state.files.push(item.source);
    }
    let rebuilt = u32::try_from(delta.segments.len()).map_err(|_| Error::TooManySegments)?;
    for segment in delta.segments {
        let disk_id = state.next_segment_id;
        state.next_segment_id += 1;
        let remapped = clone_segment_with_file_map(&segment, disk_id, |id| id + base_file);
        let segment_index = state.chunks.len();
        let segment_base = state.ranges.last().map_or(0, |range| range.ordinals().end);
        for (physical, row) in (segment_base..).zip(&remapped.rows) {
            state.routes.index_id(&row.id, physical);
        }
        let count = remapped.indexes.count;
        segmentation::append(&mut state.ranges, count)?;
        state.tombstones.push_segment();
        for (slot, row) in remapped.rows.iter().enumerate() {
            if deleted_by_file
                .get(&row.loc.file)
                .is_some_and(|ranges| ranges.contains(&(row.loc.start, row.loc.end)))
            {
                state.tombstones.mark_deleted(
                    super::RecordHandle {
                        segment: segment_index,
                        slot: slot as u32,
                    },
                    count,
                );
            }
        }
        state.chunks.push(remapped);
    }
    assert_eq!(state.chunks.len(), state.tombstones.segment_count());
    Ok(rebuilt)
}

fn preserve_empty_and_failed_files(
    old: &FileCatalog,
    copied_clean: &HashMap<usize, usize>,
    state: &mut CompactedState,
) {
    for file in 0..old.sources.files.len() {
        if copied_clean.contains_key(&file) || old.tombstones.is_file_removed(file) {
            continue;
        }
        let source = &old.sources.files[file];
        if source.is_inline() {
            continue;
        }
        if let Some(placement) = old.placement(file)
            && placement.count == 0
        {
            let new_file = state.files.len();
            let src = clone_clean_source(source, 0, state.revision);
            state.routes.paths.insert(src.path.clone(), new_file);
            state.files.push(src);
        } else if old.placement(file).is_none()
            && source
                .failure
                .get()
                .is_some_and(|f| f.0 <= old.source_revision)
        {
            let new_file = state.files.len();
            let src = clone_source_for_revision(source, state.revision, 0);
            state.routes.paths.insert(src.path.clone(), new_file);
            state.files.push(src);
        }
    }
    // Rebuilt files may have recovered or failed again. Use only their new diagnostic.
    state.failures = (0..state.files.len())
        .filter(|&id| !state.tombstones.is_file_removed(id))
        .filter_map(|id| state.files[id].failure.get().map(|entry| entry.1.clone()))
        .collect();
}

impl<L: FileLoader> FileCollection<L> {
    /// Compact tombstoned or overly fragmented delta segments while keeping clean base segments
    /// untouched.
    pub async fn compact(&mut self, policy: CompactPolicy) -> Result<CompactSummary, Error> {
        let started = Instant::now();
        self.require_unmapped()?;
        let segments_before =
            u32::try_from(self.segments.len()).map_err(|_| Error::TooManySegments)?;
        let segment_records = self.options.resolve_segment_records()?;
        let dirty = classify_segments(&self.catalog, segment_records, policy);
        if !dirty.iter().any(|&d| d) {
            return Ok(CompactSummary {
                segments_before,
                segments_after: segments_before,
                segments_reused: segments_before,
                segments_rebuilt: 0,
                tombstones_reclaimed: 0,
                elapsed_ns: started.elapsed().as_nanos(),
            });
        }
        let dirty_inputs = collect_dirty_inputs(&self.catalog, &dirty);
        let disk_delta = if dirty_inputs.disk_paths.is_empty() {
            None
        } else {
            Some(
                ingest_paths_into_delta(
                    self.loader.clone(),
                    self.settings.clone(),
                    self.options,
                    self.catalog.path_order,
                    dirty_inputs.disk_paths,
                )
                .await?,
            )
        };
        let inline_delta = if dirty_inputs.inline_sources.is_empty() {
            None
        } else {
            Some(
                rebuild_inline_sources(
                    &*self.loader,
                    &self.settings,
                    self.options,
                    dirty_inputs.inline_sources,
                )
                .await?,
            )
        };
        let mut summary = self.commit_compaction(
            segments_before,
            &dirty,
            disk_delta,
            &dirty_inputs.disk_deleted_ranges,
            inline_delta,
        )?;
        summary.elapsed_ns = started.elapsed().as_nanos();
        Ok(summary)
    }

    fn commit_compaction(
        &mut self,
        segments_before: u32,
        dirty: &[bool],
        disk_delta: Option<IngestedDelta>,
        disk_deleted_ranges: &HashMap<PathBuf, Vec<(u64, u64)>>,
        inline_delta: Option<PackedInlineDelta>,
    ) -> Result<CompactSummary, Error> {
        let old_deleted = self.catalog.tombstones.deleted_count();
        let new_revision = self.catalog.revision + 1;
        let mut state = CompactedState {
            files: FileTable::default(),
            chunks: Vec::new(),
            ranges: Vec::new(),
            tombstones: Tombstones::default(),
            routes: Routes::default(),
            failures: Vec::new(),
            revision: new_revision,
            next_segment_id: self.catalog.next_segment_id,
        };
        let (segments_reused, copied_clean) =
            append_clean_segments(&self.catalog, dirty, &mut state)?;
        let mut segments_rebuilt = match disk_delta {
            Some(delta) => append_rebuilt_disk_delta(delta, disk_deleted_ranges, &mut state)?,
            None => 0,
        };
        if let Some(delta) = inline_delta {
            segments_rebuilt += append_rebuilt_inline_batch(delta, &mut state)?;
        }
        assert_eq!(
            segments_reused + segments_rebuilt,
            state.chunks.len() as u32
        );
        let segments_reused = pack_compacted(&mut state, self.options, segments_reused)?;
        let segments_rebuilt = state.chunks.len() as u32 - segments_reused;
        preserve_empty_and_failed_files(&self.catalog, &copied_clean, &mut state);
        let tombstones_reclaimed = old_deleted.saturating_sub(state.tombstones.deleted_count());
        let segments_after =
            u32::try_from(state.chunks.len()).map_err(|_| Error::TooManySegments)?;
        assert_eq!(segments_after, segments_reused + segments_rebuilt);
        self.failures = state.failures;
        self.catalog = Arc::new(FileCatalog {
            seen_paths: self.catalog.seen_paths.clone(),
            seen_relations: self.catalog.seen_relations.clone(),
            sources: super::catalog::Sources::new(state.files, state.chunks, state.ranges, false),
            routes: Arc::new(RwLock::new(state.routes)),
            revision: new_revision,
            source_revision: new_revision,
            next_segment_id: state.next_segment_id,
            collection_uid: self.catalog.collection_uid,
            saved_at: self.catalog.saved_at,
            path_order: self.catalog.path_order,
            bases: OnceLock::new(),
            tombstones: state.tombstones,
        });
        self.rebuild_indexes();
        Ok(CompactSummary {
            segments_before,
            segments_after,
            segments_reused,
            segments_rebuilt,
            tombstones_reclaimed,
            elapsed_ns: 0,
        })
    }
}
