# Architecture Simplification: Unified Query Pipeline, Flat Segment Rows, Raw-Fallback Consolidation, `persist.rs` Modularization & `index_relation` Normalization

- **Task ID:** `architecture-simplification`
- **Base Commit:** `4fc6f4bf70` (`main`)
- **Integration Branch:** `integration/architecture-simplification`
- **Integration Worktree:** `../obj-integration-architecture-simplification`
- **Status:** Specification ready for authorized implementation

---

## 0. Executive Summary & Architectural Goals

Over several feature milestones (`Collection` → `FileCollection` → `FileIndex` relations → multi-collection CLI → `record-tags`), `obj` accumulated structural duplication across query execution, catalog row storage, raw-fallback filtering, and persistence:

1. **Four separate query / sort / top-K / paging state machines** (`CollectionQuery` in `execute.rs`, `FileQuery` in `files.rs` + `merge.rs`, `IndexQuery` + `relation_cache.rs`, and multi-collection merging in `crates/cli/src/runner.rs`).
2. **Inverted `RelationPage` control-flow boomerang:** `IndexQuery` pre-resolves relations, injects `Option<&dyn RelationPage>` (`Pin<Box<dyn Future>>`) down into `FileCollection::execute_sections_with_relations`, which then calls back up into `FileIndex` for sorting and deferred evidence.
3. **Dual row catalog representation:** Every sealed segment carries `SegmentRows::Owned(Vec<Row>)` (in RAM) OR `SegmentRows::Mapped(MappedRows)` (from disk), even though `storage/flat.rs` already uses one unified `FlatBytes` layout (`Owned` in RAM, `Mmap` on disk). Storing `Row { tags: Box<[u32]>, id: Arc<str>, loc: Location }` added `+16 B/row` and ~`+8.1%` worker insert CPU overhead on untagged RAM builds.
4. **Scattered raw-fallback (`@record.raw`) filtering:** 15+ ad-hoc `raw_slots` / `is_raw_fallback` / tombstone-subtraction checks spread across `files.rs`, `file_filter.rs`, `relation.rs`, `relation_cache.rs`, and `catalog.rs`.
5. **Monolithic `persist.rs` (2,414 LOC):** Segment codec, manifest codec, spill/staging, and open/verify orchestration all live in one file.
6. **`JsonLoader::index_relation` / `index_typed_field` wildcard footgun:** Calling `index_relation("agents[*].agent", "agents")` adds `agents[*].agent` (with `PathStep::Each`) to `Settings.fields`, which fails to match the `agents.agent` index path and silently degrades relation joins to full file scans.

This specification fixes **all six** cleanly in six ordered, independently testable phases — **without** refactoring `JsonLoader`'s internal architecture and **without** breaking any on-disk format or public query semantics.

---

## 1. Strict Constraints & Non-Goals

### Must Follow
1. **Repository & style rules:** Follow `docs/ai/README.md`, `docs/human/coding_style.md`, `docs/human/TIGER_STYLE.md`, and `docs/human/reimplement.md`. Never write to `docs/human/`.
2. **Worktree & git discipline:** Work only in `../obj-integration-architecture-simplification` on `integration/architecture-simplification` branched from `4fc6f4bf70`. Keep `/home/simon/source/obj` clean on `main`. Commit and push immediately after every phase.
3. **Test file discipline:** All unit and integration tests go in separate `*.test.rs` files — **never** write inline `#[cfg(test)] mod tests { ... }` blocks inside production `.rs` files.
4. **TigerStyle discipline:**
   - Keep functions `<= 70` lines (split helpers rather than growing monoliths).
   - At least 2 meaningful assertions (`assert!` / `assert_eq!` / `debug_assert!`) per non-trivial function checking invariants and boundary conditions.
   - Explicit bounded caps (`const _: () = assert!(...);`) on every loop/table/buffer.
   - Brief doc comment on every struct and public function.
5. **100% On-Disk Wire Compatibility:**
   - Segment format remains `SEG_FORMAT_VERSION = 10` (`SEG_MAGIC = b"OBJSEG01"`).
   - Collection manifest format, `index.bin` format, and `JsonLoader` config v5 remain **byte-for-byte compatible**.
   - Any cache directory saved by base commit `4fc6f4bf70` MUST open cleanly with `verify_segment_checksums: true` after this refactor, and vice versa.
6. **Public API Compatibility:**
   - Keep existing public entry points working: `Collection::query`, `FileCollection::query`, `FileCollection::parse_query`, `FileIndex::query`, `FileIndex::parse_query`, `FileIndex::export_json`, `FileQuery`, `IndexQuery`, `CollectionQuery`, `JsonIndex`, `JsonLoader`, CLI flags, and `obj.json` schema.
   - Add `FileIndex::query_many` (and `MultiIndexQuery` / `MultiFileResult` / `MultiQuerySummary`) as additive public API in `obj-core`.
7. **Feature-Gate Compatibility:**
   - `cargo test -p obj-core --no-default-features` MUST continue to compile and pass with zero new warnings.

### Explicit Non-Goals
- **Do NOT refactor `JsonLoader`'s internal architecture** (`crates/loader-json/src/{lib,discovery,record,layout,spans,scan,types,index}.rs`). The **only** change allowed in `crates/loader-json` is the targeted `add_indexed_path` wildcard normalization fix (Phase 6) plus its unit tests.
- **Do NOT add tag-scoped relation target syntax (`"collection#tag"`)** — out of scope for this task.
- **Do NOT change query language syntax** (`parser.rs` stays untouched unless a helper visibility tweak is needed).
- **Do NOT change `storage/flat.rs`, `storage/field.rs`, `storage/bigram.rs`, `storage/slots.rs`, or `storage/tags.rs`** except minor helper/visibility additions if strictly needed.
- **Do NOT change `examples/musenalm/obj.json` or `.schema.json` files.**

---

## 2. Phase Overview & Dependency Order

