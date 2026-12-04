# Task: Remove Legacy BTree Field and FTS Backends

- **Task ID:** `remove-legacy-btree-backends`
- **Target Integration Branch:** `integration/remove-legacy-btree-backends`
- **Target Integration Worktree:** `../obj-integration-remove-legacy-btree-backends`
- **Base Commit:** `573d11c6d8` (`main`)
- **Status:** Exhaustive implementation blueprint — all decisions locked, pending explicit user authorization
- **Affected Crates:** `obj-core`, `obj-loader-json` (benchmark example), `obj-cli` (`config.rs`)
- **Format Change:** **None.** Zero changes to `MANIFEST_FORMAT_VERSION` (`12`), `SEG_FORMAT_VERSION` (`8`), `TOMB_FORMAT_VERSION` (`1`), or `JSON_LOADER_CONFIG_VERSION` (`3`).

> **Strict Instructions for the Implementing Agent:**
> - Follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.
> - Work only in `../obj-integration-remove-legacy-btree-backends` on branch `integration/remove-legacy-btree-backends`. Never commit or push to `main`. Never write to `docs/human/`.
> - **Do not improvise or leave legacy compatibility shims.** Every deletion, signature change, and test update is specified below. Execute **Steps 1 through 9 in exact order**.
> - Keep every production function `<= 70` lines and every line `<= 100` columns. Put all tests in dedicated `.test.rs` files.
> - Do **not** add any `unsafe` blocks anywhere.
> - Run all shell validation commands with `set -euo pipefail`.

---

## 1. Problem, Goal & Locked Decisions

`FieldBackend::BTree` (`Store::Memory`) and `FtsBackend::BTree` (`BigramIndex::BTree`) were retained solely for early perf comparisons against the default `FlatFieldStore` + `Packed` bigram backends. Keeping both backends alive duplicates build, query, rollback, repacking, and persistence logic across `storage/`, `ingestion/files/`, `cli/config.rs`, and `bench_musenalm_json`.

### Locked Decisions (Do Not Reopen)

1. **Remove `FieldBackend` and `FtsBackend` from the public API and CLI config:**
   - Delete `pub enum FieldBackend` and `pub enum FtsBackend` from `crates/core/src/collection.rs` and their re-exports in `crates/core/src/lib.rs`.
   - Remove `field_backend` and `fts_backend` fields from `BuildOptions`.
   - Remove `field_backend`, `fts_backend`, `FieldBackendName`, and `FtsBackendName` from `crates/cli/src/config.rs` (no example `obj.json` uses them).
   - Remove `--field-backend` and `--fts-backend` flags (and `parse_field_backend` / `parse_fts_backend`) from `crates/loader-json/examples/bench_musenalm_json/main.rs`.
2. **Delete `DictionaryBackend`, `Store::Memory`, `Store::Sorted`, `Cursor::Memory`, and `Cursor::Sorted`:**
   - Every production segment dictionary is `Store::Flat(FlatFieldStore)` and every production cursor is `Cursor::Flat(FlatCursor)`.
   - Keep `#[cfg(test)] struct Memory<Key>` **only** as the private backing map for the two `#[cfg(test)]` mock variants `Store::Counting` and `Store::Failing` (used by `crates/core/src/storage/field.test.rs` for error propagation and cursor visit-count assertions). Do **not** keep `Store::Memory`, `Store::Sorted`, `Cursor::Memory`, `Cursor::Sorted`, or `DictionaryBackend`.
3. **Replace `enum BigramIndex` with a plain `struct BigramIndex`:**
   - Delete `BigramIndex::BTree`, `Staged::finish_btree`, `btree_candidates`, `GramColumn`, `PackedFtsChannels`, `BigramIndex::as_packed_channels`, `BigramBuilder::backend`, and `BigramBuilder::with_backend`.
   - `BigramIndex` holds `adjacent: Packed`, `skip_one: Packed`, `codepoints: Packed<u32>` directly.
