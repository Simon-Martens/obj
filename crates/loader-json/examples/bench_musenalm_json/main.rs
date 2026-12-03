//! Full file-backed run of the 150 legacy Musenalm requests (`Q001`-`Q150`) plus the
//! 330-query extended feature suite (`Q151`-`Q480`, 480 total).
//! Pass `--legacy-only` to run only `Q001`-`Q150` for backwards-comparable timings.
//! Pass `--extended-only` to run only `Q151`-`Q480`.
//! Pass `--build-only` to measure discovery and ingestion without running queries.
//! Pass `--delete-bench` to measure file tombstoning and compare 0% vs 10% tombstoned queries.
//! Pass `--refresh-bench` to measure no-op refresh, delta updates, and segment compaction.
//! Pass `--save-cache <dir>` to build all collections into a `JsonIndex` and persist to disk.
//! Pass `--open-cache <dir>` to mmap-open the persisted `JsonIndex` and run the 150 queries.
//! Pass `--persist-incremental-bench <dir>` to measure `JsonIndex` open, 10-file update, delta save, and reopen.
//! Pass `--m5-bench <dir>` to measure `JsonIndex` open, no-op refresh, touch-50 hash refresh, and 10-file edit+save.
//! Pass `--relocate-check` to copy 3 collections to a temp workspace, save, rename, reopen, refresh, and verify queries.
//! Compare five scanned pages with `--scan-bytes` (native) and `--scan-client` (client reads).

