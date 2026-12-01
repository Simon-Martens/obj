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
        let direct = if args.query.is_some() || args.fts.is_some() {
            let display = match (&args.fts, &args.query) {
                (Some(fts), Some(q)) => format!("--fts {fts:?} && {q}"),
                (Some(fts), None) => format!("--fts {fts:?}"),
                (None, Some(q)) => q.clone(),
                (None, None) => unreachable!(),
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

/// Build an `obj_core::Query` from optional filter text, optional `--fts` text, case sensitivity,
/// optional explicit `--sort`, and pagination.
pub fn build_query(
    filter_text: Option<&str>,
    fts_text: Option<&str>,
    case_sensitive: bool,
    explicit_sort: Option<Sort>,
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
    if let Some(sort) = explicit_sort {
        if query.sort.is_some() {
            return Err(
                "cannot combine `--sort` with an inline `SORT BY` clause in the query".into(),
            );
        }
        query.sort = Some(sort);
    }
    query.offset = offset;
    query.limit = limit;
    Ok(query)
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
        let mut targets = Vec::with_capacity(selected_names.len());
        for name in selected_names {
            let col = self
                .index
                .collection(name)
                .ok_or_else(|| format!("unknown collection `{name}`"))?;
            targets.push((name.as_str(), col));
        }
        execute_on_collections(&targets, query, delivery).await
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

/// Execute `query` across one or more named collections, merging unsorted or sorted results.
pub async fn execute_on_collections(
    collections: &[(&str, &FileCollection<JsonLoader>)],
    query: &Query<'static>,
    delivery: FileDelivery,
) -> Result<ExecutedQuery, String> {
    assert!(!collections.is_empty());
    if collections.len() == 1 {
        let (name, col) = collections[0];
        return execute_single(name, col, query, delivery).await;
    }
    let started = Instant::now();
    let mut explanations = Vec::with_capacity(collections.len());
    for &(name, col) in collections {
        let exp = col
            .explain(query)
            .map_err(|err| format!("collection `{name}`: {err}"))?;
        explanations.push((name.to_owned(), exp));
    }
    if let Some(sort) = &query.sort {
        execute_multi_sorted(collections, query, sort, delivery, explanations, started).await
    } else {
        execute_multi_unsorted(collections, query, delivery, explanations, started).await
    }
}

async fn execute_single(
    name: &str,
    col: &FileCollection<JsonLoader>,
    query: &Query<'static>,
    delivery: FileDelivery,
) -> Result<ExecutedQuery, String> {
    let explanation = col
        .explain(query)
        .map_err(|err| format!("collection `{name}`: {err}"))?;
    let mut hits = Vec::new();
    let shared = Arc::new(query.clone());
    let summary = col
        .execute(shared, delivery, |res| {
            let value = res
                .record
                .map(Value::from_record)
                .transpose()
                .map_err(|err| err.to_string())?;
            hits.push(OwnedHit {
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
        .map_err(|err| format!("collection `{name}`: {err}"))?;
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
    collections: &[(&str, &FileCollection<JsonLoader>)],
    query: &Query<'static>,
    delivery: FileDelivery,
    explanations: Vec<(String, Explanation)>,
    started: Instant,
) -> Result<ExecutedQuery, String> {
    let mut hits = Vec::new();
    let mut total = 0u64;
    let mut remaining_offset = query.offset;
    let mut remaining_limit = query.limit;
    let mut complete = true;
    let mut first_hit_ns = None;
    let mut io = AggregatedIo::default();

    for &(name, col) in collections {
        let mut sub_query = query.clone();
        sub_query.offset = remaining_offset;
        sub_query.limit = remaining_limit;
        let sub_delivery = if remaining_limit == Some(0) {
            FileDelivery::Locator
        } else {
            delivery
        };
        let summary = col
            .execute(Arc::new(sub_query), sub_delivery, |res| {
                first_hit_ns.get_or_insert_with(|| started.elapsed().as_nanos());
                let value = res
                    .record
                    .map(Value::from_record)
                    .transpose()
                    .map_err(|err| err.to_string())?;
                hits.push(OwnedHit {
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
            .map_err(|err| format!("collection `{name}`: {err}"))?;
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
    collections: &[(&str, &FileCollection<JsonLoader>)],
    query: &Query<'static>,
    sort: &Sort,
    delivery: FileDelivery,
    explanations: Vec<(String, Explanation)>,
    started: Instant,
) -> Result<ExecutedQuery, String> {
    let per_col_limit = query.limit.map(|lim| query.offset.saturating_add(lim));
    let keep_bytes = matches!(delivery, FileDelivery::Bytes | FileDelivery::BytesAndRecord);
    let keep_value = matches!(
        delivery,
        FileDelivery::Record | FileDelivery::BytesAndRecord
    );
    // Request structured record delivery so sort keys are extracted directly without re-parsing.
    let fetch_delivery = if per_col_limit == Some(0) {
        FileDelivery::Locator
    } else if keep_bytes {
        FileDelivery::BytesAndRecord
    } else {
        FileDelivery::Record
    };
    let mut ranked: Vec<(Option<Value>, usize, OwnedHit)> = Vec::new();
    let mut total = 0u64;
    let mut complete = true;
    let mut io = AggregatedIo::default();

    for (col_idx, &(name, col)) in collections.iter().enumerate() {
        let mut sub_query = query.clone();
        sub_query.offset = 0;
        sub_query.limit = per_col_limit;
        let summary = col
            .execute(Arc::new(sub_query), fetch_delivery, |res| {
                let (key, value) = match res.record {
                    Some(record) if keep_value => {
                        let val = Value::from_record(record).map_err(|err| err.to_string())?;
                        let key = val.get(&sort.path).cloned();
                        (key, Some(val))
                    }
                    Some(record) => {
                        let key =
                            extract_field(record, &sort.path).map_err(|err| err.to_string())?;
                        (key, None)
                    }
                    None => (None, None),
                };
                let payload = keep_bytes
                    .then(|| res.payload.map(|b| b.to_vec()))
                    .flatten();
                ranked.push((
                    key,
                    col_idx,
                    OwnedHit {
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
            .map_err(|err| format!("collection `{name}`: {err}"))?;
        total += summary.total;
        complete &= summary.complete;
        io.add_summary(&summary);
    }

    let descending = sort.direction == SortDirection::Descending;
    ranked.sort_by(|(ka, ca, ha), (kb, cb, hb)| {
        Value::compare_scalar(ka.as_ref(), kb.as_ref(), descending)
            .then_with(|| ca.cmp(cb))
            .then_with(|| ha.ordinal.cmp(&hb.ordinal))
    });

    let start = usize::try_from(query.offset).unwrap_or(usize::MAX);
    let hits: Vec<OwnedHit> = match query.limit {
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

#[cfg(test)]
#[path = "runner.test.rs"]
mod tests;
