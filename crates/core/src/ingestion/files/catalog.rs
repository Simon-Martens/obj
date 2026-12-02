//! Immutable segment rows and revision-scoped views of append-only routing tables.
use super::*;
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock, RwLock, Weak},
    time::SystemTime,
};

/// Metadata captured from the handle used to read this file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileVersion {
    pub len: u64,
    pub modified: SystemTime,
    /// Filesystem creation time, when available on the opened handle.
    pub created: Option<SystemTime>,
}

/// Stable within a build, including snapshots acquired before completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RecordHandle {
    pub segment: usize,
    pub slot: u32,
}

/// Placement queued alongside the sealed segments, in worker emission order.
pub(super) struct FileExtent {
    pub failure: Option<Box<FailedFile>>,
    pub file: usize,
    pub count: usize,
    pub range_order: Option<Box<[usize]>>,
    /// Deterministic 64-bit content fingerprint captured while reading the source bytes.
    pub content_hash: u64,
}

/// A file's immutable published extent in physical segment order.
#[derive(Clone)]
pub(super) struct Placement {
    pub first: usize,
    pub count: usize,
    pub revision: u64,
    pub range_order: Option<Box<[usize]>>,
}

/// One shared source, including metadata for failures before the first record.
/// Disk-backed sources have `inline_bytes = None`; file-less in-memory sources hold `Some(bytes)`.
pub(super) struct Source {
    pub path: Arc<Path>,
    pub inline_bytes: Option<Arc<[u8]>>,
    pub version: OnceLock<FileVersion>,
    /// 64-bit content fingerprint captured during ingestion for 2-tier `refresh()` verification.
    pub content_hash: OnceLock<u64>,
    pub mapping: Mutex<Weak<memmap2::Mmap>>,
    pub opened: OnceLock<u64>,
    pub placed: OnceLock<Placement>,
    pub failure: OnceLock<Box<(u64, super::failure::FailedFile)>>,
}
impl Source {
    pub fn new(path: Arc<Path>) -> Self {
        Self {
            path,
            inline_bytes: None,
            version: Default::default(),
            content_hash: Default::default(),
            mapping: Default::default(),
            opened: Default::default(),
            placed: Default::default(),
            failure: Default::default(),
        }
    }

    /// Create a file-less in-memory source backed directly by `bytes`.
    pub fn new_inline(path: Arc<Path>, bytes: Arc<[u8]>) -> Self {
        assert!(!path.as_os_str().is_empty());
        let source = Self {
            path,
            inline_bytes: Some(bytes),
            version: Default::default(),
            content_hash: Default::default(),
            mapping: Default::default(),
            opened: Default::default(),
            placed: Default::default(),
            failure: Default::default(),
        };
        assert!(source.is_inline());
        source
    }

    pub fn is_inline(&self) -> bool {
        self.inline_bytes.is_some()
    }

    /// Clone initialized metadata into an independent `Source` without sharing tail page slots.
    pub fn clone_snapshot(&self) -> Self {
        let cloned = Self {
            path: self.path.clone(),
            inline_bytes: self.inline_bytes.clone(),
            version: self
                .version
                .get()
                .copied()
                .map(OnceLock::from)
                .unwrap_or_default(),
            content_hash: self
                .content_hash
                .get()
                .copied()
                .map(OnceLock::from)
                .unwrap_or_default(),
            mapping: Mutex::default(),
            opened: self
                .opened
                .get()
                .copied()
                .map(OnceLock::from)
                .unwrap_or_default(),
            placed: self
                .placed
                .get()
                .cloned()
                .map(OnceLock::from)
                .unwrap_or_default(),
            failure: self
                .failure
                .get()
                .cloned()
                .map(OnceLock::from)
                .unwrap_or_default(),
        };
        assert_eq!(cloned.is_inline(), self.is_inline());
        assert_eq!(cloned.path, self.path);
        cloned
    }

