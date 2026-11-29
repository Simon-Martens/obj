# Per-file handoff on macOS

Test whether publishing a file as soon as its read completes improves the first full Musenalm build.

The branch removed the per-file feature in `73db4b4771`. The experiment remains reproducible at the revision below. [32-file batch follow-up](musenalm-batch32.md)

## Implementation report

The opt-in `obj-loader-json/macos-per-file-handoff` feature enables the shared macOS queue and submits one file per parser job. The reader opens the file, versions it, reads the bytes and publishes directly to the parser queue. Another thread can start decoding while the reader takes its next job. Four threads perform I/O. Parsing and index construction share the ten CPU slots configured for this benchmark. The two buffers per indexing worker, oversized-file admission and ordered index insertion are the same as in the batched version. The bounded pipeline can therefore hold fewer files ahead of indexing when each buffer carries just one file.

This matches the per-file read-to-parse handoff in Bun’s bundler. The obj loader also has to return each parsed result to its segment builder in record order. Both a parser job and an ordered result handoff now occur for each file. [Bun source](https://github.com/oven-sh/bun/blob/bun-v1.2.23/src/bundler/ThreadPool.zig#L145-L166)

Task `musenalm-per-file`, completed 2026-11-29 on `integration/musenalm-ready-queue`. Base `7be9d2c58a`, implementation `f6698e00aa`. The integration worktree is retained at `/Users/simon/source/obj-integration-musenalm-ready-queue`.

## M5 results

| Release build | Median elapsed | Median process CPU | Median elapsed for contents |
| --- | ---: | ---: | ---: |
| Original loader | 1.426 s | 11.02 s | 1.273 s |
| Batched, feeder publishes | 1.427 s | 7.49 s | 1.259 s |
| Batched, reader publishes directly | 1.441 s | 7.65 s | 1.290 s |
| Per file, reader publishes directly | 1.771 s | 9.54 s | 1.568 s |

In the 12-round four-way run, per-file publication took 23% longer than direct batch publication by the medians. It lost every paired round to both batched variants. Comparing each round with its direct-batch control gives a median penalty of 375 ms. Sending one file at a time also increased process CPU by 25% against that control. In this session the original loader and the batched feeder had similar median elapsed times.

The independent paired repeat took 2.092 s for the whole build with per-file handoff and 1.716 s with batched handoff, a 22% increase in median elapsed time. Individual-file publication lost all eight rounds. Median involuntary context switches per process rose from 10,640 to 178,532. Both series point to scheduling overhead as a cost of per-file handoff here. The switch counts alone cannot attribute elapsed time to a particular queue or kernel lock.

The fixture entails 148,486 parser jobs when publishing one file at a time. The earlier batch counts show 2,401 published batches per build with the same fixture and batching rules, about 62 times fewer jobs. This changes how often the loader schedules work and returns results to the indexers. The timings combine these costs with the benefit of making each file available immediately. [Batch counts](../generated/musenalm-ready-queue/queue.csv)

## Measurement and reproduction

Apple M5, ten logical CPUs, macOS 27.2.1, Rust 1.100.0, battery power. Every variant used the same canonical paths to the same 148,486 loose JSON files in seven collections, ten configured workers, buffered I/O, and all fixture indexes including FTS. The driver checked each catalog size. Each timed build ran in a fresh release process, with warm file caches. The shared build timer includes all seven collection builds through final assembly. Process CPU is user plus system CPU within that interval.

The four-way comparison warmed every binary, then rotated its position and immediate predecessor across 12 rounds. The direct-batch control uses the per-file implementation with the original batch range restored by a one-line patch. In the second series the two direct publisher binaries alternated order for eight measured rounds after warm-up. The repeat also captures process-wide context switches via macOS `/usr/bin/time -l`, including startup and teardown. Linux performance is outside this macOS measurement.

```sh
experiment=docs/ai/generated/musenalm-per-file
sh "$experiment/build.sh"
python3 "$experiment/measure.py" > target/per-file/runs.csv
python3 "$experiment/measure.py" --repeat > target/per-file/repeat.csv
```

[Four-way timings](../generated/musenalm-per-file/runs.csv) · [Paired repeat](../generated/musenalm-per-file/repeat.csv)

## Validation

The public loader produced the same totals and ordered result pages for all 150 Musenalm queries under batched and per-file handoff, including ID, path, ordinal and byte range. Both reproduced the existing jq-reference count differences on Q020 and Q027. The comparison used release builds of the fixture benchmark with the [ordered-page validation patch](../generated/musenalm-ready-queue/parity.patch).

The workspace passed 87 default tests, 88 tests with the batched feature alone, 88 tests with all features (per-file publication), and four documentation tests. The queued loader tests include exclusive oversized reads, stable catalog metadata, ordered results and parse errors.

```sh
cargo test --workspace --all-targets --locked --offline
cargo test --workspace --all-targets --features obj-loader-json/macos-ready-queue --locked --offline
cargo test --workspace --all-targets --all-features --locked --offline
cargo test --workspace --all-features --doc --locked --offline
cargo fmt --all --check
```
