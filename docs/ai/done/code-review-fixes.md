# Task: Code Review Fixes (Core Decode Guards, Zero-Clone TUI Render, Bounded File Read & Streaming NDJSON)

- **Task ID:** `code-review-fixes`
- **Base Branch / Commit:** `main` (`0ba76311b0`)
- **Target Integration Branch:** `integration/code-review-fixes`
- **Target Integration Worktree:** `../obj-integration-code-review-fixes`
- **Status:** Planned (ready for implementation)

---

## 0. Mandatory Rules & Workflow Setup

Read and obey these rules **before** touching any file:

1. **Never edit anything under `docs/human/`.**
2. **Never commit directly onto `main`.** Do all work inside a separate git worktree on branch `integration/code-review-fixes`.
3. **Comment every struct** you add (`/// ...` doc comment above `struct Foo`).
4. **All tests go in separate `*.test.rs` files** — never add `#[test]` or `mod tests { ... }` inline in a production `.rs` file.
5. **Keep every function you write or edit ≤ 70 lines** (`docs/human/TIGER_STYLE.md`).
6. **Add at least 2 assertions per non-trivial function** where invariants apply, and **never** use `unsafe`.
7. **Always run cargo commands with `--locked --offline`** (this workspace builds offline).

### Step 0.1 — Create the integration worktree and active task copy

Run these exact commands from `/home/simon/source/obj`:

```bash
git worktree add -b integration/code-review-fixes ../obj-integration-code-review-fixes main
mkdir -p docs/ai/current
cp docs/ai/tasks/code-review-fixes.md docs/ai/current/code-review-fixes.md
```

From this point forward, **every file edit and every `cargo` / `git` command MUST be executed inside `../obj-integration-code-review-fixes`**, NOT in `/home/simon/source/obj`.

---

## 1. Scope Overview (6 Focused Changes)

You will implement these exact 6 changes in order, verifying compilation and tests after each milestone:

| # | Crate | File(s) | Goal |
|---|---|---|---|
| **1** | `obj-core` | `crates/core/src/query/files.rs` + `crates/core/src/ingestion/files/delivery.test.rs` | Reject `FileLoader::decode` emitting >1 record in both `load_value` and `execute`, AND extract `deliver_page()` out of `execute()` so `obj-core` has **0 functions > 70 lines**. |
| **2** | `obj-core` | `crates/core/src/model/literal.rs` | Clarify doc comments on `SerializableValue` (exact `i64`/`u64`/`f64` JSON range + string fallback) and `extract_field` (first-match vs `Value::from_record` last-write-wins on duplicate keys). |
| **3** | `obj-cli` | `crates/cli/src/tui/app.rs`, `crates/cli/src/tui/view.rs`, `crates/cli/src/tui/mod.rs` | Eliminate per-frame deep-cloning of `OwnedHit` and `Value` in TUI rendering (`draw_results_table`, `draw_preview_pane`, `draw_detail_view`, `toggle_detail_cursor_branch`) by borrowing `Option<&Value>` directly. |
| **4** | `obj-cli` | `crates/cli/src/tui/app.rs` + `crates/cli/src/tui/app.test.rs` | Cap synchronous `View::Files` detail reads (`open_selected_file_detail`) to **8 MiB** (`MAX_FILE_DETAIL_BYTES`), checking file length before reading and showing a toast if exceeded. |
| **5** | `obj-cli` | `crates/cli/src/output.rs` + `crates/cli/src/output.test.rs` | Stream NDJSON `hit` events directly via a `#[derive(Serialize)] struct NdjsonHit<'a>` instead of allocating an intermediate `serde_json::Value` map and silently swallowing `to_value` errors. |
| **6** | Workspace | Full verification + report | Run the complete `fmt`, `clippy`, `test`, and doc-test matrix (including `--no-default-features`), record the completion report in `docs/ai/done/code-review-fixes.md`, commit and push `integration/code-review-fixes`. |

---

## 2. Detailed Step-by-Step Instructions

### Milestone 1 — `obj-core` Fixes (Items #1 & #2)

#### 2.1 Guard against multiple `decode()` emits & split `execute()` in `crates/core/src/query/files.rs`

Open `crates/core/src/query/files.rs`.

