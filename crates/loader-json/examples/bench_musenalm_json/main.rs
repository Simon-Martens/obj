//! Full file-backed run of the prototype's 150 Musenalm requests.
//! Pass `--build-only` to measure discovery and ingestion without running queries.
//! Pass `--delete-bench` to measure file tombstoning and compare 0% vs 10% tombstoned queries.
//! Pass `--refresh-bench` to measure no-op refresh, delta updates, and segment compaction.
//! Pass `--save-cache <dir>` to build all collections and persist their segments to disk.
//! Pass `--open-cache <dir>` to mmap-open all collections from disk and run the 150 queries.
//! Pass `--persist-incremental-bench <dir>` to measure cached open, 10-file update, delta save, and reopen.
//! Pass `--m5-bench <dir>` to measure cached open, no-op refresh, touch-50 hash refresh, and 10-file edit+save.
//! Compare five scanned pages with `--scan-bytes` (native) and `--scan-client` (client reads).
mod adapter;
#[path = "../musenalm/fixture.rs"]
mod fixture;
use obj_core::{
    BuildOptions, CacheOptions, CaseSensitivity, CompactPolicy, CompactSummary, DiscoveredFile,
    Error, FieldBackend, FileCollection, FileDelivery, FileLoader, FileMutation, FileQuerySummary,
    FtsBackend, OpenOutcome, Query, Record, RefreshSummary, Settings, Sort, SortDirection, Term,
    ingestion::{FileHit, FileInput, FileStatus, ScanQuery, ScanResult},
};
use obj_loader_json::JsonLoader;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    hint::black_box,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

/// Wall time in discovery, cumulative worker time, and file-open counts on the build/refresh path.
#[derive(Default)]
struct BuildTimes {
    discovery: OnceLock<Duration>,
    decode_ns: AtomicU64,
    insert_ns: AtomicU64,
    records_opens: AtomicU64,
}

/// Concurrent loader verification across the collections touched by one request.
#[derive(Default)]
struct ScanTimes {
    worker_ns: AtomicU64,
}

/// Time the callbacks while the production JSON loader supplies records and verifies candidates.
struct TimedLoader {
    json: JsonLoader,
    times: Arc<BuildTimes>,
    scans: Arc<ScanTimes>,
}
impl FileLoader for TimedLoader {
    type Scratch = String;
    fn path_order(&self) -> bool {
        self.json.path_order()
    }
    async fn discover(&self, sender: obj_core::ingestion::Discovery) -> Result<(), Error> {
        let start = Instant::now();
        let result = self.json.discover(sender).await;
        // Ignore Err on subsequent refresh() discovery calls so initial build time stays recorded.
        let _ = self.times.discovery.set(start.elapsed());
        result
    }
    async fn discover_metadata(&self) -> Result<Vec<DiscoveredFile>, Error> {
        self.json.discover_metadata().await
    }
    async fn records(
        &self,
        input: FileInput<'_>,
        scratch: &mut String,
        mut emit: impl FnMut(std::ops::Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        self.times.records_opens.fetch_add(1, Ordering::Relaxed);
        let start = Instant::now();
        self.json
            .records(input, scratch, |range, id, row| {
                let parsed = Instant::now();
                let result = emit(range, id, row);
                self.times
                    .insert_ns
                    .fetch_add(parsed.elapsed().as_nanos() as u64, Ordering::Relaxed);
                self.times
                    .decode_ns
                    .fetch_add((parsed - start).as_nanos() as u64, Ordering::Relaxed);
                result
            })
            .await
    }
    async fn scan(
        &self,
        query: ScanQuery<'_>,
        bytes: &[u8],
        scratch: &mut String,
    ) -> Result<ScanResult, Error> {
        let start = Instant::now();
        let result = self.json.scan(query, bytes, scratch).await;
        self.scans
            .worker_ns
            .fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        result
    }
}

/// Original case ID, scope, predicate, order and page.
#[derive(Deserialize)]
struct Case {
    id: String,
    collection: String,
    fts: Option<String>,
    filter: Option<String>,
    fts_fields: Vec<String>,
    sort: Vec<Order>,
    limit: u64,
    offset: u64,
    return_mode: String,
}
/// Requested ordering of one field.
#[derive(Deserialize)]
struct Order {
    field: String,
    descending: bool,
}
type Collections = BTreeMap<String, FileCollection<TimedLoader>>;
type BuildTimesMap = BTreeMap<String, Arc<BuildTimes>>;

/// Built Musenalm collections together with per-collection loader timings and build telemetry.
struct BuiltCollections {
    collections: Collections,
    times: BuildTimesMap,
    builds: Vec<Value>,
}

/// Translate the fixed manifest's native filter, leaving adapter predicates to the callback.
fn manifest_filter(c: &Case, post: bool) -> Option<&str> {
    match c.id.as_str() {
        // Q125 is already scoped to the pages collection by the manifest.
        "Q034" | "Q047" | "Q113" | "Q117" | "Q125" => None,
        // This half-open string range selects exactly the names starting with "Leip".
        "Q064" => Some(r#"name >= "Leip" && name < "Leiq""#),
        "Q080" => Some("data.description != null || data.description = null"),
        "Q108" => Some("data.gnd.preferredName != null || data.gnd.preferredName = null"),
        "Q085" => Some(r#"language[*] = "ger""#),
        "Q106" => Some("data = null"),
        "Q107" | "Q147" => Some("data != null"),
        "Q110" => Some("edit_fielddata = null"),
        "Q112" => Some("musenalm_deprecated = null"),
        "Q114" => Some("places[0] != null || places[0] = null"),
        "Q115" => Some("items[1] != null || items[1] = null"),
        "Q116" => Some("contributors[0] != null || contributors[0] = null"),
        "Q118" => Some("contributors[2] != null || contributors[2] = null"),
        "Q121" | "Q140" | "Q149" => Some("entries[2] != null || entries[2] = null"),
        "Q122" => Some("related_entries[0] != null || related_entries[0] = null"),
        "Q123" => Some("media[0] != null || media[0] = null"),
        // Loading the fixture schemas establishes the repository root for Q150.
        "Q150" => Some(concat!(
            r#"(edit_state = "Edited" || edit_state = "Review") && year >= 1800 && "#,
            "(places[0] != null || places[0] = null)",
        )),
        _ if post => None,
        _ => c.filter.as_deref(),
    }
}

fn prepare(c: &Case, post: Option<&adapter::Filter>) -> Result<Query<'static>, Error> {
    let filter = manifest_filter(c, post.is_some());
    let mut query = filter.map(Query::parse).transpose()?.unwrap_or_default();
    if let Some(predicate) = empty_array_predicate(c)? {
        query.terms.push(predicate);
    }
    if let Some(adapter::Filter::Text { needle, .. }) = post {
        query.terms.push(Term::Fts {
            needle: (*needle).into(),
            case: CaseSensitivity::Insensitive,
        });
    }
    if let Some(text) = &c.fts {
        if let Some(path) = c.fts_fields.first() {
            query.terms.push(obj_core::parse_filter(&format!(
                "{path} ~ {}",
                json!(text)
            ))?);
        } else {
            query.terms.push(Term::Fts {
                needle: text.clone(),
                case: CaseSensitivity::Sensitive,
            });
        }
    }
    if c.sort.len() == 1 {
        let order = &c.sort[0];
        query.sort = Some(Sort {
            path: order.field.parse()?,
            direction: if order.descending {
                SortDirection::Descending
            } else {
                SortDirection::Ascending
            },
        });
    }
    Ok(query)
}

fn empty_array_predicate(case: &Case) -> Result<Option<Term<'static>>, Error> {
    let field = match case.id.as_str() {
        "Q113" => "places",
        "Q117" => "contributors",
        _ => return Ok(None),
    };
    Ok(Some(Term::Predicate {
        path: field.parse()?,
        comparison: obj_core::Comparison::Eq,
        quantifier: obj_core::Quantifier::Any,
        operand: obj_core::Operand::Literal(obj_core::Literal::Array(Vec::new())),
    }))
}

fn deliver(
    c: &Case,
    hit: &FileHit<'_>,
    payload: Option<&[u8]>,
    client_read: bool,
) -> Result<(), Error> {
    match c.return_mode.as_str() {
        "bytes" if client_read => {
            black_box(fs::read(hit.path)?);
        }
        "bytes" => {
            black_box(payload.ok_or_else(|| Error::Reader("expected record bytes".into()))?);
        }
        "logical" => {
            black_box(adapter::document(payload)?);
        }
        "locator" => {
            black_box((hit.id, hit.path, hit.range.clone()));
        }
        mode => return Err(Error::Reader(format!("unknown return mode {mode}"))),
    }
    Ok(())
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.
}

/// End-to-end page counts and first-result latency across the selected collections.
struct Page<'a> {
    case: &'a Case,
    started: Instant,
    client_read: bool,
    total: u64,
    emitted: u64,
    first: Option<f64>,
}

