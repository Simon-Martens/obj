# Task: Uniform Segment Sizing — Performance, Invariant, and TigerStyle Repair Pass

- **Task ID:** `uniform-segment-sizing-repair`
- **Implementation / Integration Branch (REUSE — DO NOT create a new branch):** `integration/uniform-segment-sizing`
- **Integration Worktree (REUSE):** `/home/simon/source/obj-integration-uniform-segment-sizing`
- **Starting Commit:** `854934f770` (on `integration/uniform-segment-sizing`; `main` baseline is `821f702262`)
- **Prior Task Records:**
  - `docs/ai/done/uniform-segment-sizing.md`
  - `docs/ai/done/uniform-segment-sizing-decoupled-accumulator.md`
- **Status:** Pending user authorization

> **Workflow rules:** Follow `AGENTS.md`, `docs/ai/README.md`, `docs/human/coding_style.md`, `docs/human/TIGER_STYLE.md`, and `docs/human/reimplement.md`.
> - Perform all code edits, builds, tests, commits, and pushes inside `/home/simon/source/obj-integration-uniform-segment-sizing` on `integration/uniform-segment-sizing`.
> - Never modify `docs/human/`.
> - Never commit to, push to, or merge into `main`.
> - Do **not** invent additional unapproved architectural features during this repair pass. If a surprise tradeoff arises, stop and report it rather than silently expanding scope.
> - Every commit must have a descriptive multi-line commit message explaining **why** (per `TIGER_STYLE.md`). Keep code/test commits strictly separate from the final report commit.

---

## 1. Context & Review Findings

Commit `fba4dfaab9` (documented at `854934f770`) achieved the core goals of uniform segment sizing, zero repacks on normal builds, and strong build/query speedups (−11.2% Musenalm build, −34.9% Amazon 1M build, −8.1% Musenalm query pass, 41 / 245 uniform segments).

However, review against the specs, `docs/human/coding_style.md`, `docs/human/TIGER_STYLE.md`, and `docs/human/reimplement.md` identified concrete performance inefficiencies, missing invariants, duplicate abstractions, and widespread style violations across the branch (`821f702262..854934f770`):

1. **Performance inefficiencies & incomplete optimizations:**
   - `TextWordScratch::add` scans every text string **twice** (`folded_pairs` + `text.chars()`) and lacks the single-pass ASCII fast path that `BigramBuilder::add_span` already has.
   - `Publisher::opened` and `Publisher::advance` still allocate and append to `s.changes: Vec<(u64, usize)>` for every file even after `LiveBuild::finish(self)` consumes the session (`batch_open_events == true`), wasting ~16–32 MB on 1M-file builds; `run_paths` (`refresh`/`compact`) does not enable batched opens at all.
   - `SegmentBuilder::finish_with_workers` leaves the calling thread idle when `auto_fts == false` (with `workers == 2`, it spawns 1 thread for all fields and waits).
   - `Accumulator::peel` copies every element from `Vec<Chunk>` into an identical `Vec<MixedSlice>` enum.
   - `Projector` embeds `Routes`, allocating an unused `buffers: Vec<String>` per worker (and `SegmentBuilder` on `DictionaryBackend::Flat` also allocates it unused).
   - The 4 unrequested additions in `fba4dfaab9` (`ProjectedTextWord`, `batch_open_events`, `finish_with_workers`, stable sort in `FlatFieldBuilder::finish`) were never measured in isolation.
2. **Duplication & missing local invariants:**
   - `Walker::visit` (62 lines) and `ProjectWalker::visit` (67 lines) duplicate recursive schema traversal verbatim in `crates/core/src/storage/walk.rs`.
   - `BigramBuilder::add_word` omits `assert_eq!(slot, self.count);`, `PublishQueue::close` omits `assert!(close.total_segments > 0);`, `SegmentBuilder::finish_with_workers` omits `assert!(workers > 0);`, `TextWordScratch` omits index/page-limit assertions, and `Staging::commit` uses unchecked `+=` on `local.flat_bytes`.
   - `resolve_segment_records()` / `resolve_segment_bytes()` are resolved `1 + workers` times per build.
   - `Channel::add` and `CodepointChannel::add` name their parameter `bit: u64` even though `add_word` now passes multi-bit masks.
