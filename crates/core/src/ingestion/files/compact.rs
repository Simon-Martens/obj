//! Segment compaction that reuses clean base segments without reopening untouched files.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, RwLock},
    time::Instant,
};

use super::{
    FailedFile, FileCatalog, FileCollection, FileLoader,
    catalog::{FileTable, Placement, Routes, Segment, Source},
    delta::{
        IngestedDelta, clone_segment_with_file_map, clone_source_for_revision,
        ingest_paths_into_delta,
    },
    tombstones::Tombstones,
};
use crate::{BuildOptions, Error, segmentation};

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
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize)]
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
    file: usize,
    path: Arc<Path>,
    bytes: Arc<[u8]>,
    deleted_ordinals: Vec<usize>,
}

/// Live file-backed and inline sources belonging to dirty segments that must be rebuilt.
struct DirtyInputs {
    disk_paths: Vec<PathBuf>,
    disk_deleted_ordinals: HashMap<PathBuf, Vec<usize>>,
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
    let (pieces, original_ids) = extract_pieces(state, start);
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

fn extract_pieces(state: &mut CompactedState, start: usize) -> (Vec<super::pack::Piece>, Vec<u64>) {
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
            field_bytes: crate::storage::repack::field_costs(&segment.indexes),
            index: segment.indexes,
            rows: segment.rows,
        });
    }
    assert_eq!(pieces.len(), original_ids.len());
    (pieces, original_ids)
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
    let mut disk_deleted_ordinals = HashMap::new();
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
        let deleted_ordinals = collect_file_deleted_ordinals(
            catalog,
            placement.first..placement.first + placement.count,
        );
        if deleted_ordinals.len() == placement.count {
            continue;
        }
        let table = &catalog.sources.files;
        if let Some(bytes) = table.inline_bytes(file) {
            inline_sources.push(DirtyInlineSource {
                file,
                path: table.file_path(file).into_owned().into(),
                bytes: Arc::from(bytes.as_ref()),
                deleted_ordinals,
            });
        } else {
            let path = table.file_path(file).into_owned();
            if !deleted_ordinals.is_empty() {
                disk_deleted_ordinals.insert(path.clone(), deleted_ordinals);
            }
            disk_paths.push(path);
        }
    }
    assert!(disk_deleted_ordinals.len() <= disk_paths.len());
    DirtyInputs {
        disk_paths,
        disk_deleted_ordinals,
        inline_sources,
    }
}