impl Page<'_> {
    fn emit(&mut self, hit: &FileHit<'_>, payload: Option<&[u8]>) -> Result<(), Error> {
        deliver(self.case, hit, payload, self.client_read)?;
        self.first.get_or_insert_with(|| ms(self.started.elapsed()));
        self.emitted += 1;
        Ok(())
    }

    fn matched(&mut self, hit: &FileHit<'_>, payload: Option<&[u8]>) -> Result<(), Error> {
        if self.total >= self.case.offset && self.total - self.case.offset < self.case.limit {
            self.emit(hit, payload)?;
        }
        self.total += 1;
        Ok(())
    }

    async fn filtered(
        &mut self,
        col: &FileCollection<TimedLoader>,
        query: Arc<Query<'static>>,
        filter: &mut adapter::Filter,
    ) -> Result<FileQuerySummary, obj_core::ExecuteError<Error>> {
        col.execute(query, filter.delivery(), |r| {
            if filter.accepts(&r)? {
                self.matched(&r.hit, r.payload)?;
            }
            Ok(())
        })
        .await
    }

    async fn compound(
        &mut self,
        col: &FileCollection<TimedLoader>,
        query: Arc<Query<'static>>,
    ) -> Result<FileQuerySummary, obj_core::ExecuteError<Error>> {
        // All compound orders in the manifest return locators and have native predicates.
        let mut ranked = Vec::new();
        let summary = col
            .execute(query, FileDelivery::Bytes, |r| {
                let row = adapter::document(r.payload)?;
                ranked.push(adapter::RankedHit::new(r.hit, &row, &self.case.sort));
                Ok(())
            })
            .await?;
        adapter::compound(&mut ranked, self.case.sort[0].descending);
        for r in ranked
            .iter()
            .skip(self.case.offset as usize)
            .take(self.case.limit as usize)
        {
            self.emit(&r.hit, None)
                .map_err(obj_core::ExecuteError::Callback)?;
        }
        self.total += summary.total;
        Ok(summary)
    }

    async fn native(
        &mut self,
        col: &FileCollection<TimedLoader>,
        mut query: Arc<Query<'static>>,
    ) -> Result<FileQuerySummary, obj_core::ExecuteError<Error>> {
        // Global cases have no sort or offset. Keep counting after the global page fills.
        if self.case.collection == "*" {
            Arc::make_mut(&mut query).limit = Some(self.case.limit.saturating_sub(self.total));
        }
        let delivery = if self.case.return_mode == "locator" || self.client_read {
            FileDelivery::Locator
        } else {
            FileDelivery::Bytes
        };
        let executing = self.started.elapsed();
        let summary = col
            .execute(query, delivery, |r| {
                deliver(self.case, &r.hit, r.payload, self.client_read)?;
                if self.client_read || self.case.return_mode == "logical" {
                    self.first.get_or_insert_with(|| ms(self.started.elapsed()));
                }
                Ok(())
            })
            .await?;
        // For native delivery the core timestamp starts at execute. Include preceding collections.
        if self.first.is_none() {
            self.first = summary
                .first_hit_ns
                .map(|ns| ms(executing) + ns as f64 / 1e6);
        }
        self.emitted += summary.emitted;
        self.total += summary.total;
        Ok(summary)
    }
}

async fn run(
    c: &Case,
    collections: &Collections,
    client_read: bool,
) -> Result<Value, Box<dyn std::error::Error>> {
    let start = Instant::now();
    let mut post = adapter::Filter::for_case(&c.id)?;
    let mut query = prepare(c, post.as_ref())?;
    let planning = ms(start.elapsed());
    let lookup = matches!(c.id.as_str(), "Q034" | "Q047");
    let compound = c.sort.len() > 1;
    if !compound && post.is_none() {
        query.offset = c.offset;
        query.limit = Some(c.limit);
    }
    let query = Arc::new(query);
    let mut page = Page {
        case: c,
        started: start,
        client_read,
        first: None,
        emitted: 0,
        total: 0,
    };
    let mut candidates_scanned = 0;
    let mut scan_files_opened = 0;
    let mut delivery_files_opened = 0;
    let mut payload_bytes_reused = 0;
    let mut payload_bytes_read = 0;
    for (name, col) in collections {
        if c.collection != "*" && &c.collection != name {
            continue;
        }
        if lookup {
            let id = c.filter.as_ref().unwrap().split('"').nth(1).unwrap();
            for hit in col.catalog().metadata(id) {
                page.matched(&hit, None)?;
            }
            continue;
        }
        let summary = if compound {
            page.compound(col, query.clone()).await?
        } else if let Some(filter) = &mut post {
            page.filtered(col, query.clone(), filter).await?
        } else {
            page.native(col, query.clone()).await?
        };
        candidates_scanned += summary.candidates_scanned;
        scan_files_opened += summary.scan_files_opened;
        delivery_files_opened += summary.delivery_files_opened;
        payload_bytes_reused += summary.payload_bytes_reused;
        payload_bytes_read += summary.payload_bytes_read;
    }
    let elapsed = ms(start.elapsed());
    let route = match c.return_mode.as_str() {
        _ if lookup => "catalog",
        _ if compound => "client compound sort",
        _ if post.is_some() => "client filter",
        _ if client_read => "client read",
        "logical" => "client decode",
        _ => "native",
    };
    Ok(json!({
        "id": c.id, "route": route, "total": page.total, "emitted": page.emitted,
        "ms": elapsed, "prepare_ms": planning, "first_ms": page.first,
        "scan_candidates": candidates_scanned,
        "scan_files_opened": scan_files_opened, "delivery_files_opened": delivery_files_opened,
        "payload_bytes_read": payload_bytes_read, "payload_bytes_reused": payload_bytes_reused,
    }))
}

