//! Command-line argument definitions, validation, and sort-flag parsing.

use std::path::PathBuf;
use std::str::FromStr;

use clap::{Parser, ValueEnum};
use obj_core::{Sort, SortDirection};

/// Output encoding for non-interactive CLI queries.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum OutputFormat {
    /// Versioned newline-delimited JSON events (`run_start`, `hit`, `query_done`, `run_done`).
    #[default]
    Ndjson,
    /// Single valid RFC 8259 JSON array of structured records (or hit envelopes with `--envelope`/`--evidence`).
    Json,
    /// Human-readable aligned columns with a summary footer.
    Table,
    /// Newline-delimited compact JSON records (one structured record per line).
    Compact,
    /// Tab-separated `<collection>\t<id>\t<path>` per hit.
    Ids,
}

/// How a schema participates in result selection.
#[derive(Clone, Copy, Debug, Default, clap::ValueEnum)]
pub enum CliSchemaMode {
    #[default]
    Annotate,
    ValidOnly,
    InvalidOnly,
}
impl From<CliSchemaMode> for obj_core::SchemaMode {
    fn from(mode: CliSchemaMode) -> Self {
        match mode {
            CliSchemaMode::Annotate => Self::Annotate,
            CliSchemaMode::ValidOnly => Self::ValidOnly,
            CliSchemaMode::InvalidOnly => Self::InvalidOnly,
        }
    }
}

/// Command-line interface for querying and exploring JSON collections with `obj`.
#[derive(Clone, Debug, Default, Parser)]
#[command(
    name = "obj",
    version,
    about = "Index, query, and interactively explore JSON document collections"
)]
pub struct Arguments {
    /// Load a runtime validation schema.
    #[arg(long, value_name = "FILE")]
    pub schema: Option<PathBuf>,
    /// Annotate or filter hits by schema validity.
    #[arg(long, value_enum)]
    pub schema_mode: Option<CliSchemaMode>,
    /// Check local file and directory existence.
    #[arg(long)]
    pub check_fs: bool,
    /// Require exact native scalar tags.
    #[arg(long)]
    pub strict_schema_tags: bool,
    /// Reject validation rules requiring record scans.
    #[arg(long)]
    pub no_schema_scan: bool,
    /// Print validation summaries for the selected collections.
    #[arg(long,conflicts_with_all=["tui","facets","fields","query_file","output"])]
    pub validate: bool,
    /// Require each of the supplied record tags.
    #[arg(long = "tag")]
    pub tags: Vec<String>,
    /// Filter expression and/or `SORT BY <path> [ASC|DESC]` (or quoted FTS literal).
    pub query: Option<String>,

    /// Load collections and index settings from a JSON settings file (`obj.json`).
    #[arg(short = 'c', long = "config", value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Ignore an auto-discovered `obj.json` inside the target directory.
    #[arg(long)]
    pub no_config: bool,

    /// Open a directory as a JSON collection; repeat to open multiple collections.
    #[arg(short = 'p', long = "path", value_name = "DIR")]
    pub path: Vec<PathBuf>,

    /// Restrict query execution to named collection(s); repeat to select several.
    #[arg(long = "collection", value_name = "NAME")]
    pub collection: Vec<String>,

    /// Traverse subdirectories for ad-hoc `--path` collections.
    #[arg(long, conflicts_with = "no_recurse")]
    pub recursive: bool,

    /// Scan only immediate children for ad-hoc `--path` collections (default).
    #[arg(long, conflicts_with = "recursive")]
    pub no_recurse: bool,

    /// Index readable malformed files for raw-text search.
    #[arg(long, conflicts_with = "no_fallback_raw_text")]
    pub fallback_raw_text: bool,

    /// Retain malformed-file diagnostics without publishing raw search results.
    #[arg(long, conflicts_with = "fallback_raw_text")]
    pub no_fallback_raw_text: bool,

    /// Accepted file extension(s) for ad-hoc `--path` collections (default: `json`).
    #[arg(long = "ext", value_name = "EXT")]
    pub ext: Vec<String>,

    /// Field path to index for ad-hoc `--path` collections; repeatable.
    #[arg(short = 'f', long = "index-field", value_name = "PATH")]
    pub index_field: Vec<String>,

    /// Disable the whole-record bigram FTS index for ad-hoc `--path` collections.
    #[arg(long)]
    pub no_fts: bool,

