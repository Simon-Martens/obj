# Build the first in-memory JSON index

Implement `json-index-v1` as a single Rust library. A collection borrows a slice of decoded JSON records and owns **many instances of one `Index` type**. Each instance indexes one configured field path or provides whole-record FTS. Indexes own their data across segments. The collection assigns segment boundaries and record slots so results from different indexes can be intersected directly.

The first version should answer three questions with measurements. How expensive is building each index? How much work does it save during a query? How quickly can the caller receive the results?

## Assignment and scope

The deliverable is a callable Rust library, its tests, and a release benchmark. Construct
queries directly in Rust. Expressions in this document and in the historical workload are
shorthand for typed test cases. The benchmark must neither parse those expressions nor link
the prototype parser. V1 has no filter-string entry point, lexer, parser, modifier registry,
or date syntax. Defer **every** field modifier, including `:lower`, `:length`, `:exists`,
`:?`, and type conversions. This applies to execution features too: do not recreate them
as typed modifier operations. Case-insensitive whole-record FTS is a property of an FTS term.
Structured comparisons always use the original JSON values.

On explicit assignment, follow the task workflow in [the AI README](../README.md).
Use the original checkout to read the human rules and the authoritative task. Implement in
the integration worktree. The sibling `objekte` checkout supplies reference code and test ideas.
The new crate and its benchmark must build independently of that checkout.

## Planned commits

Make the following commits in order on `integration/json-index-v1`. Each commit builds on
the preceding one and includes tests for the behavior it introduces. Commit subjects below
are ready to use. Sections 1–5 define the contracts and fixtures referenced in the gates.

**Before commit 1.** On explicit implementation assignment, record the base SHA and the
task file's Git state in the active task copy as prescribed by the repository workflow.
Use the sibling worktree `../obj-integration-json-index-v1`. Read the human rules from
the original checkout, including untracked files.

| # | Commit subject | Changes to stage together | Verification before committing |
|---:|---|---|---|
| 1 | `Define JSON path selection and exact scalar keys` | Create the Rust library, manifest and lockfile. Implement literal key steps, explicit array traversal, scalar and container keys, and exact numeric ordering. | Test root selection, literal dots and colons, missing and empty values, repeated selections, numeric equivalence, large adjacent integers and numeric-limit errors. |
| 2 | `Execute typed queries against resident JSON` | Add the borrowed collection, typed AND terms, resident comparisons, literal FTS verifier, computed sort and callback delivery. This establishes the scan oracle. | Run the truth table and the worked fixture through scans. Check both AND orders, case modes, sort ties, pagination, exact totals and callback failure. |
| 3 | `Add a quick Musenalm benchmark for resident queries` | Build the fixture reader and typed workloads in the benchmark executable. Load the quick sample once. Exercise search and JSON delivery. Reuse this harness for subsequent checkpoints. | Run the quick release profile. Check input order, row identities, deterministic checksum, emitted bytes and separate load timing. Record the scan-only measurements in task memory. |
| 4 | `Build segmented field postings behind the storage interface` | Add checked segment coordinates, the single logical index type, field descriptors, dictionary construction, the memory backend and the test backend. | Run the same point and range read contract on both stores. Test zero records, a short final segment, duplicate values in a record and coverage of a record with a missing field. |
| 5 | `Execute field lookups and merge ordered results` | Connect exact scalar and range reads, container candidates, verification, scan fallback and ordered traversal to the query executor. | Compare full ordinal lists and pages against commit 2's resident path. Cross segment boundaries, test same-key ties in both directions, and exercise indexed and computed sorts. |
| 6 | `Use Unicode bigrams for whole-record FTS candidates` | Build the optional FTS instance over all string and number spans. Probe gram postings and verify candidates with the resident matcher from commit 2. | Run enabled/disabled parity, fold expansions, a one-scalar scan, repeated grams and the cross-span false positive in the worked fixture. Run the deterministic generated-record parity suite across segment sizes and term orders. |
| 7 | `Explain query routes and report actual index work` | Add build and inventory reports, route explanations, and opt-in execution observations. Instrument the same code paths used by normal queries. | Assert the worked fixture's exact input, verification, rejection and survivor counts in both term orders. Check skipped segments, scan reasons, empty-page timing and identical hits with diagnostics on and off. |
| 8 | `Complete full-corpus Musenalm benchmark coverage` | Extend the quick harness with the full profile, scan parity gates, seven count anchors, both sinks, repeated samples and machine-readable reports from section 5. | Run the quick profile and the full 148,486-record profile. Require every anchor, ordered-identity comparison and pagination check to pass before accepting performance samples. |
| 9 | `Record the JSON index baseline and implementation report` | Save the verified quick and full measurements under `docs/ai/generated/json-index-v1/`. Reconcile the latest task text into `docs/ai/done/json-index-v1.md` and append the implementation report with actual commit SHAs, commands, results and limitations. | Run the final gates below against the exact pushed implementation revision. Verify the reports name that revision, contain the raw samples and medians, and agree with the seven anchors. Review every staged path. |

