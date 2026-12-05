//! Workspace opening/building, query construction, and single/multi-collection execution.

mod stream;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
#[cfg(feature = "tui")]
pub(crate) use stream::deliver_winner;
pub(crate) use stream::stream_with_schemas;
pub use stream::{StreamError, StreamQuerySummary, stream_on_index_with_options};

use obj_core::diagnostics::Explanation;
use obj_core::ingestion::{FileVersion, RecordHandle};
use obj_core::{
    CaseSensitivity, CompactPolicy, CompactSummary, FileCollection, FileDelivery,
    MultiQuerySummary, OpenError, Query, RefreshSummary, Sort, Term, Value,
};
use obj_loader_json::{JsonIndex, JsonLoader};

use crate::args::Arguments;
use crate::config::WorkspaceConfig;

/// How the workspace index was initialized at startup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartupMode {
    BuiltInMemory,
    BuiltAndSaved,
    OpenedCache,
    RebuiltCache,
}

impl StartupMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BuiltInMemory => "built_in_memory",
            Self::BuiltAndSaved => "built_and_saved",
            Self::OpenedCache => "opened_cache",
            Self::RebuiltCache => "rebuilt_cache",
        }
    }
}

/// Owned search hit collected from one `FileQuery` call.
#[derive(Clone, Debug)]
pub struct OwnedHit {
    pub validation: Option<obj_core::ValidationResult>,
    pub tags: Vec<String>,
    pub evidence: Option<obj_core::MatchEvidence>,
    pub collection: String,
    pub id: String,
    pub handle: RecordHandle,
    pub ordinal: u64,
    pub path: PathBuf,
    pub range: Range<u64>,
    pub version: FileVersion,
    pub payload: Option<Vec<u8>>,
    pub value: Option<Value>,
}

/// A malformed record returned in the separate raw result page.
#[derive(Clone, Debug)]
pub struct OwnedRawHit {
    pub evidence: Option<obj_core::MatchEvidence>,
    pub collection: String,
    pub id: String,
    pub handle: RecordHandle,
    pub ordinal: u64,
    pub path: PathBuf,
    pub range: Range<u64>,
    pub version: FileVersion,
    pub payload: Option<Vec<u8>>,
    pub error: Option<String>,
    pub failure_kind: Option<obj_core::ingestion::FailureKind>,
}

impl OwnedRawHit {
    fn from_result(name: &str, result: obj_core::RawFallbackResult<'_, '_>) -> Self {
        Self {
            evidence: result.evidence,
            collection: name.to_owned(),
            id: result.hit.id.to_owned(),
            handle: result.hit.handle,
            ordinal: result.hit.ordinal,
            path: result.hit.path.into_owned(),
            range: result.hit.range,
            version: result.hit.version,
            payload: result.payload.map(<[u8]>::to_vec),
            error: result.error.map(str::to_owned),
            failure_kind: result.failure_kind,
        }
    }
}

impl OwnedHit {
    fn from_result(name: &str, res: obj_core::FileResult<'_, '_>) -> Result<Self, String> {
        let value = res
            .record
            .map(Value::from_record)
            .transpose()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            validation: res.validation,
            tags: res.hit.tags.to_vec(),
            evidence: res.evidence,
            collection: name.to_owned(),
            id: res.hit.id.to_owned(),
            handle: res.hit.handle,
            ordinal: res.hit.ordinal,
            path: res.hit.path.into_owned(),
            range: res.hit.range,
            version: res.hit.version,
            payload: res.payload.map(<[u8]>::to_vec),
            value,
        })
    }
}
/// Aggregated I/O and scan counters summed across all queried collections.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AggregatedIo {
    pub candidates_scanned: u64,
    pub scan_files_opened: u64,
    pub delivery_files_opened: u64,
    pub payload_bytes_reused: u64,
    pub payload_bytes_read: u64,
}

impl AggregatedIo {
    fn from_multi(s: &MultiQuerySummary) -> Self {
        Self {
            candidates_scanned: s.candidates_scanned,
            scan_files_opened: s.scan_files_opened,
            delivery_files_opened: s.delivery_files_opened,
            payload_bytes_reused: s.payload_bytes_reused,
            payload_bytes_read: s.payload_bytes_read,
        }
    }
}

