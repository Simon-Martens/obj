//! Workspace opening/building, query construction, and single/multi-collection execution.

use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use obj_core::diagnostics::Explanation;
use obj_core::ingestion::{FileVersion, RecordHandle};
use obj_core::{
    CaseSensitivity, CompactPolicy, CompactSummary, FileCollection, FileDelivery, FileQuerySummary,
    OpenError, Query, RefreshSummary, Sort, SortDirection, Term, Value, extract_field,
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

/// Owned search hit collected from one `FileCollection::execute` call.
#[derive(Clone, Debug)]
pub struct OwnedHit {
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
    fn add_summary(&mut self, s: &FileQuerySummary) {
        self.candidates_scanned += s.candidates_scanned;
        self.scan_files_opened += s.scan_files_opened;
        self.delivery_files_opened += s.delivery_files_opened;
        self.payload_bytes_reused += s.payload_bytes_reused;
        self.payload_bytes_read += s.payload_bytes_read;
    }
}

/// Complete outcome of executing one query across one or more collections.
#[derive(Clone, Debug)]
pub struct ExecutedQuery {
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
        let direct = if args.sort.is_some()
            || args.facets.is_some()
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
        pattern: pattern.to_owned(),
        flags: obj_core::RegexFlags {
            case_insensitive: !case_sensitive,
            ..Default::default()
        },
    }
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
                && let Term::Fts { case, .. } = &mut parsed.terms[0]
            {
                *case = CaseSensitivity::Insensitive;
            }
            parsed
        }
        None => Query::default(),
    };
    if let Some(needle) = fts_text.filter(|s| !s.is_empty()) {
        query.terms.push(Term::Fts {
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
    pub config: WorkspaceConfig,
    pub index: JsonIndex,
    pub startup_mode: StartupMode,
    pub startup_ns: u128,
    pub refreshed: Vec<(String, RefreshSummary)>,
    pub compacted: Vec<(String, CompactSummary)>,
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
        let started = Instant::now();
        let (mut index, startup_mode) = if let Some(cache_dir) = &config.cache_dir {
            let opened = if do_rebuild {
                None
            } else {
                try_open_matching_cache(&config, cache_dir)?
            };
            match opened {
                Some(opened) => (opened, StartupMode::OpenedCache),
                None => {
                    let built = build_index(&config).await?;
                    let had_cache = cache_dir.join("index.bin").exists();
                    built
                        .save(cache_dir)
                        .map_err(|err| format!("save index {}: {err}", cache_dir.display()))?;
                    let mode = if had_cache || do_rebuild {
                        StartupMode::RebuiltCache
                    } else {
                        StartupMode::BuiltAndSaved
                    };
                    (built, mode)
                }
            }
        } else {
            (build_index(&config).await?, StartupMode::BuiltInMemory)
        };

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
            config,
            index,
            startup_mode,
            startup_ns: started.elapsed().as_nanos(),
            refreshed,
            compacted,
        })
    }

    /// Execute a query across `selected_names` using the requested delivery mode.
    pub async fn execute(
        &self,
        selected_names: &[String],
        query: &Query<'static>,
        delivery: FileDelivery,
    ) -> Result<ExecutedQuery, String> {
        self.execute_cancellable(
            selected_names,
            query,
            delivery,
            &obj_core::CancelToken::none(),
        )
        .await
        .map_err(|err| err.to_string())
    }

    pub async fn execute_cancellable(
        &self,
        selected_names: &[String],
        query: &Query<'static>,
        delivery: FileDelivery,
        cancel: &obj_core::CancelToken,
    ) -> Result<ExecutedQuery, RunError> {
        self.execute_with_options(selected_names, query, delivery, None, cancel)
            .await
    }
    pub async fn execute_with_options(
        &self,
        selected_names: &[String],
        query: &Query<'static>,
        delivery: FileDelivery,
        evidence: Option<obj_core::EvidenceOptions>,
        cancel: &obj_core::CancelToken,
    ) -> Result<ExecutedQuery, RunError> {
        let mut targets = Vec::with_capacity(selected_names.len());
        for name in selected_names {
            let col = self
                .index
                .collection(name)
                .ok_or_else(|| format!("unknown collection `{name}`"))?;
            targets.push((name.as_str(), col));
        }
        execute_on_collections_with_options(&targets, query, delivery, evidence, cancel).await
    }
}

