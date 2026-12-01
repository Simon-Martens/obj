# Task: Raw Text Fallback Indexing & `helpers::RawTextLoader`

- **Task ID:** `raw-text-index`
- **Target Integration Branch:** `integration/raw-text-index`
- **Target Integration Worktree:** `../obj-integration-raw-text-index`
- **Base Revision:** `main` (bump `SEG_FORMAT_VERSION` and `MANIFEST_FORMAT_VERSION` by `+1` from whatever `main` has at task start)
- **Recommended Order:** 6 of 6 (zero new dependencies; bumps `SEG_FORMAT_VERSION` and `MANIFEST_FORMAT_VERSION` by `+1`)
- **Status:** Design locked — pending user authorization to start

---

## 1. Problem & Motivation

Today `FileCollection` enforces a hard split between structured records and unparseable files (`crates/core/src/ingestion/files/catalog.rs:45-55`, `failure.rs`):
1. **Second-class malformed-file search:** When a structured file (e.g. broken JSON) fails to parse during `build` or `refresh`, `build.rs:380-396` discards it from segments and writes a standalone `FailedFile` with a minimal 2-channel `Arc<[Gram]>` (no exact Unicode codepoints). It can ONLY be searched via the separate linear `FileCollection::search_failed()` API — it cannot participate in `FileCollection::execute`, `/regex/`, boolean FTS (`"a" && "b"`), `@file.*` filters, sorting, pagination, `MatchEvidence`, or TUI search results.
2. **No reusable plain-text loader helper:** Embedders, benchmarks, or programs that *do* want to index plain-text files (`.txt`, `.md`, `.log`, source files) must hand-roll a custom `FileLoader` (like the toy `PlainText` loader in `bench_file_ingestion.rs:44-98`).

This task solves both cleanly without bloating `obj-core`'s top-level API or forcing multi-loader churn into `obj-cli`:
1. **First-class raw-text fallback records for BOTH whole-file AND per-record parse errors, returned in a SEPARATE raw result section (never mixed into structured hits!):**
   - **Whole-file parse errors (`BuildOptions.index_failed_as_raw_text: bool`, default `true`):** Unparseable files in any structured collection still keep their `FailedFile` diagnostic **and** emit a fallback record (`0..bytes.len()`) into the segment's full 3-channel `BigramIndex`.
   - **Per-record parse errors in multi-record loaders (`Record::is_raw_fallback() -> bool` + `RawTextRecord::fallback(bytes)`):** Any multi-record loader (JSONL, XML, CSV, etc.) that hits a parse error on a single record `[start..end]` can emit `&RawTextRecord::fallback(&bytes[start..end])` and keep emitting the remaining valid records in the same file — `obj-core` automatically indexes that record into the 3-channel `BigramIndex` only, marks its slot in `Segment.raw_fallback` (`@record.raw = true`), and handles scan/decode/load/evidence for that slot directly without re-invoking the structured loader!
   - **Separate raw result section (`RawFallbackResult`, `execute_with_raw`, `ExecutedQuery.raw_hits`, NDJSON `"type": "raw_hit"`):** Structured hits stay 100% pure structured records (never mixed with bare raw strings!), while matching raw-fallback records are partitioned out into a dedicated raw section with their raw bytes, parse error diagnostic, and `@root` `MatchEvidence`!
2. **Reusable `obj_core::helpers` raw-text primitives (`crates/core/src/helpers/raw_text.rs`):** `RawTextRecord<'a>`, `is_likely_binary`, and (under `file-ingestion`) `RawTextLoader` / `RawTextMode::{WholeFile, Lines}` — opt-in helpers that loaders or embedders can use when needed, while `obj-cli` stays cleanly on `JsonLoader`.

---

## 2. Locked Scope, Non-Goals & Architectural Decisions

All major architectural decisions below are **final**. Do not deviate from them or invent alternative abstractions.

### Locked Decisions

