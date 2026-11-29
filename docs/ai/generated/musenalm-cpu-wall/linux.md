# Musenalm loader and query timings on Linux and Apple M5

The full loader built all indexes for 148,486 JSON files in **711 ms on this Ryzen 7 5700G** and **1,356 ms on the M5**, with warm filesystem caches and each machine's default worker limit. File opens contributed **67 ms (9%)** of the traced Linux build's elapsed time, compared with **913 ms (67%)** on the M5. At a matched limit of ten workers the gap persisted, at 91 ms versus 868 ms. These results compare two complete machines, including their CPUs, filesystems, and OS versions. [M5 report](../../done/musenalm-loader-profile.md) · [M5 samples](timings.json) · [Linux samples](linux-samples.jsonl)

A follow-up on the same Linux machine compares ripgrep, JSON validation, catalog data structures, and process allocators at 16 workers. It also measures field postings and FTS separately. [Linux loader alternatives](alternatives/README.md)

## Ingestion

All three configurations discover, open, read, and parse the same files and retain the seven catalogs. The table gives medians from eight fresh processes per configuration. CPU time sums work across threads. Total CPU is the median of each run's user plus system time.

| Configuration | Linux elapsed, ms | M5 elapsed, ms | Linux user CPU, ms | Linux system CPU, ms | Linux total CPU, ms | M5 total CPU, ms |
|---|---:|---:|---:|---:|---:|---:|
| Field indexes and whole-record FTS | 711 | 1,356 | 4,531 | 1,518 | 6,040 | 11,032 |
| Field indexes only | 532 | 1,247 | 2,715 | 1,255 | 3,970 | 10,177 |
| Catalog only, all configured indexes disabled | 428 | 1,225 | 1,734 | 1,123 | 2,853 | 10,013 |

In a second series with the Linux maximum explicitly set to **16 workers**, the full build took **690 ms** (679–703 ms).

The eight Linux full builds ranged from 692 to 757 ms. The largest collection, `contents`, took a median 611 ms for 133,948 files. Disabling whole-record FTS saved 179 ms on Linux. Disabling the remaining field indexes saved another 104 ms. Together the two changes saved 40% of elapsed time on Linux and 10% on the M5.

### Where the full build spends time

The traced builds took **734 ms on Linux** and **1,371 ms on the M5**. For each collection the wall-time probe follows the worker that finished last, then sums its intervals across the seven sequential collections. Discovery, path-table construction, and final catalog construction run serially. Each row is the median of eight such sums.

| Elapsed stage, ms | Linux | M5 |
|---|---:|---:|
| Insert into indexes and capture record locators | 156 | 107 |
| Rest of JSON callback, including parse, ID derivation and value destruction | 136 | 92 |
| Seal and publish segments | 88 | 50 |
| Discover and sort file paths | 70 | 80 |
| Open files by path | 67 | 913 |
| Construct source path table | 60 | 30 |
| Build final ID and range catalog | 55 | 7 |
| Other input work, including dispatch and buffer management | 43 | 25 |
| Read file contents | 19 | 29 |
| Read metadata on the open handle | 17 | 15 |
| Close file handles | 15 | 18 |

On Linux, inserting records and sealing segments together took about 243 ms along the last workers' paths. The thread CPU probes also place index insertion first. JSON parsing and segment sealing each consumed more CPU than opening files.

| Synchronous operation | Linux CPU ms per build, summed across workers | M5 CPU ms per build, summed across workers |
|---|---:|---:|
| `SegmentBuilder::add` | 1,979 | 922 |
| Parse JSON into `serde_json::Value` | 1,336 | 612 |
| Finish and publish a segment | 1,082 | 463 |
| `File::open` | 907 | 8,253 |
| Drop decoded JSON values | 368 | 152 |
| `File::read_exact` | 320 | 246 |
| Observe file metadata | 286 | 139 |
| Close file handle | 274 | 173 |

File opens accounted for approximately **14%** of mean traced process CPU on Linux and **74%** on the M5. These estimates include thread-clock overhead. On Linux an empty probe averaged 0.54 µs of charged CPU across one million calls, compared with 0.12 µs on the M5. At 148,486 calls, 0.54 µs is about 81 ms for each stage measured once per file. This matters most for short calls. The figures above use the unadjusted measurements from both machines.

### Worker limit

The following rows come from one interleaved series of traced builds. The limit applies per collection. The ten-worker row matches the M5's maximum, and the sixteen-worker row uses all eight Linux cores with SMT.

| Max workers | Linux elapsed, ms | M5 elapsed, ms | Linux total CPU, ms | M5 total CPU, ms | Linux CPU µs/open | M5 CPU µs/open | Linux last-worker open, ms | M5 last-worker open, ms |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 4,132 | 3,724 | 4,108 | 3,721 | 4.5 | 13.9 | 595 | 2,043 |
| 4 | 1,349 | 1,615 | 4,528 | 5,784 | 4.9 | 24.8 | 173 | 955 |
| 10 | 831 | 1,363 | 5,553 | 10,476 | 5.7 | 49.6 | 91 | 868 |
| 16 | 743 | — | 6,373 | — | 6.1 | — | 67 | — |

All 16 workers processed files in the largest collection in every measured 16-worker trace. A separate full-build run with function tracing disabled alternated explicit limits of 10 and 16 after warming each once. The medians of eight runs per limit were **786 ms at 10 workers** and **690 ms at 16 workers**. Using the machine maximum saved 95 ms (12%) and raised process CPU from 5.19 to 5.96 seconds. The default also selected 16 workers in the largest collection. Its 711 ms result came from the earlier control series.

