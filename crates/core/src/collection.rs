use crate::{
    Error, Path, Records,
    index::{Index, IndexInfo},
    segmentation::SegmentRange,
};
use std::{num::NonZeroUsize, thread};

/// The fields to index and whether to build a whole-record text index.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Settings {
    pub fields: Vec<Path>,
    pub auto_fts: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            fields: Vec::new(),
            auto_fts: true,
        }
    }
}

/// Limits parallel construction for a single collection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BuildOptions {
    /// Defaults to available CPUs. One selects inline construction.
    pub max_workers: Option<NonZeroUsize>,
}

impl BuildOptions {
    pub(crate) fn workers(self, segments: usize) -> usize {
        let limit = segments.min(self.max_workers.map_or(usize::MAX, NonZeroUsize::get));
        if limit <= 1 {
            return limit;
        }
        limit.min(thread::available_parallelism().map_or(1, NonZeroUsize::get))
    }
}

/// An immutable collection borrowing decoded records in input order.
pub struct Collection<'a, R> {
    pub(crate) records: Records<'a, R>,
    pub(crate) segments: Vec<SegmentRange>,
    pub(crate) indexes: Vec<Index>,
}

impl<R> Collection<'_, R> {
    /// Describe configured field indexes followed by whole-record text when enabled.
    pub fn indexes(&self) -> impl ExactSizeIterator<Item = &IndexInfo> {
        self.indexes.iter().map(|index| &index.info)
    }
}

pub(crate) fn validate_fields(fields: &[Path]) -> Result<(), Error> {
    for (index, path) in fields.iter().enumerate() {
        if path.0.len() > crate::model::record::DEPTH_MAX {
            return Err(Error::DepthLimit);
        }
        if fields[..index].contains(path) {
            return Err(Error::DuplicateField(path.clone()));
        }
    }
    Ok(())
}
