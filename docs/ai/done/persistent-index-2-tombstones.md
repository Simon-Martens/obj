# Milestone 2: Per-segment deletion masks (tombstones) and delete APIs

Add in-memory per-segment deletion masks (`Slots` tombstones) and logical deletion APIs (`remove_file`, `delete_handle`, `delete_by_id`) to `FileCollection` without rewriting segments or re-indexing untouched records.

Read `docs/ai/README.md`, `docs/ai/goals/persistent-incremental-index.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md` before starting. Never write to `docs/human/`.

---

## 1. Branch, worktree, and TigerStyle rules

- **Reuse existing integration branch and worktree:** `integration/persistent-incremental-index` at `../obj-integration-persistent-incremental-index` (continuing directly on top of Milestone 1's pushed commit). Do **not** create a new `integration/` branch.
- **Prerequisite:** Milestone 1 (`persistent-index-1-flat-storage.md`) must be completed and approved by the user first.
- **Mandatory TigerStyle rules:**
  - Hard **70-line limit per function** (signature through closing `}` after `cargo fmt`).
  - **≥ 2 meaningful assertions per function** plus compile-time assertions where applicable.
  - Comment every struct/enum and non-obvious invariant (`docs/human/coding_style.md`).
  - All tests in separate `.test.rs` files (`crates/core/src/ingestion/files/tombstones.test.rs`).
- **Stop after Milestone 2:** Commit and push `docs/ai/done/persistent-index-2-tombstones.md` with its implementation report, then **STOP and check in with the user** before starting Milestone 3.

---

## 2. Current architecture anchors (`FileCatalog`, `FileCollection`, `query/files.rs`)

Inspect these files before editing:
- `crates/core/src/ingestion/files/catalog.rs`:
  - `FileTable` (`pages: Vec<Arc<[OnceLock<Source>]>>`, `len: usize`)
  - `Source` (`path`, `version`, `mapping`, `opened`, `placed`, `failure`)
  - `Sources` (`files: FileTable`, `chunks: Vec<Arc<Segment>>`, `ranges: Vec<SegmentRange>`, `mapped: bool`)
  - `FileCatalog` (`sources`, `routes`, `revision`, `path_order`, `bases: OnceLock<Arc<FileOrder>>`)
  - Methods: `len()`, `is_empty()`, `record_id(path, range)`, `metadata(id)`, `resolve(handle)`, `ordinal(physical)`, `input_record_handles()`, `hit(physical)`.
- `crates/core/src/ingestion/files/mod.rs`:
  - `FileCollection<L>` (`loader`, `catalog`, `indexes`, `segments`, `workers`, `state`, `failures`).
- `crates/core/src/query/files.rs`:
  - `collect_segment_bounds`, `select_page`, `execute`.
- `crates/core/src/storage/slots.rs`:
  - `Slots::subtract(&mut self, other: &Slots)`, `Slots::contains(&self, slot: u32)`, `Slots::insert(&mut self, slot: u32)`, `Slots::len(&self)`.

---

## 3. Exact data structures and invariants

### 3.1 Per-segment tombstones (`Tombstones`)

Create `crates/core/src/ingestion/files/tombstones.rs` (wired in `crates/core/src/ingestion/files/mod.rs`, with tests in `tombstones.test.rs`):

```rust
/// Per-segment deletion masks. An empty `Slots` entry means zero deleted slots in that segment.
///
/// Invariants:
/// - `per_segment.len() == segment_count` (one mask per published segment).
/// - Every bit in `per_segment[s]` satisfies `slot < ranges[s].count()`.
/// - `deleted_count == per_segment.iter().map(Slots::len).sum::<u64>()`.
#[derive(Clone, Debug, Default)]
pub(crate) struct Tombstones {
    per_segment: Vec<Slots>,
    deleted_count: u64,
}
```

Methods on `Tombstones`:
- `pub(crate) fn new(segment_count: usize) -> Self` — allocates `vec![Slots::default(); segment_count]` (zero heap allocations for empty `Slots::Sparse(Vec::new())`!).
- `pub(crate) fn is_empty(&self) -> bool { self.deleted_count == 0 }` — fast-path check so queries and lookups pay **zero** extra work when nothing has been deleted!
- `pub(crate) fn deleted_count(&self) -> u64 { self.deleted_count }`
- `pub(crate) fn segment(&self, segment: usize) -> &Slots` (`assert!(segment < self.per_segment.len());`)
- `pub(crate) fn is_deleted(&self, handle: RecordHandle) -> bool` (`assert!(handle.segment < self.per_segment.len());`)
- `pub(crate) fn mark_deleted(&mut self, handle: RecordHandle, segment_slots: u32) -> bool`:
  - `assert!(handle.segment < self.per_segment.len());`
  - `assert!(handle.slot < segment_slots);`
  - If already deleted (`contains(handle.slot)`), return `false` (idempotent!).
  - Otherwise `insert(handle.slot)`, `self.deleted_count += 1`, return `true`.
- `pub(crate) fn mark_range(&mut self, ranges: &[SegmentRange], physical_range: Range<usize>) -> u64`:
  - Marks every physical index in `physical_range` as deleted across segment boundaries (handles multi-segment files cleanly!). Returns the number of **newly** deleted slots.
- `pub(crate) fn push_segment(&mut self)`: appends `Slots::default()` (used in Milestone 3 when delta segments are appended!).
- `pub(crate) fn per_segment(&self) -> &[Slots]` (used in Milestone 4 for serializing `tombstones.bin`).

### 3.2 Where `Tombstones` lives & snapshot immutability

Store `pub(crate) tombstones: Tombstones` inside `FileCatalog` (alongside `sources`, `routes`, `revision`, `path_order`, `bases`):
- Because `FileCollection` holds `catalog: Arc<FileCatalog>`, mutating methods on `&mut FileCollection<L>` use `Arc::make_mut(&mut self.catalog)` (implement `Clone` on `FileCatalog`, where `Sources` clones cheaply via `FileTable::clone`, `Vec<Arc<Segment>>`, `Vec<SegmentRange>`, `Arc<RwLock<Routes>>`, and `Tombstones::clone`).
- **CRITICAL GOTCHA — `bases: OnceLock<Arc<FileOrder>>` on `FileCatalog`:**
  - `FileOrder` assigns dense logical `ordinal`s `0..live_len` to records in input order (`FileHit::ordinal`).
  - When a record or file is deleted, what should happen to `FileHit::ordinal` and `FileCatalog::len()`?
  - **Lock down the exact semantics clearly (do not improvise):**
    1. `FileCatalog::physical_len(&self) -> usize` = total published slots across all segments (`ranges.last().map_or(0, |s| s.ordinals().end)`).
    2. `FileCatalog::len(&self) -> usize` = **live** record count = `self.physical_len() - self.tombstones.deleted_count() as usize`!
    3. `FileCatalog::deleted_len(&self) -> usize` = `self.tombstones.deleted_count() as usize`.
    4. **Stable logical sort tie-breaking (`ordinal`):**
       - When `self.tombstones.is_empty()` (99% fast path): `FileOrder` works identically to today (`bases[file] + (physical - placement.first)`).
       - When `!self.tombstones.is_empty()`: keeping `FileOrder::bases` based on physical file extents keeps `catalog.ordinal(physical)` strictly monotonic in logical input order (preserving deterministic sort tie-breaking and `InputOrder`!), AND we don't need to renumber every live record on every single delete!
       - **Wait — check `FileHit::ordinal` contract!** In `catalog.rs:230`: `/// Metadata for a record; ordinal is dense within this snapshot, handle survives later snapshots.`
       - Look at what happens if `FileOrder` skips deleted records vs keeps physical-extent ordinals:
         - If you delete 1 record out of 148,486, re-scanning 148,486 slots to compute dense ordinals on every `delete_handle` would be O(N) — terrible!
         - Instead, keep `catalog.sort_key_ordinal(physical)` = `order.bases[file] + (physical - placement.first)` (strictly monotonic in input order, O(1), never invalidated by deletes!), and document clearly on `FileHit::ordinal`: *"Monotonic logical input-order rank within this snapshot (dense when no records are deleted; strictly increasing in input order when tombstones are present). Use `handle` for stable identity."*
         - Check all existing tests to verify no test assumes dense ordinals after deletions; when `tombstones.is_empty()` ordinals remain 100% dense `0..len` as before!
    5. **What about `Source` / `FileStatus` for `remove_file(path)`?**
       - Do NOT mutate `OnceLock` fields inside shared `FileTable` pages (other live snapshots might still point to the same `FileTable`!).
       - Instead, track removed file indices in `FileCatalog` (e.g., `removed_files: HashSet<usize>` or `Slots` of removed file IDs inside `Tombstones` — empty by default, zero cost when unused!).
       - Wait: what if `delete_by_id` deletes ALL records of a 1-record file vs `remove_file(path)`?
         - `remove_file(path)`: marks all slots in `placement.first..placement.first + placement.count` in `tombstones`, AND marks `file` in `removed_files` so `files()` / `record_id(path, ..)` / `remove_file(path)` know that file is gone (and a later `add_file(path)` in Milestone 3 can re-add the same path cleanly!).
         - `delete_handle(handle)` / `delete_by_id(id)`: marks only those specific slot(s) in `tombstones` (does NOT mark the file itself removed in `removed_files`, since a multi-record file may still have live records!).

---

## 4. Exact public deletion APIs on `FileCollection<L>`

In `crates/core/src/ingestion/files/mod.rs` (delegating to helpers in `tombstones.rs` to stay ≤ 70 lines!):

```rust
impl<L: FileLoader> FileCollection<L> {
    /// Logically delete one record by its stable handle.
    /// Returns `true` if the handle existed and was live, `false` if out of range or already deleted.
    pub fn delete_handle(&mut self, handle: RecordHandle) -> bool

    /// Logically delete all live records matching `id`.
    /// Returns the number of newly deleted records (0 if none exist or all were already deleted).
    pub fn delete_by_id(&mut self, id: &str) -> u64

    /// Logically delete an entire indexed file and all records it emitted.
    /// Returns the number of newly deleted records (`None` if `path` is not an active indexed file).
    pub fn remove_file(&mut self, path: impl AsRef<Path>) -> Option<u64>

    /// Number of tombstoned (logically deleted) record slots still present in sealed segments.
    pub fn deleted_records(&self) -> u64
}
```

**Exact behavior & edge cases for each method:**
1. **`delete_handle(handle)`:**
   - Check `let Some(range) = self.segments.get(handle.segment) else { return false };`.
   - If `handle.slot >= range.count()`, return `false`.
   - Call `Arc::make_mut(&mut self.catalog).tombstones.mark_deleted(handle, range.count())`.
   - Increment `catalog.revision += 1` if it returned `true`! (So `summary.revision` reflects the mutated state!)
2. **`delete_by_id(id)`:**
   - Look up all published rows for `id` via `self.catalog.routes` (bounded by `physical_len`).
   - For each physical row, map to `handle = self.catalog.sources.handle(row)` and call `tombstones.mark_deleted(handle, ranges[handle.segment].count())`.
   - Count newly deleted records; if `> 0`, increment `catalog.revision += 1`. Return count.
3. **`remove_file(path)`:**
   - Canonicalize/match path the same way `record_id` looks up `self.catalog.routes.read().unwrap().paths.get(path)`.
   - Also check `removed_files`: if `file` is already marked removed, return `None`.
   - Look up `placement`: if `Some(p)` (indexed file, even with `p.count == 0` empty file!), mark `p.first..p.first + p.count` in `tombstones`, insert `file` into `removed_files`, increment `catalog.revision += 1`, and return `Some(newly_deleted)`.
   - If the path was a failed file (not placed, in `self.failures`), remove it from `self.failures`, mark `file` in `removed_files`, increment `catalog.revision += 1`, and return `Some(0)`.
   - If path is unknown, return `None`.

---

## 5. Exact wiring through query execution and `FileCatalog`

### 5.1 Query path (`crates/core/src/query/files.rs`)

In `FileCollection::collect_segment_bounds`:
```rust
for (index, &segment) in self.segments.iter().enumerate() {
    let (mut certain, mut possible) = filter.bounds(index, segment.count());
    let deleted = self.catalog.tombstones.segment(index);
    if !deleted.is_empty() {
        certain.subtract(deleted);
        possible.subtract(deleted);
    }
    possible.subtract(&certain);
    pending.extend(possible.iter().map(|slot| segment.ordinal(slot)));
    hits.push(SegmentHits {
        segment,
        slots: certain,
    });
}
```
**Check EVERY downstream consumer of `hits` and `pending`:**
1. **`scan_files`:** Only scans `pending` (and `certain` for `Computed` sort) — tombstoned records are NEVER opened or passed to `FileLoader::scan`!
2. **`select_page` (`InputOrder` dense path):**
   - Look at `query/files.rs:144-153`!
     - `hits[handle.segment].slots.contains(handle.slot)` is ALREADY `false` for every deleted slot because `certain` and `possible` had `deleted` subtracted!
     - Still verify `total as usize >= self.catalog.len().div_ceil(8)` (using live `len()`, or `physical_len().div_ceil(8)` — use `physical_len()` so dense iteration cost is compared against actual `input_record_handles()` work!).
3. **`select_page` (`InputOrder` sparse path, `Indexed` sort via `merge::file_page`, `Computed` sort):**
   - `hits` contains ZERO deleted slots → `total`, `offset`, `limit`, `page`, and `deliver_bytes` NEVER see a deleted record!
4. **Postcondition assertions in `query/files.rs`:**
   - Update `assert!(total <= self.catalog.len() as u64);` (still holds because `total <= live_len`!).
   - Add `assert!(pending.len() <= self.catalog.len());` (still holds because deleted slots were subtracted from `possible`!).
   - In `deliver_bytes` (debug/runtime check): `assert!(!self.tombstones.is_deleted(self.sources.handle(ordinal)));` — paired assertion proving no tombstoned slot can ever leak into delivery!

### 5.2 Catalog path (`crates/core/src/ingestion/files/catalog.rs`)

Check and update EVERY public method on `FileCatalog` and `FileCollection`:
1. **`FileCatalog::len()` / `is_empty()`:** Return live record count (`physical_len() - deleted_count`). Add `pub(crate) fn physical_len(&self) -> usize`.
   - **CRITICAL CHECK:** Update `metadata(id)` line 275 (`let limit = self.physical_len();`, NOT `self.len()`! Because `routes` stores physical row indices up to `physical_len`, using live `len()` there would hide live records near the end of the collection after deleting an early record!!).
   - Filter out deleted rows in `metadata(id)` via `!self.tombstones.is_deleted(self.sources.handle(row))`.
2. **`FileCatalog::resolve(handle)`:** Return `None` if `self.tombstones.is_deleted(handle)`.
3. **`FileCatalog::record_id(path, range)`:** Return `None` if `file` is in `removed_files` OR if the matched row's `RecordHandle` is deleted in `tombstones`.
4. **`FileCollection::files()`:** Skip file handles in `removed_files` (and for files with partially deleted records via `delete_handle`/`delete_by_id`, report remaining live record count in `FileStatus::Indexed(live_count)`!).
5. **`FileCatalog::input_record_handles()`:** Skip files in `removed_files` (and skip deleted slots if called directly outside `hits` filtering).

---

## 6. Exhaustive tests (`crates/core/src/ingestion/files/tombstones.test.rs`)

Wire `#[cfg(test)] #[path = "tombstones.test.rs"] mod tombstone_tests;` in `crates/core/src/ingestion/files/mod.rs`:

1. **`delete_handle` basics & idempotency:** Delete a single record, assert returns `true`; delete same handle again, assert returns `false` and `deleted_records()` does not double-count; out-of-range segment/slot returns `false`; `catalog().len()` decreases by 1; `revision()` increments only on actual deletion.
2. **`delete_by_id` with unique AND duplicate IDs:** Collection with 3 records sharing ID `"dup"` across 2 files/segments; `delete_by_id("dup")` returns `3`, `metadata("dup")` returns `[]`, calling `delete_by_id("dup")` again returns `0`.
3. **`remove_file` on single-record, multi-record, multi-segment (> 1 segment!), empty, and failed files:**
   - Multi-segment file spanning 2 segments (`segment_records = Some(64)`, 150 records): `remove_file` tombstones all 150 slots across both segments, returns `Some(150)`, second `remove_file` returns `None`, `files()` omits the file, `record_id` returns `None` for every range.
   - Deleting an early file does NOT hide live records at the end of the collection from `metadata(id)` (regression test for the `physical_len` vs `len` bug!).
4. **Full query & sort parity with tombstones:**
   - Test every query route after deleting records from the start, middle, and end of segments:
     - exact indexed filter (`Eq`, range `>=`/`<`)
     - whole-record FTS (`"needle"`) — assert deleted files are **never scanned** (`candidates_scanned` excludes deleted slots, and mutating/deleting the tombstoned file on disk does NOT cause `Error::StaleSource`!)
     - unindexed field filter
     - `SortRoute::InputOrder` (both dense and sparse paths!), `SortRoute::Indexed` (asc/desc), `SortRoute::Computed` (asc/desc, including `deferred` pass!)
     - pagination (`offset`, `limit`) and `FileDelivery::Bytes` (exact bytes, `delivery_files_opened`, `payload_bytes_reused`).
5. **Snapshot isolation:** Clone/snapshot a `FileCollection` (or keep an earlier `Arc<FileCatalog>`), delete records on the mutable collection, assert the earlier snapshot still sees the deleted records while the mutated collection does not.
6. **Delete all records:** Delete every record in a collection → `catalog().is_empty()`, queries return `total == 0, emitted == 0, first_hit_ns == None`, zero scans and zero opens.

---

## 7. Validation and benchmarks

Run all repository validation commands in `../obj-integration-persistent-incremental-index`:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test --workspace --doc --all-features --locked --offline
```

Verify every new/modified function is ≤ 70 lines.

**Release benchmarks:**
1. `bench_musenalm_json` (0 tombstones): confirm **zero regression** vs Milestone 1 on build time, 150-query pass time, and RSS (verifying the empty-tombstones fast path is free).
2. Add a small micro-benchmark or measurement (e.g. via a `--delete-test` flag or scratch probe, reported in the implementation report) measuring:
   - Deleting 1,000 files (`remove_file`) on Musenalm 148k (should be < 1 ms!).
   - Running the 150-query pass with 10% tombstoned records vs 0% tombstoned records.

---

## 8. Milestone 2 Check-In Gate (STOP HERE)

1. Move this task to `docs/ai/done/persistent-index-2-tombstones.md`, append the `## Implementation report` with validation results, benchmarks, and function line counts, commit, and push on `integration/persistent-incremental-index`.
2. **STOP and report to the user:**
   - Confirm API ergonomics (`remove_file`, `delete_handle`, `delete_by_id`), zero-overhead benchmarks, and ask one explicit question before Milestone 3:
     - For Milestone 3, should incremental `add`/`update` stay strictly file-backed (`add_file`/`update_file`/`apply_changes`/`refresh`), or should it also include file-less in-memory `add(payload, id)`?
   - **Wait for explicit user approval before starting Milestone 3 (`persistent-index-3-delta-refresh.md`).**

---

## Implementation report

- **Task ID:** `persistent-index-2-tombstones`
- **Date:** 2026-11-30
- **Base commit on integration branch:** `e373da0fa8` (Milestone 1 completion; `main` base `9b44f8e3d1`)
- **Integration branch:** `integration/persistent-incremental-index`
- **Integration worktree:** `../obj-integration-persistent-incremental-index` (retained for Milestones 3–5)
- **User configuration decision:** Retained `RECORDS_PER_SEGMENT = 4096` as default.
- **Contributing branches and implementation commits (all pushed prior to this report commit):**
  - `329cef7af1` — `Add per-segment Tombstones, snapshot-safe deletion APIs, and query/catalog filtering`
  - `task/persistent-index-2-tombstones/tests` (`f3e64d0852`, merged in `4408a3d0d3`) — `test(files): add exhaustive Milestone 2 tombstone test suite`
  - `task/persistent-index-2-tombstones/bench` (`5429a7da93`, merged in `f080b15f3b`) — `bench: add --delete-bench mode to bench_musenalm_json`

### Summary of changes

- **Per-segment tombstones (`crates/core/src/ingestion/files/tombstones.rs`):**
  - Implemented `Tombstones` holding `per_segment: Vec<Slots>`, `deleted_count: u64`, and `removed_files: HashSet<usize>` with O(1) `is_empty()` / `is_deleted()` / `is_file_removed()` fast paths, idempotent `mark_deleted`, cross-segment `mark_range` and `deleted_in_range`, and `push_segment` / `per_segment` hooks ready for Milestones 3 and 4.
- **Snapshot-safe catalog & deletion APIs (`catalog.rs`, `live.rs`, `mod.rs`, `index/mod.rs`, `storage/{backend,field,text}.rs`):**
  - Derived `Clone` on `Index`/`Backend`/`FieldIndex`/`TextIndex`/`Sources`/`FileCatalog` and implemented `Clone for FileCollection<L>` (copy-on-write via `Arc::make_mut(&mut self.catalog)`).
  - Separated `FileCatalog::source_revision` (immutable publication fence into shared `FileTable` pages) from `FileCatalog::revision` (incremented on mutations) so mutating an in-progress `LiveBuild::snapshot` cannot expose files published later by the background build.
  - Added `FileCatalog::physical_len`, `FileCatalog::deleted_len`, live `FileCatalog::len`, and `FileCollection::{delete_handle, delete_by_id, remove_file, deleted_records}`.
  - Updated `FileCatalog::{record_id, metadata, resolve, input_record_handles}` and `FileCollection::files` (omitting removed files and reporting remaining live record counts in `FileStatus::Indexed(live_count)`).
- **Query & delivery filtering (`crates/core/src/query/files.rs`, `crates/core/src/ingestion/files/delivery.rs`):**
  - Subtracted `tombstones.segment(index)` from both `certain` and `possible` in `collect_segment_bounds` before Phase 1 scanning and Phase 2 delivery; updated dense `InputOrder` threshold to `physical_len().div_ceil(8)`; added paired non-deleted assertions in both `Locator` and `Bytes` delivery paths.
- **Exhaustive tests (`crates/core/src/ingestion/files/tombstones.test.rs`):**
  - Added 13 comprehensive tests covering `Tombstones` unit behavior, `delete_handle`, `delete_by_id` (unique + multi-segment duplicates), `remove_file` (single/multi-record/multi-segment/empty/failed + `physical_len` regression), full query/sort/FTS/stale-source/deferred-computed-sort/delivery parity, cloned & mid-build snapshot isolation, and delete-all.
- **Delete benchmark (`crates/loader-json/examples/bench_musenalm_json/main.rs`):**
  - Added `--delete-bench` measuring 1,000-file deletion, 10% corpus deletion, and 150-query pass comparison with monotonicity and page-size assertions.

### TigerStyle & code audit

- Audited all 12 files added/modified in Milestone 2 (`e373da0fa8..HEAD`):
  - **Function length:** Zero violations (> 70 lines). Max function across all touched files is `70` lines (pre-existing `run` in `bench_musenalm_json`); max new/modified function is `65` lines (`mutating_mid_build_snapshot_does_not_leak_later_published_files` in `tombstones.test.rs`; `63` lines in production code `query/files.rs::execute`).
  - **Unsafe usage:** Zero new `unsafe`.
  - **Assertions & comments:** ≥ 2 meaningful assertions per new function, doc comments on all new structs/enums, separate `.test.rs` file.

### Validation outcomes

All checks passed cleanly with 0 warnings and 0 failures:
- `cargo fmt --all --check` — **passed**
- `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings` — **passed**
- `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` — **passed**
- `cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings` — **passed**
- `cargo test --workspace --all-targets --all-features --locked --offline` — **passed** (`168` core + `6` loader-json tests, including all `13` new `tombstone_tests`)
- `cargo test --workspace --doc --all-features --locked --offline` — **passed** (`5` doc tests)
- `cargo test --workspace --all-targets --locked --offline` — **passed** (`168` core + `6` loader-json tests)
- `cargo test -p obj-core --no-default-features --locked --offline` — **passed** (`120` core + `3` doc tests)

### Benchmarks

- **Environment:** Fedora 44, Linux `7.3.3-200.fc44.x86_64`, Intel Core i9-13900K (24 cores / 32 threads), `rustc 1.100.0`, release profile, warm OS page cache, 5-run medians, RSS via `/usr/bin/time -f %M`.

#### 1. Zero-tombstone fast path (`bench_musenalm_json`, `flat / packed / 4096`)

| Metric | Milestone 1 (`e373da0fa8`) | Milestone 2 (`f080b15f3b`, 0% tombstones) | Delta |
|---|---:|---:|---:|
| Build total | 362.3 ms | 359.7 ms | -0.7% (no regression) |
| After discovery | 110.8 ms | 108.8 ms | -1.8% |
| Worker insert CPU | 591.0 ms | 583.3 ms | -1.3% |
| 150-query pass | 1915.2 ms | 1873.1 ms | -2.2% (no regression) |
| Indexed 20Q (`Q044`–`Q060`, `Q134`–`Q136`) | 12.99 ms | 13.08 ms | +0.09 ms |
| FTS 29Q (`Q001`–`Q029`) | 366.0 ms | 358.5 ms | -2.1% |
| Peak RSS | 326.7 MiB | 327.6 MiB | +0.9 MiB (within noise) |

#### 2. Deletion & 10%-tombstoned query benchmark (`bench_musenalm_json --delete-bench`, 5-run median)

| Metric | Value |
|---|---:|
| Baseline live records | 148,486 |
| Delete 1,000 files (`remove_file` on `contents`) | **0.378 ms** (~0.38 µs/file; target < 1 ms) |
| Delete 10% of corpus (`14,850` files / `14,850` records across 7 collections) | **4.794 ms** |
| 150-query pass (0% tombstones) | 1884.1 ms |
| 150-query pass (10% tombstones) | **1746.4 ms** (-7.3%) |
| Indexed 20Q (0% → 10% tombstones) | 12.86 ms → 12.85 ms |
| FTS 29Q (0% → 10% tombstones) | 360.9 ms → **331.8 ms** (-8.1%) |
| Correctness checks (`all_page_sizes_ok`, `all_totals_monotonic`) | `true` / `true` (150/150 queries) |

### Worktree status

- Merged subordinate worktrees `../obj-task-persistent-index-2-tombstones-tests` and `../obj-task-persistent-index-2-tombstones-bench` removed after verification.
- Integration worktree `../obj-integration-persistent-incremental-index` (`integration/persistent-incremental-index`) retained intact for Milestones 3–5.