mod extended;
#[path = "../musenalm/fixture.rs"]
mod fixture;
mod relations;
use obj_core::{
    BuildOptions, CacheOptions, CaseSensitivity, CompactPolicy, CompactSummary, DiscoveredFile,
    Error, FieldBackend, FileCollection, FileDelivery, FileLoader, FileMutation, FileQuerySummary,
    FtsBackend, Query, Record, RefreshSummary, Settings, Sort, SortDirection, Term,
    ingestion::{FileHit, FileInput, FileStatus, ScanQuery, ScanResult},
};
use obj_loader_json::{JsonIndex, JsonLoader};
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
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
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
    type Scratch = <JsonLoader as FileLoader>::Scratch;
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
        scratch: &mut Self::Scratch,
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
    fn decode(
        &self,
        hit: obj_core::ingestion::FileHit<'_>,
        bytes: &[u8],
        scratch: &mut Self::Scratch,
        emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.json.decode(hit, bytes, scratch, emit)
    }
    async fn scan(
        &self,
        query: ScanQuery<'_>,
        bytes: &[u8],
        scratch: &mut Self::Scratch,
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
#[derive(Clone, Deserialize)]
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
#[derive(Clone, Deserialize)]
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

/// Translate prototype filter spellings into native query expressions.
fn manifest_filter(c: &Case) -> Option<&str> {
    match c.id.as_str() {
        "Q064" => Some(r#"name >= "Leip" && name < "Leiq""#),
        "Q070" => Some(r#"name:lower ~ "GOETHE""#),
        // The manifest's universal :each also accepts present empty arrays.
        "Q085" => Some(r#"language = "ger" || language:length = 0"#),
        // Loading these schemas establishes the repository root.
        "Q150" => Some(
            r#"(edit_state = "Edited" || edit_state = "Review") && year >= 1800 && !(places:length = 0)"#,
        ),
        "Q125" => Some(r#"@record.collection = "pages""#),

        _ => c.filter.as_deref(),
    }
}

fn prepare(c: &Case) -> Result<Query<'static>, Error> {
    let filter = manifest_filter(c);
    let mut query = filter.map(Query::parse).transpose()?.unwrap_or_default();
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
    for order in &c.sort {
        query.sort.push(Sort {
            collation: None,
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

fn deliver(
    c: &Case,
    hit: &FileHit<'_>,
    payload: Option<&[u8]>,
    client_read: bool,
) -> Result<(), Error> {
    match c.return_mode.as_str() {
        "bytes" if client_read => {
            black_box(fs::read(&hit.path)?);
        }
        "bytes" => {
            black_box(payload.ok_or_else(|| Error::Reader("expected record bytes".into()))?);
        }
        "logical" => {
            black_box(
                serde_json::from_slice::<Value>(
                    payload.ok_or_else(|| Error::Reader("expected record bytes".into()))?,
                )
                .map_err(|e| Error::Reader(e.to_string()))?,
            );
        }
        "locator" => {
            black_box((hit.id, &hit.path, hit.range.clone()));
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
    async fn native<L: FileLoader>(
        &mut self,
        col: &FileCollection<L>,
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
            .query(query)
            .delivery(delivery)
            .try_for_each(|r| {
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

/// Cumulative candidate scan and payload I/O counters across collections touched by one query.
#[derive(Default)]
struct ScanMetrics {
    candidates_scanned: u64,
    scan_files_opened: u64,
    delivery_files_opened: u64,
    payload_bytes_reused: u64,
    payload_bytes_read: u64,
}

impl ScanMetrics {
    fn accumulate(&mut self, summary: &FileQuerySummary) {
        self.candidates_scanned += summary.candidates_scanned;
        self.scan_files_opened += summary.scan_files_opened;
        self.delivery_files_opened += summary.delivery_files_opened;
        self.payload_bytes_reused += summary.payload_bytes_reused;
        self.payload_bytes_read += summary.payload_bytes_read;
    }
}

fn collection_refs<L: FileLoader>(
    collections: &BTreeMap<String, FileCollection<L>>,
) -> Vec<(&str, &FileCollection<L>)> {
    assert!(!collections.is_empty());
    let refs: Vec<_> = collections.iter().map(|(k, v)| (k.as_str(), v)).collect();
    assert_eq!(refs.len(), collections.len());
    refs
}

async fn run<L: FileLoader>(
    c: &Case,
    collections: &[(&str, &FileCollection<L>)],
    client_read: bool,
) -> Result<Value, Box<dyn std::error::Error>> {
    assert!(!collections.is_empty());
    let start = Instant::now();
    let mut query = prepare(c)?;
    let planning = ms(start.elapsed());
    query.offset = c.offset;
    query.limit = Some(c.limit);
    let query = Arc::new(query);
    let mut page = Page {
        case: c,
        started: start,
        client_read,
        first: None,
        emitted: 0,
        total: 0,
    };
    let mut metrics = ScanMetrics::default();
    for &(name, col) in collections {
        if c.collection != "*" && c.collection != name {
            continue;
        }
        let summary = page.native(col, query.clone()).await?;
        metrics.accumulate(&summary);
    }
    let elapsed = ms(start.elapsed());
    assert!(page.emitted <= c.limit);
    let route = match c.return_mode.as_str() {
        _ if client_read => "client read",
        "logical" => "client decode",
        _ => "native",
    };
    Ok(json!({
        "id": c.id, "route": route, "total": page.total, "emitted": page.emitted,
        "ms": elapsed, "prepare_ms": planning, "first_ms": page.first,
        "scan_candidates": metrics.candidates_scanned,
        "scan_files_opened": metrics.scan_files_opened,
        "delivery_files_opened": metrics.delivery_files_opened,
        "payload_bytes_read": metrics.payload_bytes_read,
        "payload_bytes_reused": metrics.payload_bytes_reused,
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
        let col = col
            .with_name(name.as_str())
            .with_path_root(fixture::root().canonicalize()?);
        collections.insert(name, col);
    }
    Ok(BuiltCollections {
        collections,
        times: times_map,
        builds,
    })
}

/// Check malformed JSON joins the same full-text query and appears in its own result page.
async fn fallback_bench() -> Result<Value, Box<dyn std::error::Error>> {
    let dir = TempDirGuard::create("obj_raw_fallback")?;
    fs::write(dir.path.join("valid.json"), br#"{"text":"needle"}"#)?;
    let malformed = b"{broken: needle";
    fs::write(dir.path.join("malformed.json"), malformed)?;
    let col = JsonLoader::new(&dir.path)?
        .load(Settings::default(), BuildOptions::default())
        .await?;
    let query = Query::parse(r#""needle" && /need.e/"#)?;
    let summary = col
        .query(query)
        .delivery(FileDelivery::Bytes)
        .evidence_opt(None)
        .raw(Default::default())
        .for_each_with_raw(
            |r| {
                assert!(!r.hit.is_raw_fallback);
            },
            |r| {
                assert_eq!(r.payload, Some(malformed.as_slice()));
                assert!(r.error.is_some());
            },
        )
        .await?;
    assert_eq!(
        (
            summary.total,
            summary.emitted,
            summary.raw_total,
            summary.raw_emitted
        ),
        (1, 1, 1, 1)
    );
    Ok(json!({
        "hits": summary.total,
        "raw_hits": summary.raw_total,
        "scans": summary.candidates_scanned,
    }))
}

/// Verify zero-scan metadata temporal queries and synthetic typed datetime/IP indexes.
async fn domain_bench(collections: &Collections) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let mut samples = Vec::new();
    for filter in [
        "@file.modified >= @now - 36500d",
        "@file.modified < 2099-01-01",
    ] {
        let mut query = Query::parse(filter)?;
        query.limit = Some(25);
        let s = collections["entries"]
            .query(query)
            .delivery(FileDelivery::Locator)
            .for_each(|_| {})
            .await?;
        assert_eq!(
            s.candidates_scanned + s.scan_files_opened + s.delivery_files_opened,
            0
        );
        assert_eq!(s.total, 4928);
        samples.push(json!({"filter":filter,"hits":s.total,"scans":s.candidates_scanned}));
    }
    let dir = write_domain_fixture()?;
    let ts: obj_core::Path = "ts".parse()?;
    let ip: obj_core::Path = "ip".parse()?;
    let settings = Settings {
        fields: vec![ts.clone(), ip.clone()],
        auto_fts: false,
    };
    let loader = JsonLoader::new(&dir.path)?
        .with_field_type(ts, obj_core::FieldType::Datetime)?
        .with_field_type(ip, obj_core::FieldType::Ip)?;
    let mut index = JsonIndex::new();
    let col = index
        .build_collection("domain", loader, settings, Default::default())
        .await?;
    for (filter, count) in [
        ("ts >= 2026-01-01T00:00:00Z", 800),
        ("ts = 2026-03", 200),
        ("ip = 10.0.0.0/8", 500),
    ] {
        let query = Query::parse(filter)?;
        assert!(matches!(
            col.explain(&query)?.terms[0].route,
            obj_core::diagnostics::AccessRoute::Exact { .. }
        ));
        let s = col
            .query(query)
            .delivery(FileDelivery::Locator)
            .for_each(|_| {})
            .await?;
        assert_eq!(
            s.candidates_scanned + s.scan_files_opened + s.delivery_files_opened,
            0
        );
        assert_eq!(s.total, count);
        samples.push(json!({"filter":filter,"hits":s.total,"scans":s.candidates_scanned}));
    }
    Ok(samples)
}

fn write_domain_fixture() -> Result<TempDirGuard, Box<dyn std::error::Error>> {
    let dir = TempDirGuard::create("obj_domain_sort")?;
    for i in 0..1000 {
        let ip = if i % 2 == 0 {
            "10.0.0.42"
        } else {
            "2001:db8::1"
        };
        let ts = if i % 5 == 0 {
            "2025-01-01 00:00:00"
        } else if i % 5 == 1 {
            "2026-03-01 00:00:00"
        } else {
            "2026-04-01 00:00:00"
        };
        fs::write(
            dir.path.join(format!("{i}.json")),
            json!({"ip":ip,"ts":ts}).to_string(),
        )?;
    }
    Ok(dir)
}
/// Compare independently ordered ICU pages with engine results.
async fn collation_bench(
    collections: &Collections,
) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    use obj_core::{CompiledCollation, SortCollation, diagnostics::SortRoute};
    let entries = &collections["entries"];
    let mut reference = Vec::new();
    entries
        .query(Query::default())
        .delivery(FileDelivery::Bytes)
        .try_for_each(|r| {
            let doc: Value = serde_json::from_slice(r.payload.unwrap())?;
            reference.push((
                r.hit.ordinal,
                doc["year"].as_i64().unwrap(),
                doc["preferred_title"].as_str().unwrap().to_owned(),
            ));
            Ok::<_, serde_json::Error>(())
        })
        .await?;
    assert_eq!(reference.len(), 4928);
    let mut samples = Vec::new();
    for (spec, filter, secondary) in [
        (
            "de-DE",
            r#"SORT BY preferred_title COLLATE "de-DE" ASC"#,
            false,
        ),
        (
            "de-DE:primary",
            r#"year >= 1800 && year < 1810 SORT BY year ASC, preferred_title COLLATE "de-DE:primary" ASC"#,
            true,
        ),
    ] {
        let cmp = CompiledCollation::compile(&SortCollation::parse(spec)?)?;
        assert!(cmp.compare("Ährenlese", "Briefe").is_lt());
        let mut expected = reference
            .iter()
            .filter(|(_, y, _)| !secondary || (1800..1810).contains(y))
            .collect::<Vec<_>>();
        expected.sort_unstable_by(|a, b| {
            let year = if secondary {
                a.1.cmp(&b.1)
            } else {
                std::cmp::Ordering::Equal
            };
            year.then_with(|| cmp.compare(&a.2, &b.2))
                .then_with(|| a.0.cmp(&b.0))
        });
        let query = Query::parse(filter)?.limit(25);
        let route = entries.explain(&query)?.sort;
        assert!(matches!(
            (secondary, route),
            (true, SortRoute::IndexedPrefix { .. }) | (false, SortRoute::Computed)
        ));
        let mut page = Vec::new();
        let started = Instant::now();
        let summary = entries
            .query(query)
            .for_each(|r| page.push(r.hit.ordinal))
            .await?;
        assert_eq!(summary.total as usize, expected.len());
        assert_eq!(page, expected[..25].iter().map(|r| r.0).collect::<Vec<_>>());
        samples.push(
            json!({"filter":filter,"hits":summary.emitted,"total":summary.total,
                            "ms":ms(started.elapsed())}),
        );
    }
    Ok(samples)
}

/// Verify final-page evidence, including metadata-only locator delivery.
async fn evidence_bench(
    collections: &Collections,
) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let mut samples = Vec::new();
    for (i, filter) in [
        "/Goethe|Schiller/i",
        r#"preferred_title ~i "taschenkalender" && year >= 1780"#,
        "@file.size > 0",
    ]
    .into_iter()
    .enumerate()
    {
        let mut query = Query::parse(filter)?;
        query.limit = Some(25);
        let started = Instant::now();
        let summary = collections["entries"]
            .query(query)
            .delivery(FileDelivery::Locator)
            .evidence(Default::default())
            .for_each(|r| {
                assert!(r.record.is_none() && r.payload.is_none());
                let matches = r.evidence.unwrap().matches;
                assert!(!matches.is_empty());
                match i {
                    0 => {
                        for m in matches {
                            let text = m.value.unwrap();
                            assert!(!m.spans.is_empty());
                            for span in m.spans {
                                let fragment = &text[span.start..span.end];
                                assert!(
                                    fragment.eq_ignore_ascii_case("goethe")
                                        || fragment.eq_ignore_ascii_case("schiller")
                                );
                            }
                        }
                    }
                    1 => {
                        for path in ["preferred_title", "year"] {
                            assert!(matches.iter().any(|m| m.target.to_string() == path));
                        }
                    }
                    _ => assert_eq!(matches[0].target.to_string(), "@file.size"),
                }
            })
            .await?;
        assert_eq!(summary.emitted, 25);
        if i == 2 {
            assert_eq!(summary.delivery_files_opened, 0);
        }
        samples.push(json!({"filter":filter,"hits":summary.emitted,
            "delivery_files_opened":summary.delivery_files_opened,"ms":ms(started.elapsed())}));
    }
    Ok(samples)
}

/// Expected counts come from walking each fixture JSON document and counting each
/// distinct scalar once per record (including each contributor's type).
async fn facet_bench(collections: &Collections) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    use obj_core::{CaseSensitivity, FacetRequest};
    let fields = collections["entries"].known_fields();
    assert!(fields.len() <= 4096);
    for (name, indexed) in [
        ("edit_state", true),
        ("language", true),
        ("year", true),
        ("preferred_title", false),
    ] {
        let path = name.parse()?;
        assert!(
            fields
                .iter()
                .any(|f| f.path == path && f.indexed == indexed)
        );
    }
    let scope = Query::parse("year >= 1800 && year < 1850")?;
    let cases = [
        (
            "entries",
            "edit_state",
            None,
            None,
            &[
                ("Edited", 2377),
                ("Seen", 1597),
                ("Unknown", 927),
                ("Review", 26),
                ("ToDo", 1),
            ][..],
        ),
        (
            "entries",
            "language",
            None,
            None,
            &[("ger", 4922), ("fre", 3)][..],
        ),
        (
            "contents",
            "contributors.type",
            None,
            None,
            &[
                ("Autor:in", 70390),
                ("Kupferstecher:in", 30),
                ("Zeichner:in", 22),
                ("Komponist:in", 2),
                ("Herausgeber:in", 1),
                ("Künstler:in", 1),
                ("Verlag", 1),
            ][..],
        ),
        (
            "entries",
            "edit_state",
            Some("re"),
            None,
            &[("Review", 26)][..],
        ),
        (
            "entries",
            "edit_state",
            None,
            Some(&scope),
            &[
                ("Edited", 1621),
                ("Seen", 1087),
                ("Unknown", 583),
                ("Review", 16),
                ("ToDo", 1),
            ][..],
        ),
    ];
    let mut measurements = Vec::new();
    for (collection, path, prefix, query, expected) in cases {
        let mut req = FacetRequest::new(path.parse()?);
        req.prefix = prefix.map(str::to_owned);
        req.prefix_case = CaseSensitivity::Insensitive;
        req.query = query;
        req.limit = 10;
        let start = Instant::now();
        let page = collections[collection].facets(&req).await?;
        let elapsed = ms(start.elapsed());
        assert_eq!(page.scanned_candidates, 0);
        assert_eq!(page.distinct_total, expected.len() as u64);
        assert_eq!(page.buckets.len(), expected.len());
        for (bucket, &(s, n)) in page.buckets.iter().zip(expected) {
            assert_eq!(bucket.value, obj_core::Value::from(s));
            assert_eq!(bucket.count, n);
        }
        measurements.push(json!({
            "collection":collection,"field":path,"prefix":prefix,"scoped":query.is_some(),
            "elapsed_ms":elapsed,"distinct":page.distinct_total,
            "scanned_candidates":page.scanned_candidates
        }));
    }
    Ok(measurements)
}

/// Independent counts from decoding the 4,928 entry documents and testing their JSON values.
async fn modifier_bench(
    collections: &Collections,
) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let entries = &collections["entries"];
    let rows = entries.catalog().len() as u64;
    let mut samples = Vec::new();
    for (filter, expected, scans) in [
        ("language:exists = true", 4928, 0..=0),
        ("musenalm_deprecated.status:exists = true", 4903, 0..=0),
        ("musenalm_deprecated.status:exists = false", 25, 0..=0),
        ("musenalm_deprecated.status:null = true", 981, 0..=0),
        ("musenalm_deprecated.status:null = false", 3947, 0..=0),
        ("language:length = 0", 3, 0..=0),
        ("language:length > 0", 4925, 0..=0),
        ("editor:length = 0", 4803, 0..=0),
        ("editor:length > 0", 125, 0..=0),
        ("content_type:length >= 2", 4903, rows..=rows),
        ("edit_state:length >= 6", 3330, 0..=0),
        ("preferred_title:length >= 6", 4928, rows..=rows),
        (
            "preferred_title:lower = 'TASCHENKALENDER, FRANKFURTER 1787'",
            1,
            1..=rows / 20,
        ),
        (
            "preferred_title:lower ~ 'taschenkalender'",
            253,
            253..=rows / 10,
        ),
        ("edit_state:lower != 'REVIEW'", 4902, rows..=rows),
        ("edit_state:lower < 'REVIEW'", 2377, rows..=rows),
        ("edit_state:lower >= 'REVIEW'", 2551, rows..=rows),
    ] {
        let start = Instant::now();
        let mut query = Query::parse(filter)?;
        query.limit = Some(0);
        let summary = entries
            .query(Arc::new(query))
            .delivery(FileDelivery::Locator)
            .for_each(|_| {})
            .await?;
        if summary.total != expected
            || !scans.contains(&summary.candidates_scanned)
            || !scans.contains(&summary.scan_files_opened)
        {
            return Err(format!(
                "{filter}: {} matches, expected {expected}; {} scans, expected {scans:?}",
                summary.total, summary.candidates_scanned
            )
            .into());
        }
        samples.push(json!({"filter":filter,"matched":summary.total,"scanned":summary.candidates_scanned,"ms":ms(start.elapsed())}));
    }
    Ok(samples)
}

/// Measure regex and inline case-insensitive FTS verification across the indexed collections.
async fn regex_bench(collections: &Collections) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let mut samples = Vec::new();
    // Counts come from an independent traversal of decoded strings and numeric tokens.
    let cases = [
        ("*", "/Goethe|Schiller/", 1684u64, true),
        ("*", "/goethe|schiller/i", 1773, true),
        ("*", "/^Goethe$/", 90, true),
        ("*", "/180[0-9]/", 27975, false),
        ("*", r#""goethe":i && "wien":insensitive"#, 11, true),
        (
            "entries",
            "/Almanach/ && year >= 1800 && year < 1850",
            823,
            false,
        ),
    ];
    for (scope, pattern, expected, require_high_prune) in cases {
        let start = Instant::now();
        let mut query = Query::parse(pattern)?;
        query.limit = Some(0);
        let query = Arc::new(query);
        let (mut records, mut scanned, mut matched) = (0u64, 0, 0);
        for (name, col) in collections {
            if scope != "*" && scope != name {
                continue;
            }
            records += col.catalog().len() as u64;
            let summary = col
                .query(query.clone())
                .delivery(FileDelivery::Locator)
                .for_each(|_| {})
                .await?;
            scanned += summary.candidates_scanned;
            matched += summary.total;
        }
        if matched != expected || (require_high_prune && scanned * 20 >= records) {
            return Err(format!(
                "{pattern}: {matched} matches, expected {expected}; scanned {scanned} of {records}"
            )
            .into());
        }
        samples.push(json!({
            "collection":scope, "pattern":pattern, "records":records, "candidates":scanned,
            "matched":matched, "pruned_percent":100.0*(records-scanned) as f64/records as f64,
            "ms":ms(start.elapsed()),
        }));
    }
    Ok(samples)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = benchmark_options()?;
    let started = Instant::now();
    let runtime = tokio::runtime::Builder::new_multi_thread().build()?;
    if options.relations {
        return runtime.block_on(relations::run(options.build));
    }
    if options.extended_only {
        let counts = extended::load_extended_counts()?;
        let expected = (!counts.is_empty()).then_some(&counts);
        let ext = runtime.block_on(extended::run_extended(options.build, expected))?;
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "extended_build_ms": ext.build_ms,
                "extended_pass_ms": ext.pass_ms,
                "extended_count": ext.queries.len(),
                "extended_by_category": ext.by_category,
                "extended_queries": ext.queries,
                "total_ms": ms(started.elapsed()),
            }))?
        );
        if !ext.invalid.is_empty() {
            return Err(format!(
                "Extended verification failed for {}",
                ext.invalid.join(", ")
            )
            .into());
        }
        return Ok(());
    }
    if options.open_only
        && let Some(PersistMode::OpenCache(dir)) = &options.persist
    {
        return run_open_only(dir, options.build);
    }
    let cases = benchmark_cases(options.scan_comparison)?;
    let counts: Value = serde_json::from_str(include_str!("counts.json"))?;
    let setup_ms = ms(started.elapsed());
    if let Some(persist) = options.persist {
        let pass = OpenPass {
            cases: &cases,
            counts: &counts,
            started,
            setup_ms,
        };
        return run_persist_mode(persist, &runtime, options.build, &pass);
    }
    let schemas = fixture::schemas()?;
    let scans = Arc::new(ScanTimes::default());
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
    let source = obj_core::CancelSource::new();
    source.cancel();
    let query = Query::parse("preferred_title:length > 7")?;
    let token = source.token();
    let started_cancel = Instant::now();
    let result = runtime.block_on(
        built.collections["entries"]
            .query(query)
            .delivery(FileDelivery::Locator)
            .cancel(&token)
            .for_each(|_| {}),
    );
    assert!(matches!(result, Err(Error::Cancelled)));
    assert!(started_cancel.elapsed() < std::time::Duration::from_millis(1));
    let query_start = Instant::now();
    let cols = collection_refs(&built.collections);
    let mut results = Vec::new();
    for c in &cases {
        let mut sample = runtime
            .block_on(run(c, &cols, options.client_read))
            .map_err(|e| std::io::Error::other(format!("{}: {e}", c.id)))?;
        // Queries run sequentially and all scan workers have joined before counters are reset.
        sample["scan_worker_ms"] = json!(scans.worker_ns.swap(0, Ordering::Relaxed) as f64 / 1e6);
        validate_sample(c, &mut sample, &counts);
        if !options.scan_comparison
            && matches!(
                c.id.as_str(),
                "Q084"
                    | "Q086"
                    | "Q087"
                    | "Q089"
                    | "Q090"
                    | "Q091"
                    | "Q092"
                    | "Q093"
                    | "Q094"
                    | "Q096"
                    | "Q097"
                    | "Q098"
                    | "Q103"
                    | "Q104"
            )
            && (sample["scan_files_opened"] != 0 || sample["scan_candidates"] != 0)
        {
            return Err(format!("{} expected exact field lookup: {sample}", c.id).into());
        }
        results.push(sample);
    }
    let invalid: Vec<_> = results
        .iter()
        .filter(|s| s["count_ok"] != true || s["page_size_ok"] != true)
        .map(|s| s["id"].as_str().unwrap().to_owned())
        .collect();
    let query_pass_ms = ms(query_start.elapsed());
    let regex_samples = if options.scan_comparison {
        Vec::new()
    } else {
        runtime.block_on(regex_bench(&built.collections))?
    };
    let modifiers = if options.scan_comparison {
        Vec::new()
    } else {
        runtime.block_on(modifier_bench(&built.collections))?
    };
    let facets = if options.scan_comparison {
        Vec::new()
    } else {
        runtime.block_on(facet_bench(&built.collections))?
    };
    let raw = if options.scan_comparison {
        Value::Null
    } else {
        runtime.block_on(fallback_bench())?
    };
    let domain = if options.scan_comparison {
        Vec::new()
    } else {
        runtime.block_on(domain_bench(&built.collections))?
    };
    let collation = if options.scan_comparison {
        Vec::new()
    } else {
        runtime.block_on(collation_bench(&built.collections))?
    };
    let evidence = if options.scan_comparison {
        Vec::new()
    } else {
        runtime.block_on(evidence_bench(&built.collections))?
    };
    let extended_out = if options.scan_comparison || options.legacy_only {
        None
    } else {
        let ext_counts = extended::load_extended_counts()?;
        let expected = (!ext_counts.is_empty()).then_some(&ext_counts);
        Some(runtime.block_on(extended::run_extended(options.build, expected))?)
    };
    let total_ms = ms(started.elapsed());
    let mut report = json!({
        "setup_ms": setup_ms,
        "query_pass_ms": query_pass_ms,
        "total_ms": total_ms,
        "builds": built.builds,
        "queries": results,
        "regex_queries": regex_samples,
        "modifier_queries": modifiers,
        "facets": facets,
        "evidence": evidence,
        "collation": collation,
        "domain": domain,
        "raw_fallback": raw,
    });
    let mut all_invalid = invalid;
    if let Some(ext) = extended_out {
        report["extended_build_ms"] = json!(ext.build_ms);
        report["extended_pass_ms"] = json!(ext.pass_ms);
        report["extended_count"] = json!(ext.queries.len());
        report["all_queries_count"] = json!(cases.len() + ext.queries.len());
        report["extended_by_category"] = ext.by_category;
        report["extended_queries"] = Value::Array(ext.queries);
        all_invalid.extend(ext.invalid);
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    if !all_invalid.is_empty() {
        return Err(format!(
            "Musenalm verification failed for {}",
            all_invalid.join(", ")
        )
        .into());
    }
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
    // The prototype FTS oracle counts strings. Native FTS also visits numeric tokens.
    let prototype = &counts["counts"][&case.id];
    let expected = expected_count(counts, case);
    if expected != prototype {
        sample["prototype_expected"] = prototype.clone();
    }
    sample["expected"] = expected.clone();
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

fn indexed_file_paths<L: FileLoader>(col: &FileCollection<L>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = col
        .files()
        .filter(|entry| matches!(entry.status, FileStatus::Indexed(_)))
        .map(|entry| entry.path.to_path_buf())
        .collect();
    paths.sort();
    paths
}

fn run_query_pass<L: FileLoader>(
    runtime: &tokio::runtime::Runtime,
    cases: &[Case],
    collections: &[(&str, &FileCollection<L>)],
    scans: Option<&ScanTimes>,
) -> Result<QueryPassSummary, Box<dyn std::error::Error>> {
    assert!(!cases.is_empty());
    assert!(!collections.is_empty());
    let started = Instant::now();
    let mut indexed_20q_ms = 0.0;
    let mut fts_29q_ms = 0.0;
    let mut totals = Vec::with_capacity(cases.len());
    let mut first_bad_page = None;
    for c in cases {
        let sample = runtime
            .block_on(run(c, collections, false))
            .map_err(|e| std::io::Error::other(format!("{}: {e}", c.id)))?;
        if let Some(scans) = scans {
            scans.worker_ns.swap(0, Ordering::Relaxed);
        }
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
    let baseline = {
        let cols = collection_refs(collections);
        run_query_pass(runtime, cases, &cols, Some(scans))?
    };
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
    let tombstoned = {
        let cols = collection_refs(collections);
        run_query_pass(runtime, cases, &cols, Some(scans))?
    };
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
const RELOCATE_COLLECTIONS: [&str; 3] = ["agents", "entries", "series"];

const _: () = {
    assert!(EXPECTED_COLLECTIONS == 7);
    assert!(M5_TOUCH_FILES > 0);
    assert!(RELOCATE_COLLECTIONS.len() == 3);
};

/// Persistence benchmark mode and optional target index directory selected on the command line.
enum PersistMode {
    SaveCache(PathBuf),
    BuildToCache(PathBuf),
    OpenCache(PathBuf),
    IncrementalBench(PathBuf),
    M5Bench(PathBuf),
    RelocateCheck,
}

/// Total byte size and immutable segment file count inside one directory or directory tree.
struct CacheDirStats {
    cache_bytes: u64,
    segment_files: u64,
}

/// Shared query and wall-clock context for persisted query passes and verification.
struct OpenPass<'a> {
    cases: &'a [Case],
    counts: &'a Value,
    started: Instant,
    setup_ms: f64,
}

/// Built `JsonIndex` together with per-collection build latencies and total wall build time.
struct BuiltJsonIndex {
    index: JsonIndex,
    build_ms: f64,
    col_build_ms: BTreeMap<String, f64>,
}

/// Timing and refresh summary from applying one 10-file in-place update on a `JsonIndex` collection.
struct IndexUpdateRun {
    elapsed_ms: f64,
    summary: RefreshSummary,
}

/// Timings and file counts from a no-op `refresh()` across all collections in a `JsonIndex`.
struct IndexNoopRefreshRun {
    total_ms: f64,
    contents_ms: Option<f64>,
    files_unchanged: u64,
    files_metadata_only: u64,
}

/// RAII guard removing a temporary workspace directory on drop.
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create(prefix: &str) -> Result<Self, std::io::Error> {
        assert!(!prefix.is_empty());
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!("{prefix}_{}_{nanos}", std::process::id()));
        fs::create_dir_all(&path)?;
        assert!(path.is_dir());
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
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
    assert!(
        segment_files > 0,
        "cache directory {} has no segment files",
        dir.display()
    );
    Ok(CacheDirStats {
        cache_bytes,
        segment_files,
    })
}

fn measure_dir_tree(root: &Path) -> Result<CacheDirStats, std::io::Error> {
    if !root.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("missing index directory: {}", root.display()),
        ));
    }
    let mut stack = vec![root.to_path_buf()];
    let mut cache_bytes = 0u64;
    let mut segment_files = 0u64;
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                cache_bytes += meta.len();
                if entry.file_name().to_str().is_some_and(is_segment_file) {
                    segment_files += 1;
                }
            }
        }
    }
    assert!(cache_bytes > 0);
    assert!(segment_files > 0);
    Ok(CacheDirStats {
        cache_bytes,
        segment_files,
    })
}

fn expected_count<'a>(counts: &'a Value, case: &Case) -> &'a Value {
    counts["native_fts_counts"]
        .get(&case.id)
        .unwrap_or(&counts["counts"][&case.id])
}

fn count_matched_totals(cases: &[Case], totals: &[u64], counts: &Value) -> u64 {
    assert_eq!(cases.len(), totals.len());
    let mut matched = 0u64;
    for (case, &total) in cases.iter().zip(totals) {
        if expected_count(counts, case).as_u64() == Some(total) {
            matched += 1;
        }
    }
    assert!(matched <= cases.len() as u64);
    matched
}

fn build_json_index(
    runtime: &tokio::runtime::Runtime,
    schemas: Vec<(String, PathBuf, Settings)>,
    build: BuildOptions,
) -> Result<BuiltJsonIndex, Box<dyn std::error::Error>> {
    assert!(!schemas.is_empty());
    let expected = schemas.len();
    let mut index = JsonIndex::new();
    let mut col_build_ms = BTreeMap::new();
    let build_started = Instant::now();
    for (name, path, settings) in schemas {
        let col_started = Instant::now();
        let loader = JsonLoader::new(path)?;
        runtime.block_on(index.build_collection(name.clone(), loader, settings, build))?;
        col_build_ms.insert(name, ms(col_started.elapsed()));
    }
    let build_ms = ms(build_started.elapsed());
    assert_eq!(index.len(), expected);
    Ok(BuiltJsonIndex {
        index,
        build_ms,
        col_build_ms,
    })
}

fn run_persist_mode(
    mode: PersistMode,
    runtime: &tokio::runtime::Runtime,
    build: BuildOptions,
    pass: &OpenPass<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    assert!(!pass.cases.is_empty());
    assert!(pass.setup_ms >= 0.0);
    match mode {
        PersistMode::BuildToCache(dir) => run_build_to_cache(runtime, build, pass, &dir),
        PersistMode::SaveCache(dir) => run_save_cache(runtime, build, &dir),
        PersistMode::OpenCache(dir) => run_open_cache(runtime, build, pass, &dir),
        PersistMode::IncrementalBench(dir) => run_persist_incremental_bench(runtime, build, &dir),
        PersistMode::M5Bench(dir) => run_m5_bench(runtime, build, &dir),
        PersistMode::RelocateCheck => run_relocate_check(runtime, build, pass),
    }
}

fn run_build_to_cache(
    runtime: &tokio::runtime::Runtime,
    build: BuildOptions,
    pass: &OpenPass<'_>,
    index_dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let schemas = fixture::schemas()?;
    let start = Instant::now();
    let mut builder = JsonIndex::cache_builder(
        index_dir,
        build,
        CacheOptions::default(),
        &obj_core::CancelToken::none(),
    )?;
    for (name, path, settings) in schemas {
        runtime.block_on(builder.add_collection(name, JsonLoader::new(path)?, settings))?;
    }
    let mut index = builder.finish()?;
    let build_to_cache_ms = ms(start.elapsed());
    index.set_path_root(fixture::root().canonicalize()?);
    let tree = measure_dir_tree(index_dir)?;
    let refs: Vec<_> = index.collections().collect();
    let query = run_query_pass(runtime, pass.cases, &refs, None)?;
    let matched = count_matched_totals(pass.cases, &query.totals, pass.counts);
    assert_eq!(matched, 150);
    assert!(query.all_page_sizes_ok);
    println!(
        "{}",
        json!({"mode":"build-to-cache","build_to_cache_ms":build_to_cache_ms,
        "query_pass_ms":query.pass_ms, "total_cache_bytes":tree.cache_bytes,
        "total_segment_files":tree.segment_files,"counts_matched":matched,
        "all_page_sizes_ok":query.all_page_sizes_ok})
    );
    Ok(())
}

fn run_save_cache(
    runtime: &tokio::runtime::Runtime,
    build: BuildOptions,
    index_dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    assert!(!index_dir.as_os_str().is_empty());
    let schemas = fixture::schemas()?;
    assert_eq!(schemas.len(), EXPECTED_COLLECTIONS);
    let built = build_json_index(runtime, schemas, build)?;

    let save_started = Instant::now();
    built.index.save(index_dir)?;
    let save_total_ms = ms(save_started.elapsed());

    let index_bin_bytes = fs::metadata(index_dir.join("index.bin"))?.len();
    let tree = measure_dir_tree(index_dir)?;
    let mut col_bytes_sum = 0u64;
    let mut col_segments_sum = 0u64;
    let mut collections = Vec::with_capacity(built.index.len());
    for (name, col) in built.index.collections() {
        let stats = measure_cache_dir(&index_dir.join("collections").join(name))?;
        col_bytes_sum += stats.cache_bytes;
        col_segments_sum += stats.segment_files;
        collections.push(json!({
            "collection": name,
            "records": col.catalog().len(),
            "build_ms": built.col_build_ms[name],
            "cache_bytes": stats.cache_bytes,
            "segment_files": stats.segment_files,
        }));
    }
    assert_eq!(tree.cache_bytes, index_bin_bytes + col_bytes_sum);
    assert_eq!(tree.segment_files, col_segments_sum);
    assert!(tree.segment_files >= EXPECTED_COLLECTIONS as u64);
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "build_ms": built.build_ms,
            "save_total_ms": save_total_ms,
            "index_bin_bytes": index_bin_bytes,
            "total_cache_bytes": tree.cache_bytes,
            "total_segment_files": tree.segment_files,
            "collections": collections,
        }))?
    );
    Ok(())
}