    /// Whole-record literal FTS text without shell JSON quoting; combinable with `[QUERY]`.
    #[arg(long, value_name = "TEXT")]
    pub fts: Option<String>,

    /// Whole-record regular expression, combined with the positional filter.
    #[arg(long, value_name = "PATTERN", conflicts_with = "fts")]
    pub regex: Option<String>,

    /// Make FTS matching case-sensitive (default is case-insensitive).
    #[arg(short = 's', long = "case-sensitive", conflicts_with = "ignore_case")]
    pub case_sensitive: bool,

    /// Make FTS matching case-insensitive (default; explicit flag for scripts).
    #[arg(short = 'i', long = "ignore-case", conflicts_with = "case_sensitive")]
    pub ignore_case: bool,

    /// Sort results by comma-separated `<path>[:asc|:desc]` keys (alternative to inline `SORT BY`).
    #[arg(long, value_name = "SPEC")]
    pub sort: Option<String>,

    /// Default BCP-47 locale for sort clauses without COLLATE.
    #[arg(long, value_name = "BCP47")]
    pub locale: Option<String>,

    /// Unicode comparison strength for the default collation.
    #[arg(long, value_parser=["primary","secondary","tertiary","quaternary","identical"])]
    pub collation_strength: Option<String>,

    /// Compare embedded digit runs by their numeric value.
    #[arg(long)]
    pub numeric_sort: bool,

    /// Read one query per non-empty physical line; `-` reads stdin.
    #[arg(long = "query-file", value_name = "FILE")]
    pub query_file: Option<String>,

    /// Maximum number of matches to emit per query.
    #[arg(long, value_name = "N")]
    pub limit: Option<u64>,

    /// Skip this many matches in final order.
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub offset: u64,

    /// Directory for persistent `JsonIndex` caching (opens if valid, else builds and saves).
    #[arg(long, value_name = "DIR", conflicts_with = "no_cache")]
    pub cache: Option<PathBuf>,

    /// Build in memory and ignore any `cache` configured in `obj.json`.
    #[arg(long, conflicts_with = "cache")]
    pub no_cache: bool,

    /// Run `refresh()` after opening from cache (and save delta if cache is active).
    #[arg(long, conflicts_with = "rebuild")]
    pub refresh: bool,

    /// Force a full fresh index rebuild from scratch (ignoring any saved index) and save it.
    #[arg(long, conflicts_with = "refresh")]
    pub rebuild: bool,

    /// Run `compact()` on all collections (and save if cache is active).
    #[arg(long)]
    pub compact: bool,

    /// Load cached segments into owned RAM buffers instead of memory-mapping them.
    #[arg(long)]
    pub no_mmap: bool,

    /// Override `BuildOptions::max_workers`.
    #[arg(long, value_name = "N")]
    pub workers: Option<usize>,

    /// Override `BuildOptions::segment_records` (nonzero multiple of 64, up to 65,536).
    #[arg(long, value_name = "N")]
    pub segment_records: Option<u32>,

    /// Include matched field paths, snippets and UTF-8 highlight spans.
    #[arg(long)]
    pub evidence: bool,
    /// List indexed and observed field paths.
    #[arg(long, conflicts_with_all=["facets","tui","locator_only"])]
    pub fields: bool,
    /// Count distinct scalar values for an indexed path.
    #[arg(long,value_name="FIELD_PATH",conflicts_with_all=["fields","tui","locator_only","sort"])]
    pub facets: Option<obj_core::Path>,
    /// Restrict buckets to strings starting with this prefix.
    #[arg(long, requires = "facets")]
    pub facet_prefix: Option<String>,
    /// Order facet buckets by count, ascending key or descending key.
    #[arg(long,requires="facets",value_parser=["count","key","key-desc"])]
    pub facet_order: Option<String>,
    /// Include explicit null values in the dictionary.
    #[arg(long, requires = "facets")]
    pub facet_null: bool,

    /// Deliver `FileDelivery::Locator` without reading source record payloads.
    #[arg(long)]
    pub locator_only: bool,

    /// Output format for CLI queries.
    #[arg(long, value_enum, default_value_t = OutputFormat::Ndjson)]
    pub format: OutputFormat,

    /// Pretty-print `--format json` output with 2-space indentation.
    #[arg(long)]
    pub pretty: bool,

