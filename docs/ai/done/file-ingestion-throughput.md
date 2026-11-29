# File ingestion throughput

Speed up whole-file ingestion and measure parallel JSON file discovery separately on the file-ingestion branch.

## Implementation report

Task `file-ingestion-throughput`, 2026-11-29. Base `31f5713c9f`, implementation `f3874b6ed1` on `integration/file-ingestion`. The retained worktree is `/Users/simon/source/obj-integration-file-ingestion`. This task used one worktree.

An opened handle supplies the initial version check and starts at offset zero. The buffered reader now uses both facts. It validates reused handles before reading, seeks for reused handles or nonzero offsets, and checks the file version after each read.

The JSON loader fills file lengths in disjoint slices using bounded workers on large discoveries. Small sets run on the calling blocking thread. Windows can obtain file lengths directly from the directory entry. For flat directories, a comparison of path strings orders siblings by filename and avoids repeatedly parsing their common path components. Recursive discovery uses component-wise path ordering. The loader reserves catalog capacity for the known file and range counts before inserting them.

### Musenalm build

The release benchmark used 148,486 files in seven collections, all configured field indexes, whole-record Unicode FTS and the default worker count. Apple M5, 10 logical CPUs, macOS 27.2.1 arm64, Rust 1.100.0. The baseline and read-only variant used the same benchmark driver as the final build. After one warm-up per binary, six fresh processes per variant ran in balanced order so each variant occupied each position equally often. Times in the table are medians of per-run collection sums. All observations, including slower runs, contributed. [Timing samples and query comparison](../generated/file-ingestion-throughput.json)

| Milliseconds | Base | Read change alone | Read and discovery changes |
|---|---:|---:|---:|
| Discovery | 456.36 | 456.39 | 205.87 |
| Ingestion and indexing after discovery | 1,384.88 | 1,364.82 | 1,372.32 |
| Complete build | 1,841.23 | 1,829.10 | 1,576.59 |

The combined changes reduced complete build time by 14.4% and discovery by 54.9%. Build ranges were 1.776–3.292 s for the base and 1.529–2.485 s for the final code. In a separate exploratory run, parallel metadata reads with the previous sort and catalog growth measured around 360 ms for discovery.

A separate control used the real discovery, buffered reads and catalog, supplied an inert record and disabled field indexes and FTS. Four alternating observations per binary gave medians of 1,669.93 ms before and 1,397.28 ms after. The file service still accounts for most of the full build.

The historical prototype took 705 ms on a Linux machine with 32 workers. These measurements cover the M5. Reproduce the build-only measurement from the worktree with `cargo run --release --locked --offline -p obj-loader-json --example bench_musenalm_json -- --build-only`.

### Validation

Three full release runs per variant each completed all 150 requests. The median query pass was 25.145 s before and 25.181 s after (+0.14%). Every query had identical match counts, page lengths and candidate counts across all six processes. The existing differences from the prototype oracle on numeric FTS (Q020 and Q027) were present on both revisions.

An independent check sorted the original paths, then checked every emitted ordinal, record ID, range, length and modification time against the file on disk. Both catalog lookup directions agreed for all 148,486 records.

The core `bench_file_ingestion` example checked bytes and match counts for 4,096 records stored in one packed file and in individual files. Across two release invocations per variant, median build/scan times in milliseconds were:

| Layout and workers | Base build | Final build | Base scan | Final scan |
|---|---:|---:|---:|---:|
| Packed, 1 | 7.49 | 7.19 | 0.64 | 0.62 |
| Packed, 4 | 2.68 | 2.63 | 0.60 | 0.60 |
| Individual, 1 | 51.74 | 49.03 | 45.35 | 42.27 |
| Individual, 4 | 24.65 | 23.70 | 22.87 | 21.77 |

Reproduce with `cargo run --release --locked --offline -p obj-core --features file-ingestion --example bench_file_ingestion`. Workspace tests passed with `cargo test --workspace --all-targets --all-features --locked --offline` and `cargo test --workspace --doc --all-features --locked --offline` (82 tests and four doctests). Formatting and strict workspace Clippy passed. A new regression test checks every path and length for 2,051 differently named files across metadata worker boundaries.
