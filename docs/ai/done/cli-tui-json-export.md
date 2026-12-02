# Task: Structured JSON Export in `obj` CLI Client and TUI (`obj-cli`)

- **Task ID:** `cli-tui-json-export`
- **Target Integration Branch:** `integration/cli-tui-json-export`
- **Target Integration Worktree:** `../obj-integration-cli-tui-json-export`
- **Depends On:** `core-json-export` (must be merged to `main` or stacked from its integration branch first)
- **Format Versions:** Unchanged (`SEG_FORMAT_VERSION = 7`, `MANIFEST_FORMAT_VERSION = 10`)
- **Status:** Detailed implementation blueprint ready for authorization (after `core-json-export`). **Do not start implementing until the user explicitly authorizes it.**
- **Repository rules to follow strictly:**
  - Read `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.
  - Never modify anything in `docs/human/`.
  - Never commit to, merge into, or push to `main` / `master`. Work only in `/home/simon/source/obj-integration-cli-tui-json-export` on `integration/cli-tui-json-export`.
  - Follow `docs/human/coding_style.md` and `docs/human/TIGER_STYLE.md`: every function `<= 70` lines, every line `<= 100` columns, doc-comment every `struct`, `enum`, and subtle invariant, all tests in separate `*.test.rs` files, zero `unsafe` code.

---

## 1. Problem & Motivation

After `core-json-export`, `obj-core` can stream any delivered `&dyn Record`, `FileResult`, `RawFallbackResult`, `FileCollection` handle, or `FileIndex` query directly to RFC 8259 JSON without materializing `Value` (`BTreeMap`) or converting to a caller's type. However, `obj-cli` and its interactive TUI still have four gaps:

1. **No valid single-document JSON export or file output in CLI:** `OutputFormat` only provides `ndjson`, `table`, `compact`, and `ids`. Users cannot run `obj ... --format json` (with optional `--pretty` / `--envelope`) or write output directly to a file with `-o / --output <FILE>`.
2. **CLI materializes `Value` and buffers every hit into `Vec<OwnedHit>`:** Even for `--format ndjson` and `--format compact`, `runner.rs` currently calls `Value::from_record(res.record)` on every hit and buffers all hits in memory before writing.
3. **`--format compact` uses a JSON-only raw-bytes hack:** `crates/cli/src/lib.rs:116` switches `--format compact` to `FileDelivery::Bytes` and calls `output::compact_json(bytes)` — bypassing `FileDelivery::Record`, breaking format-agnostic loaders, and ignoring loader-emitted domain canonicalization (`Date`, `Datetime`, `Ip`, `Relation`).
4. **No interactive JSON export in the TUI:** `obj --tui` has no way to export the active query's matching records (all matches, not just the currently scrolled 100-row virtual page) or the currently selected/inspected record to a `.json` or `.ndjson` file, and `view.rs::draw_raw_detail` still formats JSON through `serde_json::to_string_pretty(&v.as_serializable())` instead of `obj_core::record_to_json_string_pretty`.

**Goal:** Implement zero-DOM streaming structured JSON export in `obj` CLI (`--format json`, `--pretty`, `--envelope`, `--relations-as-id`, `-o/--output <FILE>`, plus zero-DOM streaming for `json`, `compact`, and `ndjson`) and in `obj --tui` (interactive `Overlay::Export` modal, `Ctrl+E` / `e` / `PaletteAction::ExportJson`, async cancellable streaming export, and Detail JSON view alignment).

---

## 2. Hard Invariants & Common Pitfalls (Read Before Writing Any Code)

The implementing agent MUST obey every item below without exception:

1. **NEVER call `Value::from_record` in the streaming CLI export path (`--format json`, `--format compact`, `--format ndjson`) or in TUI background export.**
   - Single-collection and unsorted multi-collection exports MUST stream `FileResult.record` directly inside the `FileIndex::execute_with_raw_cancellable` callback into `JsonStreamWriter` (or `NdjsonHit` using `SerializableRecord`).
   - Sorted multi-collection exports MUST collect only lightweight `(sort_keys, col_idx, LightHit)` during merge (extracting only sort keys via `ranked_sort_keys` / `FieldExtractor`, NEVER storing full `Value` for off-page candidates), slice `offset..offset+limit`, and stream each winning handle directly to JSON via `FileCollection::write_handle_json` (or `deliver_handle_json` helper)!
2. **REMOVE `output::compact_json` completely.**
   - Per `docs/human/coding_style.md`: do not keep legacy format-specific workarounds. `--format compact` MUST use `FileDelivery::Record` + `obj_core::JsonStreamWriter` (`JsonStreamFormat::Ndjson`).
3. **NEVER leave a partial/truncated JSON file on disk when an export fails or is cancelled.**
   - Both CLI `-o <FILE>` and TUI export MUST write through `AtomicFileWriter` (sibling temp file in the destination's parent directory, flushed and atomically renamed on `commit()`, unlinked in `Drop` if uncommitted).
4. **NEVER block the TUI render/event loop during export.**
   - TUI exports MUST execute on `self.rt.spawn(...)`, report completion via `AppEvent::ExportDone`, support cancellation via `CancelSource`/`CancelToken`, and cancel cleanly in `Drop for App` and when pressing `Esc` during an active export.
5. **NEVER change existing `--format ndjson` protocol event field names or `PROTOCOL_VERSION` (`1`).**
   - `run_start`, `hit`, `raw_hit`, `query_done`, `query_error`, `run_done`, `field`, `facet`, `facet_done` MUST remain schema-identical.
6. **ALWAYS preserve `io::ErrorKind::BrokenPipe` -> `ExitCode::Success` in CLI stdout streaming.**
7. **ALWAYS keep `--no-default-features` (`obj-cli` without `tui`) compiling and passing all tests.**
   - Do not reference `crate::tui` outside `#[cfg(feature = "tui")]`.
8. **NEVER add new crate dependencies to `crates/cli/Cargo.toml`.**
   - Reuse existing `obj-core`, `clap`, `serde`, `serde_json`, `tokio`, `ratatui`, `unicode-width`.

---

## 3. Exact File-by-File Blueprint

### New Files
1. `crates/cli/src/export_io.rs` — `AtomicFileWriter` (reused by both CLI `-o/--output` and TUI export) and `export_io.test.rs` unit tests.
2. `crates/cli/src/tui/export.rs` — TUI `ExportScope`, `ExportFormat`, `ExportPayload`, `ExportField`, `ExportModalState`, `ExportOutcome`, `ExportRunError`, `sanitize_filename_segment`, default filename logic, and async TUI export worker (keeps `app.rs` clean and every function `<= 70` lines).