/// Complete outcome of executing one query across one or more collections.
#[derive(Clone, Debug)]
pub struct ExecutedQuery {
    pub raw_hits: Vec<OwnedRawHit>,
    pub raw_total: u64,
    pub raw_emitted: u64,
    pub hits: Vec<OwnedHit>,
    pub total: u64,
    pub emitted: u64,
    pub complete: bool,
    pub elapsed_ns: u128,
    pub first_hit_ns: Option<u128>,
    pub io: AggregatedIo,
    pub explanations: Vec<(String, Explanation)>,
}

/// One physical query request from direct args or `--query-file`.
#[derive(Clone, Debug)]
pub struct QueryRequest {
    pub display: String,
    pub filter: Option<String>,
    pub fts: Option<String>,
    pub line: Option<usize>,
}

/// Sequential source yielding either one direct query or physical lines from a file/stdin.
pub struct QueryLineSource {
    direct: Option<QueryRequest>,
    reader: Option<Box<dyn BufRead>>,
    line: usize,
    first_line: bool,
}

impl QueryLineSource {
    /// Open a direct query or `--query-file` (`-` for stdin).
    pub fn open(args: &Arguments) -> Result<Self, String> {
        if let Some(path) = &args.query_file {
            let reader: Box<dyn BufRead> = if path == "-" {
                Box::new(BufReader::new(io::stdin()))
            } else {
                let file = File::open(path).map_err(|err| format!("{path}: {err}"))?;
                Box::new(BufReader::new(file))
            };
            return Ok(Self {
                direct: None,
                reader: Some(reader),
                line: 0,
                first_line: true,
            });
        }
        let direct = if args.schema_requested()
            || args.sort.is_some()
            || args.facets.is_some()
            || !args.tags.is_empty()
            || args.query.is_some()
            || args.fts.is_some()
            || args.regex.is_some()
        {
            let option = if args.regex.is_some() {
                "--regex"
            } else {
                "--fts"
            };
            let display = match (args.fts.as_ref().or(args.regex.as_ref()), &args.query) {
                (Some(fts), Some(q)) => format!("{option} {fts:?} && {q}"),
                (Some(fts), None) => format!("{option} {fts:?}"),
                (None, Some(q)) => q.clone(),
                (None, None) => args
                    .sort
                    .as_ref()
                    .map(|s| format!("--sort {s}"))
                    .unwrap_or_default(),
            };
            Some(QueryRequest {
                display,
                filter: args.query.clone(),
                fts: args.fts.clone(),
                line: None,
            })
        } else {
            None
        };
        Ok(Self {
            direct,
            reader: None,
            line: 0,
            first_line: true,
        })
    }

    /// Yield the next non-empty query request, skipping blank lines in batch files.
    pub fn next_request(&mut self) -> Result<Option<QueryRequest>, String> {
        if let Some(req) = self.direct.take() {
            return Ok(Some(req));
        }
        let Some(reader) = &mut self.reader else {
            return Ok(None);
        };
        loop {
            let mut raw = String::new();
            let read = reader
                .read_line(&mut raw)
                .map_err(|err| format!("query file line {}: {err}", self.line + 1))?;
            if read == 0 {
                return Ok(None);
            }
            self.line += 1;
            if self.first_line {
                self.first_line = false;
                if let Some(stripped) = raw.strip_prefix('\u{feff}') {
                    raw = stripped.to_owned();
                }
            }
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            return Ok(Some(QueryRequest {
                display: trimmed.to_owned(),
                filter: Some(trimmed.to_owned()),
                fts: None,
                line: Some(self.line),
            }));
        }
    }
}

pub(crate) fn regex_term(pattern: &str, case_sensitive: bool) -> Term<'static> {
    Term::FtsRegex {
        index: None,
        pattern: pattern.to_owned(),
        flags: obj_core::RegexFlags {
            case_insensitive: !case_sensitive,
            ..Default::default()
        },
    }
}

/// Add exact tag predicates as independent conjunctions without parsing or interpolating names.
pub fn append_tag_filters(query: &mut Query<'static>, tags: &[String]) -> Result<(), String> {
    for tag in tags {
        if !obj_core::is_valid_tag(tag) {
            return Err(format!("invalid record tag {tag:?}"));
        }
        query.terms.push(obj_core::Term::Predicate {
            path: obj_core::Target::Metadata(obj_core::MetadataField::RecordTags),
            comparison: obj_core::Comparison::Eq,
            quantifier: obj_core::Quantifier::Any,
            operand: obj_core::Operand::Literal(obj_core::Literal::String(tag.clone().into())),
        });
    }
    Ok(())
}