**Gates and handoff.** Run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`
and `cargo test --all-targets` on each implementation commit's contents. From commit 3
onward, also run `cargo run --release --example bench_musenalm -- quick` after changes
to build, query, or delivery behavior. The final gates add
`cargo run --release --example bench_musenalm -- full`. Use fresh final measurements from
the pushed implementation revision for commit 9. Keep data loading outside timed samples.

Stage explicit paths, inspect the staged diff, and push immediately after each commit.
Confirm each push before continuing. In the original checkout's active task copy, record
the pushed SHA, checks run, results and next commit so another agent can resume. If a gate
reveals a defect after a commit was pushed, add a focused repair commit with its regression
test and rerun the affected gates. Record the actual history in the completion report.
After the report push succeeds, verify the implementation and report commits on the remote,
then apply the task-copy cleanup rules and retain the integration worktree for review.

## 1. Public surface and ownership

| Interface | Contract |
|---|---|
| `Settings { fields, auto_fts }` | The only collection settings. `fields` defaults to empty and `auto_fts` defaults to `true`. Reject duplicate paths. |
| `Collection::build(records, settings)` | Borrow `&[serde_json::Value]` and build the collection in one pass over the records. The resulting collection is immutable. |
| `collection.indexes()` | Describe each logical index, its field path or whole-record scope, supported operations, segment coverage, and available sort order. |
| `collection.execute(query, emit)` | Run a typed query and emit borrowed hits. A hit contains the input record ordinal and `&Value`. Return the exact total and the emitted count. |
| `collection.explain(query)` | Show the terms in execution order, the access method for each, and the reason for each scan. An optional diagnostic execution adds actual work counters. |

- Use a typed query containing an **ordered list of AND terms**, one optional sort field and direction, offset, and optional limit. An empty term list selects every record. A zero limit returns the exact count and emits nothing.
- Paths consist of literal object-key steps and explicit array-element steps, written `[*]` below. The empty path selects the JSON root. An array stays a value until a path selects its elements. A key containing a dot remains addressable as one literal key.
- Use 4,096 records per segment as an internal default. A segment is a contiguous input range with `u32` local slots. Compute the record ordinal from the segment base and slot. Small internal segment sizes are available to tests. A freshly built field index covers every slot in its declared segments, including records where the path is missing.
- Deliver the typed library and benchmark executable. Leave the text query parser, compound physical indexes, file loaders, schema inference, persistence, updates, adds, and deletes for later versions.

### Typed request vocabulary

Use the following data model as the interface contract. Constructor names may follow Rust
conventions. Each row describes the complete v1 vocabulary at that boundary.

| Type | Contents |
|---|---|
| `Path` | Ordered steps `Key(String)` and `Each`. Compare paths by their steps. |
| `Term::Compare` | Path, one of `Eq, Ne, Lt, Le, Gt, Ge`, and a JSON literal. |
| `Term::Fts` | Nonempty literal text and case mode, either sensitive (default) or insensitive. |
| `Query` | Terms in caller order, optional single-path sort with direction, offset and limit. |
| `Hit` | Original ordinal and a borrow of the resident JSON record. |
| `QuerySummary` | Exact count across all segments and number of successfully emitted hits. |

For example, construct two `Compare` terms on `[Key("year")]`, first `Ge(1800)` and then
`Lt(1850)`. Construct array membership as `Compare([Key("language"), Each], Eq, "ger")`.
Construct equality against an empty array as `Compare([Key("language")], Eq, [])`.
There is no higher-level Boolean tree in v1. A key containing a colon or dots is a legal
literal JSON property name. A string such as `"2026-11-28"` has ordinary string equality and
lexicographic ordering throughout the system.

### Module boundaries and build sequence

| Owner | Inputs | Outputs and responsibility |
|---|---|---|
| Model | Borrowed JSON, typed paths and literals | Select terminal values, construct exact number keys, define structural equality. |
| Segmentation | Input ordinal and record count | Checked conversion between ordinal and (segment, local slot), including a short final segment. |
| Index | Configured target, selected values or FTS spans | Turn values into keys and translate supported terms into exact or candidate lookups. |
| Storage | Keys and local slots during build | Seal each segment's postings and provide point and ordered-range reads. |
| Query | Terms, index descriptors, resident records | Bind once, select a route, execute, verify, sort and deliver. |
| Diagnostics | Actual build and execution events | Summarize work with the same term and segment identifiers used by the executor. |

Validate settings before constructing dictionaries. Build the descriptor list in settings
order, followed by whole-record FTS when enabled. Visit records in input order. For each
record, project each configured path and walk FTS spans once if enabled. Seal each index's
current segment at its boundary and then seal the final partial segment. Empty input has zero
segments. A failed build returns an error and exposes no partially built collection. Borrowed
records outlive the collection. Query scratch and diagnostic observations belong to a single
execution. Use checked bounds and explicit traversal stacks for nested JSON.

## 2. What an index stores

**Field indexes.** Use one ordered dictionary per field and segment. A dictionary maps a `ScalarKey` to the set of local record slots containing that key. A record appears once in each posting, even if a wildcard selects the same value repeatedly.

| Selected JSON value | Stored key |
|---|---|
| `null` | `Null` |
| `false`, `true` | `Bool(false)`, `Bool(true)` |
| Number | `Number` with a normalized exact decimal key |
| String, including `""` | `String` containing its exact decoded text |
| Array | `EmptyArray` or `NonEmptyArray` |
| Object | `EmptyObject` or `NonEmptyObject` |
| Path selects nothing | No dictionary entry for that record |

This representation answers `field = []`, `field = {}`, and `field = ""` exactly. A nonempty container key identifies its shape. Equality against a particular nonempty array or object uses the shape posting for candidates and verifies structural equality against the resident JSON. Arrays compare in element order, objects by keys and values, and nested numbers use the same numeric equality as top-level numbers.

Use exact numeric comparison for postings, scans, and sorting. `1`, `1.0`, and `1e0` compare equal, as do `-0` and `0`. Adjacent integers above `2^53` remain distinguishable. Adapt the prototype’s bounded decimal parsing and comparison directly. Return an explicit error for an unsupported numeric limit. Date-looking strings remain strings.

**Whole-record FTS.** Build one optional index per collection. Walk every nested string and number, including scalar roots and array members. Strings contribute their decoded text. Numbers contribute the textual representation available from the resident `serde_json::Number`. Object keys, booleans, and null contribute no text. Each value is a separate searchable span.

Store adjacent pairs of Unicode scalar values after full non-Turkic case folding. Reset the pair at every value boundary. Each pair maps to record slots. Store no positions, skip-grams, concatenated document text, or duplicate folded strings. Intersect the query’s gram postings, then verify the literal against individual resident values. Preserve the prototype’s default case-sensitive literal search and permit case-insensitive search using the same index. A one-scalar folded needle uses a scan. Reject an empty FTS needle. Turning off `auto_fts` selects the same in-memory verifier for the whole query domain.

**Storage boundary.** Keep index logic responsible for extracting keys and deciding what a lookup proves. Give it a small internal storage interface for build-time insertion, exact-key reads, and ordered key-range visits. Use `BTreeMap` dictionaries and Roaring slot postings in the first backend. The planner and executor consume logical slot sets and ordered results. A small test-only backend must pass the same lookup contract to demonstrate that the physical representation can be replaced.

The old library used length postings for `:length` comparisons and reused them to infer array presence and emptiness. V1 omits length comparisons and length postings. Missing selections and empty containers are distinguished during ordinary JSON comparisons by the keys above. Keep the resident JSON as the only record payload. [Prototype length behavior](/Users/simon/source/objekte/docs/filter-grammar.md#filter-grammar)

## 3. Query execution and delivery

1. **Bind terms in supplied order.** Support exactly the comparisons and FTS terms listed in the typed request vocabulary. Comparisons over `[*]` mean *any selected occurrence matches*. An empty selection satisfies none of the value comparisons, including inequality. A missing field and a present JSON null therefore give different results for equality against null. Range comparisons require matching JSON types.
2. **Choose a route by capability.** Each term on a segment has one of three routes: `Exact`, `Candidates`, or `Scan(reason)`. An indexed lookup with no matching key is exact and empty. An unindexed path, unsupported index operation, or uncovered segment takes the scan route. Use a scan for inequality in v1. This avoids accidentally treating “any value differs” as the complement of “any value equals.”
3. **Evaluate left to right within each segment.** Start with the segment’s slots. Intersect exact results with the survivors. For candidate results, intersect and immediately verify the survivors against resident records. For a scan, evaluate the term directly on the survivors. Index lookup takes the term and segment identifier. It receives no previous-term mask. There is no estimation, term reordering, or selectivity-based dispatch.
4. **Deliver in a defined order.** The default is input ordinal. Support ascending and descending sort on one single-valued scalar path. Ascending order is `null`, booleans, numbers, then strings, with strings compared by UTF-8 bytes. Descending reverses present values. Missing sorts last in either direction, and input ordinal breaks ties. Use ordered dictionary traversal and merge segment streams when the field index offers order. Otherwise compute sort keys once for matching records. Reject wildcard sorts and matched container-valued sort keys before emitting a partial page.
5. **Apply pagination after ordering.** Emit borrowed records through the callback without building a second collection of JSON values. Preserve the exact total for every page. Propagate callback failure to the caller.

For example, `entries.year = 1808 && FTS("Goethe")` first obtains exact year matches, then verifies surviving text candidates. Reversing the supplied terms reverses the work and preserves the resulting records. Removing the `year` index changes the first route to a scan and preserves the results again. All three behaviors must be visible in diagnostics.

### Selection and route decision table

A key step on an object visits the named property if present. A wildcard step on an array
visits each immediate element in order. A step applied to any other type yields zero
selections. Finishing the path selects the current node, including null or an empty
container. For `Ne`, different JSON types differ. For ranges, a selected value of a
different type cannot match. A range literal other than a number or string is a request
error, even for an empty collection.

| Term on the current segment | Route | Implementation rule |
|---|---|---|
| Field comparison on an unconfigured path or uncovered segment | Scan | Run the predicate on resident survivors. |
| Eq, scalar or empty container on a covered path | Exact | Read a single key. A missing key yields zero matches. |
| Eq, populated array or object on a covered path | Candidates | Read the shape key, then check complete JSON equality for each surviving candidate. |
| Lt, Le, Gt, Ge on a covered path | Exact | Union postings in the matching key type and interval, respecting open and closed bounds. |
| Ne, including on a covered path | Scan | Test whether any actual selection differs from the literal. |
| FTS with index enabled and at least two folded scalars | Candidates | Intersect adjacent-gram postings, then verify each surviving record. An absent gram yields an empty set. |
| FTS disabled or fewer than two folded scalars | Scan | Use the same span matcher directly on resident survivors. |

Bind every term and validate the sort path before looking for hits. A failed index read is
an error. An unavailable access method is a normal scan decision. A callback error ends
delivery immediately and propagates to the caller. An unsuccessful execution never reports
a successful exact total.

For indexed sort, advertise ordered access for a non-wildcard field when all selected values
are scalar across its covered segments. Give ties ascending ordinals in both directions.
Emit missing matches last using the matched slots that have no posting. If full ordered
coverage is unavailable, compute sort keys for all matches before delivery. Only a container
in the matched set invalidates a computed scalar sort. Offset beyond the total produces an
empty page. Compare offset and remaining counts without overflowing on a large limit.

### Worked acceptance fixture

Build these five records in order, using two records per segment in the test. Configure
`tag`, `tag[*]`, and `year`. Enable automatic FTS.

| Ordinal | Resident JSON |
|---:|---|
| 0 | `{"year":1808,"tag":["ger","ger"],"a":"ab","b":"bc"}` |
| 1 | `{"year":1808,"tag":[],"title":"abc"}` |
| 2 | `{"year":1810,"tag":null,"title":"abc"}` |
| 3 | `{"tag":"","title":"else"}` |
| 4 | `{"title":"else"}` |

- `tag = []`, `tag = null`, and `tag = ""` return ordinals 1, 2, and 3 respectively.
  Ordinal 4 matches none of them. `tag[*] = "ger"` returns ordinal 0 once.
- `year = 1808` followed by FTS `abc` returns ordinal 1. The year term retains two records.
  In their segment the gram lookup yields ordinals 0 and 1. Verify both. Ordinal 0 fails
  because the literal crosses spans. Later segments have zero year matches and skip FTS.
- Reverse the terms. FTS now verifies three candidates and retains ordinals 1 and 2. The
  year term retains ordinal 1. Both orders return the same hit and different work counters.
- Sort all records by descending year. Expect ordinals `[2, 0, 1, 3, 4]`. Offset 1 and
  limit 2 deliver `[0, 1]` and report total 5. Repeat without a year index.
- Turn automatic FTS off. Repeat both conjunctions. The FTS route changes to a scan and
  the hit identities remain identical. Only the harness or test changes the settings.

## 4. Diagnostics and code reuse

Provide typed diagnostics with a JSON representation in the benchmark. Keep detailed observations opt-in and outside normal timed runs.

| Report | Required observations |
|---|---|
| Build | Record and segment counts, total build time, field-index construction time, FTS construction time, and finalization time. |
| Index inventory | Field or FTS scope, coverage, sort capability, distinct keys or grams, total posting memberships, and payload bytes. Label the byte measure precisely, such as key bytes plus serialized bitmap bytes. Report process peak RSS separately. |
| Query | Term order, chosen index or scan reason, input slots, index hits, candidates checked, candidates rejected, records scanned, and surviving matches per term. Include sort route, exact total, emitted count, time to first emitted hit, and total time. |

These counters answer the original specificity question with observed work. A text query that admits 10,000 candidates and verifies 12 matches should expose both numbers. Diagnostics should accumulate counts without retaining per-record traces.

### Counter definitions

For each executed (term, segment), `input_slots` counts survivors immediately before the
term. `index_hits` counts the raw unique slots produced by a lookup before intersecting
with survivors. `candidates_checked` counts surviving slots sent to the resident verifier
on a candidate route. `candidates_rejected` is the number of those checks that fail.
`records_scanned` counts resident predicate evaluations on a scan route. `output_slots`
counts survivors after that term. An exact lookup does zero resident predicate evaluations.
An empty survivor set short-circuits the remaining terms for that segment. Mark such
terms skipped and charge no lookup work. Aggregate counts by summing segment observations.
Report time to first hit as absent for an empty page. Do not time individual keys or hits.

Use `../objekte` at revision `1f0d7ab36c` as the reference.

| Reuse or adapt | Leave in the prototype |
|---|---|
| `ScalarKey` as the dictionary model, exact decimal normalization/comparison, and numeric regression cases. Use the exact decimal path for fractional literals. [Scalar keys](/Users/simon/source/objekte/crates/core/src/index/traits/posting.rs) · [Decimal code](/Users/simon/source/objekte/crates/core/src/model/decimal.rs) | Temporal and ID variants, float-first decimal parsing, selection summaries, length dictionaries, and legacy completeness flags. |
| Unicode folding, pair encoding, and tests for folding expansions. [Folding](/Users/simon/source/objekte/crates/core/src/adapter/helpers/case_fold.rs) · [Gram encoding](/Users/simon/source/objekte/crates/core/src/index/traits/text.rs) | ASCII index mode, skip-gram tables, specialized build pipelines, and storage placement machinery. |
| Relevant work-counter meanings, diagnostic distinctions, real workload predicates, and independent expected counts. [Query observations](/Users/simon/source/objekte/crates/core/src/query_diagnostics/trace.rs) · [Musenalm workload](/Users/simon/source/objekte/crates/cli/benches/musenalm_queries.json) | Provider registries, cost models, inference, query caches, file lifecycle, publication, and the old benchmark runner. |

Use Rust 2024. The proposed direct dependency set is `serde_json` with `arbitrary_precision`, `roaring`, and `unicode-casefold`, using the versions already exercised by the prototype and committing the new lockfile. This is the plan’s narrow exception to the TigerStyle dependency guidance. Organize the crate by model, index, storage, segmentation, query, and diagnostics. Document structs and difficult invariants. Put tests in separate `.test.rs` files. Read the human rules from the original checkout because two are currently untracked. [Human coding rules](../../human/coding_style.md)

## 5. Tests, benchmark, and completion

**Implement in four checkpoints:** resident JSON scan semantics and result delivery, segmented field postings, Unicode FTS, then diagnostics and full-corpus benchmarking. Keep the scan evaluator available to tests and benchmarks as a reference throughout.

### Checkpoint exit criteria

1. **Resident reference.** Start with an empty field list and automatic FTS off. Get typed
   selection, comparisons, literal text matching, sorting, pagination and callback error
   tests passing using resident data. Keep this path independently callable by the harness
   by building a collection with both index sources turned off.
2. **Field indexes.** Implement shared coordinates, the storage contract, field dictionary
   construction, exact ranges, structural candidates and ordered access. Differentially
   compare all outputs to checkpoint 1. Prove that the alternate test store needs no
   planner or executor changes.
3. **FTS.** Add the single whole-record target. Exercise repeated grams, cross-span false
   positives and Unicode folds that expand to multiple scalars. Show enabled/disabled
   parity for case-sensitive and insensitive queries.
4. **Diagnostics and benchmark.** Check route counts with the worked fixture, run both
   release profiles, and report build, search and delivery separately. The handoff includes
   the invocations, machine/toolchain, raw samples, medians and correctness outcomes.

**Required tests**

- Use a hand-written truth table for missing, null, `""`, whitespace, `[]`, `{}`, populated containers, zero, and false. Include `a` versus `a[*]`, `[null]`, repeated values, nested arrays, literal dotted keys, and scalar roots.
- Add scope regression cases for literal keys such as `"name:lower"`, `"a.length"`, and
  `"year:date"`. Construct paths using a single key step. Confirm direct equality on
  `"ABC"` does not match `"abc"`, ISO-looking data stays text, and a quoted number differs
  from a JSON number. Use the typed API for these tests and for benchmark cases.
- Test decimal equality and order across alternative spellings, fractions, negative values, large adjacent integers, and resource-limit errors. Test structural equality with different object key orders and different array element orders.
- Test FTS on unconfigured fields, nested numbers, Unicode folding expansions, repeated grams, one-character queries, and disabled automatic FTS. Use `{"a":"ab","b":"bc"}` with needle `abc` to prove that a gram candidate can be rejected at verification.
- Compare complete ordered record ordinals and pages against forced scans on deterministic generated JSON. Vary configured paths, FTS on/off, term order, and segment size. Cover empty collections, segment boundaries, mixed types, missing sort keys, ties, zero limits, offsets beyond the end, and callback failures.
- Assert diagnostic routes and exact counters on small fixtures. Include an exact posting with zero record checks, a missing index that scans, and an indexed field whose inequality comparison scans. Run the storage contract against both the production backend and the test backend.

**Benchmark**

Provide `cargo run --release --example bench_musenalm -- quick` and `... -- full`. The quick profile uses the first 512 filename stems per collection in sorted order, or all records for smaller collections. The full profile loads **all seven collections and keeps all 148,486 decoded records resident** before starting index construction. File reads and JSON decoding belong only to the harness and get their own elapsed time. The checked-in corpus contains 193,297,230 bytes of source JSON.

Use a fixed field list covering `places.fictional`, `agents.edit_state`, `series.frequency`, `entries.year`, `entries.language[*]`, `contents.numbering`, `contents.entry`, and `items.public`. Leave `pages` with automatic FTS alone. Exercise exact hits and misses, a range, array membership, an unindexed field, both orders of a conjunction, Unicode FTS, numeric FTS, and sorted and unsorted pages.

Translate the seven count anchors below to typed queries. Add these cases to the same small
workload so each required execution path has a reproducible input:

| Case | Request |
|---|---|
| Unindexed field | Places, exact `name = "Heilbronn"`. |
| Conjunction order | Entries, equality on year 1808 and insensitive FTS `Goethe`, in both term orders. |
| Unicode scan | Agents, insensitive literal FTS `ü`. |
| Numeric text | Contents, sensitive literal FTS `1808`. |
| Indexed order | Contents, all records ordered by `numbering` descending, offset 10, limit 50. |
| Computed order | Places, all records ordered by unindexed `name` ascending, offset 10, limit 50. |
| Delivery | Contents, input order, once with limit 50 and once with all rows. |

Record three fresh index builds over the same resident input, dropping each previous build. For queries, report a warm-up and five measured repetitions. Measure search with an ordinal-checksum sink and end-to-end delivery with a sink that serializes borrowed JSON and counts bytes. Run correctness comparisons and detailed diagnostics separately. Save raw samples, medians, settings, corpus identity, toolchain, and revision. The first run establishes the performance baseline.

**Full-corpus correctness anchors** independently checked against the current fixture:

| Query | Expected records |
|---|---:|
| Places, `fictional = false` | 203 |
| Entries, `year = 1808` | 60 |
| Entries, `year >= 1800 && year < 1850` | 3,308 |
| Entries, `language[*] = "ger"` | 4,922 |
| Contents, `numbering > 1 && numbering < 2` | 66 |
| Items, `public = true` | 0 |
| All collections, case-insensitive whole-record FTS `Goethe` | 541 |

### Benchmark protocol

Use filename stem order within each collection for both profiles. Keep a harness-owned table
mapping ordinals to (collection name, filename stem). The all-collections FTS case runs one
collection query at a time in lexical collection-name order and sums counts. Require full
ordered identity parity against the resident scan for every workload case before taking
timings. For paged cases check the exact total, full order before paging, and delivered page.
The scan oracle uses the same immutable inputs, with no field or FTS indexes. The hand-checked
fixture and corpus anchors also check semantics shared by both paths.

Keep file enumeration, reads, JSON decoding, scan-oracle passes and diagnostic passes out
of index-build and query measurements. For a build sample, start the clock with all records
resident and stop after all seven collections have been built. Drop the previous indexes
outside the measured interval. For a search sample, consume the results and record a
repeatable ordinal checksum. For a delivery sample, serialize the borrowed hits' JSON
values into a counting writer and record rows and bytes without disk output. Retain the
same query order and pagination across repetitions. Report machine-readable results with
profile, case identifier, sink, repetition, elapsed time, rows and checksum or bytes.
Record OS peak RSS for the process separately from logical index payload sizes.
Treat an identity, count, order, or diagnostic invariant mismatch as a failing run.
Timing differences on this first baseline are measurements, with no invented pass threshold.

Completion requires `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --all-targets`, and successful quick and full release benchmarks. Compare complete ordered identities against the resident scan oracle before accepting timings. Deliver the implementation, benchmark results, and completion report on `integration/json-index-v1` under the repository workflow.

## Implementation report

Completed 2026-11-28 on `integration/json-index-v1` from base `bc7028e8c0`.
The measured implementation revision is `2a184e9ecdb93d1773c5f6885200b66a90f82afb`.
The base commit records the task and human guidance that the user asked to push before
implementation. Work took place in the sibling `../obj-integration-json-index-v1` worktree.

### Delivered

- The `obj` library borrows decoded JSON and evaluates typed conjunctions in caller order.
  Exact decimal and structural comparisons share their rules with the resident scan.
  Queries return exact totals and deliver borrowed records in ordinal or scalar sort order.
- One logical index owns each field or whole-record text target across 4,096-record segments.
  The storage interface supports point reads and bidirectional ordered cursors. The tests
  run queries with both the production B-tree and the alternate sorted-vector backend.
- Unicode adjacent bigrams restrict literal FTS to candidates for resident verification.
  Unsupported comparisons, uncovered segments, disabled FTS and short needles use resident
  scans. Explanations and optional diagnostics report the route, coverage and observed work.
- The Musenalm harness loads the records before measuring index construction. It checks
  complete ordered identities, pages and diagnostic counters before measuring search and
  JSON delivery in indexed and scan modes.

### Implementation commits

| Commit | Checkpoint |
| --- | --- |
| `ab9ca5da91` | JSON paths and exact scalar keys |
| `598351808a` | Typed resident queries and borrowed delivery |
| `f8f321cb65` | Quick scan benchmark |
| `a19b082881` | Segmented dictionaries and storage contract |
| `0748202647` | Field lookup and ordered segment merge |
| `ff1525271e` | Unicode whole-record candidates |
| `c6d2b371f8` | Build and query diagnostics |
| `2a184e9ecd` | Full-corpus benchmark and parity gates |

### Validation and baseline

`cargo fmt --check`, `cargo clippy --all-targets --locked --offline -- -D warnings` and
`cargo test --all-targets --locked --offline` passed at each implementation checkpoint.
The final suite passed 29 tests. Both release profiles also passed from the pushed revision.

```sh
cargo run --release --locked --offline --example bench_musenalm -- quick
cargo run --release --locked --offline --example bench_musenalm -- full
/usr/bin/time -l target/release/examples/bench_musenalm quick
/usr/bin/time -l target/release/examples/bench_musenalm full
```

Apple M5, aarch64 macOS with Darwin 27.2.0, Rust and Cargo 1.100.0. Both profiles passed
all 16 workloads for ordered identities and pages. The full run passed all seven count
anchors. Each build median uses three builds over the same resident records. Each search
or delivery median uses five timed samples after a warm-up. The baseline includes a
resident scan in the same executable because the base revision had no Rust implementation.
Raw observations, settings, corpus hashes and timing samples are in the benchmark reports.
[Quick benchmark](../generated/json-index-v1/quick.json) ·
[Full benchmark](../generated/json-index-v1/full.json)

| Profile | Resident records | Source JSON bytes | Load and decode | Median build | Process peak RSS |
| --- | ---: | ---: | ---: | ---: | ---: |
| Quick | 2,778 | 6,147,386 | 155 ms | 78.3 ms | 75,038,720 bytes |
| Full | 148,486 | 193,297,230 | 2,910 ms | 2,300 ms | 1,059,733,504 bytes |

| Full profile case | Indexed median | Scan median |
| --- | ---: | ---: |
| Year equality, search | 0.00133 ms | 0.382 ms |
| Whole-record Goethe, search | 17.5 ms | 311 ms |
| Numbering sort and 50-row page, search | 0.0113 ms | 34.3 ms |
| All contents, JSON delivery | 79.8 ms | 79.9 ms |

The full FTS diagnostics counted 2,582 Goethe candidates, 2,041 rejected at verification
and 541 matches. The full index inventory counted 62,104,099 bytes of logical keys and
portable serialized Roaring postings. The process peak also includes resident decoded JSON,
allocator overhead, and benchmark scratch.

### Implementation choices and worktree

The build uses the three direct dependencies in the task and Rust-owned allocations for
immutable indexes and per-query scratch. Traversal stacks grow with encountered JSON depth.
Queries compute the full match count before delivery because every page includes an exact
total. The baseline covers the local macOS environment. Timing thresholds can be set after
comparable measurements on later revisions.

A single agent implemented and verified all checkpoints. The retained integration worktree
uses sparse checkout with the source, documentation, benchmark harness and full Musenalm
fixture. The local active task copy is removed after verification of the report push.

### Workspace layout correction

On 2026-11-28, commit `88bb723198` moved the library and its tests to `crates/core`.
Cargo resolves the package as `obj-core` and the Rust crate as `obj_core`. The repository
root is a Cargo workspace. The Musenalm example in `crates/core/examples/bench_musenalm`
reads and decodes the checked-in fixture before handing records to the library. This
layout leaves room in the workspace for separate loader crates.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
cargo test --workspace --all-targets --locked --offline
cargo run --release --locked --offline -p obj-core --example bench_musenalm -- quick
cargo run --release --locked --offline -p obj-core --example bench_musenalm -- full
```