1. **Edit `load_value` (currently lines 18–29):**
   Currently:
   ```rust
   pub async fn load_value(&self, handle: RecordHandle) -> Result<Value, Error> {
       let (ordinal, bytes) = self.catalog.read_handle_bytes(handle).await?;
       let hit = self.catalog.hit(ordinal);
       let mut scratch = L::Scratch::default();
       let mut value = None;
       self.loader
           .decode(hit, &bytes, &mut scratch, &mut |record| {
               value = Some(Value::from_record(record)?);
               Ok(())
           })?;
       value.ok_or_else(|| Error::Reader("loader decode emitted no record".into()))
   }
   ```
   Change the closure body so a second emit returns `Err(Error::Reader(...))`:
   ```rust
   pub async fn load_value(&self, handle: RecordHandle) -> Result<Value, Error> {
       let (ordinal, bytes) = self.catalog.read_handle_bytes(handle).await?;
       let hit = self.catalog.hit(ordinal);
       let mut scratch = L::Scratch::default();
       let mut value = None;
       self.loader
           .decode(hit, &bytes, &mut scratch, &mut |record| {
               if value.is_some() {
                   return Err(Error::Reader(
                       "loader decode emitted multiple records".into(),
                   ));
               }
               value = Some(Value::from_record(record)?);
               Ok(())
           })?;
       value.ok_or_else(|| Error::Reader("loader decode emitted no record".into()))
   }
   ```

2. **Split `deliver_page` out of `execute` (currently lines 42–148) AND add the multi-emit guard:**
   - Currently `execute` is 107 lines (the only function in `obj-core` > 70 lines).
   - Replace lines 70–138 of `execute` with a call to a new private helper `deliver_page` and a smaller `deliver_decoded_page` helper so **every function in `crates/core/src/query/files.rs` is ≤ 70 lines**:
   ```rust
        let mut summary = self.file_summary(total, page.len(), &scan);
        let first_hit_ns = self
            .deliver_page(&page, scan, delivery, started, &mut summary, emit)
            .await?;
        summary.first_hit_ns = first_hit_ns;
        assert_eq!(summary.first_hit_ns.is_some(), summary.emitted > 0);
        if !delivery.needs_bytes() {
            assert_eq!(summary.delivery_files_opened, 0);
            assert_eq!(summary.payload_bytes_reused, 0);
            assert_eq!(summary.payload_bytes_read, 0);
        }
        summary.elapsed_ns = started.elapsed().as_nanos();
        Ok(summary)
    }

    async fn deliver_page<'a, E>(
        &'a self,
        page: &[usize],
        scan: ScanOutput,
        delivery: FileDelivery,
        started: Instant,
        summary: &mut FileQuerySummary,
        mut emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<Option<u128>, ExecuteError<E>> {
        if !delivery.needs_bytes() || page.is_empty() {
            drop(scan.retained);
            let mut first_hit_ns = None;
            for &ordinal in page {
                assert!(
                    !self
                        .catalog
                        .tombstones
                        .is_deleted(self.catalog.sources.handle(ordinal))
                );
                let hit = self.catalog.hit(ordinal);
                first_hit_ns.get_or_insert_with(|| started.elapsed().as_nanos());
                emit(FileResult {
                    hit,
                    payload: None,
                    record: None,
                })
                .map_err(ExecuteError::Callback)?;
            }
            return Ok(first_hit_ns);
        }
        if !delivery.needs_record() {
            let mut first_hit_ns = None;
            self.catalog
                .deliver_bytes(page, scan.retained, summary, |ordinal, bytes| {
                    let hit = self.catalog.hit(ordinal);
                    first_hit_ns.get_or_insert_with(|| started.elapsed().as_nanos());
                    emit(FileResult {
                        hit,
                        payload: Some(bytes),
                        record: None,
                    })
                    .map_err(ExecuteError::Callback)
                })
                .await?;
            return Ok(first_hit_ns);
        }
        self.deliver_decoded_page(page, scan, delivery.exposes_bytes(), started, summary, emit)
            .await
    }

    async fn deliver_decoded_page<'a, E>(
        &'a self,
        page: &[usize],
        scan: ScanOutput,
        expose_bytes: bool,
        started: Instant,
        summary: &mut FileQuerySummary,
        mut emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<Option<u128>, ExecuteError<E>> {
        assert!(!page.is_empty());
        let mut first_hit_ns = None;
        let mut scratch = L::Scratch::default();
        self.catalog
            .deliver_bytes(page, scan.retained, summary, |ordinal, bytes| {
                let hit = self.catalog.hit(ordinal);
                let mut callback_err: Option<E> = None;
                let mut emitted = false;
                let decode_res =
                    self.loader
                        .decode(hit.clone(), bytes, &mut scratch, &mut |record| {
                            if emitted {
                                return Err(Error::Reader(
                                    "loader decode emitted multiple records".into(),
                                ));
                            }
                            emitted = true;
                            first_hit_ns.get_or_insert_with(|| started.elapsed().as_nanos());
                            match emit(FileResult {
                                hit: hit.clone(),
                                payload: expose_bytes.then_some(bytes),
                                record: Some(record),
                            }) {
                                Ok(()) => Ok(()),
                                Err(err) => {
                                    callback_err = Some(err);
                                    Err(Error::Cancelled)
                                }
                            }
                        });
                if let Some(err) = callback_err {
                    return Err(ExecuteError::Callback(err));
                }
                decode_res?;
                if !emitted {
                    return Err(Error::Reader("loader decode emitted no record".into()).into());
                }
                Ok(())
            })
            .await?;
        assert!(first_hit_ns.is_some());
        Ok(first_hit_ns)
    }
   ```
   **GOTCHA CHECK:**
   - Passing `scan: ScanOutput` (which is already imported on line 9 of `crates/core/src/query/files.rs`) avoids needing to expose the private `ingestion::files::read` module. Do NOT change any module visibility.
   - Verify `execute`, `deliver_page`, and `deliver_decoded_page` are each **≤ 70 lines**!

