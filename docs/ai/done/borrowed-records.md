# Borrowed records and loader helpers

Requested in the conversation on 2026-11-28. Accept the caller's existing rows, including Serde types and other loader representations. Return original record references. Provide JSON string and byte decoding and XML and HTML character reference helpers at the loader boundary.

# Implementation report

Implemented in `afb1751f1a` on `integration/borrowed-records`, based on `2a0b878bc9`. The integration worktree is `/Users/simon/source/obj-integration-borrowed-records`. This task used one worktree and includes the requested lifetime rename from the original checkout.

The collection borrows a row slice. Serde values provide shallow visits through a serializer. A loader can implement `Record` or attach an external reader to existing rows with `Records::with_reader`. Both approaches can lend fields directly and return hits of the original row type. The parallel builder takes shareable rows. The serial builder accepts thread-local values. The index owns its dictionaries and postings.

Paths, comparisons, literal text verification and sorting operate on borrowed visits. Query literals can borrow strings and decimal spellings. Computed sorts keep a bounded text prefix per rank and revisit the original rows to break ties on long prefixes. `SegmentRange` names the shared ordinal range. Logical indexes own their segment dictionaries.

Loader helpers decode raw JSON documents into caller-selected types, quoted JSON strings, unquoted escaped JSON string contents, XML references, and HTML text or attribute references. Text helpers lend unchanged input and return owned output for expanded escapes. The HTML named reference table uses the HTML5 entries supplied by Python's standard library.

## Reader contract

Source records and any externally referenced buffers must present the same values throughout the collection lifetime. Text must be decoded before it is emitted. Object fields have unique names. The adapter supports the core scalar, array and object model, finite numbers and text-compatible map keys. Serde maps that emit a transient key and its value separately require retaining that key until the value arrives. The reader checks its 128-level traversal limit before descending into another callback.

## Validation

Workspace formatting and Clippy passed with warnings denied. All 54 library and example tests passed in debug and release. Both executable documentation examples passed. Tests check borrowed pointer identity, external loader state, thread-local records, exact decimals, nested Serde variants, sorting long equal prefixes, decoder errors, and different HTML text and attribute rules.

Ran the locked, offline release example with `quick`, `full` and `jq-smoke`. Quick passed 100 cases. Full passed 16 cases, seven count anchors and ordered page parity over 148,486 records. Full index inventories matched the baseline. jq matched 106 collection queries over 2,778 records.

The full benchmarks ran successively on the same Apple M5 with Rust 1.100.0. Build figures are medians of three automatic-worker builds over resident input. Search figures sum the per-query medians with the checksum sink. Durations are milliseconds.

| Full workload | Previous JSON API | Borrowed reader |
|---|---:|---:|
| Build | 385.91 | 458.85 |
| Indexed search | 33.34 | 34.06 |
| Resident scan | 235.22 | 268.32 |

The quick build median was 34.60 ms. The separate performance issue records the measured field-access cost and a proposed experiment. [Serde field visits](../issues/perf/borrowed-records-serde-field-visits.md)
