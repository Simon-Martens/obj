# Task: Uniform Segment Sizing (Remove Early Small Flushes & Coalesce Worker Tails)

- **Task ID:** `uniform-segment-sizing`
- **Target Integration Branch:** `integration/uniform-segment-sizing`
- **Status:** Pending user authorization

---

## 1. Problem & Motivation

Persisted collections built with multiple workers currently produce a mix of tiny segments alongside full `4,096`-record segments. For example, `examples/musenalm/.obj-cache/collections/contents` (133,948 JSON files built on a 32-thread host with default `segment_records = 4096`) produces **78 segments** instead of **33**:

| Segments | Count | Records/seg | File size | Cause |
| --- | ---: | ---: | ---: | --- |
| `seg_00000001` | 1 | `1` | 3.5 KB | First-file live-publish batch |
| `seg_00000002`–`32` | 31 | `64` | ~40 KB | Remaining 31 workers' first-batch early publish |
| `seg_00000033`–`64` | 32 | `4,096` | ~1.2 MB | Full `RECORDS_PER_SEGMENT` segments |
| `seg_00000065`–`78` | 14 | `64` (1×`59`) | ~40 KB | Leftover tail batches flushed independently at EOF by 14 workers |

These 45 tiny segments waste on-disk and `mmap` space (each segment repeats its own FTS bigram and per-field dictionaries), increase file-open/`mmap` count on startup, and add per-segment fan-out during query execution.

### Root Causes

1. **1-file initial discovery batch:** [`JsonLoader::discover`](../../../crates/loader-json/src/lib.rs) sends the very first file alone (`if first || batch.len() == 64`).
2. **Per-worker first-batch early publish:** [`build::run`](../../../crates/core/src/ingestion/files/build.rs) spawns every worker with `publish_first = true`, causing [`worker`](../../../crates/core/src/ingestion/files/build.rs) to seal and publish its first discovery batch immediately (producing 1 segment of 1 record + `W - 1` segments of 64 records).
3. **Independent per-worker EOF tail flushes:** At channel EOF, both `build::run` and `build::run_paths` have every worker independently call `batch.publish(&p)`, flushing up to `W` under-full remainder segments (`1..segment_records - 1` records each) instead of coalescing them into full segments + a single remainder segment.
4. **Premature sealing around multi-record files:** In [`Staging::commit`](../../../crates/core/src/ingestion/files/build.rs), when a multi-record file (`count > 1`) would cross `segment_records` or spans multiple segments, `batch.publish(p)` seals the preceding partial `batch` and/or the file's leftover tail as separate under-full segments.

---

## 2. Requirements

1. **Uniform segment sizing invariant:**
   - Every sealed segment produced by a build (`FileCollection::build`, `FileCollection::start().finish()`, `JsonLoader::load`, `FileIndex::build_collection`, `FileCollection::compact`, and multi-file `run_paths` batches) must contain exactly `segment_records` records (default `4,096`), **except**:
     - Segments sealed early because they reached the configured `segment_bytes` byte budget.
     - **At most one** final remainder segment containing the leftover `< segment_records` records.
   - No 1-record or 64-record early-publish fragments.
2. **No backwards compatibility required:**
   - Waiting until a full `segment_records` segment is ready before publishing search hits during live builds is explicitly acceptable.
   - Do not add a compatibility flag or opt-in mode to preserve 1-record / 64-record early publication.
   - Update existing live-publication tests to expect full-segment publication semantics.
3. **Zero extra file I/O:**
   - Coalescing worker EOF tails must operate purely in memory on already-indexed worker data (never re-opening or re-reading source files from disk).
4. **Preserve correctness & catalog invariants:**
   - All `FileExtent` / `Placement` `(first, count, range_order)` invariants, multi-segment spanning files, duplicate record IDs, failed-file tracking, `path_order`, tombstones, and on-disk persistence (`seg_*.idx`, `manifest.bin`, `tombstones.bin`) remain exact.
   - Works across all configured backends (`FieldBackend::Flat` / `FieldBackend::BTree`, `FtsBackend::Packed` / `FtsBackend::BTree`) and custom `segment_records` / `segment_bytes` options.
   - Incremental deltas adding `K < segment_records` files naturally produce a single remainder delta segment of `K` records; deltas with `K >= segment_records` follow the same uniform-segment + at-most-one-remainder rule.

---

## 3. Proposed Design

### 3.1 Remove First-Batch Splitting & Early Publish
- **`crates/loader-json/src/lib.rs` (`JsonLoader::discover`):** Remove the `first` boolean and always batch up to 64 paths (with only the final discovery batch smaller if total files is not a multiple of 64).
- **`crates/core/src/ingestion/files/build.rs` (`build::run`, `run_paths`, `worker`):** Remove the `publish_first` parameter and the post-first-batch `batch.publish(&p)` flush. Workers only seal and publish during the main loop when a segment actually fills (`segment_records` or `segment_bytes`).