    /// Clone this source with a refreshed `FileVersion` (preserving `content_hash` and placement).
    pub fn clone_with_version(&self, version: FileVersion) -> Self {
        let mut cloned = self.clone_snapshot();
        cloned.version = OnceLock::from(version);
        assert_eq!(cloned.version.get().copied(), Some(version));
        assert_eq!(cloned.path, self.path);
        cloned
    }
}

/// Coordinates in a source file.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct Location {
    pub file: usize,
    pub start: u64,
    pub end: u64,
}

/// A row lives exactly once, in the segment containing its postings.
pub(super) struct Row {
    pub id: Arc<str>,
    pub loc: Location,
}

/// Sealed catalog and search dictionaries sharing one slot space.
pub(super) struct Segment {
    /// Stable monotonic segment file ID (`seg_{disk_id:08}.idx`), `0` only while unpublished.
    pub disk_id: u64,
    pub rows: Vec<Row>,
    pub indexes: SegmentIndexes,
}

/// Append-only routes shared across revisions. Publication fences every lookup.
#[derive(Clone, Default)]
pub(super) struct Routes {
    pub paths: HashMap<Arc<Path>, usize>,
    /// Physical row of the first publication for each loader ID.
    first_by_id: HashMap<Arc<str>, usize>,
    /// Only repeated IDs need a posting list. Rows are appended in physical order.
    additional: HashMap<usize, Vec<usize>>,
}
impl Routes {
    pub(super) fn with_capacity(paths: usize, ids: usize) -> Self {
        Self {
            paths: HashMap::with_capacity(paths),
            first_by_id: HashMap::with_capacity(ids),
            additional: HashMap::new(),
        }
    }

    pub(super) fn index_id(&mut self, id: &Arc<str>, row: usize) {
        match self.first_by_id.entry(id.clone()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(row);
            }
            std::collections::hash_map::Entry::Occupied(entry) => {
                self.additional.entry(*entry.get()).or_default().push(row);
            }
        }
    }
}

/// Logical file ordering, cumulative record bases, and physical monotonicity flag.
pub(super) struct FileOrder {
    pub files: Vec<usize>,
    pub bases: Vec<usize>,
    pub is_monotonic: bool,
}

/// Snapshot clones pin the initialized prefix of shared, append-only source pages.
#[derive(Default, Clone)]
pub(super) struct FileTable {
    pages: Vec<Arc<[OnceLock<Source>]>>,
    len: usize,
}

const _: () = assert!(FileTable::PAGE > 0);

impl FileTable {
    const PAGE: usize = 256;

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn push(&mut self, source: Source) {
        if self.len.is_multiple_of(Self::PAGE) {
            // Initialize the slots directly in the shared page allocation.
            self.pages.push(
                std::iter::repeat_with(OnceLock::new)
                    .take(Self::PAGE)
                    .collect(),
            );
        }
        let slot = &self.pages[self.len / Self::PAGE][self.len % Self::PAGE];
        assert!(slot.set(source).is_ok());
        self.len += 1;
    }

    /// Push a source onto a possibly-shared snapshot table, detaching a shared partial tail page
    /// so independent snapshots mutating concurrently never collide on the same `OnceLock` slot.
    pub fn push_detached(&mut self, source: Source) {
        if !self.len.is_multiple_of(Self::PAGE) {
            self.detach_tail();
        }
        self.push(source);
    }

    fn detach_tail(&mut self) {
        let used = self.len % Self::PAGE;
        assert!(used > 0 && used < Self::PAGE);
        let last = self.pages.last_mut().expect("nonempty tail page");
        if Arc::strong_count(last) <= 1 {
            return;
        }
        let mut fresh = Vec::with_capacity(Self::PAGE);
        for slot in &last[..used] {
            let cell = OnceLock::new();
            if let Some(source) = slot.get() {
                assert!(cell.set(source.clone_snapshot()).is_ok());
            }
            fresh.push(cell);
        }
        fresh.resize_with(Self::PAGE, OnceLock::new);
        assert_eq!(fresh.len(), Self::PAGE);
        *last = fresh.into();
    }

