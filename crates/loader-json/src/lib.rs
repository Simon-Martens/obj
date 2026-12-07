//! Load one JSON value per file into an obj collection.
//!
//! ```no_run
//! use obj_core::BuildOptions;
//! use obj_loader_json::JsonLoader;
//! # async fn run() -> Result<(), obj_core::Error> {
//! let collection = JsonLoader::new("records")?.recursive(true)
//!     .extensions(["json", "*.record"])?
//!     .index_field("year")?.build(BuildOptions::default()).await?;
//! # Ok(()) }
//! ```
mod discovery;
mod index;
mod layout;
mod record;
mod scan;
mod spans;
mod types;

pub use index::{JsonIndex, SharedJsonCollection, SharedJsonIndex};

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

/// Maximum number of declarative sub-record extraction rules on one `JsonLoader` or folder rule.
pub const SUB_RECORDS_MAX: usize = 32;

/// Maximum number of per-folder tag/sub-record rules on one `JsonLoader`.
pub const FOLDER_RULES_MAX: usize = 64;

/// Declarative rule emitting elements of a JSON array or object field (top-level or dotted path)
/// as tagged records.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct SubRecordRule {
    pub field: String,
    pub id_field: Option<String>,
    pub tags: Vec<String>,
}

/// Strategy for deriving a file's root record ID from its path under the loader directory.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordIdMode {
    /// Relative path under the loader root without the final extension (e.g. `"entries/abc"`).
    #[default]
    RelativePath,
    /// Filename stem without directory prefix or final extension (e.g. `"abc"`).
    Filename,
}

/// Per-subdirectory tags and sub-record extraction rules relative to `JsonLoader`'s root directory.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct FolderRule {
    pub path: String,
    pub tags: Vec<String>,
    pub sub_records: Vec<SubRecordRule>,
}

