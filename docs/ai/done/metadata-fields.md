# Task: Native Metadata `@record.*` and `@file.*` Fields in Filter & Sort

- **Task ID:** `metadata-fields`
- **Target Integration Branch:** `integration/metadata-fields`
- **Target Integration Worktree:** `../obj-integration-metadata-fields`
- **Base Revision:** `a841784933` (`main`)
- **Status:** Design locked — pending user authorization to start

---

## 1. Problem & Motivation

Currently [`crates/core/src/query/parser.rs`](../../../crates/core/src/query/parser.rs) only recognizes `@root` as a leading `@`-path and rejects all other `@...` identifiers (`Error::FilterSyntax`). As a result:

- Users cannot filter or sort on file or record metadata directly in the query language (`@file.size >= 4KB`, `@file.path ~ "data/series/"`, `@file.name ~ "001"`, `@record.id = "..."`, `@record.collection = "pages"`, `SORT BY @file.size DESC`).
- Nine Musenalm benchmark queries (`Q034`, `Q047`, `Q109`, `Q111`, `Q119`, `Q124`, `Q125`, `Q127`, `Q149`) still rely on custom client-side adapters in [`crates/loader-json/examples/bench_musenalm_json/adapter.rs`](../../../crates/loader-json/examples/bench_musenalm_json/adapter.rs) instead of running natively through `FileCollection::execute`.
- All of this metadata is **already resident in memory** inside `FileCatalog` (`id`, `ordinal`, `path`, `range`, `version: FileVersion { len, modified, created }`) — meaning metadata predicates and metadata sorts run with **zero source-file opens and zero JSON parsing**.

---

## 2. Locked Scope & Supported Metadata Paths

Unquoted leading `@` selects reserved metadata (except `@root`, which remains the JSON root selector). Bracket-quoted keys like `["@file"]` or `@root["@record"]` remain ordinary JSON data fields.

### `@record.*`
| Path | Logical Type | Source in `obj-core` | Notes |
| --- | --- | --- | --- |
| `@record.id` | String | `FileHit.id` (`FileCatalog`) | Exact `=` uses `catalog.metadata(id)` O(1) hash lookup (`Q034`, `Q047`) |
| `@record.collection` | String | `FileCollection::name()` | Replaces legacy `@collection.name`; whole-collection O(1) constant fold |
| `@record.ordinal` | Integer (`u64`) | `FileHit.ordinal` (logical input ordinal) | Always present |
| `@record.byte_start` | Integer (`u64`) | `FileHit.range.start` | Matches `Q111` (`@record.byte_start = 0`) |
| `@record.byte_end` | Integer (`u64`) | `FileHit.range.end` | — |
| `@record.byte_length` | Integer (`u64`) | `FileHit.range.end - FileHit.range.start` | Works with byte-size literals (`4KB`, `1MiB`) |

### `@file.*`
| Path | Logical Type | Source in `obj-core` | Notes |
| --- | --- | --- | --- |
| `@file.path` | String | Normalized relative path (see Step 3) | Matches `Q149` (`@file.path ~ "data/series/"`) |
| `@file.name` | String | Filename basename (`path.file_name()`) | Supports `=`, `!=`, `~`, `!~`, `~i`, `!~i`, `<`/`>` and `SORT BY` |
| `@file.size` | Integer (`u64`) | `FileHit.version.len` | Works with byte-size literals (`@file.size >= 4KB`, `Q109`, `Q127`) |
| `@file.modified` | Timestamp | `FileHit.version.modified` | Accepts Unix epoch integer seconds AND basic RFC3339 UTC strings (`"2026-01-01T00:00:00Z"`); richer temporal periods/macros deferred to the future Datetime task |
| `@file.created` | Optional Timestamp (`null` if absent) | `FileHit.version.created` | Supports `= null`, `!= null`, `:null`, and timestamp comparisons (`Q124`) |

