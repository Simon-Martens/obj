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
const INDEX_FORMAT_VERSION: u32 = 2;
const INDEX_HEADER_BYTES: usize = 32;
const INDEX_FLAG_PATH_ORDER: u8 = 1 << 0;
const INDEX_FLAG_AUTO_FTS: u8 = 1 << 1;

const _: () = {
    assert!(INDEX_HEADER_BYTES == 32);
    assert!(INDEX_FORMAT_VERSION == 2);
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

/// Internal dense identifier for one loaded collection inside a [`FileIndex`].
/// Never exposed across the public API, which addresses collections strictly by name.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct CollectionId(u32);

/// One named snapshot and whether it can require relation-aware planning.
struct CollectionEntry<L> {
    has_relations: std::sync::OnceLock<bool>,
    name: Arc<str>,
    collection: FileCollection<L>,
}

impl<L> Clone for CollectionEntry<L> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            collection: self.collection.clone(),
            has_relations: self.has_relations.clone(),
        }
    }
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
    by_name: BTreeMap<Arc<str>, CollectionId>,
    entries: Vec<Option<CollectionEntry<L>>>,
    revision: u64,
    open_stats: Option<crate::IndexOpenStats>,
}

impl<L: IndexLoader> Clone for FileIndex<L> {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            by_name: self.by_name.clone(),
            entries: self.entries.clone(),
            revision: self.revision,
            open_stats: self.open_stats,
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
    let mut loader_meta = Vec::new();
    col.loader().encode_config(&mut loader_meta)?;
    encode_index_entry_parts(
        name,
        subdir,
        IndexEntryParts {
            source_dir: col.loader().source_dir(),
            path_order: col.path_order(),
            settings: col.settings(),
            loader_meta: &loader_meta,
        },
        index_norm,
        out,
    )
}

/// Borrowed collection configuration for either kind of index writer.
struct IndexEntryParts<'a> {
    source_dir: &'a Path,
    path_order: bool,
    settings: &'a Settings,
    loader_meta: &'a [u8],
}

fn encode_index_entry_parts(
    name: &str,
    subdir: &str,
    entry: IndexEntryParts<'_>,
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
    let rel = compute_relative_from_normalized(index_norm, entry.source_dir)?;
    let rel_bytes = path_as_bytes(&rel)?;
    push_u32(
        out,
        u32::try_from(rel_bytes.len())
            .map_err(|_| Error::Storage("relative source_dir exceeds u32".into()))?,
    );
    out.extend_from_slice(rel_bytes);
    let mut flags = 0u8;
    if entry.path_order {
        flags |= INDEX_FLAG_PATH_ORDER;
    }
    if entry.settings.auto_fts {
        flags |= INDEX_FLAG_AUTO_FTS;
    }
    out.push(flags);
    encode_settings_fields(&entry.settings.fields, out)?;
    super::persist_codec::encode_fts_indexes(&entry.settings.fts_indexes, out)?;
    super::persist_codec::encode_str(&entry.settings.loader_version, out)?;
    let loader_meta = entry.loader_meta;
    push_u32(
        out,
        u32::try_from(loader_meta.len())
            .map_err(|_| Error::Storage("loader_meta exceeds u32".into()))?,
    );
    out.extend_from_slice(loader_meta);
    Ok(())
}

fn serialize_index_manifest<L: IndexLoader>(
    index: &FileIndex<L>,
    subdirs: &[(CollectionId, String, std::time::SystemTime)],
    revision: u64,
    index_norm: &Path,
) -> Result<Vec<u8>, Error> {
    assert_eq!(index.len(), subdirs.len());
    let mut body = Vec::new();
    for (id, subdir, _) in subdirs {
        let entry = index.entry(*id).expect("live collection id");
        encode_index_entry(
            &entry.name,
            subdir,
            &entry.collection,
            index_norm,
            &mut body,
        )?;
    }
    assemble_index_manifest(body, index.len(), revision)
}

