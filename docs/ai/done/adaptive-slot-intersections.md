# Adaptive segment-local intersections for fields and text

Base the implementation on main at `15bf9e8ba2`, on the separate branch `integration/adaptive-slot-intersections`. Keep the same public API, logical slot numbering, ordering, index coverage and full Unicode bigram semantics.

## Representation and operations

1. Give field B-tree posting values and query working sets one segment-local set type. Store a single member inline, sparse memberships as increasing distinct slot IDs, and dense memberships as machine words. Use the actual occupied word span and the byte cost of storing the IDs to decide between sparse and dense. Bound allocation by membership for isolated high slot IDs. Keep cardinality available without rescanning.
2. Make set intersection reusable across field values, intermediate results, and immutable packed bigram columns. Probe bits for sparse/dense, walk ordered memberships for sparse/sparse, and AND words for dense/dense. Reduce sparse results back to the short form. Implement union and subtraction for Boolean operations, range probes, missing groups and ordered delivery. Preserve the immutable packed bigram arena and use its gap bytes directly. Maintain logical portable Roaring size in optional diagnostics.
3. Allow prepared text lookups to take the surviving segment-local slots. Start with the smaller useful input and return the restricted result to the normal executor. Preserve the documented unrestricted index hit counter in diagnostic execution. For file-backed queries pass prior necessary conditions into later FTS terms within positive conjunctions. Scope restrictions conservatively around OR and NOT so conditional evidence cannot suppress an alternative match. Keep exact-versus-possible evidence and verification of false positives.
4. Use the existing field dictionary interface and ordered cursors so equality, ranges, negation, ascending/descending order and pagination continue to work. Published segments remain immutable. Loader IDs, file catalog, storage formats on disk, and ingestion scheduling are outside this task.

## Validation and decision

- Compare sparse, singleton and dense combinations for AND, OR and difference against an independent set oracle. Exercise duplicate and out-of-order insertion, slot zero, word boundaries, sparse high IDs, the highest supported slot, representation changes, empty results and iteration order. Compare unrestricted and restricted FTS results, including missing grams and a sparse two-slot field input.
- Exercise both resident and file-backed queries, mixed predicates in both orders, nested Boolean expressions, diagnostics and scan fallbacks. Run formatting, workspace Clippy, all workspace and doc tests, and core without default features.
- Benchmark both release revisions on the M5 using the same warm fixture and one warm-up then at least three interleaved samples for key comparisons. Cover sparse/sparse, mixed and dense/dense intersections separately, including representative field-plus-text queries. Compare the existing Musenalm resident and 150-query file workloads, and Amazon Reviews with both field-only and FTS probes. Check candidates before verification, exact hits, page sizes and ordering. Measure build time and retained heap, including field storage.
- Report raw samples, medians and direction of regressions as well as improvements. Investigate repeatable slow paths. Keep the experiment on its branch for review.

## Implementation report

Completed 2026-11-30 on `integration/adaptive-slot-intersections`, based on main at `15bf9e8ba2`. Implementation `2d1bdca551`, insertion threshold fix `996b86d632`, and focused benchmark `6eca73e030` (`bench_slot_intersections`). The integration worktree remains at `/Users/simon/source/obj-integration-adaptive-slot-intersections` for review.

Field B-tree entries and temporary query results use inline singletons, sorted 32-bit IDs or dense words. A full 4,096-slot word mask holds 64 words (512 bytes). Sparse lists merge with ordered gaps or probe individual bits. Dense inputs AND machine words. Range unions, negation, sort cursors and residual verification use the same segment-local set. Dense columns in the sealed Unicode bigram index retain the existing layout. Optional inventory collection reconstructs the portable Roaring size.

For resident queries, text lookup can start with an incoming field result. Diagnostic execution requests full postings to preserve the meaning of the index-hit counter. For file-backed queries, prior conditions narrow later text lookups inside positive conjunctions. The original Boolean evidence model handles expressions containing OR or NOT. Term order still matters for the amount of work.

### Validation

All 102 workspace tests and five documentation tests passed with all features. Core also passed 78 tests and three documentation tests with default features disabled. Formatting and Clippy with warnings denied passed. Tests cover the three pairings of set representations, high and duplicate slot IDs, mixed Boolean evidence, Unicode text, and dense-to-sparse transitions. A density-boundary regression test appends one ID every 32 slots. The initial implementation repeatedly converted this posting on word boundaries. The final insertion path allows up to twice the ID-list payload before demoting a growing word mask. On a serial full resident build this reduced observed dense-to-sparse insertion conversions from 689 to 445.

### Benchmarks