4. **Simplify `SegmentBuilder`, `FieldSegment`, `walk.rs`, `repack.rs`, and `persist.rs`:**
   - `SegmentBuilder::new(settings: &'a Settings)` always allocates `FlatFieldBuilder`s and packed `BigramBuilder::new()`. Delete `SegmentBuilder::{backend, buffers}`.
   - Delete `FieldSegment::{scalar, container, insert, writable}`, `Store::{insert_existing, rollback_slots, as_flat_store}`, and `FlatFieldStore::from_memory_map`.
   - Keep `field::classify_indexed_keys` (it is still used by `FlatFieldStore::forward_value` for `FWD_MULTI_CSR`!).
   - In `repack.rs`, delete `repack_field_map`, `Channel::memory()`, `all_flat`, and backend parameters.
   - In `persist.rs`, borrow `&FlatFieldStore` and `&BigramIndex` channels directly (zero `Cow::Owned` conversion).
5. **Update tests cleanly:**
   - Remove the `backend: DictionaryBackend` parameter from `#[cfg(test)] Collection::build_segmented` (always builds Flat + Packed).
   - Collapse loops over `[FieldBackend::Flat, FieldBackend::BTree]`, `[FtsBackend::Packed, FtsBackend::BTree]`, and `[DictionaryBackend::Memory, DictionaryBackend::Flat, DictionaryBackend::Sorted]` to test the single production backend.
   - Delete only tests whose sole purpose was asserting BTree-specific storage variants (listed explicitly in Step 7).

---

## 2. Exact Step-by-Step Implementation Plan

### Step 1: Remove Public Backend Enums (`collection.rs`, `lib.rs`, `cli/config.rs`, `bench_musenalm_json`)

1. **`crates/core/src/collection.rs`:**
   - Delete `pub enum FieldBackend` and `pub enum FtsBackend` (lines 110–128).
   - Remove `pub field_backend: FieldBackend` and `pub fts_backend: FtsBackend` from `BuildOptions` and `BuildOptions::default()`.
2. **`crates/core/src/lib.rs`:**
   - Change `pub use collection::{BuildOptions, Collection, FieldBackend, FtsBackend, Settings};` to `pub use collection::{BuildOptions, Collection, Settings};`.
3. **`crates/cli/src/config.rs` & `crates/cli/src/config.test.rs`:**
   - Remove `FieldBackend` and `FtsBackend` imports from `config.rs`.
   - Remove `field_backend` and `fts_backend` from `BuildConfigFile` and `BuildConfigFile::default()`.
   - Delete `enum FieldBackendName` and `enum FtsBackendName`.
   - Remove `field_backend` / `fts_backend` matching from `resolve_build_options` (around lines 500–516).
   - In `crates/cli/src/config.test.rs`: remove `use obj_core::{FieldBackend, FtsBackend};`, remove `"field_backend": "flat", "fts_backend": "packed"` from the test JSON (line 39), and remove lines 64–65 asserting `ws.build_options.field_backend` / `fts_backend`.
4. **`crates/loader-json/examples/bench_musenalm_json/main.rs`:**
   - Remove `FieldBackend`, `FtsBackend` imports (lines 21–22).
   - Remove `"--field-backend"` and `"--fts-backend"` argument arms (lines 2427–2428).
   - Remove `parse_field_backend` and `parse_fts_backend` (lines 2528–2542).
   - Remove `[--field-backend flat|btree] [--fts-backend packed|btree]` from `usage_error()`.

---

### Step 2: Simplify `BigramIndex` and `BigramBuilder` (`crates/core/src/storage/bigram.rs`)

1. Remove `use crate::FtsBackend;`.
2. In `Staged<K>`:
   - Delete `fn finish_btree(&mut self) -> BTreeMap<K, Slots>` (lines 419–429).
3. In `BigramBuilder`:
   - Remove `backend: FtsBackend` field.
   - Change `pub(crate) fn new() -> Self` to be non-`#[cfg(test)]` (remove `with_backend(backend: FtsBackend)` and make `new()` construct `BigramBuilder` directly without `backend`).
   - In `pub(super) fn finish(&mut self, count: u32) -> BigramIndex`:
     ```rust
     let index = BigramIndex {
         adjacent: self.adjacent.staged.finish(count),
         skip_one: self.skip_one.staged.finish(count),
         codepoints: self.codepoints.staged.finish(count),
     };
     ```
4. Delete `enum GramColumn<'a>` and its `impl`.
5. Replace `pub(crate) enum BigramIndex` with a struct:
   ```rust
   /// Packed sparse LEB128 / dense bitset storage for one segment's bigrams and scalars.
   pub(crate) struct BigramIndex {
       adjacent: Packed,
       skip_one: Packed,
       codepoints: Packed<u32>,
   }
   ```
