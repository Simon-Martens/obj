//! Immutable segment rows and revision-scoped views of append-only routing tables.
use super::mapped_catalog::{MappedCatalog, PlacementRef, RangeOrderRef};
use super::*;
use std::borrow::Cow;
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

impl serde::Serialize for FileVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let to_ms = |t: SystemTime| {
            t.duration_since(std::time::UNIX_EPOCH)
                .map_or(0u128, |d| d.as_millis())
        };
        let mut s = serializer.serialize_struct("FileVersion", 3)?;
        s.serialize_field("len", &self.len)?;
        s.serialize_field("modified_ms", &to_ms(self.modified))?;
        s.serialize_field("created_ms", &self.created.map(to_ms))?;
        s.end()
    }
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

/// Zero-allocation borrowed view of one record's deduplicated UTF-8 tags.
#[derive(Clone, Copy, Default)]
pub struct RecordTags<'a> {
    repr: RecordTagsRepr<'a>,
}

#[derive(Clone, Copy, Default)]
enum RecordTagsRepr<'a> {
    #[default]
    Empty,
    Mapped {
        dir: &'a crate::storage::tags::TagDirectory,
        bytes: &'a [u8],
    },
    Slice(&'a [&'a str]),
    Strings(&'a [String]),
}

/// Sealed catalog and search dictionaries sharing one slot space.
pub(super) struct Segment {
    /// Stable monotonic segment file ID (`seg_{disk_id:08}.idx`), `0` only while unpublished.
    pub disk_id: u64,
    /// Original file length and header, available only for unmodified persisted segments.
    pub(super) disk_identity: Option<(u64, [u8; super::persist::SEG_HEADER_BYTES])>,
    pub rows: super::mapped_catalog::MappedRows,
    pub indexes: SegmentIndexes,
}

/// Append-only routes shared across revisions. Publication fences every lookup.
#[derive(Clone, Default)]
pub(super) struct Routes {
    pub paths: HashMap<Arc<Path>, usize>,
    /// Physical row of the first publication for each loader ID.
    first_by_id: HashMap<Arc<str>, usize>,
    /// Only repeated IDs need a posting list. Rows are appended in physical order.
    pub(super) additional: HashMap<usize, Vec<usize>>,
}
impl Routes {
    #[cfg(test)]
    pub(super) fn ids_empty(&self) -> bool {
        self.first_by_id.is_empty() && self.additional.is_empty()
    }

    /// Reserve for a publication batch before walking rows with potentially shared locations.
    pub(super) fn reserve_ids(&mut self, count: usize) {
        self.first_by_id.reserve(count);
    }