/// Build an `obj_core::Query` from optional filter text, optional `--fts` text, case sensitivity,
/// optional explicit `--sort`, and pagination.
pub fn build_query(
    filter_text: Option<&str>,
    fts_text: Option<&str>,
    case_sensitive: bool,
    explicit_sort: Vec<Sort>,
    offset: u64,
    limit: Option<u64>,
) -> Result<Query<'static>, String> {
    let fts_case = if case_sensitive {
        CaseSensitivity::Sensitive
    } else {
        CaseSensitivity::Insensitive
    };
    let mut query = match filter_text.map(str::trim).filter(|s| !s.is_empty()) {
        Some(text) => {
            let mut parsed = Query::parse(text).map_err(|err| err.to_string())?;
            // Standalone quoted positional FTS literal follows the CLI's default case sensitivity.
            if !case_sensitive
                && parsed.terms.len() == 1
                && let Term::Fts {
                    case, index: None, ..
                } = &mut parsed.terms[0]
            {
                *case = CaseSensitivity::Insensitive;
            }
            parsed
        }
        None => Query::default(),
    };
    if let Some(needle) = fts_text.filter(|s| !s.is_empty()) {
        query.terms.push(Term::Fts {
            index: None,
            needle: needle.to_owned(),
            case: fts_case,
        });
    }
    if !explicit_sort.is_empty() {
        if !query.sort.is_empty() {
            return Err(
                "cannot combine `--sort` with an inline `SORT BY` clause in the query".into(),
            );
        }
        query.sort = explicit_sort;
    }
    query.offset = offset;
    query.limit = limit;
    Ok(query)
}

pub(crate) fn apply_default_collation(
    query: &mut Query,
    default: Option<&obj_core::SortCollation>,
) {
    if let Some(default) = default {
        for sort in &mut query.sort {
            sort.collation.get_or_insert_with(|| default.clone());
        }
    }
}

/// Opened or built multi-collection workspace with startup and lifecycle telemetry.
pub struct OpenedWorkspace {
    pub(crate) validation: Option<crate::schema::ActiveSchemas>,
    pub config: WorkspaceConfig,
    pub index: JsonIndex,
    pub startup_mode: StartupMode,
    pub startup_ns: u128,
    pub refreshed: Vec<(String, RefreshSummary)>,
    pub compacted: Vec<(String, CompactSummary)>,
}

#[derive(Clone, Copy)]
pub enum SectionEvidence {
    All(Option<obj_core::EvidenceOptions>),
    RawTable,
}

impl SectionEvidence {
    pub(crate) fn structured(self) -> Option<obj_core::EvidenceOptions> {
        match self {
            Self::All(options) => options,
            Self::RawTable => None,
        }
    }

    fn raw(self) -> Option<obj_core::EvidenceOptions> {
        match self {
            Self::All(options) => options,
            Self::RawTable => Some(obj_core::EvidenceOptions::default()),
        }
    }
}

impl From<Option<obj_core::EvidenceOptions>> for SectionEvidence {
    fn from(options: Option<obj_core::EvidenceOptions>) -> Self {
        Self::All(options)
    }
}