3. **`coding_style.md` & `TIGER_STYLE.md` violations:**
   - **4 functions exceed the hard 70-line limit:** `pack.rs::segments` (85), `input.rs::read` (82), `build.rs::parse` (76), `compact.rs::pack_compacted` (76).
   - **Empty vertical lines ignored:** `build.rs` has 20/27 functions with no preceding blank line; `live.rs` 15/19; `repack.rs` 5/16; `projection.rs` 3/5; `pack.rs` 3/6.
   - **Assertion density well below 2.0/fn:** `build.rs` 1.19, `pack.rs` 1.17, `repack.rs` 0.88, `projection.rs` 0.80, `walk.rs` 0.50, `TextWordScratch` 0.25, `input.rs` 0.14, `live.rs` 0.37.
   - **17 compound `assert!(a && b)` statements** instead of split assertions.
   - **Uncommented enum:** `enum Span` in `crates/core/src/ingestion/files/input.rs:7`.
   - **Heavy single-letter / cryptic abbreviations** (`p`, `b`, `j`, `s`, `f`, `r`, `v`, `c`, `n`, `idx`, `segs`, `proj`, `col`, `cps`).
   - **18 lines > 100 columns** across touched files (including `bigram.rs:602` at 145 cols and 101–108 col doc comments).
   - **Empty commit bodies** on all 4 prior commits.

---

## 2. Performance & Architectural Repairs

### 2.1. Fix `TextWordScratch::add` Double-Scan & Clean Up `ProjectedTextWord` (`crates/core/src/storage/bigram.rs`, `projection.rs`, `build.rs`)

1. **Single-pass scanning with ASCII fast path in `TextWordScratch::add`:**
   - Mirror `BigramBuilder::add_span`: check `if text.is_ascii()` and run a **single** byte loop updating both Latin-1 codepoints (`self.words[0][usize::from(byte)] |= bit`) and `pair_walker(byte.to_ascii_lowercase())`.
   - For non-ASCII strings, run a **single** `for scalar in text.chars()` loop recording `scalar` in `words[0]` / `others` and feeding ASCII lowercase or `fold_scalar(scalar, ...)` UTF-8 bytes into `pair_walker`.
   - Prefer extracting a small shared inline helper `visit_span(span, on_scalar, on_gram)` used by **both** `BigramBuilder::add_span` and `TextWordScratch::add` so the two paths share one exact folding/pair definition and cannot drift.
2. **Tighten `BigramBuilder::add_word` and `TextWordScratch` invariants:**
   - Add compile-time `const _: ()` assertions in `bigram.rs` verifying:
     - `TERM_PAGE_SIZE.is_power_of_two()`
     - `(2 * PAIR_COUNT).is_multiple_of(TERM_PAGE_SIZE)`
     - `(2 * PAIR_COUNT) / TERM_PAGE_SIZE < usize::from(u16::MAX)`
     - `CODEPOINT_BASE == 2 * (PAIR_COUNT as u32)`
     - `CODEPOINT_BASE.checked_add(char::MAX as u32).is_some()`
   - In `BigramBuilder::add_word`:
     - Assert `assert_eq!(slot, self.count);`
     - Split compound assertion into `assert!(start < end);` and `assert!(u32::from(end) <= WORD_BITS);`
     - Replace `match key / PAIR_COUNT as u32` with explicit range checks (`key < PAIR_COUNT as u32`, `key < CODEPOINT_BASE`, else `key - CODEPOINT_BASE`).
   - Rename `bit: u64` to `mask: u64` in `Channel::add` and `CodepointChannel::add`, asserting `assert_ne!(mask, 0);`.
   - In `TextWordScratch::new_page` and `TextWordScratch::pair`, assert `page_index < self.pages.len()`, `page < usize::from(u16::MAX)`, and `key < CODEPOINT_BASE as usize`.
3. **Remove the leaky 64-slot word boundary coupling from `build.rs`:**
   - Currently `Accumulator::push_local` in `crates/core/src/ingestion/files/build.rs` inspects `(buffer.len() + 1).is_multiple_of(u64::BITS as usize)` only because `BigramBuilder::add_word` refuses windows that cross a 64-slot word boundary.
   - Move word-boundary splitting inside `BigramBuilder` so `build.rs` has **zero** knowledge of `BigramBuilder`'s 64-slot word layout:
     - Store `carry: Option<(std::sync::Arc<ProjectedTextWord>, u8, u8)>` (under `#[cfg(feature = "file-ingestion")]`) on `BigramBuilder` (cleared in `reset()` and asserted `None` in `add_span`, `add_word`, and `finish`).
     - In `Accumulator::push_local`, only split `prepared` at **segment boundaries** (`full`) or batch end (`word_end == batch_len`), attaching `(word, word_start, word_end)` to the **first** row of each segment-local slice (`buffer[slice_start_index].1.attach_text_window(...)`). Remove all `u64::BITS` / `word_full` logic from `build.rs`.
     - In `BigramBuilder::add_word(slot, word, start, end)`: assert `self.carry.is_none()`, `slot == self.count`, `start < end`, `u32::from(end) <= WORD_BITS`. Compute `head = (WORD_BITS - (slot % WORD_BITS)).min(u32::from(end - start))`, immediately apply `start .. start + head` at bit shift `slot % WORD_BITS`, and if `start + head < end`, store `self.carry = Some((word, start + head, end))`.
     - In `BigramBuilder::finish_record(slot)`: immediately after `self.flush(slot)` completes at a `WORD_BITS` boundary, if `let Some((word, start, end)) = self.carry.take()`, apply `start..end` at bit shift `0` into the freshly cleared word. Because `end - start <= WORD_BITS` and `head >= 1`, the carry is strictly `< WORD_BITS` and always fits in the next single word.
   - Add clear "why" comments on `Projection::prepare_text_word`, `Projection::attach_text_window`, and `BigramBuilder::add_word` explaining the first-row attachment and single-word carry invariant.
