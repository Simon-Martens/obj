# One-batch read-ahead for file ingestion

Measure whether overlapping the next file batch with parsing and indexing shortens full Musenalm builds on the M5. Compare the original loader, ten indexing workers with up to ten batch readers, and ten indexing workers with up to four batch readers.

## Implementation report

Unrestricted read-ahead reduced median elapsed time by 1.6% in the first series and 2.8% in the independent rebuild and repeat. It finished earlier in 16 of 24 paired rounds. The median paired savings were 19 ms and 32 ms, respectively. Limiting readers to four reduced process CPU by about 36% in both series but increased elapsed time. Both variants retained ten indexing workers.

| Configuration | First median build | Repeat median build | First median process CPU | Repeat median process CPU |
| --- | ---: | ---: | ---: | ---: |
| Original synchronous batches | 1,346 ms | 1,587 ms | 10.83 s | 12.25 s |
| Read-ahead, ten batch readers | 1,325 ms | 1,542 ms | 10.93 s | 12.35 s |
| Read-ahead, four batch readers | 1,459 ms | 1,629 ms | 6.90 s | 7.81 s |

The probe confirmed peak read concurrency of ten and four respectively. With ten readers, the next batch was already filled at 657 of 27,720 handoffs (2.37%). With four, it was ready at 41 of 27,720 (0.15%). Most successor reads still had work outstanding when the indexing worker finished the current batch. The readiness metric records full completion only, so those late batches can still benefit from partial overlap. The baseline also varied across the two series. This workload showed a small latency benefit and no measured CPU saving from unrestricted read-ahead.

[First series](../generated/musenalm-read-ahead/runs.csv) · [Rebuilt repeat](../generated/musenalm-read-ahead/repeat.csv) · [Readiness measurements](../generated/musenalm-read-ahead/readiness.csv)

### Implementation

Each indexing worker keeps the current batch's bytes and dispatches at most one successor on the blocking pool before calling the parser. An immediately available slot starts the read directly. A queued admission waits on a Tokio task so the worker can continue processing its current records. A reader slot covers opening, metadata and reading for one batch. The worker retains its private segment builder, consumes batches in file order, and releases the current window before waiting for its successor. Read-ahead stops at the end of each claimed file group.

Two reusable buffers per worker bound ordinary buffered payloads to 512 KiB per worker, up to 5 MiB across ten workers, compared with 2.5 MiB previously. The limit excludes parser scratch, indexes, allocator overhead and OS caches. One oversized payload acquires all window permits through the last callback using it. Its already-open handle and observed file version pass to the next batch without a second open. Queued tasks are cancelled when their worker exits. A blocking read already running retains its permits until it finishes.

On this branch read-ahead is active for file ingestion. The optional Cargo feature `obj-core/four-batch-readers` limits readers per collection. The indexing worker count still follows `BuildOptions`. The feature applies on all supported platforms. Performance was measured on macOS only.

## Measurement

Apple M5, ten logical CPUs, macOS 27.2.1, Rust 1.100.0, AC power. The existing release profiling driver built all seven collections with canonical paths, buffered reads, the full index settings, FTS and `PROFILE_WORKERS=10`. Every process checked the individual catalog sizes totaling 148,486 files. A fresh process ran each build. Each untraced timing series discarded one warm-up per variant, then rotated the three variants through all six orderings twice. The two-variant diagnostic ran separately with its own warm-ups. Timings cover all seven builds, including discovery and final assembly. Process CPU is user plus system CPU. Rounds and individual outliers are retained in the data.

The readiness probe ran separately. After a speculative blocking read finished filling its buffer, it set a per-worker flag. The indexing worker checked the flag just before requesting that batch. A group’s initial read was excluded because it had no predecessor to overlap. A separate counter measured the peak number of concurrent batch reads. A batch can overlap parsing partially even when the indexer catches up before all its bytes are ready.

## Reproduction

From the experiment branch with the Musenalm fixture available under `examples`, run the following. The build script creates snapshots of the base and experiment under `target/comparison`, sharing the fixture and keeping the embedded paths usable. Round -1 in each CSV is the warm-up.

```sh
experiment=docs/ai/generated/musenalm-read-ahead
sh "$experiment/build.sh"
python3 "$experiment/measure.py" target/comparison > target/comparison/runs.csv
python3 "$experiment/measure.py" target/comparison --diagnostic > target/comparison/readiness.csv
```

The base is `5e9a52a780`. Implementation commit `0c8e41447d` is on `integration/musenalm-read-ahead`. The separate worktree remains at `/Users/simon/source/obj-integration-musenalm-read-ahead`.

## Validation

On 2026-11-29, formatting passed. Both `cargo test --workspace --all-targets --locked --offline` and its `--all-features` run passed 89 tests each. The four workspace doc tests passed with all features enabled. Regression tests check two-buffer reuse, a completed successor while the previous bytes are still borrowed, and ordered mixed-size ingestion with one blocking thread.

The full file-backed `bench_musenalm_json` release benchmark ran for the base and both reader settings. All 150 cases matched the base in total hits, emitted page size and number of scanned candidates. Every page-size check passed. All three runs reproduced the two existing differences from the jq reference, Q020 and Q027. The query benchmark checks aggregate results and page sizes. [Original benchmark findings](musenalm-json-loader-benchmark.md)
