//! Multi-collection persistent index (`FileIndex`) storing named collections under one directory
//! with relative source directories and atomic, `fsync`-durable `index.bin` commits.
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
};

use super::{
    CacheOptions, FileCollection, FileLoader, OpenError,
    persist::open_collection_with_base,
    persist_codec::{
        Cursor, bytes_to_path, decode_settings_fields, encode_settings_fields, fnv1a_64,
        path_as_bytes, push_u32, push_u64, sync_dir, write_atomic,
    },
    relpath::{
        compute_relative_from_normalized, is_valid_subdir_component, normalize_absolute,
        resolve_relative_path, safe_collection_subdir,
    },
};
use crate::{BuildOptions, Error, Settings};

const INDEX_MAGIC: &[u8; 8] = b"OBJIDX01";
const INDEX_FORMAT_VERSION: u32 = 1;
const INDEX_HEADER_BYTES: usize = 32;
const INDEX_FLAG_PATH_ORDER: u8 = 1 << 0;
const INDEX_FLAG_AUTO_FTS: u8 = 1 << 1;

const _: () = {
    assert!(INDEX_HEADER_BYTES == 32);
    assert!(INDEX_FORMAT_VERSION == 1);
    assert!(INDEX_FLAG_PATH_ORDER == 1);
    assert!(INDEX_FLAG_AUTO_FTS == 2);
};

/// Loader hook enabling a multi-collection [`FileIndex`] to persist and reconstruct
/// each collection's source directory (as a relative path) and loader settings.
pub trait IndexLoader: FileLoader + Sized {
    /// Source root directory for this loader (stored relative to `index_dir`).
    fn source_dir(&self) -> &Path;

    /// Serialize loader-specific configuration (e.g. `recursive`, `extensions`) into `out`.
    /// Defaults to empty config bytes for loaders that need only `source_dir`.
    fn encode_config(&self, _out: &mut Vec<u8>) -> Result<(), Error> {
        Ok(())
    }

    /// Reconstruct the loader from a resolved source directory and saved config bytes.
    fn decode_config(source_dir: PathBuf, config: &[u8]) -> Result<Self, Error>;
}

/// Multi-collection persistent index holding named [`FileCollection`]s under one directory.
///
/// Cloning a `FileIndex` is an O(1) copy-on-write snapshot (`Arc`-backed per collection), enabling
/// lock-free concurrent queries on one snapshot while refreshing or mutating a clone.
///
/// - Way 1: Create via [`FileIndex::new`], add collections (`build_collection` / `insert_collection`),
///   then call [`FileIndex::save`] (creates `index_dir` if absent).
/// - Way 2: Open an existing index via [`FileIndex::open`] — reconstructs every collection's loader
///   and schema from stored relative paths and maps all segments via `mmap` without auto-refreshing.
pub struct FileIndex<L: IndexLoader> {
    root: Option<Arc<Path>>,
    collections: BTreeMap<String, FileCollection<L>>,
    revision: u64,
}

impl<L: IndexLoader> Clone for FileIndex<L> {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            collections: self.collections.clone(),
            revision: self.revision,
        }
    }
}

impl<L: IndexLoader> Default for FileIndex<L> {
    fn default() -> Self {
        Self::new()
    }
}

/// Decoded metadata for one named collection entry inside `index.bin`.
struct IndexEntryMeta {
    name: String,
    subdir: String,
    source_dir_rel: PathBuf,
    path_order: bool,
    settings: Settings,
    loader_meta: Vec<u8>,
}

/// Parsed top-level `index.bin` manifest before opening individual collections.
struct ParsedIndexManifest {
    revision: u64,
    entries: Vec<IndexEntryMeta>,
}

