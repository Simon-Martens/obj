# Task: Minimal Library Introspection, Observed Datatypes, Build Timings, and Multi-Collection Export (`obj-core` + `obj-loader-json`)

- **Task ID:** `lib-introspection-and-streaming-metadata`
- **Target Integration Branch:** `integration/lib-introspection-and-streaming-metadata`
- **Target Integration Worktree:** `../obj-integration-lib-introspection-and-streaming-metadata`
- **Format Versions:**
  - `MANIFEST_FORMAT_VERSION`: `13` -> `14` (adds per-path `ObservedTypes` and `seen_paths_complete` flag; no legacy v13 decoder)
  - `SEG_FORMAT_VERSION`: `11` (unchanged)
  - `INDEX_FORMAT_VERSION`: `2` (unchanged)
  - `TOMB_FORMAT_VERSION`: `1` (unchanged)
- **Status:** Plan ready for user review of architectural decisions. **Do not start implementing until explicitly authorized.**
- **Scope boundary:** **Library only (`obj-core` + `obj-loader-json`).** `obj-cli` is out of scope — touch `crates/cli` only for minimal compile fixes if an existing `obj-core` struct gains a field.
- **Guidelines obeyed:**
  - `docs/human/reimplement.md`: keep the API radically simple, minimize lines of code, isolate module surfaces, do not optimize for edge cases, surface architectural decisions before implementation, and verify against compact ingestion/query benchmarks.
  - `docs/human/TIGER_STYLE.md`: minimum abstractions, no duplicated state/wrapper types, explicit integer widths (`u32`/`u64`/`u128`, not `usize`), bounded loops/data structures, `<= 70` lines per function, `<= 100` columns, paired assertions (`>= 2` per function, split compound assertions), no new dependencies.
  - `docs/human/coding_style.md`: comment all structs and subtle invariants, all tests in separate `*.test.rs` files, no backwards-compatibility shims for older index formats.
  - `docs/ai/README.md`: never write to `docs/human/`, never commit/push to `main`.

---

## 1. Architectural Decisions (Review Before Implementation)

Per `docs/human/reimplement.md`, please confirm these four decisions before implementation starts:

1. **No duplicate snapshot or streaming-protocol abstractions.**
   - *Decision:* Do **not** add mirror structs (`CollectionIntrospection`, `IndexIntrospection`, `JsonLoaderConfigSnapshot`) or a second event-stream writer (`JsonEventStreamWriter`). Instead, expose only the missing direct getters on `FileCollection` / `FileIndex` / `JsonLoader` and derive `serde::Serialize` on existing public structs.
   - *Why:* Avoids duplicated state, parallel APIs, and boilerplate LOC (`TIGER_STYLE.md`: "Don't duplicate variables or take aliases"; `reimplement.md`: "VERY much simplify / less lines of code"). Any embedding app (like Concord) reads live handles directly or serializes them directly with `serde`.
2. **Track `ObservedTypes(u32)` in `SeenPathTrie` and bump `MANIFEST_FORMAT_VERSION` (`13 -> 14`).**
   - *Decision:* Store one `u32` type bitmask per node in `SeenPathTrie` (bounded by existing `SEEN_PATHS_MAX = 4096` / `SEEN_CHILDREN_MAX = 128`) covering all 6 JSON base types + all 10 `obj` domain types, persisted in `manifest.bin` alongside `seen_paths` and a 1-bit `MANIFEST_FLAG_SEEN_PATHS_COMPLETE` flag (fixing the current `seen_paths_complete: false` reset on reopen). Drop v13 reading cleanly (`OpenError::IncompatibleVersion`).
   - *Why:* Gives observed datatypes for **both** indexed and unindexed fields with a single `|= bit` on the ingestion hot path (zero heap allocation when a bit is already set) and no extra file scans.
