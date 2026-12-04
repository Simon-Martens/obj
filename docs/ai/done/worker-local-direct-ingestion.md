# Task: Worker-Local Direct Segment Building (Pipeline Simplification)

- **Task ID:** `worker-local-direct-ingestion`
- **Target Integration Branch:** `integration/worker-local-direct-ingestion`
- **Target Integration Worktree:** `../obj-integration-worker-local-direct-ingestion`
- **Base Commit:** `195bfcc7d5` (`main`)
- **Status:** Exhaustive implementation blueprint — all design decisions locked via `/grill-me`, pending explicit user authorization
- **Affected Crates:** `obj-core` (benchmarks in `obj-loader-json` are run unchanged for verification)
- **Format Change:** **None.** Zero changes to `MANIFEST_FORMAT_VERSION` (`12`), `SEG_FORMAT_VERSION` (`8`), `TOMB_FORMAT_VERSION` (`1`), or `JSON_LOADER_CONFIG_VERSION` (`3`).

> **Strict Instructions for the Implementing Agent:**
> - Follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.
> - Work only in `../obj-integration-worker-local-direct-ingestion` on branch `integration/worker-local-direct-ingestion`. Never commit or push to `main`. Never write to `docs/human/`.
> - **Do not improvise or redesign.** Every struct name, method signature, rollback rule, file deletion, and test update is specified below. Implement steps **1 through 9 in exact order**.
> - Keep every production function `<= 70` lines and every line `<= 100` columns. Add doc comments (`///`) to every new struct and enum. Put all tests in dedicated `.test.rs` files.
> - Do **not** add any `unsafe` blocks anywhere.
> - Run all shell validation commands with `set -euo pipefail` (never bare newline-separated commands).

---

## 1. Problem, Goal & Locked Decisions

During file ingestion (`FileCollection::build`, `LiveBuild`, and `FileCollection::build_to_cache`), every record currently passes through a 5-stage relay before `SegmentBuilder::finish` runs:

1. `Projector::project(record)` (`walk.rs`, `projection.rs`) allocates a heap `Projection` (`Vec<FieldOp>` with cloned `ScalarKey` strings + `TextSpans` copying all text into a fresh `String`).
2. `Staging::emit` (`build.rs`) buffers `(Row, Projection, cost)` in per-file `Staging::tail`.
3. `Staging::commit` moves rows into `LocalBatch::rows`, and `Worker::flush` scans `TextSpans` into `TextWordScratch` to allocate an `Arc<ProjectedTextWord>`.
4. `Worker::flush` locks the global `Mutex<Accumulator>` and copies `(Row, Projection)` into `Accumulator::pending` (slicing `ProjectedTextWord` windows across segment boundaries).
5. `seal_projected` iterates all 4,096 `Projection`s a second time via `SegmentBuilder::apply`, drops them, and coordinates publication through a second global `Mutex<PublishQueue>`.

Meanwhile, `SegmentBuilder::add` + `IndexSink` (`storage/build.rs`, `storage/walk.rs`) already walk borrowed `&dyn Record`s directly into `FlatFieldBuilder`, `FieldSegment`, `RelationTargets`, `SeenPathTrie`, and `BigramBuilder` with zero intermediate allocations.

### Locked Decisions (Do Not Reopen)

1. **Delete the entire projection relay:** Migrate `build.rs`, `compact.rs::rebuild_inline_sources`, and `delta.rs::build_inline_delta` to direct `SegmentBuilder` ingestion, and **delete**:
   - `crates/core/src/storage/projection.rs` (entire file),
   - `Projector` and `ProjectSink` in `crates/core/src/storage/walk.rs`,
   - `SharedRelationTargets` in `crates/core/src/storage/relations.rs`,
   - `SegmentBuilder::{apply, target_remap}` in `crates/core/src/storage/build.rs`,
   - `TextWordScratch`, `ProjectedTextWord`, `TERM_PAGE_SIZE`, `CODEPOINT_BASE`, and `BigramBuilder::{carry, add_word, apply_window}` in `crates/core/src/storage/bigram.rs`,
   - `Staging`, `LocalFile`, `LocalBatch`, `Chunk`, `SealWork`, `SealJob`, `GroupClose`, `Accumulator`, `PendingGroup`, `PublishQueue`, `complete_jobs`, `seal_projected`, `seal_work`, `repack_work` in `crates/core/src/ingestion/files/build.rs`.
2. **Unify all ingestion modes:** `FileCollection::build`, `LiveBuild`, and `FileCollection::build_to_cache` all use this single worker-local direct pipeline.
3. **In-place checkpoint/rollback + `MixedSegment` cold recovery:** Every worker writes directly into its open `WorkerSegment`. Before each file, take a lightweight `SegmentCheckpoint`. On parse/range failure, roll back in place. If a giant file crosses `segment_records` / `segment_bytes` mid-file while prior committed files share its open segment, hold that sealed segment as a `MixedSegment` until the giant file validates: zero repacking on the happy path; cold lossless `repack` slice `0..committed_end_slot` only if the giant file later fails.
4. **EOF partial tail packing:** Zero global locks during steady-state ingestion of full segments. At EOF, workers push their partial tail (`1..segment_records` rows) into `Shared::tails`, and the final packer merges the `<= W` tails once via existing `pack::segments` (`tails.len() == 1` is a zero-repack fast path). Empty-only files (`0` rows) are also preserved and published.
5. **Two-stage benchmarking:** First benchmark with `spill_worker_limit` **completely unchanged** (apples-to-apples against `main` `195bfcc7d5`). Then sweep `W = 4..32` and tune `spill_worker_limit` **only if** higher default concurrency improves speed while staying within `<= 680 MiB` (Amazon 1M FTS), `<= 620 MiB` (Amazon 1M no-FTS), and `<= 220 MiB` (Musenalm).
6. **Clean test updates:** Delete obsolete white-box hooks/tests (`Publisher::tail_growth_files`, `Publisher::repack_calls`, `LiveBuild::repack_calls`, `projection_flat_bytes_matches_each_staged_delta`, `TextWordScratch` tests) and add thorough direct-builder rollback, `MixedSegment` recovery, and EOF tail-packing tests.

---

## 2. Exact Step-by-Step Implementation Specification

### Step 1: Add `Slots::truncate_from` and `Store::rollback_slots` (`storage/slots.rs`, `storage/mod.rs`)

1. **In `crates/core/src/storage/slots.rs`** (inside `impl Slots`):
   Reuse the already-tested `Slots::window` so there is zero custom bitset math:
   ```rust
   /// Remove all slots `>= start_slot`, keeping slots in `0..start_slot`.
   #[cfg(feature = "file-ingestion")]
   pub(crate) fn truncate_from(&mut self, start_slot: u32) {
       *self = if start_slot == 0 {
           Self::default()
       } else {
           self.window(0..start_slot, 0)
       };
   }
   ```