fn run_open_only(dir: &Path, build: BuildOptions) -> Result<(), Box<dyn std::error::Error>> {
    let start = Instant::now();
    let index = JsonIndex::open(dir, build, CacheOptions::default())?;
    let open_total_ms = ms(start.elapsed());
    let records: usize = index
        .collections()
        .map(|(_, col)| col.catalog().len())
        .sum();
    assert_eq!(index.len(), EXPECTED_COLLECTIONS);
    assert_eq!(records, 148_486);
    println!(
        "{}",
        json!({"mode":"open-only","open_total_ms":open_total_ms,
            "collections":index.len(),"records":records})
    );
    Ok(())
}

fn run_open_cache(
    runtime: &tokio::runtime::Runtime,
    build: BuildOptions,
    pass: &OpenPass<'_>,
    index_dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    assert!(!index_dir.as_os_str().is_empty());
    let open_started = Instant::now();
    let mut index = JsonIndex::open(index_dir, build, CacheOptions::default())?;
    index.set_path_root(fixture::root().canonicalize()?);
    let open_total_ms = ms(open_started.elapsed());
    assert_eq!(index.len(), EXPECTED_COLLECTIONS);
    assert!(index.collections().all(|(_, col)| col.saved_at().is_some()));

    let col_refs: Vec<(&str, &FileCollection<JsonLoader>)> = index.collections().collect();
    let opens: Vec<Value> = col_refs
        .iter()
        .map(|(name, col)| json!({"collection": name, "records": col.catalog().len()}))
        .collect();
    let query = run_query_pass(runtime, pass.cases, &col_refs, None)?;
    let counts_matched = count_matched_totals(pass.cases, &query.totals, pass.counts);
    let total_ms = ms(pass.started.elapsed());
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "setup_ms": pass.setup_ms,
            "open_total_ms": open_total_ms,
            "collections": index.len(),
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

fn apply_update_10_in_place<L: FileLoader>(
    runtime: &tokio::runtime::Runtime,
    contents: &mut FileCollection<L>,
) -> Result<IndexUpdateRun, Box<dyn std::error::Error>> {
    let paths_10: Vec<PathBuf> = indexed_file_paths(contents)
        .into_iter()
        .take(REFRESH_UPDATE_FILES)
        .collect();
    assert_eq!(
        paths_10.len(),
        REFRESH_UPDATE_FILES,
        "expected at least {REFRESH_UPDATE_FILES} indexed files in contents"
    );
    let started = Instant::now();
    let summary = runtime.block_on(contents.apply_changes(FileMutation {
        updated: paths_10,
        ..Default::default()
    }))?;
    let elapsed_ms = ms(started.elapsed());
    let expected = REFRESH_UPDATE_FILES as u64;
    assert_eq!(summary.files_updated, expected);
    assert_eq!(summary.records_added, expected);
    assert_eq!(summary.records_deleted, expected);
    assert!(summary.segments_added >= 1);
    Ok(IndexUpdateRun {
        elapsed_ms,
        summary,
    })
}

fn run_persist_incremental_bench(
    runtime: &tokio::runtime::Runtime,
    build: BuildOptions,
    index_dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    assert!(!index_dir.as_os_str().is_empty());
    let contents_dir = index_dir.join("collections").join("contents");
    let segments_before = measure_cache_dir(&contents_dir)?.segment_files;
    let open_started = Instant::now();
    let mut index = JsonIndex::open(index_dir, build, CacheOptions::default())?;
    let open_ms = ms(open_started.elapsed());
    assert_eq!(index.len(), EXPECTED_COLLECTIONS);

    let contents = index
        .collection_mut("contents")
        .ok_or("missing contents collection for --persist-incremental-bench")?;
    let update = apply_update_10_in_place(runtime, contents)?;

    let save_started = Instant::now();
    index.save(index_dir)?;
    let save_delta_ms = ms(save_started.elapsed());
    let segments_after = measure_cache_dir(&contents_dir)?.segment_files;
    assert_eq!(
        segments_after,
        segments_before + u64::from(update.summary.segments_added),
        "expected seg_*.idx count to increase by summary.segments_added"
    );
    drop(index);

    let reopen_started = Instant::now();
    let reopened = JsonIndex::open(index_dir, build, CacheOptions::default())?;
    let reopen_ms = ms(reopen_started.elapsed());
    assert_eq!(reopened.len(), EXPECTED_COLLECTIONS);
    let reopened_contents = reopened
        .collection("contents")
        .ok_or("missing contents collection after reopen")?;
    assert_eq!(
        reopened_contents.catalog().len(),
        CONTENTS_EXPECTED_RECORDS,
        "reopened contents catalog length mismatch"
    );
    let total_incremental_ms = open_ms + update.elapsed_ms + save_delta_ms + reopen_ms;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "open_ms": open_ms,
            "update_10_ms": update.elapsed_ms,
            "update_10_records_added": update.summary.records_added,
            "update_10_records_deleted": update.summary.records_deleted,
            "update_10_segments_added": update.summary.segments_added,
            "save_delta_ms": save_delta_ms,
            "reopen_ms": reopen_ms,
            "total_incremental_ms": total_incremental_ms,
            "segments_before": segments_before,
            "segments_after": segments_after,
        }))?
    );
    Ok(())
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
    segments_added: u32,
    deleted_records: u64,
}