1. **Zero new crate dependencies.** Use `memchr` (already an optional dependency under `file-ingestion` in `crates/core/Cargo.toml`) for fast newline scanning and NUL-byte binary detection.
2. **Reusable helpers live in `obj_core::helpers` (`crates/core/src/helpers/raw_text.rs`), NOT top-level `obj_core::*`, plus a zero-breaking-change `Record::is_raw_fallback` trait hook:**
   - In `crates/core/src/model/record.rs`: add one defaulted method to `pub trait Record`:
     ```rust
     pub trait Record {
         fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error>;

         /// True when this record is raw-text fallback content (e.g., an unparseable record
         /// emitted by a multi-record loader) that should be indexed for full-text search only
         /// and decoded/scanned directly by `obj-core` rather than re-parsed by `FileLoader`.
         fn is_raw_fallback(&self) -> bool {
             false
         }
     }
     ```
   - Always compiled in `crates/core/src/helpers/raw_text.rs`:
     ```rust
     /// Borrowing `Record` adapter exposing raw bytes as a single root text scalar.
     /// Zero-copy for valid UTF-8; falls back to lossy UTF-8 decoding only when invalid bytes occur.
     pub struct RawTextRecord<'a> {
         bytes: &'a [u8],
         fallback: bool,
     }

     impl<'a> RawTextRecord<'a> {
         /// Wrap raw bytes as a plain-text record (`is_raw_fallback() == false`).
         pub const fn new(bytes: &'a [u8]) -> Self {
             Self { bytes, fallback: false }
         }

         /// Wrap raw bytes of a malformed record/file as a parse-error fallback
         /// (`is_raw_fallback() == true`). Multi-record loaders can emit this for a broken
         /// record without aborting valid records in the same file.
         pub const fn fallback(bytes: &'a [u8]) -> Self {
             Self { bytes, fallback: true }
         }

         /// Underlying raw byte slice.
         pub const fn as_bytes(&self) -> &'a [u8] {
             self.bytes
         }
     }

     impl Record for RawTextRecord<'_> {
         fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
             match std::str::from_utf8(self.bytes) {
                 Ok(text) => {
                     let _ = emit(Event::Text(text))?;
                 }
                 Err(_) => {
                     let lossy = String::from_utf8_lossy(self.bytes);
                     let _ = emit(Event::Text(&lossy))?;
                 }
             }
             Ok(())
         }

         fn is_raw_fallback(&self) -> bool {
             self.fallback
         }
     }

     /// Heuristic binary check: returns true if a NUL byte appears in the first 8 KiB.
     pub fn is_likely_binary(bytes: &[u8]) -> bool { ... }
     ```
   - Under `#[cfg(feature = "file-ingestion")]`:
     ```rust
     /// How a plain-text file is split into indexed records by `RawTextLoader`.
     #[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Default, Eq, PartialEq)]
     #[serde(rename_all = "kebab-case")]
     pub enum RawTextMode {
         /// One record per file (`0..file_len`, ID = relative path).
         #[default]
         WholeFile,
         /// One record per newline-delimited line (`start..end`, ID = `<rel_path>:<1-based-line>`).
         Lines,
     }

     /// Optional `FileLoader` + `IndexLoader` helper for plain-text files without structured parsing.
     #[derive(Clone, Debug, Eq, PartialEq)]
     pub struct RawTextLoader {
         directory: PathBuf,
         recursive: bool,
         extensions: Vec<OsString>,
         mode: RawTextMode,
         skip_binary: bool,
     }
     ```
   - Builder methods on `RawTextLoader`: `RawTextLoader::new(dir)`, `.recursive(bool)`, `.extensions(impl IntoIterator<Item = impl Into<OsString>>)` (empty `extensions` matches all regular files), `.mode(RawTextMode)`, `.skip_binary(bool)` (default `true`; skips NUL-containing binary files silently with 0 emitted records).
   - `RawTextMode::Lines`: scans `memchr::memchr_iter(b'\n', input.bytes)`, trims trailing `\r` from decoded text while storing exact `[start..end_excl_lf]` as `Location` range and `<rel_path>:<1-based-line>` as record ID. Empty files emit 0 records.
   - Implements `IndexLoader` (`RAW_TEXT_LOADER_CONFIG_VERSION: u8 = 1`) so `FileIndex<RawTextLoader>` saves/opens/refreshes/compacts cleanly.
   - Re-export `RawTextRecord`, `is_likely_binary`, and (under `file-ingestion`) `RawTextLoader`, `RawTextMode` from `crates/core/src/helpers/mod.rs` (`obj_core::helpers::*`).