6. Delete `pub(crate) struct PackedFtsChannels<'a>`, `BigramIndex::as_packed_channels`, and `fn btree_candidates`.
7. Add direct accessors on `impl BigramIndex`:
   ```rust
   pub(crate) fn from_packed(adjacent: Packed, skip_one: Packed, codepoints: Packed<u32>) -> Self {
       Self { adjacent, skip_one, codepoints }
   }

   #[cfg(feature = "file-ingestion")]
   pub(crate) fn adjacent(&self) -> &Packed {
       &self.adjacent
   }

   #[cfg(feature = "file-ingestion")]
   pub(crate) fn skip_one(&self) -> &Packed {
       &self.skip_one
   }

   #[cfg(feature = "file-ingestion")]
   pub(crate) fn codepoints(&self) -> &Packed<u32> {
       &self.codepoints
   }
   ```
8. Update `BigramIndex` query & visitor methods to call `packed_candidates` and `Column<'_>` directly:
   - `candidates(...)` directly calls `packed_candidates(&self.adjacent, &self.skip_one, &self.codepoints, scalar_keys, keys, input)` (still returning `Cow<'_, Slots>` or `Slots` — keep return type `Cow<'_, Slots>` so callers in `storage/text.rs` need zero signature churn!).
   - `pub(super) fn visit_codepoints(&self, mut emit: impl FnMut(u32, Column<'_>))` calls `self.codepoints.visit(emit)`.
   - `pub(super) fn visit_pairs(&self, skip: bool, mut emit: impl FnMut(u16, Column<'_>))` calls `(if skip { &self.skip_one } else { &self.adjacent }).visit(emit)`.
   - `pub(super) fn visit(&self, mut emit: impl FnMut(Gram, Column<'_>))` forwards to `visit_pairs`.

---

### Step 3: Simplify `Store`, `Cursor`, and Remove `DictionaryBackend` (`storage/mod.rs`, `storage/flat.rs`)

1. **`crates/core/src/storage/mod.rs`:**
   - Delete `pub(crate) enum DictionaryBackend` and its `impl` (lines 476–511).
   - Remove `BTreeMap` import at top level (move under `#[cfg(test)]` for `Memory<Key>`).
   - Simplify `pub(crate) enum Cursor<'store, Key: Clone = ScalarKey>`:
     ```rust
     pub(crate) enum Cursor<'store, Key: Clone = ScalarKey> {
         Flat(flat::FlatCursor<'store>),
         #[cfg(test)]
         Counting {
             inner: std::collections::btree_map::Range<'store, Key, Slots>,
             visited: &'store std::sync::atomic::AtomicUsize,
         },
     }
     ```
     Update `Cursor::next_matching` and `Cursor::advance` to remove the `Self::Memory` and `Self::Sorted` arms!
   - Simplify `pub(crate) enum Store<Key = ScalarKey>`:
     ```rust
     pub(crate) enum Store<Key = ScalarKey> {
         Flat(flat::FlatFieldStore),
         #[cfg(test)]
         Failing(&'static str),
         #[cfg(test)]
         Counting {
             inner: Memory<Key>,
             visited: std::sync::atomic::AtomicUsize,
         },
     }
     ```
   - Gate `struct Memory<Key>(std::collections::BTreeMap<Key, Slots>);` and its `impl` (`insert`, `get`, `range` — delete `insert_existing`) with `#[cfg(test)]`.
   - On `impl Store<ScalarKey>`:
     - Delete `rollback_slots`, `insert_existing`, and `as_flat_store`.
     - Gate `pub(crate) fn insert(&mut self, key: ScalarKey, slot: u32) -> io::Result<bool>` with `#[cfg(test)]` (only `Self::Counting` needs it for `field.test.rs`).
     - Add:
       ```rust
       /// Borrow the underlying immutable flat field store.
       pub(crate) fn as_flat(&self) -> &flat::FlatFieldStore {
           match self {
               Self::Flat(store) => store,
               #[cfg(test)]
               Self::Counting { .. } | Self::Failing(_) => {
                   unreachable!("test mock store has no flat backing")
               }
           }
       }
       ```
     - Update `get` and `range` to drop `Self::Memory` and `Self::Sorted` arms.