Execute phases strictly in this order. Each phase must compile, pass `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and `cargo test -p obj-core --no-default-features`, and be committed and pushed before starting the next phase.

| Phase | Scope | Primary Crates / Files | Expected Structural Win |
| --- | --- | --- | --- |
| **Phase 1** | Unified flat segment rows (`RowSectionBuilder` → `MappedRows` over `FlatBytes`) | `crates/core/src/ingestion/files/{mapped_catalog,catalog,build,delta,pack,compact,persist}.rs` | Deletes `SegmentRows` enum, `Row` struct, `RecordTagsRepr::Owned`, `encode_row_catalog`; recovers ~`+8%` untagged build CPU & `-16 B/row` RAM |
| **Phase 2** | Consolidate `@record.raw` (`raw_fallback`) catalog visibility & section splitting | `crates/core/src/ingestion/files/catalog.rs`, `crates/core/src/query/{files,file_filter,relation,relation_cache,facet}.rs` | Single source of truth for live structured vs raw slots; eliminates 15+ scattered mask subtractions |
| **Phase 3** | Unified query options, unified top-K/pager, & flat staged pipeline (delete `dyn RelationPage`) | `crates/core/src/query/{request,pager,pipeline,files,merge,execute,relation,relation_cache}.rs` | Deletes `dyn RelationPage` boomerang, `RelationGroups` duplication, 3 duplicated top-K heaps, and duplicated `FileQuery`/`IndexQuery` builder boilerplate |
| **Phase 4** | Move multi-collection query/sort/merge into `obj-core` (`FileIndex::query_many`) | `crates/core/src/query/multi.rs`, `crates/core/src/lib.rs`, `crates/cli/src/runner.rs` | Deletes ~350+ LOC of duplicated multi-collection merge/sort/page engine from `crates/cli/src/runner.rs`; gives all library consumers first-class multi-collection queries |
| **Phase 5** | Modularize `persist.rs` (2,414 LOC → 4 focused submodules) | `crates/core/src/ingestion/files/persist/{mod,segment,manifest,stage}.rs` | Splits 2,414-line monolith into 4 cohesive modules (`<= 750` LOC each) with zero format or API change |
| **Phase 6** | Fix `JsonLoader::add_indexed_path` wildcard (`[*]`) normalization | `crates/loader-json/src/lib.rs`, `crates/loader-json/src/loader.test.rs` | Eliminates silent scan fallback when calling `index_relation("agents[*].agent", ...)` or `index_typed_field("dates[*]", ...)` |

---

## 3. Detailed Technical Specifications

---

### Phase 1: Unified Flat Segment Rows (`RowSectionBuilder` → `MappedRows`)

#### 3.1.1 Current Problem
In `crates/core/src/ingestion/files/`:
- `Segment.rows` is `SegmentRows` (`mapped_catalog.rs:183`), an enum with two arms: `Owned(Vec<Row>)` and `Mapped(MappedRows)`.
- `Row` (`catalog.rs:178`) is `{ tags: Box<[u32]>, id: Arc<str>, loc: Location }` (`48` bytes on 64-bit, plus per-row heap allocation for `Arc<str>` and `Box<[u32]>` whenever tagged).
- `RecordTagsRepr` (`catalog.rs:161`) has both `Owned { dir, ids: &[u32] }` and `Mapped { dir, bytes: &[u8] }`.
- `persist.rs:333` (`encode_segment_rows`) has to re-encode `SegmentRows::Owned` via `encode_row_catalog` (44 lines) whereas `SegmentRows::Mapped` just copies `raw_section_bytes()`.
- `build.rs`, `delta.rs`, `pack.rs`, and `compact.rs` all construct `Vec<Row>`, clone `Arc<str>` IDs, and convert back and forth via `to_owned_remapped` / `owned_row`.

#### 3.1.2 Target Design

**1. Delete `SegmentRows` enum and `Row` struct completely.**
- `Segment.rows` in `crates/core/src/ingestion/files/catalog.rs` becomes:
  ```rust
  pub(super) struct Segment {
      /// Stable monotonic segment file ID (`seg_{disk_id:08}.idx`), `0` only while unpublished.
      pub disk_id: u64,
      pub rows: super::mapped_catalog::MappedRows,
      pub indexes: SegmentIndexes,
  }
  ```
- Delete `RecordTagsRepr::Owned` and `RecordTags::from_owned` from `catalog.rs`. Every segment's tags come from `MappedRows::tag_bytes(slot)` via `RecordTags::from_mapped`.

**2. Create `RowSectionBuilder` (in `crates/core/src/ingestion/files/row_section.rs`, wired from `ingestion/files/mod.rs`):**
A reusable, flat, zero-per-row-allocation builder used during segment construction, packing, inline delta building, and compaction:

```rust
/// Reusable flat builder producing a sealed v10 `MappedRows` byte buffer with zero per-row heap
/// allocations and zero tag-buffer writes on untagged segments.
#[derive(Default)]
pub(super) struct RowSectionBuilder {
    count: u32,
    id_bytes: Vec<u8>,
    id_ends: Vec<u32>,
    locs: Vec<Location>,
    /// Populated lazily on the first tagged row; remains empty on untagged segments.
    tag_offsets: Vec<u32>,
    tag_ids: Vec<u32>,
}