/// Try opening `cache_dir`; returns `Ok(None)` when missing or stale relative to `config`.
fn try_open_matching_cache(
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
        Err(OpenError::Io(msg)) => {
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
        if col.settings() != &spec.settings {
            return Ok(None);
        }
    }
    Ok(Some(opened))
}

async fn build_index(config: &WorkspaceConfig) -> Result<JsonIndex, String> {
    let mut index = JsonIndex::new();
    for spec in &config.collections {
        let loader = spec.make_loader()?;
        index
            .build_collection(
                spec.name.clone(),
                loader,
                spec.settings.clone(),
                config.build_options,
            )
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

fn collection_error(name: &str, err: obj_core::ExecuteError<String>) -> RunError {
    match err {
        obj_core::ExecuteError::Query(obj_core::Error::Cancelled) => RunError::Cancelled,
        err => RunError::Failed(format!("collection `{name}`: {err}")),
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
    execute_on_collections_with_options(collections, query, delivery, None, cancel).await
}
pub(crate) async fn execute_on_collections_with_options(
    collections: &[(&str, &FileCollection<JsonLoader>)],
    query: &Query<'static>,
    delivery: FileDelivery,
    evidence: Option<obj_core::EvidenceOptions>,
    cancel: &obj_core::CancelToken,
) -> Result<ExecutedQuery, RunError> {
    check_query(cancel)?;
    assert!(!collections.is_empty());
    if collections.len() == 1 {
        let (name, col) = collections[0];
        return execute_single(cancel, name, col, query, delivery, evidence).await;
    }
    let merged = freeze_clock(query);
    let query = &merged;
    let started = Instant::now();
    let mut explanations = Vec::with_capacity(collections.len());
    for &(name, col) in collections {
        check_query(cancel)?;
        let exp = col
            .explain(query)
            .map_err(|err| format!("collection `{name}`: {err}"))?;
        explanations.push((name.to_owned(), exp));
    }
    if !query.sort.is_empty() {
        execute_multi_sorted(
            cancel,
            collections,
            query,
            evidence,
            delivery,
            explanations,
            started,
        )
        .await
    } else {
        execute_multi_unsorted(
            cancel,
            collections,
            query,
            delivery,
            evidence,
            explanations,
            started,
        )
        .await
    }
}

async fn execute_local<'a>(
    col: &'a FileCollection<JsonLoader>,
    query: Arc<Query<'static>>,
    delivery: FileDelivery,
    evidence: Option<obj_core::EvidenceOptions>,
    cancel: &obj_core::CancelToken,
    emit: impl for<'b> FnMut(obj_core::FileResult<'a, 'b>) -> Result<(), String>,
) -> Result<FileQuerySummary, obj_core::ExecuteError<String>> {
    if let Some(options) = evidence {
        col.execute_with_evidence_cancellable(query, delivery, options, cancel, emit)
            .await
    } else {
        col.execute_cancellable(query, delivery, cancel, emit).await
    }
}
async fn execute_single(
    cancel: &obj_core::CancelToken,
    name: &str,
    col: &FileCollection<JsonLoader>,
    query: &Query<'static>,
    delivery: FileDelivery,
    evidence: Option<obj_core::EvidenceOptions>,
) -> Result<ExecutedQuery, RunError> {
    let explanation = col
        .explain(query)
        .map_err(|err| format!("collection `{name}`: {err}"))?;
    let mut hits = Vec::new();
    let shared = Arc::new(query.clone());
    let summary = execute_local(col, shared, delivery, evidence, cancel, |res| {
        let value = res
            .record
            .map(Value::from_record)
            .transpose()
            .map_err(|err| err.to_string())?;
        hits.push(OwnedHit {
            evidence: res.evidence,
            collection: name.to_owned(),
            id: res.hit.id.to_owned(),
            handle: res.hit.handle,
            ordinal: res.hit.ordinal,
            path: res.hit.path.to_path_buf(),
            range: res.hit.range,
            version: res.hit.version,
            payload: res.payload.map(|b| b.to_vec()),
            value,
        });
        Ok::<_, String>(())
    })
    .await
    .map_err(|err| collection_error(name, err))?;
    let mut io = AggregatedIo::default();
    io.add_summary(&summary);
    Ok(ExecutedQuery {
        hits,
        total: summary.total,
        emitted: summary.emitted,
        complete: summary.complete,
        elapsed_ns: summary.elapsed_ns,
        first_hit_ns: summary.first_hit_ns,
        io,
        explanations: vec![(name.to_owned(), explanation)],
    })
}

async fn execute_multi_unsorted(
    cancel: &obj_core::CancelToken,
    collections: &[(&str, &FileCollection<JsonLoader>)],
    query: &Query<'static>,
    delivery: FileDelivery,
    evidence: Option<obj_core::EvidenceOptions>,
    explanations: Vec<(String, Explanation)>,
    started: Instant,
) -> Result<ExecutedQuery, RunError> {
    let mut hits = Vec::new();
    let mut total = 0u64;
    let mut remaining_offset = query.offset;
    let mut remaining_limit = query.limit;
    let mut complete = true;
    let mut first_hit_ns = None;
    let mut io = AggregatedIo::default();

    for &(name, col) in collections {
        check_query(cancel)?;
        let mut sub_query = query.clone();
        sub_query.offset = remaining_offset;
        sub_query.limit = remaining_limit;
        let sub_delivery = if remaining_limit == Some(0) {
            FileDelivery::Locator
        } else {
            delivery
        };
        let summary = execute_local(
            col,
            Arc::new(sub_query),
            sub_delivery,
            evidence,
            cancel,
            |res| {
                first_hit_ns.get_or_insert_with(|| started.elapsed().as_nanos());
                let value = res
                    .record
                    .map(Value::from_record)
                    .transpose()
                    .map_err(|err| err.to_string())?;
                hits.push(OwnedHit {
                    evidence: res.evidence,
                    collection: name.to_owned(),
                    id: res.hit.id.to_owned(),
                    handle: res.hit.handle,
                    ordinal: res.hit.ordinal,
                    path: res.hit.path.to_path_buf(),
                    range: res.hit.range,
                    version: res.hit.version,
                    payload: res.payload.map(|b| b.to_vec()),
                    value,
                });
                Ok::<_, String>(())
            },
        )
        .await
        .map_err(|err| collection_error(name, err))?;
        total += summary.total;
        complete &= summary.complete;
        io.add_summary(&summary);
        remaining_offset = remaining_offset.saturating_sub(summary.total);
        if let Some(limit) = remaining_limit.as_mut() {
            *limit = limit.saturating_sub(summary.emitted);
        }
    }

    let emitted = hits.len() as u64;
    Ok(ExecutedQuery {
        hits,
        total,
        emitted,
        complete,
        elapsed_ns: started.elapsed().as_nanos(),
        first_hit_ns,
        io,
        explanations,
    })
}

async fn execute_multi_sorted(
    cancel: &obj_core::CancelToken,
    collections: &[(&str, &FileCollection<JsonLoader>)],
    query: &Query<'static>,
    evidence: Option<obj_core::EvidenceOptions>,
    delivery: FileDelivery,
    explanations: Vec<(String, Explanation)>,
    started: Instant,
) -> Result<ExecutedQuery, RunError> {
    let sorts = &query.sort;
    let collators = sorts
        .iter()
        .map(|s| {
            s.collation
                .as_ref()
                .map(obj_core::CompiledCollation::compile)
                .transpose()
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    let per_col_limit = query.limit.map(|lim| query.offset.saturating_add(lim));
    let keep_bytes = matches!(delivery, FileDelivery::Bytes | FileDelivery::BytesAndRecord);
    let keep_value = matches!(
        delivery,
        FileDelivery::Record | FileDelivery::BytesAndRecord
    );
    // Request structured record delivery so sort keys are extracted directly without re-parsing.
    let fetch_delivery = if per_col_limit == Some(0) {
        FileDelivery::Locator
    } else if sorts.iter().all(|s| s.path.metadata().is_some()) {
        delivery
    } else if keep_bytes {
        FileDelivery::BytesAndRecord
    } else {
        FileDelivery::Record
    };
    let mut ranked: Vec<(Vec<Option<Value>>, usize, OwnedHit)> = Vec::new();
    let mut total = 0u64;
    let mut complete = true;
    let mut io = AggregatedIo::default();

    for (col_idx, &(name, col)) in collections.iter().enumerate() {
        check_query(cancel)?;
        let mut sub_query = query.clone();
        sub_query.offset = 0;
        sub_query.limit = per_col_limit;
        let summary = col
            .execute_cancellable(Arc::new(sub_query), fetch_delivery, cancel, |res| {
                let key = sorts
                    .iter()
                    .map(|sort| match &sort.path {
                        obj_core::Target::Data(path) => {
                            extract_field(res.record.expect("requested structured sort key"), path)
                                .map(|v| v.map(|v| col.settings().field_type(path).sort_value(v)))
                        }
                        obj_core::Target::Metadata(field) => col
                            .metadata_value(*field, &res.hit)
                            .map(|v| (v != Value::Null).then_some(v)),
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?;
                let value = if keep_value {
                    res.record
                        .map(Value::from_record)
                        .transpose()
                        .map_err(|e| e.to_string())?
                } else {
                    None
                };
                let payload = keep_bytes
                    .then(|| res.payload.map(|b| b.to_vec()))
                    .flatten();
                ranked.push((
                    key,
                    col_idx,
                    OwnedHit {
                        evidence: None,
                        collection: name.to_owned(),
                        id: res.hit.id.to_owned(),
                        handle: res.hit.handle,
                        ordinal: res.hit.ordinal,
                        path: res.hit.path.to_path_buf(),
                        range: res.hit.range,
                        version: res.hit.version,
                        payload,
                        value,
                    },
                ));
                Ok::<_, String>(())
            })
            .await
            .map_err(|err| collection_error(name, err))?;
        total += summary.total;
        complete &= summary.complete;
        io.add_summary(&summary);
    }

    sort_cancellable(&mut ranked, cancel, |(ka, ca, ha), (kb, cb, hb)| {
        ka.iter()
            .zip(kb)
            .zip(sorts)
            .zip(&collators)
            .map(|(((a, b), s), c)| {
                compare_sort_values(a.as_ref(), b.as_ref(), s.direction, c.as_ref())
            })
            .find(|o| !o.is_eq())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| ca.cmp(cb))
            .then_with(|| ha.ordinal.cmp(&hb.ordinal))
    })?;

    let start = usize::try_from(query.offset).unwrap_or(usize::MAX);
    // A primary group can become tied only after merging the per-collection pages.
    if sorts.len() > 1 {
        let page_end = start.saturating_add(
            query
                .limit
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(usize::MAX),
        );
        let mut group_start = 0;
        for group in ranked.chunk_by(|a, b| {
            compare_sort_values(
                a.0[0].as_ref(),
                b.0[0].as_ref(),
                sorts[0].direction,
                collators[0].as_ref(),
            )
            .is_eq()
        }) {
            let group_end = group_start + group.len();
            if group_start < page_end && group_end > start && group.len() > 1 {
                for (i, (keys, _, hit)) in group.iter().enumerate() {
                    if i.is_multiple_of(64) {
                        check_query(cancel)?;
                    }
                    if keys
                        .iter()
                        .skip(1)
                        .any(|key| matches!(key, Some(Value::Array(_) | Value::Object(_))))
                    {
                        return Err(obj_core::Error::ContainerSortKey {
                            ordinal: hit.ordinal,
                        }
                        .to_string()
                        .into());
                    }
                }
            }
            group_start = group_end;
        }
    }
    let mut hits: Vec<OwnedHit> = match query.limit {
        Some(limit) => ranked
            .into_iter()
            .skip(start)
            .take(usize::try_from(limit).unwrap_or(usize::MAX))
            .map(|(_, _, hit)| hit)
            .collect(),
        None => ranked
            .into_iter()
            .skip(start)
            .map(|(_, _, hit)| hit)
            .collect(),
    };
    if let Some(options) = evidence {
        for &(name, col) in collections {
            let mut winners = hits
                .iter_mut()
                .filter(|h| h.collection == name)
                .collect::<Vec<_>>();
            if winners.is_empty() {
                continue;
            }
            let handles = winners.iter().map(|h| h.handle).collect::<Vec<_>>();
            let mut iter = winners.iter_mut();
            let summary = col
                .collect_page_evidence(query, &handles, options, cancel, |e| {
                    iter.next().expect("one result per handle").evidence = Some(e);
                    Ok::<_, String>(())
                })
                .await
                .map_err(|e| collection_error(name, e))?;
            io.add_summary(&summary);
        }
    }
    let emitted = hits.len() as u64;
    let elapsed_ns = started.elapsed().as_nanos();
    let first_hit_ns = (emitted > 0).then_some(elapsed_ns);
    Ok(ExecutedQuery {
        hits,
        total,
        emitted,
        complete,
        elapsed_ns,
        first_hit_ns,
        io,
        explanations,
    })
}

/// Heap-sort the combined collection page. Each sift takes at most log2(len) comparisons.
fn sort_cancellable<T>(
    rows: &mut [T],
    cancel: &obj_core::CancelToken,
    compare: impl Fn(&T, &T) -> std::cmp::Ordering,
) -> Result<(), RunError> {
    let sift = |rows: &mut [T], mut root: usize| {
        while root < rows.len() / 2 {
            let left = 2 * root + 1;
            let right = left + 1;
            let child = if right < rows.len() && compare(&rows[left], &rows[right]).is_lt() {
                right
            } else {
                left
            };
            if !compare(&rows[root], &rows[child]).is_lt() {
                break;
            }
            rows.swap(root, child);
            root = child;
        }
    };
    check_query(cancel)?;
    for root in (0..rows.len() / 2).rev() {
        if root.is_multiple_of(64) {
            check_query(cancel)?;
        }
        sift(rows, root);
    }
    for end in (1..rows.len()).rev() {
        if end.is_multiple_of(64) {
            check_query(cancel)?;
        }
        rows.swap(0, end);
        sift(&mut rows[..end], 0);
    }
    check_query(cancel)
}

#[cfg(test)]
#[path = "runner.test.rs"]
mod tests;

/// Compare present nulls as scalar keys while keeping missing values last in either direction.
fn compare_sort_values(
    left: Option<&Value>,
    right: Option<&Value>,
    direction: SortDirection,
    collation: Option<&obj_core::CompiledCollation>,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let descending = direction == SortDirection::Descending;
    match (left, right) {
        (None, None) | (Some(Value::Null), Some(Value::Null)) => Ordering::Equal,
        (None, _) => Ordering::Greater,
        (_, None) => Ordering::Less,
        (Some(Value::Null), _) => {
            if descending {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (_, Some(Value::Null)) => {
            if descending {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (Some(Value::String(a)), Some(Value::String(b))) if let Some(c) = collation => {
            let order = c.compare(a, b);
            if descending { order.reverse() } else { order }
        }
        _ => Value::compare_scalar(left, right, descending),
    }
}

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
pub(crate) async fn collection_facets<'a>(
    collections: impl IntoIterator<Item = &'a FileCollection<JsonLoader>>,
    req: &obj_core::FacetRequest<'_>,
    cancel: &obj_core::CancelToken,
) -> Result<obj_core::FacetPage, obj_core::Error> {
    let mut targets = collections.into_iter().peekable();
    let mut pages = Vec::new();
    if let Some(first) = targets.next() {
        if targets.peek().is_none() {
            return first.facets_cancellable(req, cancel).await;
        }
        let scope = req.query.map(freeze_clock);
        let local = obj_core::FacetRequest {
            query: scope.as_ref(),
            offset: 0,
            limit: usize::MAX,
            order: obj_core::FacetOrder::KeyAsc,
            ..req.clone()
        };
        for col in std::iter::once(first).chain(targets) {
            pages.push(col.facets_cancellable(&local, cancel).await?);
        }
    }
    obj_core::FacetPage::merge(pages, req)
}
