//! Lightweight JSON settings (`obj.json`) parsing, auto-discovery, and workspace resolution.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use obj_core::{BuildOptions, CacheOptions, Path as FieldPath, Settings};
use obj_loader_json::JsonLoader;
use serde::Deserialize;

use crate::args::Arguments;

/// Default filename checked during directory auto-discovery.
pub const DEFAULT_CONFIG_FILE: &str = "obj.json";

/// Deserialized root of an `obj.json` settings file.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    #[serde(default)]
    locale: Option<String>,
    #[serde(default)]
    cache: Option<PathBuf>,
    #[serde(default)]
    build: BuildConfigFile,
    collections: BTreeMap<String, CollectionConfigFile>,
}

/// Optional build options inside `obj.json`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BuildConfigFile {
    #[serde(default = "default_true")]
    fallback_raw_text: bool,
    #[serde(default)]
    workers: Option<usize>,
    #[serde(default)]
    segment_records: Option<u32>,
    #[serde(default)]
    segment_bytes: Option<usize>,
    #[serde(default)]
    use_mmap: Option<bool>,
}

impl Default for BuildConfigFile {
    fn default() -> Self {
        Self {
            fallback_raw_text: true,
            workers: None,
            segment_records: None,
            segment_bytes: None,
            use_mmap: None,
        }
    }
}

/// One declarative sub-record rule inside a collection or folder block of `obj.json`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubRecordConfigFile {
    field: String,
    #[serde(default)]
    id_field: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
}

/// Per-subdirectory tags and sub-record rules inside a collection block of `obj.json`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FolderConfigFile {
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    sub_records: Vec<SubRecordConfigFile>,
}

/// Record ID derivation mode inside a collection block of `obj.json`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RecordIdModeConfig {
    #[default]
    RelativePath,
    Filename,
}

impl From<RecordIdModeConfig> for obj_loader_json::RecordIdMode {
    fn from(mode: RecordIdModeConfig) -> Self {
        match mode {
            RecordIdModeConfig::RelativePath => Self::RelativePath,
            RecordIdModeConfig::Filename => Self::Filename,
        }
    }
}

/// One collection entry inside `obj.json`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CollectionConfigFile {
    #[serde(default)]
    schema: Option<obj_core::Schema>,
    #[serde(default)]
    schema_file: Option<PathBuf>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    sub_records: Vec<SubRecordConfigFile>,
    #[serde(default)]
    folders: BTreeMap<String, FolderConfigFile>,
    #[serde(default)]
    id_mode: RecordIdModeConfig,
    #[serde(default)]
    field_types: BTreeMap<String, obj_core::FieldType>,
    #[serde(default)]
    relations: BTreeMap<String, Option<String>>,
    #[serde(default)]
    locale: Option<String>,
    path: PathBuf,
    #[serde(default)]
    recursive: bool,
    #[serde(default = "default_extensions")]
    extensions: Vec<String>,
    #[serde(default = "default_true")]
    auto_fts: bool,
    #[serde(default)]
    fields: Vec<String>,
    #[serde(default)]
    columns: Vec<String>,
}

fn default_extensions() -> Vec<String> {
    vec!["json".into()]
}

fn default_true() -> bool {
    true
}

/// Fully validated runtime specification for one JSON collection.
#[derive(Clone, Debug)]
pub struct CollectionSpec {
    /// Runtime validation schema configured for this collection.
    pub schema: Option<std::sync::Arc<obj_core::CompiledSchema>>,
    pub tags: Vec<String>,
    pub sub_records: Vec<obj_loader_json::SubRecordRule>,
    pub folder_rules: Vec<obj_loader_json::FolderRule>,
    pub record_id_mode: obj_loader_json::RecordIdMode,
    pub default_collation: Option<obj_core::SortCollation>,
    pub name: String,
    pub path: PathBuf,
    pub recursive: bool,
    pub extensions: Vec<String>,
    pub settings: Settings,
    pub relations: BTreeMap<FieldPath, String>,
    pub field_types: BTreeMap<FieldPath, obj_core::FieldType>,
    pub field_labels: Vec<String>,
    pub columns: Vec<String>,
}