#### 2.2 Clarify doc comments in `crates/core/src/model/literal.rs`

Open `crates/core/src/model/literal.rs`.

1. **Lines 29–33 (`SerializableValue` doc comment):** Update to accurately reflect `serde_json::Number` semantics:
   ```rust
   /// Borrowed `serde::Serialize` adapter for [`Literal`] / [`Value`].
   ///
   /// Numbers serialize via `serde_json::Number` (exact 64-bit signed/unsigned integers and
   /// IEEE-754 `f64` floats), falling back to a string token for numbers outside `f64` range.
   /// Kept as a wrapper so `Literal` retains its direct zero-overhead `impl Record` without
   /// conflicting with the blanket `impl<T: Serialize> Record for T`.
   pub struct SerializableValue<'a, 'b>(&'a Literal<'b>);
   ```
2. **Line 291 (`extract_field` doc comment):** Add a note about duplicate object keys:
   ```rust
   /// Extract one field from a streaming [`Record`] along `path` without materializing sibling fields.
   ///
   /// For objects with duplicate keys, this returns the first matching field encountered (unlike
   /// [`Value::from_record`], which inserts into a `BTreeMap` and retains the last value).
   pub fn extract_field(record: &dyn Record, path: &Path) -> Result<Option<Value>, Error> {
   ```

#### 2.3 Add unit test for multi-emit `FileLoader::decode` rejection in `crates/core/src/ingestion/files/delivery.test.rs`

Open `crates/core/src/ingestion/files/delivery.test.rs` and read the bottom of the file (around lines 430–470) to see how `JsonLoader`, `Folder`, `runtime()`, and `workers(1)` are used.

Add a new `#[test]` function `decode_rejects_multiple_emits_in_execute_and_load_value`:
- Define a tiny local wrapper struct (with a `///` doc comment!):
  ```rust
  /// Test loader whose `decode` intentionally emits two records for one hit.
  struct DoubleEmitLoader(JsonLoader);
  ```
- Delegate `discover`, `path_order`, `records`, and `scan` to `self.0`, and in `decode`:
  ```rust
  fn decode(
      &self,
      hit: FileHit<'_>,
      bytes: &[u8],
      scratch: &mut Self::Scratch,
      emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
  ) -> Result<(), Error> {
      self.0.decode(hit.clone(), bytes, scratch, emit)?;
      self.0.decode(hit, bytes, scratch, emit)
  }
  ```
- Write 1 valid JSON file (`{"id":"r0","tag":"alpha"}`), build `FileCollection::build(DoubleEmitLoader(loader), Settings::default(), workers(1))`, and assert:
  1. `files.execute(Query::default(), FileDelivery::Record, |_| Ok::<_, ()>(())).await` returns `Err(ExecuteError::Query(Error::Reader(msg)))` where `msg.contains("multiple records")`.
  2. Grab the live `RecordHandle` via `FileDelivery::Locator`, call `files.load_value(handle).await`, and assert it returns `Err(Error::Reader(msg))` where `msg.contains("multiple records")`.

#### 2.4 Verify & Commit Milestone 1

Run inside `../obj-integration-code-review-fixes`:
```bash
cargo fmt --all
cargo clippy -p obj-core --all-targets --all-features --locked --offline -- -D warnings
cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings
cargo test -p obj-core --all-targets --all-features --locked --offline
cargo test -p obj-core --no-default-features --locked --offline
```
All tests and clippy checks MUST pass with zero warnings. Then commit:
```bash
git add crates/core/src/query/files.rs crates/core/src/model/literal.rs crates/core/src/ingestion/files/delivery.test.rs
git commit -m "fix(core): guard against multi-emit decode, split execute(), and clarify Value docs"
```