    /// Snapshot-safely replace recorded `FileVersion` metadata for the given file IDs.
    /// Affected pages are copy-on-written so previously cloned snapshots keep their old versions.
    pub fn update_versions(&mut self, updates: &[(usize, FileVersion)]) {
        if updates.is_empty() {
            return;
        }
        let mut by_page: HashMap<usize, Vec<(usize, FileVersion)>> = HashMap::new();
        for &(id, version) in updates {
            assert!(id < self.len);
            by_page
                .entry(id / Self::PAGE)
                .or_default()
                .push((id % Self::PAGE, version));
        }
        for (page_idx, page_updates) in by_page {
            let existing = &self.pages[page_idx];
            let mut fresh = Vec::with_capacity(Self::PAGE);
            for slot in existing.iter() {
                let cell = OnceLock::new();
                if let Some(source) = slot.get() {
                    assert!(cell.set(source.clone_snapshot()).is_ok());
                }
                fresh.push(cell);
            }
            for (slot_idx, version) in page_updates {
                let old = existing[slot_idx].get().expect("initialized source slot");
                fresh[slot_idx] = OnceLock::from(old.clone_with_version(version));
            }
            assert_eq!(fresh.len(), Self::PAGE);
            self.pages[page_idx] = fresh.into();
        }
    }

    pub fn get(&self, i: usize) -> Option<&Source> {
        // A later registration can initialize a shared tail slot beyond this snapshot's prefix.
        if i >= self.len {
            return None;
        }
        self.pages[i / Self::PAGE][i % Self::PAGE].get()
    }

    pub fn order(&self, revision: u64, path_order: bool) -> Arc<FileOrder> {
        let mut files: Vec<_> = (0..self.len)
            .filter(|&i| self[i].placed.get().is_some_and(|p| p.revision <= revision))
            .collect();
        if path_order && files.len() > 1 {
            self.sort_by_path(&mut files);
        }
        let mut bases = vec![0; self.len];
        let mut next = 0;
        let mut prev_physical_end = 0;
        let mut is_monotonic = true;
        for &i in &files {
            let placement = self[i].placed.get().unwrap();
            bases[i] = next;
            next += placement.count;
            if placement.count > 0 {
                // Nonempty files occupy disjoint physical ranges [first, first + count).
                // Physical order equals logical order iff nonempty placements never move backward.
                if placement.first < prev_physical_end {
                    is_monotonic = false;
                }
                prev_physical_end = placement.first + placement.count;
            }
        }
        assert_eq!(bases.len(), self.len);
        Arc::new(FileOrder {
            files,
            bases,
            is_monotonic,
        })
    }

