//! JSON file loader ([`JsonLoader`]) and multi-collection index alias ([`JsonIndex`]) for
//! `obj-core`.
//!
//! `obj-loader-json` indexes directories of JSON documents (one JSON value per regular file) into
//! [`obj_core::FileCollection`] or multi-collection [`JsonIndex`] (`obj_core::FileIndex<JsonLoader>`)
//! stores. Parsing is backed by reusable per-worker scratch buffers ([`JsonScratch`]) so files are
//! read and parsed once per worker without constructing an intermediate DOM.
//!
//! # Discovery & Record Identifiers
//!
//! - [`JsonLoader::new`] scans immediate regular files matching `.json` (case-sensitive).
//! - Enable subdirectories with [`JsonLoader::recursive`] (symlinks are skipped) and customize
//!   suffixes with [`JsonLoader::extensions`] (accepting `"json"`, `".json"`, or `"*.json"`).
//! - Logical input order is deterministic path order (`path_order() == true`).
//! - Each file's record ID is its UTF-8 path relative to the loader's root directory with the
//!   final extension removed. Files sharing a stem across different accepted extensions keep the
//!   same ID and are indexed as separate records.
//!
//! # Indexing, Typed Fields, and Relations
//!
//! Configure schema directly on the loader with fluent helpers:
//! - [`JsonLoader::index_field`] / [`JsonLoader::index_fields`] — index paths for `O(log N)`
//!   equality, range scans, facets, and zero-scan sorting.
//! - [`JsonLoader::index_typed_field`] / [`JsonLoader::with_field_type`] — parse JSON strings at
//!   a path into native [`obj_core::FieldType`] scalars (`Date`, `Time`, `Datetime`, `Ip`, `Id`).
//! - [`JsonLoader::index_relation`] / [`JsonLoader::with_relation`] — declare foreign-key
//!   references to another named collection inside a [`JsonIndex`].
//! - [`JsonLoader::auto_fts`] — toggle automatic whole-record bigram FTS indexing (on by default).
//!
//! ```no_run
//! use obj_core::{BuildOptions, FieldType, Query};
//! use obj_loader_json::JsonLoader;
//!
//! # async fn run() -> Result<(), obj_core::Error> {
//! let collection = JsonLoader::new("records")?
//!     .recursive(true)
//!     .extensions(["json", "*.record"])?
//!     .index_field("year")?
//!     .index_typed_field("published", FieldType::Date)?
//!     .build(BuildOptions::default())
//!     .await?;
//!
//! let page = collection
//!     .query(Query::parse(r#"published >= 2024-01-01 && "Faust""#)?)
//!     .collect()
//!     .await?;
//! println!("matched {} records", page.summary.total);
//! # Ok(())
//! # }
//! ```
//!
//! # Custom Named FTS Indexes & Cache Versioning
//!
//! Register up to [`obj_core::FTS_INDEXES_MAX`] custom named bigram FTS indexes with
//! [`JsonLoader::custom_fts`]. Extractors receive the already-parsed `&dyn Record` (zero
//! re-parsing) and a reusable [`obj_core::FtsSink`] (zero per-record heap allocation).
//!
//! Because Rust closures cannot be serialized into on-disk caches:
//! 1. Set [`JsonLoader::loader_version`] whenever your extraction or normalization logic changes
//!    so reopening a stale cache fails fast with [`obj_core::OpenError::SchemaChanged`].
//! 2. When reopening a single collection via [`JsonLoader::open`], register the same `custom_fts`
//!    extractors on the loader first.
//! 3. When reopening a multi-collection [`JsonIndex`], use [`JsonIndex::open_with`] to reattach
//!    extractors and set the expected `loader_version` per collection.
//!
//! ```no_run
//! use obj_core::{
//!     BuildOptions, CacheOptions, CancelToken, Event, Path, Query, Record,
//! };
//! use obj_loader_json::{JsonIndex, JsonLoader};
//! use std::fmt::Write;
//!
//! fn extract_digits(record: &dyn Record, sink: &mut obj_core::FtsSink<'_>) -> Result<(), obj_core::Error> {
//!     Path::field("phone").visit(record, |field| {
//!         field.read(&mut |event| {
//!             if let Event::Text(text) = event {
//!                 let buf = sink.buffer();
//!                 for ch in text.chars().filter(char::is_ascii_digit) {
//!                     let _ = write!(buf, "{ch}");
//!                 }
//!                 return sink.emit_buffer();
//!             }
//!             Ok(std::ops::ControlFlow::Continue(()))
//!         })
//!     })
//! }
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! // Build a persistent multi-collection cache:
//! let mut builder = JsonIndex::cache_builder(
//!     "cache",
//!     BuildOptions::default(),
//!     CacheOptions::default(),
//!     &CancelToken::none(),
//! )?;
//! JsonLoader::new("contacts")?
//!     .loader_version("contacts-v1")
//!     .custom_fts("digits", extract_digits)?
//!     .build_into_cache(&mut builder, "contacts")
//!     .await?;
//! let _built = builder.finish()?;
//!
//! // Reopen via zero-copy mmap, reattaching the runtime extractor and checking loader_version:
//! let reopened = JsonIndex::open_with(
//!     "cache",
//!     BuildOptions::default(),
//!     CacheOptions::default(),
//!     |name, loader, _settings| match name {
//!         "contacts" => loader
//!             .loader_version("contacts-v1")
//!             .custom_fts("digits", extract_digits),
//!         _ => Ok(loader),
//!     },
//! )?;
//! let page = reopened
//!     .query("contacts", Query::parse(r#"digits:"555010""#)?)
//!     .collect()
//!     .await?;
//! println!("matched {} contacts", page.summary.total);
//! # Ok(())
//! # }
//! ```
mod discovery;
mod index;
mod layout;
mod record;
mod scan;
mod spans;
mod types;