fn build_collections(
    runtime: &tokio::runtime::Runtime,
    schemas: Vec<(String, PathBuf, Settings)>,
    build: BuildOptions,
    scans: &Arc<ScanTimes>,
) -> Result<BuiltCollections, Box<dyn std::error::Error>> {
    let mut collections = Collections::new();
    let mut times_map = BuildTimesMap::new();
    let mut builds = Vec::new();
    for (name, path, settings) in schemas {
        let start = Instant::now();
        let times = Arc::new(BuildTimes::default());
        let loader = TimedLoader {
            json: JsonLoader::new(path)?,
            times: times.clone(),
            scans: scans.clone(),
        };
        let col = runtime.block_on(FileCollection::build(loader, settings, build))?;
        let elapsed = start.elapsed();
        let discover = *times.discovery.get().unwrap();
        builds.push(json!({
            "collection": name, "records": col.catalog().len(), "discovery_ms": ms(discover),
            "after_discovery_ms": ms(elapsed - discover),
            "worker_decode_ms": times.decode_ns.load(Ordering::Relaxed) as f64 / 1e6,
            "worker_insert_ms": times.insert_ns.load(Ordering::Relaxed) as f64 / 1e6,
            "total_ms": ms(elapsed),
        }));
        times_map.insert(name.clone(), times);
        collections.insert(name, col);
    }
    Ok(BuiltCollections {
        collections,
        times: times_map,
        builds,
    })
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = benchmark_options()?;
    let started = Instant::now();
    let runtime = tokio::runtime::Builder::new_multi_thread().build()?;
    let cases = benchmark_cases(options.scan_comparison)?;
    let counts: Value = serde_json::from_str(include_str!("counts.json"))?;
    let schemas = fixture::schemas()?;
    let setup_ms = ms(started.elapsed());
    let scans = Arc::new(ScanTimes::default());
    if let Some(persist) = options.persist {
        let pass = OpenPass {
            cases: &cases,
            counts: &counts,
            started,
            setup_ms,
        };
        return run_persist_mode(persist, &runtime, schemas, options.build, &scans, &pass);
    }
    let mut built = build_collections(&runtime, schemas, options.build, &scans)?;
    if options.build_only {
        println!(
            "{}",
            json!({"setup_ms":setup_ms, "builds":built.builds, "total_ms":ms(started.elapsed())})
        );
        return Ok(());
    }
    if options.delete_bench {
        return run_delete_bench(&runtime, &cases, &mut built.collections, &scans);
    }
    if options.refresh_bench {
        return run_refresh_bench(&runtime, &mut built.collections, &built.times);
    }
    let query_start = Instant::now();
    let mut results = Vec::new();
    for c in &cases {
        let mut sample = runtime
            .block_on(run(c, &built.collections, options.client_read))
            .map_err(|e| std::io::Error::other(format!("{}: {e}", c.id)))?;
        // Queries run sequentially and all scan workers have joined before counters are reset.
        sample["scan_worker_ms"] = json!(scans.worker_ns.swap(0, Ordering::Relaxed) as f64 / 1e6);
        validate_sample(c, &mut sample, &counts);
        results.push(sample);
    }
    let query_pass_ms = ms(query_start.elapsed());
    let total_ms = ms(started.elapsed());
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "setup_ms":setup_ms, "query_pass_ms":query_pass_ms, "total_ms":total_ms,
            "builds":built.builds, "queries":results
        }))?
    );
    Ok(())
}

const REMOVE_MICROBENCH_FILES: usize = 1_000;
const TOMBSTONE_STRIDE: usize = 10;

/// Aggregated timings and per-query totals from one full 150-query pass.
struct QueryPassSummary {
    pass_ms: f64,
    indexed_20q_ms: f64,
    fts_29q_ms: f64,
    totals: Vec<u64>,
    all_page_sizes_ok: bool,
    first_bad_page: Option<String>,
}

/// Measurements from tombstoning 10% of indexed files across all collections.
struct TombstoneRun {
    elapsed_ms: f64,
    files: u64,
    records: u64,
}

fn page_size_ok(case: &Case, sample: &Value) -> bool {
    let Some(total) = sample["total"].as_u64() else {
        return false;
    };
    sample["emitted"].as_u64() == Some(total.saturating_sub(case.offset).min(case.limit))
}

fn validate_sample(case: &Case, sample: &mut Value, counts: &Value) {
    sample["expected"] = counts["counts"][&case.id].clone();
    sample["page_size_ok"] = json!(page_size_ok(case, sample));
    sample["count_ok"] = json!(sample["total"] == sample["expected"]);
}

fn query_number(id: &str) -> Option<u32> {
    id.strip_prefix('Q')?.parse().ok()
}

fn is_indexed_20q(id: &str) -> bool {
    matches!(query_number(id), Some(44..=60 | 134..=136))
}

fn is_fts_29q(id: &str) -> bool {
    matches!(query_number(id), Some(1..=29))
}

fn indexed_file_paths(col: &FileCollection<TimedLoader>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = col
        .files()
        .filter(|entry| matches!(entry.status, FileStatus::Indexed(_)))
        .map(|entry| entry.path.to_path_buf())
        .collect();
    paths.sort();
    paths
}

fn run_query_pass(
    runtime: &tokio::runtime::Runtime,
    cases: &[Case],
    collections: &Collections,
    scans: &ScanTimes,
) -> Result<QueryPassSummary, Box<dyn std::error::Error>> {
    let started = Instant::now();
    let mut indexed_20q_ms = 0.0;
    let mut fts_29q_ms = 0.0;
    let mut totals = Vec::with_capacity(cases.len());
    let mut first_bad_page = None;
    for c in cases {
        let sample = runtime
            .block_on(run(c, collections, false))
            .map_err(|e| std::io::Error::other(format!("{}: {e}", c.id)))?;
        scans.worker_ns.swap(0, Ordering::Relaxed);
        let elapsed = sample["ms"].as_f64().expect("query sample has ms");
        let total = sample["total"].as_u64().expect("query sample has total");
        if !page_size_ok(c, &sample) && first_bad_page.is_none() {
            first_bad_page = Some(c.id.clone());
        }
        if is_indexed_20q(&c.id) {
            indexed_20q_ms += elapsed;
        }
        if is_fts_29q(&c.id) {
            fts_29q_ms += elapsed;
        }
        totals.push(total);
    }
    let pass_ms = ms(started.elapsed());
    assert_eq!(totals.len(), cases.len());
    Ok(QueryPassSummary {
        pass_ms,
        indexed_20q_ms,
        fts_29q_ms,
        totals,
        all_page_sizes_ok: first_bad_page.is_none(),
        first_bad_page,
    })
}

fn bench_remove_1000(contents: &FileCollection<TimedLoader>) -> (f64, u64) {
    let paths = indexed_file_paths(contents);
    assert!(
        paths.len() >= REMOVE_MICROBENCH_FILES,
        "expected at least {REMOVE_MICROBENCH_FILES} indexed files in contents, got {}",
        paths.len()
    );
    let mut cloned = contents.clone();
    let started = Instant::now();
    let mut records = 0u64;
    for path in &paths[..REMOVE_MICROBENCH_FILES] {
        let deleted = cloned
            .remove_file(path)
            .expect("indexed file should be active on remove_file");
        assert!(deleted >= 1, "expected at least 1 deleted record per file");
        records += deleted;
    }
    let elapsed_ms = ms(started.elapsed());
    assert_eq!(cloned.deleted_records(), records);
    (elapsed_ms, records)
}

fn tombstone_ten_percent(collections: &mut Collections) -> TombstoneRun {
    let targets: Vec<(String, Vec<PathBuf>)> = collections
        .iter()
        .map(|(name, col)| {
            let paths = indexed_file_paths(col)
                .into_iter()
                .step_by(TOMBSTONE_STRIDE)
                .collect();
            (name.clone(), paths)
        })
        .collect();
    let started = Instant::now();
    let mut files = 0u64;
    let mut records = 0u64;
    for (name, paths) in &targets {
        let col = collections
            .get_mut(name)
            .expect("collection exists during tombstoning");
        for path in paths {
            let deleted = col
                .remove_file(path)
                .expect("selected indexed file should be active");
            files += 1;
            records += deleted;
        }
    }
    let elapsed_ms = ms(started.elapsed());
    let total_deleted: u64 = collections
        .values()
        .map(FileCollection::deleted_records)
        .sum();
    assert_eq!(total_deleted, records);
    TombstoneRun {
        elapsed_ms,
        files,
        records,
    }
}