impl CollectionSpec {
    /// Construct a configured [`JsonLoader`] for this collection.
    pub fn make_loader(&self) -> Result<JsonLoader, String> {
        let loader = JsonLoader::new(&self.path)
            .map_err(|err| format!("collection `{}`: {err}", self.name))?
            .settings(self.settings.clone())
            .recursive(self.recursive)
            .record_id_mode(self.record_id_mode)
            .extensions(&self.extensions)
            .map_err(|err| format!("collection `{}`: {err}", self.name))?;
        let loader = if self.tags.is_empty() {
            loader
        } else {
            loader.tags(&self.tags).map_err(|e| e.to_string())?
        };
        let loader = if self.sub_records.is_empty() {
            loader
        } else {
            loader
                .sub_records(self.sub_records.clone())
                .map_err(|e| e.to_string())?
        };
        let loader = if self.folder_rules.is_empty() {
            loader
        } else {
            loader
                .folder_rules(self.folder_rules.clone())
                .map_err(|e| e.to_string())?
        };
        loader
            .field_types(self.field_types.clone())
            .map_err(|e| e.to_string())?
            .relations(self.relations.clone())
            .map_err(|e| e.to_string())
    }
}

/// Fully resolved workspace configuration ready to open, build, or launch the TUI.
#[derive(Clone, Debug)]
pub struct WorkspaceConfig {
    pub default_collation: Option<obj_core::SortCollation>,
    pub label: String,
    pub config_file: Option<PathBuf>,
    pub cache_dir: Option<PathBuf>,
    pub build_options: BuildOptions,
    pub cache_options: CacheOptions,
    pub collections: Vec<CollectionSpec>,
}

fn dir_label(dir: &Path, fallback: &str) -> String {
    dir.file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_owned()
}

fn collection_from_config(
    name: String,
    entry: CollectionConfigFile,
    base_dir: &Path,
    workspace_locale: Option<&str>,
    args: &Arguments,
) -> Result<CollectionSpec, String> {
    if name.trim().is_empty() {
        return Err("collection names in config cannot be empty".into());
    }
    let dir = resolve_against(base_dir, &entry.path);
    if !dir.is_dir() {
        return Err(format!(
            "collection `{name}` path is not a directory: {}",
            dir.display()
        ));
    }
    let fields = parse_field_paths(&name, &entry.fields)?;
    let mut field_types = BTreeMap::new();
    for (name, ty) in entry.field_types {
        let path = FieldPath::parse(&name).map_err(|e| e.to_string())?;
        if field_types.insert(path, ty).is_some() {
            return Err(format!("duplicate typed path {name}"));
        }
    }
    let mut relations = BTreeMap::new();
    for (name, target) in entry.relations {
        let path = FieldPath::parse(&name).map_err(|e| e.to_string())?;
        if let Some(target) = target.filter(|s| !s.is_empty()) {
            if field_types
                .get(&path)
                .is_some_and(|ty| *ty != obj_core::FieldType::Auto)
            {
                return Err(format!("path {name} has both a field type and relation"));
            }
            if relations.insert(path, target).is_some() {
                return Err(format!("duplicate relation path {name}"));
            }
        }
    }
    let extensions = if entry.extensions.is_empty() {
        default_extensions()
    } else {
        entry.extensions
    };
    let schema = collection_schema(entry.schema, entry.schema_file, base_dir)
        .map_err(|error| format!("collection `{name}`: {error}"))?;
    let configured = entry.locale.as_deref().or(workspace_locale);
    Ok(CollectionSpec {
        name,
        path: dir,
        schema,
        default_collation: default_collation(args, configured)?,
        tags: entry.tags,
        sub_records: convert_sub_records(entry.sub_records),
        folder_rules: entry
            .folders
            .into_iter()
            .map(|(path, folder)| obj_loader_json::FolderRule {
                path,
                tags: folder.tags,
                sub_records: convert_sub_records(folder.sub_records),
            })
            .collect(),
        record_id_mode: entry.id_mode.into(),
        recursive: entry.recursive,
        extensions,
        field_types,
        relations,
        settings: Settings {
            fields,
            auto_fts: entry.auto_fts,
            ..Default::default()
        },
        field_labels: entry.fields,
        columns: entry.columns,
    })
}

fn collection_schema(
    inline: Option<obj_core::Schema>,
    file: Option<PathBuf>,
    base_dir: &Path,
) -> Result<Option<std::sync::Arc<obj_core::CompiledSchema>>, String> {
    let schema = match (inline, file) {
        (Some(_), Some(_)) => return Err("schema and schema_file are mutually exclusive".into()),
        (Some(schema), None) => schema,
        (None, None) => return Ok(None),
        (None, Some(path)) => {
            let path = resolve_against(base_dir, &path);
            let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?
        }
    };
    schema
        .compile()
        .map(|s| Some(std::sync::Arc::new(s)))
        .map_err(|e| e.to_string())
}

fn convert_sub_records(rules: Vec<SubRecordConfigFile>) -> Vec<obj_loader_json::SubRecordRule> {
    rules
        .into_iter()
        .map(|r| obj_loader_json::SubRecordRule {
            field: r.field,
            id_field: r.id_field,
            tags: r.tags,
        })
        .collect()
}