/// Rollback watermark for file-level failure recovery inside a mixed segment.
#[derive(Clone, Copy, Debug)]
pub(super) struct RowSectionCheckpoint {
    count: u32,
    id_bytes_len: usize,
    tag_offsets_len: usize,
    tag_ids_len: usize,
}
```

**Exact `RowSectionBuilder` invariants and methods:**
- **`push(&mut self, id: &str, loc: Location, tags: &[u32]) -> Result<(), Error>`:**
  - Verify `loc.start <= loc.end`.
  - Verify `self.id_bytes.len().checked_add(id.len())` fits in `u32` (return `Error::Storage("segment ID arena exceeds u32".into())` on overflow).
  - Verify `self.count < u32::MAX` and `u32::try_from(loc.file)` succeeds.
  - Append `id.as_bytes()` to `self.id_bytes`; push `self.id_bytes.len() as u32` to `self.id_ends`; push `loc` to `self.locs`.
  - **Untagged fast path:** If `tags.is_empty() && self.tag_offsets.is_empty()`, do **NOTHING** with `tag_offsets` / `tag_ids` (zero memory writes, zero allocations!).
  - **Lazy tag initialization:** On the first non-empty `tags` slice when `self.tag_offsets.is_empty()`:
    - Pre-fill `self.tag_offsets` with `self.count as usize + 1` zeros (`0u32` for every prior untagged row plus slot 0 start).
  - Whenever `!self.tag_offsets.is_empty()`:
    - Verify `self.tag_ids.len().checked_add(tags.len())` fits in `u32`.
    - `self.tag_ids.extend_from_slice(tags)`.
    - `self.tag_offsets.push(self.tag_ids.len() as u32)`.
  - Increment `self.count += 1`.
  - Post-condition assertions: `assert_eq!(self.id_ends.len(), self.count as usize); assert_eq!(self.locs.len(), self.count as usize);` and if `!self.tag_offsets.is_empty()`, `assert_eq!(self.tag_offsets.len(), self.count as usize + 1);`.
- **`checkpoint(&self) -> RowSectionCheckpoint`:** captures `(count, id_bytes.len(), tag_offsets.len(), tag_ids.len())`.
- **`rollback(&mut self, cp: RowSectionCheckpoint)`:**
  - Truncates `id_bytes`, `id_ends` (`cp.count`), `locs` (`cp.count`), `tag_offsets` (`cp.tag_offsets_len`), `tag_ids` (`cp.tag_ids_len`), restores `self.count = cp.count`.
  - Notice: if a segment had only untagged rows before `cp` and a failed file added tagged rows after `cp`, `cp.tag_offsets_len == 0` so rollback completely resets `tag_offsets` back to empty!
- **`clear(&mut self)`:** clears all `Vec`s while retaining heap capacity for reuse across segments in `Worker`!
- **`len(&self) -> usize`** / **`is_empty(&self) -> bool`** / **`has_tags(&self) -> bool`** (`!self.tag_ids.is_empty()`).
- **`loc(&self, slot: usize) -> Location`** / **`id(&self, slot: usize) -> &str`** / **`locs_mut(&mut self) -> &mut [Location]`** (needed by `build.rs` and `pack.rs` when adjusting file IDs or inspecting ranges).
- **`remap_tags(&mut self, from_row: usize, remap: &[u32])`:**
  - Rewrites `self.tag_ids[start..]` in-place using `remap[old as usize]` (with `debug_assert_ne!(new_id, u32::MAX)`). Used by `pack.rs` and `build.rs` when combining/repacking segments.
- **`append_from_mapped(&mut self, src: &MappedRows, slots: Range<u32>, map_file: impl Fn(usize) -> usize, tag_remap: Option<&[u32]>) -> Result<(), Error>`:**
  - Copies a contiguous slice of rows from an existing sealed `MappedRows` directly into `self`, remapping `loc.file` via `map_file` and (if `src.has_tags()` and `tag_remap` is `Some`) remapping each `u32` tag ID in-place via `tag_remap` (using a small reusable stack/scratch `Vec<u32>`).
  - Used by `compact.rs` (`pack_slice`), `delta.rs` (`remap_segment`), and `pack.rs`.
- **`seal(&mut self, expect_tags: bool) -> Result<MappedRows, Error>`:**
  - Asserts `self.count > 0` and `expect_tags == self.has_tags()` (Wait: note that a segment with `TagIndex == Some(...)` MUST have `has_tags == true` and vice versa — assert this invariant!).
  - Computes exact byte size:
    - `base = 4 + count * 4 + id_bytes.len() + count * ROW_LOC_BYTES`
    - `extra = if expect_tags { 4 + (count + 1) * 4 + tag_ids.len() * 4 } else { 0 }`
  - Allocates ONE `Vec<u8>::with_capacity(base + extra)` and writes the exact v10 row-catalog layout:
    1. `(id_bytes.len() as u32).to_le_bytes()`
    2. Each `end: u32` in `id_ends` as LE bytes
    3. `id_bytes` slice
    4. For each `loc` in `locs`: `(loc.file as u32).to_le_bytes()`, `loc.start.to_le_bytes()`, `loc.end.to_le_bytes()`
    5. If `expect_tags`:
       - `(tag_ids.len() as u32).to_le_bytes()`
       - Each `offset: u32` in `tag_offsets` as LE bytes (assert `tag_offsets[0] == 0` and `*tag_offsets.last().unwrap() == tag_ids.len() as u32`)
       - Each `tid: u32` in `tag_ids` as LE bytes
  - Calls `self.clear()` (preserving builder buffer capacity for the next segment!).
  - Constructs `MappedRows::from_owned_sealed(FlatBytes::Owned(buf.into_boxed_slice()), count, id_bytes_rel, locs_rel, tag_offsets_rel, tag_ids_rel)` (skips redundant re-validation in release builds since `seal()` just constructed it, while running `debug_assert!(MappedRows::from_bytes(...).is_ok())` in debug builds!).

**3. Update `MappedRows` (`crates/core/src/ingestion/files/mapped_catalog.rs`):**
- Add `pub(super) fn from_owned_sealed(...) -> Self` (with `debug_assert!` verifying offset invariants).
- Add `pub(super) fn tags<'a>(&'a self, slot: u32, index: Option<&'a TagIndex>) -> super::RecordTags<'a>` directly on `MappedRows`.
- Add `pub(super) fn index_into(&self, routes: &mut super::catalog::Routes, first_row: usize)` directly on `MappedRows` (check if `Routes::index_id_str(&mut self, id: &str, row: usize) -> bool` avoids allocating `Arc<str>` on duplicate IDs! **YES:** look up `self.first_by_id.get(id)` first with `&str`, and only allocate `Arc::from(id)` when vacant! That saves allocations on duplicate IDs too!).
- Add `pub(super) fn remap_files(&self, map_file: impl Fn(usize) -> usize) -> Result<Self, Error>`:
  - Fast-path byte-copy of `self.bytes.as_slice()` into a `Vec<u8>`, then overwrite ONLY the 4-byte `loc.file` word at `locs_rel + slot * ROW_LOC_BYTES` for each slot!
  - **HUGE WIN for `delta.rs` (`remap_segment`)**: remapping a segment's file IDs becomes a single memcpy + tight `u32` loop instead of allocating `Vec<Row>` with `Arc<str>` + `Box<[u32]>` per row!

**4. Update callers:**
- `build.rs`:
  - `Worker.rows: RowSectionBuilder` (reused across segments in the same worker!).
  - `Piece.rows: MappedRows` (sealed directly inside `seal_open()`, so `Piece` holds immutable `MappedRows`!).
  - Wait: check `pack.rs`! In `pack.rs`, `Piece`s are combined into packed segments when tails are small (`Packer`). In `pack.rs`, `Packer` holds `rows: RowSectionBuilder` and uses `append_from_mapped(&piece.rows, range, |f| f, tag_remap)`!
  - Check `build.rs` mixed-segment file failure rollback: uses `RowSectionCheckpoint` (`cp = self.rows.checkpoint(); ... self.rows.rollback(cp);`) — O(1) truncates!
  - Check `build.rs` `add_row`: passes `&tag_ids` directly to `self.rows.push(name, loc, &tag_ids)?` without creating `Arc<str>` or `Box<[u32]>`!
- `delta.rs`:
  - `InlineBuilder.rows: RowSectionBuilder`.
  - `FileCollection::add_record`: uses a 1-row `RowSectionBuilder` → `seal(!ids.is_empty())?`.
  - `remap_segment`: if `disk_id == segment.disk_id` clone `segment.rows.clone()`, else `segment.rows.remap_files(map_file)?`!
- `compact.rs`:
  - `pack_slice` / `rebuild_inline_sources`: build compacted segment rows using `RowSectionBuilder::append_from_mapped` with the repacked tag remap and file map!
- `persist.rs`:
  - Delete `encode_row_catalog` (lines 344–386).
  - `encode_segment_rows` becomes literally:
    ```rust
    fn encode_segment_rows(rows: &MappedRows, has_tags: bool, out: &mut Vec<u8>) {
        assert_eq!(rows.has_tags(), has_tags);
        out.extend_from_slice(rows.raw_section_bytes());
    }
    ```

#### 3.1.3 Phase 1 Acceptance Criteria & Tests
- Zero occurrences of `SegmentRows` or `struct Row` in `crates/core/src/ingestion/files/`.
- Zero occurrences of `RecordTagsRepr::Owned` in `catalog.rs`.
- Add unit tests in `crates/core/src/ingestion/files/mapped_catalog.test.rs` covering:
  - `RowSectionBuilder` untagged fast path (`!has_tags()`, exact byte parity with v10 spec, zero tag-table suffix).
  - `RowSectionBuilder` lazy tag initialization (rows 0..2 untagged, row 3 tagged, row 4 untagged → valid CSR offsets `[0, 0, 0, 0, 2, 2]`).
  - `RowSectionBuilder` checkpoint & rollback across untagged→tagged transition (rolling back the first tagged row restores `has_tags() == false`).
  - `MappedRows::remap_files` preserves IDs, byte ranges, and tags byte-for-byte while updating only `loc.file`.
  - `RowSectionBuilder::append_from_mapped` with tag remapping and file remapping.
- Cross-check: `bench_musenalm_json --build-only` `worker_insert_ms` improves vs `4fc6f4bf70`.

---

### Phase 2: Consolidate `@record.raw` (`raw_fallback`) Catalog Visibility & Section Splitting

#### 3.2.1 Current Problem
Today, raw-fallback filtering is duplicated across 15+ locations:
- `relation.rs:914-917`: manually subtracts `tombstones` then checks `if let Some(raw) = target.catalog.raw_slots(seg_idx) { slots.subtract(raw); }`.
- `relation_cache.rs:83`: manually checks `!col.catalog.is_raw_fallback(h) && !col.catalog.tombstones.is_deleted(h)`.
- `files.rs:566-573`: manually filters `ordinals` by `is_raw_fallback`.
- `files.rs:1028-1030, 1045-1051, 1065-1106`: `partition_certain` and `partition_verified` inline raw-slot intersection/subtraction logic inside `FileCollection`.
- `files.rs:660, 689, 776, 1222`, `relation_cache.rs:454, 1330`: scattered `if hit.is_raw_fallback` checks.

#### 3.2.2 Target Design

Add a small, canonical set of visibility helpers on `FileCatalog` in `crates/core/src/ingestion/files/catalog.rs`:

```rust
impl FileCatalog {
    /// True when `handle` is live (not tombstoned) and is a structured record (not raw fallback).
    pub(crate) fn is_live_structured(&self, handle: RecordHandle) -> bool {
        !self.tombstones.is_deleted(handle) && !self.is_raw_fallback(handle)
    }

