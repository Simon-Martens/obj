//! Warm-cache comparison of fixed-length plain-text records, packed and one per file.
//! cargo run --release --features file-ingestion --example bench_file_ingestion
use obj_core::{
    BuildOptions, Error, FileCollection, FileDelivery, FileLoader, Query, Record, Settings,
    helpers::{RawTextLoader, RawTextMode, scan_bytes},
    ingestion::{FileInput, ScanQuery, ScanResult},
};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    fs::{self, File},
    io::Write,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Instant,
};

/// Process-wide allocation traffic during the measured operation, including Tokio workers.
struct AllocationCount;
#[global_allocator]
static ALLOCATOR: AllocationCount = AllocationCount;
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for AllocationCount {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Relaxed);
        unsafe { System.realloc(p, l, n) }
    }
}

const RECORDS: usize = 4096;
const WIDTH: usize = 64;

/// No gaps in either layout. Every byte read is lent to the loader once per operation.
struct PlainText {
    dir: PathBuf,
    packed: bool,
    bytes: Arc<AtomicUsize>,
}
impl FileLoader for PlainText {
    type Scratch = String;
    async fn discover(&self, sender: obj_core::ingestion::Discovery) -> Result<(), Error> {
        if self.packed {
            sender.send(vec![self.dir.join("packed")]).await
        } else {
            sender
                .ordered((0..RECORDS).map(|i| self.dir.join(i.to_string())))
                .await
        }
    }
    async fn records(
        &self,
        input: FileInput<'_>,
        _: &mut String,
        mut emit: impl FnMut(std::ops::Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error>
        + Send,
    ) -> Result<(), Error> {
        self.bytes.fetch_add(input.bytes.len(), Relaxed);
        let (records, tail) = input.bytes.as_chunks::<WIDTH>();
        if !tail.is_empty() {
            return Err(Error::Reader("partial fixed-width record".into()));
        }
        for (i, bytes) in records.iter().enumerate() {
            let start = (i * WIDTH) as u64;
            let text = std::str::from_utf8(bytes).map_err(|e| Error::Reader(e.to_string()))?;
            emit(start..start + WIDTH as u64, &text[..8], &[], &text)?;
        }
        Ok(())
    }
    fn decode(
        &self,
        _: obj_core::ingestion::FileHit<'_>,
        bytes: &[u8],
        _: &mut String,
        emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let text = std::str::from_utf8(bytes).map_err(|e| Error::Reader(e.to_string()))?;
        emit(&text)
    }
    async fn scan(
        &self,
        mut query: ScanQuery<'_>,
        bytes: &[u8],
        _: &mut String,
    ) -> Result<ScanResult, Error> {
        self.bytes.fetch_add(bytes.len(), Relaxed);
        let text = std::str::from_utf8(bytes).map_err(|e| Error::Reader(e.to_string()))?;
        let scratch = query.take_scratch().expect("file scan worker");
        query.evaluate_with_text(&text, scratch, |index, finder, buf| match index {
            None => scan_bytes(finder, bytes, buf.fold_mut()),
            Some(_) => Ok(false),
        })
    }
}

/// Benchmark-owned files only. Directory creation must succeed before cleanup is armed.
struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn fixture() -> std::io::Result<Fixture> {
    let dir = std::env::temp_dir().join(format!("obj-file-benchmark-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let dir = Fixture(dir);
    let mut packed = File::create(dir.0.join("packed"))?;
    for i in 0..RECORDS {
        let text = format!("{i:08} {:<55}", "common literal text");
        assert_eq!(text.len(), WIDTH);
        packed.write_all(text.as_bytes())?;
        fs::write(dir.0.join(i.to_string()), text)?;
    }
    Ok(dir)
}

async fn measure(
    dir: &Path,
    packed: bool,
    workers: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    for sample in 0..4 {
        let bytes = Arc::new(AtomicUsize::new(0));
        let loader = PlainText {
            dir: dir.into(),
            packed,
            bytes: bytes.clone(),
        };
        let options = BuildOptions {
            max_workers: NonZeroUsize::new(workers),
            ..BuildOptions::default()
        };
        let start = Instant::now();
        let allocations = ALLOCATIONS.load(Relaxed);
        let collection = FileCollection::build(loader, Settings::default(), options).await?;
        let build_us = start.elapsed().as_micros();
        let build_allocations = ALLOCATIONS.load(Relaxed) - allocations;
        let build_bytes = bytes.swap(0, Relaxed);
        for (route, query, delivery) in [
            ("scan", Query::parse(r#""common""#)?, FileDelivery::Locator),
            ("scan", Query::parse(r#""common""#)?, FileDelivery::Bytes),
            ("all", Query::default(), FileDelivery::Bytes),
        ] {
            let start = Instant::now();
            let allocations = ALLOCATIONS.load(Relaxed);
            let summary = collection
                .query(query)
                .delivery(delivery)
                .for_each(|r| {
                    std::hint::black_box(r.payload);
                })
                .await?;
            let query_us = start.elapsed().as_micros();
            let query_allocations = ALLOCATIONS.load(Relaxed) - allocations;
            let scan_bytes = bytes.swap(0, Relaxed);
            assert_eq!(summary.total, RECORDS as u64);
            assert_eq!(build_bytes, RECORDS * WIDTH);
            if route == "scan" {
                assert_eq!(scan_bytes, build_bytes);
                assert_eq!(summary.delivery_files_opened, 0);
                assert_eq!(summary.payload_bytes_read, 0);
                let reused = if delivery == FileDelivery::Bytes {
                    build_bytes
                } else {
                    0
                };
                assert_eq!(summary.payload_bytes_reused, reused as u64);
            } else {
                assert_eq!(summary.candidates_scanned, 0);
                assert_eq!(summary.payload_bytes_read, build_bytes as u64);
                assert_eq!(
                    summary.delivery_files_opened,
                    if packed { 1 } else { RECORDS as u64 }
                );
            }
            if sample > 0 {
                println!(
                    "{packed},{workers},{route},{delivery:?},{build_us},{query_us},{build_bytes},{scan_bytes},{build_allocations},{query_allocations},{},{},{},{}",
                    summary.scan_files_opened,
                    summary.delivery_files_opened,
                    summary.payload_bytes_reused,
                    summary.payload_bytes_read
                );
            }
        }
    }
    Ok(())
}
/// Check the public plain-text loader in both modes on the same bytes and report build throughput.
async fn measure_raw_loader(dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let source = dir.join("lines");
    fs::create_dir(&source)?;
    let bytes = "ordinary text\nneedle 123\r\n".repeat(128);
    let files = 16;
    for i in 0..files {
        fs::write(source.join(format!("{i}.txt")), bytes.as_bytes())?;
    }
    for (mode, expected) in [
        (RawTextMode::WholeFile, files),
        (RawTextMode::Lines, files * 128),
    ] {
        let start = Instant::now();
        let col = FileCollection::build(
            RawTextLoader::new(&source)?.mode(mode),
            Settings::default(),
            BuildOptions::default(),
        )
        .await?;
        let seconds = start.elapsed().as_secs_f64();
        for filter in [r#""needle""#, r"/needle [0-9]+/"] {
            let start = Instant::now();
            let summary = col
                .query(Query::parse(filter)?)
                .delivery(FileDelivery::Locator)
                .for_each(|_| {})
                .await?;
            assert_eq!(summary.total, expected);
            assert_eq!(summary.raw_total, 0);
            eprintln!(
                "RawTextLoader {mode:?} {filter}: {} hits, {:.0} build bytes/s, {:.0} query hits/s",
                summary.total,
                files as f64 * bytes.len() as f64 / seconds,
                expected as f64 / start.elapsed().as_secs_f64()
            );
        }
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = fixture()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .build()?;
    println!(
        "packed,workers,route,delivery,build_us,query_us,build_bytes,scan_bytes,build_allocations,query_allocations,scan_files_opened,delivery_files_opened,payload_bytes_reused,payload_bytes_read"
    );
    for packed in [true, false] {
        for workers in [1, 4] {
            runtime.block_on(measure(&fixture.0, packed, workers))?;
        }
    }
    runtime.block_on(measure_raw_loader(&fixture.0))?;
    Ok(())
}