Release measurements used the Apple M5 on AC power, macOS 27.2.1, and rustc 1.100.0. Both revisions used the same canonical fixtures and schemas. File measurements used ten workers. Key comparisons include one warm-up per binary followed by three alternating pairs. Each resident quick/full command took several internal samples and ran once per revision. A second resident driver compared field-only, text-only and combined build costs over three alternating measured processes, each with three build repetitions per configuration. [Recorded samples](../generated/adaptive-slot-intersections/samples.json)

#### Query intersections

The focused example builds 32,768 resident records in eight 4,096-slot segments and counts every match. A sparse field selects two slots per segment. Medians below are microseconds per complete query. Each measured process repeats ordinary cases 500 times and the two expensive verification cases 20 times.

| Focused case (µs) | Main | Adaptive | Change |
|---|---:|---:|---:|
| sparse/sparse | 1.019 | 1.075 | +5.6% |
| sparse/dense | 3.088 | 0.903 | -70.8% |
| dense/sparse | 7.844 | 1.100 | -86.0% |
| dense/dense | 18.476 | 1.330 | -92.8% |
| sparse then dense text | 86.202 | 3.193 | -96.3% |
| sparse then selective text | 18.904 | 2.381 | -87.4% |
| dense text then sparse | 1,569.938 | 1,411.367 | -10.1% |
| dense then selective text | 103.362 | 96.302 | -6.8% |
| field OR and subtraction | 1,064.166 | 2.548 | -99.8% |

#### Fixture performance

| Elapsed time (ms) | Main | Adaptive | Change |
|---|---:|---:|---:|
| Musenalm 150-query pass | 25,718.64 | 25,755.62 | +0.1% |
| Musenalm loader build (summed collection time) | 1,740.10 | 1,693.14 | -2.7% |
| Amazon loader build | 25,755.70 | 24,980.30 | -3.0% |
| quick resident parallel build | 9.99 | 11.11 | +11.3% |
| quick resident one-worker build | 10.03 | 11.24 | +12.1% |
| full resident parallel build | 164.80 | 188.80 | +14.6% |
| full resident one-worker build | 480.72 | 521.01 | +8.4% |

Isolated resident build medians (ms) on the full Musenalm fixture. Each timing ends while the newly built collections are still live.

| Configuration | Main | Adaptive | Change |
|---|---:|---:|---:|
| fields-serial | 74.44 | 74.22 | -0.3% |
| fields-parallel | 22.37 | 22.40 | +0.1% |
| text-serial | 457.05 | 470.10 | +2.9% |
| text-parallel | 162.66 | 175.17 | +7.7% |
| combined-serial | 540.16 | 548.06 | +1.5% |
| combined-parallel | 174.40 | 175.85 | +0.8% |

Amazon query medians below include candidate verification, delivery and exact counting. The field-only query can obtain exact matches without a loader verification call.

| Query | Verified candidates | Exact hits | Main ms | Adaptive ms | Change |
|---|---:|---:|---:|---:|---:|
| `battery` | 54,968 | 13,019 | 1,263.401 | 1,264.843 | +0.1% |
| `battery life` | 9,777 | 2,595 | 97.857 | 98.932 | +1.1% |
| `great` | 350,785 | 214,502 | 8,419.560 | 8,124.456 | -3.5% |
| `headphones` | 16,874 | 13,512 | 423.885 | 448.533 | +5.8% |
| `ø` | 100 | 71 | 2.957 | 3.037 | +2.7% |
| `__objekte_missing_7c9f31__` | 0 | 0 | 0.124 | 0.136 | +9.5% |
| `rating = 1 then battery` | 3,933 | 1,220 | 109.400 | 112.142 | +2.5% |
| `rating = 1` | 0 | 65,557 | 13.930 | 14.131 | +1.4% |
| `helpful_vote = 127 then battery` | 5 | 0 | 1.599 | 0.904 | -43.5% |
| `battery then helpful_vote = 127` | 5 | 0 | 0.959 | 0.800 | -16.6% |

#### Memory after completion

| MiB | Main | Adaptive | Change |
|---|---:|---:|---:|
| Musenalm field indexes | 65.81 | 30.34 | -53.9% |
| Musenalm full-text indexes | 37.53 | 37.54 | +0.0% |
| Musenalm all retained collection heap | 173.18 | 137.58 | -20.6% |
| Musenalm current process RSS | 234.72 | 202.83 | -13.6% |
| Musenalm peak process RSS | 234.81 | 202.94 | -13.6% |
| Amazon field indexes | 9.02 | 3.08 | -65.8% |
| Amazon full-text indexes | 210.80 | 210.82 | +0.0% |
| Amazon all retained collection heap | 691.58 | 685.66 | -0.9% |
| Amazon current process RSS | 838.88 | 835.66 | -0.4% |
| Amazon peak process RSS | 839.00 | 835.83 | -0.4% |

