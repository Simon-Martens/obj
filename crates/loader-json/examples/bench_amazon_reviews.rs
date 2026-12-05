//! End-to-end 1M-file Amazon Reviews 2023 benchmark with `rating` and `helpful_vote` indexes.
//!
//! Measures cold build, `save()`, on-disk cache size, zero-copy `mmap` `open()`,
//! representative indexed/sorted/FTS queries, no-op `refresh()`, 50-file metadata-only `touch`,
//! 10-file incremental update + delta `save()`, `remove_file`, and `compact()`.
use obj_core::{
    BuildOptions, CacheOptions, CaseSensitivity, CompactPolicy, Error, FileCollection,
    FileDelivery, FileLoader, FileMutation, Path as FieldPath, Query, Record, Settings, Sort,
    SortDirection, Term,
    ingestion::{DiscoveredFile, Discovery, FileInput, FileStatus, ScanQuery, ScanResult},
};
use obj_loader_json::JsonLoader;
use serde_json::{Value, json};
use std::{
    fs,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

const TOUCH_FILES: usize = 50;
const UPDATE_FILES: usize = 10;
const REMOVE_FILES: usize = 1_000;
const PAGE_LIMIT: u64 = 50;

const _: () = {
    assert!(TOUCH_FILES > 0);
    assert!(UPDATE_FILES > 0);
    assert!(REMOVE_FILES > 0);
    assert!(PAGE_LIMIT > 0);
};

/// Selected benchmark operation mode for `bench_amazon_reviews`.
enum BenchMode {
    SaveCache(PathBuf),
    BuildToCache(PathBuf),
    OpenCache(PathBuf),
    RamQueries,
    Lifecycle(PathBuf),
}

/// Parsed CLI options for `bench_amazon_reviews`.
struct BenchConfig {
    data_dir: PathBuf,
    auto_fts: bool,
    mode: BenchMode,
    open_only: bool,
}

/// Wrapper around `JsonLoader` counting `records()` file opens without altering behavior.
struct CountingLoader {
    json: JsonLoader,
    opens: Arc<AtomicU64>,
}

impl FileLoader for CountingLoader {
    type Scratch = <JsonLoader as FileLoader>::Scratch;

    fn path_order(&self) -> bool {
        self.json.path_order()
    }

    async fn discover(&self, sender: Discovery) -> Result<(), Error> {
        self.json.discover(sender).await
    }

    async fn discover_metadata(&self) -> Result<Vec<DiscoveredFile>, Error> {
        self.json.discover_metadata().await
    }

    async fn records(
        &self,
        input: FileInput<'_>,
        scratch: &mut Self::Scratch,
        emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        self.opens.fetch_add(1, Ordering::Relaxed);
        self.json.records(input, scratch, emit).await
    }

    async fn inline_records(
        &self,
        id: &str,
        input: FileInput<'_>,
        scratch: &mut Self::Scratch,
        emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        self.json.inline_records(id, input, scratch, emit).await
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
        self.json.scan(query, bytes, scratch).await
    }
}

/// RAII guard restoring original file `modified` timestamps after the touch-50 benchmark.
struct RestoreMtimes {
    entries: Vec<(PathBuf, SystemTime)>,
    restored: bool,
}

impl RestoreMtimes {
    fn shift_minus_one_sec(paths: &[PathBuf]) -> Result<Self, Box<dyn std::error::Error>> {
        assert!(!paths.is_empty());
        let mut entries = Vec::with_capacity(paths.len());
        for path in paths {
            let orig = fs::metadata(path)?.modified()?;
            let shifted = orig
                .checked_sub(Duration::from_secs(1))
                .unwrap_or(SystemTime::UNIX_EPOCH);
            assert_ne!(shifted, orig);
            fs::OpenOptions::new()
                .write(true)
                .open(path)?
                .set_modified(shifted)?;
            entries.push((path.clone(), orig));
        }
        assert_eq!(entries.len(), paths.len());
        Ok(Self {
            entries,
            restored: false,
        })
    }

    fn restore(&mut self) -> Result<(), std::io::Error> {
        if self.restored {
            return Ok(());
        }
        assert!(!self.entries.is_empty());
        for (path, orig) in &self.entries {
            fs::OpenOptions::new()
                .write(true)
                .open(path)?
                .set_modified(*orig)?;
        }
        self.restored = true;
        assert!(self.restored);
        Ok(())
    }
}

impl Drop for RestoreMtimes {
    fn drop(&mut self) {
        if !self.restored {
            for (path, orig) in &self.entries {
                if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
                    let _ = file.set_modified(*orig);
                }
            }
            self.restored = true;
        }
    }
}

