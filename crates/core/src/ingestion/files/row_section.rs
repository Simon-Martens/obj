//! Reusable flat builder that assembles a sealed [`MappedRows`] byte section directly.
//!
//! Layout matches the persisted `seg_<id>.idx` row section byte-for-byte:
//! `[id_bytes_len: u32][id_ends: count*u32][id_bytes][locs: count*20B]` followed, when the
//! segment carries tags, by `[total_refs: u32][tag_offsets: (count+1)*u32][tag_ids: total_refs*u32]`.
use super::{
    catalog::Location,
    mapped_catalog::{MappedRows, ROW_LOC_BYTES, word},
};
use crate::{Error, storage::flat::FlatBytes};
use std::{ops::Range, sync::Arc};

/// Rollback boundary for an open [`RowSectionBuilder`].
#[derive(Clone, Copy)]
pub(super) struct RowSectionCheckpoint {
    count: usize,
    id_bytes_len: usize,
    tag_ids_len: usize,
}

impl RowSectionCheckpoint {
    pub(super) fn count(self) -> usize {
        self.count
    }
}

/// Reusable column-oriented builder for one open segment's row section.
///
/// Tag buffers stay empty until the first tagged record is pushed, so untagged collections pay
/// zero tag-buffer allocations and zero per-row tag writes.
#[derive(Default)]
pub(super) struct RowSectionBuilder {
    id_ends: Vec<u32>,
    id_bytes: Vec<u8>,
    locs: Vec<u8>,
    /// Lazily populated once a tagged row arrives; when non-empty, `len() == id_ends.len() + 1`
    /// with `tag_offsets[0] == 0` and `tag_offsets[count] == tag_ids.len()`.
    tag_offsets: Vec<u32>,
    tag_ids: Vec<u32>,
}

impl RowSectionBuilder {
    pub(super) fn len(&self) -> usize {
        self.id_ends.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.id_ends.is_empty()
    }

    pub(super) fn checkpoint(&self) -> RowSectionCheckpoint {
        RowSectionCheckpoint {
            count: self.id_ends.len(),
            id_bytes_len: self.id_bytes.len(),
            tag_ids_len: self.tag_ids.len(),
        }
    }

    pub(super) fn rollback(&mut self, cp: RowSectionCheckpoint) {
        assert!(cp.count <= self.id_ends.len());
        assert!(cp.id_bytes_len <= self.id_bytes.len());
        assert!(cp.tag_ids_len <= self.tag_ids.len());
        self.id_ends.truncate(cp.count);
        self.id_bytes.truncate(cp.id_bytes_len);
        self.locs.truncate(cp.count * ROW_LOC_BYTES);
        if !self.tag_offsets.is_empty() {
            self.tag_ids.truncate(cp.tag_ids_len);
            if self.tag_ids.is_empty() {
                self.tag_offsets.clear();
            } else {
                self.tag_offsets.truncate(cp.count + 1);
                assert_eq!(self.tag_offsets[cp.count] as usize, self.tag_ids.len());
            }
        }
    }

    pub(super) fn clear(&mut self) {
        self.id_ends.clear();
        self.id_bytes.clear();
        self.locs.clear();
        self.tag_offsets.clear();
        self.tag_ids.clear();
    }

