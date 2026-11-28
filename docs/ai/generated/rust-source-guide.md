# A reader’s guide to the Rust code in obj-core

Start with the worked query for the ownership model, or jump to [storage](#indexes-and-storage), [query execution](#query-execution), [the benchmark](#the-musenalm-benchmark), or [the tests](#what-each-test-file-protects). Each file name opens the source.

## Follow one query

Suppose the caller has 5,000 entries in a Rust slice, indexes the `year` field, and enables full-text search (FTS). They pass `year = 1808 && "Goethe"` to `Query::parse`. A caller that already has a syntax tree can pass the same terms directly.

1. **Build.** The collection borrows the slice and makes two segment ranges. Segment 0 covers input positions 0–4,095 and segment 1 covers 4,096–4,999. A *slot* is a position inside one segment. Slot 3 in segment 1 means input position 4,099. Every index uses those same coordinates.
2. **Store.** The collection owns two logical indexes in this example. The year index’s backend stores, for each segment and each year, the slots where that year occurs. That set of slots is a *posting*. The text index’s backend stores postings for character pairs. Each logical index spans both segments. A `SegmentRange` needs only an index, a starting position and a count because the caller owns the records and the backends own the postings.
3. **Filter.** The planner asks the year index how to answer the first term. Its posting for 1808 is conclusive. The executor can accept those slots without reading their year again. For the second term, the text backend finds slots containing the required pairs. Those pairs could occur in different parts of a record. The executor intersects the two sets of slots, then calls the text backend’s record check only for the survivors. If no index accepts a term, the executor evaluates the predicate on the surviving records directly.
4. **Deliver.** With no requested sort, matches come back in input order. Each hit contains the original input position and a reference to the caller’s row. A page limit controls how many hits the callback receives. The summary still counts every match.

## Collection and data ownership

| File | What it does |
| --- | --- |
| [lib.rs](../../../crates/core/src/lib.rs) | The public entrance to the crate. It brings the collection, record, query and result types into `obj_core`. Its executable example builds a year index over a slice of Rust structs and uses pointer equality to show that a hit is the caller’s original row. |
| [collection.rs](../../../crates/core/src/collection.rs) | Defines `Collection`, `Settings` and `BuildOptions`. It validates configured fields, lays out segments, decides how many workers to use, asks storage to assemble the indexes, and retains the borrowed records alongside them. The serial entry point also accepts rows that cannot be shared between threads. |
| [segmentation.rs](../../../crates/core/src/segmentation.rs) | Defines `SegmentRange` and divides the input into groups of up to 4,096 records. It translates a local slot back to the original input position and checks that the slot fits its segment. |
| [ingestion.rs](../../../crates/core/src/ingestion.rs) | Schedules the build work over records already in memory. Workers claim a segment, build it outside the dispatcher lock, and put their result into that segment’s assigned position. Completion order can vary while output order and the first reported failing segment stay deterministic. |
| [diagnostics.rs](../../../crates/core/src/diagnostics.rs) | Defines the build report, index inventory, query explanation and execution trace. For each term and segment you can see incoming slots, index hits, candidates checked or rejected, records scanned and surviving slots. Inventory payload bytes count encoded keys and postings. The core records durations in nanoseconds and the benchmark reports milliseconds. |

## How the library reads a value

| File | What it does |
| --- | --- |
| [model/source.rs](../../../crates/core/src/model/source.rs) | `Records<'a, R>` pairs a borrowed slice with a function that can read one row. Use `Records::with_reader` when the row is a handle, such as an offset into a separate buffer. The reader can lend text from that buffer while query hits still return the original handle. |
| [model/record.rs](../../../crates/core/src/model/record.rs) | Defines the reader contract. `Record::read` describes one level of a value using `Event` and a visitor callback. A child field or array element is borrowed for the callback. This file also walks paths and visits individual text or number spans for FTS, with a depth limit of 128. |
| [model/path.rs](../../../crates/core/src/model/path.rs) | Describes field selection. A `Key` step names one property, an `Each` step visits immediate array elements and an `Index` step selects one zero-based position. For example, `language[*]` uses two steps. A dot inside a key stays part of its name, and an empty path selects the root. |
| [model/mod.rs](../../../crates/core/src/model/mod.rs) | Defines `ScalarKey`, the owned key used in field postings. It distinguishes null, booleans, numbers, strings (including the empty string), and empty or populated arrays and objects. A missing field produces no posting. A populated object has a shape key, so its contents still need checking for equality. |
| [model/number.rs](../../../crates/core/src/model/number.rs) | Parses a decimal spelling into `NumberKey` and implements exact numeric ordering. For example, `1808`, `1808.0` and `1.808e3` compare equal. This is where malformed numbers and unrepresentable exponents or coefficients become errors. |
| [model/literal.rs](../../../crates/core/src/model/literal.rs) | Defines the value on the query side of a comparison. A `Literal` can borrow text or a decimal spelling and can also describe nested arrays and objects. Its equality check compares array elements in order and object fields by name. `from_record` is available when a caller wants to collect an owned query constant. |

### Loader helpers

| File | What it does |
| --- | --- |
| [helpers/mod.rs](../../../crates/core/src/helpers/mod.rs) | Exposes the loader helpers and shows when decoded text can borrow its input. A loader keeps any owned text produced by decoding available for as long as its records need it. |
| [helpers/serde.rs](../../../crates/core/src/helpers/serde.rs) | Implements the record reader for Serde `Serialize` types. It turns struct fields, sequences, map entries and enum variants into shallow visits. This lets an ordinary Rust struct go directly into a collection. Its private `AdapterError` turns a Serde failure into a reader error and passes a visitor’s original error back to the caller. |
| [helpers/decode.rs](../../../crates/core/src/helpers/decode.rs) | Uses `serde_json` to decode a document or unescape a string. For escaped JSON string contents supplied without quotes, it builds a temporary quoted token. The XML helper uses quick-xml to resolve named and numeric references and enforces XML 1.0 character validity. The HTML helpers use htmlize’s separate decoders for text and attribute values. The string helpers return borrowed text when the bytes can be reused. |

## Indexes and storage

There are two points where an implementation can change. A complete index backend decides what a query means for its postings and whether it can prove a match. Under that backend, a dictionary decides how keys and slot sets are stored and retrieved. Changing how to search text belongs at the first boundary. Changing how an ordered posting list is kept in memory belongs at the second.

| File | What it does |
| --- | --- |
| [index/mod.rs](../../../crates/core/src/index/mod.rs) | Defines the single logical `Index`. Each instance holds `IndexInfo` and a boxed `IndexBackend`. Its metadata describes the target, supported operations, sort capability, and covered segments and slots. It delegates query preparation, ordered reads and inventory counts to the backend. |
| [storage/index_backend.rs](../../../crates/core/src/storage/index_backend.rs) | Defines the internal interface for a complete backend. `prepare` can decline a term with a reason, or return a `Prepared` lookup for each segment. An optional record-check function tells the executor how to verify candidates. A backend can also provide an ordered cursor and report its inventory. |
| [storage/build.rs](../../../crates/core/src/storage/build.rs) | Connects the built-in backends to collection construction. A worker reads one segment, adds values to its field and text builders, and seals the result. Once the workers finish, `assemble` gathers each field’s segment dictionaries into one index and does the same for the optional whole-record text index. |
| [storage/mod.rs](../../../crates/core/src/storage/mod.rs) | Defines `Slots` over Roaring bitmaps and the lower-level dictionary interfaces. Field dictionaries support point reads and ordered ranges. Bigram dictionaries support point reads and merging slot sets. The built-in memory implementations use a B-tree map for field keys and hash maps for character pairs. |
| [storage/field.rs](../../../crates/core/src/storage/field.rs) | Implements field postings from build through lookup. Equality on a scalar or empty container is exact. Equality on a populated container uses the shape posting and supplies a structural check. Numeric or string ranges combine postings of the same type. This backend also supplies ordered reads for eligible scalar paths. |
| [storage/text.rs](../../../crates/core/src/storage/text.rs) | Implements the whole-record FTS backend. During construction it feeds each string and number span to the segment’s bigram builder. For a query it decides whether the folded literal is long enough, prepares its pair keys on demand, and supplies the final literal check. A single folded character requires a scan with this backend. |
| [storage/bigram.rs](../../../crates/core/src/storage/bigram.rs) | Implements the character-pair algorithm. Within one folded span, `abc` contributes adjacent pairs `ab` and `bc` and a separate skip-one pair `ac`. The builder accumulates record bits in bounded batches. Lookup intersects pair postings starting with the smallest. This narrows candidates within one FTS term and preserves the caller’s ordering of query terms. |

## Query execution

A quoted leaf such as `"Faust"` runs a case-sensitive FTS search. In `title = "Faust"` the same string is a comparison literal. `"Goethe" || "Faust"` returns each matching record once, including records containing both. `&&` binds more tightly than `||`. Parentheses group expressions and `!(expression)` negates the group.

For a record containing `{"language":["ger","eng"]}`, `language ?= "ger"` matches and `language = "ger"` fails. An ordinary comparison requires all selected elements, whereas a question-prefixed operator requires any. Missing paths fail both tests. On an empty array the all test succeeds except for substring operators. The library reads heterogeneous records without a declared schema and treats a scalar as a single selection.


| File | What it does |
| --- | --- |
| [query/mod.rs](../../../crates/core/src/query/mod.rs) | Defines the public query tree for parsing, Rust construction and Serde deserialization. A `Query` carries top-level terms, an optional sort, an offset and a limit. This file also defines what comes back in a `Hit` and the difference between the total match count and the number emitted. |
| [query/parser.rs](../../../crates/core/src/query/parser.rs) | Turns filter text into a public term tree. It handles quoted FTS, comparisons, value parameters, paths, operator precedence and byte offsets for syntax errors. |
| [query/predicate.rs](../../../crates/core/src/query/predicate.rs) | Evaluates quantified comparisons over borrowed values. It distinguishes missing paths from empty selections, pairs fields in the same array element and prepares substring patterns. |
| [query/size_literal.rs](../../../crates/core/src/query/size_literal.rs) | Converts byte units such as `1.5KiB` into exact integer operands. |
| [query/term.rs](../../../crates/core/src/query/term.rs) | Validates each predicate and binds its logical value once. It also implements the field comparison used when reading a record directly. The original structured `Term::Compare` matches any explicitly selected occurrence. Parsed comparisons use `Term::Predicate`. |
| [query/text.rs](../../../crates/core/src/query/text.rs) | Defines what a literal text match means, including Unicode case folding. It looks for the text within an individual string or numeric spelling. A match cannot begin in one field and finish in another. Scans and the built-in text backend share this check. |
| [query/plan.rs](../../../crates/core/src/query/plan.rs) | Compiles Boolean groups into a sequence of bitmap operations. Pairs each leaf with the first matching index that accepts it and keeps terms in caller order. It records why a scan is needed, accounts for segment coverage, and chooses input, indexed or computed sort order. `Collection::explain` exposes these choices without running the lookups. |
| [query/execute.rs](../../../crates/core/src/query/execute.rs) | Runs the plan. For each segment it intersects the surviving slots with exact or candidate postings, reads rows for candidate checks or scans, and evaluates later OR branches on the slots that still need a match. Negation subtracts verified hits from the current group’s input. It then counts matches, applies ordering and pagination, and calls the user’s callback. Diagnostic execution follows the same path. |
| [query/merge.rs](../../../crates/core/src/query/merge.rs) | Implements the indexed sort. It reads the next matching key group from each segment’s ordered cursor and uses a heap to merge the groups. Equal keys retain input order, and rows missing the sort field come last in either direction. |
| [query/sort.rs](../../../crates/core/src/query/sort.rs) | Implements sorting from the records when no suitable ordered index covers the collection. It keeps ranked rows in bounded windows. For long strings it retains a prefix and revisits the original rows when prefixes tie. It also validates sort paths and rejects a container as a sort key. |
| [query/error.rs](../../../crates/core/src/query/error.rs) | Defines the errors callers can handle from building and querying, including invalid comparisons, unsupported sort keys, reader failures and storage failures. `ExecuteError<E>` preserves the caller’s own error type if their result callback fails. |

## The Musenalm benchmark

The example owns the disk I/O and the decoded JSON. This is why the benchmark can measure file loading, index construction and queries separately. Its Rust files live in `crates/core/examples/bench_musenalm/`.

| File | What it does |
| --- | --- |
| [main.rs](../../../crates/core/examples/bench_musenalm/main.rs) | Runs `quick`, `full` or `jq-smoke`. It loads the fixture, verifies the corpus sizes, builds indexed and scan-only collections, and coordinates correctness checks and timing. It measures three builds with one worker and three with automatic worker selection. |
| [fixture.rs](../../../crates/core/examples/bench_musenalm/fixture.rs) | Reads seven collection directories in a stable order. It sorts JSON files by filename stem, decodes the records, keeps their identities and computes a corpus checksum. The decoded rows remain in memory for all subsequent builds and searches. |
| [workload.rs](../../../crates/core/examples/bench_musenalm/workload.rs) | Defines a named benchmark case, the paths indexed in each collection, the 16 full-workload queries and seven known match counts. It also assembles the 100-case quick workload. Look here for the definitions of the year, language and whole-corpus Goethe queries. |
| [workload/quick.rs](../../../crates/core/examples/bench_musenalm/workload/quick.rs) | Supplies the 84 additional cases for the quick profile, grouped by collection. They exercise comparisons, array paths, text searches, sorts and pages. The `jq-smoke` profile adds four Boolean filters to these 100 cases. |
| [check.rs](../../../crates/core/examples/bench_musenalm/check.rs) | Establishes the expected results before measurement. It compares indexed and scan-only execution on counts, the entire sequence of matching row positions, and the requested page. It also checks diagnostic counters and prepares the checksum used by timed runs. |
| [measure.rs](../../../crates/core/examples/bench_musenalm/measure.rs) | Times four combinations for each query. Indexed and scan-only collections each run with a search callback that checksums hit identities and a delivery callback that also serializes each row to a byte counter. It records first-hit and total times, runs one warmup and takes the median of five measured repetitions. |
| [report.rs](../../../crates/core/examples/bench_musenalm/report.rs) | Turns build inventories, query requests, access routes, work counters and machine information into benchmark JSON. It converts durations to milliseconds. Look here to interpret a report field and in the measurement code to see what work its timer includes. |
| [smoke.rs](../../../crates/core/examples/bench_musenalm/smoke.rs) | Runs the external `jq` program against the quick fixture and compares its results with Rust execution. It prepares records and query requests for the accompanying `smoke.jq` file and checks match counts and ordered page identities. |

### Release timings on Musenalm

Measured at `89c5a7ef6a` on an Apple M5 with Rust 1.100.0. Quick covers 100 cases over 2,778 records. Full covers 16 cases over 148,486 records. The example loads JSON, so these timings cover the Serde record reader and leave XML and HTML decoding unmeasured.

| Operation | Quick (ms) | Full (ms) |
| --- | ---: | ---: |
| Read and decode JSON files | 280.15 | 11,224.31 |
| Build indexes, automatic workers | 34.82 | 420.35 |
| Build indexes, one worker | 34.96 | 1,194.26 |
| Indexed search | 5.21 | 34.10 |
| In-memory scan | 15.69 | 289.05 |
| Indexed search with JSON delivery | 15.70 | 140.24 |
| In-memory scan with JSON delivery | 26.23 | 390.71 |

Loading is a single wall-clock measurement. Each build figure is the median of three builds over resident records. Each query figure sums the per-case medians across the workload. Delivery includes the search and serialization of the emitted rows.

## What each test file protects

| File | Behaviour exercised |
| --- | --- |
| [model/model.test.rs](../../../crates/core/src/model/model.test.rs) | Literal field names and array selection, empty versus populated keys, and exact decimal equality, ordering and limits. |
| [model/record.test.rs](../../../crates/core/src/model/record.test.rs) | Borrowed text and original row identity through Serde, custom readers and external buffers. Also covers nested values, depth limits, thread-local rows, long sort keys and propagation of serializer and visitor errors. |
| [helpers/decode.test.rs](../../../crates/core/src/helpers/decode.test.rs) | Borrowing unchanged input, owning expanded escapes, and the differences between XML references, HTML text and HTML attributes. |
| [ingestion.test.rs](../../../crates/core/src/ingestion.test.rs) | Forces workers to finish out of order and to fail in different segments. Checks that outputs keep their positions and the earliest failing segment is reported. |
| [index/index.test.rs](../../../crates/core/src/index/index.test.rs) | Checks shared slot coordinates, coverage, worker counts, invalid builds and scan fallback. A second text backend proves that two indexes for the same target can accept different terms and supply different record checks. |
| [storage/storage.test.rs](../../../crates/core/src/storage/storage.test.rs) | Supplies a test-only sorted-vector dictionary and exercises point lookups and forward and backward ranges against both dictionary implementations. |
| [storage/build.test.rs](../../../crates/core/src/storage/build.test.rs) | Compares the actual field and bigram postings produced by serial and parallel workers, segment by segment, with both dictionary implementations. |
| [storage/field.test.rs](../../../crates/core/src/storage/field.test.rs) | Injects a failed dictionary point read and verifies that the query reports the storage error before delivering a row. |
| [storage/bigram.test.rs](../../../crates/core/src/storage/bigram.test.rs) | Compares batched pair postings with a reference implementation, exercises bitmap and batch boundaries, and counts query-key preparation to catch repeated or unnecessary work. |
| [query/filter.test.rs](../../../crates/core/src/query/filter.test.rs) | Exercises parsed and deserialized queries, all comparison operators, array scopes, FTS and Boolean combinations, exact diagnostics and invalid inputs. |
| [query/query.test.rs](../../../crates/core/src/query/query.test.rs) | Exercises the query semantics directly, including missing fields, container equality, literal FTS, sorting, paging, exact totals and callback errors. Also covers stable ties across sort windows. |
| [query/postings.test.rs](../../../crates/core/src/query/postings.test.rs) | Compares field lookups and indexed sorts with scans, including precise numeric ranges, cross-segment ties, missing values and a container filtered out before sorting. |
| [query/fts.test.rs](../../../crates/core/src/query/fts.test.rs) | Checks that text postings narrow the candidates and that literal verification removes false positives. Compares indexed execution with scans for both conjunction orders and across different coverage and page sizes. |
| [query/diagnostics.test.rs](../../../crates/core/src/query/diagnostics.test.rs) | Checks actual work counters and scan reasons, sort choices, skipped work and index inventories. Shared keys count once across segments while each posting membership still contributes to its total. |
| [workload/workload.test.rs](../../../crates/core/examples/bench_musenalm/workload/workload.test.rs) | Ensures the quick benchmark contains exactly 100 uniquely named cases and retains the full workload. |