fn adhoc_collection(
    dir: PathBuf,
    used_names: &mut HashSet<String>,
    extensions: &[String],
    collation: Option<obj_core::SortCollation>,
    args: &Arguments,
) -> Result<CollectionSpec, String> {
    if !dir.is_dir() {
        return Err(format!("not a directory: {}", dir.display()));
    }
    let base_name = dir_label(&dir, "files");
    let mut name = base_name.clone();
    let mut suffix = 2usize;
    while !used_names.insert(name.clone()) {
        name = format!("{base_name}-{suffix}");
        suffix += 1;
    }
    let fields = parse_field_paths(&name, &args.index_field)?;
    Ok(CollectionSpec {
        name,
        path: dir,
        schema: None,
        default_collation: collation,
        tags: Vec::new(),
        sub_records: Vec::new(),
        folder_rules: Vec::new(),
        record_id_mode: obj_loader_json::RecordIdMode::RelativePath,
        recursive: args.recursive,
        extensions: extensions.to_vec(),
        field_types: Default::default(),
        relations: Default::default(),
        settings: Settings {
            fields,
            auto_fts: !args.no_fts,
            ..Default::default()
        },
        field_labels: args.index_field.clone(),
        columns: args.index_field.clone(),
    })
}

fn default_collation(
    args: &Arguments,
    configured: Option<&str>,
) -> Result<Option<obj_core::SortCollation>, String> {
    let locale = args
        .locale
        .as_deref()
        .or(configured)
        .or_else(|| (args.numeric_sort || args.collation_strength.is_some()).then_some("und"));
    let Some(locale) = locale else {
        return Ok(None);
    };
    let mut collation = obj_core::SortCollation::parse(locale).map_err(|e| e.to_string())?;
    if let Some(strength) = &args.collation_strength {
        let strength = strength
            .parse()
            .map_err(|e: obj_core::Error| e.to_string())?;
        collation = collation.with_strength(strength);
    }
    if args.numeric_sort {
        collation.numeric = true;
    }
    obj_core::CompiledCollation::compile(&collation).map_err(|e| e.to_string())?;
    Ok(Some(collation))
}