### Locked Design Decisions
- **Non-file in-memory `Collection<R>`:** Reject queries containing `@record.*` or `@file.*` at bind/plan time with `Error::InvalidPredicate("metadata fields require a file-backed collection")`.
- **No external dependencies:** Minimal ~40-line zero-dependency RFC3339 UTC parser (`YYYY-MM-DDTHH:MM:SS[.fff]Z` / `±HH:MM`) for `@file.modified` / `@file.created`, designed to be cleanly superseded when the full Date/Time/Datetime task lands later.
- **No legacy `@collection.name` / `@repository.root`:** Replaced cleanly by `@record.collection`.

---

## 3. Architecture & Detailed Design

### Step 1: Metadata path representation (`crates/core/src/model/path.rs` & `crates/core/src/query/mod.rs`)
Introduce explicit `MetadataField` and `Target` enums so data paths and metadata fields can never collide:

```rust
/// Built-in metadata field evaluated against catalog/collection state rather than record payloads.
#[derive(serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum MetadataField {
    RecordId,
    RecordCollection,
    RecordOrdinal,
    RecordByteStart,
    RecordByteEnd,
    RecordByteLength,
    FilePath,
    FileName,
    FileSize,
    FileModified,
    FileCreated,
}

/// Target of a filter predicate or sort key: either a JSON data path or a built-in metadata field.
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq)]
pub enum Target {
    Data(Path),
    Metadata(MetadataField),
}
```
Keep `Path` for `Settings.fields` and `extract_field`; use `Target` in `Term::Predicate`, `Operand::Field`, and `Sort`.

### Step 2: Parser support (`crates/core/src/query/parser.rs`)
- Add `Parser::target()`:
  - Leading `@root` (followed by `.`, `[`, or delimiter) → `Target::Data(...)` (unchanged).
  - Leading `@record.<name>` or `@file.<name>` → `Target::Metadata(...)`; reject unknown names or trailing `.` / `[` steps with `Error::FilterSyntax`.
  - Bracket-quoted `["@file"]` / `['@record']` remains `Target::Data`.
- Existing `size_literal.rs` (`4KB`, `1MiB`) works automatically on `@file.size` and `@record.byte_length`.

### Step 3: Collection name & relative path root (`FileCollection` / `FileIndex` / `obj-cli`)
- Store optional `name: Option<Arc<str>>` and optional `path_root: Option<Arc<Path>>` on `FileCollection<L>`:
  - `FileCollection::with_name(name)` / `FileCollection::name(&self) -> Option<&str>`.
  - `FileCollection::with_path_root(root)` — when set, `@file.path` strips `root` (normalized forward-slash relative path, falling back to full path if outside `root`); for multi-collection workspaces (`FileIndex` / `obj.json`), `path_root` is the workspace/index root (so paths look like `data/series/001.json`, matching `Q149`); for standalone `FileCollection`, it falls back to `source_dir`-relative (or stored path if outside `source_dir`).
  - `FileIndex::build_collection` / `insert_collection` / `open` automatically set each collection's `name` from its map key and `path_root` from the workspace/index base when applicable.
  - `@file.name` always extracts `path.file_name()` as UTF-8 (lossy fallback for non-UTF-8 OS strings).

### Step 4: Planning & Zero-Scan Catalog Evaluation (`plan.rs`, `file_filter.rs`, `files.rs`)
1. **Whole-collection constant folding (`@record.collection`)**:
   - Evaluate `@record.collection <op> <literal>` once against `self.name()`.
   - Immediately produce `Evidence::Exact(Slots::all(count))` or `Evidence::Exact(Slots::default())`.
   - In a positive conjunction, a false `@record.collection` short-circuits every segment to empty in O(1) with 0 index lookups and 0 file scans.
2. **O(1) ID lookup (`@record.id = "..."`)**:
   - Look up matching ordinals via `FileCatalog::metadata(id)` (`by_id` hash map) and populate `Evidence::Exact(slots)` per segment in O(matches).