fn assemble_index_manifest(body: Vec<u8>, count: usize, revision: u64) -> Result<Vec<u8>, Error> {
    let checksum = fnv1a_64(&body);
    let count = u32::try_from(count)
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
    let settings = Settings {
        fields,
        auto_fts,
        fts_indexes: super::persist_codec::decode_fts_indexes(cursor)?,
        loader_version: cursor.read_str()?,
    };
    crate::collection::validate_settings(&settings)?;
    let meta_len = cursor.read_u32()? as usize;
    let loader_meta = cursor.read_bytes(meta_len)?.to_vec();
    assert!(!name.is_empty() && !subdir.is_empty());
    Ok(IndexEntryMeta {
        name,
        subdir,
        source_dir_rel,
        path_order,
        settings,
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
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct RelationEdge {
    pub source: String,
    pub path: crate::Path,
    pub target: String,
    pub target_loaded: bool,
}

/// Pending metadata for one staged collection inside a [`FileIndexCacheBuilder`].
struct StagedIndexEntry<L> {
    loader: Arc<L>,
    name: String,
    subdir: String,
    source_dir: PathBuf,
    path_order: bool,
    settings: Settings,
    loader_meta: Vec<u8>,
    staged: super::persist::StagedCollectionCache,
}

/// Scoped multi-collection streaming cache builder.
///
/// Each collection is built directly into a private staging directory and its build state is
/// dropped immediately. Dropping the builder before promotion removes all staged collections.
/// Promotion replaces the individual collection manifests before committing `index.bin`.
pub struct FileIndexCacheBuilder<L: IndexLoader> {
    index_dir: PathBuf,
    index_norm: PathBuf,
    collections_dir: PathBuf,
    writer: Option<fs::File>,
    created_index_dir: bool,
    created_collections_dir: bool,
    options: BuildOptions,
    cache_options: CacheOptions,
    cancel: crate::CancelToken,
    entries: Vec<StagedIndexEntry<L>>,
    seen_names: HashSet<String>,
    seen_subdirs_lower: HashSet<String>,
    finished: bool,
}

impl<L: IndexLoader> FileIndex<L> {
    /// Start a scoped streaming build of a multi-collection index.
    pub fn cache_builder(
        index_dir: impl AsRef<Path>,
        options: BuildOptions,
        cache_options: CacheOptions,
        cancel: &crate::CancelToken,
    ) -> Result<FileIndexCacheBuilder<L>, Error> {
        cancel.check()?;
        let dir = index_dir.as_ref();
        if dir.as_os_str().is_empty() {
            return Err(Error::Storage("empty index directory".into()));
        }
        options.resolve_segment_records()?;
        options.resolve_segment_bytes()?;
        let index_norm = normalize_absolute(dir)?;
        let collections_dir = dir.join("collections");
        Ok(FileIndexCacheBuilder {
            index_dir: dir.to_owned(),
            index_norm,
            writer: None,
            created_index_dir: !dir.exists(),
            created_collections_dir: !collections_dir.exists(),
            collections_dir,
            options,
            cache_options,
            cancel: cancel.clone(),
            entries: Vec::new(),
            seen_names: HashSet::new(),
            seen_subdirs_lower: HashSet::new(),
            finished: false,
        })
    }
}

impl<L: IndexLoader> FileIndexCacheBuilder<L> {
    fn acquire_writer(&mut self) -> Result<(), Error> {
        if self.writer.is_none() {
            fs::create_dir_all(&self.index_dir)?;
            let writer = super::persist_codec::cache_writer(&self.index_dir).inspect_err(|_| {
                if self.created_index_dir {
                    let _ = fs::remove_dir(&self.index_dir);
                }
            })?;
            self.writer = Some(writer);
        }
        Ok(())
    }

    /// Stage one named collection and release its ingestion state.
    pub async fn add_collection(
        &mut self,
        name: impl Into<String>,
        loader: L,
        settings: Settings,
    ) -> Result<(), Error> {
        self.cancel.check()?;
        let name = name.into();
        if name.is_empty() || self.seen_names.contains(&name) {
            return Err(Error::Reader("empty or duplicate collection name".into()));
        }
        let subdir = safe_collection_subdir(&name);
        let lower = subdir.to_ascii_lowercase();
        if self.seen_subdirs_lower.contains(&lower) {
            return Err(Error::Storage("collection subdirectory collision".into()));
        }
        let source_dir = loader.source_dir().to_owned();
        let path_order = loader.path_order();
        let mut loader_meta = Vec::new();
        loader.encode_config(&mut loader_meta)?;
        self.acquire_writer()?;
        let loader = Arc::new(loader);
        let staged = super::persist::stage_collection_to_cache(
            loader.clone(),
            settings.clone(),
            self.options,
            &self.collections_dir.join(&subdir),
            &source_dir,
            true,
            &self.cancel,
        )
        .await?;
        self.seen_names.insert(name.clone());
        self.seen_subdirs_lower.insert(lower);
        self.entries.push(StagedIndexEntry {
            loader,
            name,
            subdir,
            source_dir,
            path_order,
            settings,
            loader_meta,
            staged,
        });
        Ok(())
    }

    /// Promote staged segments and metadata, commit index.bin, then reopen the index.
    pub fn finish(mut self) -> Result<FileIndex<L>, Error> {
        self.cancel.check()?;
        self.acquire_writer()?;
        self.entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        let bytes = self.serialize_staged_index_manifest()?;
        fs::create_dir_all(&self.collections_dir)?;
        for entry in &self.entries {
            entry.staged.promote_segments()?;
        }
        for entry in &self.entries {
            entry.staged.promote_metadata_and_cleanup()?;
        }
        sync_dir(&self.collections_dir)?;
        write_atomic(&self.index_dir.join("index.bin"), &bytes)?;
        sync_dir(&self.index_dir)?;
        let live = self.entries.iter().map(|e| e.subdir.clone()).collect();
        cleanup_orphan_subdirs(&self.collections_dir, &live)?;
        self.finished = true;
        let mut index = FileIndex {
            root: Some(self.index_norm.clone().into()),
            by_name: BTreeMap::new(),
            entries: Vec::with_capacity(self.entries.len()),
            revision: self.entries.len() as u64,
            open_stats: None,
        };
        for entry in self.entries.drain(..) {
            let mut collection = open_collection_with_base(
                entry.loader,
                &entry.settings,
                self.options,
                &self.collections_dir.join(entry.subdir),
                &entry.source_dir,
                true,
                self.cache_options,
            )
            .map_err(|e| Error::Storage(e.to_string()))?;
            if let Some(mut stats) = entry.staged.build_stats {
                stats.cache_bytes_mapped =
                    collection.build_stats.map_or(0, |s| s.cache_bytes_mapped);
                collection.build_stats = Some(stats);
            }
            let name: Arc<str> = entry.name.into();
            let collection = collection
                .with_name(name.clone())
                .with_path_root(&self.index_norm);
            let (_, previous) = index.insert_entry(name, collection);
            assert!(previous.is_none());
        }
        Ok(index)
    }

    fn serialize_staged_index_manifest(&self) -> Result<Vec<u8>, Error> {
        let mut body = Vec::new();
        for entry in &self.entries {
            encode_index_entry_parts(
                &entry.name,
                &entry.subdir,
                IndexEntryParts {
                    source_dir: &entry.source_dir,
                    path_order: entry.path_order,
                    settings: &entry.settings,
                    loader_meta: &entry.loader_meta,
                },
                &self.index_norm,
                &mut body,
            )?;
        }
        assemble_index_manifest(body, self.entries.len(), self.entries.len() as u64)
    }
}

impl<L: IndexLoader> Drop for FileIndexCacheBuilder<L> {
    fn drop(&mut self) {
        if !self.finished && self.writer.is_some() {
            self.entries.clear();
            if self.created_collections_dir {
                let _ = fs::remove_dir(&self.collections_dir);
            }
            self.writer.take();
            if self.created_index_dir {
                let _ = fs::remove_dir(&self.index_dir);
            }
        }
    }
}

impl<L: IndexLoader> FileIndex<L> {
    fn entry(&self, id: CollectionId) -> Option<&CollectionEntry<L>> {
        self.entries.get(id.0 as usize).and_then(Option::as_ref)
    }

    fn insert_entry(
        &mut self,
        name: Arc<str>,
        collection: FileCollection<L>,
    ) -> (CollectionId, Option<FileCollection<L>>) {
        assert!(!name.is_empty(), "collection name must not be empty");
        if let Some(&id) = self.by_name.get(name.as_ref()) {
            let slot = self.entries[id.0 as usize]
                .as_mut()
                .expect("mapped collection id is occupied");
            slot.has_relations.take();
            let prev = std::mem::replace(&mut slot.collection, collection);
            return (id, Some(prev));
        }
        let id = if let Some(free) = self.entries.iter().position(Option::is_none) {
            CollectionId(u32::try_from(free).expect("collection count fits u32"))
        } else {
            let next = u32::try_from(self.entries.len()).expect("collection count fits u32");
            self.entries.push(None);
            CollectionId(next)
        };
        self.entries[id.0 as usize] = Some(CollectionEntry {
            has_relations: Default::default(),
            name: name.clone(),
            collection,
        });
        assert!(self.by_name.insert(name, id).is_none());
        debug_assert_eq!(
            self.by_name.len(),
            self.entries.iter().filter(|e| e.is_some()).count()
        );
        (id, None)
    }

    /// Resolve a collection name to its internal dense [`CollectionId`].
    pub(crate) fn collection_id(&self, name: &str) -> Option<CollectionId> {
        self.by_name.get(name).copied()
    }

    /// Borrow a collection by its internal [`CollectionId`] in O(1).
    pub(crate) fn collection_by_id(&self, id: CollectionId) -> Option<&FileCollection<L>> {
        self.entry(id).map(|e| &e.collection)
    }

    /// Resolve an internal [`CollectionId`] back to its collection name in O(1).
    #[allow(dead_code)] // Consumed by the next cross-collection planner and unit tests.
    pub(crate) fn collection_name(&self, id: CollectionId) -> Option<&str> {
        self.entry(id).map(|e| e.name.as_ref())
    }

    /// Enumerate relation edges against the current set of loaded collections.
    pub fn relations(&self) -> Vec<RelationEdge> {
        let mut edges = Vec::new();
        for (source, collection) in self.collections() {
            for (path, names) in collection.relations() {
                for target in names {
                    edges.push(RelationEdge {
                        source: source.to_owned(),
                        path: path.clone(),
                        target: target.clone(),
                        target_loaded: self.collection_id(target).is_some(),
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
            by_name: BTreeMap::new(),
            entries: Vec::new(),
            revision: 0,
            open_stats: None,
        }
    }

    /// Synchronously open a persisted multi-collection index from `index_dir` via zero-copy `mmap`.
    /// Never auto-refreshes, never auto-compacts, and never silently rebuilds on error.
    pub fn open(
        index_dir: impl AsRef<Path>,
        options: BuildOptions,
        cache_options: CacheOptions,
    ) -> Result<Self, OpenError> {
        Self::open_with(index_dir, options, cache_options, |_, loader, _| Ok(loader))
    }

    /// Reattach runtime extractors or set the expected loader version before mapping each collection.
    pub fn open_with(
        index_dir: impl AsRef<Path>,
        options: BuildOptions,
        cache_options: CacheOptions,
        mut configure: impl FnMut(&str, L, &mut Settings) -> Result<L, Error>,
    ) -> Result<Self, OpenError> {
        let started = std::time::Instant::now();
        let dir = index_dir.as_ref();
        if dir.as_os_str().is_empty() {
            return Err(OpenError::MissingCache);
        }
        let manifest = parse_index_manifest(&dir.join("index.bin"))?;
        let index_norm = normalize_absolute(dir).map_err(|e| OpenError::Io(e.to_string()))?;
        let collections_dir = index_norm.join("collections");
        let mut index = Self {
            root: Some(index_norm.clone().into()),
            by_name: BTreeMap::new(),
            entries: Vec::with_capacity(manifest.entries.len()),
            revision: manifest.revision,
            open_stats: None,
        };
        for entry in manifest.entries {
            let source_dir = resolve_relative_path(&index_norm, &entry.source_dir_rel);
            let loader = L::decode_config(source_dir.clone(), &entry.loader_meta)
                .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
            let mut settings = entry.settings;
            let loader = configure(&entry.name, loader, &mut settings)
                .map_err(|e| OpenError::InvalidSettings(e.to_string()))?;
            loader.reconcile_reopen_settings(&mut settings);
            if loader.path_order() != entry.path_order {
                return Err(OpenError::SchemaChanged);
            }
            let col_dir = collections_dir.join(&entry.subdir);
            let col = open_collection_with_base(
                Arc::new(loader),
                &settings,
                options,
                &col_dir,
                &source_dir,
                true,
                cache_options,
            )?;
            let name: Arc<str> = entry.name.into();
            let col = col.with_name(name.clone()).with_path_root(&index_norm);
            let (_, prev) = index.insert_entry(name, col);
            assert!(prev.is_none());
        }
        index.open_stats = Some(crate::IndexOpenStats {
            total_ns: started.elapsed().as_nanos(),
            collections_loaded: u32::try_from(index.len()).expect("collection count fits u32"),
        });
        Ok(index)
    }

    /// Persist all collections and the top-level `index.bin` into `index_dir` with relative paths
    /// and full `fsync` durability. Creates `index_dir` if absent and removes orphaned collection
    /// subdirectories after committing `index.bin`. Collections using mmap switch to their
    /// saved backing together, after every reopen succeeds. On Windows, re-saving into a directory
    /// with active memory-mapped manifests requires `use_mmap: false` or dropping mapped views.
    pub fn save(&mut self, index_dir: impl AsRef<Path>) -> Result<(), Error> {
        let dir = index_dir.as_ref();
        if dir.as_os_str().is_empty() {
            return Err(Error::Storage("empty index directory".into()));
        }
        let collections_dir = dir.join("collections");
        fs::create_dir_all(dir)?;
        let _writer = super::persist_codec::cache_writer(dir)?;
        fs::create_dir_all(&collections_dir)?;
        let index_norm = normalize_absolute(dir)?;
        let mut saved = Vec::with_capacity(self.len());
        let mut live_subdirs = HashSet::with_capacity(self.len());
        let mut lower_seen = HashSet::with_capacity(self.len());
        for (name, &id) in &self.by_name {
            let col = self.collection_by_id(id).expect("live collection id");
            let subdir = safe_collection_subdir(name);
            assert!(
                lower_seen.insert(subdir.to_ascii_lowercase()),
                "case-insensitive subdir collision for collection {name:?}"
            );
            let col_dir = collections_dir.join(&subdir);
            let saved_at = col.save_with_base(&col_dir, col.loader().source_dir(), true)?;
            live_subdirs.insert(subdir.clone());
            saved.push((id, subdir, saved_at));
        }
        sync_dir(&collections_dir)?;
        let index_bytes = serialize_index_manifest(self, &saved, self.revision, &index_norm)?;
        write_atomic(&dir.join("index.bin"), &index_bytes)?;
        sync_dir(dir)?;
        cleanup_orphan_subdirs(&collections_dir, &live_subdirs)?;
        self.remap_saved_collections(&collections_dir, &saved)?;
        assert!(dir.join("index.bin").exists());
        Ok(())
    }

    fn remap_saved_collections(
        &mut self,
        collections_dir: &Path,
        saved: &[(CollectionId, String, std::time::SystemTime)],
    ) -> Result<(), Error> {
        assert_eq!(saved.len(), self.len());
        assert!(collections_dir.is_dir());
        let mut remapped = Vec::with_capacity(saved.len());
        let mut heap_saved_at = Vec::new();
        for (id, subdir, saved_at) in saved {
            let col = self.collection_by_id(*id).expect("live collection id");
            if col.cache_options().use_mmap {
                let col_dir = collections_dir.join(subdir);
                let reopened = col.reopen_saved(&col_dir, col.loader().source_dir(), true)?;
                remapped.push((*id, reopened));
            } else {
                heap_saved_at.push((*id, *saved_at));
            }
        }
        // Commit all in-memory swaps only after every collection reopened cleanly.
        for (id, reopened) in remapped {
            let entry = self.entries[id.0 as usize]
                .as_mut()
                .expect("live collection id");
            entry.collection = reopened;
        }
        for (id, saved_at) in heap_saved_at {
            let entry = self.entries[id.0 as usize]
                .as_mut()
                .expect("live collection id");
            Arc::make_mut(&mut entry.collection.catalog).saved_at = Some(saved_at);
        }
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
        let name: Arc<str> = name.into().into();
        if name.is_empty() {
            return Err(Error::Reader("collection name must not be empty".into()));
        }
        let mut col = FileCollection::build(loader, settings, options).await?;
        col.path_root = self
            .root
            .clone()
            .or_else(|| Some(col.loader().source_dir().into()));
        let col = col.with_name(name.clone());
        let (id, _) = self.insert_entry(name, col);
        self.revision += 1;
        Ok(&mut self.entries[id.0 as usize]
            .as_mut()
            .expect("just inserted")
            .collection)
    }

    /// Insert a pre-built collection under `name`, bumping `revision` and returning any prior one.
    pub fn insert_collection(
        &mut self,
        name: impl Into<String>,
        collection: FileCollection<L>,
    ) -> Option<FileCollection<L>> {
        let name: Arc<str> = name.into().into();
        assert!(!name.is_empty(), "collection name must not be empty");
        self.revision += 1;
        let mut collection = collection.with_name(name.clone());
        collection.path_root = self
            .root
            .clone()
            .or(collection.path_root.take())
            .or_else(|| Some(collection.loader().source_dir().into()));
        let (_, prev) = self.insert_entry(name, collection);
        assert!(!self.is_empty());
        prev
    }

    /// Remove the named collection from memory (its on-disk subdir is cleaned up on next `save`).
    pub fn remove_collection(&mut self, name: &str) -> Option<FileCollection<L>> {
        let id = self.by_name.remove(name)?;
        let entry = self.entries[id.0 as usize]
            .take()
            .expect("mapped collection id is occupied");
        self.revision += 1;
        debug_assert_eq!(
            self.by_name.len(),
            self.entries.iter().filter(|e| e.is_some()).count()
        );
        Some(entry.collection)
    }

    pub(crate) fn query_source(&self, name: &str) -> Result<(&FileCollection<L>, bool), Error> {
        let entry = self
            .collection_id(name)
            .and_then(|id| self.entry(id))
            .ok_or(Error::InvalidPredicate("collection is not loaded"))?;
        let related = *entry
            .has_relations
            .get_or_init(|| entry.collection.relations().next().is_some());
        Ok((&entry.collection, related))
    }

    pub fn collection(&self, name: &str) -> Option<&FileCollection<L>> {
        self.collection_id(name)
            .and_then(|id| self.collection_by_id(id))
    }

    pub fn collection_mut(&mut self, name: &str) -> Option<&mut FileCollection<L>> {
        let id = self.collection_id(name)?;
        self.entries[id.0 as usize].as_mut().map(|e| {
            e.has_relations.take();
            &mut e.collection
        })
    }

    /// Aggregate each selected collection's live tag counts, ordered by frequency and name.
    pub fn tag_counts_sync(&self, collections: Option<&[&str]>) -> Vec<(String, u64)> {
        let mut counts = std::collections::BTreeMap::new();
        for (name, collection) in self.collections() {
            if collections.is_some_and(|selected| !selected.contains(&name)) {
                continue;
            }
            for (tag, count) in collection.tag_counts_sync() {
                *counts.entry(tag).or_insert(0u64) += count;
            }
        }
        let mut counts: Vec<_> = counts.into_iter().collect();
        counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        counts
    }

    pub fn collections(&self) -> impl Iterator<Item = (&str, &FileCollection<L>)> {
        self.by_name.iter().map(|(name, &id)| {
            (
                name.as_ref(),
                self.collection_by_id(id).expect("live collection id"),
            )
        })
    }

    /// Set the workspace base for existing and subsequently inserted collections.
    pub fn set_path_root(&mut self, root: impl AsRef<Path>) {
        self.root = Some(super::relpath::metadata_root(root.as_ref()));
        for entry in self.entries.iter_mut().flatten() {
            entry.collection.path_root = self.root.clone();
        }
    }

    /// Explicit path root override set via [`Self::set_path_root`] or cache open.
    pub fn path_root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Summary timing captured when this index was opened from cache.
    pub fn open_stats(&self) -> Option<crate::IndexOpenStats> {
        self.open_stats
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn len(&self) -> usize {
        self.by_name.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }
}
