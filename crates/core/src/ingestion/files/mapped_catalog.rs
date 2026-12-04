//! Views over the fixed-stride row and file tables in a persisted collection.
use super::{
    FileVersion,
    catalog::Sources,
    failure::FailedFile,
    persist_codec::{bytes_to_path, decode_system_time, fnv1a_64, path_as_bytes},
    relpath::{relative_path_cow, resolve_relative_buf},
    tombstones::Tombstones,
};
use std::{
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
};

use super::catalog::Location;
use crate::{Error, storage::flat::FlatBytes};
use std::sync::Arc;

pub(super) const ROW_LOC_BYTES: usize = 20;
const _: () = assert!(ROW_LOC_BYTES == 20);

/// Zero-copy view over a persisted segment's row catalog.
#[derive(Clone)]
pub(super) struct MappedRows {
    bytes: FlatBytes,
    count: u32,
    id_bytes_rel: u32,
    locs_rel: u32,
    tag_offsets_rel: Option<u32>,
    tag_ids_rel: u32,
}

pub(super) fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

pub(super) fn wide(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

impl MappedRows {
    pub(super) fn from_bytes(
        bytes: FlatBytes,
        count: u32,
        verify: bool,
        file_count: usize,
        tag_dir_len: Option<u32>,
    ) -> Result<Self, Error> {
        let invalid = || Error::Storage("invalid segment row catalog".into());
        let raw = bytes.as_slice();
        let size = u32::from_le_bytes(raw.get(..4).ok_or_else(invalid)?.try_into().unwrap());
        let id_bytes_rel = count
            .checked_mul(4)
            .and_then(|n| n.checked_add(4))
            .ok_or_else(invalid)?;
        let locs_rel = id_bytes_rel.checked_add(size).ok_or_else(invalid)?;
        let base = u64::from(locs_rel) + u64::from(count) * ROW_LOC_BYTES as u64;
        if base > raw.len() as u64 || (count > 0 && word(raw, id_bytes_rel as usize - 4) != size) {
            return Err(invalid());
        }
        let (tag_offsets_rel, tag_ids_rel) = if let Some(dir_len) = tag_dir_len {
            if dir_len == 0 || base + 4 > raw.len() as u64 {
                return Err(invalid());
            }
            let refs = word(raw, base as usize);
            let offsets = base + 4;
            let ids = offsets + (u64::from(count) + 1) * 4;
            if ids + u64::from(refs) * 4 != raw.len() as u64
                || word(raw, offsets as usize) != 0
                || word(raw, ids as usize - 4) != refs
            {
                return Err(invalid());
            }
            if verify {
                let mut prev = 0;
                for chunk in raw[offsets as usize..ids as usize].as_chunks::<4>().0 {
                    let end = word(chunk, 0);
                    if end < prev || end > refs {
                        return Err(invalid());
                    }
                    prev = end;
                }
                if raw[ids as usize..]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|chunk| word(chunk, 0) >= dir_len)
                {
                    return Err(invalid());
                }
            }
            (
                Some(u32::try_from(offsets).map_err(|_| invalid())?),
                u32::try_from(ids).map_err(|_| invalid())?,
            )
        } else {
            if base != raw.len() as u64 {
                return Err(invalid());
            }
            (None, 0)
        };
        let rows = Self {
            tag_offsets_rel,
            tag_ids_rel,
            bytes,
            count,
            id_bytes_rel,
            locs_rel,
        };
        if verify {
            rows.validate_all(file_count)?;
        }
        Ok(rows)
    }

    fn validate_all(&self, file_count: usize) -> Result<(), Error> {
        for slot in 0..self.count {
            let loc = self.loc(slot);
            if self.checked_id(slot).is_none() || loc.file >= file_count || loc.start > loc.end {
                return Err(Error::Storage("invalid segment row".into()));
            }
        }
        Ok(())
    }

    pub(super) fn from_owned_sealed(
        bytes: FlatBytes,
        count: u32,
        id_bytes_rel: u32,
        locs_rel: u32,
        tag_offsets_rel: Option<u32>,
        tag_ids_rel: u32,
    ) -> Self {
        let rows = Self {
            bytes,
            count,
            id_bytes_rel,
            locs_rel,
            tag_offsets_rel,
            tag_ids_rel,
        };
        debug_assert!(rows.id_bytes_rel <= rows.locs_rel);
        debug_assert!(
            rows.locs_rel as usize + rows.count as usize * ROW_LOC_BYTES
                <= rows.bytes.as_slice().len()
        );
        rows
    }

    pub(super) fn has_tags(&self) -> bool {
        self.tag_offsets_rel.is_some()
    }

    pub(super) fn id_end(&self, slot: u32) -> u32 {
        assert!(slot < self.count);
        word(self.bytes.as_slice(), slot as usize * 4 + 4)
    }

    pub(super) fn id_arena(&self) -> &[u8] {
        &self.bytes.as_slice()[self.id_bytes_rel as usize..self.locs_rel as usize]
    }

    pub(super) fn tag_offset(&self, slot: u32) -> u32 {
        assert!(slot <= self.count);
        let offset = self.tag_offsets_rel.expect("segment has tags") as usize;
        word(self.bytes.as_slice(), offset + slot as usize * 4)
    }

    pub(super) fn tag_ids_slice(&self, range: Range<u32>) -> &[u8] {
        assert!(self.tag_offsets_rel.is_some());
        let ids = self.tag_ids_rel as usize;
        &self.bytes.as_slice()[ids + range.start as usize * 4..ids + range.end as usize * 4]
    }

    pub(super) fn tag_bytes(&self, slot: u32) -> &[u8] {
        let Some(offset) = self.tag_offsets_rel else {
            return &[];
        };
        let raw = self.bytes.as_slice();
        let pos = offset as usize + slot as usize * 4;
        let ids = self.tag_ids_rel as usize;
        &raw[ids + word(raw, pos) as usize * 4..ids + word(raw, pos + 4) as usize * 4]
    }

    #[cfg(test)]
    pub(super) fn owned_tags(&self, slot: u32) -> Box<[u32]> {
        self.tag_bytes(slot)
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| word(b, 0))
            .collect()
    }

    pub(super) fn tags<'a>(
        &'a self,
        slot: u32,
        index: Option<&'a crate::storage::tags::TagIndex>,
    ) -> super::RecordTags<'a> {
        let Some(index) = index else {
            return super::RecordTags::empty();
        };
        super::RecordTags::from_mapped(index.directory(), self.tag_bytes(slot))
    }

    fn checked_id(&self, slot: u32) -> Option<&str> {
        assert!(slot < self.count);
        let raw = self.bytes.as_slice();
        let arena = &raw[self.id_bytes_rel as usize..self.locs_rel as usize];
        let offset = slot as usize * 4;
        let start = if slot == 0 {
            0
        } else {
            word(raw, offset) as usize
        };
        std::str::from_utf8(arena.get(start..word(raw, offset + 4) as usize)?).ok()
    }

    pub(super) fn id(&self, slot: u32) -> &str {
        self.checked_id(slot).expect("valid row ID")
    }

    pub(super) fn loc(&self, slot: u32) -> Location {
        assert!(slot < self.count);
        let offset = self.locs_rel as usize + slot as usize * ROW_LOC_BYTES;
        let row = &self.bytes.as_slice()[offset..offset + ROW_LOC_BYTES];
        Location {
            file: word(row, 0) as usize,
            start: wide(row, 4),
            end: wide(row, 12),
        }
    }

    pub(super) fn get(&self, slot: u32) -> (&str, Location) {
        (self.id(slot), self.loc(slot))
    }

    pub(super) fn len(&self) -> usize {
        self.count as usize
    }

    pub(super) fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub(super) fn raw_section_bytes(&self) -> &[u8] {
        self.bytes.as_slice()
    }

    /// Insert every row's ID into `routes` starting at `first_row`.
    pub(super) fn index_into(&self, routes: &mut super::catalog::Routes, first_row: usize) {
        routes.reserve_ids(self.len());
        for slot in 0..self.count {
            routes.index_id(self.id(slot), first_row + slot as usize);
        }
    }

    /// Return a `MappedRows` with every row's file ID remapped through `map_file`,
    /// preserving the existing backing zero-copy when every file ID is unchanged.
    pub(super) fn remap_files(&self, map_file: impl Fn(usize) -> usize) -> Result<Self, Error> {
        let raw = self.bytes.as_slice();
        let locs = self.locs_rel as usize;
        let unchanged = (0..self.count as usize).all(|slot| {
            let old_file = word(raw, locs + slot * ROW_LOC_BYTES) as usize;
            map_file(old_file) == old_file
        });
        if unchanged {
            return Ok(self.clone());
        }
        let mut out = raw.to_vec();
        for slot in 0..self.count as usize {
            let offset = locs + slot * ROW_LOC_BYTES;
            let old_file = word(&out, offset) as usize;
            let new_file = u32::try_from(map_file(old_file))
                .map_err(|_| Error::Storage("file ID exceeds u32".into()))?;
            out[offset..offset + 4].copy_from_slice(&new_file.to_le_bytes());
        }
        let len = out.len();
        Ok(Self {
            bytes: FlatBytes::Shared {
                bytes: Arc::new(out),
                range: 0..len,
            },
            ..*self
        })
    }
}