3. **Catalog-resident segment evaluation (`@file.*`, `@record.byte_*`, `@record.ordinal`, non-Eq `@record.id`)**:
   - Add `AccessRoute::Metadata` to `crates/core/src/diagnostics.rs`.
   - Evaluate metadata predicates inside `FileFilter::new` against `FileCatalog` (respecting `conjunction_input` so only surviving slots in a positive conjunction are tested!).
   - Result is always `Evidence::Exact(Slots)` with **0 file opens**.
4. **Metadata sorting (`SORT BY @file.size DESC`, `SORT BY @file.size DESC, name ASC`)**:
   - Add `SortRoute::Metadata` (pure metadata sort — 0 file opens!) and `SortRoute::MetadataPrefix` (primary key(s) from `FileCatalog`, only tied buckets overlapping `[offset..offset + limit]` opened to read data-field tie-breakers!).
   - For `Q127` (`fictional = false ; SORT @file.size DESC, name ASC`), primary ranking happens in RAM from `FileCatalog` and only tied-size buckets overlapping the page open source files.

### Step 5: Timestamp comparison (`@file.modified`, `@file.created`)
- Convert `SystemTime` to signed Unix nanoseconds (`i128`, negative before 1970-01-01).
- Accept:
  - Integer literals (interpreted as Unix epoch **seconds** → `secs * 1_000_000_000`).
  - RFC3339 string literals (`"2026-01-01T00:00:00Z"`, optional fractional seconds and `±HH:MM` offset) parsed via a small zero-dependency helper in `crates/core/src/query/timestamp.rs`.
- `None` for `@file.created` compares equal to `Literal::Null`, false for all range comparisons, and sorts last (consistent with missing/null data fields).

### Step 6: Diagnostics, CLI, and Benchmark Wiring
- Display `AccessRoute::Metadata` and `SortRoute::Metadata` / `MetadataPrefix` in `obj-cli` (`output.rs`, `tui/view.rs`).
- Wire `Q034`, `Q047`, `Q109`, `Q111`, `Q119`, `Q124`, `Q125`, `Q127`, `Q149` natively in `bench_musenalm_json/main.rs` and remove `adapter.rs` client-filter / client-compound-sort workarounds.

---

## 4. Recommended Commit Sequence

1. **Commit 1:** `MetadataField`, `Target`, parser support (`@record.*`, `@file.*`), `timestamp.rs`, `FileCollection::with_name` / `with_path_root`, `AccessRoute::Metadata` + unit/parser tests.
2. **Commit 2:** Zero-scan `FileCatalog` evaluation (O(1) `@record.id =`, O(1) `@record.collection`, conjunction-pruned catalog checks) + `SortRoute::Metadata` / `MetadataPrefix` + tests.
3. **Commit 3:** CLI/TUI integration + Musenalm benchmark native routing + validation & benchmark comparison.

---

## 5. Validation & Acceptance Criteria

- `cargo test --workspace --all-targets` passes, covering:
  - All 11 `@record.*` and `@file.*` fields with `=`, `!=`, `<`, `<=`, `>`, `>=`, `~`, `!~`, `~i`, `!~i`, `null`.
  - Quoted keys `["@file"]` / `["@record"]` targeting JSON data.
  - `@record.id = ...` O(1) lookup with duplicate IDs and tombstoned records.
  - `@record.collection` match/mismatch short-circuiting.
  - `@file.size >= 4KB`, `@file.name ~ "001"`, `@file.modified >= "2026-01-01T00:00:00Z"`, `@file.modified >= 1767225600`, `@file.created = null`.
  - `SORT BY @file.size DESC` (0 file opens) and `SORT BY @file.size DESC, name ASC` (only ties opened).
  - Error on plain in-memory `Collection<R>`.
- `bench_musenalm_json` runs with 0 `client filter` and 0 `client compound sort` routes remaining; all 150 queries verify cleanly.

## Implementation report

Completed on 2026-12-01 on `integration/metadata-fields`, based on `a841784933`. Implementation commit `a84f7eed1d` covers the core, CLI, TUI, tests, and Musenalm runner. The work used one integration branch and worktree at `/home/simon/source/obj-integration-metadata-fields`, retained for merge review.