Formatting, Clippy, and all 29 tests passed. The quick profile ran from both the workspace
root and `crates/core`. Both profiles matched the earlier baseline for corpus identity,
ordered results, pagination, and diagnostic counters across 16 workloads. The full run
passed all seven count anchors. Median build time was 76.8 ms on the repeated quick run and
2,440 ms on the full run, compared with 78.3 ms and 2,300 ms in the archived baseline. The
first quick rerun measured 109.5 ms. The archived samples identify the original revision.

### Hundred-case quick benchmark and jq verification

On 2026-11-28, `6eee4aebda` expanded the quick profile from 16 to 100 cases by adding
12 cases per Musenalm collection. The 16-case full profile retains its seven corpus count
anchors. Commit `f8140bb801` added the `jq-smoke` mode to the Musenalm example.

The smoke mode passes the original quick-sample JSON files to jq in filename order. jq
evaluates the typed predicates, sorts, and pages using its own operators. For case-insensitive
text it applies the Unicode case-fold table used by the crate. The comparison checks exact
totals, complete ordered identities, and delivered pages for all 100 cases. The all-collections
Goethe query runs once per collection, giving 106 collection-level comparisons.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
cargo test --workspace --all-targets --locked --offline
cargo run --release --locked --offline -p obj-core --example bench_musenalm -- quick
cargo run --release --locked --offline -p obj-core --example bench_musenalm -- jq-smoke
cargo run --release --locked --offline -p obj-core --example bench_musenalm -- full
```

All 30 tests and both benchmark profiles passed on the Apple M5 test host. jq 1.8.2
agreed on all 106 comparisons over 2,778 records. The original 16 queries reproduced
their earlier counts, result order, pages, and diagnostic work counters. Median index build
time was 78.1 ms for the quick sample and 2,500 ms for the full corpus. On the quick sample,
case-insensitive Goethe search checked 233 candidates and returned 12 records. Median
search time was 1.93 ms indexed and 7.18 ms by scan. The retest measured `f8140bb801` in
the existing `integration/json-index-v1` worktree.

### Benchmark timing units

Benchmark JSON and the archived baselines express durations in fractional milliseconds
using `_ms` fields. This applies to loading, build samples, diagnostic phases, first-hit
times, query samples, and medians. Archived durations retain their original precision.

Formatting, Clippy, all 30 tests, both release profiles, and all 106 jq comparisons passed.

### Review fixes for comparisons and inventory

Commit `72da30c213` fixes resident equality and inequality comparisons between an
out-of-range number and a nonnumeric literal. Numeric comparisons still enforce the
decimal limits. The inventory now counts each distinct field key or Unicode bigram once
across all segments. Posting memberships and payload bytes sum the physical segment
entries. The archived baseline uses the earlier segment-local key counts.

Both regression tests reproduced the review findings before the fixes. Workspace
formatting, Clippy with warnings denied, and all 32 tests passed. The release quick
benchmark passed 100 cases, jq matched all 106 collection queries, and the full
benchmark passed 16 cases and all seven count anchors over 148,486 records. Median
build times were 77.4 ms for quick and 2,318 ms for full.

### Static ingestion and Unicode skip-1 bigrams

On 2026-11-28 the approved follow-up extended the adjacent-only FTS specification
to include skip-1 postings. On `integration/json-index-v1`, commit `dea27988fc`
replaced dynamic insertion with concrete segment writers for both field and text
indexes. Each segment moves its completed dictionaries into boxed readers. Commit
`c48e9d7a4a` added skip-1 keys using bit 42 of the existing Unicode pair encoding.
Ingestion and query preparation share the same span-local rolling window. Each
query prepares its distinct tagged keys once and verifies surviving records.

Release measurements used the checked-in Musenalm corpus on an Apple M5 with
Rust 1.100.0. The quick profile covers 2,778 records and 100 cases. The full profile
covers 148,486 records and 16 cases. Build time is the median of three ordinary
builds. Field and FTS times sum the instrumented phases from a separate build.
Search time sums the per-case indexed search medians. Payload counts logical
key bytes and serialized Roaring bytes across all indexes.

| Profile | Implementation | Build ms | Field ms | FTS ms | Payload bytes | Candidates checked | Search ms |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Quick | Baseline `5d0fd88270` | 75.71 | 0.89 | 76.32 | 1,501,729 | 2,566 | 7.49 |
| Quick | Static writers | 73.33 | 0.86 | 74.84 | 1,501,729 | 2,566 | 7.49 |
| Quick | Static writers and skip-1 | 138.72 | 1.06 | 139.26 | 3,136,985 | 1,960 | 5.93 |
| Full | Baseline `5d0fd88270` | 2,296.25 | 107.97 | 2,259.91 | 62,104,099 | 14,012 | 54.78 |
| Full | Static writers | 2,378.06 | 90.89 | 2,245.22 | 62,104,099 | 14,012 | 53.46 |
| Full | Static writers and skip-1 | 5,038.20 | 100.22 | 4,992.32 | 125,384,547 | 4,525 | 39.52 |

Static ingestion alone produced mixed build timings across the two profiles.
Adding skip-1 increased full-corpus FTS posting memberships from 28,623,769 to
58,900,337. The added insertion work shows up in the FTS build phase. Full build
samples with skip-1 were 5.02, 5.04 and 10.01 seconds. For the all-collections
Goethe query, candidates dropped from 2,582 to 1,262 and indexed search time
went from 17.48 ms to 10.70 ms.

Validation in the integration worktree used the following commands.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
cargo test --workspace --all-targets --locked --offline
cargo run --release --locked --offline --example bench_musenalm -- quick
cargo run --release --locked --offline --example bench_musenalm -- full
cargo run --release --locked --offline --example bench_musenalm -- jq-smoke
```

