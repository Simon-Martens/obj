# Four concurrent source opens on the M5

Compare ten ingestion workers with uncapped opens against the same ten workers sharing four permits for `std::fs::File::open`. Measure full Musenalm index construction on macOS.

## Implementation report

The branch adds the opt-in Cargo feature `obj-core/macos-limit-opens`. On macOS, workers building a file collection share a process-wide four-permit semaphore. A worker first tries to acquire a permit immediately and parks its blocking-pool thread if none is available. It releases the permit when the open returns, including on error. Metadata, payload reads, closing, JSON parsing and index construction all execute outside the permit. The worker limit, index settings, record identity and catalog paths are the same in both variants.

### Results

With ten build workers, limiting simultaneous opens to four saved about 30% of total process CPU but took 23–24% longer to finish. The capped build was slower in all 16 paired untraced rounds across two series.

| Series | Build workers | Open limit | Median build (ms) | Median process CPU (s) | Mean CPU per open (µs) |
| --- | ---: | --- | ---: | ---: | ---: |
| Initial | 10 | Unrestricted | 1,321 | 10.76 | 52.61 |
| Initial | 10 | 4 | 1,620 | 7.53 | 29.50 |
| Repeat | 10 | Unrestricted | 1,350 | 11.07 | 51.95 |
| Repeat | 10 | 4 | 1,668 | 7.77 | 32.79 |
| Four-worker control | 4 | Unrestricted | 1,551 | 5.69 | Untraced |
| Four-worker control | 10 | 4 | 1,615 | 7.52 | Untraced |

In the repeat, acquiring a permit took 44.76 µs of elapsed time per sampled file on average, including 3.75 µs of thread CPU. Once admitted, the worker spent 32.79 µs of CPU inside the open. Each ingestion worker reads its batch before parsing and indexing it. When an open queues, that worker's next parsing work is delayed. The untraced build includes all permit scheduling and release overhead. These results apply to this per-file semaphore and workload. They do not identify a kernel lock.

Four unrestricted total workers beat ten workers with four open permits in all eight paired control rounds. The median paired advantage was 65 ms, and four workers used less total CPU. For this workload, keep unrestricted opens when optimizing ten-worker build latency.

[Initial data](../generated/musenalm-open-limit/runs.csv) · [Repeat data](../generated/musenalm-open-limit/repeat.csv) · [Four-worker control data](../generated/musenalm-open-limit/control.csv)

### Method

The M5 had ten logical CPUs and ran on AC power with macOS 27.2.1 (26B131) and Rust 1.100.0. All configurations used release binaries, buffered reads, warm caches and the same seven canonicalized collection paths. The workload included the full indexes and FTS for 148,486 records, of which 133,948 belonged to the contents collection.

Each configuration got one warm-up and eight fresh measured processes per series. The runner reversed the order of the two variants each round. Untraced runs recorded elapsed build time and process CPU. Separate traced runs measured thread CPU and wall time inside the open call, starting after permit acquisition. The admission probe measured time spent acquiring a permit, including waiting. Each run sampled one file in eight by ordinal. Rotating the offset covered every file once per variant per series. Probe overhead is included. Worker wall-time averages can overlap and should not be added to the elapsed build time.

The first series used the unmodified base for its untraced baseline. In the repeat, the untraced baseline was built from the experiment branch with the feature off. Its executable hash differed from the initial baseline. The capped binary and both traced binaries rebuilt byte-for-byte. A separate untraced series compared the capped ten-worker build with the unrestricted loader configured for four total workers. Each run checked all seven expected catalog sizes.

### Reproduction

From a clean checkout of this branch on the Mac with the Musenalm fixture available, run the following commands. The build script temporarily applies the existing profile driver, one-line canonical-path patch and the experiment's timing probes. It saves four binaries in `target/comparison` and removes those temporary source edits.

```sh
experiment=docs/ai/generated/musenalm-open-limit
sh "$experiment/build.sh"
python3 "$experiment/measure.py" target/comparison > target/comparison/measured.csv
python3 "$experiment/measure.py" target/comparison --four-worker-control > target/comparison/control.csv
```

The existing JSON loader example also accepts the feature directly.

```sh
cargo run --release --locked --offline -p obj-loader-json \
    --features obj-core/macos-limit-opens --example musenalm
```

### Validation and delivery

In two additional diagnostic builds, an atomic counter incremented immediately before each source open and decremented immediately after it. The observed peak was ten concurrent calls in the baseline and four with the feature. In both builds, ten distinct ingestion worker tasks returned indexed rows for the contents collection. These verification runs were excluded from the timing data.

On 2026-11-29, `cargo fmt --all --check`, `cargo test --workspace --all-targets --all-features --offline --locked` (87 tests), and `cargo test --workspace --doc --all-features --offline --locked` (4 tests) passed on the M5. All 90 benchmark processes, including warm-ups, validated their collection sizes. The base was `5e9a52a780` and the feature implementation was `909fc9df26` on `integration/musenalm-open-limit`. The integration worktree is retained at `/Users/simon/source/obj-integration-musenalm-open-limit`.