---

### Milestone 2 — `obj-cli` Fixes (Items #3, #4, & #5)

#### 2.5 Eliminate per-frame `OwnedHit` / `Value` cloning in TUI (`app.rs`, `view.rs`, `mod.rs`)

**Why this bug exists:**
Right now `view.rs` calls `let hit = app.hits[idx].clone(); let parsed = app.parsed_hit(&hit);` inside `draw_results_table`, `draw_preview_pane`, `draw_detail_view`, and `tui/mod.rs::toggle_detail_cursor_branch`. `parsed_hit` returns `Option<Value>` by calling `val.clone()`, so every visible row clones the entire `OwnedHit` AND deep-clones the entire `Value` tree (`BTreeMap` + all nested `String`s) on every single redraw frame!

**Exact replacement design (zero clones in `Record` mode, zero `Value` clones in `Bytes` mode):**

1. **In `crates/cli/src/tui/app.rs` (around line 1105):**
   Replace `parsed_hit(&mut self, hit: &OwnedHit) -> Option<Value>` with three small methods:

   ```rust
   /// Ensure decoded `Value`s exist in `parsed_cache` for visible `Bytes`-mode hits in `range`.
   ///
   /// In `Record` mode (`hit.value.is_some()`), this is a zero-allocation no-op.
   pub fn ensure_hits_parsed(&mut self, range: std::ops::Range<usize>) {
       let end = range.end.min(self.hits.len());
       for idx in range.start..end {
           if self.hits[idx].value.is_some() || self.hits[idx].payload.is_none() {
               continue;
           }
           let key = hit_cache_key(&self.hits[idx]);
           if self.parsed_cache.contains_key(&key) {
               continue;
           }
           if let Some(parsed) = decode_hit_value(&self.hits[idx]) {
               if self.parsed_cache.len() > 2_000 {
                   self.parsed_cache.clear();
               }
               self.parsed_cache.insert(key, parsed);
           }
       }
   }

   /// Ensure the currently selected hit (in `View::Records` or `View::Detail`) is decoded if needed.
   pub fn ensure_current_hit_parsed(&mut self) {
       if self.view == View::Detail
           && let Some(hit) = &self.detail_standalone_hit
       {
           if hit.value.is_none() && hit.payload.is_some() {
               let key = hit_cache_key(hit);
               if !self.parsed_cache.contains_key(&key)
                   && let Some(parsed) = decode_hit_value(hit)
               {
                   if self.parsed_cache.len() > 2_000 {
                       self.parsed_cache.clear();
                   }
                   self.parsed_cache.insert(key, parsed);
               }
           }
           return;
       }
       if self.selected < self.hits.len() {
           self.ensure_hits_parsed(self.selected..self.selected + 1);
       }
   }

   /// Borrow the structured `Value` for `hit` without cloning.
   ///
   /// Call `ensure_hits_parsed` or `ensure_current_hit_parsed` first so `Bytes`-mode hits are cached.
   pub fn hit_value<'a>(&'a self, hit: &'a OwnedHit) -> Option<&'a Value> {
       if let Some(val) = &hit.value {
           return Some(val);
       }
       self.parsed_cache.get(&hit_cache_key(hit))
   }
   ```
   And add this tiny private helper at the bottom of `app.rs` (outside `impl App`):
   ```rust
   fn hit_cache_key(hit: &OwnedHit) -> (String, String, u64) {
       (hit.collection.clone(), hit.id.clone(), hit.ordinal)
   }
   ```
   *(Notice: in `Record` mode, `hit_value` returns `Some(val)` on line 1 and NEVER even calls `hit_cache_key`!)*