impl WorkspaceConfig {
    /// A merged page needs one order. Use the workspace default when collection settings differ.
    pub(crate) fn scope_collation<'a>(
        &'a self,
        mut specs: impl Iterator<Item = &'a CollectionSpec>,
    ) -> Option<&'a obj_core::SortCollation> {
        let first = specs.next()?.default_collation.as_ref();
        if specs.all(|s| s.default_collation.as_ref() == first) {
            first
        } else {
            self.default_collation.as_ref()
        }
    }

    pub(crate) fn set_metadata_roots(&self, index: &mut obj_loader_json::JsonIndex) {
        if let Some(root) = self.config_file.as_deref().and_then(Path::parent) {
            index.set_path_root(root);
        } else {
            for spec in &self.collections {
                if let Some(col) = index.collection_mut(&spec.name) {
                    col.set_path_root(&spec.path);
                }
            }
        }
    }

    /// Resolve CLI arguments and optional `obj.json` (explicit or auto-discovered) into a workspace.
    pub fn resolve(args: &Arguments, cwd: &Path) -> Result<Self, String> {
        args.validate()?;
        if let Some(config_path) = &args.config {
            let full = resolve_against(cwd, config_path);
            return Self::from_file(&full, args, cwd);
        }
        // Single directory (explicit `-p <dir>` or implicit cwd): auto-discover `<dir>/obj.json`.
        if args.path.len() <= 1 && !args.no_config && !args.has_adhoc_collection_flags() {
            let candidate_dir = args
                .path
                .first()
                .map_or_else(|| cwd.to_path_buf(), |p| resolve_against(cwd, p));
            let candidate_file = candidate_dir.join(DEFAULT_CONFIG_FILE);
            if candidate_file.is_file() {
                return Self::from_file(&candidate_file, args, cwd);
            }
        }
        Self::from_adhoc(args, cwd)
    }

    /// Load and validate a JSON settings file, applying CLI overrides.
    pub fn from_file(path: &Path, args: &Arguments, cwd: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path)
            .map_err(|err| format!("failed to read config {}: {err}", path.display()))?;
        let parsed: ConfigFile = serde_json::from_str(&raw)
            .map_err(|err| format!("invalid config {}: {err}", path.display()))?;
        if parsed.collections.is_empty() {
            return Err(format!(
                "config {} must define at least one collection",
                path.display()
            ));
        }
        let base_dir = path.parent().unwrap_or(cwd);
        let mut collections = Vec::with_capacity(parsed.collections.len());
        for (name, entry) in parsed.collections {
            collections.push(collection_from_config(
                name,
                entry,
                base_dir,
                parsed.locale.as_deref(),
                args,
            )?);
        }
        let cache_dir = if args.no_cache {
            None
        } else if let Some(override_dir) = &args.cache {
            Some(resolve_against(cwd, override_dir))
        } else {
            parsed.cache.map(|rel| resolve_against(base_dir, &rel))
        };
        let build_options = resolve_build_options(&parsed.build, args)?;
        let cache_options = CacheOptions {
            use_mmap: if args.no_mmap {
                false
            } else {
                parsed.build.use_mmap.unwrap_or(true)
            },
            ..CacheOptions::default()
        };
        let label = dir_label(base_dir, "workspace");
        assert!(!collections.is_empty());
        Ok(Self {
            label,
            default_collation: default_collation(args, parsed.locale.as_deref())?,
            config_file: Some(path.to_path_buf()),
            cache_dir,
            build_options,
            cache_options,
            collections,
        })
    }

    /// Build a workspace directly from `--path` (or cwd) and ad-hoc flags.
    fn from_adhoc(args: &Arguments, cwd: &Path) -> Result<Self, String> {
        let raw_dirs: Vec<PathBuf> = if args.path.is_empty() {
            vec![cwd.to_path_buf()]
        } else {
            args.path.iter().map(|p| resolve_against(cwd, p)).collect()
        };
        let extensions = if args.ext.is_empty() {
            default_extensions()
        } else {
            args.ext.clone()
        };
        let mut used_names = HashSet::new();
        let mut collections = Vec::with_capacity(raw_dirs.len());
        let collation = default_collation(args, None)?;
        for dir in raw_dirs {
            collections.push(adhoc_collection(
                dir,
                &mut used_names,
                &extensions,
                collation.clone(),
                args,
            )?);
        }
        let cache_dir = if args.no_cache {
            None
        } else {
            args.cache.as_ref().map(|p| resolve_against(cwd, p))
        };
        let build_options = resolve_build_options(&BuildConfigFile::default(), args)?;
        let cache_options = CacheOptions {
            use_mmap: !args.no_mmap,
            ..CacheOptions::default()
        };
        let label = if collections.len() == 1 {
            collections[0].name.clone()
        } else {
            format!("{} collections", collections.len())
        };
        assert!(!collections.is_empty());
        Ok(Self {
            label,
            default_collation: collation,
            config_file: None,
            cache_dir,
            build_options,
            cache_options,
            collections,
        })
    }

    /// Filter configured collections by `--collection`, validating every requested name exists.
    pub fn selected_names(&self, requested: &[String]) -> Result<Vec<String>, String> {
        if requested.is_empty() {
            return Ok(self.collections.iter().map(|c| c.name.clone()).collect());
        }
        let mut out = Vec::with_capacity(requested.len());
        for name in requested {
            if !self.collections.iter().any(|c| c.name == *name) {
                let available = self
                    .collections
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(format!(
                    "unknown collection `{name}` (available: {available})"
                ));
            }
            if !out.contains(name) {
                out.push(name.clone());
            }
        }
        assert!(!out.is_empty());
        Ok(out)
    }
}

fn resolve_against(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn parse_field_paths(collection: &str, raw: &[String]) -> Result<Vec<FieldPath>, String> {
    let mut fields = Vec::with_capacity(raw.len());
    for entry in raw {
        let parsed = FieldPath::parse(entry)
            .map_err(|err| format!("collection `{collection}` invalid field `{entry}`: {err}"))?;
        fields.push(parsed);
    }
    Ok(fields)
}

fn resolve_build_options(file: &BuildConfigFile, args: &Arguments) -> Result<BuildOptions, String> {
    let workers = args.workers.or(file.workers);
    let max_workers = match workers {
        None => None,
        Some(0) => return Err("build.workers must be at least 1".into()),
        Some(n) => NonZeroUsize::new(n),
    };
    let segment_records = args.segment_records.or(file.segment_records);
    if let Some(sr) = segment_records
        && (sr == 0 || !sr.is_multiple_of(64) || sr > 65_536)
    {
        return Err(format!(
            "segment_records ({sr}) must be a nonzero multiple of 64 up to 65536"
        ));
    }
    if file.segment_bytes == Some(0) {
        return Err("build.segment_bytes must be nonzero".into());
    }
    Ok(BuildOptions {
        index_failed_as_raw_text: args.fallback_raw_text
            || (!args.no_fallback_raw_text && file.fallback_raw_text),
        max_workers,
        segment_records,
        segment_bytes: file.segment_bytes,
    })
}

#[cfg(test)]
#[path = "config.test.rs"]
mod tests;