fn encode_index_entry<L: IndexLoader>(
    name: &str,
    subdir: &str,
    col: &FileCollection<L>,
    index_norm: &Path,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    assert!(!name.is_empty() && is_valid_subdir_component(subdir));
    let name_bytes = name.as_bytes();
    push_u32(
        out,
        u32::try_from(name_bytes.len())
            .map_err(|_| Error::Storage("collection name exceeds u32".into()))?,
    );
    out.extend_from_slice(name_bytes);
    let subdir_bytes = subdir.as_bytes();
    push_u32(
        out,
        u32::try_from(subdir_bytes.len())
            .map_err(|_| Error::Storage("collection subdir exceeds u32".into()))?,
    );
    out.extend_from_slice(subdir_bytes);
    let rel = compute_relative_from_normalized(index_norm, col.loader().source_dir())?;
    let rel_bytes = path_as_bytes(&rel)?;
    push_u32(
        out,
        u32::try_from(rel_bytes.len())
            .map_err(|_| Error::Storage("relative source_dir exceeds u32".into()))?,
    );
    out.extend_from_slice(rel_bytes);
    let mut flags = 0u8;
    if col.path_order() {
        flags |= INDEX_FLAG_PATH_ORDER;
    }
    if col.settings().auto_fts {
        flags |= INDEX_FLAG_AUTO_FTS;
    }
    out.push(flags);
    encode_settings_fields(&col.settings().fields, out)?;
    let mut loader_meta = Vec::new();
    col.loader().encode_config(&mut loader_meta)?;
    push_u32(
        out,
        u32::try_from(loader_meta.len())
            .map_err(|_| Error::Storage("loader_meta exceeds u32".into()))?,
    );
    out.extend_from_slice(&loader_meta);
    Ok(())
}

fn serialize_index_manifest<L: IndexLoader>(
    collections: &BTreeMap<String, FileCollection<L>>,
    subdirs: &[(String, String)],
    revision: u64,
    index_norm: &Path,
) -> Result<Vec<u8>, Error> {
    assert_eq!(collections.len(), subdirs.len());
    let mut body = Vec::new();
    for (name, subdir) in subdirs {
        let col = &collections[name];
        encode_index_entry(name, subdir, col, index_norm, &mut body)?;
    }
    let checksum = fnv1a_64(&body);
    let count = u32::try_from(collections.len())
        .map_err(|_| Error::Storage("too many collections in FileIndex".into()))?;
    let mut out = Vec::with_capacity(INDEX_HEADER_BYTES + body.len());
    out.extend_from_slice(INDEX_MAGIC);
    push_u32(&mut out, INDEX_FORMAT_VERSION);
    push_u32(&mut out, count);
    push_u64(&mut out, revision);
    push_u64(&mut out, checksum);
    assert_eq!(out.len(), INDEX_HEADER_BYTES);
    out.extend_from_slice(&body);
    Ok(out)
}

fn decode_index_entry(cursor: &mut Cursor<'_>) -> Result<IndexEntryMeta, Error> {
    let name = cursor.read_str()?.to_owned();
    let subdir = cursor.read_str()?.to_owned();
    if name.is_empty() || !is_valid_subdir_component(&subdir) {
        return Err(Error::Storage(
            "invalid collection name or subdir in index.bin".into(),
        ));
    }
    let rel_len = cursor.read_u32()? as usize;
    let source_dir_rel = bytes_to_path(cursor.read_bytes(rel_len)?)?.to_path_buf();
    let flags = cursor.read_u8()?;
    if flags & !(INDEX_FLAG_PATH_ORDER | INDEX_FLAG_AUTO_FTS) != 0 {
        return Err(Error::Storage("unknown flags in index.bin entry".into()));
    }
    let path_order = (flags & INDEX_FLAG_PATH_ORDER) != 0;
    let auto_fts = (flags & INDEX_FLAG_AUTO_FTS) != 0;
    let fields = decode_settings_fields(cursor)?;
    let meta_len = cursor.read_u32()? as usize;
    let loader_meta = cursor.read_bytes(meta_len)?.to_vec();
    assert!(!name.is_empty() && !subdir.is_empty());
    Ok(IndexEntryMeta {
        name,
        subdir,
        source_dir_rel,
        path_order,
        settings: Settings { fields, auto_fts },
        loader_meta,
    })
}