### 3.2 Coalesce Partial Worker Tails at EOF (In Memory)
- At channel EOF, instead of each worker independently calling `batch.publish(&p)` on its unsealed partial batch (`rows.len() < segment_records`), have each worker return its remaining unsealed tail `(rows, files, partial_segment_or_indexes)` to the coordinator (`build::run` / `run_paths`).
- The coordinator collects all non-empty worker tails and packs them in memory into full `segment_records`-sized segments (respecting `segment_bytes`) plus **at most one** final remainder segment, then publishes them in a single `Publisher::publish` call:
  - Because each worker's `(rows, files)` already preserves exact per-file row contiguity, concatenating tails and slicing at `segment_records` boundaries preserves `FileExtent` / `Placement` contiguity automatically (including files that span a coalesced segment boundary).
  - Merge `SegmentIndexes` (field dictionaries + FTS bigram channels) in memory by shifting each input slice's segment-local slot IDs by its target base offset within the output segment and rebuilding/merging the sorted field dictionaries (`FlatFieldStore` / `BTreeMap`) and FTS channels (`Packed` / `BTreeMap`) without touching disk.
  - Ensure `FieldSegment` flags (`scalar_order`, `has_implicit_array`, `has_terminal_array`) combine correctly across merged slices (`scalar_order` ANDed, array flags ORed).
  - Keep empty-file `FileExtent`s (`count == 0`) properly placed and published even when no rows remain.
- **Note on worker tail size / memory:** Consider whether larger worker-claim granularity or bounded tail merging is needed so peak memory stays reasonable on high core counts (e.g., 32 workers × up to 4,095 records). Verify memory and build time on Musenalm (148k files) and Amazon (1M files) if available.

### 3.3 Avoid Premature Partial Seals on Multi-Record Files (`Staging::commit`)
- Review `Staging::commit` in `crates/core/src/ingestion/files/build.rs`:
  - Currently, `if !self.parts.is_empty() || batch.rows.len() + count > self.segment_records as usize` flushes `batch` early, and `if spanning || !batch.segments.is_empty()` seals the tail of a spanning file immediately — creating under-full segments before and after multi-record files.
  - Instead, let records from multi-record files fill the open `batch` to `segment_records`, seal full segments seamlessly, and keep the remaining records in the open `batch` (holding the spanning file's completed `FileExtent` and sealed `segments` together until the segment containing the file's tail fills or EOF coalescing publishes it), so atomic per-file visibility is preserved without creating under-full segments.

### 3.4 Update & Add Tests
- **`crates/core/src/ingestion/files/publication.test.rs`:**
  - Update `metadata_then_search_while_an_earlier_file_and_discovery_are_blocked` and `fatal_duplicate_source_preserves_already_published_segment` (which previously relied on `publish_first = true` publishing a 1-record segment immediately) to either use `segment_records: Some(64)` with a full 64-record segment before blocking/duplicating, and continue verifying live file-metadata/failure notifications before segment seal.
- **New uniform-segment tests** (in `crates/core/src/ingestion/files/files.test.rs`, `publication.test.rs`, `persist.test.rs`, and `crates/loader-json/src/loader.test.rs`):
  - Single-worker and multi-worker (`max_workers = 1, 4, 8, 32`) builds with `N` files (exact multiples of `segment_records`, `segment_records + 1`, `3 * segment_records + 17`, `< segment_records`): assert `segments[..len-1]` all have `count == segment_records` and the final segment has `count == N % segment_records` (or `segment_records` when evenly divisible).
  - Verify the same invariant across `FieldBackend::Flat` / `BTree` and `FtsBackend::Packed` / `BTree`, multi-record files spanning segment boundaries, zero-record files, failed files mixed with valid files, `run_paths` (`refresh` / `compact`), and saved `seg_*.idx` files reopened via `open()`.
  - Verify full query equivalence (equality, range, FTS, sort, delivery, `record_id`, `metadata`, `resolve`) against single-worker reference builds.

---

## 4. Acceptance Criteria

1. For any build without `segment_bytes` early sealing, every segment except possibly the last has `record_count == segment_records`, and there is at most one segment with `record_count < segment_records`.
2. On `examples/musenalm` `contents` (133,948 files, default `segment_records = 4096`), saving produces **33 segments** (`32 × 4,096` + `1 × 2,876`) with zero 1-record or 64-record segments.
3. No source file is opened or read more than once during build + tail coalescing.
4. Workspace validation passes:
   - `cargo fmt --all --check`
   - `cargo clippy --workspace --all-targets --all-features -- -D warnings`
   - `cargo clippy -p obj-core --no-default-features -- -D warnings`
   - `cargo clippy -p obj-cli --no-default-features --all-targets -- -D warnings`
   - `cargo test --workspace --all-targets --all-features`
   - `cargo test --workspace --doc --all-features`
   - `cargo test -p obj-core --no-default-features`
   - `cargo test -p obj-cli --no-default-features --all-targets`