/// Total persisted cache byte size and immutable segment file count in one directory.
struct CacheStats {
    bytes: u64,
    segment_files: u64,
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn default_data_dir() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let local = manifest.join("../../examples/amazon-reviews-2023/data/reviews");
    if local.is_dir() {
        return local;
    }
    let sibling = manifest.join("../../../objekte/examples/amazon-reviews-2023/data/reviews");
    assert!(!local.as_os_str().is_empty());
    assert!(!sibling.as_os_str().is_empty());
    if sibling.is_dir() { sibling } else { local }
}

fn review_settings(auto_fts: bool) -> Settings {
    let fields = vec![FieldPath::field("rating"), FieldPath::field("helpful_vote")];
    assert_eq!(fields.len(), 2);
    Settings {
        fields,
        auto_fts,
        ..Default::default()
    }
}

fn usage() -> Box<dyn std::error::Error> {
    concat!(
        "usage: bench_amazon_reviews [--data-dir DIR] [--no-fts] ",
        "(--build-to-cache DIR | --save-cache DIR | --open-cache DIR [--open-only] | ",
        "--ram-queries | --lifecycle DIR)",
    )
    .into()
}

fn parse_args() -> Result<BenchConfig, Box<dyn std::error::Error>> {
    let mut data_dir = default_data_dir();
    let mut auto_fts = true;
    let mut open_only = false;
    let mut mode: Option<BenchMode> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                let raw = args.next().ok_or("missing path for --data-dir")?;
                data_dir = PathBuf::from(raw);
            }
            "--open-only" => open_only = true,
            "--no-fts" => auto_fts = false,
            "--save-cache" => {
                let dir = PathBuf::from(args.next().ok_or("missing dir for --save-cache")?);
                set_mode(&mut mode, BenchMode::SaveCache(dir))?;
            }
            "--build-to-cache" => {
                let dir = PathBuf::from(args.next().ok_or("missing dir for --build-to-cache")?);
                set_mode(&mut mode, BenchMode::BuildToCache(dir))?;
            }
            "--open-cache" => {
                let dir = PathBuf::from(args.next().ok_or("missing dir for --open-cache")?);
                set_mode(&mut mode, BenchMode::OpenCache(dir))?;
            }
            "--ram-queries" => set_mode(&mut mode, BenchMode::RamQueries)?,
            "--lifecycle" => {
                let dir = PathBuf::from(args.next().ok_or("missing dir for --lifecycle")?);
                set_mode(&mut mode, BenchMode::Lifecycle(dir))?;
            }
            _ => return Err(usage()),
        }
    }
    let mode = mode.ok_or_else(usage)?;
    if open_only && !matches!(mode, BenchMode::OpenCache(_)) {
        return Err(usage());
    }
    if !data_dir.is_dir() {
        return Err(format!("amazon reviews directory not found: {}", data_dir.display()).into());
    }
    assert!(data_dir.is_dir());
    Ok(BenchConfig {
        data_dir,
        auto_fts,
        mode,
        open_only,
    })
}

fn set_mode(
    slot: &mut Option<BenchMode>,
    next: BenchMode,
) -> Result<(), Box<dyn std::error::Error>> {
    if slot.is_some() {
        return Err("benchmark modes are mutually exclusive".into());
    }
    *slot = Some(next);
    assert!(slot.is_some());
    Ok(())
}

fn make_loader(data_dir: &Path) -> Result<(CountingLoader, Arc<AtomicU64>), Error> {
    assert!(data_dir.is_dir());
    let opens = Arc::new(AtomicU64::new(0));
    let loader = CountingLoader {
        json: JsonLoader::new(data_dir)?,
        opens: opens.clone(),
    };
    assert_eq!(opens.load(Ordering::Relaxed), 0);
    Ok((loader, opens))
}

fn measure_cache_dir(dir: &Path) -> Result<CacheStats, std::io::Error> {
    assert!(dir.is_dir());
    let mut bytes = 0u64;
    let mut segment_files = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if !meta.is_file() {
            continue;
        }
        bytes += meta.len();
        if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with("seg_") && n.ends_with(".idx"))
        {
            segment_files += 1;
        }
    }
    assert!(bytes > 0);
    assert!(segment_files > 0);
    Ok(CacheStats {
        bytes,
        segment_files,
    })
}