2. **`crates/core/src/storage/flat.rs`:**
   - Delete `FlatFieldStore::from_memory_map` (around lines 1009–1050) and any helper only used by `from_memory_map`. (Verify with `cargo clippy` that no dead helpers remain in `flat.rs`.)

---

### Step 4: Simplify `FieldSegment`, `SegmentBuilder`, and `walk.rs`

1. **`crates/core/src/storage/field.rs`:**
   - Change `FieldSegment::new()` to take **no parameters** and initialize `store: Arc::new(Store::Flat(super::flat::FlatFieldStore::empty()))`.
   - In `FieldSegment::rollback`: remove `self.writable().rollback_slots(start_slot, ELEMENT_BASE);` (flat builders hold all open-segment entries and are already rolled back by `FlatFieldBuilder::rollback`!).
   - Delete `FieldSegment::writable`, `FieldSegment::insert`, `FieldSegment::container`, and `FieldSegment::scalar` (no BTree writes exist anymore!).
   - Simplify `FieldSegment::forward_keys(&self, slot: u32, out: &mut Vec<ScalarKey>)` and `FieldSegment::forward_value(&self, slot: u32) -> crate::IndexedFieldValue`:
     - Both can delegate straight to `self.store.as_flat().forward_keys(slot, out)` and `self.store.as_flat().forward_value(slot, &self.relation_targets)` (keep `Result<..., Error>` return types if callers expect `?` to minimize churn, OR simplify cleanly — keep `Result` on `FieldIndex::forward_value` / `FieldSegment::forward_value` only if `field.test.rs` or callers expect it; check all 5 call sites!).
     - **Keep** `pub(crate) fn classify_indexed_keys(...)` because `FlatFieldStore::forward_value` calls it!
   - In `FieldIndex::is_single_valued_forward`:
     ```rust
     pub(crate) fn is_single_valued_forward(&self) -> bool {
         !self.is_multivalued
             && self
                 .stores
                 .iter()
                 .all(|seg| matches!(seg.store.as_ref(), Store::Flat(s) if s.is_single_valued_forward()))
     }
     ```
2. **`crates/core/src/storage/walk.rs`:**
   - Remove `buffers: &mut [String]` from `Routes::add` and `IndexSink`.
   - In `IndexSink::shape`:
     ```rust
     self.batch.fields[field].mark_container(key);
     self.field_builders[field].push_key(slot, key);
     Ok(())
     ```
   - In `IndexSink::scalar`:
     ```rust
     self.field_builders[field].push_event(slot, scalar, &mut self.batch.relation_targets)
     ```
     (Deletes the entire `else if let Event::Relation` + `self.batch.fields[field].scalar(...)` BTree branch!)
3. **`crates/core/src/storage/build.rs`:**
   - Remove `use crate::{FtsBackend, storage::DictionaryBackend};`.
   - In `struct SegmentBuilder<'a>`: delete `buffers: Vec<String>` and `backend: DictionaryBackend`.
   - Change `pub(crate) fn new(settings: &'a Settings) -> Self`:
     - Always initializes `field_builders: (0..settings.fields.len()).map(|_| FlatFieldBuilder::default()).collect()`.
     - Always initializes `text: settings.auto_fts.then(BigramBuilder::new)`.
   - In `SegmentBuilder::empty_indexes`: call `FieldSegment::new()` (no `self.backend`).
   - In `SegmentBuilder::add` and `SegmentBuilder::add_file_record`: remove `&mut self.buffers` argument to `self.routes.add(...)`.
   - Update all callers of `SegmentBuilder::new` (no `backend` or `fts_backend` args):
     - `crates/core/src/ingestion/build.rs` (also remove `backend: DictionaryBackend` from `#[cfg(test)] Collection::build_segmented` and `build_with_options` / `build_parallel`!)
     - `crates/core/src/ingestion/files/build.rs`
     - `crates/core/src/ingestion/files/delta.rs` (`InlineBuilder::new` and `build_single_file_delta`)

---

### Step 5: Simplify `repack.rs` (`crates/core/src/storage/repack.rs`)