pub use index::JsonIndex;

use obj_core::{
    BuildOptions, Error, FieldType, FileCollection, FileLoader, Path as FieldPath, Record,
    Settings,
    ingestion::{DiscoveredFile, FileInput, ScanQuery, ScanResult},
};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    ffi::OsString,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

type CustomFtsExtractor =
    dyn Fn(&dyn Record, &mut obj_core::FtsSink<'_>) -> Result<(), Error> + Send + Sync;

type Extractors = BTreeMap<String, Arc<CustomFtsExtractor>>;

/// JSON directory loader implementing [`obj_core::FileLoader`] and [`obj_core::IndexLoader`].
///
/// Each matching regular file supplies one record in deterministic relative-path order.
/// Its record ID is its UTF-8 relative path with the final extension removed (files sharing a stem
/// with different accepted extensions share an ID and are indexed as separate records).
///
/// Configure discovery, indexed fields, semantic [`FieldType`]s, cross-collection relations,
/// custom named FTS extractors ([`Self::custom_fts`]), and cache invalidation version
/// ([`Self::loader_version`]) via builder methods, then build or open a [`FileCollection`] or
/// [`JsonIndex`].
pub struct JsonLoader {
    custom_fts: Option<Arc<Extractors>>,
    loader_version_set: bool,
    settings: Settings,
    relations: BTreeMap<FieldPath, String>,
    field_types: BTreeMap<FieldPath, FieldType>,
    types: Option<Arc<types::TypeTrie>>,
    directory: PathBuf,
    recursive: bool,
    extensions: Vec<OsString>,
}

impl JsonLoader {
    /// Set the loader version string persisted in the index manifest for cache invalidation.
    pub fn loader_version(mut self, version: impl Into<String>) -> Self {
        self.loader_version_set = true;
        self.settings = self.settings.loader_version(version);
        self
    }

    /// Register a custom FTS extractor under `name` AND add `name` to `self.settings.fts_indexes`.
    ///
    /// The callback receives the already-parsed `&dyn Record` (zero re-parsing) and a reusable
    /// `FtsSink` (zero per-record heap allocations).
    pub fn custom_fts(
        mut self,
        name: impl Into<String>,
        extractor: impl Fn(&dyn Record, &mut obj_core::FtsSink<'_>) -> Result<(), Error>
        + Send
        + Sync
        + 'static,
    ) -> Result<Self, Error> {
        let name = name.into();
        if !obj_core::is_valid_fts_index_name(&name) {
            return Err(Error::InvalidFtsIndex(name));
        }
        let map = Arc::make_mut(self.custom_fts.get_or_insert_with(Default::default));
        if map.contains_key(&name) {
            return Err(Error::DuplicateFtsIndex(name));
        }
        if map.len() >= obj_core::FTS_INDEXES_MAX {
            return Err(Error::InvalidFtsIndex(format!(
                "cannot declare more than {} custom FTS indexes",
                obj_core::FTS_INDEXES_MAX
            )));
        }
        map.insert(name.clone(), Arc::new(extractor));
        self.settings = self.settings.fts_index(name);
        Ok(self)
    }

    fn wrapped<'a, R>(&'a self, inner: &'a R) -> JsonRecord<'a, R> {
        JsonRecord {
            inner,
            custom_fts: self.custom_fts.as_deref(),
        }
    }

    /// Replace the collection index settings carried by this loader while preserving any
    /// already-registered custom FTS extractor names in `settings.fts_indexes`.
    pub fn settings(mut self, mut settings: Settings) -> Self {
        if let Some(map) = &self.custom_fts {
            for name in map.keys() {
                settings = settings.fts_index(name.clone());
            }
        }
        self.loader_version_set = !settings.loader_version.is_empty();
        self.settings = settings;
        self
    }

    /// Borrow the collection index settings carried by this loader.
    ///
    /// Loaders decoded from a persisted [`JsonIndex`] carry default settings; inspect
    /// [`FileCollection::settings`] for the active settings of a built or reopened collection.
    pub fn configured_settings(&self) -> &Settings {
        &self.settings
    }

    /// Enable or disable whole-record automatic FTS indexing on this loader's settings.
    pub fn auto_fts(mut self, enabled: bool) -> Self {
        self.settings.auto_fts = enabled;
        self
    }

    /// Parse `path` and add it to the indexed field list (deduplicated).
    pub fn index_field(mut self, path: &str) -> Result<Self, Error> {
        self.settings = self.settings.parse_field(path)?;
        Ok(self)
    }

    /// Parse and add multiple field paths to the indexed field list.
    pub fn index_fields<I, S>(mut self, paths: I) -> Result<Self, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.settings = self.settings.parse_fields(paths)?;
        Ok(self)
    }

    /// Declare a semantic field type on `path` AND index `path` in one call.
    pub fn index_typed_field(self, path: &str, ty: FieldType) -> Result<Self, Error> {
        let parsed = FieldPath::parse(path)?;
        let loader = self.with_field_type(parsed.clone(), ty)?;
        Ok(loader.add_indexed_path(parsed))
    }

    /// Declare `path` as an identifier field (`FieldType::Id`) AND index it in one call.
    pub fn index_id_field(self, path: &str) -> Result<Self, Error> {
        self.index_typed_field(path, FieldType::Id)
    }

    /// Declare `path` as a relation to `target` AND index `path` in one call.
    pub fn index_relation(self, path: &str, target: impl Into<String>) -> Result<Self, Error> {
        let target = target.into();
        if target.is_empty() {
            return Err(Error::InvalidPredicate("relation target cannot be empty"));
        }
        let parsed = FieldPath::parse(path)?;
        let loader = self.with_relation(parsed.clone(), Some(target))?;
        Ok(loader.add_indexed_path(parsed))
    }

    fn add_indexed_path(mut self, path: FieldPath) -> Self {
        self.settings = self.settings.field(path);
        self
    }

    /// Build a persisted [`FileCollection`] by streaming sealed segments directly to `cache_dir`.
    pub async fn build_to_cache(
        self,
        options: BuildOptions,
        cache_dir: impl AsRef<Path>,
        cache_options: obj_core::CacheOptions,
        cancel: &obj_core::CancelToken,
    ) -> Result<FileCollection<Self>, Error> {
        let settings = self.settings.clone();
        FileCollection::build_to_cache(self, settings, options, cache_dir, cache_options, cancel)
            .await
    }

    /// Build this loader as a named collection inside a [`obj_core::FileIndexCacheBuilder`].
    pub async fn build_into_cache(
        self,
        builder: &mut obj_core::FileIndexCacheBuilder<Self>,
        name: impl Into<String>,
    ) -> Result<(), Error> {
        let settings = self.settings.clone();
        builder.add_collection(name, self, settings).await
    }

    /// Build a [`FileCollection`] using the `Settings` configured on this loader.
    pub async fn build(self, options: BuildOptions) -> Result<FileCollection<Self>, Error> {
        let settings = self.settings.clone();
        FileCollection::build(self, settings, options).await
    }

    /// Open a persisted [`FileCollection`] cache using the `Settings` configured on this loader.
    pub fn open(
        self,
        options: BuildOptions,
        cache_dir: impl AsRef<Path>,
        cache_options: obj_core::CacheOptions,
    ) -> Result<FileCollection<Self>, obj_core::OpenError> {
        let settings = self.settings.clone();
        FileCollection::open(self, settings, options, cache_dir, cache_options)
    }

    /// Build this loader as a named collection inside `index` using its configured `Settings`.
    pub async fn build_into(
        self,
        index: &mut JsonIndex,
        name: impl Into<String>,
        options: BuildOptions,
    ) -> Result<(), Error> {
        let settings = self.settings.clone();
        index
            .build_collection(name, self, settings, options)
            .await?;
        Ok(())
    }

    /// Discover immediate children with the case-sensitive extension `.json`.
    pub fn new(directory: impl AsRef<Path>) -> Result<Self, Error> {
        let directory = normalize_lexical(&std::path::absolute(directory)?);
        assert!(directory.is_absolute());
        Ok(Self {
            settings: Settings::default(),
            custom_fts: None,
            loader_version_set: false,
            directory,
            field_types: BTreeMap::new(),
            relations: BTreeMap::new(),
            types: None,
            recursive: false,
            extensions: vec!["json".into()],
        })
    }

    /// Configure one JSON string path to emit native values when its spelling parses.
    pub fn with_field_type(mut self, path: FieldPath, ty: FieldType) -> Result<Self, Error> {
        if ty != FieldType::Auto && self.relations.contains_key(&path) {
            return Err(Error::Reader(format!(
                "path {path:?} has both a field type and relation"
            )));
        }
        self.field_types.insert(path, ty);
        self.types = types::TypeTrie::compile(&self.field_types, &self.relations).map(Arc::new);
        Ok(self)
    }

    /// Replace all typed paths. Wildcard array steps apply to immediate array elements.
    pub fn field_types(mut self, types: BTreeMap<FieldPath, FieldType>) -> Result<Self, Error> {
        for (path, ty) in &types {
            if *ty != FieldType::Auto && self.relations.contains_key(path) {
                return Err(Error::Reader(format!(
                    "path {path:?} has both a field type and relation"
                )));
            }
        }
        self.types = types::TypeTrie::compile(&types, &self.relations).map(Arc::new);
        self.field_types = types;
        Ok(self)
    }

    /// Declare an identifier posting on a JSON string path.
    pub fn with_id_field(self, path: FieldPath) -> Result<Self, Error> {
        self.with_field_type(path, FieldType::Id)
    }

    /// Declare the collection referenced by a JSON string, or remove the declaration.
    pub fn with_relation(
        mut self,
        path: FieldPath,
        target: Option<impl Into<String>>,
    ) -> Result<Self, Error> {
        let mut relations = std::mem::take(&mut self.relations);
        match target.map(Into::into).filter(|s| !s.is_empty()) {
            Some(target) => {
                relations.insert(path, target);
            }
            None => {
                relations.remove(&path);
            }
        }
        self.relations(relations)
    }

    /// Replace all relation declarations, validating conflicts before compiling their routes.
    pub fn relations(mut self, mut relations: BTreeMap<FieldPath, String>) -> Result<Self, Error> {
        relations.retain(|_, name| !name.is_empty());
        for path in relations.keys() {
            if self
                .field_types
                .get(path)
                .is_some_and(|ty| *ty != FieldType::Auto)
            {
                return Err(Error::Reader(format!(
                    "path {path:?} has both a field type and relation"
                )));
            }
        }
        self.types = types::TypeTrie::compile(&self.field_types, &relations).map(Arc::new);
        self.relations = relations;
        Ok(self)
    }

    /// Borrow the relation declarations configured on this loader (`field_path -> target_collection`).
    pub fn configured_relations(&self) -> &BTreeMap<FieldPath, String> {
        &self.relations
    }

    /// Borrow the semantic [`FieldType`] declarations configured on this loader (`field_path -> type`).
    pub fn configured_field_types(&self) -> &BTreeMap<FieldPath, FieldType> {
        &self.field_types
    }

    /// Include matching files in subdirectories. Discovery skips symlink entries.
    pub fn recursive(mut self, recursive: bool) -> Self {
        self.recursive = recursive;
        self
    }

    /// Replace the extension list. Accepts suffixes written as `json`, `.json`, or `*.json`.
    pub fn extensions(
        mut self,
        extensions: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Result<Self, Error> {
        self.extensions.clear();
        for extension in extensions {
            let extension = extension.as_ref();
            let suffix = extension
                .strip_prefix("*.")
                .or_else(|| extension.strip_prefix('.'))
                .unwrap_or(extension);
            if suffix.is_empty() || suffix.contains(['.', '*', '?', '/', '\\']) {
                return Err(Error::Reader(format!(
                    "invalid file extension {extension:?}"
                )));
            }
            self.extensions.push(suffix.into());
        }
        Ok(self)
    }

    /// Apply the schema's indexed paths and whole-record FTS setting on the current Tokio runtime.
    pub async fn load(
        self,
        schema: Settings,
        options: BuildOptions,
    ) -> Result<FileCollection<Self>, Error> {
        FileCollection::build(self, schema, options).await
    }

    /// Start ingesting and inspect file metadata, failures, or revision-pinned search results.
    ///
    /// ```no_run
    /// use obj_core::{BuildOptions, Error, Settings, ingestion::BuildState};
    /// use obj_loader_json::JsonLoader;
    /// # async fn show() -> Result<(), Error> {
    /// let session = JsonLoader::new("records")?.start(Settings::default(),
    /// BuildOptions::default())?;
    /// let mut updates = session.subscribe();
    /// let mut revision = 0;
    /// loop {
    ///     let changes = session.changes_since(revision);
    ///     revision = changes.revision;
    ///     for file in changes.files {
    ///         // Update the GUI row keyed by file.handle.
    ///         println!("{} {:?} {:?}", file.path.display(), file.version, file.status);
    ///     }
    ///     if changes.state != BuildState::Building { break }
    ///     // A search action can call session.snapshot() at any time.
    ///     updates.changed().await.map_err(|_| Error::Cancelled)?;
    /// }
    /// let collection = session.finish().await?;
    /// # Ok(()) }
    /// ```
    pub fn start(
        self,
        schema: Settings,
        options: BuildOptions,
    ) -> Result<obj_core::ingestion::LiveBuild<Self>, Error> {
        FileCollection::start(self, schema, options)
    }

    /// Collect a sorted list without building the collection.
    pub async fn files(&self) -> Result<Vec<PathBuf>, Error> {
        let (directory, extensions, recursive) = (
            self.directory.clone(),
            self.extensions.clone(),
            self.recursive,
        );
        tokio::task::spawn_blocking(move || discovery::files(directory, &extensions, recursive))
            .await
            .map_err(|e| Error::Reader(format!("JSON directory worker: {e}")))?
    }

    fn strip_stem<'a>(&self, path: &'a Path) -> Option<&'a str> {
        path.strip_prefix(&self.directory)
            .ok()
            .and_then(Path::to_str)
            .and_then(|name| name.rsplit_once('.'))
            .map(|(stem, _)| stem)
    }

    fn id<'a>(&self, path: &'a Path) -> Result<Cow<'a, str>, Error> {
        if let Some(stem) = self.strip_stem(path) {
            return Ok(Cow::Borrowed(stem));
        }
        let normalized = normalize_lexical(&std::path::absolute(path)?);
        self.strip_stem(&normalized)
            .map(|stem| Cow::Owned(stem.to_owned()))
            .ok_or_else(|| Error::Reader(format!("invalid JSON record path {}", path.display())))
    }
}

