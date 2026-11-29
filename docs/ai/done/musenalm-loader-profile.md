# Musenalm ingestion and query CPU profile

Measure which functions consume CPU and elapsed time using the full JSON directory loader and the 100-query quick benchmark on a separate branch.

## Implementation report

Completed 2026-11-29 on `integration/musenalm-loader-profile`, based on `ec75ac704d`. The profiling artifacts are in commit `b3068d09e4`. The retained worktree is `/Users/simon/source/obj-integration-musenalm-loader-profile`. The probes ran in a temporary copy of the release sources. The branch contains the report, raw timing data, profiles and reproduction patches.

### Full JSON loader

The direct loader ingested 148,486 files in seven collections with a median elapsed time of **1,356 ms**. Across all threads the build used **11.03 CPU-seconds**, including 2.24 s user CPU and 8.78 s system CPU. Each run retained the collections throughout the timed interval. Fixture schema loading, query execution and collection destruction were outside that interval.

| Direct loader configuration | Elapsed ms | User CPU ms | System CPU ms | Total CPU ms |
| --- | ---: | ---: | ---: | ---: |
| Field indexes and FTS | 1,356 | 2,238 | 8,782 | 11,032 |
| Field indexes only | 1,247 | 1,332 | 8,842 | 10,177 |
| All field indexes and FTS disabled | 1,225 | 887 | 9,128 | 10,013 |

Each number is the median of eight fresh release processes on an Apple M5 with ten logical CPUs and a warm filesystem cache. The three configurations and a traced full build rotated through four positions twice, after a warm-up per configuration. All modes discovered, opened, read and parsed the same files and built their catalogs. Disabling all configured indexes saved 131 ms of elapsed build time (9.7%). The system CPU differences between controls show why subtracting their total CPU times gives a different estimate from measuring an index function directly.

| Synchronous function or operation | CPU ms summed across workers per traced build |
| --- | ---: |
| `Input::read` calling `File::open` | 8,253 |
| `SegmentBuilder::add` including traversal, field posting and FTS insertion | 923 |
| JSON parse into `serde_json::Value` | 612 |
| `SegmentBuilder::finish` and publishing the finished segment to its group | 463 |
| `File::read_exact` | 246 |
| Closing file descriptors | 173 |
| Dropping the decoded JSON values | 152 |
| `version` reading length and modified time on the opened handle | 139 |
| `discovery::files` walking and sorting | 80 |
| `Sources::new` building the path table | 30 |
| `FileCatalog::new` building the final two-way lookup | 7 |

File opens account for about 74% of the traced build's mean process CPU. The builder's add and finish intervals together account for about 12.5%. Inside the index code, native stack samples identified Unicode folding in `BigramBuilder::add_span`, plus sorting gram blocks and constructing Roaring postings during publication.

The traced build took 1,371 ms elapsed and averaged 11.11 CPU-seconds. On the worker that finished last for each collection, file opens contributed **913 ms** of elapsed time. Index insertion plus locator capture contributed 107 ms, the remainder of the JSON callback 92 ms and sealing segments 50 ms. Those last-worker intervals sum across the seven serial collections. Summing elapsed time across concurrent workers would overstate build latency.

### How CPU cost changes with parallelism

| Maximum workers | Build elapsed ms | Process CPU ms | CPU ms inside open | Mean CPU µs per open | Last-finishing workers' open elapsed ms |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 3,724 | 3,721 | 2,066 | 13.9 | 2,043 |
| 4 | 1,615 | 5,784 | 3,681 | 24.8 | 955 |
| 10 | 1,363 | 10,476 | 7,371 | 49.6 | 868 |

The worker-count sweep was a separate interleaved series with the same indexes and one warm-up plus eight measured builds per limit. Going from 4 to 10 workers saved 252 ms elapsed and used an additional 4.69 CPU-seconds. The CPU charged inside open nearly doubled while the file count stayed constant. These user-space call boundaries identify where the cost surfaces. Kernel-level profiling would be required to assign that increase to a particular filesystem or locking function.

### The 100-query quick benchmark

The resident quick benchmark used up to 512 records per collection. Each of the 100 distinct queries ran once for warm-up and five times for measurement in each of four combinations, for **2,400 executions** in the measured workload phase. All four measured processes passed ordered identity and page checks. Median elapsed times in milliseconds follow.