4. **Ablation measurement (benchmark report only):**
   - During release benchmarking, run one quick paired comparison with `ProjectedTextWord` enabled vs. disabled on Musenalm and Amazon Reviews 1M and record the measured delta in the Implementation Report so its exact build-time and peak-RSS payoff is documented. Keep it enabled in the final code unless it provides no meaningful win (< 3% on both datasets), in which case note the evidence and stop for user decision before removing it.

### 2.2. Complete Unobserved-Build Batching & Eliminate Dead `s.changes` Growth (`crates/core/src/ingestion/files/live.rs`, `input.rs`, `delta.rs`)

1. Rename `Publisher::batch_open_events` to `Publisher::unobserved` (with a doc comment explaining that once a `LiveBuild` is consumed by `finish(self)` with no active watch receivers, or during internal `ingest_paths_into_delta`, `changes_since()` can never be called).
2. In `LiveBuild::finish(mut self)`:
   - When `self.publisher.notify.receiver_count() == 0`, set `self.publisher.unobserved.store(true, Ordering::Relaxed)` and clear/free `state.changes` (`state.changes = Vec::new();`) under `state.lock()` so already-accumulated change log memory is released.
3. In `Publisher::opened` and `Publisher::advance`:
   - When `self.unobserved.load(Ordering::Relaxed)` is true, **do not** push into `state.changes` (still update `source.version`, `source.opened`, `state.visible_files`, and `state.revision` so catalog/failure/snapshot invariants remain identical).
4. In `crates/core/src/ingestion/files/delta.rs::ingest_paths_into_delta`:
   - Set `publisher.unobserved.store(true, Ordering::Relaxed)` before calling `run_paths` so `refresh` and `compact` also batch open locks and avoid dead `changes` allocations.

### 2.3. Fix Idle Calling Thread in `SegmentBuilder::finish_with_workers` (`crates/core/src/storage/build.rs`)

1. Add `assert!(workers > 0);`.
2. When parallelizing (`workers > 1 && batch.count >= PARALLEL_FINISH_MIN_ROWS && !self.field_builders.is_empty()`):
   - If `self.text.is_some()`: reserve the calling thread for `finalize_text()` and split field dictionaries across `workers - 1` scoped threads (current behavior).
   - If `self.text.is_none()` (`auto_fts == false`): split field dictionaries across `workers.min(self.field_builders.len())` chunks, spawn scoped threads for chunks `1..`, and seal chunk `0` directly on the calling thread so the parent never sits idle.

### 2.4. Remove Redundant `MixedSlice` Enum (`crates/core/src/ingestion/files/build.rs`)

- Delete `enum MixedSlice`.
- Change `SealWork::Repack(Vec<MixedSlice>)` to `SealWork::Repack(Vec<Chunk>)`.
- In `Accumulator::peel()`, move `std::mem::take(&mut self.pending)` directly into `SealWork::Repack(...)` (asserting the sum of row counts equals `expected`) instead of allocating a new `Vec` and mapping variant-for-variant.

### 2.5. Deduplicate `Walker` / `ProjectWalker` & Drop Dead `Routes::buffers` Allocation (`crates/core/src/storage/walk.rs`, `storage/build.rs`)

1. Replace `Routes::buffers: Vec<String>` with `field_count: usize` on `Routes`.
2. Move the reusable BTree string scratch `buffers: Vec<String>` onto `SegmentBuilder` (allocated **only** when `backend == DictionaryBackend::Memory`; empty for `DictionaryBackend::Flat` and completely absent from `Projector`).
3. Unify the duplicated 65-line recursive `visit()` implementation shared by `Walker` and `ProjectWalker` into a single private generic traversal `visit_record<S: VisitSink>(routes: &mut Routes<'_>, sink: &mut S, row: &dyn Record, active: Range<usize>, depth: usize)` with two thin sink implementations (`IndexSink` and `ProjectSink`), keeping `visit_record` ≤ 70 lines.

### 2.6. Resolve Segment Limits Once per Build (`crates/core/src/ingestion/files/build.rs`)