fn run_delete_bench(
    runtime: &tokio::runtime::Runtime,
    cases: &[Case],
    collections: &mut Collections,
    scans: &ScanTimes,
) -> Result<(), Box<dyn std::error::Error>> {
    let baseline_records: u64 = collections.values().map(|c| c.catalog().len() as u64).sum();
    let baseline = run_query_pass(runtime, cases, collections, scans)?;
    assert!(
        baseline.all_page_sizes_ok,
        "baseline page_size_ok failed on {}",
        baseline.first_bad_page.as_deref().unwrap_or("unknown")
    );
    let contents = collections
        .get("contents")
        .ok_or("missing contents collection for --delete-bench")?;
    let (remove_1000_files_ms, remove_1000_records) = bench_remove_1000(contents);
    let tombstones = tombstone_ten_percent(collections);
    let live_after: u64 = collections.values().map(|c| c.catalog().len() as u64).sum();
    assert_eq!(live_after + tombstones.records, baseline_records);
    let tombstoned = run_query_pass(runtime, cases, collections, scans)?;
    let first_non_monotonic = cases
        .iter()
        .zip(baseline.totals.iter().zip(&tombstoned.totals))
        .find(|(_, (before, after))| after > before)
        .map(|(c, (before, after))| format!("{} ({after} > {before})", c.id));
    let all_page_sizes_ok = baseline.all_page_sizes_ok && tombstoned.all_page_sizes_ok;
    let all_totals_monotonic = first_non_monotonic.is_none();
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "baseline_records": baseline_records,
            "tombstoned_records": tombstones.records,
            "tombstoned_files": tombstones.files,
            "remove_1000_files_ms": remove_1000_files_ms,
            "remove_1000_records": remove_1000_records,
            "remove_10pct_ms": tombstones.elapsed_ms,
            "baseline_query_pass_ms": baseline.pass_ms,
            "tombstoned_query_pass_ms": tombstoned.pass_ms,
            "baseline_indexed_20q_ms": baseline.indexed_20q_ms,
            "tombstoned_indexed_20q_ms": tombstoned.indexed_20q_ms,
            "baseline_fts_29q_ms": baseline.fts_29q_ms,
            "tombstoned_fts_29q_ms": tombstoned.fts_29q_ms,
            "all_page_sizes_ok": all_page_sizes_ok,
            "all_totals_monotonic": all_totals_monotonic,
        }))?
    );
    assert!(
        tombstoned.all_page_sizes_ok,
        "tombstoned page_size_ok failed on {}",
        tombstoned.first_bad_page.as_deref().unwrap_or("unknown")
    );
    assert!(
        all_totals_monotonic,
        "tombstoned query total exceeded baseline on {}",
        first_non_monotonic.as_deref().unwrap_or("unknown")
    );
    Ok(())
}

const REFRESH_UPDATE_FILES: usize = 10;
const COMPACT_OPENS_MAX: u64 = 10_000;

/// Timings, file counts, and file-open total from no-op `refresh()` across all collections.
struct NoopRefreshRun {
    total_ms: f64,
    contents_ms: f64,
    files_unchanged: u64,
    files_metadata_only: u64,
    records_opens: u64,
}

/// Timings, summary, and file-open count from applying one 10-file update delta.
struct UpdateDeltaRun {
    elapsed_ms: f64,
    opens: u64,
    summary: RefreshSummary,
}

/// Timings, summary, and file-open count from compacting fragmented delta segments.
struct CompactRun {
    elapsed_ms: f64,
    opens: u64,
    summary: CompactSummary,
}

fn bench_noop_refresh(
    runtime: &tokio::runtime::Runtime,
    collections: &mut Collections,
    times: &BuildTimesMap,
    baseline_records: u64,
) -> Result<NoopRefreshRun, Box<dyn std::error::Error>> {
    for counter in times.values() {
        counter.records_opens.store(0, Ordering::Relaxed);
    }
    let started = Instant::now();
    let mut contents_ms = None;
    let mut files_unchanged = 0u64;
    let mut files_metadata_only = 0u64;
    let mut files_added = 0u64;
    let mut files_updated = 0u64;
    let mut files_removed = 0u64;
    for (name, col) in collections.iter_mut() {
        let col_started = Instant::now();
        let summary = runtime.block_on(col.refresh())?;
        let elapsed_ms = ms(col_started.elapsed());
        if name == "contents" {
            contents_ms = Some(elapsed_ms);
        }
        files_unchanged += summary.files_unchanged;
        files_metadata_only += summary.files_metadata_only;
        files_added += summary.files_added;
        files_updated += summary.files_updated;
        files_removed += summary.files_removed;
    }
    let total_ms = ms(started.elapsed());
    let contents_ms = contents_ms.ok_or("missing contents collection for no-op refresh")?;
    let records_opens: u64 = times
        .values()
        .map(|counter| counter.records_opens.load(Ordering::Relaxed))
        .sum();
    assert_eq!(records_opens, 0, "no-op refresh must not open any files");
    assert_eq!(files_added, 0, "no-op refresh must add 0 files");
    assert_eq!(files_updated, 0, "no-op refresh must update 0 files");
    assert_eq!(files_removed, 0, "no-op refresh must remove 0 files");
    assert_eq!(
        files_metadata_only, 0,
        "no-op refresh must report 0 metadata-only files"
    );
    assert_eq!(
        files_unchanged, baseline_records,
        "no-op refresh must match baseline file count"
    );
    Ok(NoopRefreshRun {
        total_ms,
        contents_ms,
        files_unchanged,
        files_metadata_only,
        records_opens,
    })
}

fn bench_update_10_files(
    runtime: &tokio::runtime::Runtime,
    contents: &FileCollection<TimedLoader>,
    contents_times: &BuildTimes,
    paths_10: &[PathBuf],
) -> Result<UpdateDeltaRun, Box<dyn std::error::Error>> {
    assert_eq!(paths_10.len(), REFRESH_UPDATE_FILES);
    let mut contents_10 = contents.clone();
    contents_times.records_opens.store(0, Ordering::Relaxed);
    let started = Instant::now();
    let summary = runtime.block_on(contents_10.apply_changes(FileMutation {
        updated: paths_10.to_vec(),
        ..Default::default()
    }))?;
    let elapsed_ms = ms(started.elapsed());
    let opens = contents_times.records_opens.load(Ordering::Relaxed);
    let expected = REFRESH_UPDATE_FILES as u64;
    assert_eq!(summary.files_updated, expected);
    assert_eq!(summary.records_added, expected);
    assert_eq!(summary.records_deleted, expected);
    assert!(summary.segments_added >= 1);
    assert_eq!(opens, expected);
    drop(contents_10);
    Ok(UpdateDeltaRun {
        elapsed_ms,
        opens,
        summary,
    })
}