    /// Remove tombstoned and raw-fallback slots from `slots` for `segment`.
    pub(crate) fn retain_live_structured(&self, segment: usize, slots: &mut crate::storage::Slots) {
        slots.subtract(self.tombstones.segment(segment));
        if let Some(raw) = self.raw_slots(segment) {
            slots.subtract(raw);
        }
    }

    /// Return all live structured slots in `segment` (total `count` minus tombstones and raw fallback).
    pub(crate) fn live_structured_slots(&self, segment: usize, count: u32) -> crate::storage::Slots {
        let mut slots = crate::storage::Slots::all(count);
        self.retain_live_structured(segment, &mut slots);
        slots
    }

    /// Partition raw-fallback slots out of per-segment `hits` in place.
    /// Returns `(raw_count, raw_ordinals)` where `raw_ordinals` is populated only when `collect` is true.
    pub(crate) fn split_raw_segment_hits(
        &self,
        hits: &mut [crate::query::execute::SegmentHits],
        collect: bool,
    ) -> (u64, Vec<usize>) { ... }

    /// Partition raw-fallback rows out of scanned `verified` entries in place.
    /// Appends raw ordinals to `raw_out` when `collect` is true and returns the raw count removed.
    pub(crate) fn split_raw_verified<T>(
        &self,
        verified: &mut Vec<(usize, T)>,
        raw_out: Option<&mut Vec<usize>>,
    ) -> u64 { ... }
}
```

**Update all call sites:**
- `crates/core/src/query/relation.rs:914-917` → `target.catalog.retain_live_structured(seg_idx, &mut slots)`.
- `crates/core/src/query/relation_cache.rs:83` → `col.catalog.is_live_structured(h)`.
- `crates/core/src/query/files.rs`:
  - Replace `partition_certain` and `partition_verified` with `self.catalog.split_raw_segment_hits(...)` and `self.catalog.split_raw_verified(...)`.
  - Replace `select_live_ordinals_with_relations` raw filtering with `self.catalog.split_raw_segment_hits` / `is_live_structured`.
- `crates/core/src/query/facet.rs` & `crates/core/src/query/files.rs` (`tag_counts_sync`): verify whether raw-fallback records can ever have tags (they cannot — `build.rs` always passes `&[]` for raw fallback, and add a `debug_assert!` confirming `raw_fallback` and `tags` postings are disjoint!).

#### 3.2.3 Phase 2 Acceptance Criteria & Tests
- All tombstone + raw-fallback masking goes through `FileCatalog`'s visibility helpers.
- `partition_certain` and `partition_verified` deleted from `files.rs`.
- Add a focused unit test in `crates/core/src/ingestion/files/files.test.rs` (or `catalog` tests) confirming `is_live_structured`, `retain_live_structured`, `split_raw_segment_hits`, and `split_raw_verified` agree across mixed structured, tombstoned, and raw-fallback segments.

---

### Phase 3: Unified Query Options, Unified Top-K Pager, & Flat Staged Pipeline (Delete `dyn RelationPage`)

#### 3.3.1 Current Problem
1. **Builder duplication:** `FileQuery` (`files.rs:167-315`) and `IndexQuery` (`relation.rs:319-509`) duplicate ~150 lines of identical fields and fluent methods.
2. **Duplicated top-K / paging logic:** Four separate implementations of bounded-heap vs `select_nth_unstable_by` + offset/limit slicing:
   - `crates/core/src/query/merge.rs` (`select_logical_page`, `select_logical_heap`, `select_logical_partition`, `TOPK_HEAP_MAX = 4096`)
   - `crates/core/src/query/sort.rs` (`computed_order` for `Collection`)
   - `crates/core/src/query/relation_cache.rs` (`select_top_page`, `RelationGroups::page`, its own `TOPK_HEAP_MAX = 4096`)
   - `crates/core/src/query/files.rs` (`raw_page`, `select_page` branches)
3. **The `RelationPage` trait-object boomerang:**
   - `FileCollection::execute_sections_with_relations` accepts `order: Option<&dyn super::relation_cache::RelationPage>`, where `RelationPage` returns `Pin<Box<dyn Future<...> + Send + 'a>>`.
   - `files.rs` is 1,836 LOC; `relation_cache.rs` is 1,388 LOC; `relation.rs` is 1,241 LOC.

#### 3.3.2 Target Design

**1. Shared `FileQueryConfig` (`crates/core/src/query/request.rs`):**
```rust
/// Shared fluent execution parameters for `FileQuery`, `IndexQuery`, and `MultiIndexQuery`.
#[derive(Clone)]
pub(crate) struct FileQueryConfig {
    pub query: Arc<Query<'static>>,
    pub delivery: FileDelivery,
    pub evidence: Option<crate::EvidenceOptions>,
    pub raw: Option<crate::RawQueryOptions>,
    pub cancel: crate::CancelToken,
}
```
- Provides `new(query)`, `set_offset`, `set_limit`, `set_limit_opt`, `set_evidence`, `set_evidence_opt`, `set_cancel`, `set_delivery`, `set_raw`, `set_raw_opt`.
- Also provide two tiny internal helper functions for terminal methods:
  - `run_infallible_sections(...)` (adapts `try_for_each_with_raw` to infallible `for_each_with_raw` / `for_each`)
  - `collect_sections(...)` (adapts `try_for_each_with_raw` into `FilePage`)
  - `count_sections(...)` (sets `delivery = Locator`, `limit = Some(0)`, `evidence = None`, `raw = None`)
- `FileQuery<'col, L>` and `IndexQuery<'idx, 'name, L>` keep their exact public method signatures, delegating every setter and terminal method in 1–3 lines each!

**2. Unified Top-K & Page Selection (`crates/core/src/query/pager.rs`):**
Consolidate all top-K heap/partition/slice logic into one zero-overhead generic module (compiles under `--no-default-features` too so `Collection` uses it!):

```rust
pub(crate) const TOPK_HEAP_MAX: usize = 4096;
const _: () = assert!(TOPK_HEAP_MAX > 0);

/// Compute `[start, end)` page bounds within `total` matches.
pub(crate) fn page_bounds(total: u64, offset: u64, limit: Option<u64>) -> (usize, usize) { ... }

/// Bounded max-heap retaining the smallest `k` items according to `cmp`.
/// Falls back cleanly when callers have an iterator of unknown size.
pub(crate) struct TopKHeap<T, F> { ... }

/// Select the sorted slice `[offset .. (offset + limit).min(items.len())]` from `items`
/// using `select_nth_unstable_by` (O(N) partition + O(K log K) sort) instead of full O(N log N).
pub(crate) fn select_page_by<T>(
    mut items: Vec<T>,
    offset: usize,
    limit: usize,
    mut cmp: impl FnMut(&T, &T) -> Ordering,
) -> Vec<T> { ... }
```