2. **In `crates/core/src/storage/mod.rs`**:
   - Remove these lines from module declarations and re-exports (lines 10–26):
     - `#[cfg(feature = "file-ingestion")] mod projection;`
     - `#[cfg(feature = "file-ingestion")] pub(crate) use bigram::{ProjectedTextWord, TextWordScratch};`
     - `#[cfg(feature = "file-ingestion")] pub(crate) use projection::Projection;`
     - `#[cfg(feature = "file-ingestion")] pub(crate) use walk::Projector;`
   - Add `rollback_slots` to `impl Store<ScalarKey>`:
     ```rust
     /// Remove direct slots `>= start_slot` and element slots `>= element_base + start_slot`
     /// from an in-memory BTree store during per-file rollback.
     #[cfg(feature = "file-ingestion")]
     pub(crate) fn rollback_slots(&mut self, start_slot: u32, element_base: u32) {
         let Self::Memory(inner) = self else {
             return;
         };
         if start_slot == 0 {
             inner.0.clear();
             return;
         }
         inner.0.retain(|_, slots| {
             let mut kept = slots.window(0..start_slot, 0);
             let elem = slots.window(element_base..element_base + start_slot, element_base);
             if !elem.is_empty() {
                 kept.union(&elem);
             }
             *slots = kept;
             !slots.is_empty()
         });
     }
     ```

---

### Step 2: Add Checkpoints & Rollback to `FlatFieldBuilder`, `FieldSegment`, and `BigramBuilder`

1. **In `crates/core/src/storage/flat.rs`**:
   Add right below `struct FlatFieldBuilder`:
   ```rust
   /// Snapshot of `FlatFieldBuilder` buffer lengths for per-file rollback.
   #[cfg(feature = "file-ingestion")]
   #[derive(Clone, Copy)]
   pub(crate) struct FlatFieldCheckpoint {
       raw_keys_len: usize,
       entries_len: usize,
   }
   ```
   Add on `impl FlatFieldBuilder`:
   ```rust
   #[cfg(feature = "file-ingestion")]
   pub(crate) fn checkpoint(&self) -> FlatFieldCheckpoint {
       FlatFieldCheckpoint {
           raw_keys_len: self.raw_keys.len(),
           entries_len: self.entries.len(),
       }
   }

   #[cfg(feature = "file-ingestion")]
   pub(crate) fn rollback(&mut self, cp: FlatFieldCheckpoint) {
       assert!(cp.raw_keys_len <= self.raw_keys.len());
       assert!(cp.entries_len <= self.entries.len());
       self.raw_keys.truncate(cp.raw_keys_len);
       self.entries.truncate(cp.entries_len);
   }
   ```

2. **In `crates/core/src/storage/field.rs`**:
   Add struct:
   ```rust
   /// Snapshot of `FieldSegment` metadata flags for per-file rollback.
   #[cfg(feature = "file-ingestion")]
   #[derive(Clone, Copy)]
   pub(crate) struct FieldSegmentCheckpoint {
       domain_flags: u8,
       scalar_order: bool,
       is_multivalued: bool,
       repeated_targets: bool,
       direct_strings: bool,
       element_strings: bool,
       has_terminal_array: bool,
       had_present: bool,
   }
   ```
   Add on `impl FieldSegment`:
   ```rust
   #[cfg(feature = "file-ingestion")]
   pub(crate) fn checkpoint(&self) -> FieldSegmentCheckpoint {
       FieldSegmentCheckpoint {
           domain_flags: self.domain_flags,
           scalar_order: self.scalar_order,
           is_multivalued: self.is_multivalued,
           repeated_targets: self.repeated_targets,
           direct_strings: self.direct_strings,
           element_strings: self.element_strings,
           has_terminal_array: self.has_terminal_array,
           had_present: self.present.is_some(),
       }
   }

   #[cfg(feature = "file-ingestion")]
   pub(crate) fn rollback(&mut self, cp: FieldSegmentCheckpoint, start_slot: u32) {
       self.domain_flags = cp.domain_flags;
       self.scalar_order = cp.scalar_order;
       self.is_multivalued = cp.is_multivalued;
       self.repeated_targets = cp.repeated_targets;
       self.direct_strings = cp.direct_strings;
       self.element_strings = cp.element_strings;
       self.has_terminal_array = cp.has_terminal_array;
       if !cp.had_present {
           self.present = None;
       } else if let Some(present) = &mut self.present {
           Arc::get_mut(present)
               .expect("single builder")
               .truncate_from(start_slot);
       }
       self.writable().rollback_slots(start_slot, ELEMENT_BASE);
   }
   ```

3. **In `crates/core/src/storage/bigram.rs`**:
   - **Delete** `TERM_PAGE_SIZE`, `CODEPOINT_BASE`, their `const _: () = { ... };`, `ProjectedTextWord`, `TextWordScratch` and its `impl`, `BigramBuilder::carry`, `BigramBuilder::add_word`, and `BigramBuilder::apply_window` (and remove `self.carry` lines from `new`, `reset`, `add_span`, `finish_record`, `finish`).
   - Add checkpoint structs:
     ```rust
     /// Snapshot of one bigram channel's staged run length for per-file rollback.
     #[cfg(feature = "file-ingestion")]
     #[derive(Clone, Copy)]
     struct ChannelCheckpoint {
         blocks_len: usize,
     }

     /// Snapshot of `BigramBuilder` progress for per-file rollback.
     #[cfg(feature = "file-ingestion")]
     #[derive(Clone, Copy)]
     pub(crate) struct BigramCheckpoint {
         count: u32,
         adjacent: ChannelCheckpoint,
         skip_one: ChannelCheckpoint,
         codepoints: ChannelCheckpoint,
     }
     ```
   - Implement exact rollback helpers on `Channel`, `CodepointChannel`, and `BigramBuilder` (keep every function `<= 50` lines):
     - Helper on `Channel`:
       - `fn checkpoint(&self) -> ChannelCheckpoint { ChannelCheckpoint { blocks_len: self.staged.blocks.len() } }`
       - `fn mask_active(&mut self, keep_mask: u64)`:
         ```rust
         let words = &mut self.words;
         self.touched.retain(|&pair| {
             let word = &mut words[usize::from(pair)];
             *word &= keep_mask;
             *word != 0
         });
         ```
       - `fn clear_active(&mut self)`:
         ```rust
         for pair in self.touched.drain(..) {
             self.words[usize::from(pair)] = 0;
         }
         ```
       - `fn rollback(&mut self, cp: ChannelCheckpoint, target_count: u32, flushed: bool)`:
         ```rust
         let keep_bit = target_count % WORD_BITS;
         let keep_mask = if keep_bit == 0 { 0 } else { (1u64 << keep_bit) - 1 };
         if !flushed {
             self.mask_active(keep_mask);
             return;
         }
         self.clear_active();
         let keep_word_first = target_count - keep_bit;
         if self.staged.postings.is_some() {
             self.staged.publish();
             let mut postings = self.staged.postings.take().unwrap();
             postings.retain(|&pair, slots| {
                 if keep_bit > 0 {
                     let tail = slots.window(keep_word_first..target_count, 0);
                     for bit_idx in tail.iter() {
                         self.add(pair, 1u64 << bit_idx);
                     }
                 }
                 if keep_word_first == 0 {
                     return false;
                 }
                 *slots = slots.window(0..keep_word_first, 0);
                 !slots.is_empty()
             });
             if !postings.is_empty() {
                 self.staged.postings = Some(postings);
             }
             return;
         }
         assert!(cp.blocks_len <= self.staged.blocks.len());
         if keep_bit > 0 {
             for idx in cp.blocks_len..self.staged.blocks.len() {
                 let block = self.staged.blocks[idx];
                 if block.first_slot == keep_word_first {
                     let bits = block.bits & keep_mask;
                     if bits != 0 {
                         self.add(block.key, bits);
                     }
                 }
             }
         }
         self.staged.blocks.truncate(cp.blocks_len);
         ```
     - Identical helper on `CodepointChannel`:
       - `fn checkpoint(&self) -> ChannelCheckpoint { ChannelCheckpoint { blocks_len: self.staged.blocks.len() } }`
       - `fn mask_active(&mut self, keep_mask: u64)`:
         ```rust
         for word in self.latin1.iter_mut() {
             *word &= keep_mask;
         }
         self.other.retain(|_, word| {
             *word &= keep_mask;
             *word != 0
         });
         ```
       - `fn clear_active(&mut self)`: `self.latin1.fill(0); self.other.clear();`
       - `fn add_raw(&mut self, key: u32, mask: u64)`:
         ```rust
         assert_ne!(mask, 0);
         if key < 256 {
             self.latin1[key as usize] |= mask;
         } else {
             *self.other.entry(key).or_default() |= mask;
         }
         ```
       - `fn rollback(&mut self, cp: ChannelCheckpoint, target_count: u32, flushed: bool)`:
         exact same structure as `Channel::rollback`, calling `self.add_raw(key, mask)` instead of `self.add(pair, mask)`!
     - On `impl BigramBuilder`:
       ```rust
       #[cfg(feature = "file-ingestion")]
       pub(crate) fn checkpoint(&self) -> BigramCheckpoint {
           BigramCheckpoint {
               count: self.count,
               adjacent: self.adjacent.checkpoint(),
               skip_one: self.skip_one.checkpoint(),
               codepoints: self.codepoints.checkpoint(),
           }
       }

       #[cfg(feature = "file-ingestion")]
       pub(crate) fn rollback(&mut self, cp: BigramCheckpoint) {
           assert!(cp.count <= self.count);
           if cp.count == self.count {
               return;
           }
           // A flush ran iff the number of completed 64-record words increased.
           let flushed = (self.count / WORD_BITS) > (cp.count / WORD_BITS);
           self.adjacent.rollback(cp.adjacent, cp.count, flushed);
           self.skip_one.rollback(cp.skip_one, cp.count, flushed);
           self.codepoints.rollback(cp.codepoints, cp.count, flushed);
           self.count = cp.count;
       }
       ```
     - **Double-check the `flushed` condition!**
       - Suppose `cp.count = 0`, `self.count = 1..63`: `0 / 64 == 0`, `63 / 64 == 0` → `flushed = false`. Correct!
       - Suppose `cp.count = 0`, `self.count = 64`: `64 / 64 == 1 > 0` → `flushed = true`. `finish_record(63)` called `flush(63)`. Correct!
       - Suppose `cp.count = 64`, `self.count = 65..127`: `65 / 64 == 1 == 64 / 64` → `flushed = false`. Correct!
       - Suppose `cp.count = 60`, `self.count = 64`: `64 / 64 == 1 > 60 / 64 == 0` → `flushed = true`, `keep_bit = 60`, `keep_word_first = 0`. Restores slots `0..60` from the flushed word `first_slot == 0` back into the active word and drops slots `60..64`! Correct!
       - Suppose `cp.count = 60`, `self.count = 200`: `200 / 64 == 3 > 0` → `flushed = true`. Restores slots `0..60` from `first_slot == 0` (either from `blocks` or `postings`), drops `first_slot == 64, 128`, clears active word `192..200`! Correct!