    pub(super) fn index_id(&mut self, id: &str, row: usize) -> bool {
        if let Some(&first) = self.first_by_id.get(id) {
            self.additional.entry(first).or_default().push(row);
            true
        } else {
            self.first_by_id.insert(Arc::from(id), row);
            false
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
    base: Option<Arc<MappedCatalog>>,
    version_overrides: HashMap<usize, FileVersion>,
    pages: Vec<Arc<[OnceLock<Source>]>>,
    delta_len: usize,
}

const _: () = assert!(FileTable::PAGE > 0);

impl FileTable {
    const PAGE: usize = 256;

    pub fn len(&self) -> usize {
        self.delta_len + self.base_len()
    }

    pub fn from_mapped(base: Arc<MappedCatalog>) -> Self {
        Self {
            base: Some(base),
            ..Self::default()
        }
    }
    pub fn base(&self) -> Option<&Arc<MappedCatalog>> {
        self.base.as_ref()
    }
    pub fn base_len(&self) -> usize {
        self.base().map_or(0, |base| base.file_count())
    }
    pub fn version_overrides(&self) -> impl Iterator<Item = (usize, FileVersion)> + '_ {
        self.version_overrides.iter().map(|(&id, &v)| (id, v))
    }
    fn mapped_file(&self, id: usize) -> Option<&MappedCatalog> {
        self.base.as_deref().filter(|b| id < b.file_count())
    }
    pub fn file_path(&self, id: usize) -> Cow<'_, Path> {
        match self.mapped_file(id) {
            Some(base) => Cow::Owned(base.resolve_path(id)),
            None => Cow::Borrowed(&self.delta_source(id).path),
        }
    }
    pub fn raw_relative_path_if_matching_base(&self, id: usize, base_norm: &Path) -> Option<&[u8]> {
        let base = self.mapped_file(id)?;
        (base.base_norm() == base_norm).then(|| base.raw_path_bytes(id))
    }
    pub fn is_inline(&self, id: usize) -> bool {
        self.mapped_file(id)
            .map_or_else(|| self.delta_source(id).is_inline(), |b| b.is_inline(id))
    }
    pub fn inline_bytes(&self, id: usize) -> Option<Cow<'_, [u8]>> {
        match self.mapped_file(id) {
            Some(base) => base.inline_bytes(id),
            None => self.delta_source(id).inline_bytes.as_deref(),
        }
        .map(Cow::Borrowed)
    }
    pub fn version(&self, id: usize) -> Option<FileVersion> {
        match self.mapped_file(id) {
            Some(base) => (!self.version_overrides.is_empty())
                .then(|| self.version_overrides.get(&id).copied())
                .flatten()
                .or_else(|| base.version(id)),
            None => self.delta_source(id).version.get().copied(),
        }
    }
    pub fn content_hash(&self, id: usize) -> Option<u64> {
        match self.mapped_file(id) {
            Some(base) => base.content_hash(id),
            None => self.delta_source(id).content_hash.get().copied(),
        }
    }
    pub fn placement(&self, id: usize, revision: u64) -> Option<PlacementRef<'_>> {
        if id >= self.len() {
            return None;
        }
        let p = match self.mapped_file(id) {
            Some(base) => base.placement(id)?,
            None => {
                let p = self.delta_source(id).placed.get()?;
                PlacementRef {
                    first: p.first,
                    count: p.count,
                    revision: p.revision,
                    range_order: p
                        .range_order
                        .as_deref()
                        .map_or(RangeOrderRef::Identity, RangeOrderRef::Owned),
                }
            }
        };
        (p.revision <= revision).then_some(p)
    }
    pub fn failure(&self, id: usize, revision: u64) -> Option<&FailedFile> {
        match self.mapped_file(id) {
            Some(base) => base.failure(id),
            None => self
                .delta_source(id)
                .failure
                .get()
                .filter(|f| f.0 <= revision)
                .map(|f| &f.1),
        }
    }
    pub fn file_entry(&self, id: usize, revision: u64) -> Option<FileEntry> {
        if self.mapped_file(id).is_none() {
            return self.delta_source(id).entry(id, revision);
        }
        let status = if let Some(f) = self.failure(id, revision) {
            FileStatus::Failed(f.clone())
        } else {
            FileStatus::Indexed(self.placement(id, revision)?.count)
        };
        Some(FileEntry {
            handle: id,
            path: self.file_path(id).into_owned().into(),
            version: self.version(id),
            status,
        })
    }
    pub fn materialize_source(&self, id: usize, new_first: usize, revision: u64) -> Source {
        let mut source = if let Some(base) = self.mapped_file(id) {
            let path = base.resolve_path(id).into();
            let mut source = Source::new(path);
            source.inline_bytes = base.inline_bytes(id).map(Arc::from);
            source.version = self.version(id).map(OnceLock::from).unwrap_or_default();
            source.content_hash = base
                .content_hash(id)
                .map(OnceLock::from)
                .unwrap_or_default();
            source
        } else {
            self.delta_source(id).clone_snapshot()
        };
        source.opened = OnceLock::from(revision);
        source.placed = self
            .placement(id, u64::MAX)
            .map(|p| {
                OnceLock::from(Placement {
                    first: new_first,
                    count: p.count,
                    revision,
                    range_order: p.range_order.to_boxed(p.count),
                })
            })
            .unwrap_or_default();
        source.failure = self
            .failure(id, u64::MAX)
            .map(|f| OnceLock::from(Box::new((revision, f.clone()))))
            .unwrap_or_default();
        source
    }

    pub fn push(&mut self, source: Source) {
        if self.delta_len.is_multiple_of(Self::PAGE) {
            // Initialize the slots directly in the shared page allocation.
            self.pages.push(
                std::iter::repeat_with(OnceLock::new)
                    .take(Self::PAGE)
                    .collect(),
            );
        }
        let slot = &self.pages[self.delta_len / Self::PAGE][self.delta_len % Self::PAGE];
        assert!(slot.set(source).is_ok());
        self.delta_len += 1;
    }

    /// Push a source onto a possibly-shared snapshot table, detaching a shared partial tail page
    /// so independent snapshots mutating concurrently never collide on the same `OnceLock` slot.
    pub fn push_detached(&mut self, source: Source) {
        if !self.delta_len.is_multiple_of(Self::PAGE) {
            self.detach_tail();
        }
        self.push(source);
    }

    fn detach_tail(&mut self) {
        let used = self.delta_len % Self::PAGE;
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
            assert!(id < self.len());
            if id < self.base_len() {
                self.version_overrides.insert(id, version);
                continue;
            }
            let id = id - self.base_len();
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

    pub fn delta_source(&self, id: usize) -> &Source {
        assert!(id >= self.base_len() && id < self.len());
        let slot = id - self.base_len();
        self.pages[slot / Self::PAGE][slot % Self::PAGE]
            .get()
            .expect("registered source")
    }

    pub fn order(&self, revision: u64, path_order: bool) -> Arc<FileOrder> {
        let files = if path_order
            && let Some(base) = self.base.as_deref()
            && !base.is_monotonic()
        {
            self.merge_ordered_with_base(base, revision)
        } else {
            let mut files: Vec<_> = (0..self.len())
                .filter(|&i| self.placement(i, revision).is_some())
                .collect();
            if path_order && files.len() > 1 {
                self.sort_by_path(&mut files);
            }
            files
        };
        let mut bases = vec![0; self.len()];
        let mut next = 0;
        let mut prev_physical_end = 0;
        let mut is_monotonic = true;
        for &i in &files {
            let placement = self.placement(i, revision).unwrap();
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
        assert_eq!(bases.len(), self.len());
        Arc::new(FileOrder {
            files,
            bases,
            is_monotonic,
        })
    }

    /// Merge already-sorted base file IDs with newly placed delta files in `O(base + delta log delta)`.
    fn merge_ordered_with_base(&self, base: &MappedCatalog, revision: u64) -> Vec<usize> {
        let base_count = base.order_files_len();
        let mut delta: Vec<(PathBuf, usize)> = (base.file_count()..self.len())
            .filter(|&id| self.placement(id, revision).is_some())
            .map(|id| (self.delta_source(id).path.to_path_buf(), id))
            .collect();
        delta.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut merged = Vec::with_capacity(base_count + delta.len());
        let mut bi = 0usize;
        let base_norm = base.base_norm();
        for (d_path, d_id) in delta {
            let d_nested = d_path
                .strip_prefix(base_norm)
                .ok()
                .filter(|p| !relpath::needs_lexical_cleanup(p) && !p.as_os_str().is_empty());
            let mut lo = bi;
            let mut hi = base_count;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let b_id = base.order_file(mid);
                let cmp = match (base.nested_rel_path(b_id), d_nested) {
                    (Some(b_rel), Some(d_rel)) => b_rel.cmp(d_rel),
                    _ => base.resolve_path(b_id).as_path().cmp(d_path.as_path()),
                };
                if cmp == std::cmp::Ordering::Less
                    || (cmp == std::cmp::Ordering::Equal && b_id < d_id)
                {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            while bi < lo {
                merged.push(base.order_file(bi));
                bi += 1;
            }
            merged.push(d_id);
        }
        while bi < base_count {
            merged.push(base.order_file(bi));
            bi += 1;
        }
        merged
    }

    fn sort_by_path(&self, files: &mut Vec<usize>) {
        if let Some(base) = self.base.as_deref() {
            let base_norm = base.base_norm();
            let mut nested: Vec<(&Path, usize)> = Vec::with_capacity(files.len());
            let mut all_nested = true;
            for &id in files.iter() {
                let rel = if id < base.file_count() {
                    base.nested_rel_path(id)
                } else {
                    self.delta_source(id)
                        .path
                        .strip_prefix(base_norm)
                        .ok()
                        .filter(|p| !relpath::needs_lexical_cleanup(p) && !p.as_os_str().is_empty())
                };
                if let Some(rel) = rel {
                    nested.push((rel, id));
                } else {
                    all_nested = false;
                    break;
                }
            }
            if all_nested {
                if !nested.is_sorted_by_key(|&(path, _)| path) {
                    nested.sort_unstable_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));
                }
                files.clear();
                files.extend(nested.into_iter().map(|(_, id)| id));
                return;
            }
            drop(nested);
            files.sort_by_cached_key(|&id| self.file_path(id));
            return;
        }
        let parent = self.delta_source(files[0]).path.parent();
        let mut by_name: Vec<(&std::ffi::OsStr, usize)> = Vec::with_capacity(files.len());
        let mut shared_parent = true;
        for &index in files.iter() {
            let path = &self.delta_source(index).path;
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
            .map(|&index| (self.delta_source(index).path.as_ref(), index))
            .collect();
        if !by_path.is_sorted_by_key(|&(path, _)| path) {
            by_path.sort_unstable_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));
        }
        files.clear();
        files.extend(by_path.into_iter().map(|(_, index)| index));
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

    pub(crate) fn handle(&self, i: usize) -> RecordHandle {
        let segment = self.ranges.partition_point(|s| s.ordinals().end <= i);
        RecordHandle {
            segment,
            slot: (i - self.ranges[segment].ordinals().start) as u32,
        }
    }
    pub(super) fn row_id(&self, i: usize) -> &str {
        let h = self.handle(i);
        self.chunks[h.segment].rows.id(h.slot)
    }
    pub(super) fn row_loc(&self, i: usize) -> Location {
        let h = self.handle(i);
        self.chunks[h.segment].rows.loc(h.slot)
    }
}