/// Lexically collapse `.` and `..` components without touching the filesystem or following
/// symlinks.
/// Required because `std::path::absolute` preserves `..`, while persisted manifests normalize them.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut has_root = false;
    let mut normal_depth = 0usize;
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => {
                out.push(comp.as_os_str());
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    assert!(out.pop());
                    normal_depth -= 1;
                } else if !has_root {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(part) => {
                out.push(part);
                normal_depth += 1;
            }
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    assert!(!out.as_os_str().is_empty());
    out
}

/// Zero-cost borrowed wrapper pairing a parsed JSON record with optional custom FTS extractors.
struct JsonRecord<'a, R> {
    inner: &'a R,
    custom_fts: Option<&'a Extractors>,
}

impl<R: Record> Record for JsonRecord<'_, R> {
    fn read(&self, emit: &mut obj_core::Visitor<'_>) -> Result<(), Error> {
        self.inner.read(emit)
    }

    fn read_fts(&self, index: &str, sink: &mut obj_core::FtsSink<'_>) -> Result<(), Error> {
        if let Some(extractors) = self.custom_fts
            && let Some(extractor) = extractors.get(index)
        {
            return extractor(self.inner, sink);
        }
        Ok(())
    }
}

/// Per-worker reusable JSON parser layout and string-span scratch buffers.
///
/// Owned by each `obj-core` ingestion and scan worker via [`FileLoader::Scratch`] so JSON files
/// are parsed and scanned without per-record heap allocations.
#[derive(Default)]
pub struct JsonScratch {
    layout: layout::Layout,
    spans: spans::Spans,
}

