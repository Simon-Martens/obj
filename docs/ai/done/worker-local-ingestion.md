# Worker-local JSON ingestion experiment

Test whether the Musenalm JSON loader builds faster when each blocking worker opens, reads, parses and indexes its own files. Compare retaining the current read batch with decoding each file immediately after reading it.

## Implementation report

Task `worker-local-ingestion`, completed 2026-11-29. The experiment is on `integration/worker-local-ingestion`, based on `main` at `12a47366e8`. Implementation commit `5523224d22`. The worktree is `/Users/simon/source/obj-integration-worker-local-ingestion`. The experiment used one integration worktree and runs through an opt-in constructor.

The existing async path reads each input window on the blocking pool and returns to its Tokio task to decode and index the batch. The experimental path runs one blocking task per active collection worker and calls the JSON loader's synchronous record decoder directly. The async JSON callback delegates to that same decoder. One variant keeps the existing read window of up to 64 files or 256 KiB. The other decodes each file immediately and reuses the input buffer for the next file. Both share the source-handle metadata check, oversized-file budget, catalog builder, segmentation, indexes, and query path with the control. A cancelled worker-local build stops at its next input window.

### Musenalm results

Median wall time for all seven collection builds, including discovery. The fixture has 148,486 source files. Runs used release builds on an Apple M5 with 10 logical CPUs, the same local worktree and warm filesystem cache. Each mode had a warm-up, followed by 12 fresh-process measurements. Each of the six possible execution orders ran twice. The two series ran separately. Callback timers accumulate on shared atomics in the standard benchmark. A separate driver held all seven collections and timed ordinary JSON loader calls, with a single outer timer per collection.

| Schedule | Standard benchmark, ms | Direct JSON loader, ms |
| --- | ---: | ---: |
| Existing async batches | 1,325.0 | 1,524.3 |
| Worker-local batches | 1,333.5 | 1,544.1 |
| Worker-local immediate files | 1,331.8 | 1,530.8 |

The direct loader took 6.5 ms longer (0.4%) with immediate per-file indexing and 19.8 ms longer (1.3%) with worker-local batches. Keep the existing async path as the default.

Within-round paired differences control for some variation on a shared machine. Negative values indicate a faster experimental build.

| Experimental mode against async | Benchmark paired median difference, ms | Direct loader paired median difference, ms |
| --- | ---: | ---: |
| worker_batch | +2.7 | +14.7 |
| worker_file | -1.7 | +8.0 |

All samples, including slow outliers, are included in the [timing data](../generated/worker-local-ingestion.json). The two schedules still open, inspect and read every source file. This experiment measures elapsed ingestion and does not isolate kernel time inside file opening.

### Reproduction and validation

Run `cargo run --release --offline --locked -p obj-loader-json --example bench_musenalm_json -- --build-only`. Add `--worker-batch` or `--worker-file` to select the experiment. Omitting `--build-only` runs the 150 queries. To measure the direct loader, the separate driver used `JsonLoader::load` for the control and `FileCollection::build_worker_local` with `WorkerRead::Batch` or `WorkerRead::File` for the experimental modes, retaining identical schemas and default worker counts.

A separate verification run checked both directions of the catalog for all 148,486 files in each mode, including discovery ordinal, path, ID, byte range, length and modification time. All 150 workload cases agreed across modes on totals, page sizes, scan candidates, and every ordered page locator. All 6,153 emitted hits matched by path, ID, ordinal and range. Two pre-existing differences from the prototype count oracle remained on every schedule. Q020 returned 165 against 163, and Q027 returned 2,114 against 215.

Workspace tests passed with `cargo test --workspace --all-features --all-targets --locked --offline` (88 tests), as did all four workspace doc tests, strict workspace Clippy and formatting. The added regression exercises an oversized file between two small files, its Unicode FTS hit, range lookup and decode-error propagation on a current-thread runtime with one blocking thread. The `bench_file_ingestion` release example also passed its packed-file and individual-file build and scan checks.