    /// Wrap exported hits in metadata envelopes (`collection`, `id`, `path`, `data`, ...).
    #[arg(long)]
    pub envelope: bool,

    /// Export `Event::Relation` values as plain ID strings instead of `{"collection","id"}` objects.
    #[arg(long = "relations-as-id")]
    pub relations_as_id: bool,

    /// Write primary query output to `FILE` (`-` writes to stdout).
    #[arg(short = 'o', long = "output", value_name = "FILE")]
    pub output: Option<PathBuf>,

    /// Report query plans (`Explanation`) and I/O counters in output and stderr.
    #[arg(long = "diagnostic", visible_alias = "diagnostics")]
    pub diagnostic: bool,

    /// Launch the interactive terminal UI.
    #[arg(long)]
    pub tui: bool,
}

impl Arguments {
    /// Relation encoding mode requested by CLI flags.
    pub fn relation_json_mode(&self) -> obj_core::RelationJsonMode {
        if self.relations_as_id {
            obj_core::RelationJsonMode::IdString
        } else {
            obj_core::RelationJsonMode::Object
        }
    }

    /// Apply CLI prefix and pagination settings independently of the membership query.
    pub(crate) fn facet_request<'a>(
        &self,
        query: &'a obj_core::Query<'a>,
    ) -> Option<obj_core::FacetRequest<'a>> {
        let path = self.facets.as_ref()?;
        let mut request = obj_core::FacetRequest::new(path.clone());
        request.query = (!query.terms.is_empty()).then_some(query);
        request.prefix = self.facet_prefix.clone();
        request.prefix_case = if self.case_sensitive {
            obj_core::CaseSensitivity::Sensitive
        } else {
            obj_core::CaseSensitivity::Insensitive
        };
        request.include_null = self.facet_null;
        request.order = match self.facet_order.as_deref() {
            Some("key") => obj_core::FacetOrder::KeyAsc,
            Some("key-desc") => obj_core::FacetOrder::KeyDesc,
            _ => obj_core::FacetOrder::CountDesc,
        };
        request.offset = self.offset;
        request.limit = usize::try_from(self.limit.unwrap_or(100)).unwrap_or(usize::MAX);
        Some(request)
    }

    /// Returns true if the caller passed flags that only make sense for ad-hoc `--path` loading.
    pub fn has_adhoc_collection_flags(&self) -> bool {
        self.recursive
            || self.no_recurse
            || !self.ext.is_empty()
            || !self.index_field.is_empty()
            || self.no_fts
    }

    /// Returns true if the caller explicitly activated schema validation or filtering.
    pub(crate) fn schema_requested(&self) -> bool {
        self.validate || self.schema.is_some() || self.schema_mode.is_some()
    }
    /// Validate mutually exclusive modes and required inputs before opening collections.
    pub fn validate(&self) -> Result<(), String> {
        self.validate_export()?;
        if self.validate
            && (self.tui
                || self.fields
                || self.facets.is_some()
                || self.query_file.is_some()
                || self.output.is_some())
        {
            return Err(
                "--validate conflicts with --tui, --fields, --facets, --query-file, and --output"
                    .into(),
            );
        }
        if let Some(tag) = self.tags.iter().find(|tag| !obj_core::is_valid_tag(tag)) {
            return Err(format!("invalid record tag {tag:?}"));
        }
        if self.facets.is_none()
            && (self.facet_null || self.facet_prefix.is_some() || self.facet_order.is_some())
        {
            return Err("facet options require --facets".into());
        }
        if !self.schema_requested()
            && (self.check_fs || self.strict_schema_tags || self.no_schema_scan)
        {
            return Err("schema options require --validate, --schema, or --schema-mode".into());
        }
        if self.config.is_some() && !self.path.is_empty() {
            return Err("--config cannot be combined with --path".into());
        }
        if self.config.is_some() && self.has_adhoc_collection_flags() {
            return Err(
                "--config cannot be combined with --recursive, --no-recurse, --ext, --index-field, or --no-fts"
                    .into(),
            );
        }
        if self.tui && self.query_file.is_some() {
            return Err("--tui cannot be combined with --query-file".into());
        }
        if self.query_file.is_some()
            && (self.query.is_some() || self.fts.is_some() || self.regex.is_some())
        {
            return Err("--query-file cannot be combined with [QUERY], --regex or --fts".into());
        }
        if self.workers == Some(0) {
            return Err("--workers must be at least 1".into());
        }
        if let Some(spec) = &self.sort {
            parse_sort_flags(spec)?;
        }
        if !self.tui
            && !self.schema_requested()
            && !self.fields
            && self.facets.is_none()
            && self.sort.is_none()
            && self.tags.is_empty()
            && self.query.is_none()
            && self.fts.is_none()
            && self.regex.is_none()
            && self.query_file.is_none()
            && !self.refresh
            && !self.rebuild
            && !self.compact
        {
            return Err(concat!(
                "missing query (pass [QUERY], --sort, --fts, --regex, --query-file, ",
                "--tui, --refresh, --rebuild, or --compact)",
            )
            .into());
        }
        Ok(())
    }

    fn validate_export(&self) -> Result<(), String> {
        if self.pretty && self.format != OutputFormat::Json {
            return Err("--pretty is only valid with `--format json`".into());
        }
        if self.envelope && !matches!(self.format, OutputFormat::Json | OutputFormat::Compact) {
            return Err(
                "--envelope is only valid with `--format json` or `--format compact`".into(),
            );
        }
        if self.relations_as_id
            && !matches!(self.format, OutputFormat::Json | OutputFormat::Compact)
        {
            return Err(
                "--relations-as-id is only valid with `--format json` or `--format compact`".into(),
            );
        }
        if self.format == OutputFormat::Json && self.query_file.is_some() {
            return Err("--format json cannot be combined with --query-file (use --format ndjson or --format compact)".into());
        }
        if self.tui && self.output.is_some() {
            return Err("--output cannot be combined with --tui".into());
        }
        Ok(())
    }
    /// Parse the optional `--sort` flag into ordered sort keys.
    pub fn parsed_sort(&self) -> Result<Vec<Sort>, String> {
        self.sort
            .as_deref()
            .map_or_else(|| Ok(Vec::new()), parse_sort_flags)
    }
}