impl OpenedWorkspace {
    /// Open from cache if valid and matching `config` (unless `do_rebuild`), otherwise build fresh
    /// and save if a cache directory is configured.
    pub async fn open_or_build(
        config: WorkspaceConfig,
        do_refresh: bool,
        do_rebuild: bool,
        do_compact: bool,
    ) -> Result<Self, String> {
        Self::open_or_build_cancellable(
            config,
            do_refresh,
            do_rebuild,
            do_compact,
            &obj_core::CancelToken::none(),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Open a workspace, allowing cancellation while building a persistent cache.
    pub async fn open_or_build_cancellable(
        config: WorkspaceConfig,
        do_refresh: bool,
        do_rebuild: bool,
        do_compact: bool,
        cancel: &obj_core::CancelToken,
    ) -> Result<Self, RunError> {
        check_query(cancel)?;
        let started = Instant::now();
        let (mut index, startup_mode) = open_workspace_index(&config, do_rebuild, cancel).await?;
        config.set_metadata_roots(&mut index);
        let mut refreshed = Vec::new();
        let mut dirty_cache = false;
        if do_refresh && startup_mode == StartupMode::OpenedCache {
            for spec in &config.collections {
                let col = index
                    .collection_mut(&spec.name)
                    .expect("validated collection exists");
                let summary = col
                    .refresh()
                    .await
                    .map_err(|err| format!("refresh `{}`: {err}", spec.name))?;
                if summary.files_added > 0
                    || summary.files_updated > 0
                    || summary.files_removed > 0
                    || summary.files_metadata_only > 0
                {
                    dirty_cache = true;
                }
                refreshed.push((spec.name.clone(), summary));
            }
        }

        let mut compacted = Vec::new();
        if do_compact {
            for spec in &config.collections {
                let col = index
                    .collection_mut(&spec.name)
                    .expect("validated collection exists");
                let summary = col
                    .compact(CompactPolicy::default())
                    .await
                    .map_err(|err| format!("compact `{}`: {err}", spec.name))?;
                if summary.segments_rebuilt > 0 || summary.segments_after != summary.segments_before
                {
                    dirty_cache = true;
                }
                compacted.push((spec.name.clone(), summary));
            }
        }

        if dirty_cache && let Some(cache_dir) = &config.cache_dir {
            index
                .save(cache_dir)
                .map_err(|err| format!("save cache {}: {err}", cache_dir.display()))?;
        }

        Ok(Self {
            validation: None,
            config,
            index,
            startup_mode,
            startup_ns: started.elapsed().as_nanos(),
            refreshed,
            compacted,
        })
    }

    /// Start a query across the selected collections.
    pub fn query<'ws, 'sel, 'q>(
        &'ws self,
        selected: &'sel [String],
        query: &'q Query<'static>,
    ) -> WorkspaceQuery<'ws, 'sel, 'q> {
        WorkspaceQuery {
            workspace: self,
            selected,
            query,
            delivery: FileDelivery::Locator,
            evidence: None.into(),
            cancel: obj_core::CancelToken::none(),
        }
    }
}

/// Fluent query runner bound to an [`OpenedWorkspace`].
pub struct WorkspaceQuery<'ws, 'sel, 'q> {
    workspace: &'ws OpenedWorkspace,
    selected: &'sel [String],
    query: &'q Query<'static>,
    delivery: FileDelivery,
    evidence: SectionEvidence,
    cancel: obj_core::CancelToken,
}

impl WorkspaceQuery<'_, '_, '_> {
    /// Select which payloads to deliver.
    pub fn delivery(mut self, delivery: FileDelivery) -> Self {
        self.delivery = delivery;
        self
    }

    /// Configure match evidence for both result sections.
    pub fn evidence(self, options: Option<obj_core::EvidenceOptions>) -> Self {
        self.section_evidence(options.into())
    }

    pub(crate) fn section_evidence(mut self, evidence: SectionEvidence) -> Self {
        self.evidence = evidence;
        self
    }

    /// Attach a cooperative cancellation token.
    pub fn cancel(mut self, cancel: &obj_core::CancelToken) -> Self {
        self.cancel = cancel.clone();
        self
    }

    /// Execute against the selected collections.
    pub async fn run(self) -> Result<ExecutedQuery, RunError> {
        let names = self.selected.iter().map(String::as_str).collect::<Vec<_>>();
        execute_with_schemas(
            &self.workspace.index,
            &names,
            self.query,
            self.delivery,
            self.evidence,
            &self.cancel,
            self.workspace.validation.as_ref(),
        )
        .await
    }
}

/// Try opening `cache_dir`; returns `Ok(None)` when missing or stale relative to `config`.
pub(crate) fn try_open_matching_cache(
    config: &WorkspaceConfig,
    cache_dir: &std::path::Path,
) -> Result<Option<JsonIndex>, String> {
    let opened = match JsonIndex::open(cache_dir, config.build_options, config.cache_options) {
        Ok(idx) => idx,
        Err(
            OpenError::MissingCache
            | OpenError::IncompatibleVersion
            | OpenError::SchemaChanged
            | OpenError::CorruptCache(_),
        ) => return Ok(None),
        Err(OpenError::Io(msg) | OpenError::InvalidSettings(msg)) => {
            return Err(format!("open cache {}: {msg}", cache_dir.display()));
        }
    };
    if opened.len() != config.collections.len() {
        return Ok(None);
    }
    for spec in &config.collections {
        let Some(col) = opened.collection(&spec.name) else {
            return Ok(None);
        };
        use obj_core::IndexLoader;
        let mut stored = Vec::new();
        let mut requested = Vec::new();
        col.loader()
            .encode_config(&mut stored)
            .map_err(|e| e.to_string())?;
        spec.make_loader()?
            .encode_config(&mut requested)
            .map_err(|e| e.to_string())?;
        if stored != requested || col.settings() != &spec.settings {
            return Ok(None);
        }
    }
    Ok(Some(opened))
}