All 34 tests passed. The skip-1 candidate regression reproduced on the
adjacent-only build and passed on both backends after the change. All three
stages matched scan order and pages in both profiles and passed the seven full
count anchors. The final jq check matched all 106 collection queries.

### Prototype Unicode bigram construction

Commit `caf9646395` ports the Unicode bigram builder from Objekte `1f0d7ab36c`
into `crates/core/src/index/bigram.rs` on `integration/json-index-v1`. It accumulates
separate adjacent and skip-1 bit masks over 64 record slots, groups the blocks by
pair and slot, and builds ordered Roaring postings in two hash dictionaries. The
single-threaded collector converts the blocks directly within each V1 segment.
Query preparation uses the same pair encoding and probes the shortest postings first.
Field ingestion continues to use the dynamic store restored in `2390e7c099`.

The Musenalm release benchmark ran on an Apple M5 with Rust 1.100.0. Each
ordinary build sample starts after all seven collections have been read and decoded.
The quick and full profiles use the same settings as the preceding revision.

| Profile | Records | Previous median | Port samples | Port median |
| --- | ---: | ---: | --- | ---: |
| Quick | 2,778 | 147.43 ms | 34.18, 34.00, 33.96 ms | 34.00 ms |
| Full | 148,486 | 4,600.54 ms | 1,114.00, 1,118.13, 1,109.39 ms | 1,114.00 ms |