All eleven fields bind as metadata in filters, field operands, and sort keys. The file planner folds collection predicates, uses the catalog ID map for exact IDs, and restricts catalog evaluation to surviving slots in positive conjunctions. Pure metadata ordering uses the catalog. Metadata prefix ordering evaluates payload tie-breakers for page-overlapping tied groups. File metadata can also participate in comparisons with payload fields. Quoted JSON keys retain their traversal semantics. Standalone JSON loaders use the source directory as their path base. The CLI supplies the configured workspace root for built, cached, and live snapshots. The plain collection API rejects metadata at bind time.

### Verification

On Linux x86_64 with Rust 1.100.0, `cargo test --workspace --all-targets` passed 291 tests and `cargo test --workspace --doc` passed 5 doctests. `cargo clippy --workspace --all-targets -- -D warnings`, `cargo check -p obj-core --no-default-features`, formatting, and diff checks passed. Regression cases cover negative fractional timestamps, unavailable creation time, duplicate IDs and tombstones, workspace-relative paths, mixed operands, sorted pages across collections, and source-open counters.

The release command `cargo run --release --locked --offline -p obj-loader-json --example bench_musenalm_json` ran against the bundled seven-collection Musenalm fixture on both revisions. The full query pass measured 931.25 ms on the base and 872.69 ms on the implementation in one run each. These timings are individual observations. All 150 final counts and page sizes verified, and all nine specified cases used the native route. No client filter or client compound sort route remains.

| Query | Base files opened | Final files opened | What required I/O |
| --- | ---: | ---: | --- |
| Q034, Q047, Q109, Q111, Q119, Q124, Q125 | 0 | 0 | Catalog metadata only |
| Q127 | 203 | 66 | Data-field tie-breaker in overlapping size groups |
| Q149 | 358 | 358 | Residual JSON array predicate |

The base matched 147 counts. An independent traversal of fixture JSON confirmed that string-only searches for 1808 yield 163 entries and 215 contents. Including numeric tokens gives 165 and 2,114 under native whole-record FTS. The benchmark retains both prototype expectations and records these independently checked native counts for Q020 and Q027. For Q085 the fixture has 4,922 nonempty all-German arrays and three empty arrays. The manifest translation now includes the empty-array case required by its universal predicate. A count or page-size mismatch fails the benchmark after it emits the results.

No dependencies were added. There are no outstanding task issues or subordinate worktrees.

### Review Polish (`080294ef75`)

Follow-up commit `080294ef75` addressed TigerStyle and hot-loop performance review findings:
- Added zero-allocation stack-buffer integer normalization (`NumberKey::from_i128`, `NumberKey::from_u64`, `NumberKey::cmp_u64_with`) and wired integer metadata literal comparisons and numeric/timestamp sort keys directly in `metadata.rs`, eliminating per-record `u64`/`i128` `.to_string()` + `NumberKey::parse` heap allocations in catalog loops.
- Added pre/postcondition and compile-time `const _:` assertions across `metadata.rs` (8 assertions) and `timestamp.rs` (11 assertions).
- Split all five touched core functions exceeding TigerStyle's 70-line limit (`FileFilter::new`, `segment_evidence`, `select_page`, `Parser::atom`, `Predicate::new`) into cohesive helpers; all touched core functions are now ≤ 70 lines with 0 added lines over 100 columns.
- Re-verified `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo check -p obj-core --no-default-features`, `cargo test --workspace --all-targets` (**292** tests passed, including new `integer_metadata_fast_path_matches_exact_decimal_semantics`), and `cargo test --workspace --doc` (**5** doctests passed).
- 3-run warm median on `bench_musenalm_json` (1 warm-up + 3 runs): build **286.98 ms**, 150-query pass **888.61 ms** (vs **923.96 ms** on `a841784933` `main`), `Q109` **0.281 ms** (0 opens), `Q111` **0.141 ms** (0 opens), `Q119` **3.191 ms** (0 opens), `Q124` **0.208 ms** (0 opens), `Q127` **0.170 ms** (66 scan opens / 0 delivery opens), `Q149` **0.576 ms** (358 scan opens).
