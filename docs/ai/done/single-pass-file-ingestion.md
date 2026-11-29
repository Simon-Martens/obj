# Single-pass file ingestion and candidate verification

Combine record discovery and opening. Enumerate source names and have the service open each file, capture its length and modification time, and read its bytes once during ingestion. Let a loader emit any number of record ranges, IDs and borrowed records from that file. Feed all configured field indexes and whole-record FTS with one traversal of the decoded record. Preserve both catalog lookup directions and parallelism across files.

Use the file-backed query design selected by the user. Verify a candidate's remaining conditions and compute its sort key from one decode per request. Preserve counts, ordering, pagination and source-free indexed queries. Compare the full Musenalm ingestion and 150-query workload on the M5.

## Implementation report

Task `single-pass-file-ingestion`, completed 2026-11-29. Base `25167d96d9`, implementation `a8a0b2e61c`, branch `integration/file-ingestion`. The integration worktree is `/Users/simon/source/obj-integration-file-ingestion`. One implementer used this worktree throughout.

The loader lists source names. The service opens each file, captures its length and modification time from that handle, and lends its contents to one asynchronous records callback. That callback can emit zero or more IDs, byte ranges and structured records. Field indexes and Unicode FTS consume the same traversal of each decoded record. The JSON loader parses each file into a temporary value and drops it after indexing. Workers reuse bounded buffers and borrow source slices across awaits. A single oversized file uses an exclusive budget. Explicit mmap builds require immutable sources.

The query planner uses postings to identify proven matches, exclusions and candidates. A scan callback sees the remaining query and one borrowed record range. The JSON loader decodes that candidate once and reuses it for predicate evaluation and any computed sort. Individual predicates may inspect the same decoded field. Later independent queries may reopen the same source. A version check on reopen compares current length and modification time with the catalog. For stable results, writers must keep files unchanged during each read.

### Musenalm results

Measurements used the release JSON loader, seven collections, 148,486 files, 193,297,230 source bytes, schema-selected field indexes and whole-record Unicode FTS. The machine was an Apple M5 with 10 logical CPUs running macOS arm64 and Rust 1.100.0. Filesystem caches were warm. Four fresh processes per revision measured build-only time in alternating order. Two complete query passes per revision ran in base, final, final, base order. Values below are medians. Independent phase medians need not sum. [Full per-request timings, worker metrics and raw samples](../generated/single-pass-musenalm.json)

| Phase | Previous branch | Single pass |
|---|---:|---:|
| File discovery | 214.78 ms | 80.79 ms |
| Read, decode, index and publish catalog | 1,484.16 ms | 1,496.72 ms |
| Complete build | 1,697.63 ms | 1,575.93 ms |
| 150 queries | 26.276 s | 21.784 s |
| Setup, build and 150 queries | 28.142 s | 23.524 s |
| Candidates delivered to native scan callbacks | 2,693,709 | 2,373,337 |

Most of the build improvement came from discovery. Standalone builds ranged from 1.66 to 15.13 s on the previous branch and 1.53 to 2.34 s on the implementation. All four samples contributed to each median.

An independent build trace counted exactly 148,486 opens, 148,486 descriptor metadata calls and 148,486 reads against corpus files. Returned bytes matched the corpus size. An independent catalog replay verified every ordinal, ID, path, byte range, length, modification time and both lookup directions. Regression tests also reject a second structured-index visit to any fixture node and a second decode of any candidate needed for compound filtering and sorting.

The local prototype benchmark, `bench_build_musenalm --root "$PWD/examples/musenalm" --alphabet unicode --build-workers auto`, built the same 148,486 files in 1.990 s on the M5 with 10 workers (four runs). Each run reported one parse and one content open per file. The prototype applies its own schema registrations, index families and startup accounting. The historical 705 ms result used a 32-worker Linux host. The user waived a fresh Linux run.

All 150 match counts and page lengths agreed across both branch revisions. Q020 and Q027 retain the pre-existing numeric FTS differences from the prototype count oracle. The benchmark uses explicit client adapters for requests outside the native language. Q064 now evaluates its prefix once in the client. The scan counter covers native candidates. The previous implementation used a separate open callback for computed sorts, outside that counter. Q118 fell from 267,642 to 133,948 candidates, exactly the size of the contents collection.

### Thirty longest queries

Ranked by median end-to-end request time on the new loader. The request IDs correspond to the [original manifest](../../../crates/loader-json/examples/bench_musenalm_json/queries.json). The work column reproduces prototype syntax. For example, Q077 lowercases titles in the client adapter. The native parser receives an unrestricted query for that request. The raw samples also include preparation, first-hit and worker times for all 150 requests.