/// Each matching file supplies a root record, followed by any configured sub-records.
/// The ID defaults to its UTF-8 relative path with the final extension removed (or just the
/// filename stem when [`RecordIdMode::Filename`] is selected).
/// Files with the same stem and different accepted extensions share an ID and are indexed
/// separately.
pub struct JsonLoader {
    root_tags: Vec<String>,
    sub_records: Vec<SubRecordRule>,
    folder_rules: Vec<FolderRule>,
    record_id_mode: RecordIdMode,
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
    /// Set the tags attached to each root record.
    pub fn tags<I, S>(mut self, tags: I) -> Result<Self, Error>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.root_tags = validated_tags(tags)?;
        Ok(self)
    }
    /// Emit the elements of an array field or a single object as tagged records.
    pub fn sub_record<I, S>(self, field: impl Into<String>, tags: I) -> Result<Self, Error>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.sub_records([SubRecordRule {
            field: field.into(),
            id_field: None,
            tags: tags.into_iter().map(Into::into).collect(),
        }])
    }
    /// Prefer the named member as the sub-record ID when it is a string or number.
    pub fn sub_record_with_id<I, S>(
        self,
        field: impl Into<String>,
        id_field: impl Into<String>,
        tags: I,
    ) -> Result<Self, Error>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.sub_records([SubRecordRule {
            field: field.into(),
            id_field: Some(id_field.into()),
            tags: tags.into_iter().map(Into::into).collect(),
        }])
    }
    /// Append extraction rules in emission order.
    pub fn sub_records(
        mut self,
        rules: impl IntoIterator<Item = SubRecordRule>,
    ) -> Result<Self, Error> {
        for rule in rules {
            if self.sub_records.len() >= SUB_RECORDS_MAX {
                return Err(Error::FileSchema("invalid sub-record rule".into()));
            }
            self.sub_records.push(validated_sub_record(rule)?);
        }
        Ok(self)
    }

    /// Attach root tags to every file discovered under the relative subdirectory `path`.
    pub fn folder_tags<I, S>(self, path: impl Into<String>, tags: I) -> Result<Self, Error>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.folder_rule(FolderRule {
            path: path.into(),
            tags: tags.into_iter().map(Into::into).collect(),
            sub_records: Vec::new(),
        })
    }

    /// Append one per-subdirectory tag and sub-record rule.
    pub fn folder_rule(self, rule: FolderRule) -> Result<Self, Error> {
        self.folder_rules([rule])
    }

    /// Append per-subdirectory tag and sub-record rules in evaluation order.
    pub fn folder_rules(
        mut self,
        rules: impl IntoIterator<Item = FolderRule>,
    ) -> Result<Self, Error> {
        for mut rule in rules {
            if self.folder_rules.len() >= FOLDER_RULES_MAX {
                return Err(Error::FileSchema("too many folder rules".into()));
            }
            rule.path = normalize_folder_path(&rule.path)?;
            if self
                .folder_rules
                .iter()
                .any(|existing| existing.path == rule.path)
            {
                return Err(Error::FileSchema(format!(
                    "duplicate folder rule for {:?}",
                    rule.path
                )));
            }
            rule.tags = validated_tags(rule.tags)?;
            if rule.sub_records.len() > SUB_RECORDS_MAX {
                return Err(Error::FileSchema("invalid sub-record rule".into()));
            }
            rule.sub_records = rule
                .sub_records
                .into_iter()
                .map(validated_sub_record)
                .collect::<Result<Vec<_>, _>>()?;
            self.folder_rules.push(rule);
        }
        Ok(self)
    }

    /// Return the normalized per-folder rules configured on this loader.
    pub fn configured_folder_rules(&self) -> &[FolderRule] {
        &self.folder_rules
    }

    /// Choose whether root record IDs use the relative path or only the filename stem.
    pub fn record_id_mode(mut self, mode: RecordIdMode) -> Self {
        self.record_id_mode = mode;
        self
    }

    /// Return the configured root record ID derivation mode.
    pub fn configured_record_id_mode(&self) -> RecordIdMode {
        self.record_id_mode
    }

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

    fn emit_records(
        &self,
        input: FileInput<'_>,
        id: &str,
        folder: Option<&str>,
        row: &record::SonicRecord<'_>,
        emit: &mut impl FnMut(std::ops::Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if self.root_tags.is_empty() && self.sub_records.is_empty() && self.folder_rules.is_empty()
        {
            return emit(0..input.version.len, id, &[], &self.wrapped(row));
        }
        let mut tags: Vec<&str> = self.root_tags.iter().map(String::as_str).collect();
        let mut matched_folders = Vec::new();
        if let Some(dir) = folder {
            for rule in &self.folder_rules {
                if folder_matches(dir, &rule.path) {
                    for tag in &rule.tags {
                        if !tags.contains(&tag.as_str()) {
                            tags.push(tag.as_str());
                        }
                    }
                    matched_folders.push(rule);
                }
            }
        }
        emit(0..input.version.len, id, &tags, &self.wrapped(row))?;
        if !row.is_object() {
            return Ok(());
        }
        let rules = self.sub_records.iter().chain(
            matched_folders
                .into_iter()
                .flat_map(|r| r.sub_records.iter()),
        );
        for rule in rules {
            self.emit_sub_record_rule(input, id, row, rule, emit)?;
        }
        Ok(())
    }

    fn emit_sub_record_rule(
        &self,
        input: FileInput<'_>,
        id: &str,
        row: &record::SonicRecord<'_>,
        rule: &SubRecordRule,
        emit: &mut impl FnMut(std::ops::Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let Some(raw) = resolve_sub_record_raw(row, &rule.field) else {
            return Ok(());
        };
        let tags = rule.tags.iter().map(String::as_str).collect::<Vec<_>>();
        let mut child = |value: &sonic_rs::LazyValue<'_>, index: Option<usize>| {
            let raw = value.as_raw_str();
            // LazyValue borrows the exact JSON token from the opened input, including quotes.
            let start = (raw.as_ptr() as usize - input.bytes.as_ptr() as usize) as u64;
            let end = start + raw.len() as u64;
            assert!(start <= end);
            assert!(end <= input.version.len);
            let child_id = rule
                .id_field
                .as_deref()
                .and_then(|key| extract_sub_id(raw, key))
                .unwrap_or_else(|| match index {
                    Some(i) => format!("{id}#{}[{i}]", rule.field),
                    None => format!("{id}#{}", rule.field),
                });
            emit(
                start..end,
                &child_id,
                &tags,
                &self.wrapped(&row.child_node(raw, Some(value))),
            )
        };
        if raw.starts_with('[') {
            for (i, elem) in sonic_rs::to_array_iter(raw).enumerate() {
                child(&elem.map_err(|e| record::invalid(input.path, e))?, Some(i))?;
            }
        } else if raw.starts_with('{') {
            child(
                &sonic_rs::from_str(raw).map_err(|e| record::invalid(input.path, e))?,
                None,
            )?;
        }
        Ok(())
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

    fn add_indexed_path(mut self, mut path: FieldPath) -> Self {
        if path.0.iter().any(|step| *step != obj_core::PathStep::Each) {
            path.0.retain(|step| *step != obj_core::PathStep::Each);
        }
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
            root_tags: Vec::new(),
            sub_records: Vec::new(),
            folder_rules: Vec::new(),
            record_id_mode: RecordIdMode::RelativePath,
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

    pub fn configured_relations(&self) -> &BTreeMap<FieldPath, String> {
        &self.relations
    }

    pub fn configured_field_types(&self) -> &BTreeMap<FieldPath, FieldType> {
        &self.field_types
    }

    /// Root record tags configured via [`Self::tags`].
    pub fn configured_tags(&self) -> &[String] {
        &self.root_tags
    }

    /// Sub-record extraction rules configured via [`Self::sub_record`] / [`Self::sub_records`].
    pub fn configured_sub_records(&self) -> &[SubRecordRule] {
        &self.sub_records
    }

    /// Whether directory discovery traverses subdirectories.
    pub fn is_recursive(&self) -> bool {
        self.recursive
    }

    /// Accepted file extensions (without leading dots).
    pub fn configured_extensions(&self) -> &[OsString] {
        &self.extensions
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

/// Per-worker JSON layout and span scratch.
#[derive(Default)]
pub struct JsonScratch {
    layout: layout::Layout,
    spans: spans::Spans,
}

fn extract_sub_id(raw: &str, key: &str) -> Option<String> {
    use sonic_rs::JsonValueTrait;
    let value = sonic_rs::get_from_str(raw, &[key]).ok()?;
    if let Some(text) = value.as_str() {
        return (!text.is_empty()).then(|| text.to_owned());
    }
    value
        .is_number()
        .then(|| record::trim_json_ws(value.as_raw_str()).to_owned())
}

fn validated_sub_record(mut rule: SubRecordRule) -> Result<SubRecordRule, Error> {
    if rule.field.is_empty()
        || rule.field.split('.').any(str::is_empty)
        || rule.id_field.as_deref() == Some("")
    {
        return Err(Error::FileSchema("invalid sub-record rule".into()));
    }
    rule.tags = validated_tags(rule.tags)?;
    Ok(rule)
}

fn normalize_folder_path(raw: &str) -> Result<String, Error> {
    if raw.is_empty() || raw.contains('\0') || Path::new(raw).is_absolute() {
        return Err(Error::FileSchema(format!(
            "invalid folder rule path {raw:?}"
        )));
    }
    let normalized = raw.replace('\\', "/");
    let mut parts = Vec::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(part) => {
                let text = part.to_str().ok_or_else(|| {
                    Error::FileSchema(format!("invalid folder rule path {raw:?}"))
                })?;
                parts.push(text);
            }
            Component::CurDir => {}
            _ => {
                return Err(Error::FileSchema(format!(
                    "invalid folder rule path {raw:?}"
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(Error::FileSchema(format!(
            "invalid folder rule path {raw:?}"
        )));
    }
    Ok(parts.join("/"))
}

fn folder_matches(dir: &str, prefix: &str) -> bool {
    dir == prefix
        || dir
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn folder_from_id(id: &str) -> Option<Cow<'_, str>> {
    let (dir, _) = id.rsplit_once(['/', '\\'])?;
    if cfg!(windows) && dir.contains('\\') {
        Some(Cow::Owned(dir.replace('\\', "/")))
    } else {
        Some(Cow::Borrowed(dir))
    }
}

fn resolve_sub_record_raw<'a>(row: &record::SonicRecord<'a>, path: &str) -> Option<&'a str> {
    let mut parts = path.split('.');
    let first = parts.next()?;
    let mut raw = row.field_raw(first)?;
    for segment in parts {
        let next = sonic_rs::get_from_str(raw, &[segment]).ok()?;
        let slice = next.as_raw_str();
        let offset = slice.as_ptr() as usize - raw.as_ptr() as usize;
        assert!(offset + slice.len() <= raw.len());
        raw = &raw[offset..offset + slice.len()];
    }
    Some(raw)
}

fn validated_tags<I, S>(tags: I) -> Result<Vec<String>, Error>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut names: Vec<String> = tags.into_iter().map(Into::into).collect();
    obj_core::validate_tags(&names.iter().map(String::as_str).collect::<Vec<_>>())?;
    let mut seen = std::collections::BTreeSet::new();
    names.retain(|name| seen.insert(name.clone()));
    Ok(names)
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
        index::append_tags_and_sub_records(&self.root_tags, &self.sub_records, out);
        index::append_folder_rules(&self.folder_rules, out);
        out.push(self.record_id_mode as u8);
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
        mut emit: impl FnMut(std::ops::Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error>
        + Send,
    ) -> Result<(), Error> {
        let row = record::SonicRecord::parse(
            input.path,
            input.bytes,
            &mut scratch.layout,
            self.types.as_deref(),
        )?;
        let rel_stem = self.id(input.path)?;
        let folder = (!self.folder_rules.is_empty())
            .then(|| folder_from_id(rel_stem.as_ref()))
            .flatten();
        let id = match self.record_id_mode {
            RecordIdMode::RelativePath => rel_stem.as_ref(),
            RecordIdMode::Filename => rel_stem
                .rsplit_once(['/', '\\'])
                .map_or(rel_stem.as_ref(), |(_, file)| file),
        };
        self.emit_records(input, id, folder.as_deref(), &row, &mut emit)
    }

    async fn inline_records(
        &self,
        id: &str,
        input: FileInput<'_>,
        scratch: &mut JsonScratch,
        mut emit: impl FnMut(std::ops::Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error>
        + Send,
    ) -> Result<(), Error> {
        let row = record::SonicRecord::parse(
            input.path,
            input.bytes,
            &mut scratch.layout,
            self.types.as_deref(),
        )?;
        self.emit_records(input, id, None, &row, &mut emit)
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
