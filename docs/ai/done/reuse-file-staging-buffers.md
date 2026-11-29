# Reuse file-staging buffers across files

On main at `4437a2c2b0`, each worker reuses its file-read buffer. Move the staging vector currently created inside each call to parse into the worker. For a million one-record files the target is one initial capacity growth per active worker.

## Change

- Give each worker one private staging object holding the existing private segment builder, the vector of pending records, and the vector of sealed segment pieces. Start the vectors empty and grow them on demand.
- On success, drain pending records into the output batch and append the sealed pieces. Preserve both worker vector capacities.
- On a recoverable parse or validation failure, clear both vectors before processing another file. Drop rejected records, strings, and private segments. Fatal errors and cancellation drop the worker and its staging object.
- Preserve file-atomic publication and the public API. Published segments own their catalog rows and indexes. Individual JSON values, field projections and text strings retain their existing allocation behavior.

## Verification

- In a test build, count staging-tail capacity growth across consecutive one-record files on one worker. Expect one growth on the first file and zero on subsequent files.
- On one worker, process a valid file, a file that fails after emitting 8,193 records, an empty file, and another valid file in that order. Check that both valid files are searchable, the empty file reports zero records, and the failed file contributes no normal records or ID matches.
- Run workspace tests, documentation tests, formatting and Clippy, including existing coverage for live snapshots, duplicate IDs and files spanning segment boundaries.

## Measurement

Use an integration/reuse-file-staging-buffers worktree. Compare release binaries on the M5 against the branch point, using Musenalm's 148,486 records and Amazon's million files. Use ten workers, identical settings, one warm-up per revision per fixture, and four alternating measured pairs per fixture. Record median build wall time, peak RSS and final record counts. Acceptance requires verified allocation reuse and correct publication and rollback. Report measured time and memory independently.

## Implementation report

Completed on 2026-11-30. Base main commit `4437a2c2b0`, implementation `8798bd7f48`, branch `integration/reuse-file-staging-buffers`. The integration worktree at `/Users/simon/source/obj-integration-reuse-file-staging-buffers` is retained for review.

Each worker now creates its private segment builder, pending-row vector and sealed-pieces vector together. Commit drains the pending rows and transfers sealed pieces into the output batch. A recoverable error clears both vectors before failed-file indexing. The retained capacity lasts until that worker exits. A worker that handled a large multi-record file can retain more spare capacity than one that saw only single-record inputs.

A test-only probe compared the actual pending-row capacity before and after each emission. Across 32 one-record files processed by a single worker, exactly one growth occurred, on the first file. A second test used a single worker to process a successful file, a rejected file, an empty file and a final successful file, in order. It verified normal search results, ID lookups and file outcomes for both a late schema rejection after 8,193 records and a duplicate-range validation failure.

All 96 workspace tests and five documentation tests passed locally. Formatting and Clippy with warnings denied passed.

```sh
cargo test --workspace --all-features --all-targets --locked --offline
cargo test --workspace --all-features --doc --locked --offline
cargo fmt --all --check
cargo clippy --workspace --all-features --all-targets --locked --offline -- -D warnings
```

### M5 benchmark

Measurements used an Apple M5 on AC power, macOS 27.2.1, and rustc 1.100.0. Both release binaries used the existing live-publication profile driver, ten permitted workers, the same canonical fixture paths and the same schemas. The driver measures elapsed time through build completion. Peak RSS comes from the entire process, including catalog probes. Each revision received one warm-up per fixture, followed by four measured pairs with alternating order. All ten runs per fixture checked every sampled lookup in both directions.

| Fixture | Records per run | Median wall, main | Median wall, reuse | Wall change | Median peak RSS, main | Median peak RSS, reuse |
|---|---:|---:|---:|---:|---:|---:|
| Musenalm | 148,486 | 1.327 s | 1.332 s | +0.4% | 471.7 MiB | 464.8 MiB |
| Amazon reviews | 1,000,000 | 18.700 s | 18.764 s | +0.3% | 1,810.0 MiB | 1,805.6 MiB |

Both fixtures built faster with reuse in two pairs and slower in two. The allocation reduction was verified directly. These timings show no consistent end-to-end speedup.

| Fixture | Pair | Main seconds | Reuse seconds | Main peak MiB | Reuse peak MiB |
|---|---:|---:|---:|---:|---:|
| Musenalm | 1 | 1.313 | 1.328 | 476.1 | 463.4 |
| Musenalm | 2 | 1.353 | 1.336 | 470.2 | 466.0 |
| Musenalm | 3 | 1.310 | 1.342 | 471.7 | 463.6 |
| Musenalm | 4 | 1.342 | 1.295 | 471.7 | 469.4 |
| Amazon reviews | 1 | 18.536 | 18.725 | 1810.0 | 1715.4 |
| Amazon reviews | 2 | 18.718 | 18.545 | 1809.9 | 1810.9 |
| Amazon reviews | 3 | 18.682 | 18.803 | 1806.2 | 1805.3 |
| Amazon reviews | 4 | 20.049 | 19.483 | 1810.8 | 1805.9 |

To reproduce, use the existing [profile driver and comparison script](../generated/live-file-publication/compare.sh). In a temporary copy of the script, change the baseline revision to `4437a2c2b0` and the baseline flags to `--cfg live`. Set `OBJ_PROFILE_REV=8798bd7f48` and run it from the integration worktree with the original examples directory as its argument.

### Memory after build completion

On the same M5, release builds at `4437a2c2b0` (main) and `27250e7246` (reuse) used the same canonical input paths, schemas and ten-worker limit as the build-time comparison. Each fixture had one warm-up per revision and three measured pairs in alternating order. Each process verified the expected record count and zero failed files. All seven Musenalm collections stayed alive together.

All values are medians in MiB. Current RSS was sampled with the Tokio runtime alive immediately after the last build session returned its finished collection, before any queries. The retained heap is the allocator space owned by the completed collections.

| Fixture | Revision | Current RSS | Retained heap | All search indexes | Whole-record full text | Field indexes | Catalogs and other collection data |
|---|---|---:|---:|---:|---:|---:|---:|
| Musenalm | main | 470.1 | 385.2 | 315.4 | 249.6 | 65.8 | 69.8 |
| Musenalm | reuse | 467.9 | 384.8 | 315.0 | 249.2 | 65.8 | 69.8 |
| Amazon reviews | main | 1,808.2 | 1,659.2 | 1,187.5 | 1,178.4 | 9.0 | 471.8 |
| Amazon reviews | reuse | 1,807.9 | 1,659.4 | 1,187.6 | 1,178.6 | 9.0 | 471.8 |

RSS comes from the Mach task’s current `resident_size`. For allocation attribution, a temporary diagnostic build shut down the runtime, released the collection-wide and segment-local references to the full-text dictionaries, then released the field indexes, and finally dropped the remaining collections. It sampled `malloc_zone_statistics(NULL).size_in_use` across all malloc zones at each step. Every catalog still contained its original record count after releasing both index types. The last column includes catalog rows, file paths and metadata, ID and path maps, ordering tables, and other collection overhead. Values include allocator size-class rounding. Separately rounded medians can differ slightly from their sum.

In one additional reuse run on Musenalm, current RSS measured 467.3 MiB at completion and 467.3 MiB after ten seconds idle with all collections and the runtime alive.
In one additional reuse run on Amazon reviews, current RSS measured 1,817.2 MiB at completion and 1,817.1 MiB after ten seconds idle with all collections and the runtime alive.