fn build_queries(auto_fts: bool) -> Result<Vec<(&'static str, Query<'static>)>, Error> {
    let mut queries = vec![
        ("eq_rating_5", parsed_query("rating = 5", None)?),
        (
            "range_upvotes_ge_10",
            parsed_query("helpful_vote >= 10", None)?,
        ),
        (
            "compound_rating5_upvotes_ge_5",
            parsed_query("rating = 5 && helpful_vote >= 5", None)?,
        ),
        (
            "sorted_top50_upvotes_desc",
            parsed_query(
                "rating = 5",
                Some(Sort {
                    collation: None,
                    path: FieldPath::field("helpful_vote").into(),
                    direction: SortDirection::Descending,
                }),
            )?,
        ),
    ];
    if auto_fts {
        queries.push(("fts_headphones", fts_query(None, "headphones")?));
        queries.push((
            "compound_rating5_fts_headphones",
            fts_query(Some("rating = 5"), "headphones")?,
        ));
    }
    assert!(queries.len() >= 4);
    Ok(queries)
}

fn parsed_query(filter: &str, sort: Option<Sort>) -> Result<Query<'static>, Error> {
    let mut q = Query::parse(filter)?;
    q.sort = sort.into_iter().collect();
    q.limit = Some(PAGE_LIMIT);
    assert_eq!(q.limit, Some(PAGE_LIMIT));
    assert!(!q.terms.is_empty());
    Ok(q)
}

fn fts_query(filter: Option<&str>, needle: &str) -> Result<Query<'static>, Error> {
    let mut q = match filter {
        Some(expr) => Query::parse(expr)?,
        None => Query::default(),
    };
    q.terms.push(Term::Fts {
        index: None,
        needle: needle.to_owned(),
        case: CaseSensitivity::Insensitive,
    });
    q.limit = Some(PAGE_LIMIT);
    assert_eq!(q.limit, Some(PAGE_LIMIT));
    assert!(!q.terms.is_empty());
    Ok(q)
}

fn run_queries(
    rt: &tokio::runtime::Runtime,
    col: &FileCollection<CountingLoader>,
    auto_fts: bool,
) -> Result<(f64, Vec<Value>), Box<dyn std::error::Error>> {
    let queries = build_queries(auto_fts)?;
    let pass_started = Instant::now();
    let mut rows = Vec::with_capacity(queries.len());
    for (name, query) in queries {
        let started = Instant::now();
        let summary = rt.block_on(
            col.query(query)
                .delivery(FileDelivery::Locator)
                .for_each(|_| {}),
        )?;
        let elapsed_ms = ms(started.elapsed());
        assert!(summary.emitted <= PAGE_LIMIT);
        rows.push(json!({
            "query": name,
            "ms": elapsed_ms,
            "total": summary.total,
            "emitted": summary.emitted,
        }));
    }
    let pass_ms = ms(pass_started.elapsed());
    assert_eq!(rows.len(), if auto_fts { 6 } else { 4 });
    Ok((pass_ms, rows))
}

fn indexed_paths(col: &FileCollection<CountingLoader>, limit: usize) -> Vec<PathBuf> {
    assert!(limit > 0);
    let mut paths: Vec<PathBuf> = col
        .files()
        .filter(|e| matches!(e.status, FileStatus::Indexed(_)))
        .take(limit)
        .map(|e| e.path.to_path_buf())
        .collect();
    paths.sort();
    assert_eq!(paths.len(), limit);
    paths
}

fn run_build_to_cache(
    rt: &tokio::runtime::Runtime,
    cfg: &BenchConfig,
    cache_dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let (loader, _) = make_loader(&cfg.data_dir)?;
    let start = Instant::now();
    let col = rt.block_on(FileCollection::build_to_cache(
        loader,
        review_settings(cfg.auto_fts),
        BuildOptions::default(),
        cache_dir,
        CacheOptions::default(),
        &obj_core::CancelToken::none(),
    ))?;
    let build_to_cache_ms = ms(start.elapsed());
    let stats = measure_cache_dir(cache_dir)?;
    let (query_pass_ms, queries) = run_queries(rt, &col, cfg.auto_fts)?;
    println!(
        "{}",
        json!({"mode":"build-to-cache", "auto_fts":cfg.auto_fts,
        "records":col.catalog().len(), "segment_files":stats.segment_files,
        "cache_bytes":stats.bytes, "cache_mib":stats.bytes as f64 / (1024.0 * 1024.0),
        "build_to_cache_ms":build_to_cache_ms, "query_pass_ms":query_pass_ms,"queries":queries})
    );
    Ok(())
}