impl FileLoader for JsonLoader {
    fn validate_custom_fts(&self, fts_indexes: &[String]) -> Result<(), Error> {
        let map = self.custom_fts.as_deref();
        for name in fts_indexes {
            let registered = map.is_some_and(|m| m.contains_key(name));
            if !registered {
                return Err(Error::UnknownFtsIndex(name.clone()));
            }
        }
        if let Some(map) = map {
            for name in map.keys() {
                if !fts_indexes.contains(name) {
                    return Err(Error::UnknownFtsIndex(name.clone()));
                }
            }
            assert_eq!(map.len(), fts_indexes.len());
        }
        Ok(())
    }

    fn reconcile_reopen_settings(&self, settings: &mut Settings) {
        if self.loader_version_set {
            settings.loader_version = self.settings.loader_version.clone();
        }
    }

    fn schema_fingerprint(&self, out: &mut Vec<u8>) {
        index::append_types(&self.field_types, out);
        index::append_relations(&self.relations, out);
    }

    fn metadata_root(&self) -> Option<&std::path::Path> {
        Some(&self.directory)
    }
    type Scratch = JsonScratch;

    fn path_order(&self) -> bool {
        true
    }

    async fn discover(&self, sender: obj_core::ingestion::Discovery) -> Result<(), Error> {
        let directory = self.directory.clone();
        let extensions = self.extensions.clone();
        let recursive = self.recursive;
        // The walk can block on backpressure. A dedicated thread leaves Tokio's blocking
        // pool available for readers even on a runtime configured with one blocking thread.
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("json-discovery".into())
            .spawn(move || {
                let mut batch = Vec::with_capacity(64);
                let result = discovery::walk(directory, &extensions, recursive, |path| {
                    batch.push(path);
                    if batch.len() == 64 {
                        sender
                            .blocking_send(std::mem::replace(&mut batch, Vec::with_capacity(64)))?;
                    }
                    Ok(())
                })
                .and_then(|()| {
                    if batch.is_empty() {
                        Ok(())
                    } else {
                        sender.blocking_send(batch)
                    }
                });
                let _ = tx.send(result);
            })?;
        rx.await.map_err(|e| Error::Storage(e.to_string()))?
    }