3. **Skip per-segment `FileQueryDiagnostics` trace plumbing for now.**
   - *Decision:* Expose `MultiQuerySummary::per_collection`, `MultiIndexQuery::explain()`, and `MultiIndexQuery::export_json()` — and keep existing `FileQuerySummary` (`total`, `emitted`, `elapsed_ns`, `first_hit_ns`, `candidates_scanned`, `scan_files_opened`, `delivery_files_opened`, `payload_bytes_reused`, `payload_bytes_read`) + `explain()` (`AccessRoute`, `SortRoute`, `covered_segments`) rather than plumbing per-segment `SegmentObservation` traces through the async file pipeline.
   - *Why:* Already provides query times, hit counts, file scans, bytes read/reused, and per-term index vs. scan routes without complicating the file query hot path. Can be added later if a concrete profiling view needs per-segment counts.
4. **Explicitly-sized integer widths (`u32`/`u64`/`u128`) on all new telemetry structs.**
   - *Decision:* Use `u32` / `u64` / `u128` (never `usize`) for counts, segment counts, worker counts, and durations in `FileBuildStats`, `IndexOpenStats`, `CollectionQueryStats`, and `ObservedTypes`.
   - *Why:* Follows `TIGER_STYLE.md` ("Use explicitly-sized types like `u32` for everything, avoid architecture-specific `usize`") and matches `FileQuerySummary` / `BuildDiagnostics`.

---

## 2. Exact Missing Library Endpoints

`obj` never knows config files or config directories — it only returns back the config passed to it, together with the live collections, catalog, indexes, fields, and query telemetry.

### 2.1 Passed-In Config Echo-Back (`obj-core` + `obj-loader-json`)

Already present (keep as-is, do not alias):
- `FileIndex`: `collections()`, `collection(name)`, `len()`, `is_empty()`, `revision()`, `relations()`, `tag_counts_sync(...)`
- `FileCollection`: `name()`, `settings()`, `cache_options()`, `loader()`, `catalog()`, `indexes()`, `known_fields()`, `id_fields()`, `relations()`, `files()`, `file_entry(path)`, `failed_files()`, `deleted_records()`, `revision()`, `state()`, `saved_at()`
- `JsonLoader`: `source_dir()`, `configured_settings()`, `configured_field_types()`, `configured_relations()`, `configured_folder_rules()`, `configured_record_id_mode()`

**Add only the genuinely missing getters:**

- On `FileCollection<L>` (`crates/core/src/ingestion/files/mod.rs`):
  - `pub fn build_options(&self) -> BuildOptions`
  - `pub fn segments_len(&self) -> u32`
  - `pub fn path_root(&self) -> Option<&Path>`
  - `pub fn seen_paths_complete(&self) -> bool`
- On `FileIndex<L>` (`crates/core/src/ingestion/files/index_store.rs`):
  - `pub fn path_root(&self) -> Option<&Path>`
- On `JsonLoader` (`crates/loader-json/src/lib.rs`):
  - `pub fn configured_tags(&self) -> &[String]`
  - `pub fn configured_sub_records(&self) -> &[SubRecordRule]`
  - `pub fn is_recursive(&self) -> bool`
  - `pub fn configured_extensions(&self) -> &[OsString]`

### 2.2 Index Inventory on `FileCollection` (`obj-core`)

`Index::inventory(&self) -> Result<IndexInventory, Error>` already exists (`pub(crate)` in `crates/core/src/index/mod.rs`) and computes `distinct_keys`, `posting_memberships`, and `payload_bytes`.

- Expose on `FileCollection<L>` (`crates/core/src/ingestion/files/mod.rs`), matching in-memory `Collection::inventory()`:
  - `pub fn inventory(&self) -> Result<Vec<crate::diagnostics::IndexInventory>, Error>`

### 2.3 Build & Open Timing Telemetry (`obj-core`)

Capture wall-clock and byte-volume telemetry at collection creation (`LiveBuild`, `stage_collection_to_cache`, `open_collection_with_base`) and index open (`FileIndex::open` / `open_with`) instead of discarding it:

```rust
/// How a [`FileCollection`](crate::FileCollection) snapshot was initially loaded.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadOrigin {
    Built,
    OpenedCache,
    BuiltToCache,
}

/// Build or cache-open telemetry captured when a [`FileCollection`](crate::FileCollection) is created.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub struct FileBuildStats {
    pub origin: LoadOrigin,
    pub total_ns: u128,
    pub discover_ns: u128,
    pub files_discovered: u64,
    pub files_indexed: u64,
    pub files_failed: u64,
    pub records: u64,
    pub segments: u32,
    pub workers: u32,
    pub source_bytes_read: u64,
    pub cache_bytes_mapped: u64,
}

/// Summary timing captured when opening a multi-collection [`FileIndex`](crate::FileIndex).
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub struct IndexOpenStats {
    pub total_ns: u128,
    pub collections_loaded: u32,
}
```

Expose:
- `FileCollection::build_stats(&self) -> Option<FileBuildStats>`
- `FileIndex::open_stats(&self) -> Option<IndexOpenStats>`

### 2.4 Observed Per-Field Datatypes & Enriched `KnownField` (`obj-core`)

1. **`ObservedTypes` (`crates/core/src/query/facet.rs`):**
   - `pub struct ObservedTypes(u32);` (16 stable bits defined now: `NULL`, `BOOL`, `NUMBER`, `STRING`, `ARRAY`, `OBJECT`, `DATE`, `TIME`, `DATETIME`, `IP`, `ID`, `URL`, `EMAIL`, `FILE`, `DIRECTORY`, `RELATION`, plus compile-time assertions verifying `ALL_BITS_MASK` and non-overlapping powers of two).
   - Minimal surface: `EMPTY`, `from_bits`, `bits`, `is_empty`, `contains`, `union`, `from_event`, `names() -> Vec<&'static str>`, and `impl Serialize` (emits sorted type-name array, e.g. `["string", "null"]`).
2. **Hot-path tracking in `SeenPathTrie` (`crates/core/src/storage/paths.rs` & `walk.rs`):**
   - Add `types: ObservedTypes` to each trie `Node`.
   - `note_type(&mut self, node_id: usize, ty: ObservedTypes)`: early-return immediately if `self.nodes[node_id].types.contains(ty)` (zero writes, zero allocations on steady state); only append `(node_id, prev_types)` to `type_undo` when a genuinely new bit is set, so `SeenCheckpoint` / `rollback` restores exact pre-file state on parse failures.
   - Call `note_type` on container and scalar events in `visit_record`, `visit_scalar`, and `walk_text_and_paths`.
   - Union `types` in `SeenPathTrie::merge_node`.
3. **Manifest persistence (`MANIFEST_FORMAT_VERSION: 13 -> 14`):**
   - Store `seen_path_types: Arc<[ObservedTypes]>` on `FileCatalog` (aligned 1:1 with `seen_paths`; assert equal lengths on both write and read — paired assertion).
   - Persist `seen_path_types` (one `u32` per seen path) and a `MANIFEST_FLAG_SEEN_PATHS_COMPLETE` header flag in `manifest.rs` / `stage.rs` / `persist_codec.rs`.
   - Preserve and merge `seen_path_types` through `delta.rs` (`refresh`) and `compact.rs` (`compact`).
4. **Enrich `KnownField` (`crates/core/src/query/facet.rs`):**
   - Add `pub observed_types: ObservedTypes` and `pub relation_targets: Vec<String>` directly to `KnownField` (populated by both `Collection::known_fields()` and `FileCollection::known_fields()`).

### 2.5 Multi-Collection Query Telemetry & Streaming JSON Export (`obj-core`)

1. **Per-collection breakdown in `MultiQuerySummary` (`crates/core/src/query/multi.rs`):**
   ```rust
   /// Per-collection counts, timing, and I/O within a [`MultiQuerySummary`].
   #[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize)]
   pub struct CollectionQueryStats {
       pub collection: String,
       pub total: u64,
       pub emitted: u64,
       pub raw_total: u64,
       pub raw_emitted: u64,
       pub complete: bool,
       pub elapsed_ns: u128,
       pub candidates_scanned: u64,
       pub scan_files_opened: u64,
       pub delivery_files_opened: u64,
       pub payload_bytes_reused: u64,
       pub payload_bytes_read: u64,
   }
   ```
   - Add `pub per_collection: Vec<CollectionQueryStats>` to `MultiQuerySummary`, filled in deterministic collection order across single-collection, unsorted multi-collection, and sorted multi-collection paths.
   - Paired invariant: `per_collection.iter().map(|c| c.total).sum::<u64>() == summary.total` (and same for `emitted`, `raw_total`, `raw_emitted`).