/// Metrics from an incremental 10-file update and `JsonIndex::save()` on `contents`.
struct Edit10SaveRun {
    update_ms: f64,
    records_added: u64,
    records_deleted: u64,
    save_ms: f64,
    segments_before: u64,
    segments_after: u64,
}

fn bench_index_noop_refresh(
    runtime: &tokio::runtime::Runtime,
    index: &mut JsonIndex,
    expected_files: u64,
) -> Result<IndexNoopRefreshRun, Box<dyn std::error::Error>> {
    assert!(!index.is_empty());
    assert!(expected_files > 0);
    let names: Vec<String> = index.collections().map(|(n, _)| n.to_owned()).collect();
    let started = Instant::now();
    let mut contents_ms = None;
    let mut files_unchanged = 0u64;
    let mut files_metadata_only = 0u64;
    let mut files_added = 0u64;
    let mut files_updated = 0u64;
    let mut files_removed = 0u64;
    let mut segments_added = 0u32;
    for name in &names {
        let col = index
            .collection_mut(name)
            .expect("collection exists during refresh");
        let col_started = Instant::now();
        let summary = runtime.block_on(col.refresh())?;
        if name == "contents" {
            contents_ms = Some(ms(col_started.elapsed()));
        }
        files_unchanged += summary.files_unchanged;
        files_metadata_only += summary.files_metadata_only;
        files_added += summary.files_added;
        files_updated += summary.files_updated;
        files_removed += summary.files_removed;
        segments_added += summary.segments_added;
    }
    let total_ms = ms(started.elapsed());
    assert_eq!(files_added, 0, "no-op refresh must add 0 files");
    assert_eq!(files_updated, 0, "no-op refresh must update 0 files");
    assert_eq!(files_removed, 0, "no-op refresh must remove 0 files");
    assert_eq!(files_metadata_only, 0, "no-op refresh must hash 0 files");
    assert_eq!(segments_added, 0, "no-op refresh must add 0 segments");
    assert_eq!(
        files_unchanged, expected_files,
        "no-op refresh must match expected file count"
    );
    Ok(IndexNoopRefreshRun {
        total_ms,
        contents_ms,
        files_unchanged,
        files_metadata_only,
    })
}

