# Pack whole-record bigram postings and keep every pair

Pending implementation. The baseline is `main` at `d9e4610ff5`, including worker-owned file staging. When this task is picked up, use `integration/pack-bigram-postings` based on the then-current main. Verify the branch tip before reusing it. Deliver the packing change separately from ingestion scheduling and catalog work.

## Objective and evidence

Reduce the live heap owned by sealed whole-record full-text (FTS) indexes. For the same segment records, a query must produce exactly the same candidate slots before verification. Exact results alone would miss a regression that makes the JSON loader reopen thousands of extra files.

| M5 fixture | Records | Current FTS retained heap | Estimated packed postings and directory, all pairs |
|---|---:|---:|---:|
| Musenalm, all seven collections | 148,486 | 249.2 MiB | 32.9 MiB |
| Amazon Reviews | 1,000,000 | 1,178.6 MiB | 198.9 MiB |

The current column comes from releasing the FTS allocations of live collections. The estimate counted the shorter of the two encodings below for each actual posting and budgeted eight directory bytes per stored key. Allocator rounding, segment headers, and any extra capacity in the eventual implementation affect the result. These figures are comparison targets. Acceptance uses measured heap. [Baseline and measurement method](../done/reuse-file-staging-buffers.md#memory-after-build-completion)

FFF packs dense columns as bitsets and sparse columns as unsigned LEB128 gaps. Adopt that encoding choice. Preserve all our adjacent and skip-one pairs, including very common pairs, rare pairs, and pairs containing non-ASCII bytes. FFF also applies frequency and printable-byte restrictions for its file grep workload. Our unit of membership is a record slot, including when several records come from one file. The preceding Amazon probe found that frequency pruning could take the query `ø` from 100 candidate records to over 600,000. [FFF packing implementation, pinned revision](https://github.com/dmtrKovalenko/fff/blob/eb584015bb6bb77a3f93e84520a8e47379ab8435/crates/fff-core/src/index/bigram_filter.rs#L454-L605)

## What changes in the current code

| Code | Responsibility in this task |
|---|---|
| `crates/core/src/storage/bigram.rs` | Keep span folding, pair extraction and the worker's accumulation of 64 slots at a time. Change how a channel seals postings and how a sealed segment intersects query columns. |
| `crates/core/src/storage/mod.rs` and `storage/index_backend.rs` | Separate mutable accumulation from immutable packed lookup where the current `GramDictionary` assumes both. Keep the existing `Slots` result accepted by the executor. Field dictionaries still use Roaring. |
| `storage/build.rs`, `storage/projection.rs`, and `ingestion/files/build.rs` | Check both resident indexing and the staged file path reach the same sealer. Publish completed packed storage through the existing segment ownership and file commit path. |
| `storage/text.rs`, `diagnostics.rs`, and query execution | Preserve logical inventory, term preparation, candidate verification, and existing query diagnostics. Keep the new physical memory measurement distinct from the public logical payload metric. |

The first storage backend deliberately used ordered maps and Roaring posting sets for both fields and text. It made intersection and diagnostics easy to share. The executor only needs the resulting segment-local slot set. It does not require each individual bigram posting to be stored as Roaring. [Original storage decision](../done/json-index-v1.md)

## 1. Lay out a sealed segment

- Use separate directories for adjacent and skip-one pairs. Store sorted, unique `u16` keys and a compact directory of column offsets and encoding tags. Keep dense words and sparse bytes in contiguous owned storage. Directory lookup must distinguish an absent key from a stored key with slot zero. Zero, `0xffff`, and every intervening pair are valid keys.
- Dense cost is `8 * ceil(segment_record_count / 64)` bytes. Bit `slot % 64` in word `slot / 64` represents membership. Zero all unused bits in the last word. Base the cost on the actual segment length, including short and partially filled segments.
- The sparse column encodes increasing slot IDs as unsigned LEB128. The first gap is relative to zero. Subsequent gaps are relative to the previous member and strictly positive. For example, in a 4,096-record segment, slots `[0, 130, 4095]` produce gaps `[0, 130, 3965]` and use five payload bytes. A dense column for that segment uses 512 bytes.
- Choose sparse only when its encoded byte length is strictly smaller. Break ties in favor of dense. Population gives a cheap lower bound of one byte per sparse member. When that already reaches dense cost, write dense directly. Avoid allocating both complete encodings to decide.
- Store each observed pair and its memberships exactly once per channel and segment. Keep payloads immutable and share them through the existing segment references. Avoid a separate heap allocation per pair and a 65,536-entry directory in each short segment.
- Specify offset units and bounds in the code. If using narrow or tagged offsets, prove the maximum for every supported segment size or use a wider checked representation. Keep dense reads aligned or use safe byte decoding. Check arithmetic before narrowing. The last column and an empty directory must be addressable without a sentinel that consumes a valid key.

## 2. Pack during finalization and retain worker scratch

1. Keep the existing fold and pair walker. Each decoded string or number span starts a new walker. Repeated pairs within a record set one bit. Adjacent and skip-one membership remain independent.
2. In the ordinary path, flush the partial final word, sort pending blocks by pair and starting slot, group them, and write packed columns from those groups. Dense columns can consume the existing 64-bit words directly. Sparse columns enumerate the set bits in ascending slot order. This avoids first building a full Roaring dictionary and then copying it to packed storage for every segment.
3. Handle the existing `BLOCKS_MAX` spill explicitly. Keep each flushed batch bounded. A low-complexity first implementation may retain the existing mutable posting accumulator for spilled batches, then merge the final partial batch and pack one complete key at a time. Test a key present in every spill and a key introduced only in the last batch. Choose the encoding from the complete segment membership.
4. Reuse the worker's fixed word tables, touched lists, block buffers, and any temporary encoder scratch on the next segment. Transfer only final directories and payloads to the sealed owner. Prevent a large temporary buffer or a second Roaring copy from following each published segment.
5. Exercise the resident build and both file staging paths, including private segments sealed before the file parser returns. A failed file must release its private packed data. Publication continues to commit successful catalog rows and indexes together. Older published snapshots keep their original bytes and remain queryable.

## 3. Query and combine with other indexes

1. Preserve query folding, query-key deduplication and the current one-folded-byte scan fallback. Prepare the keys once per term. Resolve them separately inside each segment. Any required key missing from a fully covered segment yields an empty candidate set immediately.
2. Intersect the columns directly. Dense/dense intersections can AND machine words. A sparse decoder advances through increasing slot IDs and intersects the current result without building a Roaring bitmap for every input column. Start with a selective column when cheaply identifiable and terminate when the intersection is empty. Keep scratch local to the query execution so concurrent readers share only immutable bytes.
3. Convert the surviving segment-local slots once at the backend boundary, using the existing `Slots` contract. Combine them with field postings, caller-order filters, sorting, and paging through the existing executor. Measure the one-column and rare-query paths as well as long mixed queries. If conversion dominates, optimize that boundary before expanding the scope to field storage.
4. Keep exact literal verification for surviving candidates. Preserve scan handling for disabled FTS and uncovered segments, version checks when reopening a source, query cancellation and error propagation. The failed-file search index is a separate path with different ownership and semantics.

## 4. Preserve diagnostics while measuring the new layout

- Preserve distinct keys across the logical index and posting membership counts across segments. The existing `IndexInventory.payload_bytes` contract counts logical key bytes and portable serialized Roaring bytes. Maintain that definition for existing callers. It is acceptable to reconstruct one posting at a time during optional inventory collection, which is outside ordinary build and query timing. Check diagnostic results against the old representation on identical segment boundaries.
- For the benchmark, separately count dense and sparse columns, dense word bytes, sparse gap bytes, directory bytes, and allocated capacity or padding. Report their sum alongside the independently measured retained FTS heap. Reconcile any material gap between the two. Keep benchmark-only counters out of the normal hot path.
- Measure scratch and peak RSS separately from long-lived index ownership. Hold finished collections alive and sample current RSS immediately after completion. For retained heap, release both the collection-wide and the segment-local FTS owners and measure the allocator delta. Verify the catalogs still contain all records afterward.

## 5. Correctness tests

| Layer | Required cases and assertions |
|---|---|
| Encoding | Empty and single-record segments, slot zero, the last valid slot, partial words, 63/64/65 and 127/128/129 slots, gaps crossing LEB128 byte boundaries, sparse/dense ties, all slots occupied, and one rare pair in a long segment. Decode and compare every member with an independent sorted-set oracle. |
| Builder | Exercise repeated values, disjoint spans, adjacent versus skip-one keys, all key values in the existing stress case, more than one spill, an empty segment after a populated one, and several successive segments on the same worker. Assert every observed key and posting equals the oracle. |
| Candidate intersection | Single key, missing first or later key, repeated key, disjoint columns, overlapping sparse/sparse, dense/dense and mixed columns. Include deterministic generated records and queries. Compare candidate sets before verification against independent set intersections, including empty intersections and tail bits. |
| Text semantics | ASCII and mixed Unicode, case-fold expansions, combining marks, multibyte one-character queries, control bytes, one-folded-byte queries, and a candidate whose grams occur across different spans. Check candidate parity and final literal verification separately. |
| Execution | Resident and file-backed collections, FTS on/off, field plus FTS in both term orders, short last segments, partial coverage, sorted and paginated results, duplicate loader IDs, and multiple records per file. Compare ordered identities and source ranges as well as totals. |
| Publication and failures | Pin a snapshot while later segments publish. Exercise late parse/schema failure after private segments were sealed, empty files, cancellation, and failure search. Assert that failed rows never appear in regular FTS, previously visible results remain usable, and the next valid file has no inherited bits. Reuse existing integration tests wherever they already assert these properties. |

Keep the alternate dictionary/backend tests meaningful. Use the existing Unicode window oracle and the bounded-batch stress test as starting points. A test that uses the production encoder to generate its own expected memberships cannot establish parity.

## 6. Benchmark and decide

1. Build release baseline and candidate from recorded commits with identical compiler flags, canonical fixture paths, schemas, power settings, and worker counts. Use ten workers on the M5. Warm each fixture and binary once, then run at least three alternating pairs in fresh processes. Record individual samples and medians. Use separate uninstrumented runs for wall time.
2. Run the existing Musenalm resident quick/full benchmarks and the JSON loader's build-only and full 150-query workloads. Compare build wall time, segment finalization, first published searchable segment, total query wall time, and the slowest individual changes. Compare each query's candidate verification count, hits, and emitted page. Record existing prototype discrepancies separately from a change relative to main.
3. Run Amazon Reviews with its million source files, fields `rating` and `helpful_vote`, and whole-record FTS. Keep all seven Musenalm collections alive together in their separate measurement. Report retained FTS heap, total retained collection heap, completion RSS, and peak RSS for both fixtures.
4. Exercise Amazon probes `battery`, `battery life`, `great`, `headphones`, `ø`, and `__objekte_missing_7c9f31__`. Include a query combined with a selective field. Record candidate counts, exact hits, and elapsed time on both revisions. As historical checks, the all-pair probe gave 9,777 candidates for `battery life` and 100 for `ø`. Compare against a fresh baseline on the same fixture. Where parallel builds change physical segment placement, compare candidates by source path and record range rather than by raw segment ID.
5. Validate with the repository commands below. Also run one- and multi-worker parity tests and the core-only configuration without default features. Investigate repeatable build or query regressions with the isolated encoding, intersection, verification and finalization measurements before deciding whether the tradeoff is acceptable.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-features --all-targets --locked --offline -- -D warnings
cargo test --workspace --all-features --all-targets --locked --offline
cargo test --workspace --all-features --doc --locked --offline
cargo test -p obj-core --no-default-features --locked --offline
cargo run --release --locked --offline -p obj-core --example bench_musenalm -- quick
cargo run --release --locked --offline -p obj-core --example bench_musenalm -- full
cargo run --release --locked --offline -p obj-loader-json --example bench_musenalm_json -- --build-only
cargo run --release --locked --offline -p obj-loader-json --example bench_musenalm_json
```

## Completion criteria

- Every observed pair and slot survives sealing. Candidate sets, verified hits, ordering, publication behavior, rollback, and existing inventory semantics pass parity checks.
- Independently measured retained FTS heap falls materially on both fixtures. Compare it with the estimates above and account for directory, payload, and allocation overhead. Include build peaks and query timings so a memory gain cannot hide work transferred to file verification or peak construction.
- Record results, commands, commits, fixture counts, and any remaining tradeoffs in the completion report. Keep the change on its integration branch for review.

## Implementation report

Completed on the Apple M5 on 2026-11-30, based on `main` at `d9e4610ff5`. Implementation `ca4173a625`, test cleanup `60bcc17079`, branch `integration/pack-bigram-postings`. The integration worktree is `/Users/simon/source/obj-integration-pack-bigram-postings`.

Each sealed segment keeps a sorted key array, native-width end offsets and one compact byte arena per channel. The actual segment length determines the dense column length. A shorter column contains unsigned slot gaps, so the length also encodes the representation. Both channels retain every observed pair. Ordinary segments pack directly from sorted worker word blocks. Overflow batches use the existing mutable dictionary and pack each merged key once. Worker scratch stays reusable.

Queries seed sparse intersections from the shortest encoded list, merge other sparse lists and test dense membership directly. All-dense queries intersect machine words. The backend returns one Roaring slot set to the query engine. Optional diagnostic traversal decodes one column at a time to preserve the portable Roaring inventory metric.

### Verification

All 98 workspace tests and five documentation tests passed. Core without default features passed 75 tests and three documentation tests. Formatting and workspace Clippy with warnings denied passed. The encoding tests include both tie paths, high slots near the `u32` limit, successive spills, and a pair that first appears in the final batch. Generated record sets and independent set intersections check candidates before verification. Existing file-atomic publication, rollback, snapshot and loader tests passed.

### M5 results

Release builds used rustc 1.100.0 on macOS 27.2.1, arm64, on AC power. The JSON loaders used ten workers and the same canonical fixture paths for both revisions. Each paired fixture measurement used one warm-up per revision and three alternating measured pairs in fresh processes. The resident quick/full command and the extra Amazon first-segment observation ran once per revision. The resident command takes multiple build and query samples internally. [Individual measurements](../generated/pack-bigram-postings/samples.json)

| Median | Main | Packed | Change |
|---|---:|---:|---:|
| Musenalm retained FTS (MiB) | 249.35 | 37.47 | -85.0% |
| Musenalm total collection heap (MiB) | 384.93 | 173.06 | -55.0% |
| Musenalm current RSS at completion (MiB) | 467.84 | 234.44 | -49.9% |
| Musenalm peak process RSS (MiB) | 467.88 | 234.52 | -49.9% |
| Amazon retained FTS (MiB) | 1,178.52 | 210.80 | -82.1% |
| Amazon total collection heap (MiB) | 1,659.31 | 691.59 | -58.3% |
| Amazon current RSS at completion (MiB) | 1,674.45 | 842.06 | -49.7% |
| Amazon peak process RSS (MiB) | 1,736.20 | 842.20 | -51.5% |

For retained memory, the probe sampled all malloc zones before and after dropping both owners of the bigram dictionaries. It verified the catalogs remained populated and checked record counts and zero failed files. RSS came from Mach at completion, and the peak from Darwin `time -l` across the probe process. RSS varied more widely than live allocation size on Amazon.

| Packed layout | Musenalm | Amazon |
|---|---:|---:|
| Dense columns | 110,842 | 198,871 |
| Sparse columns | 398,258 | 1,267,116 |
| Dense payload, MiB | 13.91 | 91.35 |
| Sparse payload, MiB | 15.11 | 96.33 |
| Directories, MiB | 4.86 | 13.98 |
| Unused vector capacity, bytes | 0 | 0 |

The directory uses ten bytes per key on arm64 (two for the key and eight for the offset). The planning estimate budgeted eight. The allocator measurements also include rounded allocation sizes, segment owners and collection-wide index structures.

| Wall time, milliseconds | Main | Packed | Change |
|---|---:|---:|---:|
| Musenalm build through finish | 1,939.99 | 1,763.04 | -9.1% |
| Musenalm first searchable segment | 0.99 | 0.92 | -6.7% |
| Musenalm loader build-only, summed collection times | 2,183.32 | 2,403.77 | +10.1% |
| Musenalm loader build-only, isolated repeat | 1,963.73 | 1,898.85 | -3.3% |
| Musenalm 150-query pass | 25,667.31 | 25,587.37 | -0.3% |
| Amazon build through finish | 24,284.76 | 23,618.56 | -2.7% |
| Amazon first searchable segment (single observation) | 1.96 | 1.41 | -28.0% |
| resident-quick one-worker build | 13.45 | 9.01 | -33.0% |
| resident-quick parallel build | 13.63 | 8.83 | -35.2% |
| resident-quick summed worker finalization | 7.09 | 2.26 | -68.1% |
| resident-full one-worker build | 602.06 | 456.15 | -24.2% |
| resident-full parallel build | 213.76 | 144.92 | -32.2% |
| resident-full summed worker finalization | 449.27 | 202.43 | -54.9% |

The callback-timed build-only driver had the widest spread. Its first three pairs gave a 10.1% slower packed median. Repeating the same command in isolation gave a 3.3% faster packed median. This measure did not establish a repeatable build regression. The 150-query pass differed by 0.3%.

The resident quick/full runs passed ordered-result and paging checks. The full run checked all seven count anchors. The complete diagnostic index inventories matched the baseline on both profiles, including distinct keys, memberships and portable payload bytes.

| Amazon query | Candidates | Hits | Main median ms | Packed median ms |
|---|---:|---:|---:|---:|
| `battery` | 54,968 | 13,019 | 1,255.134 | 1,242.534 |
| `battery life` | 9,777 | 2,595 | 107.616 | 97.807 |
| `great` | 350,785 | 214,502 | 8,042.755 | 7,908.508 |
| `headphones` | 16,874 | 13,512 | 421.513 | 412.145 |
| `ø` | 100 | 71 | 3.092 | 3.010 |
| `__objekte_missing_7c9f31__` | 0 | 0 | 0.323 | 0.122 |
| `rating = 1 and battery` | 3,933 | 1,220 | 119.778 | 108.820 |

All 150 Musenalm queries agreed on candidate checks (2,290,769 total), exact totals, and emitted page sizes in all three pairs. Existing prototype-count differences occurred for Q020 and Q027 on both revisions. Separate untimed identity traces compared each sorted candidate path and range, plus emitted hits in delivery order, across both revisions on both fixtures.

| Largest absolute Musenalm median latency differences | Main ms | Packed ms | Change |
|---|---:|---:|---:|
| Q077 | 2,433.64 | 2,414.84 | -0.8% |
| Q117 | 1,315.37 | 1,299.27 | -1.2% |
| Q120 | 1,302.37 | 1,287.80 | -1.1% |
| Q098 | 1,315.03 | 1,302.77 | -0.9% |
| Q100 | 1,314.09 | 1,303.41 | -0.8% |

### Reproduction

Run the validation and release commands in section 6. Archive the two source revisions separately and point both example fixtures at the same data. For publication timing use `docs/ai/generated/live-file-publication/profile.rs` with `--cfg live`. The build-only and full JSON drivers used the canonical collection directory in both binaries. The Amazon query driver used the normal JSON loader, counted its scan callbacks, emitted each hit, and issued the seven queries in the order above. Path/range capture was enabled on separate parity runs only. Timing, census and parity outputs and temporary benchmark drivers are retained under `target/compare/` in the integration worktree.