/// Immutable record view at one published revision.
#[derive(Clone)]
pub struct FileCatalog {
    pub(crate) seen_paths_complete: bool,
    pub(super) has_duplicate_ids: bool,
    pub(crate) seen_paths: Arc<[crate::Path]>,
    pub(crate) seen_path_types: Arc<[crate::ObservedTypes]>,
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
    pub tags: RecordTags<'a>,
    pub is_raw_fallback: bool,
    pub ordinal: u64,
    pub handle: RecordHandle,
    pub id: &'a str,
    pub path: std::borrow::Cow<'a, Path>,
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
    /// True iff `handle` is neither tombstoned nor a raw fallback record.
    pub(crate) fn is_live_structured(&self, handle: RecordHandle) -> bool {
        !self.tombstones.is_deleted(handle) && !self.is_raw_fallback(handle)
    }
    /// Retain only physical ordinals that are live and structured (not tombstoned, not raw fallback).
    pub(crate) fn retain_live_structured(&self, ordinals: &mut Vec<usize>) {
        ordinals.retain(|&n| self.is_live_structured(self.sources.handle(n)));
    }
    /// Subtract tombstoned and raw fallback slots from `slots` for `segment`.
    pub(crate) fn live_structured_slots(&self, segment: usize, slots: &mut crate::storage::Slots) {
        let deleted = self.tombstones.segment(segment);
        if !deleted.is_empty() {
            slots.subtract(deleted);
        }
        if let Some(raw) = self.raw_slots(segment) {
            slots.subtract(raw);
        }
    }
    /// Return a mask of all live structured slots in `segment`, or `None` when every slot is live
    /// and structured (preserving `SegmentScope::All` fast paths).
    pub(crate) fn live_structured_mask(
        &self,
        segment: usize,
        count: u32,
    ) -> Option<crate::storage::Slots> {
        let deleted = self.tombstones.segment(segment);
        let raw = self.raw_slots(segment).filter(|r| !r.is_empty());
        if deleted.is_empty() && raw.is_none() {
            return None;
        }
        let mut live = crate::storage::Slots::all(count);
        if !deleted.is_empty() {
            live.subtract(deleted);
        }
        if let Some(raw) = raw {
            live.subtract(raw);
        }
        Some(live)
    }
    /// Strip raw fallback slots from certain `SegmentHits`, optionally appending their physical
    /// ordinals to `raw_out`, and return the number of raw hits stripped.
    pub(crate) fn split_raw_segment_hits(
        &self,
        hits: &mut [crate::query::execute::SegmentHits],
        mut raw_out: Option<&mut Vec<usize>>,
    ) -> u64 {
        if !self.has_raw_fallback() {
            return 0;
        }
        let mut total = 0;
        for (i, h) in hits.iter_mut().enumerate() {
            if let Some(mask) = self.raw_slots(i) {
                if let Some(rows) = raw_out.as_mut() {
                    let matched = h.slots.intersected_with(mask);
                    total += matched.len();
                    rows.extend(matched.iter().map(|slot| h.segment.ordinal(slot)));
                } else {
                    total += h.slots.intersect_len(mask);
                }
                h.slots.subtract(mask);
            }
        }
        total
    }
    /// Strip raw fallback hits from verified scan rows, optionally appending their physical
    /// ordinals to `raw_out`, and return the number of raw hits stripped.
    pub(crate) fn split_raw_verified(
        &self,
        verified: &mut Vec<super::scan::Verified>,
        mut raw_out: Option<&mut Vec<usize>>,
    ) -> u64 {
        if !self.has_raw_fallback() {
            return 0;
        }
        let mut total = 0;
        verified.retain(|(ordinal, _)| {
            if self.is_raw_fallback(self.sources.handle(*ordinal)) {
                total += 1;
                if let Some(rows) = raw_out.as_mut() {
                    rows.push(*ordinal);
                }
                false
            } else {
                true
            }
        });
        total
    }
    pub(crate) fn raw_failure(&self, ordinal: usize) -> Option<&FailedFile> {
        let file = self.sources.row_loc(ordinal).file;
        self.sources.files.failure(file, self.source_revision)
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
    pub(super) fn placement(&self, f: usize) -> Option<PlacementRef<'_>> {
        if self.tombstones.is_file_removed(f) {
            return None;
        }
        self.sources.files.placement(f, self.source_revision)
    }
    pub(crate) fn is_inline_ordinal(&self, ordinal: usize) -> bool {
        self.sources
            .files
            .is_inline(self.sources.row_loc(ordinal).file)
    }