| Request | Collection | Work requested | Route | Previous ms | Single-pass ms |
|---|---|---|---|---:|---:|
| Q077 | contents | `preferred_title:lower ~ "FRÜHLING"` | client filter | 2,305.95 | 2,371.91 |
| Q006 | * | `FTS ü` | native | 1,216.29 | 1,183.54 |
| Q007 | * | `FTS a` | native | 1,215.46 | 1,183.08 |
| Q097 | contents | `contributors.conjecture ?= true` | native | 1,091.88 | 1,089.60 |
| Q120 | contents | `incipit_statement = ""` | native | 1,397.01 | 1,084.51 |
| Q116 | contents | `contributors:length > 0` | native | 1,594.82 | 1,084.36 |
| Q098 | contents | `contributors.uncertain ?= true` | native | 1,085.05 | 1,082.70 |
| Q117 | contents | `contributors:length = 0` | native | 1,092.47 | 1,082.62 |
| Q099 | contents | `musenalm_type ?~ "Lied"` | native | 1,086.56 | 1,082.30 |
| Q118 | contents | `contributors:length >= 3` | native | 3,303.42 | 1,080.30 |
| Q100 | contents | `language ?= "ger"` | native | 1,081.98 | 1,076.92 |
| Q096 | contents | `contributors.type ?= "Autor:in"` | native | 1,090.63 | 1,076.72 |
| Q076 | contents | `preferred_title ~ "Liebe"` | native | 1,039.37 | 1,025.62 |
| Q095 | contents | `contributors.agents ?= "lngx6eyfw5qrzas"` | native | 1,061.64 | 1,025.47 |
| Q078 | contents | `incipit_statement ~ "Der"` | native | 964.48 | 943.21 |
| Q026 | contents | `FTS Der` | native | 646.04 | 636.83 |
| Q025 | contents | `FTS Lied` | native | 543.21 | 535.91 |
| Q145 | contents | `contributors.type ?= "Autor:in" AND FTS Lied` | native | 1,433.59 | 528.33 |
| Q067 | agents | `name:lower ~ "goethe"` | client filter | 112.53 | 111.02 |
| Q070 | agents | `name:folded ~ "GOETHE"` | client filter | 104.85 | 103.30 |
| Q023 | contents | `FTS Liebe` | native | 103.51 | 101.35 |
| Q131 | entries | `year >= 1800 && year < 1850 ORDER BY year ASC, preferred_title ASC` | client compound sort | 210.11 | 89.55 |
| Q072 | entries | `preferred_title:lower ~ "TASCHENBUCH"` | client filter | 82.23 | 83.43 |
| Q144 | contents | `year >= 1800 && year < 1850 AND FTS Liebe` | native | 75.23 | 73.05 |
| Q004 | * | `FTS Wien` | native | 70.31 | 68.37 |
| Q132 | entries | `year >= 1800 && year < 1850 ORDER BY year DESC, preferred_title ASC` | client compound sort | 55.05 | 61.77 |
| Q002 | * | `FTS Taschenbuch` | native | 59.66 | 56.90 |
| Q110 | entries | `edit_fielddata:null = true` | native | 41.95 | 42.64 |
| Q001 | * | `FTS Almanach` | native | 45.29 | 42.22 |
| Q113 | entries | `places:length = 0` | native | 41.51 | 40.21 |

### Other validation

The workspace passed formatting, strict Clippy, all 86 all-target tests and four doctests. The core-only build without file ingestion passed 72 unit tests and three doctests. Key commands were `cargo test --workspace --all-targets --all-features --locked --offline`, `cargo test --workspace --doc --all-features --locked --offline`, `cargo test -p obj-core --no-default-features --locked --offline`, `cargo fmt --all --check` and `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings`.

The resident-record benchmark retained ordered identity and page parity on all 100 quick cases and 16 full cases, including seven full count anchors. In consecutive base/final runs, the quick build median was 65.41 / 63.56 ms, and the full build median was 675.32 / 698.97 ms. The shared traversal adds field routing to FTS. The full resident build took 3.5% longer on this host.

The file microbenchmark used 4,096 records of 64 bytes. Each path consumed 262,144 source bytes for indexing and 262,144 for verification. A packed file now has one ingestion callback, so its indexing uses one worker. Independent files and query scans remain parallel.

| Layout | Workers | Previous build ms | Single-pass build ms | Previous scan ms | Single-pass scan ms |
|---|---:|---:|---:|---:|---:|
| Packed | 1 | 7.234 | 6.839 | 0.626 | 0.792 |
| Packed | 4 | 2.666 | 6.910 | 0.618 | 0.705 |
| Individual files | 1 | 47.543 | 46.904 | 40.193 | 39.868 |
| Individual files | 4 | 23.422 | 22.790 | 21.776 | 21.363 |

Reproduce the primary workload with `cargo run --release --locked --offline -p obj-loader-json --example bench_musenalm_json`. Append `-- --build-only` for ingestion. Companion commands are `cargo run --release --locked --offline --example bench_musenalm -- quick` (also `full`) and `cargo run --release --locked --offline -p obj-core --features file-ingestion --example bench_file_ingestion`. The integration worktree is retained for review.
