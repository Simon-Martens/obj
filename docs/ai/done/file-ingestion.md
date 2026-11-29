# File-backed ingestion

Add FileCollection<L> alongside the existing borrowed Collection. Both use the same field and FTS indexes, planner, and ordering rules. FileCollection owns its indexes and catalog. The loader controls discovery, parsing, record identity, and verification.

## Loader and catalog

- discover runs once with a discovery sink. Each path and half-open u64 byte range represents one record. Caller controls parallel discovery. Accepted order defines input order and breaks sort ties.
- open receives locator, exact borrowed bytes and record sink. Emit one loader-generated ID and one structured Record while parser state and bytes are alive.
- scan receives the query, current predicate and a batch of IDs, locators and borrowed bytes. Mark matching positions in a reusable result buffer. Core handles Boolean composition.
- FileLoader is Send + Sync. Methods take &self and return Send futures borrowing their inputs. Use static dispatch and the caller's Tokio runtime behind an optional file-ingestion feature.
- Use collection-local string IDs and dense internal ordinals. Hits expose ID, ordinal and metadata. Catalog indexes exact (path,range) to ID and ID to path, range, file length and mtime, including when search indexes are disabled. Share paths and file metadata. Reject duplicate IDs, duplicate locators and invalid ranges.

## Ingestion

- Move direct ingestion, file ingestion, catalog construction and dispatch under ingestion/. Preserve existing Collection constructors and non-Sync serial builds. Feed both paths into the same segment builder.
- Bound jobs and bytes, allowing one oversized record alone. Assign ordinals before dispatch, group nearby ranges by file, and assemble in ordinal order. Reuse buffers, parser scratch, builders, candidate descriptors and match buffers. Parallelize opening and scanning even within a normal 4,096-record segment.
- Ordinary files use reusable range buffers. Offer explicit mmap access under the caller's immutable-snapshot guarantee. Share mappings across ranges and lend subslices through await. Retain only IDs, locators, metadata and indexes after ingestion.
- Capture file length and mtime from the opened handle and detect stale sources when reopening for verification or sorting. Metadata checks are best effort.

## Queries

- Exact postings skip source I/O. Scan candidate postings and unindexed predicates. Merge before counting, sorting, pagination and serialized hit delivery. Keep mutable planner scratch on the coordinator.
- Expose an importable SIMD substring function in helpers/ using memchr::memmem::Finder prepared once per query term. Build FTS grams from structured values. Loader selects equivalent logical spans for verification, decoding escapes as needed. Reuse Unicode case folding.
- Computed sorts reopen each verified match once to extract its full comparison key. Indexed sorts use postings. Preserve missing-key and tie ordering.

## Validation

- Compare direct and file-backed counts and ordered pages for exact and candidate routes, short needles, Unicode folding, escaped strings, negation, and computed and indexed sorting.
- Cover many files and many ranges per file, disabled indexes, empty collections, duplicate IDs and ranges, invalid bounds, stale files and callback failures. Exercise suspension, out-of-order completion, worker limits, borrow validity and catalog lookups.
- Run workspace tests and existing quick/full Musenalm benchmarks against the base. Compare one/multiple workers for many files and one multi-record file. Measure build time, scanning, source bytes and allocations. Verify mapped addresses, buffer reuse and zero source reads on exact indexed queries with indexed ordering.

## Implementation report

Completed 2026-11-29 on `integration/file-ingestion`, based on `8e1f865513`. Implementation commit `e38a8dfdbe`. The integration worktree is `/Users/simon/source/obj-integration-file-ingestion`. One implementer used this worktree throughout.

Enable the `file-ingestion` feature on `obj-core`. The plain-text loader in `crates/core/examples/bench_file_ingestion.rs` demonstrates discovery, borrowed record emission and candidate verification with `helpers::scan_bytes`. The file path uses the shared segment builder and planner, a bidirectional metadata catalog and a bounded set of Tokio workers. Direct constructors and their serial and diagnostic variants are implemented under `ingestion/`.

Workers retain parser scratch, range descriptors and reusable read storage. One blocking I/O task can read up to 64 ranges from multiple files, coalescing nearby ranges in physical order. Normal batches have a 256 KiB budget per worker. Each oversized record runs exclusively within its operation. User callbacks run on asynchronous tasks with those bytes borrowed through await. Mapped builds share read-only mappings under the caller's immutable-file guarantee. Exact posting routes with indexed sorting need zero file reads.

Implementation choices include collection-local string IDs and an owned or Arc-shared query for parallel file execution. The default worker limit uses available CPUs and can be capped with BuildOptions. Small file collections also split into smaller index segments so workers can open them concurrently. Ordinary-file stale detection compares length and modification time on the opened handle. Same-length changes that preserve the timestamp are outside this check. Computed sorts retain a full key per surviving record.

### Validation

On macOS arm64, Apple M5, 10 available logical CPUs, rustc and Cargo 1.100.0, the following checks passed.

- `cargo fmt --all --check` and `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings`.
- `cargo test --locked --workspace` passed 71 unit tests and three doctests. With `--all-features`, 77 unit tests and three doctests passed. The `--all-targets --all-features` run also passed the Musenalm example test.
- File tests compare ordered pages to the direct collection, exercise Unicode folding, decoded escapes, bigram false positives, Boolean and sort behavior, changed sources, callback errors, and invalid identities and ranges. Tests check shared mmap addresses across concurrently suspended callbacks, stable discovery order after physical reordering, oversized records, and ordinary buffer reuse.

Ran `cargo run --release --locked --example bench_musenalm -- quick` and `full` on the base and implementation. Quick validated 100 cases over 2,778 records. Full validated 16 cases and seven count anchors over 148,486 records. Both retained ordered identity and page parity.

| Direct benchmark | Base build median | Implementation build median | Base indexed search | Implementation indexed search |
| --- | ---: | ---: | ---: | ---: |
| Quick | 35.23 ms | 34.60 ms | 5.29 ms | 5.23 ms |
| Full | 428.80 ms | 398.92 ms | 36.81 ms | 31.81 ms |

Indexed search is the sum of the per-case search-only medians. Single-worker full build medians were 1,198.64 ms on the base and 1,174.86 ms on the implementation.

Ran `cargo run --release --locked --features file-ingestion --example bench_file_ingestion`. Each layout has 4,096 plain-text records of 64 bytes. Build indexed 262,144 bytes and scan verified all 262,144 bytes. Measurements are warm-cache medians of three repetitions following one warm-up. Allocation counts include Tokio and loader activity across the process.

| Layout | Workers | Build | Scan | Build allocations | Scan allocations |
| --- | ---: | ---: | ---: | ---: | ---: |
| Packed ranges | 1 | 8.38 ms | 0.94 ms | 6,473 | 125 |
| Packed ranges | 4 | 3.89 ms | 0.69 ms | 10,841 | 224 |
| Individual files | 1 | 59.21 ms | 51.35 ms | 22,876 | 124 |
| Individual files | 4 | 27.38 ms | 24.89 ms | 27,245 | 224 |

All planned validation completed. The integration branch and worktree are retained for review.