fn bench_compact_after_deltas(
    runtime: &tokio::runtime::Runtime,
    contents: &FileCollection<TimedLoader>,
    contents_times: &BuildTimes,
    paths_10: &[PathBuf],
) -> Result<CompactRun, Box<dyn std::error::Error>> {
    assert_eq!(paths_10.len(), REFRESH_UPDATE_FILES);
    let mut contents_compact = contents.clone();
    // Seed a 10-record delta segment first, then overwrite each path sequentially so that
    // the seeded delta segment becomes 100% tombstoned (live == 0) while 10 1-record delta
    // segments exceed CompactPolicy::default().max_small_segments (8).
    runtime.block_on(contents_compact.apply_changes(FileMutation {
        updated: paths_10.to_vec(),
        ..Default::default()
    }))?;
    for path in paths_10 {
        runtime.block_on(contents_compact.apply_changes(FileMutation {
            updated: vec![path.clone()],
            ..Default::default()
        }))?;
    }
    contents_times.records_opens.store(0, Ordering::Relaxed);
    let started = Instant::now();
    let summary = runtime.block_on(contents_compact.compact(CompactPolicy::default()))?;
    let elapsed_ms = ms(started.elapsed());
    let opens = contents_times.records_opens.load(Ordering::Relaxed);
    assert!(summary.segments_reused > 0);
    assert!(summary.segments_rebuilt >= 1);
    assert!(summary.tombstones_reclaimed >= REFRESH_UPDATE_FILES as u64);
    assert!(summary.segments_after < summary.segments_before);
    assert!(
        opens < COMPACT_OPENS_MAX,
        "compact reopened {opens} files (expected < {COMPACT_OPENS_MAX})"
    );
    Ok(CompactRun {
        elapsed_ms,
        opens,
        summary,
    })
}

fn run_refresh_bench(
    runtime: &tokio::runtime::Runtime,
    collections: &mut Collections,
    times: &BuildTimesMap,
) -> Result<(), Box<dyn std::error::Error>> {
    let baseline_records: u64 = collections.values().map(|c| c.catalog().len() as u64).sum();
    let noop = bench_noop_refresh(runtime, collections, times, baseline_records)?;
    let contents = collections
        .get("contents")
        .ok_or("missing contents collection for --refresh-bench")?;
    let contents_times = times
        .get("contents")
        .ok_or("missing contents timings for --refresh-bench")?;
    let paths_10: Vec<PathBuf> = indexed_file_paths(contents)
        .into_iter()
        .take(REFRESH_UPDATE_FILES)
        .collect();
    assert_eq!(
        paths_10.len(),
        REFRESH_UPDATE_FILES,
        "expected at least {REFRESH_UPDATE_FILES} indexed files in contents"
    );
    let update = bench_update_10_files(runtime, contents, contents_times, &paths_10)?;
    let compact = bench_compact_after_deltas(runtime, contents, contents_times, &paths_10)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "baseline_records": baseline_records,
            "refresh_noop_ms": noop.total_ms,
            "refresh_noop_contents_ms": noop.contents_ms,
            "refresh_noop_files_unchanged": noop.files_unchanged,
            "refresh_noop_opens": noop.records_opens,
            "update_10_files_ms": update.elapsed_ms,
            "update_10_opens": update.opens,
            "update_10_records_added": update.summary.records_added,
            "update_10_records_deleted": update.summary.records_deleted,
            "update_10_segments_added": update.summary.segments_added,
            "compact_ms": compact.elapsed_ms,
            "compact_opens": compact.opens,
            "compact_segments_before": compact.summary.segments_before,
            "compact_segments_after": compact.summary.segments_after,
            "compact_segments_reused": compact.summary.segments_reused,
            "compact_segments_rebuilt": compact.summary.segments_rebuilt,
            "compact_tombstones_reclaimed": compact.summary.tombstones_reclaimed,
        }))?
    );
    Ok(())
}

const EXPECTED_COLLECTIONS: usize = 7;
const CONTENTS_EXPECTED_RECORDS: usize = 133_948;
const M5_EXPECTED_FILES: u64 = 148_486;
const M5_TOUCH_FILES: usize = 50;

/// Persistence benchmark mode and target cache directory selected on the command line.
enum PersistMode {
    SaveCache(PathBuf),
    OpenCache(PathBuf),
    IncrementalBench(PathBuf),
    M5Bench(PathBuf),
}

/// Total byte size and immutable segment file count inside one collection cache directory.
struct CacheDirStats {
    cache_bytes: u64,
    segment_files: u64,
}

/// Cached collection opened via mmap together with its loader timing counters and open latency.
struct OpenedCollection {
    collection: FileCollection<TimedLoader>,
    times: Arc<BuildTimes>,
    open_ms: f64,
}

/// Shared query and wall-clock context for `--open-cache` execution and reporting.
struct OpenPass<'a> {
    cases: &'a [Case],
    counts: &'a Value,
    started: Instant,
    setup_ms: f64,
}

fn is_segment_file(name: &str) -> bool {
    name.starts_with("seg_") && name.ends_with(".idx")
}

fn measure_cache_dir(dir: &Path) -> Result<CacheDirStats, std::io::Error> {
    if !dir.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("missing cache directory: {}", dir.display()),
        ));
    }
    let mut cache_bytes = 0u64;
    let mut segment_files = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if !meta.is_file() {
            continue;
        }
        cache_bytes += meta.len();
        if entry.file_name().to_str().is_some_and(is_segment_file) {
            segment_files += 1;
        }
    }
    assert!(
        cache_bytes > 0,
        "cache directory {} has no persisted files",
        dir.display()
    );
    Ok(CacheDirStats {
        cache_bytes,
        segment_files,
    })
}

fn open_cached_collection(
    runtime: &tokio::runtime::Runtime,
    path: PathBuf,
    settings: Settings,
    build: BuildOptions,
    scans: &Arc<ScanTimes>,
    sub_dir: &Path,
) -> Result<OpenedCollection, Box<dyn std::error::Error>> {
    if !sub_dir.is_dir() {
        return Err(format!("missing cache directory: {}", sub_dir.display()).into());
    }
    let times = Arc::new(BuildTimes::default());
    let loader = TimedLoader {
        json: JsonLoader::new(path)?,
        times: times.clone(),
        scans: scans.clone(),
    };
    let started = Instant::now();
    let (collection, outcome) = runtime.block_on(FileCollection::open_or_build(
        loader,
        settings,
        build,
        sub_dir,
        CacheOptions::default(),
    ))?;
    let open_ms = ms(started.elapsed());
    assert_eq!(
        outcome,
        OpenOutcome::LoadedFromCache,
        "expected LoadedFromCache from {}, got {outcome:?}",
        sub_dir.display()
    );
    assert!(
        collection.saved_at().is_some(),
        "cached collection at {} must record saved_at",
        sub_dir.display()
    );
    Ok(OpenedCollection {
        collection,
        times,
        open_ms,
    })
}

fn count_matched_totals(cases: &[Case], totals: &[u64], counts: &Value) -> u64 {
    assert_eq!(cases.len(), totals.len());
    let mut matched = 0u64;
    for (case, &total) in cases.iter().zip(totals) {
        if counts["counts"][&case.id].as_u64() == Some(total) {
            matched += 1;
        }
    }
    assert!(matched <= cases.len() as u64);
    matched
}

fn run_persist_mode(
    mode: PersistMode,
    runtime: &tokio::runtime::Runtime,
    schemas: Vec<(String, PathBuf, Settings)>,
    build: BuildOptions,
    scans: &Arc<ScanTimes>,
    pass: &OpenPass<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(schemas.len(), EXPECTED_COLLECTIONS);
    assert!(!pass.cases.is_empty());
    match mode {
        PersistMode::SaveCache(dir) => run_save_cache(runtime, schemas, build, scans, &dir),
        PersistMode::OpenCache(dir) => run_open_cache(runtime, schemas, build, scans, pass, &dir),
        PersistMode::IncrementalBench(dir) => {
            run_persist_incremental_bench(runtime, schemas, build, scans, &dir)
        }
        PersistMode::M5Bench(dir) => run_m5_bench(runtime, schemas, build, scans, &dir),
    }
}