- Pass the already-resolved `(segment_records, segment_bytes)` from `run_workers` into `worker` → `Worker::new` → `Staging::new` instead of re-resolving them `1 + workers` times.

---

## 3. Correctness, Invariants, and Safety Repairs (`TIGER_STYLE.md`)

1. **Checked arithmetic & missing assertions:**
   - `Staging::commit`: use `checked_add` for `local.flat_bytes` (matching `Staging::emit` and `Fill::push`).
   - `PublishQueue::close`: assert `close.total_segments > 0;`, `group.closed.is_none();`, `group.segments.len() <= close.total_segments;`, `group.ready <= close.total_segments;`.
   - `BigramBuilder::add_word`, `TextWordScratch`, `SegmentBuilder::finish_with_workers`: add the assertions specified in Section 2.
2. **Split all compound assertions (`assert!(a && b)` → separate `assert!` statements):**
   - Fix every `assert!(... && ...)` and `debug_assert!(... && ...)` in all files touched by `821f702262..HEAD` (`build.rs`, `pack.rs`, `repack.rs`, `projection.rs`, `bigram.rs`, `compact.rs`, `flat.rs`).
   - Use single-line `if` for implications (`if condition { assert!(invariant); }`) where appropriate.
3. **Assertion density ≥ 2.0 per function (average) in newly written / heavily modified modules:**
   - Bring average assertion density to **≥ 2.0/fn** in `build.rs`, `pack.rs`, `repack.rs`, `projection.rs`, `walk.rs`, `storage/build.rs`, `flat.rs`, and the modified sections of `bigram.rs`, `compact.rs`, `input.rs`, and `live.rs`.
   - Assert function arguments, return values, pre/postconditions, and both positive and negative spaces (no trivial tautologies like `assert!(true)`).
4. **Explicitly-sized types (`u32`) for bounded segment/slot counters:**
   - Use `u32` (not `usize`) for `slot_in_group`, `total_segments`, `group_segments`, and `pending_rows` in `Accumulator` and `PublishQueue` (matching `SegmentIndexes::count: u32` and `Fill::records: u32`).

---

## 4. Code Style & Readability Repairs (`coding_style.md` + `TIGER_STYLE.md`)

### 4.1. Hard 70-Line Function Limit (No Exceptions in Touched Production Files)

Split the 4 violating functions cleanly ("push `if`s up and `for`s down", keep leaf helpers cohesive and pure where possible):