    async fn discover_metadata(&self) -> Result<Vec<DiscoveredFile>, Error> {
        let directory = self.directory.clone();
        let extensions = self.extensions.clone();
        let recursive = self.recursive;
        tokio::task::spawn_blocking(move || {
            discovery::walk_metadata(directory, &extensions, recursive)
        })
        .await
        .map_err(|e| Error::Reader(format!("JSON metadata worker: {e}")))?
    }

    async fn records(
        &self,
        input: FileInput<'_>,
        scratch: &mut JsonScratch,
        mut emit: impl FnMut(std::ops::Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        let row = record::SonicRecord::parse(
            input.path,
            input.bytes,
            &mut scratch.layout,
            self.types.as_deref(),
        )?;
        let id = self.id(input.path)?;
        emit(0..input.version.len, id.as_ref(), &self.wrapped(&row))
    }

    async fn inline_records(
        &self,
        id: &str,
        input: FileInput<'_>,
        scratch: &mut JsonScratch,
        mut emit: impl FnMut(std::ops::Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        let row = record::SonicRecord::parse(
            input.path,
            input.bytes,
            &mut scratch.layout,
            self.types.as_deref(),
        )?;
        emit(0..input.version.len, id, &self.wrapped(&row))
    }

    fn decode(
        &self,
        hit: obj_core::ingestion::FileHit<'_>,
        bytes: &[u8],
        scratch: &mut JsonScratch,
        emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if let Some(row) = scratch.spans.parse(bytes, &hit.path, self.types.as_deref()) {
            return emit(&self.wrapped(&row));
        }
        let row = record::SonicRecord::parse(
            &hit.path,
            bytes,
            &mut scratch.layout,
            self.types.as_deref(),
        )?;
        emit(&self.wrapped(&row))
    }

    async fn scan(
        &self,
        mut query: ScanQuery<'_>,
        bytes: &[u8],
        scratch: &mut JsonScratch,
    ) -> Result<ScanResult, Error> {
        let text = query.take_scratch().expect("file scan worker");
        // Field predicates can stop after one shallow lookup. Build offsets only for
        // text queries that visit scalar spans throughout a document.
        if query.query().terms.iter().any(has_text_term)
            && let Some(row) = scratch
                .spans
                .parse(bytes, &query.hit().path, self.types.as_deref())
        {
            let wrapped = self.wrapped(&row);
            return query.evaluate_with_text(&wrapped, text, |index, finder, buf| match index {
                None => row.matches(finder, buf.fold_mut()),
                Some(name) => obj_core::helpers::scan_fts(&wrapped, name, finder, buf),
            });
        }
        let row = record::SonicRecord::parse(
            &query.hit().path,
            bytes,
            &mut scratch.layout,
            self.types.as_deref(),
        )?;
        let wrapped = self.wrapped(&row);
        query.evaluate_with_text(&wrapped, text, |index, finder, buf| match index {
            None => scan::matches(finder, &row, buf.fold_mut()),
            Some(name) => obj_core::helpers::scan_fts(&wrapped, name, finder, buf),
        })
    }
}

fn has_text_term(term: &obj_core::Term<'_>) -> bool {
    match term {
        obj_core::Term::Fts { .. } | obj_core::Term::FtsRegex { .. } => true,
        obj_core::Term::Not(inner) => has_text_term(inner),
        obj_core::Term::And(terms) | obj_core::Term::Or(terms) => terms.iter().any(has_text_term),
        obj_core::Term::Predicate { .. } | obj_core::Term::ModifiedPredicate { .. } => false,
    }
}

#[cfg(test)]
#[path = "loader.test.rs"]
mod tests;

#[cfg(test)]
#[path = "index.test.rs"]
mod index_tests;