fn collect_file_deleted_ordinals(
    catalog: &FileCatalog,
    range: std::ops::Range<usize>,
) -> Vec<usize> {
    let mut deleted = Vec::new();
    for physical in range.clone() {
        let handle = catalog.sources.handle(physical);
        if catalog.tombstones.is_deleted(handle) {
            deleted.push(physical - range.start);
        }
    }
    assert!(deleted.len() <= range.len());
    deleted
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
        for slot in 0..old_segment.rows.len() {
            let old_file = old_segment.rows.loc(slot as u32).file;
            file_first.entry(old_file).or_insert(segment_base + slot);
            if let std::collections::hash_map::Entry::Vacant(entry) = file_map.entry(old_file) {
                let new_file = state.files.len();
                entry.insert(new_file);
                let src = old.sources.files.materialize_source(
                    old_file,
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
        // Preserve existing `disk_id` and `disk_identity` when every row's file ID is unchanged
        // so clean segments stay mapped and save() reuses their `.idx` files without re-encoding.
        let file_ids_unchanged = (0..old_segment.indexes.count).all(|slot| {
            let file = old_segment.rows.loc(slot).file;
            file_map[&file] == file
        });
        let remapped = if file_ids_unchanged && old_segment.disk_id > 0 {
            Arc::new(Segment {
                disk_identity: old_segment.disk_identity,
                disk_id: old_segment.disk_id,
                rows: old_segment.rows.clone(),
                indexes: old_segment.indexes.clone(),
            })
        } else {
            let disk_id = state.next_segment_id;
            state.next_segment_id += 1;
            clone_segment_with_file_map(old_segment, disk_id, |id| file_map[&id])?
        };
        for (physical, slot) in (segment_base..).zip(0..remapped.indexes.count) {
            state.routes.index_id(remapped.rows.id(slot), physical);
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

fn append_rebuilt_disk_delta(
    delta: super::delta::IngestedDelta,
    deleted_ordinals: &HashMap<PathBuf, Vec<usize>>,
    state: &mut CompactedState,
) -> Result<u32, Error> {
    let base_file = state.files.len();
    let base_physical = state.ranges.last().map_or(0, |range| range.ordinals().end);
    for local_id in 0..delta.files.len() {
        let src = clone_source_for_revision(
            delta.files.delta_source(local_id),
            state.revision,
            base_physical,
        );
        let new_file = state.files.len();
        state.routes.paths.insert(src.path.clone(), new_file);
        state.files.push(src);
    }
    let rebuilt = u32::try_from(delta.chunks.len()).map_err(|_| Error::TooManySegments)?;
    for chunk in &delta.chunks {
        let disk_id = state.next_segment_id;
        state.next_segment_id += 1;
        let remapped = clone_segment_with_file_map(chunk, disk_id, |id| id + base_file)?;
        let segment_index = state.chunks.len();
        let segment_base = state.ranges.last().map_or(0, |range| range.ordinals().end);
        for (physical, slot) in (segment_base..).zip(0..remapped.indexes.count) {
            state.routes.index_id(remapped.rows.id(slot), physical);
        }
        let count = remapped.indexes.count;
        segmentation::append(&mut state.ranges, count)?;
        state.tombstones.push_segment();
        apply_partial_ordinal_tombstones(
            &remapped,
            segment_index,
            segment_base,
            &state.files,
            deleted_ordinals,
            &mut state.tombstones,
        );
        state.chunks.push(remapped);
    }
    assert_eq!(state.chunks.len(), state.tombstones.segment_count());
    Ok(rebuilt)
}

fn apply_partial_ordinal_tombstones(
    segment: &Segment,
    segment_index: usize,
    segment_base: usize,
    files: &FileTable,
    deleted_ordinals: &HashMap<PathBuf, Vec<usize>>,
    tombstones: &mut Tombstones,
) {
    if deleted_ordinals.is_empty() {
        return;
    }
    let count = segment.indexes.count;
    for slot in 0..segment.indexes.count {
        let loc = segment.rows.loc(slot);
        let source = files.delta_source(loc.file);
        let path: &Path = &source.path;
        if let Some(ranges) = deleted_ordinals.get(path)
            && ranges
                .binary_search(&(segment_base + slot as usize - source.placed.get().unwrap().first))
                .is_ok()
        {
            tombstones.mark_deleted(
                super::RecordHandle {
                    segment: segment_index,
                    slot,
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
    deleted_ordinals: Vec<usize>,
}

/// Re-indexed inline sources packed together into shared sealed segments.
struct PackedInlineDelta {
    sources: Vec<RebuiltInlineSource>,
    segments: Vec<Arc<Segment>>,
}

/// Retain sealed inline projections. Replaying a loader cannot reproduce the ID, fields or
/// tags a caller supplied to add_record, even when the retained bytes are valid loader input.
fn rebuild_inline_sources(
    catalog: &FileCatalog,
    options: BuildOptions,
    sources: Vec<DirtyInlineSource>,
) -> Result<PackedInlineDelta, Error> {
    let mut rebuilt = Vec::with_capacity(sources.len());
    let mut runs: Vec<(
        usize,
        std::ops::Range<u32>,
        super::row_section::RowSectionBuilder,
    )> = Vec::new();
    let mut physical = 0;
    for (local_file, item) in sources.into_iter().enumerate() {
        let placement = catalog.placement(item.file).expect("live inline source");
        let mut next = placement.first;
        let end = next + placement.count;
        while next < end {
            let handle = catalog.sources.handle(next);
            let segment = &catalog.sources.chunks[handle.segment];
            let take = (end - next).min((segment.indexes.count - handle.slot) as usize);
            let slots = handle.slot..handle.slot + take as u32;
            // Group adjacent original rows before repacking so common dictionaries are copied once.
            if runs
                .last()
                .is_none_or(|(seg, range, _)| *seg != handle.segment || range.end != slots.start)
            {
                runs.push((
                    handle.segment,
                    slots.start..slots.start,
                    super::row_section::RowSectionBuilder::default(),
                ));
            }
            let (_, range, rows) = runs.last_mut().unwrap();
            range.end = slots.end;
            rows.append_from_mapped(&segment.rows, slots, |_| local_file)?;
            next += take;
        }
        let source = Source::new_inline(item.path, item.bytes);
        assert!(
            source
                .version
                .set(catalog.sources.files.version(item.file).unwrap())
                .is_ok()
        );
        rebuilt.push(RebuiltInlineSource {
            source,
            first: physical,
            count: placement.count,
            range_order: placement.range_order.to_boxed(placement.count),
            deleted_ordinals: item.deleted_ordinals,
        });
        physical += placement.count;
    }
    let mut pieces = Vec::with_capacity(runs.len());
    for (seg, range, mut rows) in runs {
        use crate::storage::repack::{IndexSlice, field_costs, repack};
        let count = range.len() as u32;
        let slice = IndexSlice {
            index: catalog.sources.chunks[seg].indexes.clone(),
            range,
        };
        let (index, remaps) = repack(vec![slice], count, 1)?;
        rows.remap_tags(&[count as usize], &remaps, index.tags.as_deref());
        let rows = rows.seal(index.tags.is_some())?;
        pieces.push(super::pack::Piece {
            rows,
            field_bytes: field_costs(&index),
            index,
        });
    }
    let workers = options.workers(pieces.len());
    Ok(PackedInlineDelta {
        sources: rebuilt,
        segments: super::pack::segments(pieces, options, workers)?,
    })
}

fn append_rebuilt_inline_batch(
    delta: PackedInlineDelta,
    state: &mut CompactedState,
) -> Result<u32, Error> {
    let base_file = state.files.len();
    let base_physical = state.ranges.last().map_or(0, |range| range.ordinals().end);
    let mut deleted_by_file: HashMap<usize, Vec<usize>> = HashMap::new();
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
        if !item.deleted_ordinals.is_empty() {
            deleted_by_file.insert(new_file, item.deleted_ordinals);
        }
        state.files.push(item.source);
    }
    let rebuilt = u32::try_from(delta.segments.len()).map_err(|_| Error::TooManySegments)?;
    for segment in delta.segments {
        let disk_id = state.next_segment_id;
        state.next_segment_id += 1;
        let remapped = clone_segment_with_file_map(&segment, disk_id, |id| id + base_file)?;
        let segment_index = state.chunks.len();
        let segment_base = state.ranges.last().map_or(0, |range| range.ordinals().end);
        for (physical, slot) in (segment_base..).zip(0..remapped.indexes.count) {
            state.routes.index_id(remapped.rows.id(slot), physical);
        }
        let count = remapped.indexes.count;
        segmentation::append(&mut state.ranges, count)?;
        state.tombstones.push_segment();
        for slot in 0..remapped.indexes.count {
            let loc = remapped.rows.loc(slot);
            if deleted_by_file.get(&loc.file).is_some_and(|ranges| {
                ranges
                    .binary_search(
                        &(segment_base + slot as usize
                            - state
                                .files
                                .delta_source(loc.file)
                                .placed
                                .get()
                                .unwrap()
                                .first),
                    )
                    .is_ok()
            }) {
                state.tombstones.mark_deleted(
                    super::RecordHandle {
                        segment: segment_index,
                        slot,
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
        let table = &old.sources.files;
        if table.is_inline(file) {
            continue;
        }
        if let Some(placement) = old.placement(file)
            && placement.count == 0
        {
            let new_file = state.files.len();
            let src = table.materialize_source(file, 0, state.revision);
            state.routes.paths.insert(src.path.clone(), new_file);
            state.files.push(src);
        } else if old.placement(file).is_none()
            && table.failure(file, old.source_revision).is_some()
        {
            let new_file = state.files.len();
            let src = table.materialize_source(file, 0, state.revision);
            state.routes.paths.insert(src.path.clone(), new_file);
            state.files.push(src);
        }
    }
    // Rebuilt files may have recovered or failed again. Use only their new diagnostic.
    state.failures = (0..state.files.len())
        .filter(|&id| !state.tombstones.is_file_removed(id))
        .filter_map(|id| {
            state
                .files
                .delta_source(id)
                .failure
                .get()
                .map(|entry| entry.1.clone())
        })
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
            Some(rebuild_inline_sources(
                &self.catalog,
                self.options,
                dirty_inputs.inline_sources,
            )?)
        };
        let mut summary = self.commit_compaction(
            segments_before,
            &dirty,
            disk_delta,
            &dirty_inputs.disk_deleted_ordinals,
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
        disk_deleted_ordinals: &HashMap<PathBuf, Vec<usize>>,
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
            Some(delta) => append_rebuilt_disk_delta(delta, disk_deleted_ordinals, &mut state)?,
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
            seen_paths_complete: self.catalog.seen_paths_complete,
            seen_paths: self.catalog.seen_paths.clone(),
            seen_path_types: self.catalog.seen_path_types.clone(),
            seen_relations: self.catalog.seen_relations.clone(),
            sources: super::catalog::Sources::new(state.files, state.chunks, state.ranges, false),
            has_duplicate_ids: !state.routes.additional.is_empty(),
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