3. **Whole-file parse-error fallback (`BuildOptions.index_failed_as_raw_text: bool`, default `true`):**
   - Add `pub index_failed_as_raw_text: bool` (default **`true`**) to `BuildOptions` (`crates/core/src/collection.rs:46-58`).
   - When `true` (default):
     - If `loader.records(...)` returns a parse/schema/invalid-range error (`FailureKind::Parse | Schema | InvalidRange`) on readable `bytes`:
       1. Discard any partial `staged` structured records from that file.
       2. Record the `FailedFile` diagnostic with `grams: None` (avoiding duplicate 2-channel bigram storage!) so `col.failed_files()` still surfaces the exact parse error message and path.
       3. Emit **one** raw-text fallback record into the segment: range `0..bytes.len() as u64`, ID = relative path (or filename if no `metadata_root`), payload `&RawTextRecord::fallback(bytes)`, marked `is_raw_fallback = true`.
       4. Project text-only (`Projector::project_raw_text(&RawTextRecord::fallback(bytes))`): feeds `BigramBuilder` (all 3 channels: `adjacent`, `skip_one`, `codepoints`) when `auto_fts == true`, emits **zero** `FieldOp`s and **zero** `SeenPathTrie` entries!
     - Open/Read failures (`FailureKind::Open | Read`) have no readable bytes, so they remain plain `FailedFile` entries with no fallback record.
     - On valid collections with 0 failed files, `segment.raw_fallback` is `None` (**0 extra bytes on disk and 0 extra work** even with the default `true`).
   - When `false` (opt-out): existing legacy `FailedFile` behavior (`FailedFile.grams = Some(...)`, 0 fallback catalog rows) is preserved unchanged.
   - **`FileCollection::search_failed(term, case)` compatibility in BOTH modes:**
     - Keep `search_failed` working seamlessly whether `index_failed_as_raw_text` is `true` or `false` (with zero duplicate bigram storage!):
       - For `FailedFile` entries with `grams.is_some()` (`index_failed_as_raw_text == false`), `failure::search` checks `grams` and scans the file as before.
       - For `FailedFile` entries backed by a `FILE_STATUS_FAILED_RAW` fallback slot (`index_failed_as_raw_text == true`, `grams == None`), `search_failed` runs `self.execute_with_raw(...)` with `Predicate::text(term, case) && @record.raw = true` (using the segment's 3-channel bigram index + `verify_version`, preserving `Error::StaleSource` on modified files!) and maps matched source paths back to their `FailedFile` entries (and returns empty for `Open`/`Read` failures which have neither `grams` nor fallback slots).
     - Note: because `execute` keeps `summary.total` and `emit` 100% pure structured (Decision 4B below), existing structured query assertions (`summary.total`, delivered records) stay unaffected; audit only tests asserting `BuildProgress.records` / `catalog.len()` / legacy `FailedFile.grams` (e.g. `publication.test.rs:151`, `files.test.rs`, `delta.test.rs`, `tombstones.test.rs`, `persist.test.rs`, `index_store.test.rs`) and pass `index_failed_as_raw_text: false` on tests specifically verifying legacy non-fallback mode so both modes stay thoroughly tested.
4. **Core-handled scan, decode, load & evidence dispatch AND separate raw result structure (Zero `FileLoader` Changes Required!):**
   - Store `pub(crate) raw_fallback: Option<Slots>` on `Segment` (`crates/core/src/ingestion/files/catalog.rs:158-163`), `None` when a segment contains 0 fallback records (**0 extra bytes** for normal segments!).
   - Helper on `FileCatalog`: `pub(crate) fn is_raw_fallback(&self, handle: RecordHandle) -> bool` -> checks `segment.raw_fallback.as_ref().is_some_and(|s| s.contains(handle.slot))`.
   - Helper on `FileCatalog`: `pub(crate) fn raw_failure(&self, ordinal: usize) -> Option<&FailedFile>` -> looks up `source.failure` for whole-file fallback slots (`None` for per-record fallbacks where the file itself did not fail).
   - **4A. Core dispatch points — check `is_raw_fallback(handle)` BEFORE calling `self.loader` in ALL FOUR places:**
     1. **`ScanPass::scan_worker` (`crates/core/src/ingestion/files/scan.rs`):** If `self.catalog.is_raw_fallback(handle)`, evaluate `request.evaluate(&RawTextRecord::fallback(bytes), &mut raw_fold_scratch)` directly instead of calling `self.loader.scan(...)`!
     2. **Raw delivery (`crates/core/src/query/files.rs`):** Deliver raw-fallback hits through `RawFallbackResult<'a, 'b>` using `&RawTextRecord::fallback(bytes)` for `@root` `PreparedEvidence::file` (NEVER calling `self.loader.decode(...)`!).
     3. **`FileCollection::load_raw_bytes` & `load_value` (`crates/core/src/query/files.rs`):** Add `pub async fn load_raw_bytes(&self, handle: RecordHandle) -> Result<Vec<u8>, Error>` (verifies `FileVersion`, returns exact range bytes); in `load_value`, if `is_raw_fallback(handle)`, decode `&RawTextRecord::fallback(bytes)` via `Value::from_record` instead of calling `self.loader.decode(...)`.
     4. **`FileCollection::collect_evidence` (`crates/core/src/query/files.rs`):** If `self.catalog.is_raw_fallback(handle)`, evaluate `prepared.file(&RawTextRecord::fallback(bytes), &meta, &hit)` directly instead of calling `self.loader.decode(...)`!
   - **4B. Separate Raw Result Section in `obj-core` (`crates/core/src/ingestion/files/delivery.rs`, `query/files.rs`):**
     - Keep `FileQuerySummary` **`Copy`** and add two raw counters:
       - `pub raw_total: u64` — exact count of matching raw-fallback records across the snapshot.
       - `pub raw_emitted: u64` — count of raw-fallback records delivered via `emit_raw` (`0` on structured-only `execute*`).
       - `pub total: u64` and `pub emitted: u64` remain **100% structured hits only**!
     - Add dedicated structs in `delivery.rs` (re-exported from `obj_core`):
       ```rust
       /// One malformed file or failed per-record slice matched via raw-text fallback.
       ///
       /// Delivered separately from structured [`FileResult`] hits so callers never receive
       /// unparsed raw text mixed into their structured record stream.
       #[derive(Debug)]
       pub struct RawFallbackResult<'a, 'b> {
           pub hit: FileHit<'a>,
           /// Raw bytes for `hit.range` (populated when `delivery.needs_bytes()`).
           pub payload: Option<&'b [u8]>,
           /// Parse/schema error message if this hit came from a whole-file failure.
           pub error: Option<&'a str>,
           /// Failure kind if this hit came from a whole-file failure.
           pub failure_kind: Option<FailureKind>,
           /// Matched `@root` text spans when requested via `RawQueryOptions.evidence`.
           pub evidence: Option<MatchEvidence>,
       }

       /// Pagination and evidence options for the separate raw-fallback result section.
       #[derive(Clone, Debug, Default)]
       pub struct RawQueryOptions {
           pub offset: u64,
           pub limit: Option<u64>,
           pub evidence: Option<EvidenceOptions>,
       }
       ```
     - **Partitioning at query execution (`crates/core/src/query/files.rs`):**
       - Phase 1 evaluates structured and raw-fallback slots together through the segment 3-channel `BigramIndex` in a single pass.
       - Verified ordinals are partitioned cleanly by `self.catalog.is_raw_fallback(handle)`:
         - **Structured ordinals** -> sorted by `query.sort`, paginated by `query.offset`/`query.limit`, delivered to `emit_structured(FileResult<'a, 'b>)` -> `summary.total`, `summary.emitted`.
         - **Raw-fallback ordinals** -> sorted by metadata/input order (structured field sort keys do not apply to raw fallback hits and fall back cleanly to input order), paginated independently by `raw.offset`/`raw.limit`, delivered to `emit_raw(RawFallbackResult<'a, 'b>)` with `payload`, `error`, `failure_kind`, and `@root` `MatchEvidence` -> `summary.raw_total`, `summary.raw_emitted`.
       - Existing `execute` / `execute_cancellable` / `execute_with_evidence` / `execute_with_evidence_cancellable` remain **100% pure structured** (`emit` only receives structured `FileResult`s, `summary.raw_emitted == 0`), while still reporting `summary.raw_total` so callers immediately know raw matches exist!
       - Add `FileCollection::execute_with_raw` and `FileCollection::execute_with_raw_cancellable`:
         ```rust
         pub async fn execute_with_raw_cancellable<'a, E>(
             &'a self,
             query: impl Into<Arc<Query<'static>>>,
             delivery: FileDelivery,
             evidence: Option<EvidenceOptions>,
             raw_options: RawQueryOptions,
             cancel: &CancelToken,
             emit_structured: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
             emit_raw: impl for<'b> FnMut(RawFallbackResult<'a, 'b>) -> Result<(), E>,
         ) -> Result<FileQuerySummary, ExecuteError<E>>
         ```
       - Fast path: when a collection has 0 fallback slots (`!self.catalog.has_raw_fallback()`), zero partitioning or raw delivery work occurs!
5. **Metadata field `@record.raw` and `FileHit.is_raw_fallback`:**
   - Add `pub is_raw_fallback: bool` to `FileHit<'a>` (`crates/core/src/ingestion/files/catalog.rs:424-431`).
   - Add `MetadataField::RecordRaw` (`"@record.raw"`) in `crates/core/src/query/mod.rs`, `parser.rs`, and `metadata.rs`:
     - Evaluates to `Literal::Bool(hit.is_raw_fallback)` with **0 file scans**!
     - Supports `"error" && @record.raw = true` (skip structured slots entirely -> 0 structured hits, raw hits only in `emit_raw`), `"error" && @record.raw = false` (skip raw fallback slots entirely -> `summary.raw_total == 0`), and `"error"` (structured hits in `emit_structured` + raw hits in `emit_raw`!).
6. **Refresh, compaction & persistence consistency:**
   - **Refresh (`delta.rs`):**
     - A fallback-indexed file has BOTH `placed` AND `failure` set on its `Source` (`FILE_STATUS_FAILED_RAW = 4`).
     - In `classify_active_file` (`delta.rs:331-365`): if `is_failed_raw` AND disk `FileVersion` (`len`, `modified`) is **unchanged**, classify as **unchanged** (do NOT re-parse on every `refresh()`!). If the file changed on disk (e.g., user fixed the broken JSON), classify as `mutation.updated` -> tombstones the old fallback record, drops the old `FailedFile` entry, and ingests the newly valid JSON record!
     - If deleted from disk or via `remove_file()`, tombstone its fallback record AND remove its `FailedFile` entry.
   - **Compaction (`compact.rs`):**
     - Preserve each surviving row's `is_raw_fallback` bit into the compacted segment's `raw_fallback: Option<Slots>` (`None` if empty) and retain the associated `FailedFile` entry.
   - **Persistence (`persist.rs`):**
     - Bump `SEG_FORMAT_VERSION` by `+1` and `MANIFEST_FORMAT_VERSION` by `+1` from `main`.
     - **Segment file (`seg_<id>.idx`):** Use bit 1 (`SEG_FLAG_HAS_RAW_FALLBACK = 1 << 1`) of segment header `flags` (bit 0 is `has_fts`). When bit 1 is `0`, **0 extra bytes** are written! When bit 1 is `1`, write `[raw_fallback_len: u32, encoded_slots_bytes...]` immediately after `encode_row_catalog` (before `field_dirs`), covered by the segment FNV-1a checksum.
     - **Manifest (`manifest.bin`):**
       - Add `FILE_STATUS_FAILED_RAW: u8 = 4` (writes `Placement` like `FILE_STATUS_INDEXED` and links `Source.failure` from `failed_files` on open!).
       - Add `MANIFEST_FLAG_INDEX_FAILED_RAW: u32 = 1 << 3` and include `index_failed_as_raw_text` in `schema_hash` so toggling fallback mode cleanly invalidates older caches.
7. **Lean CLI & TUI integration (`crates/cli/` — Separate Raw Section, NO `WorkspaceLoader` churn!):**
   - Keep `JsonLoader` throughout `crates/cli` unchanged!
   - `BuildConfigFile` (`crates/cli/src/config.rs`): add `#[serde(default = "default_true")] pub fallback_raw_text: bool` (default **`true`**), wired to `BuildOptions.index_failed_as_raw_text`.
   - `Arguments` (`crates/cli/src/args.rs`): add paired `--no-fallback-raw-text` / `--fallback-raw-text` flags (mutually exclusive via `conflicts_with`, matching `--recursive`/`--no-recurse`), overriding `BuildConfigFile.fallback_raw_text` when passed.
   - `OwnedRawHit` & `ExecutedQuery` (`crates/cli/src/runner.rs`):
     - Keep `ExecutedQuery.hits: Vec<OwnedHit>`, `total`, and `emitted` **100% pure structured**!
     - Add dedicated raw section fields on `ExecutedQuery`: `pub raw_hits: Vec<OwnedRawHit>`, `pub raw_total: u64`, `pub raw_emitted: u64`, populated via `FileCollection::execute_with_raw_cancellable`.
     - `OwnedRawHit` holds `{ evidence, collection, id, handle, ordinal, path, range, version, payload, error, failure_kind }`.
   - Output formats (`crates/cli/src/output.rs`):
     - **NDJSON:** Structured hits remain `"type": "hit"` with untouched schema (`data` is always structured). Raw fallback matches emit a distinct `"type": "raw_hit"` event (`NdjsonRawHit`) carrying `{ collection, id, ordinal, path, byte_start, byte_end, size, modified_ms, raw, error, failure_kind, matches, matches_truncated }`. `query_done` adds `raw_total` and `raw_emitted` (`skip_serializing_if = "is_zero"` so existing NDJSON output is identical when `raw_total == 0`).
     - **Table:** Renders the structured hits table first, followed by a separate `--- Raw fallback matches (N) ---` section ONLY when `!executed.raw_hits.is_empty()` (showing collection, id/path, failure error, and matched snippet).
     - **Compact:** Keeps stdout 100% valid compact JSON (structured hits only); if `executed.raw_total > 0`, writes a concise notice to stderr (`note: N raw fallback match(es) omitted from compact JSON; use --format ndjson or --format table to view`).
     - **Ids:** Prints structured `<collection>\t<id>\t<path>` lines first; if `!executed.raw_hits.is_empty()`, emits `<collection>\t<id>\t<path>\traw` lines in a trailing section.
   - TUI (`crates/cli/src/tui/`):
     - Keep `hits` (structured) and `raw_hits` (raw fallback) separated in TUI state.
     - In `View::Records`: render structured hits first, followed by a clearly separated `── Raw fallback matches (N) ──` divider + `[RAW]` rows (showing path + parse error summary) when `!raw_hits.is_empty()`.
     - In `View::Detail`: when a raw-fallback hit is selected, display its parse error banner and render the raw UTF-8 text lines directly (reusing the raw renderer in `view.rs`) with `@root` `MatchEvidence` highlight spans!

### Explicit Non-Goals

- Do **not** replace `JsonLoader` with a polymorphic `WorkspaceLoader` in `obj-cli` (plain-text `RawTextLoader` is a library helper in `obj_core::helpers`, not a CLI mode in this task).
- Do **not** add language-specific tokenizers, stemming, stop-words, or BM25 scoring.
- Do **not** remove `FileCollection::search_failed()` (keep it working in BOTH `index_failed_as_raw_text: true` and `false` modes).

---

## 3. Detailed Architecture & Step-by-Step Implementation Specification

Follow `docs/human/coding_style.md` and `docs/human/TIGER_STYLE.md` throughout:
- Doc-comment every `struct` and `enum`, plus every subtle invariant.
- Put all tests in separate `*.test.rs` files.
- Keep every function `<= 70` lines and every line `<= 100` columns.
- Average at least 2 assertions per function.
- Zero `unsafe` code.
- Gate all file-ingestion code under `#[cfg(feature = "file-ingestion")]` so `cargo check -p obj-core --no-default-features` compiles with zero warnings.

---

### Step 1: Reusable Raw-Text Helpers (`crates/core/src/helpers/raw_text.rs`)

Create `crates/core/src/helpers/raw_text.rs` and `crates/core/src/helpers/raw_text.test.rs`.
Declare `mod raw_text;` in `crates/core/src/helpers/mod.rs` and re-export:
- Always: `pub use raw_text::{RawTextRecord, is_likely_binary};`
- Under `#[cfg(feature = "file-ingestion")]`: `pub use raw_text::{RawTextLoader, RawTextMode};`

Implementation checklist (keep every function `<= 70` lines):
1. `RawTextRecord<'a>` (`RawTextRecord::new`, `RawTextRecord::fallback`, `bytes`, `impl Record` including `is_raw_fallback`) as specified in Decision 2.
2. `is_likely_binary(bytes: &[u8]) -> bool`: inspect `let probe = &bytes[..bytes.len().min(8192)];` using `memchr::memchr(0, probe).is_some()` under `file-ingestion` (or `probe.contains(&0)` otherwise).
3. Under `#[cfg(feature = "file-ingestion")]`:
   - Iterative directory walker `walk_raw_files(root, recursive, extensions)` skipping symlinks, matching extensions case-sensitively when `!extensions.is_empty()`, matching all regular files when `extensions.is_empty()`.
   - `RawTextLoader::records`:
     - If `self.skip_binary && is_likely_binary(input.bytes)`, return `Ok(())`.
     - `WholeFile`: emit `(0..input.bytes.len() as u64, rel_id, &RawTextRecord::new(input.bytes))`.
     - `Lines`: split via `memchr::memchr_iter(b'\n', input.bytes)`, reusing one `id_buf: String` (`"{rel_id}:{line_no}"`), trimming trailing `\r` from decoded text while storing `[start..pos]` as byte range; emit trailing unterminated line if `start < bytes.len()`, emitting `&RawTextRecord::new(line_bytes)`.
   - `RawTextLoader::decode`: `emit(&RawTextRecord::new(trim_cr_if_lines(self.mode, bytes)))`.
   - `impl IndexLoader for RawTextLoader`: `RAW_TEXT_LOADER_CONFIG_VERSION = 1` encoding `[version: u8, mode: u8, recursive: u8, skip_binary: u8, ext_count: u32, (len: u32, utf8_bytes)*]` with strict bounds checks.

---

### Step 2: Malformed-File Fallback Records in `FileCollection` (`collection.rs`, `catalog.rs`, `build.rs`, `live.rs`, `delta.rs`, `compact.rs`, `scan.rs`, `files.rs`, `metadata.rs`, `persist.rs`)

1. **`BuildOptions` (`crates/core/src/collection.rs:46-58`):**
   - Add `pub index_failed_as_raw_text: bool` (default **`true`**).
2. **`MetadataField::RecordRaw` (`crates/core/src/query/mod.rs`, `parser.rs`, `metadata.rs`):**
   - Add `MetadataField::RecordRaw` (`"@record.raw"`).
   - In `metadata.rs`: `value(RecordRaw, hit) => Literal::Bool(hit.is_raw_fallback)`, `key(RecordRaw, hit) => Some(ScalarKey::Bool(hit.is_raw_fallback))`, and handle `BoundValue::Bool` in `match_fast_literal`.
3. **`Segment` & `FileCatalog` (`crates/core/src/ingestion/files/catalog.rs`):**
   - Add `pub(crate) raw_fallback: Option<Slots>` to `Segment`.
   - Add `pub is_raw_fallback: bool` to `FileHit<'a>`, populated in `FileCatalog::hit(ordinal)`.
   - Add `FileCatalog::is_raw_fallback(&self, handle: RecordHandle) -> bool`.
4. **Build, Projection & Live Ingestion (`storage/walk.rs`, `files/build.rs`, `live.rs`, `pack.rs`):**
   - Add `Projector::project_raw_text(&self, row: &dyn Record) -> Result<Projection, Error>`: pushes decoded text into `out.spans` when `self.auto_fts == true` (zero `FieldOp`s, zero `SeenPathTrie` mutations!).
   - In `Staging` / `ProjectedRow` (`build.rs`): add `is_raw_fallback: bool` per staged row.
   - **Per-record fallback inside `emit` closure (`build.rs` & `delta.rs`):** Whenever a loader emits a `row: &dyn Record` with `row.is_raw_fallback() == true` (e.g. `RawTextRecord::fallback(&bytes[rec_start..rec_end])`), project via `project_raw_text(row)` and mark that staged row `is_raw_fallback = true` — **always active**, even when `index_failed_as_raw_text == false`!
   - **Whole-file fallback (`build.rs` & `delta.rs`) on parse/schema/invalid-range error:**
     - When `options.index_failed_as_raw_text == true`:
       - `staged.clear();`
       - Build `FailedFile` with `grams: None`.
       - Stage 1 fallback row: `range = 0..bytes.len() as u64`, `id = fallback_id(path, loader.metadata_root())`, `project_raw_text(&RawTextRecord::fallback(bytes))`, `is_raw_fallback = true`.
       - Publish BOTH the staged fallback row AND the `FailedFile` diagnostic (setting `Source.failure` while still placing the segment record!).
   - When sealing each `Segment` in `pack.rs` / `build.rs`: collect slots where `row.is_raw_fallback == true` into `Slots`; set `segment.raw_fallback = (!slots.is_empty()).then_some(slots)`.
5. **Core Dispatch & Separate Raw Result Section (`delivery.rs`, `scan.rs`, `files.rs`):**
   - Add `RawFallbackResult<'a, 'b>`, `RawQueryOptions`, and `FileQuerySummary::{raw_total, raw_emitted}` in `delivery.rs` (re-export `RawFallbackResult` and `RawQueryOptions` from `obj_core`).
   - Add `FileCollection::execute_with_raw`, `FileCollection::execute_with_raw_cancellable`, and `FileCollection::load_raw_bytes`.
   - Partition verified ordinals by `self.catalog.is_raw_fallback(handle)` so structured hits go to `emit_structured(FileResult)` and raw-fallback hits go to `emit_raw(RawFallbackResult)` (with `error`/`failure_kind` from `catalog.raw_failure(ordinal)` and `@root` `MatchEvidence` from `&RawTextRecord::fallback(bytes)`).
   - Keep `execute` / `execute_cancellable` / `execute_with_evidence` / `execute_with_evidence_cancellable` delivering ONLY structured hits while reporting `summary.raw_total`.
   - Check `self.catalog.is_raw_fallback(handle)` BEFORE calling `self.loader` in `ScanPass::scan_worker`, raw delivery, `load_value`, and `collect_evidence`, using `&RawTextRecord::fallback(bytes)` directly!
6. **Delta Refresh & Compaction (`delta.rs`, `compact.rs`):**
   - In `delta.rs:classify_active_file`: a `Source` with both `placed.is_some()` and `failure.is_some()` whose `FileVersion` matches disk is **unchanged** (not re-parsed on every refresh). When modified on disk, it goes into `mutation.updated`, tombstones the old fallback slot, drops the old `FailedFile`, and re-ingests cleanly!
   - In `delta.rs` and `compact.rs`: preserve `raw_fallback` bits per surviving row when building/repacking segments, and retain `FailedFile` entries for surviving `FILE_STATUS_FAILED_RAW` sources.
7. **Persistence (`persist.rs`, `persist_codec.rs`):**
   - Bump `SEG_FORMAT_VERSION` by `+1` and `MANIFEST_FORMAT_VERSION` by `+1`.
   - Add `SEG_FLAG_HAS_RAW_FALLBACK = 1 << 1` in segment header `flags`. Encode/decode `raw_fallback` `Slots` ONLY when set (`0` extra bytes for normal segments!).
   - Add `FILE_STATUS_FAILED_RAW = 4`, `MANIFEST_FLAG_INDEX_FAILED_RAW = 1 << 3`, and hash `index_failed_as_raw_text` in `schema_hash`.

---

### Step 3: Lean CLI & TUI Integration (`crates/cli/`)

1. **`crates/cli/src/args.rs` & `config.rs`:**
   - Add paired `--no-fallback-raw-text` / `--fallback-raw-text` flags to `Arguments` (`conflicts_with` each other) and `#[serde(default = "default_true")] pub fallback_raw_text: bool` to `BuildConfigFile`, setting `BuildOptions.index_failed_as_raw_text` (default `true`).
2. **`crates/cli/src/runner.rs` & `output.rs`:**
   - Add `OwnedRawHit` and `ExecutedQuery::{raw_hits, raw_total, raw_emitted}`, executing via `execute_with_raw_cancellable` so structured hits and raw-fallback hits stay strictly separated.
   - Emit `"type": "raw_hit"` (`NdjsonRawHit`) and `raw_total`/`raw_emitted` on `query_done` in NDJSON, a separate `--- Raw fallback matches (N) ---` section in `table`, valid-JSON-only stdout + stderr notice in `compact`, and trailing `raw`-tagged lines in `ids`.
3. **`crates/cli/src/tui/app.rs`, `view.rs` & `record.rs`:**
   - Store `raw_hits` separately from structured `hits`; render a `── Raw fallback matches (N) ──` divider + `[RAW]` rows in `View::Records` when non-empty.
   - In `View::Detail`: when a raw-fallback hit is selected, show its parse error header and render raw UTF-8 lines directly with `@root` `MatchEvidence` highlight spans!

---

## 4. Incremental Commit Plan

1. **Commit 1 (`helpers::raw_text`):** Add `crates/core/src/helpers/raw_text.rs` + `raw_text.test.rs` (`RawTextRecord`, `is_likely_binary`, `RawTextMode`, `RawTextLoader` + `FileIndex<RawTextLoader>` persistence/refresh/compact tests).
2. **Commit 2 (`malformed fallback records + separate raw result section + persist`):** Add `Record::is_raw_fallback`, `BuildOptions.index_failed_as_raw_text` (default `true`), `MetadataField::RecordRaw`, `Segment.raw_fallback`, `RawFallbackResult` + `RawQueryOptions` + `execute_with_raw*` + `FileQuerySummary::{raw_total, raw_emitted}`, fallback staging in `build.rs`/`live.rs`, core dispatch in `scan.rs`/`files.rs` (including `load_raw_bytes`, `load_value`, `collect_evidence`, and dual-mode `search_failed`), `delta.rs`/`compact.rs` preservation, and `persist.rs` format bump + full round-trip tests.
3. **Commit 3 (`cli + tui + bench`):** Add `--no-fallback-raw-text`/`--fallback-raw-text` & `obj.json` `fallback_raw_text` (default `true`), `OwnedRawHit` / `ExecutedQuery.raw_hits`, NDJSON `"type": "raw_hit"` + `table`/`compact`/`ids` raw section formatting, TUI raw fallback section & detail view, and `RawTextLoader` + fallback benchmark verification in `bench_file_ingestion.rs` / `bench_musenalm_json`.

---

## 5. Verification, Unit Test Matrix & Benchmark Regression Plan

### Required Commands
```bash
cargo fmt --check
cargo test --workspace --all-targets --all-features
cargo test -p obj-core --no-default-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo run --release --example bench_file_ingestion -p obj-core --features file-ingestion
cargo run --release --example bench_musenalm_json -p obj-loader-json
```

### Required Unit Tests
1. **`helpers/raw_text.test.rs`:**
   - `RawTextMode::WholeFile`: FTS (`"foo"`, `"foo":i`), `/regex/`, `@file.name`, `@file.size`, `@root ~ "..."`, sorting, pagination, `MatchEvidence`, invalid UTF-8 lossy decoding, binary file (NUL byte) skipped when `skip_binary == true` and indexed when `skip_binary == false`.
   - `RawTextMode::Lines`: CRLF (`\r\n`) and LF (`\n`), trailing newline vs no trailing newline, exact `<rel_path>:<line>` IDs and byte ranges, `FileDelivery::Bytes` matches exact line slice.
   - `FileIndex<RawTextLoader>` save -> reopen (mmap & heap) -> `refresh()` (add/edit/delete) -> `compact()`.
2. **Malformed fallback & separate raw section tests (`raw_text.test.rs`, `persist.test.rs`, `crates/cli/src/output.test.rs`):**
   - **Per-record fallback in a multi-record file:** Custom JSONL loader emits 3 valid JSON lines and 1 broken JSON line via `RawTextRecord::fallback(&bytes[start..end])` from the same file:
     - All 4 slots are indexed in the same file (zero `failed_files()` since the file succeeded partially).
     - `execute` returns ONLY the 3 structured lines (`summary.total == 3`, `summary.raw_total == 1`, `summary.raw_emitted == 0`).
     - `execute_with_raw` on whole-record FTS/regex returns the 3 valid lines in `emit_structured` and the 1 broken line in `emit_raw` (`RawFallbackResult` with `error == None`, `payload == Some(broken_line)`, exact `@root` `MatchEvidence`)!
     - Structured field predicate matches the 3 valid JSON lines only (`summary.raw_total == 0`).
     - `@record.raw = true` returns 0 structured hits and 1 raw hit (`0` file scans); `@record.raw = false` returns 3 structured hits and `raw_total == 0` (`0` file scans).
     - `load_raw_bytes(handle)`, `load_value(handle)`, and `collect_evidence(handle)` succeed on the broken line without invoking `loader.decode`!
   - **Whole-file fallback (default `BuildOptions::default()`):** Mixed directory of valid JSON files + 2 malformed JSON files with default `BuildOptions` (`index_failed_as_raw_text == true`):
     - `failed_files()` still reports both malformed files with `FailureKind::Parse`.
     - `search_failed("needle", CaseSensitivity::Insensitive)` ALSO finds the malformed files via the fallback index (and returns `Err(Error::StaleSource(_))` if modified on disk).
     - Structured-only `execute` on `"needle"` returns ONLY valid JSON hits (`summary.total == valid_count`) while reporting `summary.raw_total == 2`!
     - `execute_with_raw` on `"needle"` / `"needle":i` / `/regex/` delivers valid JSON hits to `emit_structured` AND the 2 malformed files to `emit_raw` (`RawFallbackResult` carrying `error: Some(...)`, `failure_kind: Some(FailureKind::Parse)`, `payload: Some(raw_bytes)`, and exact `@root` `MatchEvidence` spans)!
     - Independent raw pagination (`RawQueryOptions { offset: 1, limit: Some(1), .. }`) paginates raw hits independently of structured `query.offset`/`query.limit`.
     - Field predicate (`year = 1800`) matches valid JSON files only (`summary.raw_total == 0`, never errors on fallback records!).
     - `@record.raw = true` returns 0 structured hits + 2 raw hits (`0` file scans); `@record.raw = false` returns valid JSON hits + `raw_total == 0` (`0` file scans).
   - **Fix-on-disk refresh lifecycle:** Fix one malformed JSON file to valid JSON -> `refresh()` -> `failed_files().len()` drops from 2 to 1, `summary.raw_total` drops from 2 to 1, and the repaired file now appears in structured `emit_structured` hits (and matches field predicates)!
   - **Unchanged refresh idempotence:** Calling `refresh()` when malformed files did NOT change on disk reports `files_unchanged`.
   - **Compaction & persistence round-trip:** `compact()` + `save()` + `open()` (mmap & heap) preserves `raw_fallback` bits, `failed_files()`, `RawFallbackResult.error`, and `@record.raw` exactness.
   - **Opt-out (`index_failed_as_raw_text: false`):** Legacy behavior preserved (`summary.raw_total == 0`; `FailedFile.grams` + `search_failed()` still work).
   - **CLI output formatting:** NDJSON emits `"type": "hit"` for structured hits and `"type": "raw_hit"` (with `raw`, `error`, `failure_kind`) for raw fallback hits + `raw_total`/`raw_emitted` on `query_done` (omitted when 0); `table` renders the separate `Raw fallback matches` section; `compact` emits valid JSON only.

### Required Benchmark Verification
1. Verify `bench_file_ingestion` and `bench_musenalm_json` (150-query pass) have **0% regression** with default `BuildOptions` (`index_failed_as_raw_text: true`, since valid collections have `raw_fallback == None` -> 0 extra bytes on disk and 0 extra work).
2. Add a `RawTextLoader` (`WholeFile` + `Lines`) verification in `bench_file_ingestion.rs` asserting exact FTS/regex counts and throughput.

## Implementation report

Completed 2026-12-01 on `integration/raw-text-index` from `b3324f8114`. The original specification was untracked in the main checkout. The integration worktree is `/home/simon/source/obj-integration-raw-text-index` and is retained for merge review. All three subordinate worktrees have been removed.

### Changes

- Added whole-file and line-oriented plain-text loading, byte-accurate ranges, lossy UTF-8 decoding, binary detection, and root-value matching and evidence.
- Indexed loader-emitted malformed rows independently of whole-file fallback settings. Whole-file fallback defaults on, preserves the file diagnostic and exposes the bytes through raw delivery. Opting out retains legacy failed-file search. The indexed `@record.raw` predicate distinguishes both sections without reading files.
- Added independently paginated structured and raw query results, cancellation support, byte loading and bounded evidence. The existing query APIs expose the raw count while continuing to deliver structured rows. The optional fallback slot mask lives with the segment indexes and survives refresh, compaction and reopen. SEG 5 and MANIFEST 8 require rebuilding caches from earlier versions. Normal segments omit the fallback mask.
- Added configuration and CLI overrides, separate raw output in NDJSON, table and IDs, a compact-output notice, and raw TUI navigation with highlighted source and diagnostics. Table snippets show the first text match even when it occurs far into a malformed file.

### Contributions

Core staging, projection and queries landed in `118b179e0d`, `12ed0107f9` and `a9464cfff9`. The user authorized parallel implementation. Branch `task/raw-text-index/loader` contributed `1b89077411` (merged in `bc92635244`), `task/raw-text-index/persistence` contributed `7485fbdb48` (merged in `3f11e149b5`), and `task/raw-text-index/ui` contributed `a8f9ed850e` (merged in `9338262642`). CLI snippet handling and its regression test landed in `274c6ebe87`.

### Validation

- `cargo fmt --check` and `cargo clippy --workspace --all-targets --all-features -- -D warnings` passed.
- `cargo test --workspace --all-targets --all-features` passed all 349 tests (31 CLI, 287 core, 31 JSON loader).
- `cargo test -p obj-core --no-default-features` passed 157 unit tests and three doctests.
- `cargo run --release --example bench_file_ingestion -p obj-core --features file-ingestion` passed. Both FTS and regex returned 16 whole-file hits and 2,048 line hits. One run measured 54.7 MB/s and 45.4 MB/s respectively during ingestion.
- `cargo run --release --example bench_musenalm_json -p obj-loader-json` passed all 150 expected query counts and page sizes over 148,486 records. The mixed fallback probe returned one structured hit and one raw hit.

Release benchmark comparison used Linux x86-64 on an Intel Core i9-13900K with rustc 1.100.0. The table shows medians of 16 runs per revision with alternating execution order and default build options. Both Musenalm executables read the same physical fixture in the original checkout. For comparison only, the integration example was recompiled with its fixture manifest path pointing to that checkout. An earlier separate-worktree measurement had shown a 1.6% increase in Musenalm build time. File benchmark timings aggregate the packed and sharded scenarios across worker counts, averaging three samples without counting repeated build timings.

| Metric | Base | Integration |
| --- | ---: | ---: |
| File ingestion build | 16.174 ms | 15.961 ms |
| File ingestion queries | 26.789 ms | 26.533 ms |
| Musenalm build | 301.524 ms | 294.628 ms |
| Musenalm 150-query pass | 693.856 ms | 690.606 ms |

All four measured medians met the performance target. No outstanding acceptance issues or dependency additions.
