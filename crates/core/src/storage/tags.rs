use super::{SegmentIndexes, Slots};
use crate::Error;
use std::{ops::Range, sync::Arc};

/// Per-segment intern table mapping distinct UTF-8 tags to dense local `u32` IDs (`0..len`).
/// Immutable once sealed inside `TagIndex`. An empty directory allocates zero bytes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct TagDirectory {
    names: Vec<Box<str>>,
}

/// Immutable per-segment tag meta-index mapping each local `u32` tag ID to its exact `Slots`.
#[derive(Clone, Debug)]
pub(crate) struct TagIndex {
    directory: TagDirectory,
    postings: Vec<Slots>,
}

/// Mutable open-segment accumulator for record tags, supporting per-file rollback checkpoints.
#[derive(Default)]
pub(crate) struct TagIndexBuilder {
    directory: TagDirectory,
    postings: Vec<Vec<u32>>,
}

/// Saved lengths for restoring `TagIndexBuilder` on parse-error rollback.
#[derive(Clone)]
pub(crate) struct TagIndexCheckpoint {
    dir_len: usize,
    posting_lens: Vec<usize>,
}

impl TagDirectory {
    pub(crate) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }
    pub(crate) fn len(&self) -> usize {
        self.names.len()
    }
    pub(crate) fn names(&self) -> &[Box<str>] {
        &self.names
    }
    pub(crate) fn lookup(&self, tag: &str) -> Option<u32> {
        self.names
            .iter()
            .position(|name| name.as_ref() == tag)
            .map(|id| id as u32)
    }
    pub(crate) fn name(&self, id: u32) -> &str {
        &self.names[id as usize]
    }
    pub(crate) fn intern(&mut self, tag: &str) -> Result<u32, Error> {
        assert!(crate::is_valid_tag(tag));
        if let Some(id) = self.lookup(tag) {
            return Ok(id);
        }
        if self.len() >= crate::TAGS_PER_SEGMENT_MAX {
            return Err(Error::TooManyTags);
        }
        let id = self.len() as u32;
        self.names.push(tag.into());
        assert_eq!(self.name(id), tag);
        Ok(id)
    }
    fn truncate(&mut self, len: usize) {
        assert!(len <= self.len());
        self.names.truncate(len);
    }
}

impl TagIndexBuilder {
    pub(crate) fn add_record(
        &mut self,
        slot: u32,
        tags: &[&str],
        out_ids: &mut Vec<u32>,
    ) -> Result<(), Error> {
        out_ids.clear();
        if tags.is_empty() {
            return Ok(());
        }
        crate::validate_tags(tags)?;
        let checkpoint = self.checkpoint();
        for &tag in tags {
            let id = match self.directory.intern(tag) {
                Ok(id) => id,
                Err(error) => {
                    self.rollback(checkpoint);
                    out_ids.clear();
                    return Err(error);
                }
            };
            if out_ids.contains(&id) {
                continue;
            }
            if id as usize == self.postings.len() {
                self.postings.push(Vec::new());
            }
            assert_eq!(self.postings.len(), self.directory.len());
            let posting = &mut self.postings[id as usize];
            assert!(posting.last().is_none_or(|&prev| prev < slot));
            posting.push(slot);
            out_ids.push(id);
        }
        Ok(())
    }
    pub(crate) fn checkpoint(&self) -> TagIndexCheckpoint {
        assert_eq!(self.directory.len(), self.postings.len());
        TagIndexCheckpoint {
            dir_len: self.directory.len(),
            posting_lens: self.postings.iter().map(Vec::len).collect(),
        }
    }
    pub(crate) fn rollback(&mut self, cp: TagIndexCheckpoint) {
        assert_eq!(cp.dir_len, cp.posting_lens.len());
        self.directory.truncate(cp.dir_len);
        self.postings.truncate(cp.dir_len);
        for (posting, len) in self.postings.iter_mut().zip(cp.posting_lens) {
            assert!(len <= posting.len());
            posting.truncate(len);
        }
    }
    pub(crate) fn reset(&mut self) {
        self.directory.truncate(0);
        self.postings.clear();
    }
    pub(crate) fn finish(&mut self) -> Option<Arc<TagIndex>> {
        assert_eq!(self.directory.len(), self.postings.len());
        if self.directory.is_empty() {
            return None;
        }
        let postings = std::mem::take(&mut self.postings)
            .into_iter()
            .map(|posting| {
                assert!(!posting.is_empty());
                Slots::from_sorted(posting.into_iter())
            })
            .collect();
        Some(Arc::new(TagIndex::from_parts(
            std::mem::take(&mut self.directory),
            postings,
        )))
    }
}

type RepackedTags = (Option<Arc<TagIndex>>, Vec<Vec<u32>>);

impl TagIndex {
    pub(crate) fn from_parts(directory: TagDirectory, postings: Vec<Slots>) -> Self {
        assert!(!directory.is_empty());
        assert_eq!(directory.len(), postings.len());
        Self {
            directory,
            postings,
        }
    }
    pub(crate) fn directory(&self) -> &TagDirectory {
        &self.directory
    }
    pub(crate) fn postings(&self) -> &[Slots] {
        &self.postings
    }
    pub(crate) fn slots(&self, tag: &str) -> Option<&Slots> {
        self.directory
            .lookup(tag)
            .map(|id| &self.postings[id as usize])
    }
    pub(crate) fn any_tagged(&self) -> Slots {
        self.matching(|_| true)
    }
    pub(crate) fn matching(&self, mut pred: impl FnMut(&str) -> bool) -> Slots {
        let mut out = Slots::default();
        for (name, posting) in self.directory.names().iter().zip(&self.postings) {
            if pred(name) {
                out.union(posting);
            }
        }
        out
    }
    pub(crate) fn all_matching(&self, mut pred: impl FnMut(&str) -> bool) -> Slots {
        let mut out = self.any_tagged();
        for (name, posting) in self.directory.names().iter().zip(&self.postings) {
            if !pred(name) {
                out.subtract(posting);
            }
        }
        out
    }
    pub(crate) fn repack_slices(
        parts: &[(&SegmentIndexes, &Range<u32>, u32)],
    ) -> Result<RepackedTags, Error> {
        let mut directory = TagDirectory::default();
        let mut postings = Vec::<Slots>::new();
        let mut remaps = Vec::with_capacity(parts.len());
        for (index, range, base) in parts {
            let mut remap = Vec::new();
            if let Some(tags) = &index.tags {
                for (name, posting) in tags.directory.names().iter().zip(&tags.postings) {
                    let window = posting.window((*range).clone(), *base);
                    if window.is_empty() {
                        remap.push(u32::MAX);
                        continue;
                    }
                    let id = directory.intern(name)?;
                    if id as usize == postings.len() {
                        postings.push(Slots::default());
                    }
                    postings[id as usize].union(&window);
                    remap.push(id);
                }
            }
            remaps.push(remap);
        }
        Ok((
            (!directory.is_empty()).then(|| Arc::new(Self::from_parts(directory, postings))),
            remaps,
        ))
    }
}

#[cfg(test)]
#[path = "tags.test.rs"]
mod tests;