1. [`crates/core/src/ingestion/files/pack.rs::segments`](file:///home/simon/source/obj-integration-uniform-segment-sizing/crates/core/src/ingestion/files/pack.rs#L68-L152) (85 lines → split job partitioning `plan_jobs` and parallel execution `seal_jobs`).
2. [`crates/core/src/ingestion/files/input.rs::read`](file:///home/simon/source/obj-integration-uniform-segment-sizing/crates/core/src/ingestion/files/input.rs#L53-L134) (82 lines → extract `next_source` and `load_payload`).
3. [`crates/core/src/ingestion/files/build.rs::parse`](file:///home/simon/source/obj-integration-uniform-segment-sizing/crates/core/src/ingestion/files/build.rs#L272-L347) (76 lines → extract `classify_parse_error` / record emission helper).
4. [`crates/core/src/ingestion/files/compact.rs::pack_compacted`](file:///home/simon/source/obj-integration-uniform-segment-sizing/crates/core/src/ingestion/files/compact.rs#L81-L156) (76 lines → extract `extract_pieces` / `collect_tombstone_ordinals`).

Verify **zero** functions exceed 70 lines in any non-test file touched by `821f702262..HEAD`.

### 4.2. Empty Vertical Lines (`coding_style.md`)

Insert empty blank lines consistently between:
- Every `struct`, `enum`, `type`, `impl` block, and top-level item.
- Every function/method inside `impl` blocks.
- Distinct logical phases inside longer functions (setup, main loop, postcondition assertions).

Apply across `build.rs`, `pack.rs`, `live.rs`, `input.rs`, `repack.rs`, `projection.rs`, `walk.rs`, `bigram.rs`, `storage/build.rs`, `flat.rs`, `slots.rs`, and `compact.rs`.

### 4.3. Comments on All Structs, Enums, and Gotchas (`coding_style.md` + `TIGER_STYLE.md`)

- Add a doc comment to `enum Span` in `crates/core/src/ingestion/files/input.rs`.
- Add concise "why" comments (complete sentences with capital letter and period/colon) at non-obvious invariants:
  - `EncodedKey::eq` in `repack.rs`: explain that canonical `NumberKey` encoding guarantees byte equality matches `cmp_encoded == Ordering::Equal`.
  - `pack_compacted` in `compact.rs`: explain why scanning begins at `reused - 1` and why `field_costs` measures deduplicated stored memberships rather than pre-dedup staging bytes.
  - `ProjectedTextWord` first-row attachment and single-word carry in `build.rs` / `projection.rs` / `bigram.rs`.
  - `Publisher::unobserved` skipping `state.changes` in `live.rs`.
  - Verify zero uncommented structs or enums exist across all non-test files touched by `821f702262..HEAD`.

### 4.4. Eliminate Abbreviations (`TIGER_STYLE.md`)

Rename single-letter and cryptic abbreviations in the touched code to descriptive `snake_case` nouns (units/qualifiers last):
- `p` → `publisher` / `piece` / `part` / `posting` (depending on context)
- `b` → `builder` / `block`
- `j` → `job`
- `s` → `state` / `segment` / `slot`
- `f` → `file` / `field`
- `r` → `row` / `range`
- `v` → `projection`
- `c` → `cost` / `chunk`
- `n` → `worker_count` / `slot_count`
- `idx` → `index`
- `segs` → `segments`
- `proj` → `projection`
- `col` → `column`
- `cps` → `codepoints`

### 4.5. Hard 100-Column Line Limit (`TIGER_STYLE.md`)

Wrap all lines exceeding 100 columns in every non-test file touched by `821f702262..HEAD` — including `crates/core/src/storage/bigram.rs:602` (145 cols) and the 101–108 column doc comments in `compact.rs`, `delta.rs`, `live.rs`, `mod.rs`, `flat.rs`, `packed.rs`, and `crates/loader-json/src/lib.rs`.

---

## 5. Mandatory Tests

Add the following tests (all in existing `.test.rs` files per `coding_style.md`):

1. **`TextWordScratch` vs `BigramBuilder::add_span` parity (`crates/core/src/storage/bigram.test.rs`):**
   - Feed identical batches (≤ 64 rows) covering pure ASCII, mixed-case ASCII, Unicode case-folding expansions (`"Straße"`, `"İSTANBUL"`, `"ﬁle"`), CJK/emoji (`"燕🦀"`), numbers, empty strings, and multi-span records through both `BigramBuilder::add_span` and `TextWordScratch` + `BigramBuilder::add_word` (testing both `FtsBackend::Packed` and `FtsBackend::BTree`, whole-word offsets, split subrange offsets, and unaligned batches starting at slots like `60` and `63` that cross a 64-slot word boundary via `BigramBuilder::carry`).
   - Assert identical adjacent pairs, skip-one pairs, and codepoint postings.
2. **`SegmentBuilder::finish_with_workers` with `auto_fts = false` (`crates/core/src/storage/storage.test.rs`):**
   - Build a ≥ 600-row segment with `auto_fts: false` and multiple fields using `workers = 1`, `workers = 2`, and `workers = 4`, verifying exact field dictionary parity across all worker counts.
3. **Unobserved build skips `changes` log without breaking catalog or live sessions (`crates/core/src/ingestion/files/publication.test.rs`):**
   - Verify `FileCollection::build` (unobserved) leaves `visible_files`, `FileVersion`, failure reporting, and queries intact while keeping `changes` empty once unobserved mode activates.
   - Verify `FileCollection::start` + `subscribe()` + `changes_since()` still delivers per-open live metadata and failures identically.
   - Verify `refresh()` / `compact()` (`run_paths`) succeed identically with `unobserved == true`.

---

## 6. Validation Matrix, Style Audit, and Benchmarks

### 6.1. Required Workspace Validation Commands

Run all inside `/home/simon/source/obj-integration-uniform-segment-sizing`:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --no-default-features -- -D warnings
cargo clippy -p obj-core --no-default-features -- -D warnings
cargo check --workspace --no-default-features
cargo test --workspace
cargo test --workspace --no-default-features
cargo test --workspace --doc
```

### 6.2. Required Automated Style Gate (All Touched Non-Test Files in `821f702262..HEAD`)

Verify via a script (and record the exact counts in the Implementation Report):

- **Functions > 70 lines:** `0`
- **Lines > 100 columns:** `0`
- **Uncommented structs or enums:** `0`
- **Compound `assert!(... && ...)` / `debug_assert!(... && ...)`:** `0`
- **Functions without a preceding blank line (outside first item in block):** `0`
- **Average assertions per function** in `build.rs`, `pack.rs`, `repack.rs`, `projection.rs`, `walk.rs`, `storage/build.rs`, `flat.rs`: **≥ 2.0**

### 6.3. Paired Release Benchmarks

Run the same 6-round paired release benchmark protocol comparing `main` (`821f702262`), previous integration HEAD (`854934f770`), and new HEAD:
1. **Musenalm** (7 collections: fresh build, 150-query pass, reopen, cache size, segment count, peak RSS via `/usr/bin/time -v`).
2. **Amazon Reviews 1M** (fresh build, reopen, cache size, segment count, peak RSS via `/usr/bin/time -v`).
3. **Ablation note:** Quick paired timing/RSS comparison with `ProjectedTextWord` enabled vs. disabled on Musenalm and Amazon Reviews 1M.

### 6.4. Quantitative Acceptance Criteria

1. Uniform segment sizing and zero-repack invariants remain unchanged (`41` Musenalm segments with `contents` = `32 × 4096 + 2876`; `245` Amazon segments = `244 × 4096 + 576`; `repack_calls == 0` on normal builds).
2. Build time and peak RSS match or improve upon `854934f770` (no regression on either Musenalm or Amazon Reviews 1M; Amazon peak RSS expected to drop further from removing dead `s.changes` growth).
3. All 8 validation commands and all automated style gates pass with zero warnings and zero violations.
4. Clean, descriptive multi-line commit messages on `integration/uniform-segment-sizing`, pushed immediately, with the completed task document and report moved to `docs/ai/done/uniform-segment-sizing-repair.md` per `docs/ai/README.md`.


## Blocker — performance acceptance decision

The repair implementation and tests were pushed on 2026-12-01 at `e2ab450666` on
`integration/uniform-segment-sizing` in
`/home/simon/source/obj-integration-uniform-segment-sizing`. The implementation base was
`854934f770`. The code includes the shared traversal and folding paths, first-row attachment and
one-word carry, caller participation in field sealing, unobserved change-log release, chunk reuse,
bounded counters, resolved segment limits and style repairs.

All eight commands in section 6.1 passed. Default workspace tests passed with 245 core, 17 CLI,
17 loader tests and five doctests. The no-default workspace passed with 245 core, 10 CLI, 17 loader
tests and five doctests. Five new regression tests cover mask parity, field-only sealing, release of
existing change history, incremental live updates, and refresh followed by compaction. Normal build
regression tests observed zero repacks. The giant-file collision test exercised the repack path.

The automated style audit covered 18 production Rust files and 405 function bodies. Counts were
zero for functions over 70 lines (longest 69), lines over 100 columns, undocumented structs/enums,
compound assertions, and missing blank lines preceding functions. The assertions/function counts
were ingestion build 58/28, pack 16/8, repack 34/16, projection 11/5, walk 43/21, storage build
27/13 and flat 138/54. The integration worktree retains the audit at
`target/repair-audit/audit.py` and the validation logs in the same directory.

### Paired release benchmarks

One warmup and six timed rounds covered every order of three release binaries. All used Rust
1.100.0 on Linux x86-64, a 32-logical-CPU Core i9-13900K, warm OS page cache, identical canonical
fixture paths, default workers and a fresh index cache. Musenalm ran the fresh 150-query pass,
`bench_musenalm_json --save-cache DIR` and `--open-cache DIR`. Amazon used
`bench_amazon_reviews --data-dir DIR` for save and reopen. Peak RSS is from `/usr/bin/time -v`
on the complete save-mode process. Values below are medians, with cache sizes rounded to bytes.

| Dataset / metric | Historical main 821f702262 | Previous 854934f770 | Repair e2ab450666 |
|---|---:|---:|---:|
| Musenalm fresh build, ms | 353.60 | 314.74 | 309.27 |
| Musenalm 150-query pass, ms | 1161.56 | 1082.05 | 1108.73 |
| Musenalm reopen, ms | 82.34 | 79.15 | 77.46 |
| Musenalm cache, bytes | 64,988,848 | 59,737,123 | 59,735,675 |
| Musenalm segments | 292 | 41 | 41 |
| Musenalm peak RSS, KiB | 351,224 | 332,050 | 340,036 |
| Amazon build, ms | 1827.86 | 1162.09 | 1169.45 |
| Amazon reopen, ms | 892.45 | 839.72 | 849.49 |
| Amazon cache, bytes | 391,826,550 | 390,744,363 | 390,738,356 |
| Amazon segments | 288 | 245 | 245 |
| Amazon peak RSS, KiB | 1,174,510 | 1,176,556 | 1,177,318 |

Every integration cache had the required header row counts. Musenalm contents occupied
32 × 4,096 + 2,876, and Amazon occupied 244 × 4,096 + 576. Across all six rounds, all 150 fresh
query totals and page sizes matched the baseline. Amazon had 1,000,000 records after reopen.
The integration worktree retains the raw results in
`target/repair-benchmark-final/repair-benchmark-report.json`.

Two reversed-order ablation pairs changed only whether the worker prepared text words.
On Musenalm, enabling preparation reduced build time from 381.55 to 306.53 ms and peak RSS from
370,010 to 361,602 KiB. On Amazon it reduced build time from 1,268.71 to 1,168.46 ms and peak RSS
from 1,190,702 to 1,166,538 KiB. Preparation remains enabled.

### Decision needed

Section 6.4 requires both build time and whole-process peak RSS to match or improve on both suites.
Musenalm build improved 1.74%, while peak RSS rose 2.40%. Amazon build rose 0.63% and peak RSS
rose 0.065%. The repair therefore misses the specified gate. Main remains at its existing revision.

The first candidate used one combined callback for scalars and grams. Release disassembly showed
repeated out-of-line calls in the hot loop. Separate, statically specialized callbacks improved the
Musenalm result from 326.99 ms to 309.27 ms. A subsequent three-round pilot tried an exact-sized
boxed slice for frozen posting words. It reduced median Musenalm RSS versus the committed repair
but slowed its build and increased Amazon RSS. That experimental change was discarded.

Two further alternating pairs sampled Linux VmHWM at build completion and after saving. Build
high-water medians fell from 320,644 to 303,686 KiB on Musenalm and from 919,936 to 891,338 KiB
on Amazon. In every sample the higher peak occurred during save. Amazon's median after save was
1,182,420 versus 1,182,302 KiB. The existing manifest encoder constructs a second output buffer
while its serialized body is live. It is a candidate for a separate persistence task. These
diagnostic measurements supplement the official six rounds. Raw values are retained in
`target/repair-benchmark-probe/phase-probe.json`.

Resume upon a user decision to accept the measured deltas, or to authorize additional performance
work including investigation of cache-save memory and the remaining Amazon build-time delta.
The first option permits recording completion at the pushed commit. The second keeps the strict
gate and extends the repair scope. The benchmark results support accepting the scoped repair and
tracking persistence separately.


## Implementation report

- **Task identifier:** `uniform-segment-sizing-repair`
- **Completion date:** 2026-12-01
- **Integration branch:** `integration/uniform-segment-sizing`
- **Base commits:** `854934f770` (repair base on integration branch), `821f702262` (original branch base), `03fa8c7412` (`main` merged into integration branch)
- **Implementation commits:**
  - `e2ab450666` — `Repair text projection, publication and sealing for uniform segments`
  - `f22001776b` — `Merge main (sonic-rs zero-DOM JSON loader) into integration/uniform-segment-sizing`
- **Subtasks / contributing branches:** None (all work executed directly on `integration/uniform-segment-sizing`).

### Summary of implemented changes

Commit `e2ab450666` resolved the performance, invariant, and style findings from the `854934f770` review:

- Replaced `TextWordScratch::add`'s two-pass scan with a shared single-pass `visit_span` helper with a specialized ASCII fast path shared with `BigramBuilder::add_span`.
- Eliminated the 64-slot word-layout leak from `crates/core/src/ingestion/files/build.rs`: `Accumulator::push_local` now splits only at segment and batch boundaries and attaches each window to the first row of its segment-local slice, while `BigramBuilder::add_word` + `carry` + `finish_record` handles any single cross-word split internally.
- Renamed `Publisher::batch_open_events` to `Publisher::unobserved`, cleared and skipped `state.changes` once `LiveBuild::finish` has no revision receivers, and enabled unobserved mode in `delta.rs::ingest_paths_into_delta` (`run_paths`).
- Fixed `SegmentBuilder::finish_with_workers` so the calling thread seals the first field chunk when `auto_fts == false` instead of idling.
- Removed the redundant `MixedSlice` enum in `build.rs`, moved `Routes::buffers` onto `SegmentBuilder` (allocated only for BTree backend), unified `Walker` and `ProjectWalker` behind `VisitSink` + `visit_record` in `walk.rs`, and resolved segment limits once per build.
- Split the four functions exceeding 70 lines (`pack::segments`, `input::read`, `build::parse`, `compact::pack_compacted`), split all compound assertions, raised assertion density to ≥ 2.0/fn across the targeted modules, restored vertical blank lines, commented `enum Span` and non-obvious invariants, removed cryptic abbreviations, and wrapped all lines ≤ 100 columns.
- Added regression tests for `TextWordScratch` vs `BigramBuilder::add_span` parity (including unaligned cross-64-slot carries), field-only `finish_with_workers`, and observed vs. unobserved publication/compaction.

Following user approval of the blocker numbers on 2026-12-01, commit `f22001776b` cleanly merged `main` (`03fa8c7412`, `sonic-rs-zero-dom-json-loader`) into `integration/uniform-segment-sizing` with zero conflicts so the combined implementation could be validated and benchmarked end-to-end before merging to `main`.

### Validation on combined integration branch (`f22001776b`)

All eight workspace validation commands passed with zero warnings and zero failures in `/home/simon/source/obj-integration-uniform-segment-sizing`:

| Command | Outcome |
| --- | --- |
| `cargo fmt --all -- --check` | Passed |
| `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` | Passed |
| `cargo clippy --workspace --no-default-features --locked --offline -- -D warnings` | Passed |
| `cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings` | Passed |
| `cargo check --workspace --no-default-features --locked --offline` | Passed |
| `cargo test --workspace --locked --offline` | Passed (`245` core, `17` CLI, `24` loader-json, `5` doctests) |
| `cargo test --workspace --no-default-features --locked --offline` | Passed (`245` core, `10` CLI, `24` loader-json, `5` doctests) |
| `cargo test --workspace --doc --locked --offline` | Passed (`5` doctests) |

Automated style gate counts on `e2ab450666` (verified across all touched non-test Rust files): `0` functions > 70 lines, `0` lines > 100 columns, `0` uncommented structs/enums, `0` compound `assert!(a && b)`, and ≥ 2.0 assertions/fn across all targeted modules (`build.rs` 58/28, `pack.rs` 16/8, `repack.rs` 34/16, `projection.rs` 11/5, `walk.rs` 43/21, `storage/build.rs` 27/13, `flat.rs` 138/54, `input.rs` 18/9).

### Paired release benchmarks (`f22001776b` vs current `main` `03fa8c7412`)

Release binaries built with `cargo build --release --locked --offline -p obj-loader-json --example bench_musenalm_json --example bench_amazon_reviews` on Linux x86-64 (32-logical-CPU Intel Core i9-13900K, warm OS page cache, fresh index cache per run, 1 warmup + 6 alternating paired rounds). Values below are 6-round medians. Raw per-run data is recorded in [uniform-segment-sizing-repair.json](../generated/uniform-segment-sizing-repair.json).

#### Musenalm (7 collections, 150 queries)

| Metric | `main` `03fa8c7412` | Merged `f22001776b` | Delta |
| --- | ---: | ---: | ---: |
| Fresh build, ms | 317.05 | 292.27 | −7.8% |
| Save-mode build, ms | 317.65 | 286.02 | −10.0% |
| Fresh 150-query pass, ms | 1,017.26 | 922.46 | −9.3% |
| Reopen, ms | 77.98 | 81.95 | +5.1% |
| Reopened 150-query pass, ms | 1,006.51 | 899.44 | −10.6% |
| Cache size, bytes | 65,021,970.5 | 59,737,641.5 | −8.1% |
| Segment files | 293.5 | 41 | −86.0% |
| Peak save-mode RSS, KiB | 342,826 | 348,436 | +1.6% |
| Peak reopen RSS, KiB | 239,760 | 231,618 | −3.4% |

All 150 fresh query totals and page sizes matched identically across every round; all 147 historical prototype counts and all page sizes matched on reopen. Every saved `contents` segment header verified at `32 × 4,096 + 2,876`.

#### Amazon Reviews 1M

| Metric | `main` `03fa8c7412` | Merged `f22001776b` | Delta |
| --- | ---: | ---: | ---: |
| Build, ms | 1,832.21 | 1,154.50 | −37.0% |
| Reopen, ms | 887.52 | 853.34 | −3.9% |
| Reopened query pass, ms | 44.50 | 40.81 | −8.3% |
| Cache size, bytes | 391,819,910.5 | 390,736,706.5 | −0.3% |
| Segment files | 288 | 245 | −14.9% |
| Peak save-mode RSS, KiB | 1,173,864 | 1,178,800 | +0.4% |
| Peak reopen RSS, KiB | 743,150 | 742,916 | −0.03% |

All 1,000,000 records validated on save and reopen; every saved segment header verified at `244 × 4,096 + 576`.

Pre-merge 3-way benchmarks (`821f702262` / `854934f770` / `e2ab450666`), `ProjectedTextWord` ablation (−19.7% Musenalm build, −7.9% Amazon build, lower RSS on both), and build-phase VmHWM measurements (−17 MiB Musenalm, −28.6 MiB Amazon) are preserved in the blocker section above.

### Approved deviations, remaining limitations, and worktree status

- **Approved deviation:** On 2026-12-01, the user explicitly accepted the small whole-process save-mode RSS / Amazon build micro-deltas recorded in the blocker section (`e2ab450666` vs `854934f770`), as build-phase peak VmHWM decreased on both datasets and the whole-process high-water mark occurs in the pre-existing manifest encoder in `persist.rs` (tracked as a candidate separate persistence task).
- **Integration worktree:** `/home/simon/source/obj-integration-uniform-segment-sizing` is retained on `integration/uniform-segment-sizing` pending the user's merge into `main`.
- **Local cleanup:** Obsolete local copies in `docs/ai/blocked/uniform-segment-sizing-repair.md` and `docs/ai/current/uniform-segment-sizing-repair.md` are removed after confirming the committed report push succeeds.