2. **In `crates/cli/src/tui/view.rs` — update all 3 call sites:**

   - **Call site A — `draw_results_table` (around lines 535–605):**
     Before the `for` loop:
     ```rust
     let start = app.scroll;
     let end = (app.scroll + app.viewport_rows).min(app.hits.len());
     app.ensure_hits_parsed(start..end);
     ```
     Inside the `for (row_offset, idx) in (start..end).enumerate()` loop:
     - Replace `let hit = app.hits[idx].clone();` with `let hit = &app.hits[idx];`
     - Replace `let parsed = app.parsed_hit(&hit);` with `let parsed = app.hit_value(hit);`
     - Replace `parsed.as_ref()` (in `hit_snippet(hit, parsed, ...)` and `column_cell(parsed, f)`) with `parsed` (since `parsed` is already `Option<&Value>`).
     - Replace `&hit` with `hit` where appropriate.
     - **GOTCHA CHECK:** `draw_results_table` already computed `app.viewport_rows` and `app.results_area` BEFORE line 535. Verify nothing inside the `for` loop mutates `app`! If nothing mutates `app` inside the loop, Rust lets you immutably borrow `app.hits[idx]` and `app.hit_value(hit)` with zero clones.

   - **Call site B — `draw_preview_pane` (around lines 647–700):**
     At the top of `draw_preview_pane`:
     ```rust
     if app.selected >= app.hits.len() {
         return;
     }
     app.ensure_hits_parsed(app.selected..app.selected + 1);
     let hit = &app.hits[app.selected];
     ```
     At line 687:
     - Replace `if let Some(parsed) = app.parsed_hit(&hit)` with `if let Some(parsed) = app.hit_value(hit)`.
     - Replace `&parsed` with `parsed` in `app.detail.build_rows(parsed, &needle, app.case_sensitive)` (and `&app.search.text` can be borrowed directly instead of cloning `needle`!).

   - **Call site C — `draw_detail_view` (around lines 923–1030):**
     At the top of `draw_detail_view`:
     ```rust
     app.ensure_current_hit_parsed();
     let Some(hit) = app.current_hit() else {
         frame.render_widget(
             Paragraph::new("  No record selected.").style(Style::new().fg(theme.dim)),
             area,
         );
         return;
     };
     ```
     At line 979:
     - Replace `let parsed = app.parsed_hit(&hit);` with `let parsed = app.hit_value(hit);`
     - In the `if app.detail.raw` block (line 986): `parsed.and_then(|v| serde_json::to_string_pretty(&v.as_serializable()).ok())` (note: `parsed` is already `Option<&Value>`, no `.as_ref()` needed).
     - At line 1021: `let rows = app.detail.build_rows(val, &needle, app.case_sensitive);`
     - **GOTCHA CHECK:** After `let rows = ...;` finishes, `hit`, `parsed`, and `val` are no longer used, so Rust's non-lexical lifetimes (NLL) release the immutable borrow on `app`, allowing `app.viewport_rows = ...`, `app.detail.cursor = ...`, and `app.detail.scroll = ...` to mutate `app` cleanly! Verify lines 1020–1060 do not touch `hit` or `val` after line 1021.

3. **In `crates/cli/src/tui/mod.rs` — update `toggle_detail_cursor_branch` (around lines 371–386):**
   Replace with:
   ```rust
   fn toggle_detail_cursor_branch(app: &mut App) {
       app.ensure_current_hit_parsed();
       let branch = app
           .current_hit()
           .and_then(|hit| app.hit_value(hit))
           .and_then(|val| {
               let rows = app
                   .detail
                   .build_rows(val, &app.detail.find_text, app.case_sensitive);
               rows.get(app.detail.cursor)
                   .and_then(|row| row.branch.clone())
           });
       if let Some((key, is_array, _)) = branch {
           app.detail.toggle_branch(&key, is_array);
       }
   }
   ```

4. **Check for any remaining references to `parsed_hit`:**
   Run `rg -n "parsed_hit" crates/cli/` — there should be **0 matches**.

---

#### 2.6 Cap synchronous `View::Files` detail read to 8 MiB in `crates/cli/src/tui/app.rs`

Open `crates/cli/src/tui/app.rs` around line 36 (near the top constants) and lines 1245–1276 (`open_selected_file_detail`).

1. **Add constant near the top of `crates/cli/src/tui/app.rs`:**
   ```rust
   /// Maximum file size read synchronously when inspecting a raw file from `View::Files`.
   pub const MAX_FILE_DETAIL_BYTES: u64 = 8 * 1024 * 1024;
   ```
   Add a compile-time assertion right below it:
   ```rust
   const _: () = {
       assert!(MAX_FILE_DETAIL_BYTES > 0);
   };
   ```

