//! Dense collection ordinals link exact source locations and loader IDs.
use super::FileMode;
use crate::Error;
use std::{
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
    time::SystemTime,
};

/// File length and modification time observed on the first opened handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileVersion {
    pub len: u64,
    pub modified: SystemTime,
}

/// A shared path and its pinned catalog metadata.
pub(super) struct Source {
    pub path: Arc<Path>,
    pub version: OnceLock<FileVersion>,
    pub mapping: Mutex<Weak<memmap2::Mmap>>,
}

/// Compact locator in discovery order. Offsets are half-open file coordinates.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct Location {
    pub file: usize,
    pub start: u64,
    pub end: u64,
}

/// Source paths and record ranges shared by the catalog and query workers.
pub(crate) struct Sources {
    paths: HashMap<Arc<Path>, usize>,
    pub(super) files: Vec<Source>,
    rows: Vec<Location>,
    by_range: HashMap<Location, usize>,
    pub(super) mode: FileMode,
}
impl Sources {
    pub(super) fn new(paths: Vec<PathBuf>, mode: FileMode) -> Result<Self, Error> {
        let count = paths.len();
        let mut table = HashMap::with_capacity(count);
        let mut files = Vec::with_capacity(count);
        for path in paths {
            let path: Arc<Path> = Arc::from(path);
            if table.insert(path.clone(), files.len()).is_some() {
                return Err(Error::Reader(format!(
                    "duplicate source path {}",
                    path.display()
                )));
            }
            files.push(Source {
                path,
                version: OnceLock::new(),
                mapping: Mutex::default(),
            });
        }
        Ok(Self {
            paths: table,
            files,
            rows: Vec::new(),
            by_range: HashMap::new(),
            mode,
        })
    }

    pub(super) fn rows(&self) -> &[Location] {
        &self.rows
    }
    pub(super) fn source(&self, i: usize) -> &Source {
        &self.files[i]
    }
}

/// Immutable bidirectional catalog. All lookups borrow their output.
pub struct FileCatalog {
    pub(crate) sources: Arc<Sources>,
    ids: Vec<Arc<str>>,
    by_id: HashMap<Arc<str>, usize>,
}

/// A single record and its file metadata at index construction.
#[derive(Debug, Clone)]
pub struct FileHit<'a> {
    pub ordinal: u64,
    pub id: &'a str,
    pub path: &'a Path,
    pub range: Range<u64>,
    /// Absent in a filename-only build.
    pub version: Option<FileVersion>,
}

impl FileCatalog {
    pub(super) fn new(
        mut sources: Sources,
        count: usize,
        records: impl Iterator<Item = (Location, Arc<str>)>,
    ) -> Result<Self, Error> {
        let mut by_id = HashMap::with_capacity(count);
        let mut ids = Vec::with_capacity(count);
        sources.rows.reserve(count);
        sources.by_range.reserve(count);
        for (ordinal, (row, id)) in records.enumerate() {
            if sources.by_range.insert(row, ordinal).is_some() {
                return Err(Error::Reader(format!(
                    "duplicate range in {}",
                    sources.source(row.file).path.display()
                )));
            }
            if by_id.insert(id.clone(), ordinal).is_some() {
                return Err(Error::Reader(format!("duplicate record ID {id}")));
            }
            ids.push(id);
            sources.rows.push(row);
        }
        Ok(Self {
            sources: Arc::new(sources),
            ids,
            by_id,
        })
    }
    pub fn len(&self) -> usize {
        self.ids.len()
    }
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }
    pub fn record_id(&self, path: &Path, range: Range<u64>) -> Option<&str> {
        let discovery = &self.sources;
        let file = *discovery.paths.get(path)?;
        let ordinal = *discovery.by_range.get(&Location {
            file,
            start: range.start,
            end: range.end,
        })?;
        Some(&self.ids[ordinal])
    }
    pub fn metadata(&self, id: &str) -> Option<FileHit<'_>> {
        self.by_id.get(id).map(|&i| self.hit(i))
    }
    pub(crate) fn hit(&self, i: usize) -> FileHit<'_> {
        let row = self.sources.rows()[i];
        let file = self.sources.source(row.file);
        FileHit {
            ordinal: i as u64,
            id: &self.ids[i],
            path: &file.path,
            range: row.start..row.end,
            version: file.version.get().copied(),
        }
    }
}

pub(super) fn stale(path: &Path) -> Error {
    Error::StaleSource(PathBuf::from(path))
}