async fn open_workspace_index(
    config: &WorkspaceConfig,
    rebuild: bool,
    cancel: &obj_core::CancelToken,
) -> Result<(JsonIndex, StartupMode), RunError> {
    let Some(dir) = &config.cache_dir else {
        return Ok((build_index(config).await?, StartupMode::BuiltInMemory));
    };
    if !rebuild && let Some(index) = try_open_matching_cache(config, dir)? {
        return Ok((index, StartupMode::OpenedCache));
    }
    let had_cache = dir.join("index.bin").exists();
    let index = build_index_to_cache(config, dir, cancel).await?;
    let mode = if had_cache || rebuild {
        StartupMode::RebuiltCache
    } else {
        StartupMode::BuiltAndSaved
    };
    Ok((index, mode))
}

async fn build_index_to_cache(
    config: &WorkspaceConfig,
    cache_dir: &std::path::Path,
    cancel: &obj_core::CancelToken,
) -> Result<JsonIndex, RunError> {
    let map_error = |err: obj_core::Error| match err {
        obj_core::Error::Cancelled => RunError::Cancelled,
        err => RunError::Failed(err.to_string()),
    };
    let mut builder = JsonIndex::cache_builder(
        cache_dir,
        config.build_options,
        config.cache_options,
        cancel,
    )
    .map_err(map_error)?;
    for spec in &config.collections {
        spec.make_loader()?
            .build_into_cache(&mut builder, spec.name.clone())
            .await
            .map_err(|err| match map_error(err) {
                RunError::Failed(msg) => {
                    RunError::Failed(format!("build collection `{}`: {msg}", spec.name))
                }
                err => err,
            })?;
    }
    builder.finish().map_err(map_error)
}

async fn build_index(config: &WorkspaceConfig) -> Result<JsonIndex, String> {
    let mut index = JsonIndex::new();
    for spec in &config.collections {
        spec.make_loader()?
            .build_into(&mut index, spec.name.clone(), config.build_options)
            .await
            .map_err(|err| format!("build collection `{}`: {err}", spec.name))?;
    }
    assert_eq!(index.len(), config.collections.len());
    Ok(index)
}

/// Query cancellation has its own exit status and never becomes a TUI error message.
#[derive(Debug)]
pub enum RunError {
    Cancelled,
    Failed(String),
}

impl From<String> for RunError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => obj_core::Error::Cancelled.fmt(f),
            Self::Failed(s) => f.write_str(s),
        }
    }
}

fn check_query(cancel: &obj_core::CancelToken) -> Result<(), RunError> {
    cancel.check().map_err(|_| RunError::Cancelled)
}

fn map_execute_error(err: obj_core::ExecuteError<String>) -> RunError {
    match err {
        obj_core::ExecuteError::Query(obj_core::Error::Cancelled) => RunError::Cancelled,
        obj_core::ExecuteError::Query(err) => RunError::Failed(err.to_string()),
        obj_core::ExecuteError::Callback(msg) => RunError::Failed(msg),
    }
}

/// Execute `query` across one or more named collections, merging unsorted or sorted results.
pub async fn execute_on_collections(
    collections: &[(&str, &FileCollection<JsonLoader>)],
    query: &Query<'static>,
    delivery: FileDelivery,
) -> Result<ExecutedQuery, String> {
    execute_on_collections_cancellable(collections, query, delivery, &obj_core::CancelToken::none())
        .await
        .map_err(|err| err.to_string())
}