fn bench_touch_50_refresh(
    runtime: &tokio::runtime::Runtime,
    contents: &mut FileCollection<JsonLoader>,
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
    let started = Instant::now();
    let summary = runtime.block_on(contents.refresh())?;
    let refresh_ms = ms(started.elapsed());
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
    guard.restore()?;
    Ok(Touch50Run {
        refresh_ms,
        metadata_only: summary.files_metadata_only,
        segments_added: summary.segments_added,
        deleted_records,
    })
}

fn bench_edit_10_save(
    runtime: &tokio::runtime::Runtime,
    index: &mut JsonIndex,
    index_dir: &Path,
) -> Result<Edit10SaveRun, Box<dyn std::error::Error>> {
    let contents_dir = index_dir.join("collections").join("contents");
    let segments_before = measure_cache_dir(&contents_dir)?.segment_files;
    assert!(segments_before >= 1);
    let contents = index
        .collection_mut("contents")
        .ok_or("missing contents collection for edit-10 save")?;
    let update = apply_update_10_in_place(runtime, contents)?;
    let save_started = Instant::now();
    index.save(index_dir)?;
    let save_ms = ms(save_started.elapsed());
    let segments_after = measure_cache_dir(&contents_dir)?.segment_files;
    assert_eq!(
        segments_after,
        segments_before + u64::from(update.summary.segments_added),
        "expected seg_*.idx count to increase by summary.segments_added"
    );
    Ok(Edit10SaveRun {
        update_ms: update.elapsed_ms,
        records_added: update.summary.records_added,
        records_deleted: update.summary.records_deleted,
        save_ms,
        segments_before,
        segments_after,
    })
}