pub(super) const MANIFEST_FLAG_IS_MONOTONIC: u32 = 1 << 4;
pub(super) const MANIFEST_FLAG_HAS_DUPLICATE_IDS: u32 = 1 << 5;
pub(super) const FILE_ENTRY_BYTES: usize = 64;
pub(super) const HASH_ENTRY_BYTES: usize = 12;
const _: () = assert!(FILE_ENTRY_BYTES == 64);
pub(super) const FILE_FLAG_HAS_VERSION: u8 = 1;
pub(super) const FILE_FLAG_HAS_CREATED: u8 = 2;
pub(super) const FILE_FLAG_HAS_CONTENT_HASH: u8 = 4;
pub(super) const FILE_FLAG_HAS_PLACEMENT: u8 = 8;
pub(super) const FILE_FLAG_HAS_RANGE_ORDER: u8 = 16;
pub(super) const FILE_FLAG_IS_INLINE: u8 = 32;

/// Range ordering in loader, heap or packed little-endian representation.
#[derive(Clone, Copy)]
pub(super) enum RangeOrderRef<'a> {
    Identity,
    Owned(&'a [usize]),
    Mapped(&'a [u8]),
}
impl RangeOrderRef<'_> {
    pub(super) fn get(&self, index: usize) -> usize {
        match self {
            Self::Identity => index,
            Self::Owned(s) => s[index],
            Self::Mapped(s) => word(s, index * 4) as usize,
        }
    }
    pub(super) fn to_boxed(self, count: usize) -> Option<Box<[usize]>> {
        match self {
            Self::Identity => None,
            _ => Some((0..count).map(|i| self.get(i)).collect()),
        }
    }
}

