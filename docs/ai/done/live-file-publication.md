# Publish file metadata early and searchable segments as they finish

## 1. Segment boundaries and publication guarantees

Today workers are assigned files, but segments are sized by records. A worker seals a segment at 4,096 emitted records and seals a smaller tail when its file group ends. One segment can contain records from many files, and one file can span several segments. Today all workers finish before any segment becomes queryable.

Keep the 4,096-record maximum.

| Unit | What becomes visible | When |
|---|---|---|
| File-list entry | Stable file handle, path, size, modification time, and Parsing status | As soon as the worker opens the file and reads metadata, before reading its contents |
| Successful file | All records emitted by that file, with their catalog entries and search indexes | After the entire file parses successfully and its segment or segments publish |
| Failed file | File handle, diagnostic, and raw-text search when bytes were readable | As soon as its failure is published, independently of other workers |
| Search snapshot | The successfully published segments and failed-file entries at one revision | Available throughout the build, including before the first record is ready |

File success is atomic. If one file emits 10,000 records, all three segment pieces containing those records become visible in one publication. If it fails on record 10,000, zero records from that file enter normal search. Other workers can publish throughout.

## 2. One live build and an early file list

- Make the live session the only file-build implementation. Starting a build returns a session with access to the file list, current search snapshot, change notifications, cancellation, and terminal result. Callers that only need the finished collection can await completion on the same session. Migrate the JSON loader, examples, and benchmarks to this path.
- Change discovery from returning a complete vector to emitting bounded batches of source paths. Start workers on the first batch while discovery continues. Give each source a stable handle and a logical input-order key. For JSON, use the relative path with existing comparison rules. Generic loaders preserve their declared source order.
- Open once, get metadata, publish the file row, then read and parse from that handle on macOS, Linux, and Windows. Deliver file-list updates in batches without waiting for a record segment to fill. If opening fails, publish the path and diagnostic with unavailable metadata.
- Expose revisioned notifications. A slow GUI can acquire the latest state and resume from its revision. Bound ingestion queues and make cancellation wake blocked producers and workers. The deliverable is the library interface a GUI can consume.

## 3. Segment-aligned record catalogs and reverse lookup

- Each sealed index segment has a matching immutable record catalog. Slot n refers to the same record in both. Its row holds the caller's record ID, source-file handle, byte range, and position within the source file. Share paths and file versions. Seal and publish the index and catalog together.
- Keep one compact collection-wide ID routing index from caller ID to segment and slot. Share the ID allocation with its catalog row. Route a file handle to its participating segments for exact byte-range lookup. Remove the final pass that copies every record into a monolithic catalog.
- Published record handles are stable for the lifetime of the session. Partial queries report their snapshot revision and whether the build is complete. Counts, sorting, offsets, and limits apply to that snapshot. A missing ID during a build means not present in this revision.
- Preserve deterministic input order and existing final dense ordinals. Use source order and record position for ordering and sort ties. At completion calculate each successful file's ordinal base from its record count, even when different segments interleave in final path order. Completion must not renumber handles, copy catalog rows, or rebuild indexes.

## 4. Atomic staging and the failed-files collection

- Stage each parser invocation privately. Consume borrowed callbacks into owned catalog and index contributions before they return. Reuse worker scratch. Pack ordinary small files together. For large files seal private pieces as they fill, and hold them until the parser completes. Include staging in the worker memory budget and retain exclusive handling of oversized inputs.
- A single coordinator arbitrates IDs and commits changes. Validate the whole file before accepting any IDs. The first successfully staged file admitted to publication owns an ID. A later file with a conflicting ID enters the failed-files collection in its entirety. Include the conflicting ID and owning file in the diagnostic. Duplicate IDs within one file likewise reject the whole file.
- Publish full segments, flush a partial segment after the first ready batch, and flush worker tails at exhaustion. When a file spans segments seal its tail and commit its pieces together. Indexes, catalog rows, reverse routes, and file status become visible together. Older snapshots continue to see their original state.
- Introduce typed failure outcomes. Malformed input, per-file schema violations, and duplicate IDs become failed-file entries. Read failures get diagnostics with available metadata. A valid file emitting zero records becomes Indexed with zero records. Invalid collection settings fail before dispatch. Cancellation and internal storage failures leave the last published snapshot incomplete.
- Failed files have a separate searchable collection. Each readable failed file contributes one entry with its diagnostic and a bigram index over its raw text, with no field indexes. Index every valid UTF-8 span, using invalid sequences as separators and existing Unicode folding. Verify candidates against original bytes with the same span boundaries and version check, bypassing the parser. Unreadable files remain visible. Normal searches and counts cover successful records only.