1. Remove `FieldBackend`, `FtsBackend`, `Memory`, `BTreeMap`, `Unbounded`, and `GramColumn` imports.
2. In `Channel<K>` inside `repack.rs`:
   - Update `Channel::append` to take `column: super::packed::Column<'_>` directly (delete the `GramColumn::BTree` match arms!).
   - Delete `fn memory(mut self) -> BTreeMap<K, Slots>` (lines 136–149).
3. Simplify `pub(crate) fn field_costs(index: &SegmentIndexes) -> Vec<usize>`:
   - Remove `backend: FieldBackend` parameter and the `Store::range` BTree fallback loop (lines 171–179).
   - Loop over `index.fields_slice()`, call `field.store_ref().as_flat().visit_raw(...)` directly!
   - Update its single production caller in `crates/core/src/ingestion/files/compact.rs:161` (and `repack.test.rs`).
4. Simplify `repack`:
   - Remove `options.field_backend` / `options.fts_backend` from `repack_fields` and `repack_text` (also remove the unused `options: BuildOptions` parameter if nothing else in `repack` reads it — check `pack.rs`, `build.rs`, `compact.rs`!).
   - Delete `repack_field_map` (lines 502–544) and `all_flat` check in `repack_one_field`. `repack_one_field` always calls `Store::Flat(repack_flat_field(...))`!
   - In `repack_text`: delete `FtsBackend::BTree` arm; always build packed `BigramIndex::from_packed(adjacent, skip_one, codepoints)`!

---

### Step 6: Simplify `persist.rs` (`crates/core/src/ingestion/files/persist.rs`)

1. In `serialize_segment` (lines 250–305):
   - Replace `f.store_ref().as_flat_store(record_count)` with `f.store_ref().as_flat()` (direct `&FlatFieldStore`, zero `Cow`!).
   - Replace `text.as_packed_channels(record_count)` with direct borrow of `text: &BigramIndex` (`text.adjacent()`, `text.skip_one()`, `text.codepoints()`).
   - Update `write_fts_directory` to take `text: &crate::storage::bigram::BigramIndex` directly (instead of `&PackedFtsChannels<'_>`).

---

### Step 7: Update Tests (All in `.test.rs` Files)

Update every test file that referenced `FieldBackend`, `FtsBackend`, `DictionaryBackend`, `Store::Memory`, `Store::Sorted`, or `BigramIndex::BTree`:

1. **`crates/core/src/storage/storage.test.rs`:**
   - Delete `struct Sorted<Key>` and its `impl` (test-only `Store::Sorted` backing).
   - Update tests using `DictionaryBackend` loops (`[Memory, Flat, Sorted]`) to construct `Flat` directly (no backend loop).
   - In `segment_builder_checkpoint_and_rollback_match_clean_build`: remove the `for backend in [DictionaryBackend::Flat, DictionaryBackend::Memory]` loop and test `SegmentBuilder::new(&settings)` directly.
2. **`crates/core/src/storage/bigram.test.rs`:**
   - Remove `FtsBackend` / `DictionaryBackend` imports.
   - Delete tests that specifically compared `BigramIndex::Packed` vs `BigramIndex::BTree` (e.g., `let mut btree = BigramBuilder::with_backend(FtsBackend::BTree);` and `finish_btree` test at line 522), while **keeping** all packed bigram correctness, rollback, bulk-posting, Unicode, and generated-query tests!
3. **`crates/core/src/storage/build.test.rs`, `flat.test.rs`, `repack.test.rs`, `field.test.rs`:**
   - Remove backend loops / `DictionaryBackend` args; keep every functional assertion running on `Flat` + `Packed`.
   - In `crates/core/src/storage/field.test.rs`: keep `Store::Failing` and `Store::counting()` tests working unchanged (update line 57 `FieldSegment::new()` to drop `DictionaryBackend::Memory` and set `store: Arc::new(Store::counting())` if needed).
4. **`crates/core/src/index/index.test.rs`, `query/diagnostics.test.rs`, `query/facet.test.rs`, `query/filter.test.rs`, `query/fts.test.rs`, `query/postings.test.rs`, `query/query.test.rs`, `query/relation.test.rs`:**
   - Remove `DictionaryBackend` argument from every `Collection::build_segmented(...)` call and collapse `[FieldBackend::Flat, FieldBackend::BTree]` loops into single flat runs.
   - In `query/relation.test.rs`: remove `backend: FieldBackend` parameter from `collection(...)` and `fixture(...)`.