| Phase | Elapsed ms |
| --- | ---: |
| Four-way query workload | 400.7 |
| Read and decode the fixture | 121.8 |
| Emit report and collect environment details | 87.1 |
| Three serial index builds | 50.6 |
| Validate queries against the scan baseline | 49.8 |
| Three configured-parallel builds | 49.4 |
| One diagnostic index build | 19.1 |

| Query workload component | Elapsed ms | User CPU ms | System CPU ms |
| --- | ---: | ---: | ---: |
| Indexed search | 31.4 | 31.3 | 0.1 |
| Indexed search with JSON delivery | 94.7 | 94.6 | 0.1 |
| Scan search | 99.7 | 99.5 | 0.1 |
| Scan search with JSON delivery | 163.3 | 163.1 | 0.1 |

These measurements include warm-ups, all five repetitions, and verification of returned pages. The four components are timed around `repetitions`; bookkeeping between them accounts for the rest of the workload. Delivery serializes matching records into the benchmark's byte-counting writer. Reporting also invokes external tools, whose CPU is outside the benchmark process's user and system counters.

For an indexed-search-only stack profile, 200 passes ran the same 100 queries with the search sink and verified every result. The following are exclusive leaf shares of the sampled thread CPU deltas inside this loop, pooled over three processes.

| Indexed-search function | Sampled share |
| --- | ---: |
| `query::text::fold_into` | 15.9% |
| `helpers::serde::map_key` | 13.1% |
| String substring containment | 12.7% |
| `model::record::any_span` visitor closure | 9.7% |
| One borrowed JSON `Record::read` specialization | 7.2% |

The most expensive quick indexed-search cases by median single execution were `agent_gnd` (0.656 ms), `goethe_all` (0.642 ms), and `agent_goethe` (0.588 ms). In the ordinary mixed workload, JSON string escaping and the counting writer's `write_all` also accounted for 15.5% and 11.9% of sampled leaf CPU respectively.

### Method and reproduction

The macOS release runs used Rust 1.100.0, macOS 27.2.1, the buffered loader, and the worktree's checked-in Musenalm fixture via a symlink from the temporary measurement checkout. The build timer used `Instant` for elapsed time and `getrusage(RUSAGE_SELF)` for CPU. The per-function probe used `CLOCK_THREAD_CPUTIME_ID` on synchronous spans on the same thread. It sampled one file in eight by ordinal and rotated the offset across eight measured builds, covering each file once. Sealing, discovery and the two catalog stages were timed on every invocation. Per-file rows sum the eight strata to estimate one build. The other rows average the eight runs. An empty per-thread measurement averaged 0.122 µs charged CPU in an independent calibration. The reported values include timer overhead.

Samply v0.13.1 collected three separate native profiles per workload. The full loader and ordinary quick profiles used 500 Hz. Indexed-only search used 1,000 Hz. The query function shares weight leaf stacks by thread CPU delta and restrict them to the query workload. A stack sampler can observe a thread in a wait after it consumed its CPU elsewhere in the sampling interval. The file-operation CPU figures therefore come from the thread clock directly bracketing each call.

To reproduce, apply the [driver patch](../generated/musenalm-cpu-wall/driver.patch) to a disposable checkout of the base revision. Build with `CARGO_PROFILE_RELEASE_DEBUG=1 cargo build --release --locked --offline -p obj-loader-json --example profile_musenalm`. Save this binary before applying the [timer patch](../generated/musenalm-cpu-wall/timers.patch). The driver accepts `full`, `no-fts` or `no-index`. With the timer patch applied, rebuild the driver and pass `full 0` through `full 7` for the eight sampling offsets. Set `PROFILE_WORKERS` to select the worker limit. Run `cargo run --release --locked --offline -p obj-core --example bench_musenalm -- quick` for the quick phase timings. Set `PROFILE_INDEXED_SEARCH=1` to run only the amplified indexed-query loop after setup and validation.

Both patches were reapplied to fresh base sources and the two profiled entry points were checked. Every ingestion build validated collection counts. Workspace all-target and doc tests passed on the report branch. The [timing data](../generated/musenalm-cpu-wall/timings.json) contains per-process build times, per-function CPU, last-worker elapsed times, and sample rankings. The [native profile archive](../generated/musenalm-cpu-wall/sampled-profiles.zip) contains one representative recording per workload with symbol sidecars for `samply load`.

## Linux comparison

The same loader, worker sweep and resident query workload were measured on a Ryzen 7 5700G with Btrfs. [Linux benchmark report and measurements](../generated/musenalm-cpu-wall/linux.md)