fn parse_index_manifest(path: &Path) -> Result<ParsedIndexManifest, OpenError> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(err) if err.kind() == ErrorKind::NotFound => return Err(OpenError::MissingCache),
        Err(err) => return Err(OpenError::Io(err.to_string())),
    };
    if bytes.len() < INDEX_HEADER_BYTES {
        return Err(OpenError::CorruptCache("truncated index.bin header".into()));
    }
    let mut cursor = Cursor::new(&bytes, 0);
    if cursor
        .read_bytes(8)
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?
        != INDEX_MAGIC
    {
        return Err(OpenError::CorruptCache("invalid index.bin magic".into()));
    }
    let version = cursor
        .read_u32()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    if version != INDEX_FORMAT_VERSION {
        return Err(OpenError::IncompatibleVersion);
    }
    let count = cursor
        .read_u32()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))? as usize;
    let revision = cursor
        .read_u64()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    let stored_checksum = cursor
        .read_u64()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    assert_eq!(cursor.position(), INDEX_HEADER_BYTES);
    if fnv1a_64(&bytes[INDEX_HEADER_BYTES..]) != stored_checksum {
        return Err(OpenError::CorruptCache(
            "index.bin checksum mismatch".into(),
        ));
    }
    let mut entries = Vec::with_capacity(count);
    let mut seen_names = HashSet::with_capacity(count);
    let mut seen_subdirs_lower = HashSet::with_capacity(count);
    for _ in 0..count {
        let entry =
            decode_index_entry(&mut cursor).map_err(|e| OpenError::CorruptCache(e.to_string()))?;
        if !seen_names.insert(entry.name.clone())
            || !seen_subdirs_lower.insert(entry.subdir.to_ascii_lowercase())
        {
            return Err(OpenError::CorruptCache(
                "duplicate collection name or subdir in index.bin".into(),
            ));
        }
        entries.push(entry);
    }
    if cursor.remaining() != 0 {
        return Err(OpenError::CorruptCache(
            "trailing bytes in index.bin".into(),
        ));
    }
    assert_eq!(entries.len(), count);
    Ok(ParsedIndexManifest { revision, entries })
}

fn cleanup_orphan_subdirs(
    collections_dir: &Path,
    live_subdirs: &HashSet<String>,
) -> Result<(), Error> {
    assert!(collections_dir.is_dir());
    let mut removed = false;
    for entry in fs::read_dir(collections_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !live_subdirs.contains(name_str) {
            let path = entry.path();
            if path.is_dir() {
                fs::remove_dir_all(&path)?;
            } else {
                let _ = fs::remove_file(&path);
            }
            removed = true;
        }
    }
    if removed {
        sync_dir(collections_dir)?;
    }
    assert!(collections_dir.is_dir());
    Ok(())
}

/// One declared or observed collection reference.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RelationEdge {
    pub source: String,
    pub path: crate::Path,
    pub target: String,
    pub target_loaded: bool,
}

impl<L: IndexLoader> FileIndex<L> {
    /// Enumerate relation edges against the current set of loaded collections.
    pub fn relations(&self) -> Vec<RelationEdge> {
        let mut edges = Vec::new();
        for (source, collection) in &self.collections {
            for (path, names) in collection.relations() {
                for target in names {
                    edges.push(RelationEdge {
                        source: source.clone(),
                        path: path.clone(),
                        target: target.clone(),
                        target_loaded: self.collections.contains_key(target),
                    });
                }
            }
        }
        edges.sort_by(|a, b| (&a.source, &a.path, &a.target).cmp(&(&b.source, &b.path, &b.target)));
        edges
    }

    /// Create an empty multi-collection index in memory.
    pub fn new() -> Self {
        Self {
            root: None,
            collections: BTreeMap::new(),
            revision: 0,
        }
    }

    /// Synchronously open a persisted multi-collection index from `index_dir` via zero-copy `mmap`.
    /// Never auto-refreshes, never auto-compacts, and never silently rebuilds on error.
    pub fn open(
        index_dir: impl AsRef<Path>,
        options: BuildOptions,
        cache_options: CacheOptions,
    ) -> Result<Self, OpenError> {
        let dir = index_dir.as_ref();
        if dir.as_os_str().is_empty() {
            return Err(OpenError::MissingCache);
        }
        let manifest = parse_index_manifest(&dir.join("index.bin"))?;
        let index_norm = normalize_absolute(dir).map_err(|e| OpenError::Io(e.to_string()))?;
        let collections_dir = index_norm.join("collections");
        let mut collections = BTreeMap::new();
        for entry in manifest.entries {
            let source_dir = resolve_relative_path(&index_norm, &entry.source_dir_rel);
            let loader = L::decode_config(source_dir.clone(), &entry.loader_meta)
                .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
            if loader.path_order() != entry.path_order {
                return Err(OpenError::SchemaChanged);
            }
            let col_dir = collections_dir.join(&entry.subdir);
            let col = open_collection_with_base(
                Arc::new(loader),
                &entry.settings,
                options,
                &col_dir,
                &source_dir,
                true,
                cache_options,
            )?;
            let col = col
                .with_name(entry.name.as_str())
                .with_path_root(&index_norm);
            assert!(collections.insert(entry.name, col).is_none());
        }
        Ok(Self {
            root: Some(index_norm.into()),
            collections,
            revision: manifest.revision,
        })
    }