    pub(super) fn push(&mut self, id: &str, loc: Location, tag_ids: &[u32]) -> Result<(), Error> {
        let old_count = self.id_ends.len();
        let file_id =
            u32::try_from(loc.file).map_err(|_| Error::Storage("file ID exceeds u32".into()))?;
        let id_end = self
            .id_bytes
            .len()
            .checked_add(id.len())
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| Error::Storage("segment row IDs exceed u32".into()))?;
        if !tag_ids.is_empty() || !self.tag_offsets.is_empty() {
            let new_tags = self
                .tag_ids
                .len()
                .checked_add(tag_ids.len())
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| Error::Storage("too many segment tag references".into()))?;
            if self.tag_offsets.is_empty() {
                self.tag_offsets.resize(old_count + 1, 0);
            }
            self.tag_ids.extend_from_slice(tag_ids);
            self.tag_offsets.push(new_tags);
        }
        self.id_bytes.extend_from_slice(id.as_bytes());
        self.id_ends.push(id_end);
        self.locs.extend_from_slice(&file_id.to_le_bytes());
        self.locs.extend_from_slice(&loc.start.to_le_bytes());
        self.locs.extend_from_slice(&loc.end.to_le_bytes());
        Ok(())
    }

    /// Copy a contiguous slot slice from an existing [`MappedRows`] while remapping file IDs.
    pub(super) fn append_from_mapped(
        &mut self,
        rows: &MappedRows,
        range: Range<u32>,
        mut map_file: impl FnMut(usize) -> usize,
    ) -> Result<(), Error> {
        if range.is_empty() {
            return Ok(());
        }
        assert!(range.end as usize <= rows.len());
        let old_count = self.id_ends.len();
        let start_slot = range.start;
        let end_slot = range.end;
        let slice_len = (end_slot - start_slot) as usize;

        let src_id_start = if start_slot == 0 {
            0
        } else {
            rows.id_end(start_slot - 1)
        };
        let src_id_end = rows.id_end(end_slot - 1);
        let base_id_len = u32::try_from(self.id_bytes.len())
            .map_err(|_| Error::Storage("segment row IDs exceed u32".into()))?;
        let added_id_bytes = src_id_end - src_id_start;
        base_id_len
            .checked_add(added_id_bytes)
            .ok_or_else(|| Error::Storage("segment row IDs exceed u32".into()))?;

        // Validate tag capacity before mutating any buffers.
        let src_tags = if rows.has_tags() {
            let s = rows.tag_offset(start_slot);
            let e = rows.tag_offset(end_slot);
            if e > s {
                self.tag_ids
                    .len()
                    .checked_add((e - s) as usize)
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| Error::Storage("too many segment tag references".into()))?;
            }
            Some((s, e))
        } else {
            None
        };

        // Pre-validate remapped file IDs before mutating any buffers.
        self.locs.reserve(slice_len * ROW_LOC_BYTES);
        let locs_before = self.locs.len();
        for slot in start_slot..end_slot {
            let loc = rows.loc(slot);
            let file_id = match u32::try_from(map_file(loc.file)) {
                Ok(id) => id,
                Err(_) => {
                    self.locs.truncate(locs_before);
                    return Err(Error::Storage("file ID exceeds u32".into()));
                }
            };
            self.locs.extend_from_slice(&file_id.to_le_bytes());
            self.locs.extend_from_slice(&loc.start.to_le_bytes());
            self.locs.extend_from_slice(&loc.end.to_le_bytes());
        }

        self.id_bytes
            .extend_from_slice(&rows.id_arena()[src_id_start as usize..src_id_end as usize]);
        self.id_ends.reserve(slice_len);
        for slot in start_slot..end_slot {
            self.id_ends
                .push(base_id_len + (rows.id_end(slot) - src_id_start));
        }

        match src_tags {
            Some((src_start, src_end)) if src_end > src_start || !self.tag_offsets.is_empty() => {
                if self.tag_offsets.is_empty() {
                    self.tag_offsets.resize(old_count + 1, 0);
                }
                let base_tags = self.tag_ids.len() as u32;
                self.tag_offsets.reserve(slice_len);
                for slot in start_slot..end_slot {
                    let end = rows.tag_offset(slot + 1);
                    self.tag_offsets.push(base_tags + (end - src_start));
                }
                let raw_ids = rows.tag_ids_slice(src_start..src_end);
                self.tag_ids.reserve((src_end - src_start) as usize);
                for chunk in raw_ids.as_chunks::<4>().0 {
                    self.tag_ids.push(word(chunk, 0));
                }
            }
            _ if !self.tag_offsets.is_empty() => {
                let cur = self.tag_ids.len() as u32;
                self.tag_offsets.resize(self.id_ends.len() + 1, cur);
            }
            _ => {}
        }
        Ok(())
    }

    /// Rewrite per-row tag IDs after repacking one or more slices into a combined tag directory.
    pub(super) fn remap_tags(
        &mut self,
        lengths: &[usize],
        remaps: &[Vec<u32>],
        tags: Option<&crate::storage::tags::TagIndex>,
    ) {
        let Some(tags) = tags else {
            debug_assert!(self.tag_ids.is_empty());
            return;
        };
        assert_eq!(lengths.len(), remaps.len());
        assert_eq!(self.tag_offsets.len(), self.id_ends.len() + 1);
        let mut slot = 0usize;
        for (&len, remap) in lengths.iter().zip(remaps) {
            for s in slot..slot + len {
                let start = self.tag_offsets[s] as usize;
                let end = self.tag_offsets[s + 1] as usize;
                for id in &mut self.tag_ids[start..end] {
                    *id = remap[*id as usize];
                    assert_ne!(*id, u32::MAX);
                    debug_assert!(tags.postings()[*id as usize].contains(s as u32));
                }
            }
            slot += len;
        }
        assert_eq!(slot, self.id_ends.len());
    }

    /// Seal the buffered rows into one contiguous [`MappedRows`] and clear internal buffers while
    /// retaining heap capacity for reuse.
    pub(super) fn seal(&mut self, expect_tags: bool) -> Result<MappedRows, Error> {
        let count = u32::try_from(self.id_ends.len())
            .map_err(|_| Error::Storage("too many segment rows".into()))?;
        let id_bytes_len = u32::try_from(self.id_bytes.len())
            .map_err(|_| Error::Storage("segment row IDs exceed u32".into()))?;
        let overflow = || Error::Storage("segment row catalog overflow".into());
        let id_bytes_rel = count
            .checked_mul(4)
            .and_then(|n| n.checked_add(4))
            .ok_or_else(overflow)?;
        let locs_rel = id_bytes_rel
            .checked_add(id_bytes_len)
            .ok_or_else(overflow)?;
        assert_eq!(self.locs.len(), self.id_ends.len() * ROW_LOC_BYTES);
        let base = (locs_rel as usize)
            .checked_add(self.locs.len())
            .ok_or_else(overflow)?;
        let (tag_offsets_rel, tag_ids_rel, total_len) = if expect_tags {
            let offsets_start = base.checked_add(4).ok_or_else(overflow)?;
            let ids_start = offsets_start
                .checked_add((count as usize + 1) * 4)
                .ok_or_else(overflow)?;
            let total = ids_start
                .checked_add(self.tag_ids.len() * 4)
                .ok_or_else(overflow)?;
            (
                Some(u32::try_from(offsets_start).map_err(|_| overflow())?),
                u32::try_from(ids_start).map_err(|_| overflow())?,
                total,
            )
        } else {
            assert!(self.tag_ids.is_empty());
            (None, 0, base)
        };

        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&id_bytes_len.to_le_bytes());
        for &end in &self.id_ends {
            out.extend_from_slice(&end.to_le_bytes());
        }
        out.extend_from_slice(&self.id_bytes);
        out.extend_from_slice(&self.locs);
        if expect_tags {
            let total_refs = u32::try_from(self.tag_ids.len())
                .map_err(|_| Error::Storage("too many segment tag references".into()))?;
            out.extend_from_slice(&total_refs.to_le_bytes());
            if self.tag_offsets.is_empty() {
                for _ in 0..=count {
                    out.extend_from_slice(&0u32.to_le_bytes());
                }
            } else {
                assert_eq!(self.tag_offsets.len(), count as usize + 1);
                for &off in &self.tag_offsets {
                    out.extend_from_slice(&off.to_le_bytes());
                }
            }
            for &id in &self.tag_ids {
                out.extend_from_slice(&id.to_le_bytes());
            }
        }
        assert_eq!(out.len(), total_len);
        self.clear();
        Ok(MappedRows::from_owned_sealed(
            FlatBytes::Shared {
                bytes: Arc::new(out),
                range: 0..total_len,
            },
            count,
            id_bytes_rel,
            locs_rel,
            tag_offsets_rel,
            tag_ids_rel,
        ))
    }
}
