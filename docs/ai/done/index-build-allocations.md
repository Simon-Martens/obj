# Reduce allocations in the core index build

The core builds indexes over borrowed rows and moves sealed dictionaries into
the collection. Two build costs can be reduced without changing that interface.

1. Reuse a text key buffer for field insertion. Probe the dictionary, keep the
   allocation on a hit and transfer ownership on a miss. Check mostly unique
   fields for the cost of a second lookup.
2. Retain the two bigram channels' word maps and block vectors across segments
   on the same worker. Finalize postings in segment order, flush partial words
   and reset slot numbering. Release scratch when the worker exits.
3. Measure repeated numeric keys separately. Preserve exact-decimal semantics
   and keep changes to their representation outside this implementation.

## Verification

Compare build allocation counts, requested bytes, peak live memory and timings
on repeated and unique strings, repeated numbers and multi-segment FTS. Check
both dictionaries, empty-text segments, partial words, repeated array values,
and single- and multi-worker builds. Run workspace tests and release Musenalm
quick and full benchmarks before and after. The full fixture exercises repeated
worker use. Record results and move the plan to the branch's done directory.

# MEMORY

Branch integration/index-build-allocations. Base 2f9b0ea220.

## Implementation report

The implementation commit is `c84821097a`. Each segment builder keeps one
string buffer per configured field. Consecutive new keys take the single-search
insertion path. Seeing a duplicate seeds the buffer. A subsequent hit retains
the allocation, and a miss transfers the key to the dictionary after trimming
any excess capacity. Separate field buffers let a unique identifier and a
repeated category on the same row behave independently.

The builder also keeps both bigram channels across segment boundaries. Sealing
moves the posting dictionaries out, resets the slot count and retains the
empty staging buffers. Each worker releases its scratch when it finishes.

### Focused build measurements

Apple M5, macOS arm64, Rust 1.100.0, release profile. The baseline was
`2f9b0ea220`. Each case indexed 65,536 resident records in 16 segments
through `build_serial`. The repeated cases cycle through four distinct values.
The unique case indexes a different text value for every row. The FTS case
indexes whole Unicode strings containing sequential record numbers.

The counting build measures allocation and reallocation calls, summing the
requested sizes including the new size of each reallocation. Peak is the
increase in live requested heap bytes above the pre-build level. The timing
binary uses the normal allocator. Its times are medians of 20 builds per case
and revision, collected in four interleaved process runs per revision.

| Case | Allocation calls, base → branch | Requested bytes, base → branch | Peak live bytes, base → branch | Median ms, base → branch |
| --- | ---: | ---: | ---: | ---: |
| Repeated text | 66,231 → 777 | 1,203,992 → 287,654 | 155,448 → 155,448 | 2.132 → 1.608 |
| Unique text | 207,543 → 207,544 | 18,965,784 → 18,965,816 | 18,964,408 → 18,964,408 | 6.314 → 6.920 |
| Repeated numbers | 131,767 → 131,768 | 974,616 → 974,648 | 154,712 → 154,712 | 4.072 → 4.195 |
| Whole-record FTS | 39,176 → 38,782 | 30,890,408 → 21,300,920 | 10,648,200 → 11,035,024 | 37.141 → 36.853 |

Unconditional dictionary probing initially slowed the unique case from 6.5 ms
to 11.8 ms. Seeding the buffer on a duplicate avoided the second lookup during
runs of unique keys. The final unique-only build still took 9.6% longer than
the baseline in this probe. Repeated-text build time fell 24.6%. FTS requested
31.0% fewer bytes and used 3.6% more peak live heap.

The numeric case isolates exact-decimal parsing by lending preformatted tokens
to the reader. It took about two allocation calls per row on both revisions.
The parser still constructs an owned normalized coefficient for each nonzero
token, including duplicates.

To reproduce the focused cases, copy the archived
[allocation probe](../generated/index-build-allocations/probe.rs) into
`crates/core/examples/index_alloc_probe.rs` in a disposable checkout of each
revision. Build and run the example with the following commands.

```sh
cargo rustc -p obj-core --locked --offline --release --example index_alloc_probe -- --cfg count -Awarnings
target/release/examples/index_alloc_probe
cargo rustc -p obj-core --locked --offline --release --example index_alloc_probe -- --cfg timing -Awarnings
target/release/examples/index_alloc_probe
```

### Musenalm benchmark and correctness

The quick profile uses up to 512 rows per collection. The full profile uses
148,486 rows across seven collections, corpus checksum `dcb7d75a9090da25`.
Each profile ran twice per revision, in baseline, branch, branch, baseline
order. Each invocation measures three builds with one worker and three with
the default worker cap. The table shows medians across six builds per cell.

| Profile | Workers | Baseline ms | Branch ms |
| --- | --- | ---: | ---: |
| Quick | One | 34.71 | 34.70 |
| Quick | Default | 34.48 | 34.45 |
| Full | One | 1,177.20 | 1,180.83 |
| Full | Default | 406.40 | 407.39 |

Full build medians differed by less than 0.4%. The full benchmark process
peaked at 1.295–1.296 GB resident on the baseline and 1.205–1.207 GB on the
branch. That measurement includes fixture loading, validation and query
execution. The focused FTS measurement above isolates build-time live heap.

Commands run on each revision were `cargo build --release --locked --offline
-p obj-core --example bench_musenalm` followed by `/usr/bin/time -l` on that
revision's example binary with `quick` and `full`. The reports agreed across
revisions on corpus identity, logical index inventories, ordered-result
checksums, totals, pages and query diagnostics after excluding timings.
Full validation checked all seven independent count anchors.

Workspace validation passed with 71 unit tests and three doctests. Coverage
includes both storage backends, serial and parallel construction, repeated
array values, partial final words, an empty-text segment after populated
segments, and trimming a reused buffer before storing a short distinct key.

```sh
cargo fmt --all -- --check
cargo test --workspace --locked --offline
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
```
