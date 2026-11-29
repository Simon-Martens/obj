# Unicode bigram storage

Use full Unicode case folding and exact byte pairs for whole-record FTS. Avoid hashing pairs and copying folded documents. Compare construction and the 150-query Musenalm JSON loader workload with the scalar index.

## Implementation report

Completed 2026-11-29 on `integration/unicode-bigram-storage`, based on `cfb495f2f4`. Implementation commit `b749c23e9d`. The integration worktree is `/Users/simon/source/obj-integration-unicode-bigram-storage`. The work used no subordinate branches or worktrees.

The builder folds each decoded text or number span with the existing full non-Turkic case fold and feeds its UTF-8 bytes directly to the pair walker. Adjacent and skip-one byte pairs each have an exact 16-bit key. Separate direct-address tables accumulate 64 records at once, clear only touched entries, and reuse their allocations. The two fixed tables together use 1 MiB per active FTS builder, in addition to posting buffers. Ordered dictionaries hold the published postings. The query uses the same walker and verifies candidates with the existing literal matcher. One folded byte still requires a scan. One multibyte character can use the index.

### Verification

- Workspace tests with all features and targets passed (87 tests). Workspace doc tests passed (4). Core with default features disabled passed (73 tests and 3 doc tests). Formatting, Clippy and diff whitespace checks passed.
- An independent folded-byte window oracle covers multibyte characters, case expansions, combining characters and span boundaries. A query regression constructs all the grams of a Chinese character in distinct values and checks that verification rejects the candidate.
- Release benchmarks used the same 148,486-record Musenalm fixture on an Apple M5 with 10 logical CPUs. The isolated builder consumed predecoded spans in one worker, with one warm-up and three measured builds. The JSON loader comparison used one warm-up per build and six interleaved samples per version. The loader time is the sum of the collection build times. The query comparison used one complete workload pass per version.

| Measurement | Scalar keys | Folded UTF-8 byte keys |
| --- | ---: | ---: |
| Isolated bigram construction, median | 1,829 ms | 461 ms |
| Resident full build, parallel median | 707 ms | 210 ms |
| Resident full build, one-worker median | 2,685 ms | 658 ms |
| JSON loader build, median | 1,462 ms | 1,334 ms |
| JSON loader 150-query pass | 20.80 s | 19.99 s |
| Scan candidates across the query pass | 2,373,337 | 2,290,769 |

Run the loader with `cargo run --release -p obj-loader-json --example bench_musenalm_json`. Add `-- --build-only` for ingestion timing. Run the resident benchmark with `cargo run --release -p obj-core --example bench_musenalm -- full` or use `quick`. Quick and full passed ordered identity and page checks on both versions, including all seven full-profile count anchors. The isolated builder timings came from a temporary benchmark harness.

All 150 loader queries agreed between versions on total hits and emitted counts. All page sizes matched expectations. Two existing differences from the prototype counts remain on both versions. Q020 returned 165 against an expected 163, and Q027 returned 2,114 against an expected 215. Q006 returned 65,548 hits on both versions and sent 66,198 candidates to verification, down from 148,486.