A separate temporary release harness compared the port with the prototype's
single-worker Unicode FTS builder on the same decoded records, span traversal,
and 4,096-record segmentation. It compared every key and sorted slot list in each
segment and matched all 58,900,337 memberships. Three alternating FTS-only builds
per implementation gave medians of 1,077.42 ms for the port and 2,016.95 ms for
the prototype. These measurements include posting finalization.

Workspace formatting, Clippy with warnings denied, and all 35 tests passed.
The new posting-level test checks exact and partial 64-slot blocks, empty spans,
both backends, and Unicode folding expansions. The release quick and full
benchmarks preserved the previous inventories and per-term work counts, matched
ordered scan results and pagination, and passed the seven full count anchors.
The jq smoke test matched all 106 collection queries.

### Parallel whole-segment construction

Commit `87fdfb68be` on `integration/json-index-v1` adds scoped build workers to
the blocking collection API. Workers claim 4,096-record ranges from the resident
input, build field and FTS postings locally, and transfer sealed dictionaries in
segment order. A failed job closes dispatch. Already claimed jobs finish, and the
caller receives the earliest input-order error. `BuildOptions::max_workers` caps
concurrency per collection. A cap of one and single-segment builds run inline.
Diagnostics expose the worker count and elapsed build time separately from summed
worker phase durations.