Field and text heap were measured by releasing both the logical and per-segment owners with the catalog still alive and taking all-zone allocator deltas. Current RSS was sampled at completion. Peak RSS covers the entire diagnostic process.

#### Parity and individual regressions

All 150 Musenalm queries matched on exact totals, emitted page sizes and 2,290,769 candidate verifications. The ten Amazon probes also matched. Separate path/range traces had identical SHA-256 digests across revisions for verification candidates and ordered output hits on both fixtures. The preexisting discrepancies with prototype counts for Q020 and Q027 occurred on both revisions. Resident quick/full ordered identities, pages and complete logical inventories also matched.

The table lists the largest upward differences in median Musenalm query latency by elapsed milliseconds. Per-run values for all 150 queries are in the samples file.

| Query (ms) | Main | Adaptive | Change |
|---|---:|---:|---:|
| Q097 | 1,268.81 | 1,321.03 | +4.1% |
| Q118 | 1,269.24 | 1,320.14 | +4.0% |
| Q098 | 1,272.38 | 1,321.42 | +3.9% |
| Q116 | 1,286.25 | 1,330.23 | +3.4% |
| Q120 | 1,270.29 | 1,311.60 | +3.3% |

### What changed in practice

- Selectivity matters. On the million-file Amazon fixture, putting `helpful_vote = 127` before `battery` reduced median latency from 1.60 to 0.90 ms. Both revisions submitted five candidate records for verification and returned zero matches. With the broader `rating = 1` filter, both verified 3,933 candidates and median latency rose from 109 to 112 ms. The time saving occurred with the same verification workload.
- Performance also improved on a real resident field-range query. Musenalm’s `numbering > 1 && numbering < 2` fell from 18.71 to 0.49 ms. The same run’s cross-collection Goethe search rose from 6.00 to 6.77 ms. On file-backed Amazon, `headphones` rose from 424 to 449 ms while `great` fell from 8.42 to 8.12 seconds. Three process pairs are sufficient to report these observations, but small changes in a file-heavy query are difficult to attribute.
- The standard full resident parallel build took 165 ms on main and 189 ms on the branch. Isolating and repeating the build in fresh processes narrowed the difference to 174 versus 176 ms for fields plus text, and 22.37 versus 22.40 ms for fields alone. The text-only control was also slower on the branch. The size of the build regression depends on the harness, and the controls do not isolate it to field insertion.
- Field heap fell 54% on Musenalm and 66% on Amazon. The full collection retained 35.6 MiB less on Musenalm and 5.9 MiB less on Amazon. The difference in collection-wide savings reflects how much of each fixture's memory the field indexes occupied originally.
- Sparse/sparse intersections alone rose from 1.019 to 1.075 µs in the focused benchmark. The largest speedups came from mixed field/text, dense field intersection, and union/subtraction. The complete file-backed Musenalm pass differed by 0.1% across the two medians, despite larger changes on individual queries.

### Commands

```sh
cargo fmt --all --check
cargo clippy --workspace --all-features --all-targets --locked --offline -- -D warnings
cargo test --workspace --all-features --all-targets --locked --offline
cargo test --workspace --all-features --doc --locked --offline
cargo test -p obj-core --no-default-features --locked --offline
cargo run --release -p obj-core --example bench_slot_intersections
cargo run --release -p obj-core --example bench_musenalm -- quick
cargo run --release -p obj-core --example bench_musenalm -- full
cargo run --release -p obj-loader-json --example bench_musenalm_json
```

For the baseline focused benchmark, use the same example source at the main revision. The live-heap probe follows the method in the [packed-bigram benchmark](pack-bigram-postings.md). The Amazon Reviews fixture contained one million files, with field indexes on `rating` and `helpful_vote` and automatic full-text indexing enabled. Temporary Amazon, heap and identity-tracing drivers, raw output, and isolated build measurements are in `target/compare/` in the integration worktree.

### Lines of code at merge

Compared the pre-merge main revision `15bf9e8ba2` with the tested branch revision `6f7a306801`. Both workspace crates are included.

| Rust source | Before | After | Added | Removed | Net |
|---|---:|---:|---:|---:|---:|
| Production libraries | 6,903 | 7,205 | 406 | 104 | +302 |
| Examples and benchmarks | 2,366 | 2,494 | 128 | 0 | +128 |
| Total | 9,269 | 9,699 | 534 | 104 | +430 |

Counted physical lines containing Rust code. The count excludes blank lines, comments, test files and inline test-only declarations or statements. A line containing code and a comment counts once. A Rust syntax-tree pass removed the excluded syntax from both Git trees before a per-file line comparison. All 128 added example lines belong to the new intersection benchmark.

The local archive for the raw comparison runs and validation logs after merge is `target/adaptive-slot-intersections-archive/` in the main checkout.