---

### Step 3: Delete `projection.rs`, `Projector`, `SharedRelationTargets`, and Update `walk.rs` & `storage/build.rs`

1. **Delete `crates/core/src/storage/projection.rs`.**
2. **In `crates/core/src/storage/relations.rs`:**
   - Delete `SharedRelationTargets` and its `impl` (lines 67–95) and the now-unused `Arc`/`RwLock` import.
   - Keep `RelationTargets` and its `truncate(&mut self, len: usize)` method.
3. **In `crates/core/src/storage/walk.rs`:**
   - Delete `#[cfg(feature = "file-ingestion")] use super::projection::{FieldOp, Projection};`.
   - Delete `Projector`, `impl Projector`, `ProjectSink`, and `impl VisitSink for ProjectSink` (everything from line 444 to end of file).
   - Update `IndexSink` to hold `seen: &'a mut SeenPathTrie` instead of always borrowing `&mut self.batch.seen`:
     ```rust
     struct IndexSink<'a> {
         buffers: &'a mut [String],
         batch: &'a mut SegmentIndexes,
         field_builders: &'a mut [FlatFieldBuilder],
         text: &'a mut Option<BigramBuilder>,
         seen: &'a mut SeenPathTrie,
         measure: bool,
     }
     ```
     and `fn paths(&mut self) -> &mut SeenPathTrie { self.seen }`.
   - Update `Routes::add` signature to take `seen: &mut SeenPathTrie`:
     ```rust
     pub fn add(
         &mut self,
         batch: &mut SegmentIndexes,
         buffers: &mut [String],
         field_builders: &mut [FlatFieldBuilder],
         text: &mut Option<BigramBuilder>,
         seen: &mut SeenPathTrie,
         record: &dyn Record,
         measure: bool,
     ) -> Result<(), Error>
     ```
     At the start of `Routes::add`, add the fast path:
     ```rust
     if self.field_count == 0 && text.is_none() {
         return Ok(());
     }
     ```
     *(Matches `Projector::project`'s fast path when no fields and no FTS are enabled.)*
4. **In `crates/core/src/storage/build.rs`:**
   - Remove `target_remap` field from `SegmentBuilder` (and from `new`, `start`, `finish_with_workers`).
   - Delete `SegmentBuilder::apply`.
   - In `SegmentBuilder::add`, pass `let mut seen = std::mem::take(&mut batch.seen);` then put `batch.seen = seen;` back after `self.routes.add(...)` (avoids splitting mutable borrow of `batch` while keeping `Collection::build` 100% unchanged! Wait: check that `std::mem::take(&mut batch.seen)` is O(1) — `SeenPathTrie` is just `Vec`s so `mem::take` is a zero-allocation pointer swap, and on `Err` `batch` is discarded anyway!).
   - Add `SegmentCheckpoint` + `checkpoint` + `rollback` + `add_file_record` on `SegmentBuilder`:
     ```rust
     /// Snapshot of open-segment builder state for per-file rollback.
     #[cfg(feature = "file-ingestion")]
     pub(crate) struct SegmentCheckpoint {
         count: u32,
         relation_targets_len: usize,
         had_raw_fallback: bool,
         fields: Vec<super::field::FieldSegmentCheckpoint>,
         flat: Vec<super::flat::FlatFieldCheckpoint>,
         bigram: Option<super::bigram::BigramCheckpoint>,
     }
     ```
     Implement on `SegmentBuilder`:
     - `#[cfg(feature = "file-ingestion")] pub(crate) fn checkpoint(&self, batch: &SegmentIndexes) -> SegmentCheckpoint`:
       captures `batch.count`, `batch.relation_targets.len()`, `batch.raw_fallback.is_some()`, `batch.fields.iter().map(FieldSegment::checkpoint).collect()`, `self.field_builders.iter().map(FlatFieldBuilder::checkpoint).collect()`, `self.text.as_ref().map(BigramBuilder::checkpoint)`.
     - `#[cfg(feature = "file-ingestion")] pub(crate) fn rollback(&mut self, batch: &mut SegmentIndexes, cp: SegmentCheckpoint)`:
       ```rust
       assert!(cp.count <= batch.count);
       batch.count = cp.count;
       std::sync::Arc::make_mut(&mut batch.relation_targets).truncate(cp.relation_targets_len);
       if !cp.had_raw_fallback {
           batch.raw_fallback = None;
       } else if let Some(raw) = &mut batch.raw_fallback {
           std::sync::Arc::get_mut(raw)
               .expect("single builder")
               .truncate_from(cp.count);
       }
       for (field, fcp) in batch.fields.iter_mut().zip(cp.fields) {
           field.rollback(fcp, cp.count);
       }
       for (fb, fcp) in self.field_builders.iter_mut().zip(cp.flat) {
           fb.rollback(fcp);
       }
       if let (Some(text), Some(bcp)) = (&mut self.text, cp.bigram) {
           text.rollback(bcp);
       }
       ```
     - `#[cfg(feature = "file-ingestion")] pub(crate) fn add_file_record(&mut self, batch: &mut SegmentIndexes, record: &dyn crate::Record, seen: &mut super::paths::SeenPathTrie) -> Result<(), Error>`:
       ```rust
       assert!(batch.count < u32::MAX);
       assert!(batch.text.is_none());
       let slot = batch.count;
       if record.is_raw_fallback() {
           std::sync::Arc::get_mut(
               batch
                   .raw_fallback
                   .get_or_insert_with(|| std::sync::Arc::new(super::Slots::default())),
           )
           .expect("single builder")
           .insert(slot);
           if let Some(text) = &mut self.text {
               record.read(&mut |event| {
                   if let crate::Event::Text(span) = event {
                       text.add_span(slot, span);
                   }
                   Ok(std::ops::ControlFlow::Break(()))
               })?;
               text.finish_record(slot);
           }
           batch.count += 1;
           return Ok(());
       }
       self.routes.add(
           batch,
           &mut self.buffers,
           &mut self.field_builders,
           &mut self.text,
           seen,
           record,
           false,
       )?;
       batch.count += 1;
       Ok(())
       ```

---

### Step 4: Migrate `delta.rs` and `compact.rs` Inline Builders

1. **In `crates/core/src/ingestion/files/delta.rs`:**
   - Change `pub(super) fn validate_inline_ranges(rows: &[Row]) -> Result<Option<Box<[usize]>>, Error>` (takes `&[Row]` instead of `&[(Row, Projection)]`; also usable for `validate_ranges` on `[(u64, u64)]` or `&[Row]`!).
   - Delete `build_inline_segments` (lines 615–651).
   - Rewrite `build_inline_delta` to feed directly into `SegmentBuilder`:
     ```rust
     pub(super) async fn build_inline_delta<L: FileLoader>(
         loader: &L,
         settings: &Settings,
         options: BuildOptions,
         file_id: usize,
         id: &str,
         path: Arc<Path>,
         bytes: Arc<[u8]>,
     ) -> Result<InlineDelta, Error> {
         let segment_records = options.resolve_segment_records()?;
         let segment_bytes = options.resolve_segment_bytes()?;
         let version = FileVersion {
             len: bytes.len() as u64,
             modified: SystemTime::UNIX_EPOCH,
             created: None,
         };
         let backend = DictionaryBackend::from_field_backend(options.field_backend);
         let mut builder = SegmentBuilder::new(settings, backend, options.fts_backend);
         let mut index = builder.start();
         let mut seen = crate::storage::paths::SeenPathTrie::default();
         let mut scratch = L::Scratch::default();
         let mut batch_rows = Vec::new();
         let mut file_ranges = Vec::new();
         let mut segments = Vec::new();
         let input = FileInput {
             path: &path,
             version,
             bytes: &bytes,
         };
         loader
             .inline_records(id, input, &mut scratch, |range, emitted_id, record| {
                 if range.start > range.end || range.end > version.len {
                     return Err(Error::InvalidRecordRange);
                 }
                 builder.add_file_record(&mut index, record, &mut seen)?;
                 file_ranges.push((range.start, range.end));
                 batch_rows.push(Row {
                     id: emitted_id.into(),
                     loc: Location {
                         file: file_id,
                         start: range.start,
                         end: range.end,
                     },
                 });
                 if index.count == segment_records || builder.staging_bytes() >= segment_bytes {
                     let finished = std::mem::replace(&mut index, builder.empty_indexes());
                     segments.push(Arc::new(Segment {
                         disk_id: 0,
                         rows: super::mapped_catalog::SegmentRows::Owned(std::mem::take(
                             &mut batch_rows,
                         )),
                         indexes: builder.finish(finished, false),
                     }));
                 }
                 Ok(())
             })
             .await?;
         let range_order = validate_record_ranges(&file_ranges)?;
         if !batch_rows.is_empty() {
             segments.push(Arc::new(Segment {
                 disk_id: 0,
                 rows: super::mapped_catalog::SegmentRows::Owned(batch_rows),
                 indexes: builder.finish(index, false),
             }));
         }
         let count = file_ranges.len();
         let source = Source::new_inline(path, bytes);
         assert!(source.version.set(version).is_ok());
         Ok(InlineDelta {
             seen,
             source,
             segments,
             count,
             range_order,
         })
     }
     ```
     Where `pub(super) fn validate_record_ranges(ranges: &[(u64, u64)]) -> Result<Option<Box<[usize]>>, Error>` replaces `validate_inline_ranges` (identical logic, operating on `&[(u64, u64)]` — works even when a giant inline source spanned multiple segments!).

2. **In `crates/core/src/ingestion/files/compact.rs`:**
   - Delete `stage_inline_source` (lines 474–511).
   - Rewrite `rebuild_inline_sources` to feed `loader.inline_records(...)` directly into `builder.add_file_record(&mut index, record, &mut seen)` (same exact pattern as `build_inline_delta`, validating per-source `file_ranges` with `super::delta::validate_record_ranges(&file_ranges)?` and sealing whenever `index.count == segment_records || builder.staging_bytes() >= segment_bytes`). No `Projector`, no `Projection`, no `SharedRelationTargets`!

---

### Step 5: Clean Up `Publisher` (`live.rs`) and Add `SegmentSpillSink::discard_spilled` (`persist.rs`)

1. **In `crates/core/src/ingestion/files/live.rs`:**
   - Remove `pub(super) relation_targets: crate::storage::relations::SharedRelationTargets` from `Publisher` and `Publisher::new`.
   - Remove `#[cfg(test)] pub repack_calls`, `#[cfg(test)] pub tail_growth_files`, and `LiveBuild::repack_calls`.
2. **In `crates/core/src/ingestion/files/persist.rs`:**
   - Add on `impl SegmentSpillSink`:
     ```rust
     /// Remove an uncommitted segment file written by a giant file that later failed validation.
     pub(super) fn discard_spilled(&self, disk_id: u64) {
         let _ = fs::remove_file(segment_file_path(&self.stage_dir, disk_id));
     }
     ```

---

### Step 6: Rewrite `crates/core/src/ingestion/files/build.rs` Around Worker-Local `WorkerSegment`

**Approved revision (supersedes the immediate-tail publication rules below).** Keep partial
trailing rows open across files. Accumulate validated full segments and their file extents on
the worker until an exact boundary permits one atomic publication. In memory, retain complete
Pieces with their per-row field costs. In streaming mode, spill provisional full segments.
On mixed-segment rollback, publish earlier pending segments and the recovered prefix together.
At EOF concatenate each in-memory worker's pending Pieces and open tail, preserving worker
groups and file order, then pack the combined sequence. A streaming worker with outstanding
spilled segments publishes them and its spilled tail as one group. Pack all other streaming
tails together. Preserve exact packing in memory and file-atomic visibility in both modes.


Keep `run`, `default_spill_workers`, `spill_worker_limit`, `parse_meminfo_available`, `cgroup_*`, `available_memory_bytes`, `run_paths`, `WorkerInput`, `SpillWorkers`, and `join_workers` **unchanged**!

Replace `Shared`, `Staging`, `LocalFile`, `LocalBatch`, `Worker`, `parse`, `stage_failure`, `worker`, `finish_spill_worker`, `Chunk`, `SealWork`, `SealJob`, `GroupClose`, `Accumulator`, `PendingGroup`, `PublishQueue`, `seal_projected`, `seal_work`, `repack_work`, and `complete_jobs` with the simplified worker-local direct pipeline below:

1. **EOF coordination (`Shared` and `TailPiece`):**
   ```rust
   /// One worker's partial segment tail waiting for final EOF packing.
   struct TailPiece {
       piece: Piece,
       files: Vec<FileExtent>,
   }

   /// Cross-worker state touched only on shutdown checks and once per worker at EOF.
   struct Shared {
       tails: Mutex<Vec<TailPiece>>,
       empty_files: Mutex<Vec<FileExtent>>,
       workers_remaining: std::sync::atomic::AtomicUsize,
       shutdown: crate::CancelToken,
   }
   ```

2. **`MixedSegment` and `WorkerSegment<'a>`:**
   ```rust
   /// Full segment sealed mid-file while earlier committed files shared its prefix.
   /// Published without repacking if the file validates; sliced via `repack` only on error.
   struct MixedSegment {
       segment: Segment,
       committed_end_slot: u32,
       committed_files: Vec<FileExtent>,
   }

   /// One worker's open segment, reusable builder scratch, and committed file extents.
   struct WorkerSegment<'a> {
       publisher: &'a Publisher,
       seen: crate::storage::paths::SeenPathTrie,
       seen_revision: usize,
       builder: Option<SegmentBuilder<'a>>,
       batch: Option<SegmentIndexes>,
       rows: Vec<Row>,
       row_field_bytes: Vec<usize>,
       committed_files: Vec<FileExtent>,
       segment_records: u32,
       segment_bytes: usize,
   }
   ```
   Methods on `WorkerSegment<'a>` (keep each `<= 45` lines):
   - `fn new(publisher: &'a Publisher, (segment_records, segment_bytes): (u32, usize)) -> Self`
   - `fn ensure_open(&mut self) -> (&mut SegmentBuilder<'a>, &mut SegmentIndexes)`:
     lazily constructs `self.builder` via `SegmentBuilder::new(&self.publisher.settings, DictionaryBackend::from_field_backend(self.publisher.options.field_backend), self.publisher.options.fts_backend)` and `self.batch` via `builder.start()`.
   - `fn is_full(&self) -> bool`:
     `self.rows.len() == self.segment_records as usize || self.builder.as_ref().is_some_and(|b| b.staging_bytes() >= self.segment_bytes)`
   - `fn sync_seen(&mut self)`:
     if `self.seen_revision != self.seen.revision()`, lock `self.publisher.seen` and `merge(&self.seen)`, then update `self.seen_revision = self.seen.revision()`.
   - `fn checkpoint(&self) -> Option<crate::storage::build::SegmentCheckpoint>`:
     `self.builder.as_ref().zip(self.batch.as_ref()).map(|(b, idx)| b.checkpoint(idx))`
   - `fn rollback(&mut self, cp: Option<crate::storage::build::SegmentCheckpoint>, row_len: usize)`:
     - `self.rows.truncate(row_len);`
     - `self.row_field_bytes.truncate(row_len);`
     - If `let (Some(b), Some(idx)) = (&mut self.builder, &mut self.batch)`:
       - If `let Some(cp) = cp`: `b.rollback(idx, cp);`
       - Else (builder was opened for the first time during this failing file, so `row_len == 0`): `*idx = b.start();`
   - `fn seal_open(&mut self) -> (Vec<Row>, SegmentIndexes, Vec<usize>)`:
     - `assert!(!self.rows.is_empty());`
     - `let builder = self.builder.as_mut().expect("open builder");`
     - `let finished = self.batch.replace(builder.empty_indexes()).expect("open batch");`
     - `let indexes = builder.finish_with_workers(finished, false, 1);`
     - `let rows = mem::take(&mut self.rows);`
     - `let field_bytes = mem::take(&mut self.row_field_bytes);`
     - `assert_eq!(rows.len(), indexes.count as usize);`
     - `assert_eq!(rows.len(), field_bytes.len());`
     - `(rows, indexes, field_bytes)`
   - `fn publish_segment(&self, segment: Segment, shared: &Shared) -> Result<PublishedSegment, Error>`:
     - `shared.shutdown.check()?;`
     - `self.publisher.cancel.check()?;`
     - If `let Some(sink) = &self.publisher.spill`:
       `Ok(PublishedSegment::Spilled(sink.spill_segment(&segment)?))`
     - Else:
       `Ok(PublishedSegment::InMemory(Arc::new(segment)))`
   - `fn flush_full_if_ready(&mut self, shared: &Shared) -> Result<(), Error>`:
     - If `!self.is_full()`: return `Ok(())`.
     - `self.sync_seen();`
     - `let (rows, indexes, _) = self.seal_open();`
     - `let seg = self.publish_segment(Segment { disk_id: 0, rows: super::mapped_catalog::SegmentRows::Owned(rows), indexes }, shared)?;`
     - `let files = mem::take(&mut self.committed_files);`
     - `self.publisher.publish(vec![seg], files)`

3. **Direct file parsing (`parse_file`, `commit_file`, `rollback_and_fail`, `emit_raw_fallback` — split cleanly so every fn is `<= 65` lines!):**
   - Before calling `loader.records`:
     ```rust
     let file_start_row = ws.rows.len();
     let seen_cp = ws.seen.checkpoint();
     let seg_cp = ws.checkpoint();
     let mut mixed: Option<MixedSegment> = None;
     let mut file_segments: Vec<PublishedSegment> = Vec::new();
     let mut file_ranges: Vec<(u64, u64)> = Vec::new();
     let mut first_range: Option<(u64, u64)> = None;
     let mut emitted_count: usize = 0;
     let mut callback_error: Option<Error> = None;
     ```
     *(Notice `first_range: Option<(u64, u64)>` avoids even allocating `file_ranges` for 1-record files! On record #1 set `first_range = Some((range.start, range.end))`; on record #2 push `first_range` and the 2nd range into `file_ranges`; on record #3+ push directly to `file_ranges`!)*
   - Inside the `loader.records(source, scratch, |range, name, value| ...)` closure:
     1. Check `shared.shutdown.check()?; ws.publisher.cancel.check()?;` (Wait: checking on every record of a 1M-record file is cheap — atomic `Relaxed` load — or check every record! Zero contention!).
     2. Validate `if range.start > range.end || range.end > source.version.len { return Err(Error::InvalidRecordRange); }`.
     3. Call `let (builder, batch) = ws.ensure_open();`, record `let before_bytes = builder.staging_bytes();`, call `builder.add_file_record(batch, value, &mut ws.seen)?;`, compute `let cost = builder.staging_bytes() - before_bytes;`.
     4. Push `Row { id: name.into(), loc: Location { file: id, start: range.start, end: range.end } }` to `ws.rows` and `cost` to `ws.row_field_bytes`.
     5. Record range (`emitted_count += 1`, updating `first_range` / `file_ranges`).
     6. If `ws.is_full()`:
        - `let (rows, indexes, _) = ws.seal_open();`
        - `let seg = Segment { disk_id: 0, rows: super::mapped_catalog::SegmentRows::Owned(rows), indexes };`
        - If `!ws.committed_files.is_empty()`:
          - `assert!(mixed.is_none());`
          - `mixed = Some(MixedSegment { segment: seg, committed_end_slot: file_start_row as u32, committed_files: mem::take(&mut ws.committed_files) });`
        - Else:
          - `file_segments.push(ws.publish_segment(seg, shared)?);`
     7. Capture `if let Err(err) = &result { callback_error = Some(err.clone()); }`.
   - After `loader.records(...).await`:
     - Combine `callback_error.map_or(parsed, Err)`:
       - `Err(error @ (Error::Storage(_) | Error::Cancelled))` → discard any spilled `file_segments` via `sink.discard_spilled(s.disk_id)`, return `Err(error)`.
       - `Err(error)` → `Err(classify_parse_error(error))`.
       - `Ok(())` → validate `file_ranges` via `super::delta::validate_record_ranges(&file_ranges)` (only if `emitted_count > 1`, else `Ok(None)`), mapping `Error::InvalidRecordRange` to `classify_parse_error(Error::InvalidRecordRange)`.
   - **On `Ok(range_order)` (`commit_file`):**
     - `let extent = FileExtent { failure: None, file: id, count: emitted_count, range_order, content_hash };`
     - If `mixed.is_none() && file_segments.is_empty()`:
       - `ws.committed_files.push(extent);`
       - `ws.flush_full_if_ready(shared)?;`
     - Else (giant file spanned at least one segment boundary!):
       - `ws.sync_seen();`
       - Build `all_segments: Vec<PublishedSegment>` and `all_files: Vec<FileExtent>`:
         - If `let Some(m) = mixed`:
           - `all_segments.push(ws.publish_segment(m.segment, shared)?);`
           - `all_files.extend(m.committed_files);`
         - `all_segments.extend(file_segments);`
         - If `!ws.rows.is_empty()`:
           - `let (rows, indexes, _) = ws.seal_open();`
           - `all_segments.push(ws.publish_segment(Segment { disk_id: 0, rows: super::mapped_catalog::SegmentRows::Owned(rows), indexes }, shared)?);`
         - `all_files.push(extent);`
         - `ws.publisher.publish(all_segments, all_files)?;`
   - **On `Err((kind, message))` (`rollback_and_fail`):**
     - `ws.seen.rollback(seen_cp);`
     - Discard any spilled `file_segments`:
       ```rust
       if let Some(sink) = &ws.publisher.spill {
           for seg in file_segments {
               if let PublishedSegment::Spilled(spilled) = seg {
                   sink.discard_spilled(spilled.disk_id);
               }
           }
       }
       ```
     - Recover open segment state:
       - If `let Some(m) = mixed`:
         - Clear current open tail (`ws.rows.clear(); ws.row_field_bytes.clear(); if let (Some(b), Some(idx)) = (&mut ws.builder, &mut ws.batch) { *idx = b.start(); }`).
         - Slice committed prefix `0..m.committed_end_slot` cleanly via `repack`:
           ```rust
           let super::mapped_catalog::SegmentRows::Owned(mut all_rows) = m.segment.rows else {
               unreachable!("mixed segment owns its rows")
           };
           all_rows.truncate(m.committed_end_slot as usize);
           let recovered_indexes = repack(
               vec![IndexSlice {
                   range: 0..m.committed_end_slot,
                   index: m.segment.indexes,
               }],
               m.committed_end_slot,
               ws.publisher.options,
               1,
           )?;
           let recovered_seg = ws.publish_segment(
               Segment {
                   disk_id: 0,
                   rows: super::mapped_catalog::SegmentRows::Owned(all_rows),
                   indexes: recovered_indexes,
               },
               shared,
           )?;
           ws.publisher.publish(vec![recovered_seg], m.committed_files)?;
           ```
       - Else:
         - `ws.rollback(seg_cp, file_start_row);`
     - Record failure:
       - If `!ws.publisher.options.index_failed_as_raw_text`:
         `ws.publisher.failed(id, FailedFile::new(source.path.into(), Some(source.version), kind, message, Some(source.bytes)));`
       - Else (`emit_raw_fallback`):
         - Compute fallback `name` (same `metadata_root` strip logic as before).
         - Call `let (builder, batch) = ws.ensure_open();`
         - `builder.add_file_record(batch, &crate::helpers::RawTextRecord::fallback(source.bytes), &mut ws.seen)?;`
         - Push `Row { id: name.to_string_lossy().as_ref().into(), loc: Location { file: id, start: 0, end: source.version.len } }` to `ws.rows` and `0` to `ws.row_field_bytes`.
         - Push `FileExtent { failure: Some(Box::new(FailedFile::new(source.path.into(), Some(source.version), kind, message, None))), file: id, count: 1, range_order: None, content_hash }` to `ws.committed_files`.
         - `ws.flush_full_if_ready(shared)?;`

4. **Worker loop exit & EOF tail packing (`finish_worker`, `publish_eof_tails`):**
   - At the end of `worker(...)` (after the `loop` drains `rx`):
     ```rust
     finish_worker(&shared, &mut ws, &publisher)?;
     ```
     Where `finish_worker`:
     - Calls `shared.shutdown.check()?; publisher.cancel.check()?;`
     - Calls `ws.sync_seen();`
     - If `!ws.rows.is_empty()`:
       - `let (rows, index, field_bytes) = ws.seal_open();`
       - `shared.tails.lock().unwrap().push(TailPiece { piece: Piece { rows, index, field_bytes }, files: mem::take(&mut ws.committed_files) });`
     - Else if `!ws.committed_files.is_empty()`:
       - `shared.empty_files.lock().unwrap().extend(ws.committed_files.drain(..));`
     - In streaming mode (`publisher.spill.is_some()`):
       if `shared.workers_remaining.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1`, call `publish_eof_tails(&shared, &publisher, 1)?` (on the last worker's thread before `SpillWorkers::drop`!).
   - In `run_workers` (after `join_workers(&mut tasks, &publisher.cancel).await?`):
     - If `publisher.spill.is_some()`: return `Ok(())` (assert `shared.tails` & `shared.empty_files` are empty!).
     - Else (in-memory mode): call `tokio::task::spawn_blocking(move || publish_eof_tails(&shared, &publisher, workers)).await...??`.
   - `publish_eof_tails(shared: &Shared, publisher: &Publisher, workers: usize) -> Result<(), Error>`:
     ```rust
     shared.shutdown.check()?;
     publisher.cancel.check()?;
     let tails = mem::take(&mut *shared.tails.lock().unwrap());
     let mut files = mem::take(&mut *shared.empty_files.lock().unwrap());
     if tails.is_empty() {
         if !files.is_empty() {
             publisher.publish(vec![], files)?;
         }
         return Ok(());
     }
     if tails.len() == 1 {
         let tail = tails.into_iter().next().unwrap();
         files.extend(tail.files);
         let seg = Segment {
             disk_id: 0,
             rows: super::mapped_catalog::SegmentRows::Owned(tail.piece.rows),
             indexes: tail.piece.index,
         };
         let published = if let Some(sink) = &publisher.spill {
             publisher.cancel.check()?;
             PublishedSegment::Spilled(sink.spill_segment(&seg)?)
         } else {
             PublishedSegment::InMemory(Arc::new(seg))
         };
         return publisher.publish(vec![published], files);
     }
     let mut pieces = Vec::with_capacity(tails.len());
     for tail in tails {
         files.extend(tail.files);
         pieces.push(tail.piece);
     }
     let packed = super::pack::segments(pieces, publisher.options, workers)?;
     let mut published = Vec::with_capacity(packed.len());
     for segment in packed {
         shared.shutdown.check()?;
         publisher.cancel.check()?;
         if let Some(sink) = &publisher.spill {
             published.push(PublishedSegment::Spilled(sink.spill_segment(&segment)?));
         } else {
             published.push(PublishedSegment::InMemory(segment));
         }
     }
     publisher.publish(published, files)
     ```
   - **Check file-extent ordering invariant in `publish_eof_tails`!**
     - Every `FileExtent` in `empty_files` has `count == 0`, so prepending them assigns `first = 0, count = 0` (exact!).
     - For each `tail`, its `files` sum to `tail.piece.rows.len()`, and `pack::segments(pieces, ...)` concatenates `pieces` in exact input order! So `files` matches the packed segments row-for-row!

---

### Step 7: Update & Add Unit / Integration Tests (All in `.test.rs` Files)

1. **Remove obsolete white-box tests:**
   - `crates/core/src/storage/storage.test.rs`: remove `projection_flat_bytes_matches_each_staged_delta`.
   - `crates/core/src/storage/bigram.test.rs`: remove `TextWordScratch` / `ProjectedTextWord` tests (search for `TextWordScratch` and `add_word`).
   - `crates/core/src/ingestion/files/publication.test.rs`:
     - Remove `single_worker_grows_its_staging_tail_only_for_the_first_small_file` (tested `Staging::tail`).
     - In `live_publication` test (lines 600–604): remove the `if giant { assert!(session.repack_calls() > 0); } else { assert_eq!(session.repack_calls(), 0); }` block (keep all the file-atomicity, exact segment-count, and query-parity assertions!).

2. **Add new targeted tests:**
   - **`crates/core/src/storage/storage.test.rs`:**
     - `segment_builder_checkpoint_and_rollback_match_clean_build`: build a segment with mixed types (`null`, `bool`, `number`, `string`, `date`, `id`, `relation`, arrays, objects, raw fallback) across BOTH `DictionaryBackend::Flat` and `DictionaryBackend::BTree`, checkpoint at row 5, insert 10 more records (including new relation targets, new `SeenPathTrie` keys, multivalued fields, and raw fallback), roll back to row 5, insert 3 final records, seal, and assert exact field/FTS/forward-column/relation/seen-path parity against a clean build that never saw the rolled-back 10 records!
   - **`crates/core/src/storage/bigram.test.rs`:**
     - `bigram_builder_rollback_same_word_cross_word_and_post_publish`: test `BigramBuilder::checkpoint` + `rollback` across:
       1. Same 64-record word (checkpoint at 10, add 15 rows, rollback to 10, add 5 rows),
       2. Across a 64-record word boundary (checkpoint at 60, add 20 rows crossing 64, rollback to 60, add 10 rows),
       3. At an exact 64-record boundary (checkpoint at 64, add 70 rows, rollback to 64, add 5 rows),
       4. Across a `BLOCKS_MAX` `staged.publish()` spill (checkpoint at 60, add enough distinct high-entropy Unicode/bigram rows to force `staged.postings.is_some()`, rollback to 60, add 10 rows),
       verifying exact posting parity against a clean `BigramBuilder` for both `FtsBackend::Packed` and `FtsBackend::BTree`!
   - **`crates/core/src/ingestion/files/persist.test.rs`:**
     - `build_to_cache_giant_failing_file_recovers_prior_files_and_cleans_spilled_segments`: write 10 valid small files + 1 giant 200-row JSONL file that fails on row 180 (with `segment_records = 64` and `max_workers = 1` so it shares a segment with the 10 small files and spills an intermediate segment before failing!) + 10 more valid small files; verify for both `index_failed_as_raw_text = false` and `true` that all 20 valid small files survive intact, zero leaked giant-file records exist, zero orphaned `.idx` files remain in the cache or `.build-*`, and reopen + queries succeed!
     - `build_to_cache_multi_worker_eof_tail_packing_and_empty_files`: write 150 small docs + 5 empty files with `segment_records = 64` and `max_workers = 4`, verify exact segment counts `[64, 64, 22]`, all 150 docs queryable, and all 5 empty files reported as `FileStatus::Indexed(0)`.

---

### Step 8: Full Verification Suite & Static Audit

Run in `/home/simon/source/obj-integration-worker-local-direct-ingestion`:

```bash
set -euo pipefail
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings
cargo clippy -p obj-cli --no-default-features --all-targets --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test -p obj-core --no-default-features --locked --offline
cargo test -p obj-cli --no-default-features --all-targets --locked --offline
cargo test --workspace --doc --all-features --locked --offline
```

Static audits (must all pass):
- `test ! -e crates/core/src/storage/projection.rs`
- Zero matches for `SharedRelationTargets|TextWordScratch|ProjectedTextWord|struct Accumulator|struct PublishQueue|struct Projector` across `crates/`.
- Zero added `unsafe` blocks (`git diff main..HEAD -- crates/ | grep -E '^\+.*unsafe'` empty).
- Zero `docs/human/` edits (`git diff main..HEAD -- docs/human` empty).
- Zero added lines `> 100` columns across `crates/`.
- Zero new/modified production functions `> 70` lines across `crates/`.

---

### Step 9: Two-Stage Release Benchmarking & Optional Worker Limit Tuning

Build release benchmark binaries on both `main` (`195bfcc7d5`) and the branch:
```bash
cargo build --release --offline --locked --example bench_amazon_reviews --example bench_musenalm_json
```

1. **Stage 9a — Apples-to-apples paired benchmark (`spill_worker_limit` unchanged):**
   - Run 1 warmup + 3 measured alternating pairs (fresh `/dev/shm` tmpfs cache per run, `LC_ALL=C`, `/usr/bin/time -f %M` peak RSS) comparing `main` (`195bfcc7d5`) vs. the branch on:
     - Amazon 1M FTS: `--save-cache` (`build_ms + save_ms`) and `--build-to-cache`
     - Amazon 1M no-FTS: `--no-fts --save-cache` and `--no-fts --build-to-cache`
     - Musenalm (7 collections): `--legacy-only --save-cache` and `--legacy-only --build-to-cache`
   - Verify exact segment counts (`245` Amazon, `41` Musenalm) and 100% ordered hit parity (SHA-256 over `record_id`, ordinal, path, byte range, `FileVersion`) across 150 Musenalm queries, 6 Amazon FTS, 4 Amazon no-FTS, and 6 relation queries.
2. **Stage 9b — Streaming worker sweep (`W = 4..32`) & conditional tuning:**
   - Sweep `W = 4, 6, 8, 10, 12, 16, 20, 24, 32` on Musenalm and Amazon 1M (FTS & no-FTS).
   - **Rule (no guessing):** Update `spill_worker_limit` (and its unit test in `persist.test.rs`) **only if** a higher default worker count improves median wall time while keeping ALL THREE median peak RSS values strictly within target (`<= 680 MiB` Amazon FTS, `<= 620 MiB` Amazon no-FTS, `<= 220 MiB` Musenalm). If updating `spill_worker_limit`, re-run the full Stage 9a paired benchmark and full Step 8 verification suite.
3. **Report & Artifacts:**
   - Write raw samples, medians, sweep table, and parity digests to `docs/ai/generated/worker-local-direct-ingestion.json`.
   - Move this task file to `docs/ai/done/worker-local-direct-ingestion.md` with a concise Implementation Report (including before/after medians for both `build`+`save` and `build_to_cache`, line-count delta, and validation results).

## Blocked pending publication decision

Work on `integration/worker-local-direct-ingestion` is uncommitted in
`../obj-integration-worker-local-direct-ingestion`, based on `195bfcc7d5`.
The worker-local pipeline implements immediate publication as specified in Step 6.
The storage rollback, giant-file failure recovery, and EOF/empty-file tests pass.

Step 6 seals a partial segment when a file crosses a segment boundary. Step 7 explicitly
preserves the exact segment layout assertions. With twelve 30-row files, the live publication
test produced [64, 26, 64, 26, 64, 26, 64, 26]. Its required layout is [64, 64, 64, 64, 64, 40].
Two other tests fail the same invariant for mixed file sizes and byte-bounded segments.

The recommended decision is to keep file-atomic visibility and exact packing, allowing a
change to the publication design so pending partial segments can be packed with later rows.
Alternatively, keep immediate publication and explicitly accept partial segments mid-build,
including revised layout expectations. Step 9 validation depends on that decision.
No implementation commits have been pushed. Resume on the existing branch after clarification.

The user approved the revised Step 6 above and authorized resumption.


## Implementation report

Completed `worker-local-direct-ingestion` on 2026-12-04, based on `195bfcc7d5`.
Integration branch `integration/worker-local-direct-ingestion`.

Workers now index borrowed records directly and checkpoint open dictionaries and seen paths
before each file. A rejected file loses its provisional rows and spills. Earlier files retain
their prefix and any pending segments as one atomic publication. In-memory workers retain
per-row field costs so EOF packing can respect both record and byte limits across worker groups.
Streaming workers retain spilled segment descriptors and publish outstanding spanning files with
their final tail. Inline updates and compaction use the same direct record builder. Cache format
versions are unchanged. Production Rust changed by -609 lines and tests by +165.

The user approved keeping partial segments open across file boundaries. This resolves the
historical blocker above. A regression test covers an earlier 75-row file whose pending full
segment and 11-row tail must both survive failure of the following file.

### Commits

```text
3278dbadbb Raise CPU budget for file builds with full-text indexing
5c74907452 Build file segments directly on workers and publish complete file groups
```

All implementation work was performed in `/home/simon/source/obj-integration-worker-local-direct-ingestion`. The integration worktree is retained for
merge review. There were no subordinate worktrees.

### Validation

The full prescribed feature matrix passed, including 377 core, 57 CLI and 49 JSON loader
all-feature tests. The no-default configurations passed 187 core and 38 CLI unit tests.
All workspace doctests passed. Commands ran offline against the committed lockfile.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings
cargo clippy -p obj-cli --no-default-features --all-targets --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test -p obj-core --no-default-features --locked --offline
cargo test -p obj-cli --no-default-features --all-targets --locked --offline
cargo test --workspace --doc --all-features --locked --offline
```

The projection relay and its obsolete test hooks were removed. The static audit found zero added
unsafe lines, zero changes to human-maintained rules, zero added lines over 100 columns, and zero
new or modified production functions over 70 lines.

### Release measurements

One warmup and three alternating measured pairs per workload, fresh tmpfs cache per process,
LC_ALL=C, Linux GNU time peak RSS, 32 logical CPUs on an Intel Core i9-13900K. Elapsed time is
the build plus save or the streaming build through cache completion. RSS includes the benchmark's
query pass when present. Medians use only measured runs. Positive time changes mean slower.

Built both example binaries with the Step 9 release command. Ran the Amazon example against the
same million-file directory for both revisions, with and without `--no-fts`, and the Musenalm
example with `--legacy-only`. For each, the two modes were `--save-cache DIR` and
`--build-to-cache DIR`. The timing drivers were unchanged. Temporary copies of the drivers set
`BuildOptions.max_workers` for the sweep and recorded ordered query callbacks for parity on
identical physical sources.

**Initial comparison, existing worker limit**

| Dataset | Mode | Base ms | Branch ms | Change | Base MiB | Branch MiB |
|---|---|---:|---:|---:|---:|---:|
| Amazon FTS | Build + save | 1,959 | 2,027 | +3.5% | 1140.2 | 1176.2 |
| Amazon FTS | Streaming | 1,760 | 1,706 | -3.0% | 561.3 | 549.5 |
| Amazon no-FTS | Build + save | 1,627 | 1,636 | +0.6% | 800.5 | 809.4 |
| Amazon no-FTS | Streaming | 1,340 | 1,324 | -1.2% | 531.7 | 528.6 |
| Musenalm | Build + save | 399 | 387 | -3.1% | 371.9 | 393.2 |
| Musenalm | Streaming | 476 | 460 | -3.3% | 220.2 | 201.5 |

**Confirmation with the proposed worker limit**

| Dataset | Mode | Base ms | Branch ms | Change | Base MiB | Branch MiB |
|---|---|---:|---:|---:|---:|---:|
| Amazon FTS | Build + save | 1,925 | 2,031 | +5.5% | 1141.5 | 1163.4 |
| Amazon FTS | Streaming | 1,780 | 1,593 | -10.6% | 562.5 | 572.1 |
| Amazon no-FTS | Build + save | 1,614 | 1,601 | -0.8% | 803.0 | 807.3 |
| Amazon no-FTS | Streaming | 1,300 | 1,297 | -0.3% | 531.4 | 529.8 |
| Musenalm | Build + save | 399 | 377 | -5.3% | 354.9 | 405.5 |
| Musenalm | Streaming | 470 | 436 | -7.2% | 215.1 | 206.6 |

The FTS CPU budget now permits 12 workers on this 32-CPU host, up from 8. At explicit W=12,
the sweep medians were 1,510 ms / 566.0 MiB for Amazon FTS and 407 ms / 181.8 MiB for Musenalm.
W=16 reached 221.7 MiB on Musenalm, above its 220 MiB ceiling. Raising Amazon no-FTS above its
existing 16 workers increased elapsed time, so that default remains 16. The confirmed default
streaming RSS medians were 572.1, 529.8 and 206.6 MiB for Amazon FTS, Amazon no-FTS and Musenalm.
The existing CPU ceiling and available-memory clamp continue to apply.

Every timing run produced 245 Amazon or 41 Musenalm segments. The ordered SHA-256 digests
matched baseline for every returned page of 150 Musenalm queries and the 6 FTS / 4 no-FTS Amazon
queries on saved and streamed caches. All 6 in-memory relation-query pages matched as well.
Digests include record ID, ordinal, path, byte range and full file version.

Amazon in-memory FTS build plus save regressed by 5.5% in the confirmation run. In a separate
instrumented release comparison, the branch packed 82,496 rows after the workers joined.
Median EOF time rose from 1.7 ms to 88.1 ms, accounting for most of the measured build-time
difference in that comparison. The approved pipeline requires exact packing across worker tails.
The remaining performance opportunity is recorded for review.

[In-memory FTS tail packing](../issues/perf/in-memory-fts-eof-tail-packing.md)

[Raw measurements, sweep medians and per-query digests](../generated/worker-local-direct-ingestion.json)