2. **Add a small bounded reader helper function at the bottom of `crates/cli/src/tui/app.rs`:**
   ```rust
   /// Read up to `max_bytes` from `path`, returning `Err` if the file exceeds `max_bytes`.
   fn read_bounded_file(path: &std::path::Path, max_bytes: u64) -> Result<Vec<u8>, String> {
       use std::io::Read;
       assert!(max_bytes > 0);
       let file = std::fs::File::open(path).map_err(|err| err.to_string())?;
       let len = file.metadata().map_err(|err| err.to_string())?.len();
       if len > max_bytes {
           return Err(format!(
               "File too large for inline detail ({} > {} limit)",
               format_bytes(len),
               format_bytes(max_bytes)
           ));
       }
       let mut buf = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
       file.take(max_bytes + 1)
           .read_to_end(&mut buf)
           .map_err(|err| err.to_string())?;
       if buf.len() as u64 > max_bytes {
           return Err(format!(
               "File grew past {} detail limit while reading",
               format_bytes(max_bytes)
           ));
       }
       Ok(buf)
   }
   ```
   *(Notice the `file.take(max_bytes + 1)` guard! Even if a file grows concurrently between `metadata()` and `read_to_end()`, memory allocation is strictly bounded to `max_bytes + 1`!)*

3. **Update `open_selected_file_detail` (lines 1246–1276):**
   Replace `let bytes = std::fs::read(&row.full_path).ok();` with:
   ```rust
   let bytes = match read_bounded_file(&row.full_path, MAX_FILE_DETAIL_BYTES) {
       Ok(bytes) => Some(bytes),
       Err(msg) => {
           self.set_toast(msg);
           None
       }
   };
   ```
   Keep the rest of `open_selected_file_detail` the same (if `bytes` is `None`, Detail view opens safely showing the toast + `<payload unavailable>` without stalling or OOMing).

4. **Add a unit test in `crates/cli/src/tui/app.test.rs`:**
   Add `read_bounded_file_enforces_size_limit`:
   - Create a temp file of 32 bytes inside `TempDir`.
   - Assert `read_bounded_file(&path, 32)` returns `Ok(buf)` with `buf.len() == 32`.
   - Assert `read_bounded_file(&path, 16)` returns `Err(msg)` with `msg.contains("File too large")`.

---

#### 2.7 Stream NDJSON `hit` events directly in `crates/cli/src/output.rs`

Open `crates/cli/src/output.rs`.

1. **Add imports at top of `crates/cli/src/output.rs`:**
   - `use std::borrow::Cow;`
   - `use std::path::Path;`
   - `use obj_core::{Path as FieldPath, SerializableValue, Value};`
   - `use serde::Serialize;`

2. **Define a documented private struct for NDJSON `hit` events:**
   ```rust
   /// Wire representation of one NDJSON `hit` event streamed directly without intermediate `JsonValue`.
   #[derive(Serialize)]
   struct NdjsonHit<'a> {
       protocol_version: u32,
       sequence: u64,
       #[serde(rename = "type")]
       kind: &'static str,
       query_id: u64,
       position: usize,
       collection: &'a str,
       id: &'a str,
       ordinal: u64,
       path: &'a Path,
       byte_start: u64,
       byte_end: u64,
       size: u64,
       modified_ms: u128,
       #[serde(skip_serializing_if = "Option::is_none")]
       data: Option<SerializableValue<'a, 'static>>,
       #[serde(skip_serializing_if = "Option::is_none")]
       raw: Option<Cow<'a, str>>,
   }
   ```

3. **Update `write_ndjson_query` (currently lines 182–254):**
   Replace the `for (pos, hit)` loop body so it streams `NdjsonHit` directly to `self.writer`:
   ```rust
        for (pos, hit) in result.hits.iter().enumerate() {
            self.sequence += 1;
            let modified_ms = hit
                .version
                .modified
                .duration_since(UNIX_EPOCH)
                .map_or(0u128, |d| d.as_millis());
            let data = hit.value.as_ref().map(Value::as_serializable);
            let raw = if data.is_none() {
                hit.payload.as_deref().map(String::from_utf8_lossy)
            } else {
                None
            };
            let event = NdjsonHit {
                protocol_version: PROTOCOL_VERSION,
                sequence: self.sequence,
                kind: "hit",
                query_id,
                position: pos,
                collection: &hit.collection,
                id: &hit.id,
                ordinal: hit.ordinal,
                path: &hit.path,
                byte_start: hit.range.start,
                byte_end: hit.range.end,
                size: hit.version.len,
                modified_ms,
                data,
                raw,
            };
            serde_json::to_writer(&mut self.writer, &event).map_err(io::Error::other)?;
            self.writer.write_all(b"\n")?;
        }
   ```
   **GOTCHA CHECK:**
   - Do **NOT** forget `self.sequence += 1;`! Without it, the `sequence` field on `hit` and `query_done` events would collide.
   - Check `write_ndjson_query`'s total line count — it should now be **≤ 70 lines** (if slightly over, extract `write_ndjson_hit(&mut self, query_id, pos, hit)` as a helper method!).