fn run_save_cache(
    runtime: &tokio::runtime::Runtime,
    schemas: Vec<(String, PathBuf, Settings)>,
    build: BuildOptions,
    scans: &Arc<ScanTimes>,
    cache_dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    assert!(!cache_dir.as_os_str().is_empty());
    let build_started = Instant::now();
    let built = build_collections(runtime, schemas, build, scans)?;
    let build_ms = ms(build_started.elapsed());
    assert_eq!(built.collections.len(), EXPECTED_COLLECTIONS);

    let mut save_timings = Vec::with_capacity(built.collections.len());
    let save_started = Instant::now();
    for (name, col) in &built.collections {
        let sub_dir = cache_dir.join(name);
        let col_started = Instant::now();
        col.save(&sub_dir)?;
        save_timings.push((
            name.as_str(),
            col.catalog().len(),
            ms(col_started.elapsed()),
        ));
    }
    let save_total_ms = ms(save_started.elapsed());

    let mut total_cache_bytes = 0u64;
    let mut total_segment_files = 0u64;
    let mut collections = Vec::with_capacity(save_timings.len());
    for (name, records, save_ms) in save_timings {
        let stats = measure_cache_dir(&cache_dir.join(name))?;
        total_cache_bytes += stats.cache_bytes;
        total_segment_files += stats.segment_files;
        collections.push(json!({
            "collection": name,
            "records": records,
            "save_ms": save_ms,
            "cache_bytes": stats.cache_bytes,
            "segment_files": stats.segment_files,
        }));
    }
    assert!(total_cache_bytes > 0);
    assert!(total_segment_files >= EXPECTED_COLLECTIONS as u64);
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "build_ms": build_ms,
            "save_total_ms": save_total_ms,
            "total_cache_bytes": total_cache_bytes,
            "total_segment_files": total_segment_files,
            "collections": collections,
        }))?
    );
    Ok(())
}

fn run_open_cache(
    runtime: &tokio::runtime::Runtime,
    schemas: Vec<(String, PathBuf, Settings)>,
    build: BuildOptions,
    scans: &Arc<ScanTimes>,
    pass: &OpenPass<'_>,
    cache_dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(schemas.len(), EXPECTED_COLLECTIONS);
    let mut collections = Collections::new();
    let mut opens = Vec::with_capacity(schemas.len());
    let open_started = Instant::now();
    for (name, path, settings) in schemas {
        let sub_dir = cache_dir.join(&name);
        let opened = open_cached_collection(runtime, path, settings, build, scans, &sub_dir)?;
        opens.push(json!({
            "collection": name,
            "records": opened.collection.catalog().len(),
            "open_ms": opened.open_ms,
        }));
        collections.insert(name, opened.collection);
    }
    let open_total_ms = ms(open_started.elapsed());
    assert_eq!(collections.len(), EXPECTED_COLLECTIONS);

    let query = run_query_pass(runtime, pass.cases, &collections, scans)?;
    let counts_matched = count_matched_totals(pass.cases, &query.totals, pass.counts);
    let total_ms = ms(pass.started.elapsed());
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "setup_ms": pass.setup_ms,
            "open_total_ms": open_total_ms,
            "query_pass_ms": query.pass_ms,
            "indexed_20q_ms": query.indexed_20q_ms,
            "fts_29q_ms": query.fts_29q_ms,
            "total_ms": total_ms,
            "all_page_sizes_ok": query.all_page_sizes_ok,
            "counts_matched": counts_matched,
            "opens": opens,
        }))?
    );
    assert!(
        query.all_page_sizes_ok,
        "cached query pass page_size_ok failed on {}",
        query.first_bad_page.as_deref().unwrap_or("unknown")
    );
    Ok(())
}

fn apply_update_10_in_place(
    runtime: &tokio::runtime::Runtime,
    contents: &mut FileCollection<TimedLoader>,
    times: &BuildTimes,
) -> Result<UpdateDeltaRun, Box<dyn std::error::Error>> {
    let paths_10: Vec<PathBuf> = indexed_file_paths(contents)
        .into_iter()
        .take(REFRESH_UPDATE_FILES)
        .collect();
    assert_eq!(
        paths_10.len(),
        REFRESH_UPDATE_FILES,
        "expected at least {REFRESH_UPDATE_FILES} indexed files in contents"
    );
    times.records_opens.store(0, Ordering::Relaxed);
    let started = Instant::now();
    let summary = runtime.block_on(contents.apply_changes(FileMutation {
        updated: paths_10,
        ..Default::default()
    }))?;
    let elapsed_ms = ms(started.elapsed());
    let opens = times.records_opens.load(Ordering::Relaxed);
    let expected = REFRESH_UPDATE_FILES as u64;
    assert_eq!(opens, expected);
    assert_eq!(summary.records_added, expected);
    assert!(summary.segments_added >= 1);
    Ok(UpdateDeltaRun {
        elapsed_ms,
        opens,
        summary,
    })
}

fn run_persist_incremental_bench(
    runtime: &tokio::runtime::Runtime,
    schemas: Vec<(String, PathBuf, Settings)>,
    build: BuildOptions,
    scans: &Arc<ScanTimes>,
    cache_dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let (_, path, settings) = schemas
        .into_iter()
        .find(|(name, _, _)| name == "contents")
        .ok_or("missing contents collection for --persist-incremental-bench")?;
    let sub_dir = cache_dir.join("contents");
    let segments_before = measure_cache_dir(&sub_dir)?.segment_files;
    let mut opened = open_cached_collection(
        runtime,
        path.clone(),
        settings.clone(),
        build,
        scans,
        &sub_dir,
    )?;
    let open_ms = opened.open_ms;
    let update = apply_update_10_in_place(runtime, &mut opened.collection, &opened.times)?;

    let save_started = Instant::now();
    opened.collection.save(&sub_dir)?;
    let save_delta_ms = ms(save_started.elapsed());
    let segments_after = measure_cache_dir(&sub_dir)?.segment_files;
    assert_eq!(
        segments_after,
        segments_before + u64::from(update.summary.segments_added),
        "expected seg_*.idx count to increase by summary.segments_added"
    );
    drop(opened);

    let reopened = open_cached_collection(runtime, path, settings, build, scans, &sub_dir)?;
    let reopen_ms = reopened.open_ms;
    assert_eq!(
        reopened.collection.catalog().len(),
        CONTENTS_EXPECTED_RECORDS,
        "reopened contents catalog length mismatch"
    );
    let total_incremental_ms = open_ms + update.elapsed_ms + save_delta_ms + reopen_ms;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "open_ms": open_ms,
            "update_10_ms": update.elapsed_ms,
            "update_10_opens": update.opens,
            "save_delta_ms": save_delta_ms,
            "reopen_ms": reopen_ms,
            "total_incremental_ms": total_incremental_ms,
            "segments_before": segments_before,
            "segments_after": segments_after,
        }))?
    );
    Ok(())
}

/// All persisted collections reopened via mmap together with loader timings and open latencies.
struct OpenedCollections {
    collections: Collections,
    times: BuildTimesMap,
    open_total_ms: f64,
    open_contents_ms: f64,
}

/// RAII guard that restores original file modification timestamps on drop or explicit completion.
struct RestoreMtimes {
    entries: Vec<(PathBuf, SystemTime)>,
}

