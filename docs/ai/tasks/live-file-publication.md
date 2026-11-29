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