## 5. Implementation order and acceptance tests

1. Introduce segment catalogs and stable addressing. Compare both lookup directions, query ordering, pagination, and final ordinals against completed builds for single-record and multi-record loaders and files crossing 4,096 records.
2. Add atomic staging and typed recovery. Test failure before the first record, after several records and after two private segments. Check postings and ID reservations for leaks. Race duplicate IDs. Test zero-record files, unreadable files, corrupt UTF-8, folding, bigram false positives, and stale sources.
3. Add live discovery and publication. Use barriers to test indexing during discovery, metadata during parsing, out-of-order publication, immutable snapshots, cancellation, slow subscribers, and resynchronization.
4. Measure first file with metadata, first searchable segment, completion, peak RSS, and both reverse lookup latencies against main on Musenalm and the million-file Amazon fixture. Measure late failure in a multi-record fixture. Report OS-specific measurements and run functional coverage on macOS, Linux, and Windows.

Acceptance: while an early file is still parsing, the GUI can show its size and modification time, query a later successful segment in both lookup directions, and search a different failed file. Finishing the build adds final ordinals and completion status to the same session.

## Implementation report

Completed on 2026-11-29 in `/Users/simon/source/obj-integration-live-file-publication`. The integration branch is `integration/live-file-publication`, based on `main` at `5e9a52a780`. The requested [plan](../tasks/live-file-publication.md) remains available in the task directory. The integration worktree is retained for review.

### What a GUI can display

1. Starting a collection with `JsonLoader::start` or `FileCollection::start` returns a live session. Subscribe to its revision counter, then call `changes_since(revision)` for file-list updates keyed by stable file handle. The first update can show size and modification time while parsing is still in progress. Open failures have a path and diagnostic with no version. Subscribers can skip notifications and catch up in one call. The JSON loader's API documentation includes a compilable subscription example.
2. A search action calls `session.snapshot()`. Each sealed index segment and its record catalog share a slot space. Small files share segments of up to 4,096 records. Each worker flushes after its first ready discovery batch, when a segment fills or a large file needs a boundary, and at exhaustion. For a file spanning segments, all of its pieces become visible at the same revision. A previously acquired snapshot keeps its file statuses, counts, query results and ordinals.
3. The catalog supports both ID → file/range and exact file/range → ID at every publication. Rows live once in their respective segment. Shared ID and path routes identify the file, whose placement identifies the participating segment slots. Final ordinals follow input order, including JSON relative-path order and sort ties. A record's ordinal can differ across revisions. Store its stable `RecordHandle` when carrying a GUI selection forward.
4. The parser stages borrowed records privately. A file that fails parsing or validation contributes no normal records. Its raw-text bigram filter is searchable through `snapshot.search_failed`, independently of the normal indexes. Candidate matches are checked against valid UTF-8 spans of the original version. Unreadable files remain in the failed-file list. A duplicate ID admits the first successfully staged file and rejects its entire competitor. Custom validators can return `Error::FileSchema` to distinguish schema failures. The bundled JSON parser accepts ordinary JSON and does not introduce a JSON Schema dialect.
5. Awaiting `finish()` returns the final snapshot. Existing JSON `load` and core `build` callers use the same publication path. Core also exposes an unsafe live mapped entry point for callers guaranteeing immutable sources. Custom `FileLoader` implementations must migrate their former `files()` callback to `discover(Discovery)`. A loader with a ready ordered list can pass its iterator to `Discovery::ordered`.

### Implementation and functional validation

The plan is in `4ce884f6c4`. Commit `cf51c1d22c` added the publication session, atomic file staging, segment catalogs and failed-file search. Commit `6acc03d924` added streaming discovery, paged file-list snapshots and the gated integration tests. Commit `d669c25a5f` covered interleaved segment ordering, bounded failed-file gram accumulation, and exposed live mapped sessions. All implementation took place on the integration branch.