impl RestoreMtimes {
    fn bump_mtimes(paths: &[PathBuf]) -> Result<Self, Box<dyn std::error::Error>> {
        assert!(!paths.is_empty());
        assert!(paths.len() <= M5_TOUCH_FILES);
        let mut guard = Self {
            entries: Vec::with_capacity(paths.len()),
        };
        for path in paths {
            let orig = fs::metadata(path)?.modified()?;
            // Subtracting 1s keeps the touched mtime strictly in the past (< saved_at) and != orig.
            let bumped = orig
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(|| orig + Duration::from_secs(1));
            assert_ne!(bumped, orig, "bumped mtime must differ from original mtime");
            fs::OpenOptions::new()
                .write(true)
                .open(path)?
                .set_modified(bumped)?;
            guard.entries.push((path.clone(), orig));
        }
        assert_eq!(guard.entries.len(), paths.len());
        Ok(guard)
    }

    fn restore(mut self) -> Result<(), std::io::Error> {
        let expected = self.entries.len();
        assert!(expected > 0);
        assert!(expected <= M5_TOUCH_FILES);
        let mut first_err: Option<std::io::Error> = None;
        let mut restored = 0usize;
        for (path, orig) in self.entries.drain(..) {
            let result = fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_modified(orig));
            match result {
                Ok(()) => restored += 1,
                Err(err) if first_err.is_none() => first_err = Some(err),
                Err(_) => {}
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        assert_eq!(restored, expected);
        Ok(())
    }
}

impl Drop for RestoreMtimes {
    fn drop(&mut self) {
        let remaining = self.entries.len();
        assert!(remaining <= M5_TOUCH_FILES);
        let mut restored = 0usize;
        for (path, orig) in self.entries.drain(..) {
            if let Ok(file) = fs::OpenOptions::new().write(true).open(&path)
                && file.set_modified(orig).is_ok()
            {
                restored += 1;
            }
        }
        assert!(restored <= remaining);
    }
}

/// Metrics from touching 50 unchanged files and refreshing `contents` via 2-tier content hashing.
struct Touch50Run {
    refresh_ms: f64,
    metadata_only: u64,
    opens: u64,
    segments_added: u32,
    deleted_records: u64,
}

/// Metrics from an incremental 10-file update and delta `save()` on `contents`.
struct Edit10SaveRun {
    update_ms: f64,
    opens: u64,
    save_ms: f64,
    segments_before: u64,
    segments_after: u64,
}

fn open_all_cached_collections(
    runtime: &tokio::runtime::Runtime,
    schemas: Vec<(String, PathBuf, Settings)>,
    build: BuildOptions,
    scans: &Arc<ScanTimes>,
    cache_dir: &Path,
) -> Result<OpenedCollections, Box<dyn std::error::Error>> {
    assert_eq!(schemas.len(), EXPECTED_COLLECTIONS);
    if !cache_dir.is_dir() {
        return Err(format!("missing cache directory: {}", cache_dir.display()).into());
    }
    let mut collections = Collections::new();
    let mut times = BuildTimesMap::new();
    let mut open_contents_ms = None;
    let started = Instant::now();
    for (name, path, settings) in schemas {
        let sub_dir = cache_dir.join(&name);
        let opened = open_cached_collection(runtime, path, settings, build, scans, &sub_dir)?;
        if name == "contents" {
            open_contents_ms = Some(opened.open_ms);
        }
        times.insert(name.clone(), opened.times);
        collections.insert(name, opened.collection);
    }
    let open_total_ms = ms(started.elapsed());
    let open_contents_ms = open_contents_ms.ok_or("missing contents collection for --m5-bench")?;
    assert_eq!(collections.len(), EXPECTED_COLLECTIONS);
    assert_eq!(times.len(), EXPECTED_COLLECTIONS);
    Ok(OpenedCollections {
        collections,
        times,
        open_total_ms,
        open_contents_ms,
    })
}

fn bench_touch_50_refresh(
    runtime: &tokio::runtime::Runtime,
    contents: &mut FileCollection<TimedLoader>,
    contents_times: &BuildTimes,
) -> Result<Touch50Run, Box<dyn std::error::Error>> {
    let paths: Vec<PathBuf> = indexed_file_paths(contents)
        .into_iter()
        .take(M5_TOUCH_FILES)
        .collect();
    assert_eq!(
        paths.len(),
        M5_TOUCH_FILES,
        "expected at least {M5_TOUCH_FILES} indexed files in contents"
    );
    let guard = RestoreMtimes::bump_mtimes(&paths)?;
    contents_times.records_opens.store(0, Ordering::Relaxed);
    let started = Instant::now();
    let summary = runtime.block_on(contents.refresh())?;
    let refresh_ms = ms(started.elapsed());
    let opens = contents_times.records_opens.load(Ordering::Relaxed);
    let deleted_records = contents.deleted_records();
    let expected = M5_TOUCH_FILES as u64;
    assert_eq!(summary.files_metadata_only, expected);
    assert_eq!(summary.files_updated, 0);
    assert_eq!(summary.files_added, 0);
    assert_eq!(summary.files_removed, 0);
    assert_eq!(summary.records_added, 0);
    assert_eq!(summary.records_deleted, 0);
    assert_eq!(summary.segments_added, 0);
    assert_eq!(deleted_records, 0);
    assert_eq!(opens, 0);
    guard.restore()?;
    Ok(Touch50Run {
        refresh_ms,
        metadata_only: summary.files_metadata_only,
        opens,
        segments_added: summary.segments_added,
        deleted_records,
    })
}

fn bench_edit_10_save(
    runtime: &tokio::runtime::Runtime,
    contents: &mut FileCollection<TimedLoader>,
    contents_times: &BuildTimes,
    contents_cache_dir: &Path,
) -> Result<Edit10SaveRun, Box<dyn std::error::Error>> {
    let segments_before = measure_cache_dir(contents_cache_dir)?.segment_files;
    assert!(segments_before >= 1);
    let update = apply_update_10_in_place(runtime, contents, contents_times)?;
    assert_eq!(update.opens, REFRESH_UPDATE_FILES as u64);
    let save_started = Instant::now();
    contents.save(contents_cache_dir)?;
    let save_ms = ms(save_started.elapsed());
    let segments_after = measure_cache_dir(contents_cache_dir)?.segment_files;
    assert_eq!(
        segments_after,
        segments_before + u64::from(update.summary.segments_added),
        "expected seg_*.idx count to increase by summary.segments_added"
    );
    Ok(Edit10SaveRun {
        update_ms: update.elapsed_ms,
        opens: update.opens,
        save_ms,
        segments_before,
        segments_after,
    })
}

fn run_m5_bench(
    runtime: &tokio::runtime::Runtime,
    schemas: Vec<(String, PathBuf, Settings)>,
    build: BuildOptions,
    scans: &Arc<ScanTimes>,
    cache_dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(schemas.len(), EXPECTED_COLLECTIONS);
    assert!(!cache_dir.as_os_str().is_empty());
    let mut opened = open_all_cached_collections(runtime, schemas, build, scans, cache_dir)?;
    let noop = bench_noop_refresh(
        runtime,
        &mut opened.collections,
        &opened.times,
        M5_EXPECTED_FILES,
    )?;
    assert_eq!(noop.files_unchanged, M5_EXPECTED_FILES);
    assert_eq!(noop.files_metadata_only, 0);
    assert_eq!(noop.records_opens, 0);
    let contents = opened
        .collections
        .get_mut("contents")
        .ok_or("missing contents collection for --m5-bench")?;
    let contents_times = opened
        .times
        .get("contents")
        .ok_or("missing contents timings for --m5-bench")?;
    let touch = bench_touch_50_refresh(runtime, contents, contents_times)?;
    let edit = bench_edit_10_save(
        runtime,
        contents,
        contents_times,
        &cache_dir.join("contents"),
    )?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "open_total_ms": opened.open_total_ms,
            "open_contents_ms": opened.open_contents_ms,
            "refresh_noop_all_ms": noop.total_ms,
            "refresh_noop_contents_ms": noop.contents_ms,
            "refresh_noop_unchanged": noop.files_unchanged,
            "refresh_noop_metadata_only": noop.files_metadata_only,
            "refresh_noop_opens": noop.records_opens,
            "touch_50_refresh_ms": touch.refresh_ms,
            "touch_50_metadata_only": touch.metadata_only,
            "touch_50_opens": touch.opens,
            "touch_50_segments_added": touch.segments_added,
            "touch_50_deleted_records": touch.deleted_records,
            "edit_10_update_ms": edit.update_ms,
            "edit_10_opens": edit.opens,
            "edit_10_save_ms": edit.save_ms,
            "segments_before": edit.segments_before,
            "segments_after": edit.segments_after,
        }))?
    );
    Ok(())
}