fn run_save_cache(
    rt: &tokio::runtime::Runtime,
    cfg: &BenchConfig,
    cache_dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let (loader, opens) = make_loader(&cfg.data_dir)?;
    let settings = review_settings(cfg.auto_fts);
    let build_started = Instant::now();
    let mut col = rt.block_on(FileCollection::build(
        loader,
        settings,
        BuildOptions::default(),
    ))?;
    let build_ms = ms(build_started.elapsed());
    let records = col.catalog().len();
    assert!(records > 0);
    assert_eq!(opens.load(Ordering::Relaxed) as usize, records);

    let save_started = Instant::now();
    col.save(cache_dir)?;
    let save_ms = ms(save_started.elapsed());
    let stats = measure_cache_dir(cache_dir)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "records": records,
            "auto_fts": cfg.auto_fts,
            "build_ms": build_ms,
            "save_ms": save_ms,
            "cache_bytes": stats.bytes,
            "cache_mib": stats.bytes as f64 / (1024.0 * 1024.0),
            "segment_files": stats.segment_files,
        }))?
    );
    Ok(())
}

fn run_open_cache(
    rt: &tokio::runtime::Runtime,
    cfg: &BenchConfig,
    cache_dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let (loader, opens) = make_loader(&cfg.data_dir)?;
    let settings = review_settings(cfg.auto_fts);
    let open_started = Instant::now();
    let col = FileCollection::open(
        loader,
        settings,
        BuildOptions::default(),
        cache_dir,
        CacheOptions::default(),
    )?;
    let open_ms = ms(open_started.elapsed());
    if cfg.open_only {
        assert!(!col.catalog().is_empty());
        assert_eq!(col.catalog().deleted_len(), 0);
        let segments = col
            .indexes()
            .next()
            .expect("benchmark field index")
            .covered_segments;
        println!(
            "{}",
            json!({"mode":"open-only","open_ms":open_ms,"records":col.catalog().len(),
            "segments":segments,"auto_fts":cfg.auto_fts})
        );
        return Ok(());
    }
    assert!(col.saved_at().is_some());
    assert_eq!(opens.load(Ordering::Relaxed), 0);

    let (query_pass_ms, queries) = run_queries(rt, &col, cfg.auto_fts)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "records": col.catalog().len(),
            "auto_fts": cfg.auto_fts,
            "open_ms": open_ms,
            "query_pass_ms": query_pass_ms,
            "total_ms": open_ms + query_pass_ms,
            "queries": queries,
        }))?
    );
    Ok(())
}

fn run_ram_queries(
    rt: &tokio::runtime::Runtime,
    cfg: &BenchConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    let (loader, opens) = make_loader(&cfg.data_dir)?;
    let settings = review_settings(cfg.auto_fts);
    let build_started = Instant::now();
    let col = rt.block_on(FileCollection::build(
        loader,
        settings,
        BuildOptions::default(),
    ))?;
    let build_ms = ms(build_started.elapsed());
    assert_eq!(opens.load(Ordering::Relaxed) as usize, col.catalog().len());
    assert!(!col.catalog().is_empty());

    let (query_pass_ms, queries) = run_queries(rt, &col, cfg.auto_fts)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "records": col.catalog().len(),
            "auto_fts": cfg.auto_fts,
            "build_ms": build_ms,
            "query_pass_ms": query_pass_ms,
            "total_ms": build_ms + query_pass_ms,
            "queries": queries,
        }))?
    );
    Ok(())
}

fn run_touch_50(
    rt: &tokio::runtime::Runtime,
    col: &mut FileCollection<CountingLoader>,
    opens: &AtomicU64,
    paths: &[PathBuf],
) -> Result<f64, Box<dyn std::error::Error>> {
    let mut guard = RestoreMtimes::shift_minus_one_sec(paths)?;
    opens.store(0, Ordering::Relaxed);
    let started = Instant::now();
    let summary = rt.block_on(col.refresh())?;
    let elapsed_ms = ms(started.elapsed());
    guard.restore()?;
    assert_eq!(summary.files_metadata_only, TOUCH_FILES as u64);
    assert_eq!(summary.files_updated, 0);
    assert_eq!(summary.segments_added, 0);
    assert_eq!(col.deleted_records(), 0);
    assert_eq!(opens.load(Ordering::Relaxed), 0);
    Ok(elapsed_ms)
}

/// Timings from removing 1,000 files, updating 10 files, saving the delta, and reopening.
struct DeltaPhase {
    remove_1000_ms: f64,
    update_10_ms: f64,
    save_delta_ms: f64,
    reopen_ms: f64,
}