    /// Persist all collections and the top-level `index.bin` into `index_dir` with relative paths
    /// and full `fsync` durability. Creates `index_dir` if absent and removes orphaned collection
    /// subdirectories after committing `index.bin`.
    pub fn save(&self, index_dir: impl AsRef<Path>) -> Result<(), Error> {
        let dir = index_dir.as_ref();
        assert!(!dir.as_os_str().is_empty());
        let collections_dir = dir.join("collections");
        fs::create_dir_all(&collections_dir)?;
        let index_norm = normalize_absolute(dir)?;
        let mut subdirs = Vec::with_capacity(self.collections.len());
        let mut live_subdirs = HashSet::with_capacity(self.collections.len());
        let mut lower_seen = HashSet::with_capacity(self.collections.len());
        for (name, col) in &self.collections {
            let subdir = safe_collection_subdir(name);
            assert!(
                lower_seen.insert(subdir.to_ascii_lowercase()),
                "case-insensitive subdir collision for collection {name:?}"
            );
            let col_dir = collections_dir.join(&subdir);
            let _saved_at = col.save_with_base(&col_dir, col.loader().source_dir(), true)?;
            live_subdirs.insert(subdir.clone());
            subdirs.push((name.clone(), subdir));
        }
        sync_dir(&collections_dir)?;
        let index_bytes =
            serialize_index_manifest(&self.collections, &subdirs, self.revision, &index_norm)?;
        write_atomic(&dir.join("index.bin"), &index_bytes)?;
        sync_dir(dir)?;
        cleanup_orphan_subdirs(&collections_dir, &live_subdirs)?;
        assert!(dir.join("index.bin").exists());
        Ok(())
    }

    /// Build a new collection asynchronously and insert it under `name`, replacing any existing
    /// collection with the same name and bumping `revision`.
    pub async fn build_collection(
        &mut self,
        name: impl Into<String>,
        loader: L,
        settings: Settings,
        options: BuildOptions,
    ) -> Result<&mut FileCollection<L>, Error> {
        let name = name.into();
        if name.is_empty() {
            return Err(Error::Reader("collection name must not be empty".into()));
        }
        let mut col = FileCollection::build(loader, settings, options).await?;
        col.path_root = self
            .root
            .clone()
            .or_else(|| Some(col.loader().source_dir().into()));
        self.collections
            .insert(name.clone(), col.with_name(name.as_str()));
        self.revision += 1;
        assert!(self.collections.contains_key(&name));
        Ok(self.collections.get_mut(&name).expect("just inserted"))
    }

    /// Insert a pre-built collection under `name`, bumping `revision` and returning any prior one.
    pub fn insert_collection(
        &mut self,
        name: impl Into<String>,
        collection: FileCollection<L>,
    ) -> Option<FileCollection<L>> {
        let name = name.into();
        assert!(!name.is_empty(), "collection name must not be empty");
        self.revision += 1;
        let mut collection = collection.with_name(name.as_str());
        collection.path_root = self
            .root
            .clone()
            .or(collection.path_root.take())
            .or_else(|| Some(collection.loader().source_dir().into()));
        let prev = self.collections.insert(name, collection);
        assert!(!self.collections.is_empty());
        prev
    }

    /// Remove the named collection from memory (its on-disk subdir is cleaned up on next `save`).
    pub fn remove_collection(&mut self, name: &str) -> Option<FileCollection<L>> {
        let removed = self.collections.remove(name);
        if removed.is_some() {
            self.revision += 1;
        }
        removed
    }

    pub fn collection(&self, name: &str) -> Option<&FileCollection<L>> {
        self.collections.get(name)
    }

    pub fn collection_mut(&mut self, name: &str) -> Option<&mut FileCollection<L>> {
        self.collections.get_mut(name)
    }

    pub fn collections(&self) -> impl Iterator<Item = (&str, &FileCollection<L>)> {
        self.collections.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Set the workspace base for existing and subsequently inserted collections.
    pub fn set_path_root(&mut self, root: impl AsRef<Path>) {
        self.root = Some(super::relpath::metadata_root(root.as_ref()));
        for col in self.collections.values_mut() {
            col.path_root = self.root.clone();
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn len(&self) -> usize {
        self.collections.len()
    }

    pub fn is_empty(&self) -> bool {
        self.collections.is_empty()
    }
}