### Modified Files
1. `crates/cli/src/args.rs` + `crates/cli/src/args.test.rs` — `OutputFormat::Json`, `--pretty`, `--envelope`, `--relations-as-id`, `-o/--output`, validation rules.
2. `crates/cli/src/output.rs` + `crates/cli/src/output.test.rs` — remove `compact_json`, add `NdjsonData<'a>` (`SerializableRecord` + `SerializableValue`), add direct streaming hit writers for `Ndjson`, `Json`, `Compact`, and add `--format json` support for `--fields` and `--facets`.
3. `crates/cli/src/runner.rs` + `crates/cli/src/runner.test.rs` — add zero-DOM streaming query execution (`stream_on_index` / `OpenedWorkspace::stream_query`) covering single-collection, unsorted multi-collection, and handle-based sorted multi-collection.
4. `crates/cli/src/lib.rs` — wire `-o/--output` (`AtomicFileWriter` vs stdout), route `Json` / `Compact` / `Ndjson` through streaming execution, pass `pretty` / `envelope` / `relations_as_id` (`main.rs` needs no edits).
5. `crates/cli/src/tui/mod.rs` — register `pub mod export;`, global `Ctrl+E`, Detail `e`, `Overlay::Export` key handling, `Esc` cancellation of active export.
6. `crates/cli/src/tui/app.rs` + `crates/cli/src/tui/app.test.rs` — `Overlay::Export`, `PaletteAction::ExportJson`, `AppEvent::ExportDone`, `export_modal`, `export_cancel`, `export_task`, `open_export_modal`, `start_export`, `cancel_active_export`.
7. `crates/cli/src/tui/view.rs` + `crates/cli/src/tui/view.test.rs` — `draw_export_overlay`, `draw_raw_detail` using `obj_core::record_to_json_string_pretty`, updated `Help` overlay, updated footer hints, export-in-progress header indicator.

---

## 4. Detailed Specification — CLI Client

### 4.1 `crates/cli/src/export_io.rs` (`AtomicFileWriter`)

```rust
//! Atomic buffered file writer for CLI `-o/--output` and TUI JSON export.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Buffered file writer targeting a sibling temporary file and atomically renaming on `commit`.
///
/// Dropping an uncommitted `AtomicFileWriter` removes the temporary file so failed or cancelled
/// exports never leave truncated JSON behind.
pub struct AtomicFileWriter {
    target: PathBuf,
    temp: PathBuf,
    writer: Option<BufWriter<File>>,
    bytes_written: u64,
    committed: bool,
}
```

Exact implementation rules:
1. `AtomicFileWriter::create(target: &Path) -> io::Result<Self>`:
   - Resolve `parent = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."))`.
   - Loop up to 16 attempts generating `temp = parent.join(format!(".obj-export.{}.{}.tmp", std::process::id(), TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)))` opened with `OpenOptions::new().write(true).create_new(true).open(&temp)` (retry only on `ErrorKind::AlreadyExists`).
   - Wrap in `BufWriter::with_capacity(64 * 1024, file)`.
2. `impl Write for AtomicFileWriter`:
   - Delegate `write` and `flush` to `self.writer.as_mut().expect("active writer")`, adding returned byte count to `self.bytes_written`.
3. `pub fn bytes_written(&self) -> u64 { self.bytes_written }`
4. `pub fn commit(mut self) -> io::Result<u64>`:
   - Take `writer`, call `writer.flush()?`, drop `writer` (closes fd), call `fs::rename(&self.temp, &self.target)?`, set `self.committed = true`, return `Ok(self.bytes_written)`.
5. `impl Drop for AtomicFileWriter`:
   - If `!self.committed`: drop `self.writer.take()`, ignore `let _ = fs::remove_file(&self.temp);`.

---

### 4.2 `crates/cli/src/args.rs`

1. Update `OutputFormat`:
   ```rust
   /// Output encoding for non-interactive CLI queries.
   #[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
   pub enum OutputFormat {
       /// Versioned newline-delimited JSON events (`run_start`, `hit`, `query_done`, `run_done`).
       #[default]
       Ndjson,
       /// Single valid RFC 8259 JSON array of structured records (or hit envelopes with `--envelope`/`--evidence`).
       Json,
       /// Human-readable aligned columns with a summary footer.
       Table,
       /// Newline-delimited compact JSON records (one structured record per line).
       Compact,
       /// Tab-separated `<collection>\t<id>\t<path>` per hit.
       Ids,
   }
   ```
2. Add exact fields to `Arguments`:
   ```rust
   /// Pretty-print `--format json` output with 2-space indentation.
   #[arg(long)]
   pub pretty: bool,

   /// Wrap exported hits in metadata envelopes (`collection`, `id`, `path`, `data`, ...).
   #[arg(long)]
   pub envelope: bool,

   /// Export `Event::Relation` values as plain ID strings instead of `{"collection","id"}` objects.
   #[arg(long = "relations-as-id")]
   pub relations_as_id: bool,

   /// Write primary query output to `FILE` (`-` writes to stdout).
   #[arg(short = 'o', long = "output", value_name = "FILE")]
   pub output: Option<PathBuf>,
   ```
3. Add exact validation checks in `Arguments::validate(&self)`:
   - `if self.pretty && self.format != OutputFormat::Json { return Err("--pretty is only valid with `--format json`".into()); }`
   - `if self.envelope && !matches!(self.format, OutputFormat::Json | OutputFormat::Compact) { return Err("--envelope is only valid with `--format json` or `--format compact`".into()); }`
   - `if self.relations_as_id && !matches!(self.format, OutputFormat::Json | OutputFormat::Compact) { return Err("--relations-as-id is only valid with `--format json` or `--format compact`".into()); }`
   - `if self.format == OutputFormat::Json && self.query_file.is_some() { return Err("--format json cannot be combined with --query-file (use --format ndjson or --format compact)".into()); }`
   - `if self.tui && self.output.is_some() { return Err("--output cannot be combined with --tui".into()); }`
4. Add helper method on `Arguments`:
   ```rust
   /// Relation encoding mode requested by CLI flags.
   pub fn relation_json_mode(&self) -> obj_core::RelationJsonMode {
       if self.relations_as_id {
           obj_core::RelationJsonMode::IdString
       } else {
           obj_core::RelationJsonMode::Object
       }
   }
   ```

---

### 4.3 `crates/cli/src/output.rs`

1. **Delete `pub fn compact_json(...)`** completely (and remove its old test in `output.test.rs`).
2. **Add `NdjsonData<'a>` enum** so `NdjsonHit<'a>` supports BOTH zero-DOM streamed `SerializableRecord<'a>` AND buffered `SerializableValue<'a, 'static>`:
   ```rust
   /// Borrowed record payload serialized directly into an NDJSON `hit` event's `data` field.
   enum NdjsonData<'a> {
       Record(obj_core::SerializableRecord<'a>),
       Value(SerializableValue<'a, 'static>),
   }

   impl Serialize for NdjsonData<'_> {
       fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
           match self {
               Self::Record(rec) => rec.serialize(serializer),
               Self::Value(val) => val.serialize(serializer),
           }
       }
   }
   ```
   Change `NdjsonHit<'a>::data` from `Option<SerializableValue<'a, 'static>>` to `Option<NdjsonData<'a>>`.
