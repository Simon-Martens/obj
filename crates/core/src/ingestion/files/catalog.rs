//! Dense collection ordinals link exact source locations and loader IDs.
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

/// Discovery output. Parallel discoverers may share the sink behind their own lock.
#[derive(Default)]
pub struct Discovery {
    paths: HashMap<Arc<Path>, usize>,
    files: Vec<Source>,
    rows: Vec<Location>,
    by_range: HashMap<Location, usize>,
}

impl Discovery {
    /// Reserve space for additional distinct files and record ranges when the loader knows both counts.
    pub fn reserve(&mut self, additional_files: usize, additional_ranges: usize) {
        self.files.reserve(additional_files);
        self.paths.reserve(additional_files);
        self.rows.reserve(additional_ranges);
        self.by_range.reserve(additional_ranges);
    }

    pub fn push(&mut self, path: &Path, range: Range<u64>) -> Result<(), Error> {
        if range.start > range.end {
            return Err(Error::Reader(format!(
                "reversed range in {}",
                path.display()
            )));
        }
        let file = match self.paths.get(path) {
            Some(index) => *index,
            None => {
                let path: Arc<Path> = Arc::from(path);
                let index = self.files.len();
                self.paths.insert(path.clone(), index);
                self.files.push(Source {
                    path,
                    version: OnceLock::new(),
                    mapping: Mutex::default(),
                });
                index
            }
        };
        let location = Location {
            file,
            start: range.start,
            end: range.end,
        };
        match self.by_range.entry(location) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(self.rows.len());
            }
            _ => {
                return Err(Error::Reader(format!(
                    "duplicate range in {}",
                    path.display()
                )));
            }
        }
        self.rows.push(location);
        Ok(())
    }
}

/// The byte source shared by workers during ingestion and querying.
pub(crate) struct Sources {
    pub(super) discovery: Discovery,
    pub(super) mapped: bool,
}
impl Sources {
    pub(super) fn rows(&self) -> &[Location] {
        &self.discovery.rows
    }
    pub(super) fn source(&self, index: usize) -> &Source {
        &self.discovery.files[index]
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
    pub version: FileVersion,
}

impl FileCatalog {
    pub(super) fn new(sources: Arc<Sources>, ids: Vec<Arc<str>>) -> Result<Self, Error> {
        let mut by_id = HashMap::with_capacity(ids.len());
        for (ordinal, id) in ids.iter().enumerate() {
            if by_id.insert(id.clone(), ordinal).is_some() {
                return Err(Error::Reader(format!("duplicate record ID {id}")));
            }
        }
        Ok(Self {
            sources,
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
        let discovery = &self.sources.discovery;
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
            version: *file.version.get().expect("published file version"),
        }
    }
}

pub(super) fn stale(path: &Path) -> Error {
    Error::StaleSource(PathBuf::from(path))
}