/// Parse comma-separated sort keys, allowing commas inside quoted path components.
pub fn parse_sort_flags(spec: &str) -> Result<Vec<Sort>, String> {
    let mut keys = Vec::new();
    let mut start = 0;
    for end in separators(spec, b',').chain(std::iter::once(spec.len())) {
        keys.push(parse_sort_flag(&spec[start..end])?);
        start = end + 1;
    }
    Ok(keys)
}

/// Parse `--sort <path>[:asc|:desc]` into an `obj_core::Sort`.
pub fn parse_sort_flag(spec: &str) -> Result<Sort, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("--sort value cannot be empty".into());
    }
    let (raw_path, direction) = if let Some((left, right)) = split_sort_suffix(trimmed) {
        let dir = if right.eq_ignore_ascii_case("asc") {
            SortDirection::Ascending
        } else if right.eq_ignore_ascii_case("desc") {
            SortDirection::Descending
        } else {
            return Err(format!(
                "invalid sort direction `{right}` in `--sort {spec}` (expected `asc` or `desc`)"
            ));
        };
        (left, dir)
    } else {
        (trimmed, SortDirection::Ascending)
    };
    let path = obj_core::Target::from_str(raw_path)
        .map_err(|err| format!("invalid sort path `{raw_path}`: {err}"))?;
    assert!(!raw_path.is_empty());
    Ok(Sort {
        path,
        direction,
        collation: None,
    })
}

/// Split a trailing `:asc` / `:desc` (or `:word`) outside bracket-quoted keys.
fn split_sort_suffix(spec: &str) -> Option<(&str, &str)> {
    let colon = separators(spec, b':').last()?;
    Some((spec[..colon].trim_end(), spec[colon + 1..].trim()))
}

fn separators(spec: &str, delimiter: u8) -> impl Iterator<Item = usize> + '_ {
    let mut in_quote: Option<u8> = None;
    let mut escaped = false;
    let mut bracket_depth = 0usize;
    spec.bytes().enumerate().filter_map(move |(idx, byte)| {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == q {
                in_quote = None;
            }
            return None;
        }
        match byte {
            b'"' | b'\'' => in_quote = Some(byte),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b if b == delimiter && bracket_depth == 0 => return Some(idx),
            _ => {}
        }
        None
    })
}

#[cfg(test)]
#[path = "args.test.rs"]
mod tests;
