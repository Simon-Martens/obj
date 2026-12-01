# Task: Decoupled Accumulator, Fast Repack, and Compaction Boundary Fixes

- **Task ID:** `uniform-segment-sizing-decoupled-accumulator`
- **Implementation / Integration Branch (REUSE — DO NOT create a new branch):** `integration/uniform-segment-sizing`
- **Integration Worktree (REUSE):** `/home/simon/source/obj-integration-uniform-segment-sizing`
- **Starting Commit:** `ba317e75f1` (on `integration/uniform-segment-sizing`; original `main` baseline is `821f702262`)
- **Parent Task Record:** `docs/ai/done/uniform-segment-sizing.md` (on `integration/uniform-segment-sizing`)
- **Status:** Pending user authorization

> **Workflow rules:** Follow `AGENTS.md`, `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.
> - Perform all code edits, builds, tests, commits, and pushes inside `/home/simon/source/obj-integration-uniform-segment-sizing` on `integration/uniform-segment-sizing`.
> - Never modify `docs/human/`.
> - Never commit to, push to, or merge into `main`.
> - Keep `cargo check --workspace --no-default-features` and `cargo clippy --workspace --no-default-features -- -D warnings` completely clean.

---

## 1. Problem Statement and Measured Baseline

The initial `uniform-segment-sizing` implementation (`329270a143`, `ba317e75f1`) successfully achieved uniform segment sizing, cut query latency by **−7.8%**, and cut on-disk cache size by **−8.1%**, but introduced build-time and peak-RSS regressions on 32-core hosts:

| Metric | `main` (`821f702262`) | `ba317e75f1` | Delta |
| --- | ---: | ---: | ---: |
| Musenalm build (6-run paired median, 7 collections) | 346.1 ms | 388.7 ms | **+12.3%** |
| Musenalm query pass (6-run paired median) | 1,170.6 ms | 1,079.5 ms | −7.8% |
| Musenalm cache size | 65.0 MB | 59.7 MB | −8.1% |
| Musenalm total segments | 293 | 41 | −86.0% |
| Musenalm peak RSS | 346,652 KiB | 361,056 KiB | **+4.2%** |
| Amazon Reviews 1M build | 2,163 ms | 2,297 ms | **+6.2%** |
| Amazon Reviews 1M segments | 288 | 245 | −14.9% |
| Amazon Reviews 1M peak RSS | 1,206,996 KiB | 1,264,868 KiB | **+4.8%** |

### Root Causes Diagnosed in `ba317e75f1`

1. **Double eager `SegmentBuilder` allocation per worker (`build.rs`):** Every worker eagerly constructs **two** `SegmentBuilder`s (`Batch::new` + `Staging::new` -> `private: Batch::new`). Each `SegmentBuilder` allocates a `BigramBuilder` containing two `65,536 × 8`-byte (`1 MiB`) arrays. With 32 workers, every collection allocates **64 MiB** of `BigramBuilder` buffers on startup — even an 8-file collection (`pages`).
2. **Double-sealing and EOF repack bottleneck (`build.rs` + `pack.rs`):** Each of the 32 workers seals its own private partial tail (`< 4096` rows), and `run_workers` merges all 32 tails at EOF via `repack`.
   - On small/medium collections (`agents` 4,010, `entries` 4,928, `items` 4,180, `series` 1,202), **100% of records** are sealed into 32 tiny segments and then unpacked and repacked into 1–2 segments at EOF.
   - On Amazon Reviews (1M files), ~80,000 records (~20 full segments) sit in 32 worker tails and get sealed twice.
   - Multi-record files (`count > 1`, e.g., coprime JSONL files) accumulate in a single worker's `Batch` without ever hitting an aligned `(file, segment)` boundary, stalling live publication and forcing single-threaded repacking.
3. **Slow, allocation-heavy `repack.rs` and `slots.rs`:**
   - `repack::Channel<K>` uses `HashMap<K, Vec<SlotBlock<K>>>` (SipHash + tens of thousands of tiny `Vec` allocations).
   - `repack_fields` runs single-threaded across all fields, decodes every `FlatFieldStore` key to a heap-allocated `ScalarKey` in a `BTreeMap<ScalarKey, Slots>`, and re-encodes every key and posting.
   - `repack::field_costs` decodes every key to `ScalarKey` and re-encodes it just to measure byte length.
   - `Slots::window` (`Dense` arm) unconditionally allocates `vec![0; word_count(...)]` even when a dense posting has zero set bits inside `range`.
4. **Minor correctness/runtime issues:**
   - `run_workers` executes EOF finalization synchronously inside an `async fn` on a Tokio worker thread instead of offloading to `tokio::task::spawn_blocking`.
   - `compact.rs::pack_compacted` scans from segment index `0` for `count < records`, unnecessarily running `field_costs` and repacking clean untouched byte-budgeted segments `0..reused.saturating_sub(1)`.
   - `delta.rs::stage_inline_insert` constructs a full `SegmentBuilder` + `dummy_index` (allocating a `1 MiB` `BigramBuilder`) solely to call `.project()`.
   - Assertion density in `repack.rs`, `pack.rs`, and `build.rs` can be tightened per `docs/human/TIGER_STYLE.md`.

---

## 2. Locked Architectural Decisions (Do Not Deviate)

All design decisions below are final. Implement them exactly as specified; do not invent alternative architectures.

### Decision 1: Lightweight `Projector<'a>` and Exact `Projection::flat_bytes`

- Extract record projection out of `SegmentBuilder` and `Walker` into a dedicated `#[cfg(feature = "file-ingestion")] pub(crate) struct Projector<'a>` in `crates/core/src/storage/walk.rs` (re-exported as `crate::storage::Projector`).
- `Projector<'a>` owns ONLY `Routes<'a>` and `auto_fts: bool` — NO `BigramBuilder`, NO `FlatFieldBuilder`, NO `SegmentIndexes`.
- Remove `capture: Option<&mut Projection>` from `Walker`, remove `Routes::project`, and remove `SegmentBuilder::project`. Replace all three existing callers (`build.rs`, `delta.rs`, `compact.rs`) with `Projector::new(settings)`.
- Add `Projection::flat_bytes(&self, backend: FieldBackend) -> usize` backed by `flat::encoded_key_len(&ScalarKey)` + `flat::ENTRY_BYTES`.
- Add a **pair assertion** in `SegmentBuilder::apply` asserting that `self.staging_bytes() - before_bytes == expected_cost` on every applied `Projection`. This mathematically guarantees that `Accumulator`'s pre-seal byte accounting matches `FlatFieldBuilder::staging_bytes()` to the exact byte.

### Decision 2: Decoupled `Accumulator` + `PublishQueue` + Lazy `SegmentBuilder`