4. **Update/extend `crates/cli/src/output.test.rs`:**
   In `ndjson_and_ids_output_emit_expected_events` (or a new test `ndjson_hit_streams_sequence_data_raw_and_locator_variants`), verify:
   - `lines[0]["protocol_version"] == PROTOCOL_VERSION` and `lines[0]["sequence"] == 1`, `lines[1]["sequence"] == 2`, `lines[2]["sequence"] == 3` (monotonic sequence!).
   - A hit with `value: Some(...)` emits `"data"` and omits `"raw"`.
   - A hit with `value: None, payload: Some(b"raw bytes")` emits `"raw": "raw bytes"` and omits `"data"`.
   - A `Locator` hit (`value: None, payload: None`) omits both `"data"` and `"raw"`.

#### 2.8 Verify & Commit Milestone 2

Run inside `../obj-integration-code-review-fixes`:
```bash
cargo fmt --all
cargo clippy -p obj-cli --all-targets --all-features --locked --offline -- -D warnings
cargo clippy -p obj-cli --no-default-features --all-targets --locked --offline -- -D warnings
cargo test -p obj-cli --all-targets --all-features --locked --offline
cargo test -p obj-cli --no-default-features --all-targets --locked --offline
```
All tests and clippy checks MUST pass with zero warnings. Then commit:
```bash
git add crates/cli/src/
git commit -m "fix(cli): borrow Values without per-frame clones, cap Files detail read, and stream NDJSON hits"
```

---

## 3. Full Validation Matrix & Completion Report (Milestone 3)

Run ALL of the following commands inside `../obj-integration-code-review-fixes` — **every single one MUST exit 0**:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings
cargo clippy -p obj-cli --no-default-features --all-targets --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test --workspace --doc --all-features --locked --offline
cargo test -p obj-core --no-default-features --locked --offline
cargo test -p obj-cli --no-default-features --all-targets --locked --offline
```

Also verify zero leftover `parsed_hit` calls and zero functions > 70 lines in `crates/core/src/query/files.rs`:
```bash
! rg -n "parsed_hit" crates/cli/src/
```

### Record Completion Report & Push

1. Copy `docs/ai/tasks/code-review-fixes.md` to `../obj-integration-code-review-fixes/docs/ai/done/code-review-fixes.md` and append an `# Implementation report` section listing:
   - Commit SHAs and summaries
   - Exact validation commands run and test counts
   - Any edge cases discovered
2. Commit and push the integration branch:
   ```bash
   git add docs/ai/done/code-review-fixes.md
   git commit -m "docs(ai): record completion report for code-review-fixes"
   git push -u origin integration/code-review-fixes
   ```
3. Only **after** `git push` succeeds, delete the temporary active copy `/home/simon/source/obj/docs/ai/current/code-review-fixes.md`.
4. **Do NOT merge into `main`** unless the user explicitly asks you to merge it. Leave `../obj-integration-code-review-fixes` clean and pushed for review.

---

## 4. Acceptance Criteria

1. `FileCollection::load_value` and `FileCollection::execute` (`Record` / `BytesAndRecord`) both reject a `FileLoader::decode` that emits >1 record with `Error::Reader("loader decode emitted multiple records")`, verified by a unit test.
2. `crates/core/src/query/files.rs::execute` is split cleanly so **0 production functions in `obj-core` exceed 70 lines**.
3. `SerializableValue` and `extract_field` doc comments accurately describe numeric serialization range and duplicate-key semantics.
4. TUI rendering (`draw_results_table`, `draw_preview_pane`, `draw_detail_view`, `toggle_detail_cursor_branch`) performs **zero `OwnedHit` or `Value` clones** in `Record` mode (`App::parsed_hit` removed).
5. `View::Files` detail reading is strictly bounded to `MAX_FILE_DETAIL_BYTES` (8 MiB) via `read_bounded_file` with a unit test.
6. NDJSON `hit` events stream directly via `NdjsonHit` without intermediate `serde_json::Value` DOM allocation, preserving exact `protocol_version`, monotonic `sequence`, `"data"`, `"raw"`, and locator formats, verified by unit tests.
7. All formatting, clippy (`-D warnings`), unit test, and doc-test commands pass across all feature combinations.

# Implementation report

Completed `code-review-fixes` on 2026-12-01 from `main` at `0ba76311b0`. Both implementation commits were pushed to `integration/code-review-fixes`. The integration worktree at `/home/simon/source/obj-integration-code-review-fixes` is retained for review. There were no subordinate branches or worktrees.