fn run_delta_phase(
    rt: &tokio::runtime::Runtime,
    cfg: &BenchConfig,
    col: &mut FileCollection<CountingLoader>,
    opens: &AtomicU64,
    sample_paths: &[PathBuf],
    cache_dir: &Path,
) -> Result<DeltaPhase, Box<dyn std::error::Error>> {
    let mut remove_clone = col.clone();
    let rm_started = Instant::now();
    let mut removed_records = 0u64;
    for path in sample_paths {
        removed_records += remove_clone.remove_file(path).unwrap_or(0);
    }
    let remove_1000_ms = ms(rm_started.elapsed());
    assert_eq!(removed_records, REMOVE_FILES as u64);

    opens.store(0, Ordering::Relaxed);
    let upd_started = Instant::now();
    let upd = rt.block_on(col.apply_changes(FileMutation {
        updated: sample_paths[..UPDATE_FILES].to_vec(),
        ..Default::default()
    }))?;
    let update_10_ms = ms(upd_started.elapsed());
    assert_eq!(upd.files_updated, UPDATE_FILES as u64);
    assert_eq!(opens.load(Ordering::Relaxed), UPDATE_FILES as u64);

    let save_started = Instant::now();
    col.save(cache_dir)?;
    let save_delta_ms = ms(save_started.elapsed());

    let (reopen_loader, _) = make_loader(&cfg.data_dir)?;
    let reopen_started = Instant::now();
    let reopened = FileCollection::open(
        reopen_loader,
        review_settings(cfg.auto_fts),
        BuildOptions::default(),
        cache_dir,
        CacheOptions::default(),
    )?;
    let reopen_ms = ms(reopen_started.elapsed());
    assert!(reopened.saved_at().is_some());
    assert_eq!(reopened.catalog().len(), col.catalog().len());
    Ok(DeltaPhase {
        remove_1000_ms,
        update_10_ms,
        save_delta_ms,
        reopen_ms,
    })
}

fn run_lifecycle(
    rt: &tokio::runtime::Runtime,
    cfg: &BenchConfig,
    cache_dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let (loader, opens) = make_loader(&cfg.data_dir)?;
    let settings = review_settings(cfg.auto_fts);
    let open_started = Instant::now();
    let mut col = FileCollection::open(
        loader,
        settings,
        BuildOptions::default(),
        cache_dir,
        CacheOptions::default(),
    )?;
    let open_ms = ms(open_started.elapsed());
    assert!(col.saved_at().is_some());
    assert!(!col.catalog().is_empty());

    opens.store(0, Ordering::Relaxed);
    let noop_started = Instant::now();
    let noop = rt.block_on(col.refresh())?;
    let refresh_noop_ms = ms(noop_started.elapsed());
    assert_eq!(noop.files_unchanged as usize, col.catalog().len());
    assert_eq!(opens.load(Ordering::Relaxed), 0);

    let sample_paths = indexed_paths(&col, REMOVE_FILES);
    let touch_50_refresh_ms = run_touch_50(rt, &mut col, &opens, &sample_paths[..TOUCH_FILES])?;
    let delta = run_delta_phase(rt, cfg, &mut col, &opens, &sample_paths, cache_dir)?;

    opens.store(0, Ordering::Relaxed);
    let cmp_started = Instant::now();
    let cmp = rt.block_on(col.compact(CompactPolicy::default()))?;
    let compact_ms = ms(cmp_started.elapsed());
    let compact_opens = opens.load(Ordering::Relaxed);
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "records": col.catalog().len(),
            "open_ms": open_ms,
            "refresh_noop_ms": refresh_noop_ms,
            "touch_50_refresh_ms": touch_50_refresh_ms,
            "remove_1000_ms": delta.remove_1000_ms,
            "update_10_ms": delta.update_10_ms,
            "save_delta_ms": delta.save_delta_ms,
            "reopen_ms": delta.reopen_ms,
            "compact_ms": compact_ms,
            "compact_opens": compact_opens,
            "compact_segments_before": cmp.segments_before,
            "compact_segments_after": cmp.segments_after,
            "compact_segments_reused": cmp.segments_reused,
            "compact_segments_rebuilt": cmp.segments_rebuilt,
        }))?
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = parse_args()?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    match &cfg.mode {
        BenchMode::BuildToCache(dir) => run_build_to_cache(&rt, &cfg, dir),
        BenchMode::SaveCache(dir) => run_save_cache(&rt, &cfg, dir),
        BenchMode::OpenCache(dir) => run_open_cache(&rt, &cfg, dir),
        BenchMode::RamQueries => run_ram_queries(&rt, &cfg),
        BenchMode::Lifecycle(dir) => run_lifecycle(&rt, &cfg, dir),
    }
}