On the M5, all 91 workspace tests and all five documentation tests passed. Formatting, Clippy with warnings denied, and a core build without default features also passed.

```sh
cargo fmt --all --check
cargo test --workspace --locked --offline --all-features --all-targets
cargo test --workspace --locked --offline --all-features --doc
cargo clippy --workspace --locked --offline --all-features --all-targets -- -D warnings
cargo check -p obj-core --locked --offline --no-default-features
```

The concurrency test holds discovery open and suspends the first parser. It observes that file's metadata, queries a later successful file, and searches another file that failed after emitting 8,193 records. Releasing the gate verifies that the old snapshot stays valid and the successful record handle resolves at its final ordinal. Other tests cover successful files spanning three segments, racing duplicates, empty and missing files, stale sources, Unicode folding, bigram false positives, cancellation, and pagination through segments whose physical and logical orders differ.

### Measurement method

The native measurements used an Apple M5 with 10 logical CPUs and 16 GiB RAM, macOS 27.2.1 (26B131), and rustc 1.100.0. The driver built release binaries from the base and implementation commits, canonicalized fixture directories for both, warmed each binary once per fixture and alternated execution order across four measured pairs. It used up to ten workers on each revision. The values below are medians. Durations are elapsed wall time. Peak RSS covers the whole process, including lookup probes.

Musenalm builds the seven stock collection schemas sequentially and retains all collections. Its baseline time to first result is the return of the first collection. Amazon builds one collection from 1,000,000 loose JSON files with full-text indexing and field indexes for `rating` and `helpful_vote`. On the live build the harness timestamps the first observer notification with visible metadata or published records. This measures when a GUI *can* use those results. GUI rendering and first-query execution are outside those latency measurements. After observing the first segment, the driver awaits completion. Refreshing a large GUI snapshot on every notification would be a different workload. The ID and range columns below time actual lookup calls with checks on every result. Each run samples up to 512 paths per collection before starting its build timer.

