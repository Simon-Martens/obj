//! Full file-backed run of the prototype's 150 Musenalm requests.
//! Pass `--build-only` to measure discovery and ingestion without running queries.
//! Compare the default async build with `--worker-batch` and `--worker-file`.
mod adapter;
#[path = "../musenalm/fixture.rs"]
mod fixture;
use obj_core::{
    BuildOptions, CaseSensitivity, Error, FileCollection, FileLoader, Query, Record, Sort,
    SortDirection, Term,
    ingestion::{FileHit, FileInput, ScanQuery, ScanResult, WorkerLocalFileLoader, WorkerRead},
};
use obj_loader_json::JsonLoader;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    hint::black_box,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Wall time in discovery and cumulative worker time on the build path.
#[derive(Default)]
struct BuildTimes {
    discovery: OnceLock<Duration>,
    decode_ns: AtomicU64,
    insert_ns: AtomicU64,
}

/// Concurrent loader verification across the collections touched by one request.
#[derive(Default)]
struct ScanTimes {
    worker_ns: AtomicU64,
    candidates: AtomicU64,
}

/// Time the callbacks while the production JSON loader supplies records and verifies candidates.
struct TimedLoader {
    json: JsonLoader,
    times: Arc<BuildTimes>,
    scans: Arc<ScanTimes>,
}
impl FileLoader for TimedLoader {
    type Scratch = String;
    async fn files(&self) -> Result<Vec<std::path::PathBuf>, Error> {
        let start = Instant::now();
        let paths = self.json.files().await?;
        self.times.discovery.set(start.elapsed()).unwrap();
        Ok(paths)
    }
    async fn records(
        &self,
        input: FileInput<'_>,
        scratch: &mut String,
        emit: impl FnMut(std::ops::Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        self.records_sync(input, scratch, emit)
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
        self.scans.candidates.fetch_add(1, Ordering::Relaxed);
        result
    }
}

impl WorkerLocalFileLoader for TimedLoader {
    fn records_sync(
        &self,
        input: FileInput<'_>,
        scratch: &mut String,
        mut emit: impl FnMut(std::ops::Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        let start = Instant::now();
        self.json.records_sync(input, scratch, |range, id, row| {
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

/// Translate the manifest's fixed syntax. For adapter cases, the native portion narrows candidates.
fn prepare(c: &Case) -> Result<(Query<'static>, bool), Error> {
    let (filter, post) = match c.id.as_str() {
        "Q034" | "Q047" => (None, false),
        "Q063" | "Q064" | "Q067" | "Q070" | "Q072" | "Q077" | "Q109" | "Q111" | "Q119" | "Q124"
        | "Q125" => (None, true),
        "Q080" => (
            Some("data.description != null || data.description = null"),
            false,
        ),
        "Q108" => (
            Some("data.gnd.preferredName != null || data.gnd.preferredName = null"),
            false,
        ),
        "Q085" => (Some(r#"language[*] = "ger""#), false),
        "Q106" => (Some("data = null"), false),
        "Q107" | "Q147" => (Some("data != null"), false),
        "Q110" => (Some("edit_fielddata = null"), false),
        "Q112" => (Some("musenalm_deprecated = null"), false),
        "Q113" | "Q117" => (None, false),
        "Q114" => (Some("places[0] != null || places[0] = null"), false),
        "Q115" => (Some("items[1] != null || items[1] = null"), false),
        "Q116" => (
            Some("contributors[0] != null || contributors[0] = null"),
            false,
        ),
        "Q118" => (
            Some("contributors[2] != null || contributors[2] = null"),
            false,
        ),
        "Q121" | "Q140" => (Some("entries[2] != null || entries[2] = null"), false),
        "Q122" => (
            Some("related_entries[0] != null || related_entries[0] = null"),
            false,
        ),
        "Q123" => (Some("media[0] != null || media[0] = null"), false),
        "Q149" => (Some("entries[2] != null || entries[2] = null"), true),
        "Q150" => (
            Some(
                r#"(edit_state = "Edited" || edit_state = "Review") && year >= 1800 && (places[0] != null || places[0] = null)"#,
            ),
            true,
        ),
        _ => (c.filter.as_deref(), false),
    };
    let mut query = filter.map(Query::parse).transpose()?.unwrap_or_default();
    if c.id == "Q113" || c.id == "Q117" {
        let path = if c.id == "Q113" {
            "places"
        } else {
            "contributors"
        };
        query.terms.push(Term::Compare {
            path: path.parse()?,
            comparison: obj_core::Comparison::Eq,
            literal: obj_core::Literal::Array(Vec::new()),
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
    Ok((query, post))
}

fn deliver(c: &Case, hit: &FileHit<'_>) -> Result<(), Error> {
    match c.return_mode.as_str() {
        "bytes" => {
            black_box(fs::read(hit.path)?);
        }
        "logical" => {
            black_box(adapter::document(hit)?);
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

async fn run(c: &Case, collections: &Collections) -> Result<Value, Box<dyn std::error::Error>> {
    let start = Instant::now();
    let (mut query, post) = prepare(c)?;
    let planning = ms(start.elapsed());
    let mut total = 0;
    let mut emitted = 0;
    let mut first = None;
    let mut emit = |hit: &FileHit<'_>| -> Result<(), Error> {
        deliver(c, hit)?;
        first.get_or_insert_with(|| ms(start.elapsed()));
        emitted += 1;
        Ok(())
    };
    let lookup = matches!(c.id.as_str(), "Q034" | "Q047");
    let compound = c.sort.len() > 1;
    if !compound && !post {
        query.offset = c.offset;
        query.limit = Some(c.limit);
    }
    let query = Arc::new(query);
    for (name, col) in collections {
        if c.collection != "*" && &c.collection != name {
            continue;
        }
        if lookup {
            let id = c.filter.as_ref().unwrap().split('"').nth(1).unwrap();
            if let Some(hit) = col.catalog().metadata(id) {
                total += 1;
                emit(&hit)?;
            }
        } else if post || compound {
            let mut hits = Vec::new();
            col.execute(query.clone(), |hit| {
                if adapter::accepts(&c.id, &hit)? {
                    hits.push(hit);
                }
                Ok::<_, Error>(())
            })
            .await?;
            total += hits.len() as u64;
            if compound {
                hits = adapter::compound(hits, &c.sort)?;
            }
            for h in hits.iter().skip(c.offset as usize).take(c.limit as usize) {
                emit(h)?;
            }
        } else {
            // Global cases have no sort or offset. Keep counting after the global page fills.
            let scoped = if c.collection == "*" {
                let mut scoped = (*query).clone();
                scoped.limit = Some(c.limit.saturating_sub(total));
                Arc::new(scoped)
            } else {
                query.clone()
            };
            total += col.execute(scoped, |hit| emit(&hit)).await?.total;
        }
    }
    let elapsed = ms(start.elapsed());
    let route = if lookup {
        "catalog"
    } else if compound {
        "client compound sort"
    } else if post {
        "client filter"
    } else if c.return_mode != "locator" {
        "client payload"
    } else {
        "native"
    };
    Ok(
        json!({"id":c.id,"route":route,"total":total,"emitted":emitted,"ms":elapsed,"prepare_ms":planning,"first_ms":first}),
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut build_only = false;
    let mut schedule = None;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--build-only" => build_only = true,
            "--worker-batch" if schedule.is_none() => schedule = Some(WorkerRead::Batch),
            "--worker-file" if schedule.is_none() => schedule = Some(WorkerRead::File),
            _ => {
                return Err(
                    "usage: bench_musenalm_json [--build-only] [--worker-batch | --worker-file]"
                        .into(),
                );
            }
        }
    }
    let started = Instant::now();
    let runtime = tokio::runtime::Builder::new_multi_thread().build()?;
    let cases: Vec<Case> = serde_json::from_str(include_str!("queries.json"))?;
    let counts: Value = serde_json::from_str(include_str!("counts.json"))?;
    let schemas = fixture::schemas()?;
    let setup_ms = ms(started.elapsed());
    let mut collections = Collections::new();
    let mut builds = Vec::new();
    let scans = Arc::new(ScanTimes::default());
    for (name, path, settings) in schemas {
        let start = Instant::now();
        let times = Arc::new(BuildTimes::default());
        let loader = TimedLoader {
            json: JsonLoader::new(path)?,
            times: times.clone(),
            scans: scans.clone(),
        };
        let options = BuildOptions::default();
        let col = match schedule {
            Some(read) => runtime.block_on(FileCollection::build_worker_local(
                loader, settings, options, read,
            ))?,
            None => runtime.block_on(FileCollection::build(loader, settings, options))?,
        };
        let elapsed = start.elapsed();
        let discover = *times.discovery.get().unwrap();
        builds.push(json!({"collection":name,"records":col.catalog().len(),"discovery_ms":ms(discover),"ingest_index_ms":ms(elapsed-discover),"worker_decode_ms":times.decode_ns.load(Ordering::Relaxed) as f64/1e6,"worker_insert_ms":times.insert_ns.load(Ordering::Relaxed) as f64/1e6,"total_ms":ms(elapsed)}));
        collections.insert(name, col);
    }
    if build_only {
        println!(
            "{}",
            json!({"setup_ms":setup_ms, "builds":builds, "total_ms":ms(started.elapsed())})
        );
        return Ok(());
    }
    let query_start = Instant::now();
    let mut results = Vec::new();
    for c in &cases {
        let mut sample = runtime
            .block_on(run(c, &collections))
            .map_err(|e| std::io::Error::other(format!("{}: {e}", c.id)))?;
        // Queries run sequentially and all scan workers have joined before counters are reset.
        sample["scan_worker_ms"] = json!(scans.worker_ns.swap(0, Ordering::Relaxed) as f64 / 1e6);
        sample["scan_candidates"] = json!(scans.candidates.swap(0, Ordering::Relaxed));
        sample["expected"] = counts["counts"][&c.id].clone();
        sample["page_size_ok"] = json!(
            sample["emitted"].as_u64()
                == Some(
                    sample["total"]
                        .as_u64()
                        .unwrap()
                        .saturating_sub(c.offset)
                        .min(c.limit)
                )
        );
        sample["count_ok"] = json!(sample["total"] == sample["expected"]);
        results.push(sample);
    }
    let query_pass_ms = ms(query_start.elapsed());
    let total_ms = ms(started.elapsed());
    println!(
        "{}",
        serde_json::to_string_pretty(
            &json!({"setup_ms":setup_ms,"query_pass_ms":query_pass_ms,"total_ms":total_ms,"builds":builds,"queries":results})
        )?
    );
    Ok(())
}