fn run_m5_bench(
    runtime: &tokio::runtime::Runtime,
    build: BuildOptions,
    index_dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    assert!(!index_dir.as_os_str().is_empty());
    let open_started = Instant::now();
    let mut index = JsonIndex::open(index_dir, build, CacheOptions::default())?;
    let open_total_ms = ms(open_started.elapsed());
    assert_eq!(index.len(), EXPECTED_COLLECTIONS);

    let noop = bench_index_noop_refresh(runtime, &mut index, M5_EXPECTED_FILES)?;
    let noop_contents_ms = noop
        .contents_ms
        .ok_or("missing contents collection for --m5-bench")?;
    let contents = index
        .collection_mut("contents")
        .ok_or("missing contents collection for --m5-bench")?;
    let touch = bench_touch_50_refresh(runtime, contents)?;
    let edit = bench_edit_10_save(runtime, &mut index, index_dir)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "open_total_ms": open_total_ms,
            "refresh_noop_all_ms": noop.total_ms,
            "refresh_noop_contents_ms": noop_contents_ms,
            "refresh_noop_unchanged": noop.files_unchanged,
            "refresh_noop_metadata_only": noop.files_metadata_only,
            "touch_50_refresh_ms": touch.refresh_ms,
            "touch_50_metadata_only": touch.metadata_only,
            "touch_50_segments_added": touch.segments_added,
            "touch_50_deleted_records": touch.deleted_records,
            "edit_10_update_ms": edit.update_ms,
            "edit_10_records_added": edit.records_added,
            "edit_10_records_deleted": edit.records_deleted,
            "edit_10_save_ms": edit.save_ms,
            "segments_before": edit.segments_before,
            "segments_after": edit.segments_after,
        }))?
    );
    Ok(())
}