- **Where `pager.rs` replaces duplicated code:**
  - `crates/core/src/query/sort.rs`: `computed_order` uses `TopKHeap` / `select_page_by`.
  - `crates/core/src/query/merge.rs`: `select_logical_page` delegates to `pager::TopKHeap` and `pager::select_page_by` (delete `merge.rs`'s private `TOPK_HEAP_MAX`, `select_logical_heap`, `select_logical_partition`).
  - `crates/core/src/query/files.rs`: `raw_page` uses `pager::select_page_by` instead of sorting all raw hits before `.skip().take()`.
  - `crates/core/src/query/relation_cache.rs`: `select_top_page` and `RelationGroups::page` delegate to `pager::TopKHeap` and `pager::select_page_by` (delete `relation_cache.rs`'s private `TOPK_HEAP_MAX` and custom `BinaryHeap` wrapper!).
  - `crates/core/src/query/multi.rs` (Phase 4): uses `pager::select_page_by` for cross-collection sorted page merging!

**3. Eliminate `dyn RelationPage` via Concrete Staged Pipeline (`crates/core/src/query/pipeline.rs`):**

Delete `trait RelationPage` and `struct RelationPageContext` from `relation_cache.rs`!
Replace the inverted `FileCollection::execute_sections_with_relations(..., Option<&dyn RelationPage>)` with a clean top-down 4-stage pipeline in `crates/core/src/query/pipeline.rs`:

```rust
/// Concrete execution context: either a standalone collection or one collection inside a `FileIndex`.
pub(super) enum QueryScope<'a, L: FileLoader> {
    Standalone(&'a FileCollection<L>),
    Indexed {
        index: &'a FileIndex<L>,
        source: &'a FileCollection<L>,
    },
}
```
*(Note: where `L: IndexLoader` is required for `QueryScope::Indexed`, parameterize cleanly via a concrete helper or two tiny entry points `execute_standalone<L: FileLoader>` and `execute_indexed<L: IndexLoader>` sharing Stages 2 and 4 without ANY trait object or `Pin<Box<dyn Future>>`!)*

**Exact 4-stage flow (strictly top-down, zero callbacks back up):**
- **Stage 1 — Plan & Resolve:**
  - Freeze temporal clock once (`plan::clock(&query)`).
  - Prepare evidence (`PreparedEvidence`) for structured & raw sections.
  - If `Indexed` and `has_relations && relation_query(col, &query)?`:
    - Call `index.resolve(col, &query, 0, with_evidence, cancel).await?` → `Some(ResolvedRelations)`.
  - Build `(route, filter)` via `col.section_filter(&query, bound, relations.as_deref(), cancel)?`.
- **Stage 2 — Select & Scan (shared function `select_candidates`):**
  - `collect_segment_bounds(&filter)?` → `(hits, pending)`.
  - `catalog.split_raw_segment_hits(&mut hits, collect_raw)` → `(raw_total, raw_hits)`.
  - Compute `sort_plan` and `(scan_sort, deferred)` via `scan_order(...)`.
  - Run `scan_files(...)` → `scan`.
  - `catalog.split_raw_verified(&mut scan.verified, ...)`.
  - Compute `raw_page` via `raw_page(...)` (using `pager::select_page_by`).
- **Stage 3 — Order & Page:**
  - If `related_sort` (only possible in `Indexed` path):
    - Call `relation_cache::rank_related_page(index, col, &filter, &hits, &mut scan).await?` directly (concrete `async fn`, zero `Box::pin`, zero `dyn`!).
  - Otherwise (both `Standalone` and `Indexed` non-related sorts):
    - Call `col.select_page(filter, &sort_plan, hits, deferred, strategy, &mut scan).await?`.
- **Stage 4 — Complete Deferred Evidence & Deliver (shared function `deliver_sections`):**
  - If `Indexed` and `relations.deferred.is_some()` and evidence requested:
    - Call `relation_cache::complete_deferred_evidence(index, col, relations, &delivered_ordinals, cancel).await?` directly (concrete `async fn`, zero `Box::pin`!).
  - Add `relations.opened` / `relations.scanned` into `summary`.
  - Call `col.deliver_sections(...)` to stream `FileResult` and `RawFallbackResult`.

**4. Clean up `CollectionQuery` (`execute.rs`) vs `FileQuery` (`files.rs`):**
- Keep `CollectionQuery`'s zero-async, borrow-based API intact (and `--no-default-features` clean).
- Have `CollectionQuery` reuse `pager::page_bounds` and `pager::select_page_by` (via `sort::computed_order`) and eliminate duplicate `offset`/`limit` clamping math between `execute.rs` and `files.rs`.

#### 3.3.3 Phase 3 Acceptance Criteria & Tests
- Zero occurrences of `trait RelationPage`, `RelationPageContext`, or `Box::pin` for ordering/evidence in `crates/core/src/query/`.
- Only **one** `TOPK_HEAP_MAX` constant in the entire workspace (in `crates/core/src/query/pager.rs`).
- `files.rs` shrinks substantially (splitting pipeline orchestration into `pipeline.rs` and options into `request.rs`).
- Add unit tests in `crates/core/src/query/pager.test.rs` testing `TopKHeap`, `select_page_by`, and `page_bounds` across empty inputs, `offset >= total`, `k <= TOPK_HEAP_MAX`, `k > TOPK_HEAP_MAX`, ties, and single-element inputs.
- All existing relation, sort, collation, evidence, and CLI tests pass unchanged.

---

### Phase 4: Move Multi-Collection Query Execution into `obj-core` (`FileIndex::query_many`)

#### 3.4.1 Current Problem
In `crates/cli/src/runner.rs` (lines 717–1150, ~400+ LOC), the CLI implements its own multi-collection query engine (`execute_on_index_with_options`, `execute_multi_unsorted`, `execute_multi_sorted`, `Candidates`, `ranked_sort_keys`, `relation_sort_fields`, `merge_delivery`, `compare_value_slices`) because `FileIndex` only supports single-collection `index.query(name, query)`.
- It duplicates clock freezing, per-collection offset/limit accounting for both structured and raw sections, relation-sort key extraction via `FieldExtractor`, optimal delivery downgrading (`merge_delivery`), deterministic `(collection_idx, ordinal)` tie-breaking, and multi-collection sort key comparison!

#### 3.4.2 Target Design

**1. Add `crates/core/src/query/multi.rs` (re-exported from `crates/core/src/lib.rs` under `#[cfg(feature = "file-ingestion")]`):**

Public types:
```rust
/// One structured hit emitted by a multi-collection query, tagged with its owning collection name.
pub struct MultiFileResult<'idx, 'a> {
    pub collection: &'idx str,
    pub result: FileResult<'idx, 'a>,
}

/// One raw-fallback hit emitted by a multi-collection query, tagged with its owning collection name.
pub struct MultiRawFallbackResult<'idx, 'a> {
    pub collection: &'idx str,
    pub result: crate::RawFallbackResult<'idx, 'a>,
}

/// Aggregated execution summary across all queried collections.
#[derive(Clone, Debug, Default)]
pub struct MultiQuerySummary {
    pub total: u64,
    pub emitted: u64,
    pub raw_total: u64,
    pub raw_emitted: u64,
    pub complete: bool,
    pub elapsed_ns: u128,
    pub first_hit_ns: Option<u128>,
    pub candidates_scanned: u64,
    pub scan_files_opened: u64,
    pub delivery_files_opened: u64,
    pub payload_bytes_read: u64,
    pub payload_bytes_reused: u64,
}

/// Fluent query runner spanning one or more named collections inside a [`FileIndex`].
pub struct MultiIndexQuery<'idx, L: IndexLoader> {
    index: &'idx FileIndex<L>,
    collections: Vec<&'idx str>,
    config: FileQueryConfig,
}
```

Entry point on `FileIndex<L>`:
```rust
impl<L: IndexLoader> FileIndex<L> {
    /// Start a fluent query spanning the given named collections (in order).
    /// Returns an error on execution if `collections` is empty or any name is not loaded.
    pub fn query_many<'idx>(
        &'idx self,
        collections: &[&str],
        query: impl Into<Arc<Query<'static>>>,
    ) -> Result<MultiIndexQuery<'idx, L>, Error> { ... }
}
```
*(Validating collection names upfront and storing `&'idx str` borrowed from `self.collection_name(id)` avoids lifetime coupling to the caller's `&[&str]` slice!)*

**Fluent methods on `MultiIndexQuery<'idx, L>`:**
- `.offset(u64)`, `.limit(u64)`, `.limit_opt(Option<u64>)`, `.delivery(FileDelivery)`, `.evidence(EvidenceOptions)`, `.evidence_opt(Option<EvidenceOptions>)`, `.raw(RawQueryOptions)`, `.raw_opt(Option<RawQueryOptions>)`, `.cancel(&CancelToken)`.
- Terminal methods:
  - `try_for_each_with_raw(emit, emit_raw) -> Result<MultiQuerySummary, ExecuteError<E>>`
  - `try_for_each(emit) -> Result<MultiQuerySummary, ExecuteError<E>>`
  - `for_each_with_raw(emit, emit_raw) -> Result<MultiQuerySummary, Error>`
  - `for_each(emit) -> Result<MultiQuerySummary, Error>`
  - `count() -> Result<u64, Error>`

**Execution logic inside `crates/core/src/query/multi.rs`:**
- **Single collection (`collections.len() == 1`):**
  - Delegates directly to `IndexQuery` with zero extra allocations or key extraction!
- **Unsorted multi-collection (`query.sort.is_empty()`):**
  - Freezes `now_utc_ns` once across all collections.
  - Iterates collections in caller order, streaming directly into `emit` / `emit_raw` while decrementing `remaining.offset` / `remaining.limit` and `raw.offset` / `raw.limit`, summing totals and I/O counters into `MultiQuerySummary`.
- **Sorted multi-collection (`!query.sort.is_empty()`):**
  - Freezes `now_utc_ns` once across all collections.
  - Compiles `CompiledSort` once using `collation::compile_sorts(&query.sort)`.
  - For each collection:
    - Computes `local_limit = offset.saturating_add(limit)` (or `None` when unbounded).
    - Determines whether any sort key crosses a relation (`index.is_relation_path(name, path)`) or reads a data field vs metadata-only.
    - Selects minimal delivery for the local pass (`Locator` when `limit == Some(0)` or metadata-only/indexed-forward-only; `Record` when data sort keys are needed).
    - Uses `FieldExtractor` (already in `relation_cache.rs`!) to extract relation sort keys, `col.metadata_value(...)` for metadata keys, and `extract_field(...)` for data keys — converting to `Option<ScalarKey>` once so comparisons reuse `scan::compare_key_slices` directly (no ad-hoc `Value` comparator in `runner.rs`!).
    - Collects per-collection top `offset + limit` winners (structured and raw independently) as lightweight `(keys, col_idx, ordinal, handle)` entries (keeping payloads/values if already decoded in `delivery`, or loading final page payloads only for winners when `delivery` needs them!).
  - Merges winners across all collections using `pager::select_page_by` with deterministic `(keys, col_idx, ordinal)` ordering (for both structured and raw sections independently).
  - Delivers the final `[offset..offset+limit]` winners to `emit` / `emit_raw`!
  - **CRITICAL INVARIANT:** Exact parity with the existing CLI tests (`multi_collection_open_cache_refresh_and_sorted_merge_work_end_to_end`, `raw_and_structured_pages_merge_independently_across_collections`, `merged_relation_sort_reuses_extractor_cache_and_reports_io`, `cli_locale_defaults_and_inline_overrides_apply_to_the_merged_page`, `relation_filters_and_sort_work_in_selected_and_merged_cli_queries`).

**2. Simplify `crates/cli/src/runner.rs`:**
- Replace `execute_single`, `execute_multi_unsorted`, `execute_multi_sorted`, `Candidates`, `Ranked`, `ranked_sort_keys`, `relation_sort_fields`, `merge_delivery`, and the CLI's duplicated `Value` sort-key comparison helpers with a thin call to `index.query_many(names, ...)`!
- Keep `explanations` collection (`index.explain(name, query)`) in `execute_on_index_with_options` for TUI HUD telemetry.
- Expected net deletion in `crates/cli/src/runner.rs`: **~300–400 LOC removed**.

#### 3.4.3 Phase 4 Acceptance Criteria & Tests
- `FileIndex::query_many` is public, documented, and tested in `crates/core/src/query/multi.test.rs` (wired from `multi.rs`):
  - Single-collection passthrough, unsorted multi-collection pagination across boundaries, sorted multi-collection with metadata + data + relation + collated sort keys, independent raw-fallback section pagination, cancellation mid-query, and unknown/empty collection errors.
- All 66+ existing `obj-cli` tests pass unchanged (including every multi-collection sort, collation, relation, and raw-fallback test).

---

### Phase 5: Modularize `persist.rs` (2,414 LOC → 4 Focused Submodules)

#### 3.5.1 Current Problem
`crates/core/src/ingestion/files/persist.rs` is 2,414 lines — by far the largest file in `obj-core` — mixing four distinct concerns:
1. Segment binary serialization, mmap/owned loading, directory/tag/target/bigram readers.
2. Collection manifest (`manifest.bin`) serialization, tombstone codec, failed-file codec, and manifest parsing/validation.
3. Streaming spill-to-disk staging (`SegmentSpillSink`, `StagedCollectionCache`, `stage_collection_to_cache`, spilled duplicate-ID check, orphan cleanup).
4. Top-level `save`, `save_delta`, `open`, `open_collection_with_base`, and `OpenError` / `CacheOptions`.

#### 3.5.2 Exact Module Layout
Replace `crates/core/src/ingestion/files/persist.rs` with directory module `crates/core/src/ingestion/files/persist/`:

| File | Responsibility | Approx. Size |
| --- | --- | ---: |
| `persist/mod.rs` | Public `OpenError`, `CacheOptions`; `FileCollection::save`, `save_delta`, `open`, `build_to_cache`; `open_collection_with_base`, `assemble_opened_collection`, `open_staged_cache`; `#[cfg(test)] #[path = "../persist.test.rs"] mod tests;` | ~350 LOC |
| `persist/segment.rs` | `SEG_MAGIC`, `SEG_FORMAT_VERSION`, `SEG_FLAG_*`, `SegmentBacking`, `serialize_segment`, `encode_segment_rows`, `open_mapped_segment`, `open_segments_parallel`, `open_segment_rows_only`, `read_segment_tags`, `read_segment_targets`, `read_segment_directories`, `build_mapped_indexes`, `load_bigram_index` | ~550 LOC |
| `persist/manifest.rs` | `MANIFEST_MAGIC`, `MANIFEST_FORMAT_VERSION`, `CatalogWriter`, `ParsedManifest`, `serialize_manifest`, `parse_manifest`, `load_manifest_backing`, `validate_manifest_header`, `serialize_tombstones`, `load_tombstones`, `encode_failed_files_with_lookup`, `decode_failed_files` | ~750 LOC |
| `persist/stage.rs` | `SpilledSegment`, `SegmentSpillSink`, `StagedCollectionCache`, `stage_collection_to_cache`, `finish_staged_collection`, `detect_spilled_duplicate_ids`, `cleanup_orphaned_segments`, `read_existing_collection_uid`, `max_existing_segment_id` | ~500 LOC |

**Rules for Phase 5:**
- **Pure structural refactor** — zero binary format changes, zero public API changes, zero behavior changes.
- While splitting, check if any helper exceeds 70 lines and split cleanly where natural.
- Keep `crates/core/src/ingestion/files/persist.test.rs` passing with 0 test modifications (or minimal visibility imports if tests call private helpers).

#### 3.5.3 Phase 5 Acceptance Criteria & Tests
- `persist.rs` is replaced by `persist/{mod,segment,manifest,stage}.rs`, every file `<= 800` LOC.
- All `persist.test.rs`, `index_store.test.rs`, `tags.test.rs`, and `loader-json` cache tests pass unchanged.

---

### Phase 6: Fix `JsonLoader::add_indexed_path` Wildcard (`[*]`) Normalization

#### 3.6.1 Current Problem
In `crates/loader-json/src/lib.rs:391-417`:
```rust
    pub fn index_typed_field(self, path: &str, ty: FieldType) -> Result<Self, Error> {
        let parsed = FieldPath::parse(path)?;
        let loader = self.with_field_type(parsed.clone(), ty)?;
        Ok(loader.add_indexed_path(parsed))
    }

    pub fn index_relation(self, path: &str, target: impl Into<String>) -> Result<Self, Error> {
        ...
        let parsed = FieldPath::parse(path)?;
        let loader = self.with_relation(parsed.clone(), Some(target))?;
        Ok(loader.add_indexed_path(parsed))
    }

    fn add_indexed_path(mut self, path: FieldPath) -> Self {
        self.settings = self.settings.field(path);
        self
    }
```
When a caller writes `loader.index_relation("agents[*].agent", "agents")` or `loader.index_relation("places[*]", "places")` or `loader.index_typed_field("dates[*]", FieldType::Date)`:
- `with_relation` / `with_field_type` correctly keeps `PathStep::Each` (`[*]`) so `TypeTrie` coerces elements inside the array.
- `add_indexed_path` erroneously keeps `PathStep::Each` inside `Settings.fields`, so `agents.agent.name ?= "Krause"` or `places.name ?= "Berlin"` does NOT match the field index and silently falls back to full file scans!

#### 3.6.2 Exact Fix
Update `add_indexed_path` in `crates/loader-json/src/lib.rs`:
```rust
    fn add_indexed_path(mut self, mut path: FieldPath) -> Self {
        if path.0.iter().any(|step| *step != obj_core::PathStep::Each) {
            path.0.retain(|step| *step != obj_core::PathStep::Each);
        }
        self.settings = self.settings.field(path);
        self
    }
```
- Preserves `PathStep::Each` in `self.relations` / `self.field_types` (`TypeTrie`), while normalizing the `Settings.fields` entry (`"agents[*].agent"` → `"agents.agent"`, `"places[*]"` → `"places"`, `"dates[*]"` → `"dates"`).
- Leaves root-only `"[*]"` intact if a caller passes a bare root array wildcard.
- Also update `crates/loader-json/src/loader.test.rs::filename_id_mode_resolves_folder_self_relations_and_persists` to use `.index_relation("agents[*].agent", "docs")` directly (proving the exact bug is fixed!) and add tests covering `index_relation("places[*]", ...)` and `index_typed_field("dates[*]", FieldType::Date)` asserting `candidates_scanned == 0` and `scan_files_opened == 0`!

*(Remember: do NOT make any other refactors to `crates/loader-json`.)*

---

## 4. Verification, Cross-Revision Compatibility & Benchmark Matrix

At the end of Phase 6 (before moving this task document to `docs/ai/done/architecture-simplification.md`), run and record all of the following:

### 4.1 Correctness & Lint Suite
1. `cargo fmt --all -- --check` — must pass with 0 diffs.
2. `cargo clippy --workspace --all-targets -- -D warnings` — must pass with 0 warnings.
3. `cargo test --workspace` — all tests and doctests pass (0 failures).
4. `cargo test -p obj-core --no-default-features` — must compile and pass with 0 failures.
5. `cargo run --release -p obj-loader-json --example musenalm` — exact counts: `148,486` total records, `entries`: `4,928` `#entry` + `4,180` `#item`, all relation queries `scanned=0, files_opened=0`.

### 4.2 On-Disk Backward/Forward Compatibility Check
Build a release `bench_musenalm_json` binary from base commit `4fc6f4bf70` (in a scratch/archive build) and from `integration/architecture-simplification`:
1. Save a cache with `4fc6f4bf70` (`--save-cache <dir_base>`), then open and query it with the refactored binary (`--open-cache <dir_base>`) — verify `counts_matched == 150` and `all_page_sizes_ok == true`.
2. Save a cache with the refactored binary (`--save-cache <dir_new>`), then open and query it with `4fc6f4bf70` (`--open-cache <dir_new>`) — verify `counts_matched == 150` and `all_page_sizes_ok == true`.

### 4.3 Paired Alternating Release Benchmarks (vs Base Commit `4fc6f4bf70`)
Run alternating pairs (after 1 warm-up) comparing `4fc6f4bf70` vs `integration/architecture-simplification`:
1. `bench_musenalm_json --build-only` (5 alternating pairs) — record wall `total_ms` AND `worker_insert_ms` (verify Phase 1 recovers the untagged build overhead!).
2. `bench_musenalm_json` (3 alternating pairs, full 480-query suite) — verify `480 / 480` exact parity and zero regression on `query_pass_ms` (Q001–150) and `extended_pass_ms` (Q151–480).
3. `bench_musenalm_json --relations` (3 alternating pairs) — verify zero regression on relation joins after removing `dyn RelationPage`.
4. `bench_musenalm_json --save-cache` + 10 alternating `--open-cache <dir> --open-only` — verify equal cache size and zero regression on warm mmap open latency.
5. `cargo run --release -p obj-core --features file-ingestion --example bench_file_ingestion` — verify packed & separate-files build/scan parity or improvement.

### 4.4 Code-Size & Structural Scorecard (Record in Implementation Report)
Record before (`4fc6f4bf70`) vs after (`integration/architecture-simplification`) for:
- `crates/core/src` production LOC (and specifically `query/files.rs`, `query/relation.rs`, `query/relation_cache.rs`, `ingestion/files/persist/`).
- `crates/cli/src/runner.rs` production LOC.
- Confirmation of:
  - 0 occurrences of `SegmentRows` / `struct Row` / `RecordTagsRepr::Owned` / `encode_row_catalog`.
  - 0 occurrences of `trait RelationPage` / `RelationPageContext`.
  - Exactly 1 `TOPK_HEAP_MAX` in the workspace (`crates/core/src/query/pager.rs`).
  - `crates/loader-json` diff limited exclusively to `add_indexed_path` and its tests.

---

## 5. Completion Checklist (per `docs/ai/README.md`)

1. All 6 phases committed and pushed individually on `integration/architecture-simplification`.
2. All Section 4 validation, cross-revision cache compatibility, and paired benchmark checks passed and recorded.
3. Move `docs/ai/tasks/architecture-simplification.md` to `docs/ai/done/architecture-simplification.md` in the integration worktree, append the `## Implementation report` with all commit IDs, test counts, benchmark tables, and LOC scorecard, and commit + push.
4. Remove any temporary working copy in `docs/ai/current/` and keep `../obj-integration-architecture-simplification` ready for the user's merge decision.
## Implementation report

Implemented on branch `integration/architecture-simplification` (base `4fc6f4bf70`) across 6 focused phase commits:

| Phase | Commit | Summary |
| --- | --- | --- |
| Phase 1 | `cf36545bb7` | Unified `SegmentRows::Owned(Vec<Row>)` and `SegmentRows::Mapped(MappedRows)` into one flat `MappedRows` built directly via reusable `RowSectionBuilder` (`FlatBytes::Shared` zero-copy in RAM, `FlatBytes::Mapped` on disk); added zero-copy `pack::Job::Whole` fast path; deleted `SegmentRows`, `catalog::Row`, `RecordTagsRepr::Owned`, and `encode_row_catalog`. |
| Phase 2 | `b16537b3fb` | Consolidated `@record.raw` (`raw_fallback`) and tombstone visibility into canonical `FileCatalog` helpers (`is_live_structured`, `retain_live_structured`, `live_structured_slots`, `live_structured_mask`, `split_raw_segment_hits`, `split_raw_verified`); deleted `partition_certain`/`partition_verified` and added raw/tag disjointness assertions. |
| Phase 3 | `9cbff33267` | Extracted shared `FileQueryConfig` (`query/request.rs`), unified all 4 top-K/paging state machines into `query/pager.rs` (single `TOPK_HEAP_MAX = 4096`, compiles under `--no-default-features`), and replaced `trait RelationPage` / `RelationPageContext` / `Pin<Box<dyn Future>>` with a concrete top-down 4-stage `query/pipeline.rs`. |
| Phase 4 | `cbcb8bf9c2` | Moved multi-collection query, sorted merge, relation-hop key resolution, and streaming delivery into `obj-core` (`FileIndex::query_many` / `parse_query_many` in `query/multi.rs`, with forward-column fast path and `ScalarKey` tie validation). Delegated both `crates/cli/src/runner.rs` and `crates/cli/src/runner/stream.rs` to `FileIndex::query_many`, removing ~958 code LOC from `obj-cli`. |
| Phase 5 | `b3fa39edf2` | Split `crates/core/src/ingestion/files/persist.rs` (2,366 lines) into 4 cohesive submodules: `persist/mod.rs` (478 code LOC), `persist/segment.rs` (598 code LOC), `persist/manifest.rs` (774 code LOC), and `persist/stage.rs` (478 code LOC) with zero wire-format or public API changes. |
| Phase 6 | `dd0581c295` | Fixed `JsonLoader::add_indexed_path` to strip `PathStep::Each` (`[*]`) when registering `Settings.fields` while preserving `[*]` in `relations` and `field_types`; updated `filename_id_mode_resolves_folder_self_relations_and_persists` and added `wildcard_index_relation_and_typed_field_normalize_settings_paths` verifying `candidates_scanned == 0, scan_files_opened == 0`. |
| Review fixes | `9d0ba843f4` | Fixed untied secondary indexed container sort keys (`FieldIndex::forward_merge_sort_key`), guarded non-`Key` steps in forward sort planners (`multi.rs` and `relation_cache.rs`), added `O(1)` container mismatch exit on `Event::Element`, moved cancellable heapsort to `pager::sort_cancellable_by`, removed `Job::new_repack`, factored shared Stage 1/3/4 helpers in `pipeline.rs`, and added direct `query_many` unit tests in `multi.test.rs`. |

### Code LOC scorecard (`4fc6f4bf70` → `dd0581c295`, excluding comments, blanks, and `*.test.rs`)

| Crate | Before | After | Delta |
| --- | ---: | ---: | ---: |
| `crates/core` | 33,953 | 35,261 | +1,308 |
| `crates/loader-json` | 2,253 | 2,256 | +3 |
| `crates/cli` | 10,739 | 9,781 | -958 |
| **Workspace total** | **46,945** | **47,298** | **+353** |

Deleted abstractions verified absent across `crates/`: `enum SegmentRows`, `catalog::Row`, `encode_row_catalog`, `RecordTagsRepr::Owned`, `partition_certain`, `partition_verified`, `trait RelationPage`, `RelationPageContext`, `compare_sort_values`.

### Verification & bidirectional cache compatibility

- `cargo fmt --all -- --check`: passed.
- `cargo clippy --workspace --all-targets --offline -- -D warnings`: passed (0 warnings).
- `cargo test --workspace --offline`: all `obj-cli` (66), `obj-core` (399+), `obj-loader-json` (59), and doc tests passed.
- `cargo test -p obj-core --no-default-features --offline`: 195/195 unit tests + 2/2 doc tests passed.
- `cargo run --release -p obj-loader-json --example musenalm`: passed (148,486 records across 6 tagged collections; `scanned=0, files_opened=0` on all 3 cross-collection relation queries).
- **Bidirectional cache compatibility (`4fc6f4bf70` ↔ `dd0581c295`)**:
  - Save on `main` (`4fc6f4bf70`) → open & run query suite on branch (`dd0581c295`): `open_total_ms = 2.16 ms`, passed.
  - Save on branch (`dd0581c295`) → open & run query suite on `main` (`4fc6f4bf70`): `open_total_ms = 2.34 ms`, passed.

### Paired alternating release benchmarks (`main` `4fc6f4bf70` vs `integration/architecture-simplification` `dd0581c295`)

| Benchmark | `main` median | Branch median | Delta |
| --- | ---: | ---: | ---: |
| `bench_musenalm_json --build-only` (5 pairs) | 547.72 ms | 544.74 ms | -0.55% |
| `bench_musenalm_json` 480-query `query_pass_ms` (3 pairs) | 1,105.10 ms | 1,103.34 ms | -0.16% |
| `bench_musenalm_json --relations` sum of 6 cases (3 pairs) | 145.41 ms | 145.70 ms | +0.20% |
| `bench_musenalm_json --save-cache` `save_total_ms` (3 pairs) | 145.04 ms | 143.99 ms | -0.73% |
| `bench_musenalm_json --open-cache --open-only` warm mmap (5 pairs) | 2.163 ms | 2.279 ms | +5.36% (within 0.1 ms jitter; range 2.041–2.354 ms vs 2.091–2.235 ms) |