/// Command-line benchmark mode and index build options.
struct BenchOptions {
    build_only: bool,
    delete_bench: bool,
    refresh_bench: bool,
    client_read: bool,
    scan_comparison: bool,
    persist: Option<PersistMode>,
    build: BuildOptions,
}

fn benchmark_options() -> Result<BenchOptions, Box<dyn std::error::Error>> {
    let mut opts = BenchOptions {
        build_only: false,
        delete_bench: false,
        refresh_bench: false,
        client_read: false,
        scan_comparison: false,
        persist: None,
        build: BuildOptions::default(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--build-only" => opts.build_only = true,
            "--delete-bench" => opts.delete_bench = true,
            "--refresh-bench" => opts.refresh_bench = true,
            "--scan-client" => {
                opts.client_read = true;
                opts.scan_comparison = true;
            }
            "--scan-bytes" => opts.scan_comparison = true,
            "--save-cache" => {
                let dir = parse_path_arg("--save-cache", args.next())?;
                set_persist_mode(&mut opts.persist, PersistMode::SaveCache(dir))?;
            }
            "--open-cache" => {
                let dir = parse_path_arg("--open-cache", args.next())?;
                set_persist_mode(&mut opts.persist, PersistMode::OpenCache(dir))?;
            }
            "--persist-incremental-bench" => {
                let dir = parse_path_arg("--persist-incremental-bench", args.next())?;
                set_persist_mode(&mut opts.persist, PersistMode::IncrementalBench(dir))?;
            }
            "--m5-bench" => {
                let dir = parse_path_arg("--m5-bench", args.next())?;
                set_persist_mode(&mut opts.persist, PersistMode::M5Bench(dir))?;
            }
            "--field-backend" => opts.build.field_backend = parse_field_backend(args.next())?,
            "--fts-backend" => opts.build.fts_backend = parse_fts_backend(args.next())?,
            "--segment-records" => {
                opts.build.segment_records = Some(parse_int_arg("--segment-records", args.next())?);
            }
            "--segment-bytes" => {
                opts.build.segment_bytes = Some(parse_int_arg("--segment-bytes", args.next())?);
            }
            _ => return Err(usage_error()),
        }
    }
    validate_options(&opts)?;
    assert!(!(opts.persist.is_some() && opts.build_only));
    assert!(!(opts.client_read && !opts.scan_comparison));
    Ok(opts)
}

fn usage_error() -> Box<dyn std::error::Error> {
    concat!(
        "usage: bench_musenalm_json [--build-only|--delete-bench|--refresh-bench|--scan-client|",
        "--scan-bytes|--save-cache DIR|--open-cache DIR|--persist-incremental-bench DIR|",
        "--m5-bench DIR] ",
        "[--field-backend flat|btree] [--fts-backend packed|btree] ",
        "[--segment-records N] [--segment-bytes N]",
    )
    .into()
}

fn set_persist_mode(
    slot: &mut Option<PersistMode>,
    mode: PersistMode,
) -> Result<(), Box<dyn std::error::Error>> {
    if slot.is_some() {
        return Err(concat!(
            "--save-cache, --open-cache, --persist-incremental-bench, and --m5-bench ",
            "are mutually exclusive",
        )
        .into());
    }
    assert!(slot.is_none());
    *slot = Some(mode);
    assert!(slot.is_some());
    Ok(())
}

fn parse_path_arg(
    flag: &str,
    value: Option<String>,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let raw = value.ok_or_else(|| format!("missing directory for {flag}"))?;
    if raw.is_empty() {
        return Err(format!("empty directory for {flag}").into());
    }
    let path = PathBuf::from(raw);
    assert!(!path.as_os_str().is_empty());
    Ok(path)
}

fn validate_options(opts: &BenchOptions) -> Result<(), Box<dyn std::error::Error>> {
    if opts.delete_bench && (opts.build_only || opts.scan_comparison) {
        return Err(
            "--delete-bench cannot be combined with --build-only, --scan-client, or --scan-bytes"
                .into(),
        );
    }
    if opts.refresh_bench && (opts.build_only || opts.scan_comparison || opts.delete_bench) {
        return Err(concat!(
            "--refresh-bench cannot be combined with --build-only, ",
            "--delete-bench, --scan-client, or --scan-bytes",
        )
        .into());
    }
    if opts.persist.is_some()
        && (opts.build_only || opts.scan_comparison || opts.delete_bench || opts.refresh_bench)
    {
        return Err(concat!(
            "--save-cache, --open-cache, --persist-incremental-bench, and --m5-bench cannot be ",
            "combined with --build-only, --delete-bench, --refresh-bench, --scan-client, or ",
            "--scan-bytes",
        )
        .into());
    }
    assert!(!(opts.persist.is_some() && opts.refresh_bench));
    assert!(!(opts.delete_bench && opts.build_only));
    Ok(())
}

fn parse_field_backend(value: Option<String>) -> Result<FieldBackend, Box<dyn std::error::Error>> {
    match value.as_deref() {
        Some("flat") => Ok(FieldBackend::Flat),
        Some("btree") => Ok(FieldBackend::BTree),
        _ => Err("expected --field-backend flat|btree".into()),
    }
}

fn parse_fts_backend(value: Option<String>) -> Result<FtsBackend, Box<dyn std::error::Error>> {
    match value.as_deref() {
        Some("packed") => Ok(FtsBackend::Packed),
        Some("btree") => Ok(FtsBackend::BTree),
        _ => Err("expected --fts-backend packed|btree".into()),
    }
}

fn parse_int_arg<T: std::str::FromStr>(
    flag: &str,
    value: Option<String>,
) -> Result<T, Box<dyn std::error::Error>> {
    let raw = value.ok_or_else(|| format!("missing value for {flag}"))?;
    raw.parse::<T>()
        .map_err(|_| format!("invalid integer for {flag}: {raw}").into())
}

fn benchmark_cases(scan_comparison: bool) -> Result<Vec<Case>, serde_json::Error> {
    let mut cases: Vec<Case> = serde_json::from_str(include_str!("queries.json"))?;
    if scan_comparison {
        cases.retain(|c| matches!(c.id.as_str(), "Q005" | "Q011" | "Q023" | "Q025" | "Q141"));
        for c in &mut cases {
            c.return_mode = "bytes".into();
        }
    }
    Ok(cases)
}