3. **Add `OutputOptions` struct** (or fields on `OutputWriter<W>`):
   ```rust
   /// Formatting flags controlling CLI output serialization.
   #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
   pub struct OutputOptions {
       pub format: OutputFormat,
       pub diagnostic: bool,
       pub pretty: bool,
       pub envelope: bool,
       pub relations: obj_core::RelationJsonMode,
   }
   ```
   - Keep `OutputWriter::new(writer: W, format: OutputFormat, diagnostic: bool)` calling `OutputWriter::with_options(writer, OutputOptions { format, diagnostic, ..Default::default() })` so existing tests keep compiling with minimal churn!
4. **Add direct streaming hit methods on `OutputWriter<W>`** (for zero-DOM streaming inside `runner.rs` callbacks):
   - `pub fn write_stream_ndjson_hit(&mut self, query_id: u64, pos: usize, collection: &str, res: &obj_core::FileResult<'_, '_>) -> io::Result<()>`:
     - Builds `NdjsonHit` directly from `res.hit`, `data: res.serializable_record().map(NdjsonData::Record)`, `raw: if res.record.is_none() { res.payload.map(String::from_utf8_lossy) } else { None }`, `matches: res.evidence.as_ref().map(|e| e.matches.as_slice())`, `matches_truncated: res.evidence.as_ref().map(|e| e.truncated)`.
     - Calls `serde_json::to_writer(&mut self.writer, &event).map_err(io::Error::other)?; self.writer.write_all(b"\n")`.
   - `pub fn write_stream_ndjson_raw_hit(&mut self, query_id: u64, pos: usize, collection: &str, res: &obj_core::RawFallbackResult<'_, '_>) -> io::Result<()>`:
     - Same exact `NdjsonRawHit` shape, directly from `res` without allocating `OwnedRawHit`.
   - `pub fn write_ndjson_query_done(&mut self, query_id: u64, query_text: &str, summary: &crate::runner::StreamQuerySummary) -> io::Result<()>`:
     - Emits the exact same `query_done` JSON event (including `raw_total`, `raw_emitted`, and `--diagnostic` `plans` + `io`).
5. **Exact `--format json` and `--format compact` behavior:**
   - **Query results (`write_query_result` for buffered `ExecutedQuery` AND streaming path):**
     - `stream_format = match (self.options.format, self.options.pretty) { (OutputFormat::Json, true) => JsonStreamFormat::JsonArrayPretty, (OutputFormat::Json, false) => JsonStreamFormat::JsonArray, (OutputFormat::Compact, _) => JsonStreamFormat::Ndjson, ... }`.
     - `include_metadata = self.options.envelope || has_evidence || locator_only` (where `has_evidence` is true when `--evidence` was passed).
     - Each structured `FileResult<'_, '_>` is written via `JsonStreamWriter::write_file_result(Some(collection), res, include_metadata)`.
     - Raw fallback matches: NOT mixed into the structured `Json` / `Compact` array/stream; if `raw_total > 0`, print the exact note on `stderr`:
       `"note: {raw_total} raw fallback match(es) omitted from JSON output; use --format ndjson or --format table to view"`.
     - For `OutputFormat::Json` (compact, not pretty), append a trailing `\n` after `]` so terminal/file output ends with a clean newline (`[...]\n` — valid RFC 8259 JSON!). (`JsonArrayPretty` already ends with `]\n`.)
   - **`--fields` under `OutputFormat::Json`:**
     - Collect all selected collections' field objects (`{"collection","path","indexed","scalar_order","kind","targets","is_multivalued"}`) into a single JSON array written with `serde_json::to_writer_pretty` (if `self.options.pretty`) or `serde_json::to_writer` + `\n`.
   - **`--facets` under `OutputFormat::Json`:**
     - Emit a single JSON object:
       ```json
       {
         "field": "<path>",
         "distinct_total": 42,
         "truncated": false,
         "scanned_candidates": 0,
         "buckets": [
           { "value": ..., "count": 10 }
         ]
       }
       ```
       formatted with `to_writer_pretty` (if `self.options.pretty`) or `to_writer` + `\n`.
   - **Buffered `write_compact_query` (when called directly by unit tests on `ExecutedQuery`):**
     - Replace `compact_json` with `obj_core::JsonStreamWriter::new(&mut self.writer, JsonStreamFormat::Ndjson, self.options.relations)` writing `hit.value` (since `Value` implements `Record`!) or metadata object if `hit.evidence.is_some()` / `self.options.envelope` / `hit.value.is_none()`.
     - Add `write_json_query` on `OutputWriter` similarly for `OutputFormat::Json`.

---

### 4.4 `crates/cli/src/runner.rs` (Zero-DOM Streaming Query Execution)

