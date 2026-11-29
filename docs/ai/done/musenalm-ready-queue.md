# Shared ready batches for macOS JSON ingestion

Test whether any available parser should claim a completed read, compared with assigning each indexing group its own parser. Keep four file readers, ten CPU slots, the same window budget and uninterrupted record order in the comparison.

## Implementation report

### Results

The shared FIFO and matched private FIFOs both took 1,308 ms at the median in the four-way series. Shared won four of 12 rounds against private, with a median paired loss of 8.6 ms. The pair-only repeat favored shared, 1,646 versus 1,689 ms, with five wins in eight rounds and median paired savings of 30.6 ms. Absolute timings varied between series. Together these runs do not establish a repeatable elapsed-time benefit from sharing the queue.

| Configuration | Median build, 12 rounds | Median process CPU |
| --- | ---: | ---: |
| Original loader, ten workers | 1,361 ms | 10.95 s |
| Previous read-ahead, four batch readers | 1,454 ms | 6.88 s |
| Dedicated readers, private parser queues | 1,308 ms | 7.17 s |
| Dedicated readers, shared parser queue | 1,308 ms | 7.17 s |

The new shared path finished ahead of the original in nine of 12 pairs, using about 35% less process CPU and 3.9% less elapsed time by the medians. It also beat the previous four-reader read-ahead path in eleven pairs. These comparisons include the dedicated reader pool, independent decoding and ordered index handoff. Only the comparison between private and shared queues isolates queue ownership.

Across 19,208 successfully delivered batches per variant, private parsers found their own queue empty on 19,193 requests. Another queue showed outstanding work on 101 of those misses (0.53%). Shared parsers found the FIFO empty on all 19,208 requests, then consumed a publication when it arrived. They decoded 16,987 batches (88.4%) from another indexing lane. Work changed hands frequently, but idle parsers seldom found an existing backlog to drain. The probe counted requests. It did not measure the duration of each wait.

[Four-way raw timings](../generated/musenalm-ready-queue/runs.csv) · [Pair-only repeat](../generated/musenalm-ready-queue/repeat.csv) · [Queue observations](../generated/musenalm-ready-queue/queue.csv)

### Implementation

The opt-in feature `obj-loader-json/macos-ready-queue` selects this path for `JsonLoader::load` on macOS. Each nonempty collection creates up to four dedicated file-reading threads. A reader opens, versions and fills a batch, then a feeder publishes it to a shared FIFO. One of the parser tasks claims it and decodes the JSON values. Each completed batch has a reply channel to its segment builder. The builder consumes replies in discovery order, even when the parses finish in another order. Parsing and index insertion share a ten-permit CPU budget in the experiment. The worker count still follows `BuildOptions`.

A feeder owns two reusable input buffers and carries already-open handles across payload boundaries. Normal batches use up to 64 files and 256 KiB of input bytes. At ten workers the ordinary input-buffer budget is at most 5 MiB across the collection. A single oversized payload acquires all window permits. Decoded JSON values also occupy memory until their ordered insertion, so the input budget is only part of the total working set. The original field/FTS builders, segment boundaries and final catalog assembly are reused. The existing generic multi-record and mapped builds retain their original scheduling.

This command runs the implementation on macOS.

```sh
cargo run --release --locked --offline -p obj-loader-json \
    --features macos-ready-queue --example musenalm
```

## Measurement

Apple M5, ten logical CPUs, macOS 27.2.1, Rust 1.100.0, on battery power. Fresh release processes built all seven canonicalized Musenalm collections with buffered I/O, full indexes and FTS. Each process checked all seven catalog sizes, totaling 148,486 files. The existing build timer covers directory discovery, construction and final assembly. CPU is process user plus system time. No file cache purge was performed.

The uninstrumented four-way series warmed each variant once, then ran 12 rounds with a balanced rotation of run position and immediate predecessor. A second uninstrumented series compared just the private and shared queues, alternating order over eight rounds. The original was built from `5e9a52a780` and the previous four-reader read-ahead variant from `ce189675ac`. The matched private-queue control uses the new implementation and assigns one FIFO per parser. Each control uses the same underlying fixture, paths, build options and parsing code as its shared-queue counterpart.

A separate eight-round diagnostic counted each request that eventually returned a work batch, including startup and excluding shutdown markers. An empty request means the parser could not immediately acquire a ready-queue permit. A second counter sampled whether another private queue had a published batch still awaiting claim at that point. This observation is near-simultaneous with the miss because the two operations run under separate synchronization. A third counter compared the claiming parser’s identifier with that of the indexing lane that supplied the batch.

To rebuild and repeat, run the following in this branch with the fixture under `examples`. The build script preserves isolated snapshots under `target/comparison` because the fixture driver embeds its manifest directory. Round -1 is the warm-up.

```sh
experiment=docs/ai/generated/musenalm-ready-queue
sh "$experiment/build.sh"
python3 "$experiment/measure.py" target/comparison > target/comparison/runs.csv
python3 "$experiment/measure.py" target/comparison --repeat > target/comparison/repeat.csv
python3 "$experiment/measure.py" target/comparison --probe > target/comparison/queue.csv
```

## Validation and delivery

With the feature enabled and disabled, all 150 fixture queries produced identical totals and identical ordered result pages, including each path, ID, ordinal and byte range. Both runs reproduced the existing count discrepancies against the jq reference for Q020 and Q027. The [query comparison patch](../generated/musenalm-ready-queue/parity.patch) routes the benchmark through the public loader and captures the ordered results.

The workspace passed 87 default-feature tests, 88 all-feature tests, four all-feature documentation tests and the formatting check. The additional regression test covers payload boundaries and oversized files.

Measurements used implementation `0a2c6908d7`. The subsequent change `1f7d49ee0f` preserves the indexer's original error during shutdown. The query comparison and final tests used that revision. Timing evidence covers one M5 on battery power with warm caches.

Branch `integration/musenalm-ready-queue` is retained in `/Users/simon/source/obj-integration-musenalm-ready-queue`. Report completed 2026-11-29.