    fn sort_by_path(&self, files: &mut Vec<usize>) {
        let parent = self[files[0]].path.parent();
        let mut by_name: Vec<(&std::ffi::OsStr, usize)> = Vec::with_capacity(files.len());
        let mut shared_parent = true;
        for &index in files.iter() {
            let path = &self[index].path;
            if path.parent() == parent
                && let Some(name) = path.file_name()
            {
                by_name.push((name, index));
            } else {
                shared_parent = false;
                break;
            }
        }
        if shared_parent {
            if !by_name.is_sorted_by_key(|&(name, _)| name) {
                by_name.sort_unstable_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));
            }
            files.clear();
            files.extend(by_name.into_iter().map(|(_, index)| index));
            return;
        }
        drop(by_name);
        let mut by_path: Vec<(&Path, usize)> = files
            .iter()
            .map(|&index| (self[index].path.as_ref(), index))
            .collect();
        if !by_path.is_sorted_by_key(|&(path, _)| path) {
            by_path.sort_unstable_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));
        }
        files.clear();
        files.extend(by_path.into_iter().map(|(_, index)| index));
    }
}
impl std::ops::Index<usize> for FileTable {
    type Output = Source;
    fn index(&self, i: usize) -> &Self::Output {
        self.get(i).unwrap()
    }
}
impl Source {
    pub(super) fn entry(&self, handle: usize, revision: u64) -> Option<FileEntry> {
        let status = if let Some(f) = self.failure.get().filter(|f| f.0 <= revision) {
            FileStatus::Failed(f.1.clone())
        } else if let Some(p) = self.placed.get().filter(|p| p.revision <= revision) {
            FileStatus::Indexed(p.count)
        } else if self.opened.get().is_some_and(|&r| r <= revision) {
            FileStatus::Parsing
        } else {
            return None;
        };
        Some(FileEntry {
            handle,
            path: self.path.clone(),
            version: self.version.get().copied(),
            status,
        })
    }
}
/// Physical segment order is independent of logical loader order.
#[derive(Clone)]
pub(crate) struct Sources {
    pub(super) files: FileTable,
    pub(super) chunks: Vec<Arc<Segment>>,
    pub(super) ranges: Vec<SegmentRange>,
    pub(super) mapped: bool,
    has_raw: bool,
}
impl Sources {
    pub(super) fn new(
        files: FileTable,
        chunks: Vec<Arc<Segment>>,
        ranges: Vec<SegmentRange>,
        mapped: bool,
    ) -> Self {
        assert_eq!(chunks.len(), ranges.len());
        let has_raw = chunks
            .iter()
            .any(|chunk| chunk.indexes.raw_fallback.is_some());
        Self {
            files,
            chunks,
            ranges,
            mapped,
            has_raw,
        }
    }

    pub(super) fn push_chunk(&mut self, segment: Arc<Segment>) {
        self.has_raw |= segment.indexes.raw_fallback.is_some();
        self.chunks.push(segment);
    }

    pub(super) fn source(&self, i: usize) -> &Source {
        &self.files[i]
    }
    pub(crate) fn handle(&self, i: usize) -> RecordHandle {
        let segment = self.ranges.partition_point(|s| s.ordinals().end <= i);
        RecordHandle {
            segment,
            slot: (i - self.ranges[segment].ordinals().start) as u32,
        }
    }
    pub(super) fn row(&self, i: usize) -> &Row {
        let h = self.handle(i);
        &self.chunks[h.segment].rows[h.slot as usize]
    }
}