5. Benchmark comparison recorded (before vs. after) for cold build time, on-disk cache size & segment count, `open()` latency, and query latency on Musenalm.

## Implementation report

Completed on 2026-12-01 on `integration/uniform-segment-sizing`, based on `821f702262`. Implementation commit `329270a143` covers discovery, worker publication, dictionary repacking, compaction, and regression tests. All work for this implementation took place on the integration branch.

JSON discovery now sends ordinary batches of up to 64 paths. A worker publishes at a file boundary when its accumulated records reach a segment boundary. Otherwise it keeps the transaction private. After all workers finish, the coordinator coalesces their remaining indexed rows and complete file extents and publishes them together. It moves aligned indexes directly. Where boundaries move, it shifts field and FTS postings into the destination slots in memory. Destination segments and their independent dictionaries can be built in parallel. No source files are reopened for this work.

The file builder tracks the exact cost of each input row against the existing flat-field staging budget, including repeated occurrences. Compaction also packs the boundaries between reused, rebuilt disk, and rebuilt inline segments. When repacking existing sealed dictionaries it stages each distinct key/slot membership once. It preserves physical row order and translates tombstone masks into the new slots. Full segments outside the affected range retain their on-disk IDs where their file IDs are stable.

### Validation

The following commands passed in the integration worktree.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings
cargo clippy -p obj-cli --no-default-features --all-targets --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test --workspace --doc --all-features --locked --offline
cargo test -p obj-core --no-default-features --locked --offline
cargo test -p obj-cli --no-default-features --all-targets --locked --offline
```

Tests cover full, partial and exact-multiple builds with 1, 4, 8 and 32 configured workers, all field and FTS backend combinations, actual JSON discovery, and one loader invocation per source. They check logical ordering, FTS, field filtering, range queries, sorted delivery, lookup by path/range, byte budgets with repeated array keys, derived field flags, atomic publication of spanning files, empty and failed files, refresh, disk/inline compaction and reopening.

### Benchmarks

Both revisions used `cargo build --release --locked --offline -p obj-loader-json --example bench_musenalm_json --example bench_amazon_reviews` on a 32-CPU host. Musenalm medians are from six alternating paired runs after one warmup. Each full suite built all seven collections from source with the default limits. The OS file cache was warm. Reopening used fresh persisted caches produced by `bench_musenalm_json --save-cache DIR` and timed with `--open-cache DIR`. Peak RSS came from separate build-and-save processes.

| Musenalm measurement | Base | Implementation |
| --- | ---: | ---: |
| Collection build wall time | 346.1 ms | 388.7 ms |
| Whole 150-query pass | 1,170.6 ms | 1,079.5 ms |
| Open saved index | 79.9 ms | 81.1 ms |
| Whole query pass after open | 1,173.8 ms | 1,081.8 ms |
| Cache across seven collections | 65,012,094 bytes | 59,739,451 bytes |
| Segments across seven collections | 293 | 41 |
| Contents segments | 76 | 33 |
| Peak build-and-save RSS | 346,652 KiB | 361,056 KiB |

Direct inspection of every saved segment header confirmed that the 133,948 contents records occupy 32 segments of 4,096 and one final segment of 2,876. All seven collections have at most one remainder. Baseline counts fluctuate with worker scheduling. All 150 query totals and page sizes matched the baseline in every run. The same 147 totals match the historical prototype.

For the 1,000,000-file Amazon Reviews fixture, `bench_amazon_reviews --data-dir DIR --save-cache CACHE` produced 245 segments (244 × 4,096 + 576) against 288 at baseline. Cache size fell from 406,819,411 to 406,083,086 bytes. In one paired measurement, fresh build time increased from 2,163 to 2,297 ms and peak build-and-save RSS from 1,206,996 to 1,264,868 KiB.

The measured tradeoff was a 12.3% longer Musenalm build and a 4.2% higher peak RSS, with 8.1% less cache space and a 7.8% faster query suite. The median reopen time increased by 1.2 ms. Repacking requires transient output postings while the worker inputs are still live. The Amazon timing is a single sample. See the [benchmark data](../generated/uniform-segment-sizing.json) for individual timings, per-collection layouts and memory measurements.

No additional dependencies, persistence-format changes, or approved deviations were required. The integration worktree at `/home/simon/source/obj-integration-uniform-segment-sizing` is retained pending merge.