Release measurements on the 10-core Apple M5 with Rust 1.100.0 timed complete
field-plus-FTS construction after loading and decoding the seven Musenalm
collections. Each timed build includes worker startup, sealing and ordered
assembly. The one-worker and automatically sized builds used the same resident
records in the same process.

| Profile | Records | One worker, three samples (ms) | Automatic, three samples (ms) | Median speedup |
| --- | ---: | --- | --- | ---: |
| Quick | 2,778 | 33.26, 32.88, 32.83 | 33.50, 33.16, 33.31 | 0.99× |
| Full | 148,486 | 1,118.97, 1,120.80, 1,113.74 | 374.22, 376.58, 375.17 | 2.98× |

Each quick collection fit in a single segment. The full corpus had 41 segments.
The 33-segment contents collection used 10 workers, entries and items used two
each, and the other four collections ran inline. The prototype's 439 ms
whole-segment reference timed FTS alone and dispatched segments from all seven
collections together. This benchmark builds each collection in turn.

Workspace formatting, Clippy with warnings denied, and all 40 tests passed.
The quick and full release benchmarks matched scan order and pages, the previous
inventories and per-segment query work, and all seven full count anchors.
The jq smoke run matched all 106 collection queries. The dispatcher tests forced
out-of-order completion and concurrent failures. Posting-level tests compared
serial and capped builds on both backends, including sort capabilities and a
partial final segment.