    pub(crate) fn has_duplicate_ids(&self) -> bool {
        self.has_duplicate_ids || !self.routes.read().unwrap().additional.is_empty()
    }

    pub(crate) fn rows_for_id(&self, id: &str) -> Vec<usize> {
        let limit = self.physical_len();
        let mut rows = Vec::new();
        if let Some(base) = self.sources.files.base() {
            base.lookup_id_rows(id, &self.sources, limit, &mut rows)
        }
        let routes = self.routes.read().unwrap();
        let Some(&first) = routes.first_by_id.get(id).filter(|&&row| row < limit) else {
            return rows;
        };
        rows.push(first);
        if let Some(extra) = routes.additional.get(&first) {
            let visible = extra.partition_point(|&row| row < limit);
            rows.extend_from_slice(&extra[..visible]);
        }
        assert!(rows.windows(2).all(|pair| pair[0] < pair[1]));
        rows
    }
    pub(super) fn file_entry(&self, file: usize) -> Option<FileEntry> {
        assert!(file < self.sources.files.len());
        if self.tombstones.is_file_removed(file) {
            return None;
        }
        let table = &self.sources.files;
        if table.is_inline(file) {
            return None;
        }
        let mut entry = table.file_entry(file, self.source_revision)?;
        if !self.tombstones.is_empty()
            && let FileStatus::Indexed(count) = entry.status
        {
            let placement = table
                .placement(file, self.source_revision)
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
    pub(super) fn lookup_path(&self, path: &Path) -> Option<usize> {
        let routes = self.routes.read().unwrap();
        routes
            .paths
            .get(path)
            .copied()
            .or_else(|| {
                relpath::needs_lexical_cleanup(path)
                    .then(|| relpath::normalize_lexical(path))
                    .and_then(|path| routes.paths.get(path.as_path()).copied())
            })
            .or_else(|| {
                self.sources
                    .files
                    .base()?
                    .lookup_path(path, &self.tombstones)
            })
    }
    pub(super) fn unchanged_base(&self) -> Option<&MappedCatalog> {
        self.sources
            .files
            .base
            .as_deref()
            .filter(|_| self.sources.files.delta_len == 0)
    }
    /// Return all live record IDs at `(path, range)` in logical in-file ordinal order.
    pub fn record_ids(&self, path: &Path, range: Range<u64>) -> Vec<&str> {
        let Some(file) = self.lookup_path(path) else {
            return Vec::new();
        };
        let Some(p) = self.placement(file) else {
            return Vec::new();
        };
        let key = (range.start, range.end);
        let offset = |i: usize| p.range_order.get(i);
        let mut left = 0;
        let mut right = p.count;
        while left < right {
            let mid = left + (right - left) / 2;
            let loc = self.sources.row_loc(p.first + offset(mid));
            if (loc.start, loc.end) < key {
                left = mid + 1;
            } else {
                right = mid;
            }
        }
        let mut out = Vec::new();
        while left < p.count {
            let physical = p.first + offset(left);
            let loc = self.sources.row_loc(physical);
            if (loc.start, loc.end) != key {
                break;
            }
            if !self.tombstones.is_deleted(self.sources.handle(physical)) {
                out.push(self.sources.row_id(physical));
            }
            left += 1;
        }
        assert!(out.len() <= p.count);
        out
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
        self.unchanged_base()
            .map_or_else(|| self.order().is_monotonic, MappedCatalog::is_monotonic)
    }

    pub(crate) fn row_id(&self, physical: usize) -> &str {
        self.sources.row_id(physical)
    }

    pub(crate) fn ordinal(&self, physical: usize) -> usize {
        if self
            .unchanged_base()
            .is_some_and(MappedCatalog::is_monotonic)
        {
            return physical;
        }
        self.ordinal_in_file(physical, self.sources.row_loc(physical).file)
    }

    fn ordinal_in_file(&self, physical: usize, file: usize) -> usize {
        let base = match self.unchanged_base() {
            Some(base) if base.is_monotonic() => return physical,
            Some(base) => base.order_base(file),
            None => self.order().bases[file],
        };
        let placement = self
            .sources
            .files
            .placement(file, self.source_revision)
            .expect("published file");
        base + (physical - placement.first)
    }

    pub(super) fn order(&self) -> &FileOrder {
        self.bases.get_or_init(|| {
            self.sources
                .files
                .order(self.source_revision, self.path_order)
        })
    }

    /// Walk each contiguous extent with one initial segment lookup per nonempty live file.
    pub(crate) fn input_record_handles(&self) -> impl Iterator<Item = (usize, RecordHandle)> + '_ {
        let has_tombstones = !self.tombstones.is_empty();
        let base = self.unchanged_base();
        let physical_order = base.is_some_and(|b| b.is_monotonic());
        let ranges = &self.sources.ranges;
        let physical = ranges
            .iter()
            .enumerate()
            .take(if physical_order { ranges.len() } else { 0 })
            .flat_map(|(segment, r)| {
                (0..r.count()).map(move |slot| (r.ordinal(slot), RecordHandle { segment, slot }))
            })
            .filter(move |&(_, h)| !has_tombstones || !self.tombstones.is_deleted(h));
        let files = match base {
            Some(b) => b.order_files_len(),
            None => self.order().files.len(),
        };
        physical.chain(
            (0..files)
                .map(move |k| base.map_or_else(|| self.order().files[k], |b| b.order_file(k)))
                .filter(|&file| !self.tombstones.is_file_removed(file))
                .flat_map(move |file| {
                    let placement = self
                        .sources
                        .files
                        .placement(file, self.source_revision)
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
                }),
        )
    }

    pub(crate) fn tag_index(&self, segment: usize) -> Option<&crate::storage::tags::TagIndex> {
        self.sources.chunks[segment].indexes.tags.as_deref()
    }

    pub(crate) fn hit(&self, i: usize) -> FileHit<'_> {
        let handle = self.sources.handle(i);
        let (id, loc) = self.sources.chunks[handle.segment].rows.get(handle.slot);
        let table = &self.sources.files;
        FileHit {
            tags: self.sources.chunks[handle.segment]
                .rows
                .tags(handle.slot, self.tag_index(handle.segment)),
            is_raw_fallback: self.is_raw_fallback(handle),
            ordinal: self.ordinal_in_file(i, loc.file) as u64,
            handle,
            id,
            path: table.file_path(loc.file),
            range: loc.start..loc.end,
            version: table.version(loc.file).unwrap(),
        }
    }
}
pub(super) fn stale(path: &Path) -> Error {
    Error::StaleSource(path.into())
}