5. **`crates/core/src/ingestion/files/delta.test.rs`, `files.test.rs`, `persist.test.rs`:**
   - Remove `field_backend` / `fts_backend` struct fields.
   - In `persist.test.rs`: delete the test around line 1325 whose sole purpose was saving a `FieldBackend::BTree` + `FtsBackend::BTree` collection and asserting `Store::Memory` / `BigramIndex::BTree` before save.

---

### Step 8: Full Verification Suite & Static Audits

Run in `/home/simon/source/obj-integration-remove-legacy-btree-backends`:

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
- Zero matches for `FieldBackend|FtsBackend|DictionaryBackend|BigramIndex::BTree|finish_btree|Store::Memory|Store::Sorted|Cursor::Memory|Cursor::Sorted|from_memory_map|PackedFtsChannels|repack_field_map` across `crates/`.
- Zero added `unsafe` blocks (`git diff main..HEAD -- crates/ | grep -E '^\+.*unsafe'` empty).
- Zero edits to `docs/human/`.
- Zero added lines `> 100` columns across `crates/`.
- Zero new/modified production functions `> 70` lines across `crates/`.

---

### Step 9: Smoke Benchmark & Report

This is a structural simplification (no algorithmic change to the default Flat + Packed path). Confirm zero regression with a quick paired release smoke check (`bench_amazon_reviews --build-to-cache` and `bench_musenalm_json --legacy-only --build-to-cache`, 1 warmup + 2 measured runs), record the line-count delta and validation summary in `docs/ai/done/remove-legacy-btree-backends.md`, and push/retain the integration worktree for merge review.

## Implementation report

Completed 2026-12-04 on `integration/remove-legacy-btree-backends` from merged main
`d29438a9f9`. Implementation commit `dd235e3ecd` removes the backend selectors and
routes building, rollback, querying, compaction, repacking and persistence through
flat field dictionaries and packed text postings. Counting and failure-injection
stores remain available in tests. Tests that compared backends now check results
against scans, expected postings or alternate segment layouts where applicable.

The change removes 1,368 net Rust lines across 42 files (1,071 added, 2,439 removed),
including 984 net production lines. Manifest, segment, tombstone and loader
configuration versions remain 12, 8, 1 and 3 respectively.

### Verification

All eight Cargo commands in Step 8 passed. The workspace suite passed 483 tests,
minimal core passed 189, minimal CLI passed 38, and six workspace doctests passed.
All three Clippy configurations passed with warnings denied. Formatting,
`git diff --check` and every Step 8 static audit passed.

### Release benchmarks

Median milliseconds on an i9-13900K, pinned to CPUs 0–15, using Rust 1.100.0.
The required smoke runs used fresh cache directories, one warmup pair and two
measured pairs in alternating order.

| Smoke workload | Main build | Branch build | Main query pass | Branch query pass |
| --- | ---: | ---: | ---: | ---: |
| Amazon, 1,000,000 reviews | 2376.56 | 2084.37 | 30.47 | 34.00 |
| Musenalm, 148,486 records | 547.62 | 626.99 | 650.62 | 688.73 |

All 150 Musenalm queries matched the expected totals and page sizes. All six
Amazon queries returned identical totals and page sizes across revisions.

Each follow-up used one warmup and 12 measured alternating pairs. On the same
pre-existing Amazon cache, median query passes took 31.792 ms on main and
32.018 ms on the branch. The median paired difference was +0.112 ms, with a
95% sign-based interval from −0.319 to +0.814 ms. This also exercised loading
an existing cache on the new implementation.

Musenalm initially read independent checkouts. Sharing the same fixture files
under the two checkout paths yielded build medians of 527.33 and 545.00 ms
and query medians of 645.18 and 638.81 ms (main then branch). The final run
held both files and path constant by changing only the benchmark driver's
compile-time fixture path for measurement. Build medians were 547.07 and
527.60 ms (−3.56%), and query medians were 631.13 and 628.46 ms (−0.42%).
The initial slowdown did not reproduce under those controls.

The integration worktree is retained at
`/home/simon/source/obj-integration-remove-legacy-btree-backends` for merge review.