- `26a5c31e11` guards single-record decoding during execution and value loading, extracts page delivery helpers, and documents numeric serialization and duplicate-key lookup. The regression test exercises both decoded delivery modes, checks the consumer receives only one callback, and verifies value loading rejects a second emit.
- `33ece124bd` borrows structured values for rendering, checks file size on the opened handle and caps reads if a file grows, and streams a typed NDJSON hit to the writer. Tests cover an exact-limit read, an oversized file, event sequencing and optional payload fields. Standalone file previews keep their decoded value on the hit so reopening a file reads fresh data. Query-result cache eviction occurs before preparing visible rows to keep all rows available for drawing.

## Verification

All commands exited successfully. Clippy ran with warnings denied. Core production functions passed the 70-line source check. In `query/files.rs`, `execute` spans 42 lines and the two delivery helpers span 49 and 52. Searching `crates/cli/src/` for `parsed_hit` returned zero matches.

| Milestone checks | Result |
| --- | --- |
| `cargo fmt --all` | Passed in both milestones |
| `cargo clippy -p obj-core --all-targets --all-features --locked --offline -- -D warnings` | Passed |
| `cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings` | Passed |
| `cargo test -p obj-core --all-targets --all-features --locked --offline` | 213 passed |
| `cargo test -p obj-core --no-default-features --locked --offline` | 122 unit tests and 3 doc-tests passed |
| `cargo clippy -p obj-cli --all-targets --all-features --locked --offline -- -D warnings` | Passed |
| `cargo clippy -p obj-cli --no-default-features --all-targets --locked --offline -- -D warnings` | Passed |
| `cargo test -p obj-cli --all-targets --all-features --locked --offline` | 16 passed |
| `cargo test -p obj-cli --no-default-features --all-targets --locked --offline` | 9 passed |

| Final workspace matrix | Result |
| --- | --- |
| `cargo fmt --all --check` | Passed |
| `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings` | Passed |
| `cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings` | Passed |
| `cargo clippy -p obj-cli --no-default-features --all-targets --locked --offline -- -D warnings` | Passed |
| `cargo test --workspace --all-targets --all-features --locked --offline` | 245 passed |
| `cargo test --workspace --doc --all-features --locked --offline` | 5 passed |
| `cargo test -p obj-core --no-default-features --locked --offline` | 122 unit tests and 3 doc-tests passed |
| `cargo test -p obj-cli --no-default-features --all-targets --locked --offline` | 9 passed |

## File-delivery benchmark

Tested 4,096 warm-cache 64-byte records, packed or stored individually, on Linux x86_64 (Intel Core i9-13900K, rustc 1.100.0). Built each revision using `cargo build --release -p obj-core --features file-ingestion --example bench_file_ingestion --locked --offline` with the corresponding manifest. The initial unpinned runs showed variable loose-file timings, so the comparison below pins both binaries to the same four physical cores and alternates their execution order. Each cell is the median query time in microseconds across 30 measured samples from ten invocations of `taskset -c 2,4,6,8 target/release/examples/bench_file_ingestion` per revision.

| Layout | Workers | Query | Delivery | Base µs | Integration µs | Change |
| --- | ---: | --- | --- | ---: | ---: | ---: |
| Packed | 1 | scan | Locator | 582 | 581 | -0.2% |
| Packed | 1 | scan | Bytes | 786 | 768 | -2.3% |
| Packed | 1 | all | Bytes | 295 | 290 | -1.7% |
| Packed | 4 | scan | Locator | 355 | 348.5 | -1.8% |
| Packed | 4 | scan | Bytes | 520.5 | 521.5 | +0.2% |
| Packed | 4 | all | Bytes | 326.5 | 325 | -0.5% |
| Loose | 1 | scan | Locator | 4235.5 | 4212.5 | -0.5% |
| Loose | 1 | scan | Bytes | 4499.5 | 4523 | +0.5% |
| Loose | 1 | all | Bytes | 4002 | 3997.5 | -0.1% |
| Loose | 4 | scan | Locator | 2244 | 2223.5 | -0.9% |
| Loose | 4 | scan | Bytes | 2391.5 | 2366.5 | -1.0% |
| Loose | 4 | all | Bytes | 3931.5 | 3932.5 | +0.0% |

The largest median slowdown in the pinned comparison was 0.5%. All benchmark assertions for record counts, file opens, and byte reuse passed. This benchmark covers locator and byte delivery. TUI frame time and NDJSON throughput were not measured.