fn copy_collection_files(src: &Path, dst: &Path) -> Result<u64, std::io::Error> {
    assert!(src.is_dir());
    fs::create_dir_all(dst)?;
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
    let mut copied = 0u64;
    while let Some((cur_src, cur_dst)) = stack.pop() {
        for entry in fs::read_dir(&cur_src)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            let target = cur_dst.join(entry.file_name());
            if meta.is_dir() {
                fs::create_dir_all(&target)?;
                stack.push((entry.path(), target));
            } else if meta.is_file() {
                fs::copy(entry.path(), &target)?;
                copied += 1;
            }
        }
    }
    assert!(copied > 0);
    Ok(copied)
}

/// Copied subset of Musenalm collections prepared inside a temporary relocation workspace.
struct RelocateWorkspace {
    schemas: Vec<(String, PathBuf, Settings)>,
    copied_files: u64,
    copy_ms: f64,
}

fn copy_relocate_workspace(
    data_root: &Path,
) -> Result<RelocateWorkspace, Box<dyn std::error::Error>> {
    let started = Instant::now();
    let all_schemas = fixture::schemas()?;
    assert_eq!(all_schemas.len(), EXPECTED_COLLECTIONS);
    let mut schemas = Vec::with_capacity(RELOCATE_COLLECTIONS.len());
    let mut copied_files = 0u64;
    for (name, src_dir, settings) in all_schemas {
        if !RELOCATE_COLLECTIONS.contains(&name.as_str()) {
            continue;
        }
        let dst_dir = data_root.join(&name);
        copied_files += copy_collection_files(&src_dir, &dst_dir)?;
        schemas.push((name, dst_dir, settings));
    }
    let copy_ms = ms(started.elapsed());
    assert_eq!(schemas.len(), RELOCATE_COLLECTIONS.len());
    assert!(copied_files > 0);
    Ok(RelocateWorkspace {
        schemas,
        copied_files,
        copy_ms,
    })
}