/// Execute across selected collections with one shared request token.
pub async fn execute_on_collections_cancellable(
    collections: &[(&str, &FileCollection<JsonLoader>)],
    query: &Query<'static>,
    delivery: FileDelivery,
    cancel: &obj_core::CancelToken,
) -> Result<ExecutedQuery, RunError> {
    execute_on_collections_with_options(collections, query, delivery, None.into(), cancel).await
}
pub(crate) async fn execute_on_collections_with_options(
    collections: &[(&str, &FileCollection<JsonLoader>)],
    query: &Query<'static>,
    delivery: FileDelivery,
    evidence: SectionEvidence,
    cancel: &obj_core::CancelToken,
) -> Result<ExecutedQuery, RunError> {
    let mut index = JsonIndex::new();
    for &(name, col) in collections {
        index.insert_collection(name, col.clone());
    }
    let names = collections
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>();
    execute_on_index_with_options(&index, &names, query, delivery, evidence, cancel).await
}

pub(crate) async fn execute_on_index_with_options(
    index: &JsonIndex,
    names: &[&str],
    query: &Query<'static>,
    delivery: FileDelivery,
    evidence: SectionEvidence,
    cancel: &obj_core::CancelToken,
) -> Result<ExecutedQuery, RunError> {
    execute_with_schemas(index, names, query, delivery, evidence, cancel, None).await
}

pub(crate) async fn execute_with_schemas(
    index: &JsonIndex,
    names: &[&str],
    query: &Query<'static>,
    delivery: FileDelivery,
    evidence: SectionEvidence,
    cancel: &obj_core::CancelToken,
    schemas: Option<&crate::schema::ActiveSchemas>,
) -> Result<ExecutedQuery, RunError> {
    check_query(cancel)?;
    assert!(!names.is_empty());
    let mut explanations = Vec::with_capacity(names.len());
    for &name in names {
        check_query(cancel)?;
        if index.collection(name).is_none() {
            return Err(format!("unknown collection `{name}`").into());
        }
        let exp = index
            .explain(name, query)
            .map_err(|err| format!("collection `{name}`: {err}"))?;
        explanations.push((name.to_owned(), exp));
    }
    let raw = obj_core::RawQueryOptions {
        offset: query.offset,
        limit: query.limit,
        evidence: evidence.raw(),
    };
    let mut hits = Vec::new();
    let mut raw_hits = Vec::new();
    let run = index.query_many(names, Arc::new(query.clone()));
    let run = if let Some(active) = schemas {
        run.schemas(active.schemas.clone(), active.options.clone())
    } else {
        run
    };
    let summary = run
        .delivery(delivery)
        .evidence_opt(evidence.structured())
        .raw(raw)
        .cancel(cancel)
        .try_for_each_with_raw(
            |res| {
                hits.push(OwnedHit::from_result(res.collection, res.result)?);
                Ok(())
            },
            |res| {
                raw_hits.push(OwnedRawHit::from_result(res.collection, res.result));
                Ok(())
            },
        )
        .await
        .map_err(map_execute_error)?;
    Ok(ExecutedQuery {
        hits,
        raw_hits,
        raw_total: summary.raw_total,
        raw_emitted: summary.raw_emitted,
        total: summary.total,
        emitted: summary.emitted,
        complete: summary.complete,
        elapsed_ns: summary.elapsed_ns,
        first_hit_ns: summary.first_hit_ns,
        io: AggregatedIo::from_multi(&summary),
        explanations,
    })
}

#[cfg(test)]
#[path = "runner.test.rs"]
mod tests;

/// Format a data path using the filter parser's round-trippable syntax.
pub fn format_field_path(path: &obj_core::Path) -> String {
    path.to_string()
}

fn freeze_clock<'a>(query: &Query<'a>) -> Query<'a> {
    let mut merged = query.clone();
    merged.now_utc_ns.get_or_insert_with(|| {
        obj_core::DatetimeKey::from_system_time(std::time::SystemTime::now()).0
    });
    merged
}

/// Merge complete local dictionaries before applying the global page.
pub(crate) async fn index_facets(
    index: &JsonIndex,
    names: &[String],
    req: &obj_core::FacetRequest<'_>,
    cancel: &obj_core::CancelToken,
) -> Result<obj_core::FacetPage, obj_core::Error> {
    if let [name] = names {
        return index.facets_cancellable(name, req, cancel).await;
    }
    let scope = req.query.map(freeze_clock);
    let local = obj_core::FacetRequest {
        query: scope.as_ref(),
        offset: 0,
        limit: usize::MAX,
        order: obj_core::FacetOrder::KeyAsc,
        ..req.clone()
    };
    let mut pages = Vec::new();
    for name in names {
        pages.push(index.facets_cancellable(name, &local, cancel).await?);
    }
    obj_core::FacetPage::merge(pages, req)
}