/// Immutable record view at one published revision.
#[derive(Clone)]
pub struct FileCatalog {
    pub(crate) seen_paths: Arc<[crate::Path]>,
    pub(crate) seen_relations: Arc<[(crate::Path, Vec<String>)]>,
    pub(crate) sources: Sources,
    pub(super) routes: Arc<RwLock<Routes>>,
    /// Logical snapshot revision, incremented on publication and in-memory deletions.
    pub(super) revision: u64,
    /// Immutable publication fence into shared `FileTable` source entries.
    pub(super) source_revision: u64,
    /// Next monotonic segment file ID (`seg_<id>.idx`) to assign on publication or compaction.
    pub(super) next_segment_id: u64,
    /// Unique lineage ID distinguishing this collection from unrelated builds saved to the same dir.
    pub(super) collection_uid: u64,
    /// Wall clock recorded when this collection was last persisted (Milestone 4/5).
    pub(super) saved_at: Option<SystemTime>,
    pub(super) path_order: bool,
    pub(super) bases: OnceLock<Arc<FileOrder>>,
    pub(crate) tombstones: tombstones::Tombstones,
}
/// Metadata for a record; ordinal is monotonic in logical input order within this snapshot
/// (dense when no records are deleted), and handle survives later snapshots.
#[derive(Debug, Clone)]
pub struct FileHit<'a> {
    pub is_raw_fallback: bool,
    pub ordinal: u64,
    pub handle: RecordHandle,
    pub id: &'a str,
    pub path: &'a Path,
    pub range: Range<u64>,
    pub version: FileVersion,
}
impl FileCatalog {
    pub(crate) fn raw_slots(&self, segment: usize) -> Option<&crate::storage::Slots> {
        self.sources.chunks[segment].indexes.raw_fallback.as_deref()
    }
    pub(crate) fn has_raw_fallback(&self) -> bool {
        self.sources.has_raw
    }
    pub(crate) fn is_raw_fallback(&self, handle: RecordHandle) -> bool {
        self.sources.has_raw
            && self
                .raw_slots(handle.segment)
                .is_some_and(|s| s.contains(handle.slot))
    }
    pub(crate) fn raw_failure(&self, ordinal: usize) -> Option<&FailedFile> {
        let file = self.sources.row(ordinal).loc.file;
        self.sources
            .source(file)
            .failure
            .get()
            .filter(|v| v.0 <= self.source_revision)
            .map(|v| &v.1)
    }
    /// Total published physical slots across all sealed segments, including tombstones.
    pub(crate) fn physical_len(&self) -> usize {
        let len = self.sources.ranges.last().map_or(0, |s| s.ordinals().end);
        assert!(self.tombstones.deleted_count() as usize <= len);
        len
    }
    /// Number of tombstoned (logically deleted) slots in this snapshot.
    pub fn deleted_len(&self) -> usize {
        let deleted = self.tombstones.deleted_count() as usize;
        assert!(deleted <= self.physical_len());
        deleted
    }
    /// Number of live (non-deleted) records in this snapshot.
    pub fn len(&self) -> usize {
        let physical = self.physical_len();
        let deleted = self.tombstones.deleted_count() as usize;
        assert!(deleted <= physical);
        physical - deleted
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub(super) fn placement(&self, f: usize) -> Option<&Placement> {
        if self.tombstones.is_file_removed(f) {
            return None;
        }
        self.sources
            .files
            .get(f)?
            .placed
            .get()
            .filter(|p| p.revision <= self.source_revision)
    }
    pub(crate) fn is_inline_ordinal(&self, ordinal: usize) -> bool {
        self.sources.files[self.sources.row(ordinal).loc.file].is_inline()
    }

    pub(crate) fn has_duplicate_ids(&self) -> bool {
        !self.routes.read().unwrap().additional.is_empty()
    }

    pub(crate) fn rows_for_id(&self, id: &str) -> Vec<usize> {
        let limit = self.physical_len();
        let routes = self.routes.read().unwrap();
        let Some(&first) = routes.first_by_id.get(id).filter(|&&row| row < limit) else {
            return Vec::new();
        };
        let mut rows = vec![first];
        if let Some(extra) = routes.additional.get(&first) {
            let visible = extra.partition_point(|&row| row < limit);
            rows.extend_from_slice(&extra[..visible]);
        }
        assert!(rows.iter().all(|&row| row < limit));
        rows
    }
    pub(super) fn file_entry(&self, file: usize) -> Option<FileEntry> {
        assert!(file < self.sources.files.len());
        if self.tombstones.is_file_removed(file) {
            return None;
        }
        let source = &self.sources.files[file];
        if source.is_inline() {
            return None;
        }
        let mut entry = source.entry(file, self.source_revision)?;
        if !self.tombstones.is_empty()
            && let FileStatus::Indexed(count) = entry.status
        {
            let placement = source
                .placed
                .get()
                .expect("indexed file entry has placement");
            let deleted = self.tombstones.deleted_in_range(
                &self.sources.ranges,
                placement.first..placement.first + count,
            );
            assert!(deleted <= count);
            entry.status = FileStatus::Indexed(count - deleted);
        }
        Some(entry)
    }
    pub fn record_id(&self, path: &Path, range: Range<u64>) -> Option<&str> {
        let file = *self.routes.read().unwrap().paths.get(path)?;
        let p = self.placement(file)?;
        let key = (range.start, range.end);
        let offset = |i: usize| p.range_order.as_ref().map_or(i, |order| order[i]);
        let mut left = 0;
        let mut right = p.count;
        while left < right {
            let mid = left + (right - left) / 2;
            let physical = p.first + offset(mid);
            let row = self.sources.row(physical);
            match (row.loc.start, row.loc.end).cmp(&key) {
                std::cmp::Ordering::Less => left = mid + 1,
                std::cmp::Ordering::Greater => right = mid,
                std::cmp::Ordering::Equal => {
                    if self.tombstones.is_deleted(self.sources.handle(physical)) {
                        return None;
                    }
                    return Some(&row.id);
                }
            }
        }
        None
    }
    /// All live published records with this loader ID, in this snapshot's logical input order.
    pub fn metadata(&self, id: &str) -> Vec<FileHit<'_>> {
        let rows = self.rows_for_id(id);
        let mut hits = Vec::with_capacity(rows.len());
        for row in rows {
            if !self.tombstones.is_deleted(self.sources.handle(row)) {
                hits.push(self.hit(row));
            }
        }
        hits.sort_unstable_by_key(|hit| hit.ordinal);
        assert!(hits.len() <= self.len());
        hits
    }
    pub fn resolve(&self, h: RecordHandle) -> Option<FileHit<'_>> {
        let range = self.sources.ranges.get(h.segment)?;
        if h.slot >= range.count() || self.tombstones.is_deleted(h) {
            return None;
        }
        Some(self.hit(range.ordinal(h.slot)))
    }

    /// True when ascending physical ordinals already match logical input order.
    pub(crate) fn is_monotonic(&self) -> bool {
        self.order().is_monotonic
    }

    pub(crate) fn ordinal(&self, physical: usize) -> usize {
        self.ordinal_in_file(physical, self.sources.row(physical).loc.file)
    }

    fn ordinal_in_file(&self, physical: usize, file: usize) -> usize {
        let placement = self.sources.files[file]
            .placed
            .get()
            .expect("published file");
        assert!(physical >= placement.first);
        self.order().bases[file] + (physical - placement.first)
    }

    fn order(&self) -> &FileOrder {
        self.bases.get_or_init(|| {
            self.sources
                .files
                .order(self.source_revision, self.path_order)
        })
    }

    /// Walk each contiguous extent with one initial segment lookup per nonempty live file.
    pub(crate) fn input_record_handles(&self) -> impl Iterator<Item = (usize, RecordHandle)> + '_ {
        let has_tombstones = !self.tombstones.is_empty();
        self.order()
            .files
            .iter()
            .filter(|&&file| !self.tombstones.is_file_removed(file))
            .flat_map(move |&file| {
                let placement = self.sources.files[file]
                    .placed
                    .get()
                    .expect("published file");
                let range = placement.first..placement.first + placement.count;
                let mut handle = (!range.is_empty()).then(|| self.sources.handle(range.start));
                range.filter_map(move |physical| {
                    let cursor = handle.as_mut().expect("nonempty file extent");
                    let current = *cursor;
                    cursor.slot += 1;
                    if cursor.slot == self.sources.ranges[cursor.segment].count() {
                        cursor.segment += 1;
                        cursor.slot = 0;
                    }
                    if has_tombstones && self.tombstones.is_deleted(current) {
                        return None;
                    }
                    Some((physical, current))
                })
            })
    }

    pub(crate) fn hit(&self, i: usize) -> FileHit<'_> {
        let handle = self.sources.handle(i);
        let row = &self.sources.chunks[handle.segment].rows[handle.slot as usize];
        let file = self.sources.source(row.loc.file);
        FileHit {
            is_raw_fallback: self.is_raw_fallback(handle),
            ordinal: self.ordinal_in_file(i, row.loc.file) as u64,
            handle,
            id: &row.id,
            path: &file.path,
            range: row.loc.start..row.loc.end,
            version: *file.version.get().unwrap(),
        }
    }
}
pub(super) fn stale(path: &Path) -> Error {
    Error::StaleSource(path.into())
}