/// A placement visible to one revision of the catalog.
#[derive(Clone, Copy)]
pub(super) struct PlacementRef<'a> {
    pub first: usize,
    pub count: usize,
    pub revision: u64,
    pub range_order: RangeOrderRef<'a>,
}

/// Manifest v12 section offsets checked once before random access.
pub(super) struct MappedCatalog {
    bytes: FlatBytes,
    base_norm: Arc<Path>,
    revision: u64,
    is_monotonic: bool,
    has_duplicate_ids: bool,
    file_count: usize,
    files_off: usize,
    path_bytes_off: usize,
    path_bytes_len: usize,
    aux_bytes_off: usize,
    aux_bytes_len: usize,
    path_index_off: usize,
    path_index_len: usize,
    id_index_off: usize,
    id_index_len: usize,
    order_files_off: usize,
    order_files_len: usize,
    order_bases_off: usize,
    order_bases_len: usize,
    failures: HashMap<usize, FailedFile>,
}

fn invalid() -> Error {
    Error::Storage("invalid packed manifest catalog".into())
}

impl MappedCatalog {
    pub(super) fn new(
        bytes: FlatBytes,
        base_norm: Arc<Path>,
        failures: HashMap<usize, FailedFile>,
    ) -> Result<Self, Error> {
        let raw = bytes.as_slice();
        let file_count = word(raw, 36) as usize;
        let files_off = usize::try_from(wide(raw, 72)).map_err(|_| invalid())?;
        let mut next = files_off;
        let mut section = |count: u64, stride: u64| {
            let start = next;
            let len = count
                .checked_mul(stride)
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(invalid)?;
            next = start
                .checked_add(len)
                .filter(|&n| n <= raw.len())
                .ok_or_else(invalid)?;
            Ok::<_, Error>(start..next)
        };
        section(file_count as u64, FILE_ENTRY_BYTES as u64)?;
        let paths = section(wide(raw, 80), 1)?;
        let aux = section(wide(raw, 88), 1)?;
        let path_index = section(word(raw, 96).into(), 12)?;
        let id_index = section(word(raw, 100).into(), 12)?;
        let order_files = section(word(raw, 104).into(), 4)?;
        let order_bases = section(word(raw, 108).into(), 8)?;
        let flags = word(raw, 12);
        let is_monotonic = flags & MANIFEST_FLAG_IS_MONOTONIC != 0;
        if next != raw.len()
            || paths.len() > u32::MAX as usize
            || aux.len() > u32::MAX as usize
            || word(raw, 96) as usize > file_count
            || word(raw, 104) as usize > file_count
            || (is_monotonic && (!order_files.is_empty() || !order_bases.is_empty()))
            || (!is_monotonic && word(raw, 108) as usize != file_count)
        {
            return Err(invalid());
        }
        let revision = wide(raw, 120);
        Ok(Self {
            revision,
            bytes,
            base_norm,
            failures,
            files_off,
            file_count,
            is_monotonic,
            has_duplicate_ids: flags & MANIFEST_FLAG_HAS_DUPLICATE_IDS != 0,
            path_bytes_off: paths.start,
            path_bytes_len: paths.len(),
            aux_bytes_off: aux.start,
            aux_bytes_len: aux.len(),
            path_index_off: path_index.start,
            path_index_len: path_index.len() / 12,
            id_index_off: id_index.start,
            id_index_len: id_index.len() / 12,
            order_files_off: order_files.start,
            order_files_len: order_files.len() / 4,
            order_bases_off: order_bases.start,
            order_bases_len: order_bases.len() / 8,
        })
    }