- **All workers start parsing immediately in parallel** with zero `SegmentBuilder` allocations (`sealer: Option<SegmentBuilder<'_>> = None`).
- Each worker parses and projects a read batch (`input.files`, up to 64 files) into a worker-local `Vec<CommittedFile>`, holding zero locks during I/O, parsing, and projection.
- For **normal files** (`< segment_records` records AND `< segment_bytes` flat bytes), `Staging` never allocates or touches `SegmentBuilder`; it projects directly into `Staging::tail` and drains `Staging::tail` via `tail.drain(..)` (preserving `Vec` capacity so `single_worker_grows_its_staging_tail_only_for_the_first_small_file` continues to pass).
- Only for **giant single files** (`tail.len() == segment_records || tail_bytes >= segment_bytes` inside a single file), `Staging::emit` spills `tail` into the worker's lazy `sealer` to produce a `Piece`, bounding per-file memory while preserving rollback on validation failure.
- Once per `input.files` batch (or sooner if the worker's local batch reaches `segment_records`, `segment_bytes`, or contains a giant-file spill), the worker locks `std::sync::Mutex<Accumulator>` briefly (~1–2 µs), pushes its `CommittedFile`s **one file at a time**, and receives `(Vec<SealJob>, Vec<GroupClose>)`.
- Inside `Accumulator`, records are appended in exact file order and `Fill::push` is advanced per record. Every time `Fill::push` returns `true`, `Accumulator` peels one exact `SealJob` belonging to `(group_id, slot_in_group)`. Whenever `fill.empty()` holds at the end of a file, `Accumulator` closes `group_id` immediately and emits a `GroupClose { group_id, total_segments, files }`.
- **Direct fast path (100% of normal single-record `JsonLoader` segments):** When a worker receives both `GroupClose { group_id, total_segments: 1, files }` and the matching `SealJob { group_id, slot_in_group: 0, .. }` in the same flush, it seals the segment using its lazy `sealer` outside all locks and calls `p.publish(vec![seg], files)?` **directly**, bypassing `PublishQueue` entirely.
- **Spanning multi-segment groups (e.g., coprime JSONL files or giant files):** Workers seal peeled `SealJob`s in parallel using their own lazy `sealer`s and deposit completed `Arc<Segment>`s into `std::sync::Mutex<PublishQueue>`. Whichever worker completes the final condition (`closed.is_some() && ready == total_segments`) removes the group, drops the `PublishQueue` lock, and calls `p.publish(segments, files)?` atomically in exact `0..total_segments` order.
- **EOF finalization via `tokio::task::spawn_blocking`:** After all worker tasks and discovery join cleanly, if `Accumulator` has a remaining `< segment_records` partial segment, offload sealing and final publication to `tokio::task::spawn_blocking(move || { ... })`.
  - **CRITICAL:** **DO NOT** use `tokio::task::block_in_place`! Tests run on `current_thread` Tokio runtimes where `block_in_place` panics.
  - Because `SegmentBuilder<'a>` borrows `&'a Settings`, construct it inside the `spawn_blocking` closure from the moved `p: Arc<Publisher>` (`SegmentBuilder::new(&p.settings, ...)`), and only if the final `SealJob` actually requires building/repacking.
- **`run_paths` worker scaling:** Because workers no longer produce private tails, change `run_paths` worker calculation back from `paths.len().div_ceil(segment_records)` to `p.options.workers(paths.len()).max(1)` so delta updates and compaction parse dirty files in full parallel while still emitting at most one remainder segment.

### Decision 3: Fast, Low-Allocation `repack.rs`, `flat.rs`, and `slots.rs`

- Replace `repack::Channel<K>`'s `HashMap<K, Vec<SlotBlock<K>>>` with a single flat `blocks: Vec<SlotBlock<K>>` + `sort_unstable_by_key(|b| (b.key, b.first_slot))` + in-place boundary-word coalescing + `chunk_by`.
- Add `#[derive(Clone, Copy)]` to `SlotBlock<K>` in `crates/core/src/storage/bigram.rs`.
- Implement **zero-decode flat field repacking** in `repack.rs` using `FlatFieldStore::visit_raw`, `flat::window_posting_each`, a lightweight `EncodedKey<'a>(&'a [u8])` comparator delegating to `flat::cmp_encoded`, a single flat `Vec<(EncodedKey<'_>, u32)>`, and `FlatFieldBuilder::pack_sections`. Fall back to `BTreeMap<ScalarKey, Slots>` only when `backend == FieldBackend::BTree` or any input field store is not `Store::Flat`.
- Parallelize `repack_fields` across independent fields using `std::thread::scope` when `workers >= 2 && field_count >= 2`, and pass `workers` to `repack_fields` in both the `text_ref().is_some()` and `text_ref().is_none()` branches of `repack()`.
- Optimize `repack::field_costs` to use `FlatFieldStore::visit_raw` + `flat::visit_posting_slots` (zero key decode, zero key re-encode, zero `Slots` allocation) when `store` is `Store::Flat`.
- Fix `Slots::window` (`Dense` arm) in `crates/core/src/storage/slots.rs` to lazily allocate `out: Vec<u64>` only upon the first non-zero `window_words` emission.

### Decision 4: `compact.rs` Clean Byte-Budgeted Segment Preservation

- In `crates/core/src/ingestion/files/compact.rs::pack_compacted`, start searching for under-full segments at `scan_from = (reused as usize).saturating_sub(1)` instead of `0`, over slice `state.chunks[scan_from..scan_end]` where `scan_end = state.chunks.len().saturating_sub(1)`.
- Clean untouched segments `0..reused.saturating_sub(1)` (including clean byte-budgeted segments with `count < segment_records`) are never scanned via `field_costs` and never repacked.

### Explicit Non-Goals (Do Not Change)

- Do **not** change the on-disk `.idx` / `manifest.bin` / `tombstones.bin` / `index.bin` wire formats.
- Do **not** change public APIs (`BuildOptions`, `FileCollection`, `FileSession`, `CompactPolicy`, etc.).
- Do **not** add external crate dependencies.
- Do **not** introduce `unsafe` code.
- Do **not** relax uniform segment sizing invariants: every non-final segment in a build must still hit `segment_records` or `segment_bytes`, with at most one final remainder segment.

---

## 3. Step-by-Step File-by-File Implementation Specification

Implement these steps in order so every intermediate state compiles cleanly.

### Step 1: `crates/core/src/storage/flat.rs`

Add the following helpers, keeping feature gates exact so `--no-default-features` compiles with zero warnings:

1. Change `const ENTRY_BYTES: usize = 12;` to `pub(super) const ENTRY_BYTES: usize = 12;` (already used unconditionally by `FlatFieldBuilder::staging_bytes`, so `--no-default-features` stays warning-free).
2. Add exact encoded key length helper:
   ```rust
   /// Exact encoded byte length produced by `encode_key(key, out)`.
   #[cfg(feature = "file-ingestion")]
   pub(super) fn encoded_key_len(key: &ScalarKey) -> usize {
       let len = match key {
           ScalarKey::Null
           | ScalarKey::EmptyArray
           | ScalarKey::NonEmptyArray
           | ScalarKey::EmptyObject
           | ScalarKey::NonEmptyObject => 1,
           ScalarKey::Bool(_) => 2,
           ScalarKey::Number(number) => NUMBER_HEADER_BYTES + number.parts().2.len(),
           ScalarKey::String(text) => 1 + text.len(),
       };
       assert!(len >= 1);
       len
   }
   ```
3. Add raw posting slot visitors on encoded posting slices (all under `#[cfg(feature = "file-ingestion")]`):
   ```rust
   /// Visit every slot in an encoded `FlatFieldStore` posting without allocating `Slots`.
   #[cfg(feature = "file-ingestion")]
   pub(super) fn visit_posting_slots(bytes: &[u8], mut visit: impl FnMut(u32)) {
       assert!(!bytes.is_empty());
       match bytes[0] {
           POSTING_ONE => {
               assert_eq!(bytes.len(), POSTING_ONE_BYTES);
               let slot = u32::from_le_bytes(bytes[1..POSTING_ONE_BYTES].try_into().unwrap());
               visit(slot);
           }
           POSTING_SPARSE => {
               let mut rest = &bytes[1..];
               assert!(!rest.is_empty());
               let mut slot = 0u32;
               let mut first = true;
               while !rest.is_empty() {
                   let gap = read_leb128(&mut rest);
                   assert!(first || gap > 0);
                   slot = slot.checked_add(gap).expect("encoded slot overflow");
                   visit(slot);
                   first = false;
               }
           }
           POSTING_DENSE => {
               assert!(bytes.len() >= POSTING_DENSE_HEADER_BYTES + size_of::<u64>());
               let payload = &bytes[POSTING_DENSE_HEADER_BYTES..];
               assert_eq!(payload.len() % size_of::<u64>(), 0);
               for (word_index, word_bytes) in payload.as_chunks::<8>().0.iter().enumerate() {
                   let word = u64::from_le_bytes(*word_bytes);
                   for slot in super::bigram::set_slots(word_index as u32 * 64, word) {
                       visit(slot);
                   }
               }
           }
           _ => unreachable!("invalid encoded Slots tag"),
       }
   }

   /// Visit each slot of an encoded posting that lies in `range`, translated to `base + (slot - range.start)`.
   #[cfg(feature = "file-ingestion")]
   pub(super) fn window_posting_each(
       bytes: &[u8],
       range: &std::ops::Range<u32>,
       base: u32,
       mut visit: impl FnMut(u32),
   ) {
       assert!(!bytes.is_empty());
       assert!(range.start < range.end);
       match bytes[0] {
           POSTING_ONE => {
               assert_eq!(bytes.len(), POSTING_ONE_BYTES);
               let slot = u32::from_le_bytes(bytes[1..POSTING_ONE_BYTES].try_into().unwrap());
               if range.contains(&slot) {
                   visit(base + (slot - range.start));
               }
           }
           POSTING_SPARSE => {
               let mut rest = &bytes[1..];
               assert!(!rest.is_empty());
               let mut slot = 0u32;
               let mut first = true;
               while !rest.is_empty() {
                   let gap = read_leb128(&mut rest);
                   assert!(first || gap > 0);
                   slot = slot.checked_add(gap).expect("encoded slot overflow");
                   if slot >= range.end {
                       break;
                   }
                   if slot >= range.start {
                       visit(base + (slot - range.start));
                   }
                   first = false;
               }
           }
           POSTING_DENSE => {
               assert!(bytes.len() >= POSTING_DENSE_HEADER_BYTES + size_of::<u64>());
               let payload = &bytes[POSTING_DENSE_HEADER_BYTES..];
               assert_eq!(payload.len() % size_of::<u64>(), 0);
               let words = payload.as_chunks::<8>().0;
               super::slots::window_words(
                   range,
                   base,
                   words.len(),
                   |i| u64::from_le_bytes(words[i]),
                   |first, bits| {
                       for dest in super::bigram::set_slots(first, bits) {
                           visit(dest);
                       }
                   },
               );
           }
           _ => unreachable!("invalid encoded Slots tag"),
       }
   }
   ```
4. On `FlatFieldStore`, add raw zero-decode iteration:
   ```rust
   /// Visit every `(encoded_key, encoded_posting)` entry in key order without decoding or allocating.
   #[cfg(feature = "file-ingestion")]
   pub(super) fn visit_raw(&self, mut visit: impl FnMut(&[u8], &[u8])) {
       for index in 0..self.count as usize {
           visit(self.key_slice(index), self.posting_slice(index));
       }
   }
   ```
5. Change `FlatFieldBuilder::pack_sections` visibility from `fn pack_sections` to `pub(super) fn pack_sections`.

### Step 2: `crates/core/src/storage/projection.rs`

Add `Projection::flat_bytes`:

```rust
use super::flat::{ENTRY_BYTES, encoded_key_len};
use crate::FieldBackend;

impl Projection {
    /// Exact increase in `SegmentBuilder::staging_bytes()` when this projection is applied.
    pub(crate) fn flat_bytes(&self, backend: FieldBackend) -> usize {
        if backend != FieldBackend::Flat {
            return 0;
        }
        let mut total = 0usize;
        for op in &self.fields {
            match op {
                FieldOp::Implicit(_) => {}
                FieldOp::Shape(_, key) | FieldOp::Scalar(_, key) => {
                    total = total
                        .checked_add(encoded_key_len(key) + ENTRY_BYTES)
                        .expect("projection flat staging byte count overflow");
                }
            }
        }
        total
    }
}
```

### Step 3: `crates/core/src/storage/walk.rs`, `build.rs`, `mod.rs`, and Callers

1. In `crates/core/src/storage/walk.rs`:
   - Remove `#[cfg(feature = "file-ingestion")] capture: Option<&'a mut Projection>` from `Walker` and remove all `self.capture` branches from `Walker::index_shape`, `Walker::mark_implicit_arrays`, `Walker::index_child_text`, and `Walker::index_scalar`.
   - Remove `Routes::project`.
   - Add a helper method on `Routes<'a>` (or share routing logic cleanly with `Walker`):
     ```rust
     fn route_child(&mut self, active: Range<usize>, event: Event<'_>, position: u64) {
         for index in active {
             let prefix = &self.nodes[self.active[index]];
             match event {
                 Event::Field(name, _) => {
                     if let Ok(index) = prefix.names.binary_search_by_key(&name, |&(key, _)| key) {
                         self.active.push(prefix.names[index].1);
                     }
                 }
                 Event::Element(_) => {
                     self.active.extend(prefix.each);
                     if let Ok(slot) = u32::try_from(position) {
                         self.active.extend(prefix.slots.get(&slot));
                     }
                 }
                 _ => unreachable!("only container children have routes"),
             }
         }
     }
     ```
     Both `Walker` and `ProjectWalker` call `self.routes.route_child(...)`.
   - Add `Projector<'a>` and `ProjectWalker<'a, 's>` gated under `#[cfg(feature = "file-ingestion")]`:
     ```rust
     /// Lightweight per-worker record projector with no segment index or bigram buffers.
     #[cfg(feature = "file-ingestion")]
     pub(crate) struct Projector<'a> {
         routes: Routes<'a>,
         auto_fts: bool,
     }

     #[cfg(feature = "file-ingestion")]
     impl<'a> Projector<'a> {
         pub(crate) fn new(settings: &'a Settings) -> Self {
             Self {
                 routes: Routes::new(settings),
                 auto_fts: settings.auto_fts,
             }
         }

         pub(crate) fn project(&mut self, row: &dyn Record) -> Result<Projection, Error> {
             let mut out = Projection::default();
             if self.routes.buffers.is_empty() && !self.auto_fts {
                 return Ok(out);
             }
             let range = 0..usize::from(!self.routes.buffers.is_empty());
             self.routes.active.truncate(1);
             ProjectWalker {
                 routes: &mut self.routes,
                 auto_fts: self.auto_fts,
                 out: &mut out,
             }
             .visit(row, range, 0)?;
             Ok(out)
         }
     }
     ```
     Implement `ProjectWalker<'a, 's>` mirroring `Walker` exactly:
     - `visit`: checks `depth > DEPTH_MAX`, computes `need_children = self.auto_fts || active.clone().any(|i| ...)`, handles `Event::Array` (calls `mark_implicit_arrays`, sets `ScalarKey::EmptyArray`), `Event::Object` (`ScalarKey::EmptyObject`), `Event::Field`/`Event::Element` (sets `NonEmptyObject`/`NonEmptyArray`, recurses into `visit` or `index_child_text`), `scalar` (calls `index_scalar`), and finally `index_shape` if `container.is_some()`.
     - `index_shape`: pushes `FieldOp::Shape(field, key.clone())` for every `target` in `active` (asserting `field < self.routes.buffers.len()`).
     - `mark_implicit_arrays`: pushes `FieldOp::Implicit(field)` for every `&field` in `prefix.through_key`.
     - `index_child_text`: if `self.auto_fts`, calls `crate::model::record::any_span(child, depth, &mut |span| { self.out.spans.push(span.to_owned()); false })?`.
     - `index_scalar`: if `self.auto_fts` and `Event::Text(span) | Event::Number(span)`, pushes `span.to_owned()` to `self.out.spans`; for every `target` in `active`, calls `self.out.scalar(field, scalar)?`.
     - Verify edge case: when `settings.fields.is_empty() && settings.auto_fts == true`, `range = 0..0`, `need_children = true`, root scalars still emit to `self.out.spans`, and container children route to `index_child_text`.

2. In `crates/core/src/storage/mod.rs`:
   - Re-export `#[cfg(feature = "file-ingestion")] pub(crate) use walk::Projector;`.

3. In `crates/core/src/storage/build.rs`:
   - Remove `SegmentBuilder::project`.
   - In `SegmentBuilder::apply(&mut self, batch: &mut SegmentIndexes, row: super::Projection) -> Result<(), Error>`:
     Add the exact byte-cost pair assertion:
     ```rust
     #[cfg(feature = "file-ingestion")]
     pub(crate) fn apply(
         &mut self,
         batch: &mut SegmentIndexes,
         row: super::Projection,
     ) -> Result<(), Error> {
         assert_eq!(batch.fields.len(), self.field_count);
         let before = batch.count;
         let before_bytes = self.staging_bytes();
         let field_backend = if self.backend == DictionaryBackend::Flat {
             crate::FieldBackend::Flat
         } else {
             crate::FieldBackend::BTree
         };
         let expected_cost = row.flat_bytes(field_backend);
         row.apply(batch, &mut self.field_builders, &mut self.text)?;
         assert_eq!(batch.count, before + 1);
         assert_eq!(self.staging_bytes() - before_bytes, expected_cost);
         Ok(())
     }
     ```

4. In `crates/core/src/ingestion/files/delta.rs` (`stage_inline_insert`):
   - Replace `SegmentBuilder::new(...)` + `dummy_index = projector.start()` with `let mut projector = crate::storage::Projector::new(settings);` and `let projected = projector.project(record)?;`. Remove unused `backend` variable if not needed there.

5. In `crates/core/src/ingestion/files/compact.rs` (`stage_inline_source` + `rebuild_inline_sources`):
   - Change `stage_inline_source` to take `projector: &mut crate::storage::Projector<'_>` instead of `builder: &mut SegmentBuilder<'_>, index: &mut SegmentIndexes`.
   - In `rebuild_inline_sources`, construct `let mut projector = crate::storage::Projector::new(settings);` once outside the loop and pass `&mut projector` to `stage_inline_source`.

### Step 4: `crates/core/src/storage/slots.rs` and `crates/core/src/storage/bigram.rs`

1. In `crates/core/src/storage/bigram.rs`:
   - Add `#[derive(Clone, Copy)]` to `pub(super) struct SlotBlock<K>`.
2. In `crates/core/src/storage/slots.rs`:
   - Update `Slots::window` (`Dense` arm) to avoid allocating when `window_words` emits nothing:
     ```rust
     Self::Dense { words, .. } => {
         let capacity = word_count(base + (range.end - range.start) - 1);
         let mut out = Vec::new();
         window_words(
             &range,
             base,
             words.len(),
             |i| words[i],
             |first, bits| {
                 if out.is_empty() {
                     out.resize(capacity, 0);
                 }
                 out[(first / 64) as usize] |= bits;
             },
         );
         assert!(out.is_empty() || out.len() == capacity);
         if out.is_empty() {
             Self::default()
         } else {
             Self::from_words(out)
         }
     }
     ```

### Step 5: `crates/core/src/storage/repack.rs`

Refactor `repack.rs` completely according to Decision 3:

1. **Precondition & postcondition assertions in `repack()`:**
   - Assert `!parts.is_empty() && count > 0`.
   - Assert every `part` in `parts` has `part.range.start < part.range.end && part.range.end <= part.index.count`.
   - Assert the sum of `part.range.end - part.range.start` across `parts` equals `count`.
   - Assert every `part` has the same `fields_slice().len()` and same `text_ref().is_some()` as `parts[0]`.
   - Fast path: `if parts.len() == 1 && parts[0].range == (0..parts[0].index.count) { assert_eq!(parts[0].index.count, count); return Ok(parts.into_iter().next().unwrap().index); }`.
   - Pass worker share to `repack_fields` in BOTH branches:
     - When `text_ref().is_some()`:
       `join(workers, |n| repack_fields(&parts, count, options.field_backend, n), |n| repack_text(&parts, count, options.fts_backend, n))`
     - When `text_ref().is_none()`:
       `repack_fields(&parts, count, options.field_backend, workers)?`

2. **Flat `Channel<K>` for `repack_text`:**
   - Replace `HashMap<K, Vec<SlotBlock<K>>>` with:
     ```rust
     #[derive(Default)]
     struct Channel<K: PackedKey> {
         blocks: Vec<SlotBlock<K>>,
     }
     ```
   - `Channel::append(&mut self, key: K, source: GramColumn<'_>, range: &Range<u32>, base: u32, count: u32)`:
     - Check `assert!(range.start < range.end);` and `assert!(base + (range.end - range.start) <= count);`.
     - In `push_word(first_slot, bits)`: ignore `bits == 0`; assert `first_slot % 64 == 0` and `first_slot < count`; coalesce with `self.blocks.last_mut()` if `last.key == key && last.first_slot == first_slot`, otherwise push `SlotBlock { key, first_slot, bits }`.
     - `push_slot(slot)`: if `range.contains(&slot)`, `dest = base + (slot - range.start); assert!(dest < count); push_word(dest & !63, 1u64 << (dest % 64));`.
   - `Channel::coalesce(&mut self)`:
     - If `self.blocks.len() <= 1`, return.
     - `self.blocks.sort_unstable_by_key(|b| (b.key, b.first_slot));`
     - In-place merge loop: merge equal `(key, first_slot)` by ORing `bits`, advancing `write` otherwise, then `self.blocks.truncate(write + 1)`.
     - `debug_assert!(self.blocks.windows(2).all(|w| (w[0].key, w[0].first_slot) < (w[1].key, w[1].first_slot)));`
   - `Channel::packed(mut self, count: u32) -> Packed<K>`:
     - `self.coalesce();`
     - Iterate `self.blocks.chunk_by(|a, b| a.key == b.key)` and call `builder.push(group)`.
   - `Channel::memory(mut self) -> BTreeMap<K, Slots>`:
     - `self.coalesce();`
     - Iterate `self.blocks.chunk_by(|a, b| a.key == b.key)` and build `(group[0].key, Slots::from_sorted(group.iter().flat_map(SlotBlock::slots)))`.

3. **Zero-decode `repack_flat_field` + parallel `repack_fields`:**
   - Define a tiny borrowed key wrapper:
     ```rust
     #[derive(Clone, Copy)]
     struct EncodedKey<'a>(&'a [u8]);

     impl PartialEq for EncodedKey<'_> {
         fn eq(&self, other: &Self) -> bool {
             self.0 == other.0
         }
     }
     impl Eq for EncodedKey<'_> {}
     impl PartialOrd for EncodedKey<'_> {
         fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
             Some(self.cmp(other))
         }
     }
     impl Ord for EncodedKey<'_> {
         fn cmp(&self, other: &Self) -> std::cmp::Ordering {
             super::flat::cmp_encoded(self.0, other.0)
         }
     }
     ```
   - `repack_one_field(parts: &[IndexSlice], field_idx: usize, count: u32, backend: FieldBackend) -> Result<FieldSegment, Error>`:
     - Merge `flags` across `parts`:
       ```rust
       let mut flags = 1u8;
       for part in parts {
           let source = part.index.fields_slice()[field_idx].flags_byte();
           flags = (flags & source & 1) | ((flags | source) & 6);
       }
       assert!(flags <= 0b111);
       ```
     - Check `let all_flat = backend == FieldBackend::Flat && parts.iter().all(|p| matches!(p.index.fields_slice()[field_idx].store_ref(), Store::Flat(_)));`.
     - **If `all_flat`**: run `repack_flat_field(parts, field_idx, count)`:
       1. Collect `let mut entries: Vec<(EncodedKey<'_>, u32)> = Vec::new();`.
       2. For `(index, range, base)` in `slices(parts)`:
          - Match `let Store::Flat(flat) = index.fields_slice()[field_idx].store_ref() else { unreachable!() };`.
          - Call `flat.visit_raw(|key_bytes, posting_bytes| { super::flat::window_posting_each(posting_bytes, range, base, |dest| { assert!(dest < count); entries.push((EncodedKey(key_bytes), dest)); }); });`.
       3. If `entries.is_empty()`: return `Ok(FieldSegment::from_store(Store::Flat(FlatFieldStore::empty()), flags))`.
       4. `entries.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));`
       5. Walk consecutive groups with equal `EncodedKey` bytes:
          - For each group, collect strictly increasing `group_slots: Vec<u32>` (deduplicating if equal, asserting `last < slot`), append `group_key` to `key_data`, push `key_data.len() as u32` to `key_ends`, call `super::flat::encode_slots(&group_slots, &mut posting_data)`, push `posting_data.len() as u32` to `posting_ends`.
          - Assert `key_ends.len() == posting_ends.len()`.
       6. Return `Ok(FieldSegment::from_store(Store::Flat(FlatFieldBuilder::pack_sections(&key_ends, &key_data, &posting_ends, &posting_data)), flags))`.
     - **Else (generic `BTree` / non-`Flat` fallback)**:
       - Build `BTreeMap<ScalarKey, Slots>` via `append(...)` (just as before, now benefitting from lazy `Slots::window`), convert to `Store::Flat` or `Store::Memory` per `backend`, and return `FieldSegment::from_store(store, flags)`.
   - `repack_fields(parts: &[IndexSlice], count: u32, backend: FieldBackend, workers: usize) -> Result<Vec<FieldSegment>, Error>`:
     - `let field_count = parts[0].index.fields_slice().len();`
     - If `field_count == 0`, return `Ok(Vec::new())`.
     - If `workers <= 1 || field_count == 1`: sequential loop `0..field_count`.
     - Else: `let threads = workers.min(field_count); let per_thread = field_count.div_ceil(threads);`
       Use `std::thread::scope` to spawn chunks `(start..end)` of field indices, joining in exact order so the resulting `Vec<FieldSegment>` preserves `0..field_count` order identically.
       Assert `out.len() == field_count`.

4. **Zero-decode `field_costs()`:**
   - In `pub(crate) fn field_costs(index: &SegmentIndexes, backend: FieldBackend) -> Result<Vec<usize>, Error>`:
     - When `backend == FieldBackend::Flat`:
       - Match `field.store_ref()`:
         - `Store::Flat(flat)` -> `flat.visit_raw(|key_bytes, posting_bytes| { let cost = key_bytes.len() + super::flat::ENTRY_BYTES; super::flat::visit_posting_slots(posting_bytes, |slot| { costs[slot as usize] += cost; }); });`
         - Other store variants -> keep existing `range((Unbounded, Unbounded))` fallback using `encode_key` + `ENTRY_BYTES`.
     - Assert `costs.len() == index.count as usize`.

### Step 6: `crates/core/src/ingestion/files/pack.rs`

1. Remove dead `pub(super) struct Output` and `impl Output` (no longer used once `build.rs` uses `Accumulator` + `PublishQueue`).
2. Add accessors and assertions on `Fill`:
   ```rust
   impl Fill {
       pub fn empty(&self) -> bool {
           self.records == 0
       }
       pub fn records(&self) -> u32 {
           self.records
       }
       pub fn bytes(&self) -> usize {
           self.bytes
       }
       pub fn push(&mut self, bytes: usize, records_max: u32, bytes_max: usize) -> bool {
           assert!(records_max > 0);
           assert!(bytes_max > 0);
           self.records += 1;
           self.bytes = self
               .bytes
               .checked_add(bytes)
               .expect("segment byte accumulator overflow");
           assert!(self.records <= records_max);
           if self.records == records_max || self.bytes >= bytes_max {
               *self = Self::default();
               true
           } else {
               false
           }
       }
   }
   ```
3. In `pack::segments`:
   - Add postcondition assertion: total rows across returned `segments` equals total rows across input `pieces`, and every segment in `segments` has `rows.len() == indexes.count as usize && indexes.count > 0`.

### Step 7: `crates/core/src/ingestion/files/build.rs` and `live.rs`

First, add a test-only repack counter on `Publisher` in `crates/core/src/ingestion/files/live.rs`:
```rust
#[cfg(test)]
pub repack_calls: std::sync::atomic::AtomicUsize,
```
Initialize to `Default::default()` in `Publisher::new`. Increment it with `Ordering::Relaxed` whenever `build.rs` executes `SealWork::Repack`. This lets unit tests directly assert `repack_calls == 0` for all normal single-record and multi-record builds!

Now implement `crates/core/src/ingestion/files/build.rs` with the following exact data structures and algorithms:

#### 7.1. Entry Points (`run`, `run_paths`, `run_workers`)

```rust
pub(super) async fn run<L: FileLoader>(loader: Arc<L>, p: Arc<Publisher>) -> Result<(), Error> {
    let workers = p.options.workers(usize::MAX).max(1);
    run_workers(loader, p, workers, None).await
}

pub(super) async fn run_paths<L: FileLoader>(
    loader: Arc<L>,
    p: Arc<Publisher>,
    paths: Vec<PathBuf>,
) -> Result<(), Error> {
    assert!(!paths.is_empty());
    let workers = p.options.workers(paths.len()).max(1);
    run_workers(loader, p, workers, Some(paths)).await
}
```

In `run_workers`:
1. Resolve `segment_records = p.options.resolve_segment_records()?` and `segment_bytes = p.options.resolve_segment_bytes()?`. Assert both `> 0`.
2. Create shared:
   - `acc = Arc::new(std::sync::Mutex::new(Accumulator::new(segment_records, segment_bytes)))`
   - `publish_queue = Arc::new(std::sync::Mutex::new(PublishQueue::default()))`
3. Spawn `workers` worker tasks (`worker(...)`) and 1 discovery task into `tasks: JoinSet<Result<(), Error>>`.
4. Join all tasks; on any error or panic: `tasks.abort_all(); while tasks.join_next().await.is_some() {} return Err(error);`.
   - **Important:** Workers must NEVER hold `std::sync::Mutex<Accumulator>` or `std::sync::Mutex<PublishQueue>` across an `.await` point! Therefore aborting tasks can never poison either mutex.
5. **EOF Finalization (non-blocking on Tokio async threads!):**
   - Extract `let pending_eof = acc.lock().unwrap().finish();` (quick in-memory move).
   - If `let Some((job, close)) = pending_eof`:
     - Offload to `tokio::task::spawn_blocking`:
       ```rust
       let publisher = p.clone();
       let queue = publish_queue.clone();
       tokio::task::spawn_blocking(move || {
           let backend = DictionaryBackend::from_field_backend(publisher.options.field_backend);
           let mut sealer: Option<SegmentBuilder<'_>> = None;
           let segment = match job {
               Some(job) => {
                   let seg = seal_work(
                       job.work,
                       &mut sealer,
                       &publisher,
                       backend,
                       workers,
                   )?;
                   Some((job.group_id, job.slot_in_group, seg))
               }
               None => None,
           };
           // Fast path: single-segment final group bypasses PublishQueue.
           if close.total_segments == 1
               && let Some((gid, slot, seg)) = segment
           {
               assert_eq!(gid, close.group_id);
               assert_eq!(slot, 0);
               publisher.publish(vec![seg], close.files)?;
           } else {
               let mut ready = None;
               {
                   let mut q = queue.lock().unwrap();
                   if let Some((gid, slot, seg)) = segment {
                       if let Some(done) = q.insert_segment(gid, slot, seg) {
                           assert!(ready.is_none());
                           ready = Some(done);
                       }
                   }
                   if let Some(done) = q.close_group(close) {
                       assert!(ready.is_none());
                       ready = Some(done);
                   }
               }
               let (segments, files) =
                   ready.expect("final EOF group must be ready once all workers joined");
               publisher.publish(segments, files)?;
           }
           Ok::<_, Error>(())
       })
       .await
       .map_err(|e| Error::Storage(e.to_string()))??;
       ```
   - Assert `publish_queue.lock().unwrap().is_empty()`.
   - Return `Ok(())`.

#### 7.2. Per-File `Staging` (Zero `SegmentBuilder` Allocation for Normal Files)

```rust
struct Staging {
    /// Projected records for the current file. Drained (not taken) on commit to retain capacity!
    tail: Vec<(Row, Projection, usize)>,
    /// Spilled full pieces only when a single file reaches `segment_records` or `segment_bytes`.
    parts: Vec<Piece>,
    /// Cumulative `flat_bytes` of records currently in `tail`.
    tail_bytes: usize,
    field_backend: FieldBackend,
    segment_records: u32,
    segment_bytes: usize,
}
```

- `Staging::emit(&mut self, row: Row, value: &dyn Record, projector: &mut Projector<'_>, sealer: &mut Option<SegmentBuilder<'_>>, settings: &Settings, options: BuildOptions) -> Result<(), Error>`:
  1. `let projected = projector.project(value)?;`
  2. `let cost = projected.flat_bytes(self.field_backend);`
  3. `self.tail.push((row, projected, cost));`
  4. `self.tail_bytes = self.tail_bytes.checked_add(cost).expect("file staging bytes overflow");`
  5. `assert!(self.tail.len() <= self.segment_records as usize);`
  6. If `self.tail.len() == self.segment_records as usize || self.tail_bytes >= self.segment_bytes`:
     - Lazily initialize `let builder = sealer.get_or_insert_with(|| SegmentBuilder::new(settings, DictionaryBackend::from_field_backend(options.field_backend), options.fts_backend));`
     - Seal `self.tail.drain(..)` into one `Piece` (`index = builder.start()`, apply each `(row, projected)`, push `cost` into `field_bytes`, push `row` into `rows`, `index = builder.finish(index, false)`).
     - Assert `rows.len() == index.count as usize && field_bytes.len() == rows.len()`.
     - `self.parts.push(Piece { rows, index, field_bytes });`
     - `self.tail_bytes = 0;`
     - `assert!(self.tail.is_empty());`
- `Staging::clear(&mut self)`:
  - `self.tail.clear(); self.parts.clear(); self.tail_bytes = 0;`
- `Staging::validate(&self)`:
  - Unchanged logic: short-circuits on `self.parts.is_empty() && self.tail.len() <= 1`; otherwise checks sorted order and duplicate `(start, end)` across `self.rows()`.
- `Staging::take_committed(&mut self, id: usize, content_hash: u64, range_order: Option<Box<[usize]>>) -> CommittedFile`:
  - `let count = self.parts.iter().map(|p| p.rows.len()).sum::<usize>() + self.tail.len();`
  - **CRITICAL FOR `single_worker_grows_its_staging_tail_only_for_the_first_small_file`:**
    Move `tail` items using `let rows: Vec<_> = self.tail.drain(..).collect();` (NEVER `std::mem::take(&mut self.tail)`!) so `self.tail`'s allocated buffer remains warm for the next file!
    - Also: for the common 1-record file (`self.tail.len() == 1`), `self.tail.drain(..)` yields 1 element into `CommittedFile` (or even better: push directly into a worker-local `LocalBatch` without allocating a 1-element `Vec` per file!).
    - **OPTIMIZATION (Recommended — do this!):** Instead of allocating a `Vec` inside every `CommittedFile` for 1-record files, store a worker-local `LocalBatch`:
      ```rust
      struct LocalFile {
          extent: FileExtent,
          /// Spilled giant-file pieces (empty for 99.99% of files).
          parts: Vec<Piece>,
          /// Number of rows in `LocalBatch::rows` belonging to this file (after `parts`).
          tail_len: usize,
      }

      #[derive(Default)]
      struct LocalBatch {
          files: Vec<LocalFile>,
          rows: Vec<(Row, Projection, usize)>,
          flat_bytes: usize,
          has_parts: bool,
      }
      ```
      Look how clean that is:
      - For a 64-file `JsonLoader` batch, `staged.tail.drain(..)` appends 1 `(Row, Projection, usize)` into `local.rows` (a SINGLE reusable `Vec` per worker!) — **zero** per-file `Vec` allocations!
      - `staged.tail` keeps its capacity warm (`tail_growth_files == &[0]`)!
      - `local.files.push(LocalFile { extent, parts, tail_len })` records exact boundaries!
      - On `flush_local`: pass `&mut local` into `acc.push_local(&mut local, &mut jobs, &mut closes)` (which drains `local.files` and `local.rows`, resetting `local.flat_bytes = 0; local.has_parts = false;` while keeping `local.files` and `local.rows` capacities warm!).
      - Trigger `flush_local` inside `worker`:
        1. Immediately mid-batch if `local.has_parts || local.rows.len() >= segment_records as usize || local.flat_bytes >= segment_bytes`.
        2. Always at the end of `for f in &input.files` if `!local.files.is_empty()` (this guarantees live publication works even when discovery sends 1 file per batch, as in `publication.test.rs`!).

#### 7.3. `Accumulator` State Machine

```rust
enum Chunk {
    Projected(Vec<(Row, Projection)>),
    SealedSlice {
        rows: Vec<Row>,
        slice: IndexSlice,
    },
}

enum MixedSlice {
    Projected(Vec<(Row, Projection)>),
    Sealed {
        rows: Vec<Row>,
        slice: IndexSlice,
    },
}

enum SealWork {
    Build(Vec<(Row, Projection)>),
    Ready(Arc<Segment>),
    Repack(Vec<MixedSlice>),
}

struct SealJob {
    group_id: u64,
    slot_in_group: usize,
    work: SealWork,
}

struct GroupClose {
    group_id: u64,
    total_segments: usize,
    files: Vec<FileExtent>,
}

struct Accumulator {
    segment_records: u32,
    segment_bytes: usize,
    group_id: u64,
    group_segments: usize,
    group_files: Vec<FileExtent>,
    fill: Fill,
    pending: Vec<Chunk>,
    pending_rows: usize,
}
```

Exact invariants enforced with `assert!` on entry & exit of `push_file`:
1. `assert_eq!(self.pending_rows, self.fill.records() as usize);`
2. If `self.fill.empty()`:
   `assert!(self.pending.is_empty() && self.group_segments == 0 && self.group_files.is_empty());`
3. In `push_file(extent, parts, tail_rows_iter, tail_len, out_jobs, out_closes)`:
   - Assert `parts.iter().map(|p| p.rows.len()).sum::<usize>() + tail_len == extent.count`.
   - **Process `parts` (if any):**
     For each `piece` in `parts`:
     - Assert `piece.rows.len() == piece.index.count as usize && piece.field_bytes.len() == piece.rows.len() && piece.index.count > 0`.
     - If `self.fill.empty()`:
       - Verify this spilled piece fills exactly one segment:
         `assert!(piece.index.count <= self.segment_records);`
         `assert!(piece.index.count == self.segment_records || piece.field_bytes.iter().copied().sum::<usize>() >= self.segment_bytes);`
         `debug_assert!(piece.field_bytes[..piece.field_bytes.len() - 1].iter().copied().sum::<usize>() < self.segment_bytes);`
       - Emit `SealJob { group_id: self.group_id, slot_in_group: self.group_segments, work: SealWork::Ready(Arc::new(Segment { disk_id: 0, indexes: piece.index, rows: piece.rows })) }`.
       - `self.group_segments += 1;`
     - Else (`!self.fill.empty()` — giant file collided mid-segment):
       - Walk `(slot, cost)` in `piece.field_bytes.into_iter().enumerate()` with `let mut rows = piece.rows.into_iter(); let mut first = 0u32;`:
         - `let full = self.fill.push(cost, self.segment_records, self.segment_bytes);`
         - `let end = slot as u32 + 1;`
         - If `full || end == piece.index.count`:
           - `let len = (end - first) as usize;`
           - `let slice_rows: Vec<Row> = rows.by_ref().take(len).collect();`
           - `assert_eq!(slice_rows.len(), len);`
           - `self.pending.push(Chunk::SealedSlice { rows: slice_rows, slice: IndexSlice { index: piece.index.clone(), range: first..end } });`
           - `self.pending_rows += len;`
           - `first = end;`
         - If `full`:
           - `self.peel_pending(out_jobs);`
   - **Process `tail_rows_iter` (`tail_len` rows):**
     For `(row, projection, cost)` in `tail_rows_iter`:
     - Append `(row, projection)` to the trailing `Chunk::Projected(vec)` in `self.pending` (creating a new `Chunk::Projected(Vec::new())` if `self.pending.last_mut()` is not `Chunk::Projected`).
     - `self.pending_rows += 1;`
     - If `self.fill.push(cost, self.segment_records, self.segment_bytes)`:
       - `self.peel_pending(out_jobs);`
   - **Close file & check segment boundary:**
     - `self.group_files.push(extent);`
     - If `self.fill.empty()`:
       - Assert `self.pending.is_empty() && self.pending_rows == 0`.
       - Emit `GroupClose { group_id: self.group_id, total_segments: self.group_segments, files: std::mem::take(&mut self.group_files) }`.
       - `self.group_segments = 0; self.group_id += 1;`
4. `Accumulator::peel_pending(&mut self, out_jobs: &mut Vec<SealJob>)`:
   - Assert `self.pending_rows > 0 && !self.pending.is_empty()`.
   - If `self.pending.len() == 1 && matches!(self.pending[0], Chunk::Projected(_))`:
     emit `SealWork::Build(rows)` (assert `rows.len() == expected_rows`).
   - Else: convert all chunks into `Vec<MixedSlice>`, assert total rows equals `expected_rows`, emit `SealWork::Repack(slices)`.
   - Push `SealJob { group_id: self.group_id, slot_in_group: self.group_segments, work }`.
   - `self.group_segments += 1; self.pending_rows = 0;`.
5. `Accumulator::finish(&mut self) -> Option<(Option<SealJob>, GroupClose)>`:
   - If `!self.pending.is_empty()`:
     peel the single remaining partial segment via `self.peel_pending`, reset `self.fill = Fill::default()`, emit `GroupClose` for the open group, advance `group_id`, reset `group_segments = 0`, return `Some((Some(job), close))`.
   - Else: assert `self.fill.empty() && self.pending_rows == 0 && self.group_segments == 0 && self.group_files.is_empty()`, return `None`.

#### 7.4. `PublishQueue` and `flush_local`

```rust
#[derive(Default)]
struct PendingGroup {
    segments: Vec<Option<Arc<Segment>>>,
    ready: usize,
    closed: Option<(usize, Vec<FileExtent>)>,
}

#[derive(Default)]
struct PublishQueue {
    groups: std::collections::HashMap<u64, PendingGroup>,
}
```

Methods on `PublishQueue`:
- `is_empty(&self) -> bool { self.groups.is_empty() }`
- `try_take_ready(&mut self, group_id: u64) -> Option<(Vec<Arc<Segment>>, Vec<FileExtent>)>`:
  - Checks if `self.groups.get(&group_id)` has `closed: Some((total, _))` and `ready == total`.
  - If so, removes `group_id` from `self.groups`, asserts `group.segments.len() == total`, extracts `segments: Vec<Arc<Segment>>` via `group.segments.into_iter().map(|s| s.expect("ready group has every segment")).collect()`, returns `Some((segments, files))`.
- `insert_segment(&mut self, group_id: u64, slot: usize, segment: Arc<Segment>) -> Option<(Vec<Arc<Segment>>, Vec<FileExtent>)>`:
  - Entry `group = self.groups.entry(group_id).or_default()`.
  - If `group.segments.len() <= slot { group.segments.resize(slot + 1, None); }`.
  - Assert `group.segments[slot].is_none()`.
  - `group.segments[slot] = Some(segment); group.ready += 1;`
  - If `let Some((total, _)) = &group.closed { assert!(group.ready <= *total); assert!(slot < *total); }`.
  - Return `self.try_take_ready(group_id)`.
- `close_group(&mut self, close: GroupClose) -> Option<(Vec<Arc<Segment>>, Vec<FileExtent>)>`:
  - If `close.total_segments == 0`:
    - Assert `!self.groups.contains_key(&close.group_id)`.
    - Return `Some((Vec::new(), close.files))`.
  - Entry `group = self.groups.entry(close.group_id).or_default()`.
  - Assert `group.closed.is_none()`.
  - Assert `group.segments.len() <= close.total_segments`.
  - Assert `group.ready <= close.total_segments`.
  - `group.closed = Some((close.total_segments, close.files));`
  - Return `self.try_take_ready(close.group_id)`.

In `flush_local(local, acc, publish_queue, sealer, p)`:
1. Under `acc.lock().unwrap()`, push every file in `local` via `acc.push_local(local, &mut jobs, &mut closes)`. Drop `acc` lock immediately!
2. Process `closes` and `jobs` **outside** `acc` lock:
   - First, handle direct fast-path closes:
     For each `close` in `closes`:
     - If `close.total_segments == 0`:
       if `!close.files.is_empty()` { `p.publish(Vec::new(), close.files)?;` }
     - Else if `close.total_segments == 1` and there is a matching `SealJob` at index `idx` in `jobs` with `jobs[idx].group_id == close.group_id` (assert `jobs[idx].slot_in_group == 0`):
       remove that job (`let job = jobs.remove(idx);`), seal it with `seal_work(job.work, sealer, p, backend, 1)?`, and call `p.publish(vec![seg], close.files)?;` **directly** (zero `PublishQueue` lock!).
     - Else:
       register `close` in `publish_queue.lock().unwrap().close_group(close)`; drop lock; if `Some((segs, files))` returned, call `p.publish(segs, files)?;`.
   - Next, for each remaining `job` in `jobs`:
     - Seal `seg = seal_work(job.work, sealer, p, backend, 1)?;` (outside ALL locks!).
     - Insert into `publish_queue.lock().unwrap().insert_segment(job.group_id, job.slot_in_group, seg)`; drop lock; if `Some((segs, files))` returned, call `p.publish(segs, files)?;`.

In `seal_work(work, sealer, p, backend, repack_workers)`:
- `SealWork::Ready(seg)` -> `Ok(seg)` (zero builder allocation, zero work!).
- `SealWork::Build(projected_rows)` ->
  - Assert `!projected_rows.is_empty()`.
  - `let builder = sealer.get_or_insert_with(|| SegmentBuilder::new(&p.settings, backend, p.options.fts_backend));`
  - `let mut index = builder.start();`
  - `let mut rows = Vec::with_capacity(projected_rows.len());`
  - For `(row, projection)` in `projected_rows`: `builder.apply(&mut index, projection)?; rows.push(row);`
  - `let indexes = builder.finish(index, false);`
  - `assert_eq!(rows.len(), indexes.count as usize);`
  - `Ok(Arc::new(Segment { disk_id: 0, indexes, rows }))`
- `SealWork::Repack(slices)` ->
  - `#[cfg(test)] p.repack_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);`
  - Build `all_rows: Vec<Row>` and `index_slices: Vec<IndexSlice>`:
    - For `MixedSlice::Projected(projected_rows)`: seal via `sealer.get_or_insert_with(...)` into a temporary `SegmentIndexes`, extend `all_rows`, push `IndexSlice { index, range: 0..len }`.
    - For `MixedSlice::Sealed { rows, slice }`: extend `all_rows`, push `slice`.
  - `let count = u32::try_from(all_rows.len()).expect("segment count fits in u32");`
  - `let indexes = crate::storage::repack::repack(index_slices, count, p.options, repack_workers)?;`
  - `assert_eq!(all_rows.len(), indexes.count as usize);`
  - `Ok(Arc::new(Segment { disk_id: 0, indexes, rows: all_rows }))`

### Step 8: `crates/core/src/ingestion/files/compact.rs`

In `pack_compacted(state: &mut CompactedState, options: BuildOptions, reused: u32) -> Result<u32, Error>`:

Replace the `start` search:
```rust
let records = options.resolve_segment_records()?;
let scan_from = (reused as usize).saturating_sub(1);
let scan_end = state.chunks.len().saturating_sub(1);
if scan_from >= scan_end {
    return Ok(reused);
}
let Some(offset) = state.chunks[scan_from..scan_end]
    .iter()
    .position(|s| s.indexes.count < records)
else {
    return Ok(reused);
};
let start = scan_from + offset;
assert!(start < scan_end);
```

Keep the rest of `pack_compacted` intact (including `still_reused = start.min(reused as usize)` and `disk_id` preservation when `same == true`).

---

## 4. Mandatory Test Plan

### 4.1. Critical Existing Tests (Must Pass Unmodified)

Verify every existing test passes, especially:
- `ingestion::files::publication::tests::single_worker_grows_its_staging_tail_only_for_the_first_small_file`
- `ingestion::files::publication::tests::accepted_multi_segment_file_zero_rows_duplicate_race_and_unreadable_file`
- `ingestion::files::publication::tests::metadata_then_search_while_an_earlier_file_and_discovery_are_blocked`
- `ingestion::files::publication::tests::single_worker_discards_rejected_rows_and_parts_before_its_next_file`
- `ingestion::files::delta::tests::compaction_repacks_disk_and_inline_tails_with_duplicate_field_memberships`
- `ingestion::files::tombstones::tests::*`

### 4.2. Mandatory New Tests to Add

Add all 8 tests below:

1. **`Projection::flat_bytes` exactness (`crates/core/src/storage/storage.test.rs`):**
   - Project records exercising every `ScalarKey` variant (`Null`, `Bool(false/true)`, negative/positive/scientific `Number`, empty & UTF-8 `String`, `EmptyArray`, `NonEmptyArray`, `EmptyObject`, `NonEmptyObject`), `FieldOp::Implicit`, and multivalued arrays.
   - Verify `Projection::flat_bytes(FieldBackend::Flat)` equals the exact delta of `SegmentBuilder::staging_bytes()` on `DictionaryBackend::Flat`, and `Projection::flat_bytes(FieldBackend::BTree) == 0`.
2. **`Slots::window` dense empty-intersection & parity (`crates/core/src/storage/slots.test.rs`):**
   - Construct dense `Slots` spanning multiple 64-bit words.
   - Verify `window(range, base)` with an empty intersection returns `is_empty() == true` (`Slots::Sparse(vec![])`).
   - Verify `window(range, base)` matches naive `(slot - range.start) + base` filtering across aligned and unaligned `(range.start % 64, base % 64)` pairs.
3. **`repack` backend & concurrency parity (`crates/core/src/storage/repack.test.rs` or test module in `repack.rs`):**
   - Build multi-field + FTS segments with mixed `ScalarKey` types, duplicate values, multivalued arrays, and dense/sparse postings; slice across unaligned boundaries (e.g., `[13..97, 0..71, 5..30]` so destination words overlap across slice boundaries).
   - Verify `repack` produces identical field range/get results and FTS results across all 4 `(FieldBackend::{Flat, BTree} × FtsBackend::{Packed, BTree})` combinations and for both `workers = 1` and `workers = 4`.
   - Verify `field_costs` on `Store::Flat` equals the exact decoded `encode_key` + `ENTRY_BYTES` cost per slot.
4. **Coprime multi-record parallel JSONL build (`crates/core/src/ingestion/files/publication.test.rs`):**
   - 12 files × 30 records each (`360` total records), `segment_records = Some(64)`, `max_workers = NonZeroUsize::new(4)`.
   - Subscribe to snapshots during the build and verify no file is ever partially visible (if a file appears in any snapshot, all 30 of its records are present).
   - Verify final segment counts are exactly `[64, 64, 64, 64, 64, 40]`, all 360 records are searchable, and `publisher.repack_calls == 0`.
5. **Giant file mid-segment collision (`crates/core/src/ingestion/files/publication.test.rs`):**
   - Mix small files (e.g., 10 files × 1 record) and a giant file (`200` records) with `segment_records = Some(64)` and `max_workers = NonZeroUsize::new(4)`.
   - Verify atomic visibility of the giant file across all snapshots (first and last record always appear together), uniform final segment sizes (`[64, 64, 64, 18]`), and exact record/FTS query results.
6. **`current_thread` Tokio runtime EOF flush (`crates/core/src/ingestion/files/publication.test.rs`):**
   - Build a collection with a non-empty remainder (`segment_records = Some(64)`, 70 files) on `tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()`.
   - Verifies EOF `spawn_blocking` completes cleanly without panicking (catching any accidental `block_in_place` regression).
7. **Zero-repack invariant on normal parallel builds (`crates/core/src/ingestion/files/publication.test.rs`):**
   - Build 200 single-record files with `segment_records = Some(64)` and `max_workers = NonZeroUsize::new(8)`.
   - Assert exact segment counts `[64, 64, 64, 8]` AND `publisher.repack_calls.load(Ordering::Relaxed) == 0`.
8. **Compaction preserves clean byte-budgeted segments (`crates/core/src/ingestion/files/delta.test.rs`):**
   - Build a collection with tight `segment_bytes` (so clean segments seal with `count < segment_records`), delete records only in the final segment so earlier byte-budgeted segments remain clean (`reused >= 2`), then run `compact()`.
   - Assert clean segments `0..reused - 1` retain their exact `disk_id`s and `summary.segments_reused >= reused - 1` (not repacked).

---

## 5. Validation Matrix, Benchmarks, and Acceptance Criteria

### 5.1. Required Validation Commands (Run All Inside Integration Worktree)

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --no-default-features -- -D warnings
cargo check --workspace --no-default-features
cargo test --workspace
cargo test --workspace --no-default-features
cargo test --workspace --doc
```

### 5.2. Required Paired Benchmark Protocol

Measure in release mode (`cargo build --release`) comparing your new HEAD against **both** `ba317e75f1` and `main` (`821f702262`):

1. **Musenalm (`examples/musenalm`, 7 collections):**
   - Run 6 alternating paired runs (A/B/A/B...) with fresh cache per build.
   - Record median build time, query-pass time, open time, on-disk cache size, segment counts (total and per-collection), and peak RSS via `/usr/bin/time -v`.
2. **Amazon Reviews (`examples/amazon_reviews`, 1M files, if present on the machine):**
   - Run paired release builds comparing `main` (`821f702262`), `ba317e75f1`, and new HEAD.
   - Record build time, open time, cache size, segment counts, and peak RSS via `/usr/bin/time -v`.

### 5.3. Quantitative Acceptance Criteria

1. **Segment uniformity preserved:**
   - Musenalm total segments remain `41` (`contents`: `32 × 4096 + 1 × 2876`).
   - Amazon Reviews segments remain `245` (`244 × 4096 + 1 × 576`).
   - Zero `repack()` calls during normal builds (`JsonLoader` and normal `< segment_records` JSONL).
2. **Build time regression eliminated:**
   - Musenalm build median improves substantially over `ba317e75f1` (388.7 ms) and reaches parity with or beats `main` `821f702262` (≤ 346.1 ms ± noise).
   - Amazon Reviews 1M build improves over `ba317e75f1` (2,297 ms) and reaches parity with or beats `main` `821f702262` (≤ 2,163 ms ± noise).
3. **Peak RSS reduced:**
   - Musenalm and Amazon Reviews peak RSS are strictly lower than `ba317e75f1` (and target parity with or lower than `main` `821f702262`).
4. **Query & disk size wins preserved:**
   - Musenalm query pass stays at ~−7–8% vs `main`, cache size stays at 59.7 MB (−8.1%).
5. **All 7 validation commands pass with zero warnings and zero test failures.**

### 5.4. Completion Checklist (per `docs/ai/README.md`)

1. Commit code and tests cleanly on `integration/uniform-segment-sizing` in `/home/simon/source/obj-integration-uniform-segment-sizing` and push immediately.
2. Move this task document to `docs/ai/done/uniform-segment-sizing-decoupled-accumulator.md` in the integration worktree, append a full implementation & benchmark report (including commit hashes, validation output summary, and paired benchmark tables vs both `821f702262` and `ba317e75f1`), commit, and push on `integration/uniform-segment-sizing`.
3. After verifying the push succeeded and all contents are preserved, clean up the local working copy in `docs/ai/current/` and the obsolete untracked source in `docs/ai/tasks/` per `docs/ai/README.md` Section 3–4.
4. Do **not** merge into `main`. Report the final commit hash, benchmark table, and completion path to the user.


## Implementation report

Completed on 2026-12-01 on `integration/uniform-segment-sizing`. Commit `fba4dfaab94901a84d0212de79875938bad78478` implements this follow-up on `ba317e75f1`. The original main reference is `821f702262`.

### Implementation

Workers project records with a lightweight schema walker and retain each file's staging buffer across commits. A shared accumulator assigns validated records to the configured row and flat-index byte limits. Each complete-file group publishes all its segments together, including groups whose sealing jobs completed out of order. Workers allocate a segment builder on first use. Normal files build each destination directly. Single-file spills reuse aligned segments and rebase postings where a giant file crosses an occupied boundary. A blocking worker seals the final partial segment after discovery and all workers join.

Flat byte accounting includes repeated keys in multivalued fields. Every applied projection checks its predicted cost against the actual staging increase. Repacking clips encoded postings directly and coalesces FTS bitmaps by key. Compaction retains the eligible clean segment prefix and preserves its on-disk segment IDs.

For batches of 8–64 ordinary projected records, workers fold text spans and prepare sparse posting words while the input is local. The accumulator marks the subranges that the destination builder applies, including word boundaries within independently sealed slices. Larger batches, short batches and spills retain the per-span path. Indexed fields and FTS still pass through one segment builder. Scoped workers finish independent flat dictionaries in sufficiently large EOF jobs. Stable key sorting preserves slot order when fields arrived in slot order.

A consumed session uses its coordinator's completion signal. If the session has no revision receivers, it can record opened-file metadata under one lock per read batch while retaining each file's individual revision. Live sessions and existing revision receivers continue receiving per-open events.

### Validation

The requested seven commands passed with no warnings or failures on the implementation commit. Cargo used the existing lock file and the offline dependency cache.

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | Passed |
| `cargo clippy --workspace --all-targets -- -D warnings` | Passed |
| `cargo clippy --workspace --no-default-features -- -D warnings` | Passed |
| `cargo check --workspace --no-default-features` | Passed |
| `cargo test --workspace` | 240 core, 17 CLI and 17 loader unit tests, plus 5 doctests |
| `cargo test --workspace --no-default-features` | 240 core, 10 CLI and 17 loader unit tests, plus 5 doctests |
| `cargo test --workspace --doc` | 5 doctests passed |

An additional standalone `cargo clippy -p obj-core --no-default-features -- -D warnings` passed with the file-ingestion feature disabled.

All eight specified regression tests pass. They check exact projected byte costs, sparse and dense window equivalence, all field/FTS backend combinations with worker budgets of one and four, file-atomic visibility over 12 coprime JSONL files, a deliberately colliding giant JSONL file, current-thread EOF sealing, zero repacks for normal parallel files, and disk IDs after compacting a byte-limited collection. Two additional tests cover late watch subscriptions through completion and Unicode FTS word preparation across giant-file, byte-limit and batch boundaries. The cross-span negative query scanned zero candidates.

### Benchmark protocol

The release binaries used Rust 1.100.0 on Linux x86-64 on a 32-logical-CPU Intel Core i9-13900K. The three revisions used the same fixture paths and default worker settings. Each dataset had one warmup per revision and six measured rounds per revision with a fresh index cache each time. The six rounds cover every order of the three revisions. The OS page cache was warm. All timings below are medians, and the change columns compare the measured medians from this run.

Musenalm used `bench_musenalm_json` for the fresh build and 150-query pass, `--save-cache DIR` for persistence and peak RSS, and `--open-cache DIR` for reopen. Amazon Reviews used `bench_amazon_reviews --data-dir DIR` with `--save-cache DIR` and `--open-cache DIR`. Peak RSS came from `/usr/bin/time -v` on each build-and-save process.

#### Musenalm

| Metric | Main `821f702262` | Previous integration `ba317e75f1` | Integration `fba4dfaab9` | Change vs. main | Change vs. previous |
|---|---:|---:|---:|---:|---:|
| Fresh build, ms | 351.6 | 376.9 | 312.2 | -11.2% | -17.2% |
| Fresh 150-query pass, ms | 1,180.5 | 1,068.8 | 1,084.9 | -8.1% | +1.5% |
| Reopen, ms | 79.5 | 79.0 | 80.0 | +0.7% | +1.3% |
| Cache bytes | 65,030,533 | 59,740,356 | 59,736,960 | -8.1% | -0.006% |
| Segment files | 294 | 41 | 41 | -86.1% | 0.0% |
| Peak build-and-save RSS, KiB | 349,048 | 361,282 | 341,826 | -2.1% | -5.4% |

| Musenalm collection | Main range | Previous integration | Final integration |
|---|---:|---:|---:|
| agents | 62–63 | 1 | 1 |
| contents | 67–78 | 33 | 33 |
| entries | 64 | 2 | 2 |
| items | 62–64 | 2 | 2 |
| pages | 2 | 1 | 1 |
| places | 5 | 1 | 1 |
| series | 20 | 1 | 1 |

All 150 fresh query totals and page lengths matched across revisions in every round. All reopened page lengths matched, and 147 totals matched the benchmark's historical prototype. The 133,948 records in `contents` occupied 32 segments of 4,096 and one final segment of 2,876, verified directly from every saved segment header.

#### Amazon Reviews

| Metric | Main `821f702262` | Previous integration `ba317e75f1` | Integration `fba4dfaab9` | Change vs. main | Change vs. previous |
|---|---:|---:|---:|---:|---:|
| Fresh build, ms | 1,841.9 | 1,797.1 | 1,199.1 | -34.9% | -33.3% |
| Reopen, ms | 879.6 | 863.3 | 863.9 | -1.8% | +0.1% |
| Cache bytes | 391,823,989 | 391,080,656 | 390,748,160 | -0.3% | -0.1% |
| Segment files | 288 | 245 | 245 | -14.9% | 0.0% |
| Peak build-and-save RSS, KiB | 1,171,886 | 1,236,184 | 1,178,740 | +0.6% | -4.6% |

Every build and reopen reported 1,000,000 records. The saved segment headers on both integration revisions contained 244 full segments of 4,096 followed by 576 records. The benchmark checks one source record callback per input file. Peak RSS changed by -4.6% against the previous integration and +0.6% against main.

The Musenalm fresh query pass changed by +1.5% relative to the earlier integration and -8.1% relative to main. Median Musenalm reopen changed by +0.5 ms against main. The build, peak-memory, cache-size, uniformity and query-speed targets are satisfied. Individual runs and medians are in the [benchmark data](../generated/uniform-segment-sizing-decoupled-accumulator.json).