At one worker the M5 finished the full build 408 ms sooner, even with its higher open cost. From four to ten workers, Linux saved 518 ms of elapsed time for about 1.03 additional CPU-seconds. The M5 saved 252 ms for about 4.69 additional CPU-seconds. The probes measure the call boundary and cannot isolate a filesystem or kernel cause.

## Resident quick-query workload

The quick benchmark loaded 2,778 records, up to 512 per collection (corpus fingerprint `21b4c46bece6631f`). It ran 100 distinct queries against resident records. Each of the four modes ran one warm-up and five measured repetitions per query, or 2,400 executions per process. The workload interval includes those warm-ups and result checks. Medians cover four fresh measured processes.

| Elapsed time, ms | Linux | M5 |
|---|---:|---:|
| Entire query workload | 1,160.0 | 400.7 |
| Indexed search | 82.3 | 31.4 |
| Indexed search with JSON delivery | 266.4 | 94.7 |
| Scan search | 306.1 | 99.7 |
| Scan search with JSON delivery | 496.5 | 163.3 |

The M5 ran this workload 2.9 times as fast. Linux used 1,149 ms of user CPU and 3.4 ms of system CPU during the query workload. The slowest Linux indexed-search cases by median single execution were `agent_gnd` (2.70 ms), `goethe_all` (1.36 ms), and `agent_friedrich` (1.10 ms). Fixture loading took 132 ms on Linux and 122 ms on the M5, outside the query interval.

### Native CPU samples

Three additional processes per workload used Linux perf to sample user-space instruction addresses. In the full loader, Unicode folding inside `BigramBuilder::add_span` was the hottest single symbol (11.8%), followed by the libc byte comparison (9.0%). Building Roaring bitmaps from sorted gram blocks and quicksorting the blocks accounted for 4.1% and 4.0% respectively.

In the mixed quick-query workload, three compiled versions of `Record::read` for JSON values accounted for 33.2% of sampled user CPU. JSON value serialization, string escaping, and the counting writer accounted for 11.0%, 8.8%, and 6.0%. In the indexed-search-only loop (200 passes over the 100 queries), the three `Record::read` symbols accounted for 51.5%, followed by byte comparison at 9.3% and `fold_into` at 8.6%. These are exclusive shares at compiled symbol boundaries, which include inlined work.

The sampling processes ran separately from the timing series. Linux perf 7.3.6 recorded `cpu-clock:u` at 500 Hz for ingestion and mixed queries, and 1,000 Hz for indexed search. The sampling drivers used perf's control FIFO with acknowledgements to enable recording immediately before the seven collection builds, the call to `measure::queries`, or the call to `measure::sample_indexed`, and to disable it immediately afterward. Sample counts were 6,302, 1,679, and 10,958 respectively. The share for a symbol is its summed sample period divided by the total period in that workload. Use the thread-clock measurements above for operations such as file opens that also consume kernel CPU.

## Environment and reproduction

Measured 2026-11-29 at branch revision `633305f33c`. The Rust sources, lockfile and fixture match the M5 benchmark base `ec75ac704d`. Linux used Fedora 44, kernel `7.2.13-200.fc44.x86_64`, Rust 1.100.1, and an AMD Ryzen 7 5700G with 8 cores and 16 logical CPUs. The fixture was on Btrfs (zstd:1 mount option) on LUKS on a Samsung 980 PRO NVMe SSD. The M5 used 10 logical CPUs, macOS 27.2.1, and Rust 1.100.0. Both used the buffered loader with warm caches. These measurements describe repeated builds on a shared workstation.

1. In a disposable copy of the branch's Cargo workspace, symlink `examples` to the checked-out fixture. Apply the [driver patch](driver.patch). Set `CARGO_PROFILE_RELEASE_DEBUG=1` and run `cargo build --release --locked --offline -p obj-loader-json --example profile_musenalm`. Save the resulting executable as the untraced driver.
2. Apply the [timers patch](timers.patch) and rebuild the driver with the same flags. Also build `-p obj-core --example bench_musenalm`. The patches apply on Linux without changes. Compilation, runtime and schema setup, and collection teardown fall outside the loader's timed interval.
3. Run the untraced driver with `full`, `no-fts`, and `no-index`, and the traced driver with `full OFFSET`. Warm all four once. Rotate the four configurations by one position each round for eight rounds, using offsets 0–7. Use a new process each time and leave filesystem caches warm.
4. Repeat with the traced driver for `PROFILE_WORKERS=1`, `4`, `10`, and `16`, warming each once and rotating the order through eight rounds. For each per-file function, sum CPU time across the eight disjoint ordinal strata to estimate one build. For discovery, path table, sealing, and final catalog, average the eight full-coverage samples. Last-worker elapsed timers cover all files. For the explicit untraced comparison, alternate limits 10 and 16 on the saved untraced driver in full mode, reversing their order each round for eight rounds.
5. Run `bench_musenalm quick` once for warm-up and four times for measurement. Each process verified ordered result identities, page parity, and delivery byte counts. Every loader process returned the expected seven collection counts. Every measured trace accounted for 148,486 files and 193,297,230 bytes.
6. On the unpatched report branch, `cargo test --workspace --all-targets --locked --offline` and `cargo test --workspace --doc --locked --offline` passed (87 tests and 4 doc tests).

The [Linux measurements](linux-samples.jsonl) contain one JSON object per run for the loader comparison, worker sweep and quick benchmark, plus a fixture and environment header. Time triples use nanoseconds in elapsed, user CPU, system CPU order. The per-function `stages` entries retain each sampling offset's actual call counts and timer totals. `critical_wall_ns` holds the last-worker and serial stage sums for that run. The final JSONL entry contains the native sample counts, total sampled periods, and the fifteen highest-weighted symbols for each workload.