    fn paths(&self) -> Range<usize> {
        self.path_bytes_off..self.path_bytes_off + self.path_bytes_len
    }
    fn aux(&self) -> Range<usize> {
        self.aux_bytes_off..self.aux_bytes_off + self.aux_bytes_len
    }
    fn path_index(&self) -> Range<usize> {
        self.path_index_off..self.path_index_off + self.path_index_len * 12
    }
    fn id_index(&self) -> Range<usize> {
        self.id_index_off..self.id_index_off + self.id_index_len * 12
    }
    fn order_files(&self) -> Range<usize> {
        self.order_files_off..self.order_files_off + self.order_files_len * 4
    }
    fn order_bases(&self) -> Range<usize> {
        self.order_bases_off..self.order_bases_off + self.order_bases_len * 8
    }
    fn entry(&self, id: usize) -> &[u8] {
        assert!(id < self.file_count);
        let off = self.files_off + id * FILE_ENTRY_BYTES;
        &self.bytes.as_slice()[off..off + FILE_ENTRY_BYTES]
    }
    pub(super) fn base_norm(&self) -> &Path {
        &self.base_norm
    }
    pub(super) fn file_count(&self) -> usize {
        self.file_count
    }
    pub(super) fn is_monotonic(&self) -> bool {
        self.is_monotonic
    }
    pub(super) fn has_duplicate_ids(&self) -> bool {
        self.has_duplicate_ids
    }
    pub(super) fn id_index_len(&self) -> usize {
        self.id_index_len
    }
    pub(super) fn raw_files_slice(&self) -> &[u8] {
        &self.bytes.as_slice()[self.files_off..self.files_off + self.file_count * FILE_ENTRY_BYTES]
    }
    pub(super) fn raw_paths_slice(&self) -> &[u8] {
        &self.bytes.as_slice()[self.paths()]
    }
    pub(super) fn raw_aux_slice(&self) -> &[u8] {
        &self.bytes.as_slice()[self.aux()]
    }
    pub(super) fn path_index_entries(&self) -> impl Iterator<Item = (u64, u32)> + '_ {
        self.bytes.as_slice()[self.path_index()]
            .as_chunks::<HASH_ENTRY_BYTES>()
            .0
            .iter()
            .map(|entry| (wide(entry, 0), word(entry, 8)))
    }
    pub(super) fn id_index_entries(&self) -> impl Iterator<Item = (u64, u32)> + '_ {
        self.bytes.as_slice()[self.id_index()]
            .as_chunks::<HASH_ENTRY_BYTES>()
            .0
            .iter()
            .map(|entry| (wide(entry, 0), word(entry, 8)))
    }
    pub(super) fn failure_ids(&self) -> impl Iterator<Item = usize> + '_ {
        self.failures.keys().copied()
    }
    /// Borrow the stored relative path directly when it is a clean nested path under `base_norm`.
    pub(super) fn nested_rel_path(&self, id: usize) -> Option<&Path> {
        if self.is_inline(id) {
            return None;
        }
        let path = bytes_to_path(self.raw_path_bytes(id)).ok()?;
        (!path.is_absolute()
            && !super::relpath::needs_lexical_cleanup(path)
            && path != Path::new(".")
            && !path.as_os_str().is_empty())
        .then_some(path)
    }
    pub(super) fn flags(&self, id: usize) -> u8 {
        self.entry(id)[1]
    }
    pub(super) fn status(&self, id: usize) -> u8 {
        self.entry(id)[0]
    }
    pub(super) fn is_inline(&self, id: usize) -> bool {
        self.flags(id) & FILE_FLAG_IS_INLINE != 0
    }
    fn checked_path(&self, id: usize) -> Option<&[u8]> {
        let start = if id == 0 {
            0
        } else {
            word(self.entry(id - 1), 4) as usize
        };
        self.bytes.as_slice()[self.paths()].get(start..word(self.entry(id), 4) as usize)
    }
    pub(super) fn raw_path_bytes(&self, id: usize) -> &[u8] {
        self.checked_path(id).expect("valid path offsets")
    }
    pub(super) fn resolve_path(&self, id: usize) -> PathBuf {
        let path = bytes_to_path(self.raw_path_bytes(id)).expect("valid path");
        if self.is_inline(id) {
            path.into()
        } else {
            resolve_relative_buf(&self.base_norm, path)
        }
    }
    fn checked_version(&self, id: usize) -> Result<Option<FileVersion>, Error> {
        let e = self.entry(id);
        if e[1] & FILE_FLAG_HAS_VERSION == 0 {
            return Ok(None);
        }
        let modified = decode_system_time(wide(e, 32) as i64, word(e, 40))?;
        let created = (e[1] & FILE_FLAG_HAS_CREATED != 0)
            .then(|| decode_system_time(wide(e, 48) as i64, word(e, 44)))
            .transpose()?;
        Ok(Some(FileVersion {
            len: wide(e, 24),
            modified,
            created,
        }))
    }
    pub(super) fn version(&self, id: usize) -> Option<FileVersion> {
        self.checked_version(id).expect("valid version")
    }
    pub(super) fn content_hash(&self, id: usize) -> Option<u64> {
        (self.flags(id) & FILE_FLAG_HAS_CONTENT_HASH != 0).then(|| wide(self.entry(id), 56))
    }
    fn range_bytes(&self, id: usize) -> usize {
        if self.flags(id) & FILE_FLAG_HAS_RANGE_ORDER != 0 {
            word(self.entry(id), 16) as usize * 4
        } else {
            0
        }
    }
    pub(super) fn placement(&self, id: usize) -> Option<PlacementRef<'_>> {
        let e = self.entry(id);
        if e[1] & FILE_FLAG_HAS_PLACEMENT == 0 {
            return None;
        }
        let range_order = if e[1] & FILE_FLAG_HAS_RANGE_ORDER != 0 {
            let off = word(e, 20) as usize;
            RangeOrderRef::Mapped(
                &self.bytes.as_slice()[self.aux()][off..off + self.range_bytes(id)],
            )
        } else {
            RangeOrderRef::Identity
        };
        Some(PlacementRef {
            first: wide(e, 8) as usize,
            count: word(e, 16) as usize,
            revision: self.revision,
            range_order,
        })
    }
    pub(super) fn inline_bytes(&self, id: usize) -> Option<&[u8]> {
        if !self.is_inline(id) {
            return None;
        }
        let off = word(self.entry(id), 20) as usize + self.range_bytes(id);
        let bytes = &self.bytes.as_slice()[self.aux()][off..];
        Some(&bytes[4..4 + word(bytes, 0) as usize])
    }
    pub(super) fn failure(&self, id: usize) -> Option<&FailedFile> {
        self.failures.get(&id)
    }
    pub(super) fn order_files_len(&self) -> usize {
        self.order_files_len
    }
    pub(super) fn order_file(&self, index: usize) -> usize {
        word(&self.bytes.as_slice()[self.order_files()], index * 4) as usize
    }
    pub(super) fn order_base(&self, file: usize) -> usize {
        wide(&self.bytes.as_slice()[self.order_bases()], file * 8) as usize
    }

    fn matches(&self, section: Range<usize>, hash: u64) -> impl Iterator<Item = usize> + '_ {
        let entries = self.bytes.as_slice()[section]
            .as_chunks::<HASH_ENTRY_BYTES>()
            .0;
        let first = entries.partition_point(|entry| wide(entry, 0) < hash);
        entries[first..]
            .iter()
            .take_while(move |entry| wide(*entry, 0) == hash)
            .map(|entry| word(entry, 8) as usize)
    }
    pub(super) fn lookup_path(&self, path: &Path, tombstones: &Tombstones) -> Option<usize> {
        if path.as_os_str().is_empty() {
            return None;
        }
        let rel = relative_path_cow(&self.base_norm, path).ok()?;
        let raw = path_as_bytes(&rel).ok()?;
        let mut removed = None;
        for id in self.matches(self.path_index(), fnv1a_64(raw)) {
            if !self.is_inline(id) && self.raw_path_bytes(id) == raw {
                if !tombstones.is_file_removed(id) {
                    return Some(id);
                }
                removed = Some(id);
            }
        }
        removed
    }
    pub(super) fn lookup_id_rows(
        &self,
        id: &str,
        sources: &Sources,
        limit: usize,
        out: &mut Vec<usize>,
    ) {
        out.extend(
            self.matches(self.id_index(), fnv1a_64(id.as_bytes()))
                .filter(|&n| n < limit && sources.row_id(n) == id),
        );
    }
    pub(super) fn contains_id(&self, id: &str, sources: &Sources) -> bool {
        self.matches(self.id_index(), fnv1a_64(id.as_bytes()))
            .any(|n| sources.row_id(n) == id)
    }
    pub(super) fn validate_strict(&self, total_records: usize) -> Result<(), Error> {
        let raw = self.bytes.as_slice();
        let path_end = self
            .file_count
            .checked_sub(1)
            .map_or(0, |id| word(self.entry(id), 4) as usize);
        if path_end != self.path_bytes_len {
            return Err(invalid());
        }
        for file in 0..self.file_count {
            self.validate_entry(file, total_records)?;
        }
        for (section, limit) in [
            (self.path_index(), self.file_count),
            (self.id_index(), total_records),
        ] {
            let mut last = None;
            for entry in raw[section].as_chunks::<HASH_ENTRY_BYTES>().0 {
                let key = (wide(entry, 0), word(entry, 8) as usize);
                if key.1 >= limit || last.is_some_and(|p| p >= key) {
                    return Err(invalid());
                }
                last = Some(key);
            }
        }
        if (0..self.order_files_len()).any(|i| self.order_file(i) >= self.file_count) {
            return Err(invalid());
        }
        Ok(())
    }
    fn validate_entry(&self, file: usize, total_records: usize) -> Result<(), Error> {
        let e = self.entry(file);
        let flags = e[1];
        let count = word(e, 16);
        let placed = flags & FILE_FLAG_HAS_PLACEMENT != 0;
        let inline = self.is_inline(file);
        let failed = self.failures.contains_key(&file);
        if self.status(file) > 4
            || flags & !63 != 0
            || e[2..4] != [0, 0]
            || flags & FILE_FLAG_HAS_CREATED != 0 && flags & FILE_FLAG_HAS_VERSION == 0
            || placed && count > 0 && flags & FILE_FLAG_HAS_VERSION == 0
            || placed != matches!(e[0], 1 | 3 | 4)
            || inline != (e[0] == 3)
            || failed != matches!(e[0], 2 | 4)
            || (flags & FILE_FLAG_HAS_RANGE_ORDER != 0 && !placed)
            || wide(e, 8)
                .checked_add(count.into())
                .is_none_or(|end| end > total_records as u64)
        {
            return Err(invalid());
        }
        bytes_to_path(self.checked_path(file).ok_or_else(invalid)?)?;
        self.checked_version(file)?;
        let off = word(e, 20) as usize;
        let aux = self.bytes.as_slice()[self.aux()]
            .get(off..)
            .ok_or_else(invalid)?;
        let (order, tail) = aux
            .split_at_checked(self.range_bytes(file))
            .ok_or_else(invalid)?;
        if order
            .as_chunks::<4>()
            .0
            .iter()
            .any(|bytes| word(bytes, 0) >= count)
            || (inline && (tail.len() < 4 || word(tail, 0) as usize > tail.len() - 4))
        {
            return Err(invalid());
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "mapped_catalog.test.rs"]
mod tests;