All three hosted runners passed the workspace and documentation tests at the measured implementation commit. The filesystem benchmarks ran on the local M5 only. [macOS, Linux and Windows CI run](https://github.com/Simon-Martens/obj/actions/runs/46314410538)

### M5 results

| Fixture | Revision | First file metadata | First searchable segment | Complete build | Peak RSS | ID → metadata | File/range → ID |
|---|---|---:|---:|---:|---:|---:|---:|
| Musenalm | main | 65.63 ms | 65.63 ms | 1.92 s | 428 MiB | 120 ns | 266 ns |
| Musenalm | live | 0.60 ms | 1.56 ms | 1.86 s | 476 MiB | 148 ns | 202 ns |
| Amazon reviews | main | 29.56 s | 29.56 s | 29.56 s | 1,351 MiB | 5292 ns | 8594 ns |
| Amazon reviews | live | 0.93 ms | 1.48 ms | 32.46 s | 1,535 MiB | 417 ns | 436 ns |

Both revisions returned 148,486 records on Musenalm and 1,000,000 on Amazon. Each measured run checked 2,778 ID and range pairs on Musenalm and 512 on Amazon. The lookup values are medians of the per-run mean, with the same list of probes for both directions.

Musenalm completion was 3.1% faster with live publication. Individual runs ranged from 1.83–1.94 s on main and 1.80–1.99 s on live. Median peak RSS increased by 48 MiB (11.2%). Median whole-process user/system CPU seconds were 3.1/11.2 on main and 4.1/11.9 on live.

Amazon completion was 9.8% slower with live publication. Individual runs ranged from 28.60–43.98 s on main and 32.26–33.10 s on live. Median peak RSS increased by 184 MiB (13.6%). Median whole-process user/system CPU seconds were 14.3/118.3 on main and 20.3/133.0 on live.

The live Amazon build took longer in three of the four pairs. To examine that cost, a separate instrumented run timed `files.order(u64::MAX, self.path_order)` inside `Publisher::end`. It spent 0.488 s computing final file order and ordinal bases out of 23.19 s wall time. Final ordering alone was smaller than the 2.90 s difference between paired-run medians. The remaining difference is unassigned. Other added work includes reserving IDs per successful file, staging records and maintaining revisioned status and change history. The diagnostic run's lower overall time also shows the variability of this loose-file benchmark.

The late-failure fixture ends with malformed JSON after 8,193 valid records. Main returned a terminal build error in 3.06 ms. Live publication exposed a searchable failed-file entry in 9.12 ms and returned a completed collection in 9.20 ms. All four live runs verified a raw-text hit for `BROKEN` and zero ordinary records.

The existing 150-query Musenalm benchmark returned identical counts and page lengths on both revisions. One full query pass took 42.40 s on main and 27.67 s on live. These single passes establish result parity and give a timing sample. Q020 and Q027 retain their pre-existing numeric full-text count differences against the prototype oracle. [Fixture count analysis](../generated/musenalm-json-loader-150.md)

### Costs and limits

- File-row history, path and ID routing, and ordinal bases use memory proportional to the number of files or records. The build retains two file-row changes for each normally completed file so a subscriber can catch up. A snapshot pins shared pages of 1,024 source entries. The first operation needing ordinals on a partial snapshot computes its file order once. At completion the build prepares and shares the final file order.
- The ordinary worker input window remains 256 KiB and handles up to 64 paths per discovery batch. Workers stage selected fields and FTS spans and seal large files into private pieces. A source larger than the window takes an exclusive read/parse turn, so it can temporarily delay other readers. The byte window limits input buffering. An unusually large file, or a custom loader emitting many records from few bytes, can require additional private index memory until the file commits. Atomic staging does not impose a hard RSS cap.
- Each readable failed file owns a sorted set of distinct folded bigrams. Failed-file search checks those sets and reopens candidates for verification. Its candidate-selection cost grows with the number of failed files. The fixture measurements cover a single late failure. Source verification uses the established file length and modification time check. A same-size rewrite preserving the timestamp can escape detection.

### Reproduction

From the integration worktree with both example datasets present in the original checkout, choose a fresh output directory, then run the following commands.

```sh
export OBJ_PROFILE_OUT="$PWD/target/live-publication-reproduction"
export OBJ_PROFILE_REV=d669c25a5f
sh docs/ai/generated/live-file-publication/compare.sh ../obj/examples
sh docs/ai/generated/live-file-publication/failure.sh "$OBJ_PROFILE_OUT"
```

For the existing 150-query benchmark, run `cargo run --release --offline --locked -p obj-loader-json --example bench_musenalm_json` in each revision's extracted source directory using the same fixture checkout. The saved measurements include [all measured pairs](../generated/live-file-publication/runs.csv), the [late-failure runs](../generated/live-file-publication/late-failure.csv), and the [per-query results](../generated/live-file-publication/queries.csv).

### Follow-up on file creation time

Commit `7af4e1d703` adds `FileVersion::created` as an optional filesystem creation timestamp. Live rows expose it alongside size and modification time immediately on open. The same captured metadata is available on record hits and readable failed-file entries. Filesystems that omit it yield `None`. Source verification still compares size and modification time. A gated parser test checks the timestamp against filesystem metadata in the Parsing, Indexed, and Failed states and verifies the slow file retains its metadata on publication.

On the M5, creation time comes from the existing handle metadata call. The installed Rust implementation reads the birth-time fields from the returned stat structure. The extra filesystem cost is zero additional opens and zero additional metadata calls. The measured size of `FileVersion` went from 24 to 40 bytes, adding 16 bytes to that value per source, or about 15.3 MiB per million source values before allocator and layout effects.

Six alternating warm-cache pairs of the release Musenalm driver at ten workers (148,486 files) had median wall times of 1.358 s before and 1.342 s after. The baseline was `889424e10f`. The pairs in seconds, before/after, were 2.236/1.471, 1.363/1.320, 1.311/1.361, 1.389/1.311, 1.319/1.373, 1.354/1.323. These are full-build timings. On this machine the resolver reads one extra field from metadata already obtained. Workspace tests (91), documentation tests (5), formatting and Clippy with warnings denied passed locally. [Cross-platform test run](https://github.com/Simon-Martens/obj/actions/runs/46315903413)
