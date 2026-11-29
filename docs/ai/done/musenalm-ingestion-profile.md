# Profile Musenalm JSON file ingestion

Merge the folded-byte bigram change into the default branch, then measure the slowest parts of the full JSON file-loader build.

## Implementation report

Task `musenalm-ingestion-profile`, 2026-11-29. The default branch `main` fast-forwarded from `cfb495f2f4` to `12a47366e8`, including implementation commit `b749c23e9d`. The remote default branch was verified before profiling. This follow-up report is on `integration/unicode-bigram-storage` in `/Users/simon/source/obj-integration-unicode-bigram-storage`. The profiling probes and experimental controls ran in a temporary copy of the merged source. The production code shipped by this task is the previously validated merge. No subordinate worktrees were created.

### Where the time goes

The unmodified release build took **1,401 ms** (median of six). The `contents` collection alone took 1,247 ms for 133,948 files. The entire fixture comprises 148,486 JSON files across seven collections and 193,297,230 input bytes. All runs used an Apple M5 with 10 available logical CPUs, a warm filesystem cache and the buffered production loader. Reported build times sum the seven sequential collection builds and exclude benchmark setup, queries and process teardown.

| Measured stage | Time on the last-finishing worker or serial path, ms |
| --- | ---: |
| Open each file by its full path | 912.5 |
| Insert records into indexes and save their IDs and locations | 115.8 |
| JSON decode, ID derivation, value destruction and callback overhead | 97.9 |
| Discover and sort paths | 75.3 |
| Seal index segments | 58.5 |
| Read file contents | 36.0 |
| Build source path table | 27.5 |
| Other input time, including blocking-pool dispatch and buffer management | 24.9 |
| Close file handles | 18.7 |
| Observe file metadata on the open handle | 15.5 |
| Build final ID and range catalog | 6.4 |

The traced binary took 1,392 ms. For each collection, the trace selects the worker that finished last and accounts for the time that worker spent in each operation, including waits inside system calls. Discovery and catalog assembly are serial phases. Each row is a median of six per-run sums, so row medians need not add to the median build. Across *all* workers, opens accumulated 8,466 ms, reads 310 ms and metadata 141 ms. The 913 ms open interval identifies the expensive operation but does not distinguish kernel pathname lookup, filesystem locking, scheduling, or other causes within it.

### Disabling parts of the build

| Build variant | Median wall time, ms |
| --- | ---: |
| Same control driver with all indexes | 1,391 |
| Disable whole-record FTS and keep the field indexes | 1,273 |
| Disable all indexes and still parse each JSON file | 1,233 |
| Read every file and emit one inert record with its ID and catalog range | 1,199 |

Disabling FTS saved 119 ms end to end on this fixture. The file-only control still consumed 86% of the full control's time. That control skips the timed JSON callback wrapper as well as decoding, so its delta also includes wrapper overhead. Every control returned the original record count for all seven collections.

### Path handling experiment

In a separate eight-run-per-variant rotation, full-path opens took 1,503 ms. Resolving the fixture's collection directory once before ingestion took 1,398 ms with the same full-path open. The benchmark supplies a path containing `crates/loader-json/../../`. A temporary macOS experiment retained one directory handle per worker and opened child filenames with `openat`. Its full build took 1,494 ms with the original directory spelling and 1,478 ms with the resolved directory. These timing ranges overlapped. The descriptor-relative experiment gave little benefit on this fixture. These variants were measured within their own rotation because the machine's baseline changed between series.

### Worker-count experiment

| Maximum workers per collection | Full build, median ms |
| ---: | ---: |
| 1 | 3,740 |
| 2 | 2,671 |
| 4 | 2,370 |
| 6 | 2,097 |
| 8 | 1,947 |
| 10 | 1,832 |

The worker series varied only the per-collection build limit and used the default multithreaded Tokio runtime. Each worker count had a warm-up and three measurements with varying order. Compare worker counts within this series. The ten-worker baseline drifted from the first series on this shared machine.

### Reproduction and validation

Run the production build with `cargo run --release --offline --locked -p obj-loader-json --example bench_musenalm_json -- --build-only`. The first series rotated the unmodified driver, traced driver and four controls through six orders after a warm-up per variant. Each sample was a fresh process. The path series used eight measured runs per variant after warm-up. No OS cache purge was performed. All production, control and path experiments checked the seven collection counts. The trace also counted the files and bytes at the point of reading. The task measured builds only. The merged implementation's workspace tests and query parity checks are recorded in the [byte-pair implementation report](unicode-bigram-storage.md).

[Timing samples, collection times and worker-stage totals](../generated/musenalm-ingestion-profile.json)