fn assert_paths_under_prefix(index: &JsonIndex, prefix: &Path) -> u64 {
    assert!(prefix.is_absolute());
    assert!(!index.is_empty());
    let mut checked = 0u64;
    for (_, col) in index.collections() {
        for entry in col.files() {
            assert!(
                entry.path.starts_with(prefix),
                "relocated path {} does not start with {}",
                entry.path.display(),
                prefix.display()
            );
            checked += 1;
        }
    }
    assert!(checked > 0);
    checked
}

/// Baseline timings and query totals captured before renaming the relocation workspace.
struct PreparedRelocation {
    copied_files: u64,
    copy_ms: f64,
    build_ms: f64,
    save_ms: f64,
    rename_ms: f64,
    before_totals: Vec<u64>,
}

fn prepare_relocated_workspace(
    runtime: &tokio::runtime::Runtime,
    build: BuildOptions,
    subset_cases: &[Case],
    ws_a: &Path,
    ws_b: &Path,
) -> Result<PreparedRelocation, Box<dyn std::error::Error>> {
    assert!(!subset_cases.is_empty());
    let workspace = copy_relocate_workspace(&ws_a.join("data"))?;
    let built = build_json_index(runtime, workspace.schemas, build)?;
    let before_refs: Vec<_> = built.index.collections().collect();
    let before_query = run_query_pass(runtime, subset_cases, &before_refs, None)?;
    assert!(before_query.all_page_sizes_ok);

    let save_started = Instant::now();
    built.index.save(ws_a.join("musenalm.idx"))?;
    let save_ms = ms(save_started.elapsed());
    let build_ms = built.build_ms;
    drop(built);

    let rename_started = Instant::now();
    fs::rename(ws_a, ws_b)?;
    let rename_ms = ms(rename_started.elapsed());
    assert!(!ws_a.exists());
    assert!(ws_b.is_dir());
    Ok(PreparedRelocation {
        copied_files: workspace.copied_files,
        copy_ms: workspace.copy_ms,
        build_ms,
        save_ms,
        rename_ms,
        before_totals: before_query.totals,
    })
}

fn run_relocate_check(
    runtime: &tokio::runtime::Runtime,
    build: BuildOptions,
    pass: &OpenPass<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let guard = TempDirGuard::create("obj_relocate_check")?;
    let ws_a = guard.path.join("ws_a");
    let ws_b = guard.path.join("ws_b");
    let subset_cases: Vec<Case> = pass
        .cases
        .iter()
        .filter(|c| RELOCATE_COLLECTIONS.contains(&c.collection.as_str()))
        .cloned()
        .collect();
    let prep = prepare_relocated_workspace(runtime, build, &subset_cases, &ws_a, &ws_b)?;

    let open_started = Instant::now();
    let mut relocated = JsonIndex::open(ws_b.join("musenalm.idx"), build, CacheOptions::default())?;
    relocated.set_path_root(&ws_b);
    let open_ms = ms(open_started.elapsed());
    assert_eq!(relocated.len(), RELOCATE_COLLECTIONS.len());
    let ws_b_abs = std::path::absolute(&ws_b)?;
    let paths_verified = assert_paths_under_prefix(&relocated, &ws_b_abs);
    assert_eq!(paths_verified, prep.copied_files);

    let noop = bench_index_noop_refresh(runtime, &mut relocated, prep.copied_files)?;
    let after_refs: Vec<_> = relocated.collections().collect();
    let after_query = run_query_pass(runtime, &subset_cases, &after_refs, None)?;
    assert_eq!(after_query.totals, prep.before_totals);
    assert!(after_query.all_page_sizes_ok);
    let counts_matched = count_matched_totals(&subset_cases, &after_query.totals, pass.counts);
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "collections": RELOCATE_COLLECTIONS,
            "files": prep.copied_files,
            "paths_verified": paths_verified,
            "copy_ms": prep.copy_ms,
            "build_ms": prep.build_ms,
            "save_ms": prep.save_ms,
            "rename_ms": prep.rename_ms,
            "open_ms": open_ms,
            "refresh_noop_ms": noop.total_ms,
            "refresh_noop_unchanged": noop.files_unchanged,
            "refresh_noop_metadata_only": noop.files_metadata_only,
            "query_pass_ms": after_query.pass_ms,
            "queries_checked": subset_cases.len(),
            "queries_matched_before": after_query.totals == prep.before_totals,
            "counts_matched": counts_matched,
            "all_page_sizes_ok": after_query.all_page_sizes_ok,
        }))?
    );
    Ok(())
}

/// Command-line benchmark mode and index build options.
struct BenchOptions {
    open_only: bool,
    relations: bool,
    extended_only: bool,
    legacy_only: bool,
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
        open_only: false,
        relations: false,
        extended_only: false,
        legacy_only: false,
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
            "--open-only" => opts.open_only = true,
            "--relations" => opts.relations = true,
            "--extended-only" => opts.extended_only = true,
            "--legacy-only" => opts.legacy_only = true,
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
            "--build-to-cache" => {
                let dir = parse_path_arg("--build-to-cache", args.next())?;
                set_persist_mode(&mut opts.persist, PersistMode::BuildToCache(dir))?;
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
            "--relocate-check" => {
                set_persist_mode(&mut opts.persist, PersistMode::RelocateCheck)?;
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
        "usage: bench_musenalm_json [--relations|--extended-only|--legacy-only|--build-only|",
        "--delete-bench|--refresh-bench|--scan-client|--scan-bytes|",
        "--build-to-cache DIR|--save-cache DIR|",
        "--open-cache DIR [--open-only]|--persist-incremental-bench DIR|",
        "--m5-bench DIR|--relocate-check] ",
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
            "--build-to-cache, --save-cache, --open-cache, ",
            "--persist-incremental-bench, --m5-bench, and ",
            "--relocate-check are mutually exclusive",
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
    if opts.open_only
        && (opts.relations
            || opts.extended_only
            || !matches!(opts.persist, Some(PersistMode::OpenCache(_))))
    {
        return Err(usage_error());
    }
    if opts.extended_only && opts.legacy_only {
        return Err("--extended-only and --legacy-only are mutually exclusive".into());
    }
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
            "--build-to-cache, --save-cache, --open-cache, ",
            "--persist-incremental-bench, --m5-bench, and ",
            "--relocate-check cannot be combined with --build-only, --delete-bench, ",
            "--refresh-bench, --scan-client, or --scan-bytes",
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