Add a streaming execution path alongside `execute_on_index_with_options` (do NOT break `execute_on_index_with_options`, which `--format table` and TUI's virtual page view continue to use!):

1. **Summary struct returned by streaming execution:**
   ```rust
   /// Aggregated summary returned after streaming a query across one or more collections.
   #[derive(Clone, Debug)]
   pub struct StreamQuerySummary {
       pub total: u64,
       pub emitted: u64,
       pub raw_total: u64,
       pub raw_emitted: u64,
       pub complete: bool,
       pub elapsed_ns: u128,
       pub first_hit_ns: Option<u128>,
       pub io: AggregatedIo,
       pub explanations: Vec<(String, Explanation)>,
   }
   ```
   Also implement `format_stream_diagnostic_line(summary: &StreamQuerySummary) -> String` (sharing one internal helper with `format_diagnostic_line`).

2. **Streaming callback trait or closure pair:**
   ```rust
   /// Stream structured and raw hits for `query` across `names` without materializing `Value`
   /// or buffering hits for single-collection and unsorted multi-collection queries.
   #[allow(clippy::too_many_arguments)]
   pub async fn stream_on_index_with_options<E, FStruct, FRaw>(
       index: &JsonIndex,
       names: &[&str],
       query: &Query<'static>,
       delivery: FileDelivery,
       evidence: SectionEvidence,
       cancel: &obj_core::CancelToken,
       mut on_structured: FStruct,
       mut on_raw: FRaw,
   ) -> Result<StreamQuerySummary, StreamError<E>>
   where
       FStruct: for<'a, 'b> FnMut(&str, obj_core::FileResult<'a, 'b>) -> Result<(), E>,
       FRaw: for<'a, 'b> FnMut(&str, obj_core::RawFallbackResult<'a, 'b>) -> Result<(), E>,
   ```
   With error type:
   ```rust
   /// Failure from streaming execution: cancellation, query/engine error, or sink error.
   #[derive(Debug)]
   pub enum StreamError<E> {
       Cancelled,
       Failed(String),
       Sink(E),
   }
   ```
   Exact execution routing inside `stream_on_index_with_options`:
   - **Case 1: `collections.len() == 1`**
     - Call `index.execute_with_raw_cancellable(name, Arc::new(query.clone()), delivery, evidence.structured(), raw, cancel, |res| on_structured(name, res), |raw| on_raw(name, raw))`.
     - Map `ExecuteError::Callback(e) => StreamError::Sink(e)`, `ExecuteError::Query(Error::Cancelled) => StreamError::Cancelled`, other `ExecuteError::Query(err) => StreamError::Failed(...)`.
     - **ZERO `Vec<OwnedHit>`, ZERO `Value::from_record`!**
   - **Case 2: `collections.len() > 1 && query.sort.is_empty()` (unsorted multi-collection)**
     - Freeze clock (`freeze_clock(query)`).
     - Loop over `collections` maintaining `remaining.offset`, `remaining.limit`, `raw.offset`, `raw.limit` (exact same pagination math as `execute_multi_unsorted`), calling `index.execute_with_raw_cancellable(...)` directly into `on_structured` / `on_raw`!
     - **ZERO `Vec<OwnedHit>`, ZERO `Value::from_record`!**
   - **Case 3: `collections.len() > 1 && !query.sort.is_empty()` (sorted multi-collection)**
     - Collect lightweight `LightHit` structs (ONLY `collection_idx`, `id`, `handle`, `ordinal`, `path`, `range`, `version`, `evidence: Option<MatchEvidence>` — **NO `value: Option<Value>`, NO `payload: Option<Vec<u8>>`**!).
     - During candidate ranking:
       - If all sort keys are non-relation data paths or metadata: extract ONLY the sort keys via `ranked_sort_keys(col, sorts, &res.hit, res.record)?` and drop `res.record` immediately (zero `Value::from_record`!).
       - If any sort key is a relation path (`related.contains(&true)`): extract ONLY the local relation hop `Value` (or resolve via `FieldExtractor`) — keep `Value` ONLY for relation-sort collections until `resolve_merge_keys` finishes, then drop it immediately before slicing!
     - Order & validate tied keys (`order_candidates`, `validate_tied_keys` generalized over `HitMeta`), slice winning `offset..offset+limit` page (`winners`).
     - Optionally call `collect_page_evidence` on winning handles if `evidence.structured().is_some()` and `evidence` was not already attached during relation execution.
     - For each winning `LightHit`:
       - If `delivery == FileDelivery::Locator`: construct `FileResult { evidence, hit: col.catalog().hit(ordinal), payload: None, record: None }` and call `on_structured(name, res)`.
       - If `delivery.needs_bytes()`: read exact bytes via `col.load_raw_bytes(handle).await` (or add a tiny `pub async fn deliver_handle<E>(&self, handle: RecordHandle, delivery: FileDelivery, evidence: Option<MatchEvidence>, emit: impl for<'a, 'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>) -> Result<(), ExecuteError<E>>` — **EVEN CLEANER:** implement `stream_winner_handle` in `runner.rs` using `col.load_raw_bytes(handle)` + `col.loader().decode(file_hit, &bytes, &mut scratch, &mut |record| ...)` directly passing `FileResult { evidence, hit: file_hit, payload, record: Some(record) }` to `on_structured(name, res)`!).
       - Wait — let's check: does `FileCollection<L>` expose `catalog().hit(ordinal)`? Let's verify: `col.loader().decode(...)` IS public on `FileLoader`, and `col.load_raw_bytes(handle)` IS public on `FileCollection<L>`, and `FileHit` can be constructed directly from `LightHit`'s `id`, `handle`, `ordinal`, `path`, `range`, `version` (`is_raw_fallback: false`), just like `crates/cli/src/tui/record.rs:302-310` already does!
       - **Exact winning-handle streaming in `runner.rs` (zero extra core API needed):**
         ```rust
         let bytes = col.load_raw_bytes(hit.handle).await.map_err(|e| StreamError::Failed(e.to_string()))?;
         let file_hit = obj_core::ingestion::FileHit {
             is_raw_fallback: false,
             id: &hit.id,
             handle: hit.handle,
             ordinal: hit.ordinal,
             path: &hit.path,
             range: hit.range.clone(),
             version: hit.version,
         };
         let payload = delivery.exposes_bytes().then_some(bytes.as_slice());
         let mut scratch = Default::default();
         let mut sink_err: Option<E> = None;
         let mut evidence = hit.evidence;
         let decode_res = col.loader().decode(file_hit.clone(), &bytes, &mut scratch, &mut |record| {
             let res = obj_core::FileResult {
                 evidence: evidence.take(),
                 hit: file_hit.clone(),
                 payload,
                 record: Some(record),
             };
             if let Err(err) = on_structured(name, res) {
                 sink_err = Some(err);
                 return Err(obj_core::Error::Reader("stream sink failed".into()));
             }
             Ok(())
         });
         if let Some(err) = sink_err { return Err(StreamError::Sink(err)); }
         decode_res.map_err(|e| StreamError::Failed(format!("collection `{name}`: {e}")))?;
         ```
         (And for `delivery == FileDelivery::Bytes` without record, skip `decode` and invoke `on_structured` directly with `payload: Some(&bytes), record: None`!)
       - Similarly stream winning `raw_hits` directly to `on_raw`.

---

### 4.5 `crates/cli/src/lib.rs`

1. **File output handling (`-o / --output <FILE>`):**
   - `run_cli_with_cancel(args, cwd, writer, cancel)` handles `args.output` directly (keeping `main.rs` unchanged and allowing `runner.test.rs` to test `-o <path>` directly without subprocesses):
     - If `args.output.as_deref().is_some_and(|p| p != Path::new("-"))`:
       - Open `let mut atomic = AtomicFileWriter::create(path)` (on error: `eprintln!("obj: {}: {err}", path.display()); return ExitCode::Operation;`).
       - Execute the CLI pipeline writing into `&mut atomic`.
       - Commit `atomic.commit()` **if and only if** the pipeline returns `ExitCode::Success` (on commit error: `eprintln!("obj: {}: {err}", path.display()); return ExitCode::Operation;`).
       - On any non-`Success` exit code (`Operation`, `Arguments`, `Cancelled`), drop `atomic` without committing so the temporary file is removed and no truncated/failed file is written.
     - Else (`args.output` is `None` or `Some("-")`): write into `writer` as before.
2. **Delivery mode selection in `lib.rs`:**
   ```rust
   let delivery = if args.locator_only || args.format == OutputFormat::Ids {
       FileDelivery::Locator
   } else {
       FileDelivery::Record
   };
   ```
   (Notice: `OutputFormat::Compact` and `OutputFormat::Json` both use `FileDelivery::Record`!)
3. **Format dispatch in `lib.rs`:**
   - When `args.format` is `OutputFormat::Json` or `OutputFormat::Compact`:
     - Compute `stream_format` (`JsonArray`, `JsonArrayPretty`, or `Ndjson`) and `include_metadata = args.envelope || args.evidence || args.locator_only`.
     - Create `let mut stream = obj_core::JsonStreamWriter::new(&mut buf_writer, stream_format, args.relation_json_mode());` (note: wrap in `OutputWriter` or drive directly).
     - Call `runner::stream_on_index_with_options(...)`:
       - `on_structured`: `stream.write_file_result(Some(col), &res, include_metadata)`
       - `on_raw`: `Ok(())` (raw fallback matches are counted in `summary.raw_total` and reported on `stderr`).
     - On `Ok(summary)`:
       - Call `stream.finish()` (and write trailing `\n` for `OutputFormat::Json` when `!args.pretty`), flush, print diagnostic line to `stderr` if `args.diagnostic`, print raw fallback note to `stderr` if `summary.raw_total > 0`.
     - On `Err(StreamError::Sink(JsonExportError::Io(e)))`: return `io_exit(e)` (preserving `BrokenPipe -> ExitCode::Success`!).
     - On `Err(StreamError::Sink(JsonExportError::Record(e)))`: `eprintln!("obj: query {query_id}: {e}"); queries_err += 1;`.
     - On `Err(StreamError::Cancelled)`: return `ExitCode::Cancelled`.
   - When `args.format == OutputFormat::Ndjson`:
     - Stream directly via `runner::stream_on_index_with_options(...)` using `out.write_stream_ndjson_hit(...)`, `out.write_stream_ndjson_raw_hit(...)`, and `out.write_ndjson_query_done(...)` (zero `Vec<OwnedHit>`, zero `Value::from_record`!).
   - When `args.format` is `OutputFormat::Table` or `OutputFormat::Ids`:
     - Keep `ws.execute_sections(...)` + `out.write_query_result(...)` unchanged.

---

## 5. Detailed Specification — Interactive TUI (`crates/cli/src/tui/`)

### 5.1 New Module: `crates/cli/src/tui/export.rs`

#### Exact Data Types
```rust
//! Interactive TUI JSON export modal state and async streaming export worker.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use obj_core::{
    CancelToken, EvidenceOptions, FileDelivery, JsonExportError, JsonOptions, JsonStreamFormat,
    JsonStreamWriter, JsonStyle, Query, RelationJsonMode,
};
use obj_loader_json::JsonIndex;

use crate::export_io::AtomicFileWriter;
use crate::runner::{OwnedHit, OwnedRawHit, SectionEvidence, StreamError};
use crate::tui::input::Input;

/// Whether the TUI exports all matches of the current query or only the selected record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportScope {
    AllMatches,
    SelectedRecord,
}

/// Output JSON format selectable in the TUI Export overlay.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportFormat {
    JsonPretty,
    JsonCompact,
    Ndjson,
}

/// Whether exported JSON contains bare records or metadata+evidence envelopes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportPayload {
    RecordsOnly,
    MetadataEnvelope,
}

/// Focusable row inside `Overlay::Export`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportField {
    Path,
    Scope,
    Format,
    Payload,
}

/// UI state for the interactive `Overlay::Export` modal.
#[derive(Clone, Debug)]
pub struct ExportModalState {
    pub path: Input,
    pub path_edited: bool,
    pub scope: ExportScope,
    pub format: ExportFormat,
    pub payload: ExportPayload,
    pub focus: ExportField,
    pub can_export_selected: bool,
    pub total_matches: u64,
    pub selected_collection: Option<String>,
    pub selected_id: Option<String>,
}

/// Telemetry returned when a background TUI export completes.
#[derive(Clone, Debug)]
pub struct ExportOutcome {
    pub path: PathBuf,
    pub records: u64,
    pub bytes: u64,
    pub elapsed_ns: u128,
}

/// Failure from a background TUI export task.
#[derive(Clone, Debug)]
pub enum ExportRunError {
    Cancelled,
    Failed(String),
}
```

#### Exact Helper Rules in `crates/cli/src/tui/export.rs`

1. **`sanitize_filename_segment(raw: &str) -> String`**:
   - Map each char `c`: keep if `c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')`, else `'_'`.
   - Trim leading `'.'` characters (prevents hidden dotfiles or `..`).
   - Truncate to at most `48` chars.
   - If empty after trimming, return `"record".into()`.
2. **`default_filename(scope, format, selected_collection, selected_id) -> String`**:
   - `ext = match format { ExportFormat::Ndjson => "ndjson", ExportFormat::JsonPretty | ExportFormat::JsonCompact => "json" };`
   - `ExportScope::AllMatches` => `format!("obj-export.{ext}")`
   - `ExportScope::SelectedRecord` =>
     - `col = sanitize_filename_segment(selected_collection.as_deref().unwrap_or("record"))`
     - `id = sanitize_filename_segment(selected_id.as_deref().unwrap_or("item"))`
     - `format!("{col}-{id}.{ext}")`
3. **`ExportModalState` methods:**
   - `new(default_scope, total_matches, selected_collection, selected_id)`:
     - `can_export_selected = selected_collection.is_some()`
     - `scope = if default_scope == ExportScope::SelectedRecord && can_export_selected { ExportScope::SelectedRecord } else { ExportScope::AllMatches }`
     - `format = ExportFormat::JsonPretty`, `payload = ExportPayload::RecordsOnly`, `focus = ExportField::Path`, `path_edited = false`.
     - `path = Input::with_text(default_filename(...))`.
   - `next_field(&mut self)` / `prev_field(&mut self)`: cycle through `[Path, Scope, Format, Payload]` wrapping modulo 4.
   - `toggle_focused(&mut self, forward: bool)`:
     - `ExportField::Scope`: if `self.can_export_selected`, flip `AllMatches <-> SelectedRecord`; if `!self.path_edited`, reset `self.path` to new `default_filename(...)`.
     - `ExportField::Format`: cycle `JsonPretty -> JsonCompact -> Ndjson` (or reverse if `!forward`); if `!self.path_edited`, reset `self.path` to new `default_filename(...)`.
     - `ExportField::Payload`: flip `RecordsOnly <-> MetadataEnvelope`.
     - `ExportField::Path`: no-op.
4. **Exact Background Export Jobs (`ExportJob` enum):**
   ```rust
   /// Self-contained snapshot passed to the Tokio export task (zero borrowing from `App`).
   pub enum ExportJob {
       AllMatches {
           index: JsonIndex,
           collections: Vec<String>,
           query: Query<'static>,
           include_evidence: bool,
       },
       LiveRecord {
           index: JsonIndex,
           hit: OwnedHit,
       },
       StandaloneRecord {
           hit: OwnedHit,
       },
       RawFallback {
           index: JsonIndex,
           hit: OwnedRawHit,
       },
   }
   ```
   Exact behavior of `pub async fn run_export_job(job: ExportJob, dest: PathBuf, format: ExportFormat, payload: ExportPayload, cancel: CancelToken) -> Result<ExportOutcome, ExportRunError>`:
   - Start `let started = Instant::now();`.
   - Create `let mut file = AtomicFileWriter::create(&dest).map_err(|e| ExportRunError::Failed(format!("{}: {e}", dest.display())))?;`.
   - Branch on `job`:
     - **`ExportJob::AllMatches`:**
       - `stream_fmt = match format { JsonPretty => JsonStreamFormat::JsonArrayPretty, JsonCompact => JsonStreamFormat::JsonArray, Ndjson => JsonStreamFormat::Ndjson };`
       - `include_meta = payload == ExportPayload::MetadataEnvelope;`
       - `evidence = if include_meta && include_evidence { SectionEvidence::All(Some(EvidenceOptions::default())) } else { SectionEvidence::All(None) };`
       - `let mut stream = JsonStreamWriter::new(&mut file, stream_fmt, RelationJsonMode::Object);`
       - Call `crate::runner::stream_on_index_with_options(&index, &name_refs, &query, FileDelivery::Record, evidence, &cancel, |col, res| stream.write_file_result(Some(col), &res, include_meta), |_| Ok(()))`!
       - On `Ok(_)`: `let records = stream.count(); stream.finish()?;` (if `format == ExportFormat::JsonCompact`, write trailing `b"\n"`).
       - Map `StreamError::Cancelled => ExportRunError::Cancelled`, `StreamError::Failed(m) => ExportRunError::Failed(m)`, `StreamError::Sink(e) => ExportRunError::Failed(e.to_string())`.
     - **`ExportJob::LiveRecord { index, hit }`:**
       - Look up `col = index.collection(&hit.collection)` (error if missing).
       - `style = match format { JsonPretty => JsonStyle::pretty(), JsonCompact | Ndjson => JsonStyle::Compact };`
       - `opts = JsonOptions { style, relations: RelationJsonMode::Object };`
       - If `payload == ExportPayload::RecordsOnly`:
         - Call `col.write_handle_json(hit.handle, &mut file, &opts).await` (streams directly with zero `Value::from_record`, works in `Record`, `Bytes`, AND `Locator` modes!).
         - Write trailing `b"\n"`.
       - If `payload == ExportPayload::MetadataEnvelope`:
         - Load raw bytes via `col.load_raw_bytes(hit.handle).await` and decode via `col.loader().decode(...)`, constructing `FileResult { evidence: hit.evidence.clone(), hit: file_hit, payload: None, record: Some(record) }` inside the decode callback and calling `obj_core::write_file_result_json(Some(&hit.collection), &res, &mut file, &opts)` + `file.write_all(b"\n")?`.
       - `records = 1`.
     - **`ExportJob::StandaloneRecord { hit }`:**
       - Same `style` / `opts`. If `hit.value.is_none()`, return `ExportRunError::Failed("standalone file could not be parsed as structured JSON".into())`.
       - If `payload == ExportPayload::RecordsOnly`: call `obj_core::write_record_json_with(val, &mut file, &opts)` + `file.write_all(b"\n")?`.
       - If `payload == ExportPayload::MetadataEnvelope`: construct `FileResult { evidence: hit.evidence.clone(), hit: file_hit, payload: None, record: Some(val) }` and call `obj_core::write_file_result_json(Some(&hit.collection), &res, &mut file, &opts)` + `file.write_all(b"\n")?`.
       - `records = 1`.
     - **`ExportJob::RawFallback { index, hit }`:**
       - Same `style` / `opts`. If `hit.payload.is_none()`, load via `col.load_raw_bytes(hit.handle).await`.
       - Construct `RawFallbackResult` borrowing `hit` fields and call `obj_core::write_raw_fallback_result_json(Some(&hit.collection), &raw_res, &mut file, &opts)` + `file.write_all(b"\n")?`.
       - `records = 1`.
   - Call `cancel.check().map_err(|_| ExportRunError::Cancelled)?;` before committing.
   - `let bytes = file.commit().map_err(|e| ExportRunError::Failed(format!("{}: {e}", dest.display())))?;`
   - Return `Ok(ExportOutcome { path: dest, records, bytes, elapsed_ns: started.elapsed().as_nanos() })`.

---

### 5.2 Exact Changes to `crates/cli/src/tui/app.rs`

1. Add `Overlay::Export` to `pub enum Overlay`.
2. Add `PaletteAction::ExportJson` to `pub enum PaletteAction`:
   - Update `PaletteAction::ALL` array length from `13` to `14`, placing `Self::ExportJson` right after `Self::SaveCache`.
   - `Self::ExportJson => ("Export results to JSON", "Ctrl+E")`.
   - In `execute_palette_action`: `PaletteAction::ExportJson => self.open_export_modal(ExportScope::AllMatches)`.
3. Add `AppEvent::ExportDone { result: Result<ExportOutcome, ExportRunError> }` to `enum AppEvent`.
4. Add fields to `App`:
   - `pub export_modal: Option<ExportModalState>`
   - `export_cancel: Option<obj_core::CancelSource>`
   - `export_task: Option<JoinHandle<()>>`
   - Initialize all three to `None` in both `App::start` and `App::from_opened`.
   - In `Drop for App`: call `self.cancel_active_export();` alongside `self.cancel_active_query();`.
5. Add methods on `App`:
   - `pub fn is_exporting(&self) -> bool { self.export_task.is_some() }`
   - `pub fn cancel_active_export(&mut self)`:
     - If `let Some(src) = self.export_cancel.take() { src.cancel(); }`
     - If `let Some(task) = self.export_task.take() { task.abort(); }`
     - If `self.bg_op.as_deref() == Some("Exporting JSON…") { self.bg_op = None; }`
   - `pub fn open_export_modal(&mut self, default_scope: ExportScope)`:
     - If `self.is_exporting()`: `self.set_toast("An export is already in progress (Esc to cancel)".into()); return;`
     - Determine `(selected_col, selected_id)`:
       - From `self.current_hit()` (`(&h.collection, &h.id)`) or `self.current_raw_hit()` (`(&r.collection, &r.id)`).
     - `self.export_modal = Some(ExportModalState::new(default_scope, self.total, selected_col, selected_id));`
     - `self.overlay = Some(Overlay::Export);`
   - `pub fn confirm_export(&mut self)`:
     - Take `modal = self.export_modal.take()`; set `self.overlay = None`.
     - Trim `modal.path.text`; if empty, `self.set_toast("Export path cannot be empty".into()); return;`.
     - Build `ExportJob`:
       - If `modal.scope == ExportScope::AllMatches`:
         - `query = self.current_query(0, None)` (all matches, NO 100-row limit!). On error -> toast & return.
         - `(index, collections) = self.workspace_index_and_scope()`. If empty -> toast `"No collections ready to export"` & return.
         - `ExportJob::AllMatches { index, collections, query, include_evidence: !query.terms.is_empty() }`
       - Else (`ExportScope::SelectedRecord`):
         - If `self.view == View::Detail && self.detail_standalone_hit.is_some()` -> `ExportJob::StandaloneRecord { hit: self.detail_standalone_hit.clone().unwrap() }`
         - Else if `let Some(raw) = self.current_raw_hit().cloned()` -> `ExportJob::RawFallback { index: self.workspace_index_and_scope().0, hit: raw }`
         - Else if `let Some(hit) = self.current_hit().cloned()` -> `ExportJob::LiveRecord { index: self.workspace_index_and_scope().0, hit }`
         - Else -> toast `"No record selected"` & return.
     - Create `CancelSource`, set `self.bg_op = Some("Exporting JSON…".into())`, spawn `run_export_job(...)` on `self.rt`, send `AppEvent::ExportDone { result }` over `self.tx`.
6. Handle `AppEvent::ExportDone { result }` in `App::poll_background()`:
   - Clear `self.export_cancel = None; self.export_task = None;`.
   - If `self.bg_op.as_deref() == Some("Exporting JSON…") { self.bg_op = None; }`
   - Match `result`:
     - `Ok(done)` => `self.set_toast(format!("Exported {} {} ({}) to {} in {} ms", done.records, if done.records == 1 { "record" } else { "records" }, format_bytes(done.bytes), done.path.display(), format_ms(done.elapsed_ns)));`
     - `Err(ExportRunError::Cancelled)` => `self.set_toast("Export cancelled".into());`
     - `Err(ExportRunError::Failed(msg))` => `self.set_toast(format!("Export failed: {msg}"));`

---

### 5.3 Exact Changes to `crates/cli/src/tui/mod.rs`

1. Add `pub mod export;` to `crates/cli/src/tui/mod.rs`.
2. In `handle_key`:
   - When `app.overlay == Some(Overlay::Export)`: dispatch to dedicated `handle_export_overlay_key(app, key)` BEFORE the generic `handle_overlay_key` so typing characters like `j`, `k`, or `Space` inside the path `Input` edits the path instead of scrolling!
   - Global shortcut (right next to `Ctrl+S`):
     ```rust
     KeyCode::Char('e') if ctrl => {
         let scope = if app.view == View::Detail {
             export::ExportScope::SelectedRecord
         } else {
             export::ExportScope::AllMatches
         };
         app.open_export_modal(scope);
         return;
     }
     ```
   - When `key.code == KeyCode::Esc && app.overlay.is_none() && app.is_exporting()`:
     - `app.cancel_active_export(); app.set_toast("Export cancelled".into()); return;`
3. In `handle_detail_key`:
   ```rust
   KeyCode::Char('e') => app.open_export_modal(export::ExportScope::SelectedRecord),
   ```
4. Exact `handle_export_overlay_key(app: &mut App, key: KeyEvent)`:
   - `KeyCode::Esc` => `app.overlay = None; app.export_modal = None;`
   - `KeyCode::Enter` => `app.confirm_export();`
   - `KeyCode::Tab | KeyCode::Down` => `if let Some(m) = &mut app.export_modal { m.next_field(); }`
   - `KeyCode::BackTab | KeyCode::Up` => `if let Some(m) = &mut app.export_modal { m.prev_field(); }`
   - Otherwise, match `modal.focus`:
     - `ExportField::Path` => `if let Some(true) = modal.path.handle_key(key) { modal.path_edited = true; }`
     - `ExportField::Scope | ExportField::Format | ExportField::Payload` =>
       - `KeyCode::Right | KeyCode::Char(' ')` => `modal.toggle_focused(true);`
       - `KeyCode::Left` => `modal.toggle_focused(false);`

---

### 5.4 Exact Changes to `crates/cli/src/tui/view.rs`

1. **`draw_raw_detail` (around line 1107):**
   Replace:
   ```rust
   .and_then(|v| serde_json::to_string_pretty(&v.as_serializable()).ok())
   ```
   With:
   ```rust
   .and_then(|v| obj_core::record_to_json_string_pretty(v).ok())
   ```
2. **`draw_overlay` match arm:**
   - Add `Overlay::Export => draw_export_overlay(frame, app, theme, area),`.
3. **Exact `draw_export_overlay(frame, app, theme, area)`:**
   - Use `centered_modal(area, 68, 12)` with border title `" Export JSON "`.
   - Render 4 rows + 1 blank line + 1 footer hint line:
     - Row 0 (`Path`): label `"  Path:    "` + `modal.path.text` (when focused, highlight row with `theme.surface_alt` and set terminal cursor `frame.set_cursor_position(...)` using `modal.path.cursor_display_width()`).
     - Row 1 (`Scope`): label `"  Scope:   "` + either `"All query matches ({total})"` or `"Selected record ({col}:{id})"` (show `‹ ... ›` arrows when toggleable).
     - Row 2 (`Format`): label `"  Format:  "` + `"‹ JSON (pretty) ›"` / `"‹ JSON (compact) ›"` / `"‹ NDJSON ›"`.
     - Row 3 (`Payload`): label `"  Payload: "` + `"‹ Records only ›"` / `"‹ With metadata & evidence ›"`.
     - Hint line: `"  Tab/↑↓ field · ←→/Space toggle · Enter export · Esc cancel"`.
4. **Update `draw_help_overlay` and `draw_footer`:**
   - In `Help` overlay: add `("  Ctrl+E", "Export query results or selected record to JSON")`.
   - In `draw_footer` for `View::Detail`: include `("e", "export")` right beside `("r", "raw")`.
   - In `draw_footer` for `View::Records`: include `("Ctrl+E", "export")` in the hint strip.

---

## 6. Exact Test Matrix (Required Tests & Assertions)

### 6.1 `crates/cli/src/export_io.test.rs`
1. `atomic_file_writer_commits_and_replaces_existing_file`
2. `atomic_file_writer_drop_cleans_up_temp_file_without_touching_target`

### 6.2 `crates/cli/src/args.test.rs`
1. `parses_json_format_pretty_envelope_relations_as_id_and_output`
2. `rejects_pretty_without_json_format`
3. `rejects_envelope_and_relations_as_id_for_table_ids_and_ndjson`
4. `rejects_json_format_with_query_file`
5. `rejects_output_with_tui`

### 6.3 `crates/cli/src/output.test.rs`
1. Update existing tests (remove `compact_json_strips_whitespace_outside_strings_only`).
2. `json_format_emits_compact_pretty_envelope_and_empty_array`
3. `json_format_supports_fields_and_facets`

### 6.4 `crates/cli/src/runner.test.rs`
1. `cli_format_json_compact_and_pretty_preserve_domain_types_and_exact_decimals`:
   - Test with typed `Date`/`Datetime`/`Ip`/`Id`/`Relation` fields and decimal `"1.20"` / `"1e500"`; verify `--format json`, `--format json --pretty`, `--format json --envelope`, `--format json --relations-as-id`, `--format json --evidence`, and `--format compact` (confirming `compact` now emits canonical typed JSON via `FileDelivery::Record`!).
2. `cli_output_flag_writes_valid_json_file_and_cleans_up_on_error`:
   - Run `run_cli` with `-o <temp>/out.json --format json --pretty` and verify file exists, parses as valid JSON, and `stdout` buffer received 0 bytes.
   - Run `run_cli` with `-o <temp>/out.json` on a bad query or pre-cancelled token and verify no `.tmp` files remain and no truncated `out.json` is written.
3. `cli_streaming_multi_collection_unsorted_and_sorted_export_matches_oracle`:
   - Multi-collection workspace with 2 collections: verify `--format json`, `--format compact`, and `--format ndjson` for unsorted, sorted (`SORT BY ... DESC --offset 1 --limit 3`), relation-sorted, and `--locator-only` queries.
4. `cli_streaming_broken_pipe_exits_with_success`:
   - Custom `Write` returning `BrokenPipe` after 10 bytes on `--format json`, `--format compact`, and `--format ndjson`; assert `run_cli` returns `ExitCode::Success`.

### 6.5 `crates/cli/src/tui/app.test.rs` & `crates/cli/src/tui/view.test.rs`
1. `tui_export_all_matches_exceeding_page_size_streams_all_records`:
   - Create 150 records (`> PAGE_SIZE = 100`), launch TUI, open `Overlay::Export` (`Ctrl+E`), test `JsonPretty`, `JsonCompact`, and `Ndjson`, confirm export, poll background until `AppEvent::ExportDone`, verify all 150 records are in the output file and toast reports `"Exported 150 records"`.
2. `tui_export_selected_record_works_in_locator_mode`:
   - Set `app.delivery = FileDelivery::Locator`, open `Overlay::Export` with `ExportScope::SelectedRecord` (e.g. from Detail view via `e`), export to `<dir>/one.json`, verify valid JSON object with full record fields despite zero payload loaded beforehand!
3. `tui_export_overlay_default_filename_updates_until_user_edits_path`:
   - Verify toggling `Scope` / `Format` updates `modal.path` (`obj-export.json` -> `obj-export.ndjson` -> `<col>-<id>.ndjson`), and once the user types into `Path`, further toggles preserve the custom path.
4. `tui_export_invalid_directory_shows_error_toast_without_crashing`
5. `tui_export_overlay_renders_cleanly` (in `view.test.rs`):
   - Open `Overlay::Export`, render with `TestBackend`, assert `"Export JSON"`, `"Path:"`, `"Scope:"`, `"Format:"`, `"Payload:"` appear cleanly in the buffer.

---

## 7. Incremental Commit Plan

1. **Commit 1 (`feat(cli): add AtomicFileWriter, --format json, --pretty, --envelope, --output and streaming JSON export`):**
   - `crates/cli/src/export_io.rs`, `export_io.test.rs`
   - `crates/cli/src/args.rs`, `args.test.rs`
   - `crates/cli/src/output.rs`, `output.test.rs`
   - `crates/cli/src/runner.rs`, `runner.test.rs`
   - `crates/cli/src/lib.rs`
   - Push immediately after commit.
2. **Commit 2 (`feat(tui): add interactive Export JSON overlay, async streaming export, and core JSON detail formatting`):**
   - `crates/cli/src/tui/export.rs`
   - `crates/cli/src/tui/app.rs`, `app.test.rs`
   - `crates/cli/src/tui/mod.rs`
   - `crates/cli/src/tui/view.rs`, `view.test.rs`
   - Push immediately after commit.

---

## 8. Verification Plan

### Required Commands (ALL must pass with 0 warnings)
```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo clippy -p obj-cli --no-default-features --all-targets -- -D warnings
cargo test --workspace --all-targets --all-features
cargo test -p obj-cli --no-default-features --all-targets
cargo test --workspace --doc --all-features
```

### Release Smoke & Performance Check
Run in release mode against `examples/musenalm` and record timings in the implementation report:
```bash
cargo run --release -p obj-cli -- --config examples/musenalm/obj.json --fts "Goethe" --format json --pretty --limit 5
cargo run --release -p obj-cli -- --config examples/musenalm/obj.json --fts "Goethe" --format compact --limit 50 -o /tmp/musenalm-export.ndjson
cargo run --release -p obj-cli -- --config examples/musenalm/obj.json --fts "Goethe" --format ndjson --limit 50 --diagnostic > /dev/null
```
Confirm `--format ndjson` and `--format compact` match or outperform the base revision with zero `Value::from_record` overhead on streamed deliveries, and remove `/tmp/musenalm-export.ndjson` after checking it parses with `jq` / `python3 -m json.tool`.

## Implementation report

Completed `cli-tui-json-export` on 2026-12-02 on `integration/cli-tui-json-export`.
The branch starts at the completed core report `efa0319059`. Its underlying main revision is
`735420ae14`. One agent implemented and verified both tasks. The integration worktree at
`/home/simon/source/obj-integration-cli-tui-json-export` is retained for review.

Commit `1f2cc8e9b7` adds atomic CLI output, JSON arrays, typed compact export, and borrowed
NDJSON protocol delivery. Unsorted pages stream as the engine emits them. Sorted pages retain
catalog metadata, projected sort keys and evidence until the final winners are known. Structured
and raw matches keep independent offsets and limits. Winner reads report actual file opens.

Commit `e8dda81416` adds the background TUI exporter and modal. Ctrl+E opens the modal and
e selects export in detail view. All-matches export rebuilds the active query without a page
limit. Selected records can be loaded by handle, including locator-only results. Tests cover
all three formats with 150 matches, exact decimals, relation output, evidence, raw fallbacks,
keyboard behavior, errors, cancellation, destination preservation and broken pipes.

Commit `47b3a5d48b` records the initial compact throughput gap. The user explicitly retained
the speed target and authorized JSON-loader optimization. Commit `e392106ad6` introduces a
bounded per-worker index of byte offsets for supported layouts. It borrows scalar data and
reuses allocation across files. The general Sonic reader handles ambiguous keys, unsupported
escapes, oversized or unusually dense documents, and malformed input. Comparison tests cover
typed values, exact numeric spelling, malformed byte mutations and Unicode folding. Commit
`23462990bc` keeps field-only scans on the shallow path and consolidates CLI query dispatch.

### Verification

All six commands in the verification plan passed. Workspace tests ran 441 tests across the
three crates, CLI tests without default features ran 37, and six doctests passed. Both Clippy
runs used `-D warnings`. No dependencies or persistence-format versions changed.

The release smoke commands above ran against the open Musenalm cache on an i9-13900K with
Rust 1.100.0. Wall times including Cargo invocation were 166.35 ms for five pretty
JSON records, 172.44 ms for 50 compact records written atomically, and
165.79 ms for 50 NDJSON hits with diagnostics. All emitted documents and lines parsed,
and the temporary compact file was removed.

### Release comparison

Both binaries used the same configuration, input data and warm cache. A single query used
`--fts Goethe --limit 50`. The batch used a query file containing thirty lines of
`"Goethe"` with the same limit. Output went to /dev/null. The table gives median process
wall time in milliseconds across alternating base and integration runs, after two warm-ups.
There were twelve measured pairs for each single-query format and eight pairs for each batch.

| Format | Workload | Main base (ms) | Integration (ms) |
| --- | --- | ---: | ---: |
| Compact | single | 112.38 | 111.94 |
| Compact | batch | 244.47 | 234.37 |
| NDJSON | single | 118.46 | 111.09 |
| NDJSON | batch | 406.44 | 222.91 |

The separate release `bench_musenalm_json` executable passed all 150 legacy and 330 extended
queries on both revisions in each of three paired runs. Counts and page sizes agreed throughout,
and all applicable evidence and zero-scan checks passed. Median combined query-pass time was
2075 ms on base and 2124 ms on integration. These query-suite timings cover
the broader engine workload. The export comparison above measures the CLI formats directly.