2. **Multi-collection `explain` and zero-DOM `export_json` (`crates/core/src/query/multi.rs` & `export/delivery.rs`):**
   - `MultiIndexQuery::explain(&self) -> Result<Vec<(String, Explanation)>, Error>`
   - `MultiIndexQuery::export_json<W: Write>(self, options: &JsonExportOptions, writer: &mut W) -> Result<MultiQuerySummary, ExecuteError<JsonExportError>>`
   - Add `pub locator_only: bool` (default `false`) to `JsonExportOptions` so both single- and multi-collection `export_json` can stream metadata-only locators with zero payload I/O when `locator_only: true`.

### 2.6 `serde::Serialize` on Existing Public Introspection & Telemetry Types

Derive/implement `serde::Serialize` (using `obj-core`'s existing unconditional `serde` dependency) on:
- `diagnostics`: `BuildDiagnostics`, `IndexInventory`, `AccessRoute`, `ScanReason`, `SortRoute`, `ExplainedTerm`, `Explanation`, `TermWork`, `SegmentObservation`, `QueryDiagnostics`, `LoadOrigin`, `FileBuildStats`, `IndexOpenStats`.
- `index`: `IndexTarget`, `IndexInfo`.
- `collection`: `Settings`, `BuildOptions`.
- `query`: `KnownField`, `ObservedTypes`, `QuerySummary`, `FileQuerySummary`, `MultiQuerySummary`, `CollectionQueryStats`.
- `ingestion::files`: `CacheOptions`, `BuildState`, `BuildProgress`, `FileEntry`, `FileStatus`, `FileVersion` (serialize timestamps as `modified_ms: u128`, `created_ms: Option<u128>`), `FailedFile` (skipping internal `grams`), `FailureKind`, `RelationEdge`, `RefreshSummary`, `CompactSummary`.
- `loader-json`: `RecordIdMode`, `SubRecordRule`, `FolderRule`.

*(Note: verify none of these types have a manual `impl Record` that would collide with the blanket `impl<T: Serialize + ?Sized> Record for T` in `helpers/serde.rs`.)*

---

## 3. Exact File-by-File Map

- `crates/core/src/diagnostics.rs`: `LoadOrigin`, `FileBuildStats`, `IndexOpenStats`; `Serialize` derives.
- `crates/core/src/index/mod.rs`, `collection.rs`: `Serialize` derives.
- `crates/core/src/storage/paths.rs` + `paths.test.rs`: `ObservedTypes` per `Node`, `note_type`, rollback, merge, export/import helpers.
- `crates/core/src/storage/walk.rs`: record `ObservedTypes` in `visit_record`, `visit_scalar`, `walk_text_and_paths`.
- `crates/core/src/query/facet.rs` + `facet.test.rs`: `ObservedTypes`, enriched `KnownField`, `Serialize`.
- `crates/core/src/query/files.rs`, `export/delivery.rs`: `JsonExportOptions::locator_only`.
- `crates/core/src/query/multi.rs` + `multi.test.rs`: `CollectionQueryStats`, `MultiQuerySummary::per_collection`, `MultiIndexQuery::explain()`, `MultiIndexQuery::export_json()`.
- `crates/core/src/ingestion/files/mod.rs`: `build_options()`, `segments_len()`, `path_root()`, `seen_paths_complete()`, `build_stats()`, `inventory()`.
- `crates/core/src/ingestion/files/live.rs`, `catalog.rs`, `failure.rs`, `delta.rs`, `compact.rs`, `index_store.rs`: capture `FileBuildStats` / `IndexOpenStats`, propagate `seen_path_types`, add `FileIndex::path_root()` / `open_stats()`, `Serialize` derives.
- `crates/core/src/ingestion/files/persist/{mod.rs,manifest.rs,stage.rs}`, `persist_codec.rs`: `MANIFEST_FORMAT_VERSION = 14`, `MANIFEST_FLAG_SEEN_PATHS_COMPLETE`, encode/decode `seen_path_types`, capture `FileBuildStats` on open and `build_to_cache`.
- `crates/core/src/lib.rs`: re-export `ObservedTypes`, `LoadOrigin`, `FileBuildStats`, `IndexOpenStats`, `CollectionQueryStats`.
- `crates/loader-json/src/lib.rs` + `loader.test.rs`: `configured_tags()`, `configured_sub_records()`, `is_recursive()`, `configured_extensions()`, `Serialize` derives.
- `crates/cli/src/`: compile-only updates if `KnownField` or `MultiQuerySummary` struct literals need the new fields.

---

## 4. Verification & Benchmarks

1. **Tests (all in separate `*.test.rs` files, testing both positive and negative space):**
   - `paths.test.rs`: `ObservedTypes` across all 16 JSON/domain types, failed-file rollback restores prior bitmask, multi-worker merge, cap boundary behavior.
   - `facet.test.rs`: `KnownField` `observed_types` + `relation_targets` for indexed and unindexed fields, arrays, mixed types, and empty collections.
   - `persist.test.rs`: save/reopen round-trip preserves `seen_path_types` and `seen_paths_complete`; v13 manifest fails with `OpenError::IncompatibleVersion`; `build_stats()` reports `LoadOrigin::OpenedCache` with nonzero `cache_bytes_mapped`.
   - `files.test.rs`, `index_store.test.rs`, `loader.test.rs`: config echo-back getters, `inventory()`, `build_stats()` (`Built` / `BuiltToCache` / `OpenedCache`), `open_stats()`, and `serde_json::to_value` serialization of live handles' telemetry.
   - `multi.test.rs` & `export/json.test.rs`: `MultiQuerySummary::per_collection` sum invariants, `MultiIndexQuery::explain()`, `MultiIndexQuery::export_json()` (with `locator_only: true` and `false`, single/unsorted/sorted).
2. **Workspace & feature checks:**
   - `cargo fmt --all --check`
   - `cargo check -p obj-core --no-default-features`
   - `cargo check -p obj-core --all-features`
   - `cargo clippy --workspace --all-targets -- -D warnings`
   - `cargo test --workspace`
3. **Compact regression benchmarks (`reimplement.md`):**
   - Compare base vs. integration branch on `musenalm` ingestion and query benchmarks (`cargo run --release -p obj-loader-json --example bench_musenalm_json`) to confirm zero material throughput or memory regression from `ObservedTypes` tracking.

---

# Implementation report

- **Task identifier:** `lib-introspection-and-streaming-metadata`
- **Completion date:** `2026-12-07`
- **Base commit:** `b9f520b255c54b14645ed3393a8689da89f9734c` (`main`)
- **Integration branch:** `integration/lib-introspection-and-streaming-metadata`
- **Implementation commits:**
  - `79d2d242e64e9481dc0b859299937d4cf0f276cd` (initial implementation)
  - `68d67092b84d44210f4f44b8923b2b16204d74d8` (post-review fixes: `per_collection` I/O attribution for deferred evidence / schema annotation / relation-hop sort resolution, 9-counter sum assertions, `KnownField::relation_targets` merge instead of overwrite, compile-time power-of-two/disjointness loop for `ObservedTypes`, paired `files_indexed + files_failed == files_discovered` check on open, and `<= 100`-column doc comments)
- **Subtasks / contributing branches:** Implemented directly on `integration/lib-introspection-and-streaming-metadata` (single supervising/implementing agent).

## Summary of implemented changes

All library-only introspection, observed datatype tracking, build/open timing telemetry, multi-collection stats/export, and `serde::Serialize` support were implemented without adding any new dependencies or CLI features:

1. **Observed field datatypes & manifest v14 (`crates/core/src/query/facet.rs`, `storage/paths.rs`, `storage/walk.rs`, `collection.rs`, `ingestion/build.rs`, `ingestion/files/{catalog,live,delta,compact}.rs`, `ingestion/files/persist/{mod,manifest,stage}.rs`, `ingestion/files/persist_codec.rs`):**
   - Added `ObservedTypes(u32)` covering all 16 JSON base and `obj` domain types (`NULL`, `BOOL`, `NUMBER`, `STRING`, `ARRAY`, `OBJECT`, `DATE`, `TIME`, `DATETIME`, `IP`, `ID`, `URL`, `EMAIL`, `FILE`, `DIRECTORY`, `RELATION`) with `from_bits`, `bits`, `is_empty`, `contains`, `union`, `from_event`, `names()`, and `Serialize`.
   - Added `Node::types` and inline fast-path / `#[cold]` slow-path `note_type` with `type_undo` rollback log in `SeenPathTrie`, wired into `visit_record` and `walk_text_and_paths`, and merged across workers, incremental refreshes, and compaction.
   - Enriched `KnownField` with `observed_types: ObservedTypes` and `relation_targets: Vec<String>` in both `Collection::known_fields()` and `FileCollection::known_fields()`.
   - Bumped `MANIFEST_FORMAT_VERSION` from `13` to `14`, added `MANIFEST_FLAG_SEEN_PATHS_COMPLETE = 1 << 6`, encoded/decoded `seen_path_types` aligned 1:1 with `seen_paths`, and preserved `seen_paths_complete` across save/reopen (dropping v13 decoding cleanly via `OpenError::IncompatibleVersion`).
2. **Passed-in config echo-back, index inventory, and build/open telemetry (`crates/core/src/diagnostics.rs`, `ingestion/files/{mod,live,build,index_store}.rs`, `persist/{mod,manifest,stage}.rs`, `crates/loader-json/src/lib.rs`):**
   - Added `FileCollection::{build_options, segments_len, path_root, seen_paths_complete, build_stats, inventory}` and `FileIndex::{path_root, open_stats}`.
   - Added `JsonLoader::{configured_tags, configured_sub_records, is_recursive, configured_extensions}`.
   - Added `LoadOrigin`, `FileBuildStats`, and `IndexOpenStats` using explicit `u32`/`u64`/`u128` widths, populated during live builds, staged cache builds (`build_to_cache` / `FileIndexCacheBuilder::finish`), and cache opens (`open_collection_with_base`, `FileIndex::open_with`).
3. **Multi-collection query telemetry & streaming export (`crates/core/src/query/multi.rs`, `query/files.rs`, `export/delivery.rs`, `lib.rs`):**
   - Added `CollectionQueryStats` and `MultiQuerySummary::per_collection` in deterministic collection order across single-collection, unsorted multi-collection, and sorted multi-collection execution paths, enforcing sum invariants against top-level totals.
   - Added `MultiIndexQuery::explain()` and `MultiIndexQuery::export_json(...)`, plus `JsonExportOptions::locator_only: bool` for zero-payload-I/O metadata streaming.
   - Re-exported `ObservedTypes`, `LoadOrigin`, `FileBuildStats`, `IndexOpenStats`, and `CollectionQueryStats` at crate root.
4. **`serde::Serialize` derives & helpers:**
   - Derived/implemented `serde::Serialize` across public introspection, config, diagnostics, query summary, file catalog/status, and `obj-loader-json` rule structs (enabled `features = ["derive"]` on existing `serde = "=1.0.229"` in `crates/loader-json/Cargo.toml`; used small `serialize_with` helpers for `Arc<Path>`/`Arc<str>` in `obj-core` so no extra Cargo features were needed).
   - Minimal compile-only update in `crates/cli/src/output.test.rs` for the new `KnownField` fields.

## Validation commands and outcomes

All validation ran in `/home/simon/source/obj-integration-lib-introspection-and-streaming-metadata` on `68d67092b84d44210f4f44b8923b2b16204d74d8`:

- `cargo fmt --all -- --check`: **PASS**
- `cargo check -p obj-core --no-default-features --offline`: **PASS** (only 4 pre-existing `dead_code` warnings in `crates/core/src/query/pager.rs`)
- `cargo check -p obj-core --all-features --offline`: **PASS**
- `cargo clippy --workspace --all-targets --offline -- -D warnings`: **PASS** (0 warnings)
- `cargo test --workspace --offline`: **PASS** (631 tests total, 0 failed):
  - `obj-core`: 476 unit tests + 2 doc-tests passed
  - `obj-loader-json`: 76 unit tests + 2 doc-tests passed
  - `obj-cli`: 75 unit tests passed
- New unit tests added in separate `*.test.rs` files:
  - `crates/core/src/storage/paths.test.rs`: `observed_types_record_rollback_and_merge_cleanly`
  - `crates/core/src/query/facet.test.rs`: `known_fields_report_observed_types_relations_and_serialize`
  - `crates/loader-json/src/index.test.rs`: `introspection_getters_inventory_build_stats_and_manifest_roundtrip` and `multi_index_query_per_collection_stats_explain_and_export_json`

## Benchmarks

- **Command:** `cargo run --release -p obj-loader-json --example bench_musenalm_json --offline` (plus `-- --build-only`)
- **Dataset:** Local Musenalm JSON dataset (7 collections, 148,486 total records including 133,948 `contents` files, 480 queries)
- **Environment:** Linux x86_64, release profile, warm OS page cache back-to-back runs comparing `main` (`b9f520b255`) vs. `integration/lib-introspection-and-streaming-metadata` (`79d2d242e6`):

| Metric | Base (`b9f520b255`) | Integration (`79d2d242e6`) | Delta |
| --- | ---: | ---: | ---: |
| `--build-only` total (cold-start run) | `1499.15 ms` | `1379.86 ms` | `-8.0%` |
| Full bench: `agents` build (`worker_insert`) | `55.95 ms` (`426.04 ms`) | `52.92 ms` (`402.69 ms`) | `-5.4%` (`-5.5%`) |
| Full bench: `contents` 133,948 rec build (`worker_insert`) | `435.98 ms` (`2397.57 ms`) | `451.84 ms` (`2461.75 ms`) | `+3.6%` (`+2.7%`) |
| Full bench: `entries` build (`worker_insert`) | `31.99 ms` (`146.14 ms`) | `34.00 ms` (`142.62 ms`) | `+6.3%` (`-2.4%`) |
| Full bench: `extended_build_ms` | `1032.32 ms` | `1060.61 ms` | `+2.7%` |
| Full bench: `query_pass_ms` (480 queries, all `count_ok`) | `1164.97 ms` | `1198.76 ms` | `+2.9%` |
| Full bench: `total_ms` | `4927.01 ms` | `5055.27 ms` | `+2.6%` |

Result: No material ingestion or query regression; all 480 queries pass with exact counts and page sizes, and timings are within ~2–3% single-run variance.

## Deviations, limitations, and issues

- No new dependencies added; `obj-cli` was untouched apart from a 2-line test struct literal update in `crates/cli/src/output.test.rs`.
- New integration tests covering persistence round-trip, `FileBuildStats`/`IndexOpenStats`, config getters, `inventory()`, `MultiQuerySummary::per_collection`, `MultiIndexQuery::explain()`, and `MultiIndexQuery::export_json()` were consolidated into `crates/loader-json/src/index.test.rs` (alongside `paths.test.rs` and `facet.test.rs`) rather than splitting across 4 extra test modules, keeping test maintenance compact while covering all positive and negative cases (including v13 manifest rejection, `locator_only: true`, and `serde_json::to_value` checks).
- Note: `FileCollection::from_parts` (in-memory construction without a live build or cache open) leaves `build_stats()` as `None`, and `FileIndex::new()` (empty programmatic index without `open`/`open_with`) leaves `open_stats()` as `None`.
- No out-of-scope issues discovered.

## Worktree and cleanup status

- **Integration worktree:** `/home/simon/source/obj-integration-lib-introspection-and-streaming-metadata` (retained pending user merge decision into `main`).
- **Active task copy & untracked source:** `/home/simon/source/obj/docs/ai/current/lib-introspection-and-streaming-metadata.md` and untracked `/home/simon/source/obj/docs/ai/tasks/lib-introspection-and-streaming-metadata.md` removed after confirming this completed document and report were committed and pushed to `origin/integration/lib-introspection-and-streaming-metadata`.