impl<'a> RecordTags<'a> {
    pub const fn empty() -> Self {
        Self {
            repr: RecordTagsRepr::Empty,
        }
    }
    pub const fn from_slice(tags: &'a [&'a str]) -> Self {
        Self {
            repr: RecordTagsRepr::Slice(tags),
        }
    }
    pub const fn from_strings(tags: &'a [String]) -> Self {
        Self {
            repr: RecordTagsRepr::Strings(tags),
        }
    }
    pub(super) fn from_mapped(
        dir: &'a crate::storage::tags::TagDirectory,
        bytes: &'a [u8],
    ) -> Self {
        assert!(bytes.len().is_multiple_of(4));
        Self {
            repr: RecordTagsRepr::Mapped { dir, bytes },
        }
    }
    pub fn len(&self) -> usize {
        match self.repr {
            RecordTagsRepr::Empty => 0,
            RecordTagsRepr::Slice(s) => s.len(),
            RecordTagsRepr::Strings(s) => s.len(),
            RecordTagsRepr::Mapped { bytes, .. } => bytes.len() / 4,
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn get(&self, index: usize) -> Option<&'a str> {
        match self.repr {
            RecordTagsRepr::Empty => None,
            RecordTagsRepr::Slice(s) => s.get(index).copied(),
            RecordTagsRepr::Strings(s) => s.get(index).map(String::as_str),
            RecordTagsRepr::Mapped { dir, bytes } => (index < bytes.len() / 4)
                .then(|| dir.name(super::mapped_catalog::word(bytes, index * 4))),
        }
    }
    pub fn iter(&self) -> RecordTagsIter<'a> {
        RecordTagsIter {
            tags: *self,
            range: 0..self.len(),
        }
    }
    pub fn contains(&self, tag: &str) -> bool {
        self.iter().any(|name| name == tag)
    }
    pub fn to_vec(&self) -> Vec<String> {
        self.iter().map(str::to_owned).collect()
    }
}
impl std::fmt::Debug for RecordTags<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}
impl PartialEq for RecordTags<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}
impl Eq for RecordTags<'_> {}
/// Iterates over a row's tags in first-emitted order.
pub struct RecordTagsIter<'a> {
    tags: RecordTags<'a>,
    range: Range<usize>,
}
impl<'a> Iterator for RecordTagsIter<'a> {
    type Item = &'a str;
    fn next(&mut self) -> Option<Self::Item> {
        self.tags.get(self.range.next()?)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.range.size_hint()
    }
}
impl DoubleEndedIterator for RecordTagsIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.tags.get(self.range.next_back()?)
    }
}
impl ExactSizeIterator for RecordTagsIter<'_> {}
impl<'a> IntoIterator for RecordTags<'a> {
    type Item = &'a str;
    type IntoIter = RecordTagsIter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl<'a> IntoIterator for &RecordTags<'a> {
    type Item = &'a str;
    type IntoIter = RecordTagsIter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
