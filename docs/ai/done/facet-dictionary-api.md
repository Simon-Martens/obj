# Task: Facet & Dictionary Enumeration APIs (Autocomplete)

- **Task ID:** `facet-dictionary-api`
- **Target Integration Branch:** `integration/facet-dictionary-api`
- **Target Integration Worktree:** `../obj-integration-facet-dictionary-api`
- **Base Revision:** `9d67e53b3a` (`main`)
- **Recommended Order:** 2 of 6 (independent; zero new dependencies; bumps `MANIFEST_FORMAT_VERSION` by `+1` to persist seen paths, `SEG_FORMAT_VERSION` stays unchanged)
- **Status:** Design locked — pending user authorization to start

---

## 1. Problem & Motivation

`obj-core` already maintains sorted per-segment posting dictionaries (`FieldIndex` backed by `FlatFieldStore` or `BTreeMap`) for every indexed field path, including dotted paths through arrays and terminal-array scalar elements. In addition, when `auto_fts == true` (the default), the ingestion walk already visits every `Event::Field(key, child)` in every document — yet currently discards unindexed key names.

This blocks three high-value workflows:
1. **Faceted filtering / aggregation:** Showing exact per-value document counts (e.g., `edit_state`, `language`, `contributors.type`, `year`) globally or scoped to the active query filter, with **0 source-file opens** whenever the scope filter is empty or exact-indexed.
2. **Value autocomplete:** Prefix-filtered enumeration of indexed string values (case-sensitive O(log N) binary-search slice on `FlatFieldStore`, or Unicode case-folded prefix scan across the string key sub-range) with pagination/limits.
3. **Full field-name & value autocomplete in TUI / CLI / library:** Completing **all seen field paths** observed during ingestion (both indexed fields like `edit_state` and unindexed fields like `preferred_title`, tagged with `[idx]` when indexed) plus indexed field values directly inside `Focus::Filter` in `obj-cli` using `Input::replace`.

---

## 2. Locked Scope, Non-Goals & Architectural Decisions

All major architectural decisions below are **final**. Do not deviate from them or invent alternative abstractions.

### Locked Decisions

1. **Zero new crate dependencies; minimal persistence impact.** Do not modify `Cargo.toml` dependencies or bump `SEG_FORMAT_VERSION` (segment files stay untouched). Bump `MANIFEST_FORMAT_VERSION` by `+1` (currently `5 -> 6` against `main` `9d67e53b3a`) solely to persist the compact list of discovered `seen_paths` (a few KiB) in `manifest.bin` using the existing `encode_settings_fields` / `decode_settings_fields` codec (`crates/core/src/ingestion/files/persist_codec.rs:347-402`).
2. **Works for ALL indexed field paths — including multivalued and terminal-array fields.**
   - **CRITICAL GOTCHA:** `Index::ordered` (`crates/core/src/index/mod.rs:62`) asserts `self.info.scalar_order`, which is `false` for multivalued and terminal-array fields (`language`, `contributors.type`, `musenalm_type`). **Never call `Index::ordered` for facet enumeration.**
   - Instead, add an internal accessor `Index::field_index(&self) -> Option<&FieldIndex>` (`crates/core/src/index/mod.rs`) and `Backend::as_field(&self) -> Option<&FieldIndex>` (`crates/core/src/storage/backend.rs`).
3. **Exact per-record deduplication across `ELEMENT_BASE` planes.**
   - In `FieldSegment` (`crates/core/src/storage/field.rs:17-20`), direct values occupy slots `0..field.count` while scalar elements of terminal arrays occupy `ELEMENT_BASE..ELEMENT_BASE + field.count` (`ELEMENT_BASE = 65_536`).
   - A single record can appear in both planes for the same key (e.g., `{"items": [{"v": "a"}, {"v": ["a"]}]}`).
   - Therefore, every posting MUST collapse both planes into `[0..field.count)` via `selected_slots(field, &raw, true)` (or the zero-alloc flat counter defined in Step 2) **before** counting or intersecting with the scope bitmap. Each record is counted **at most once per distinct value**.
4. **Tombstones MUST be excluded on `FileCollection`.**
   - Unscoped `FileCollection::facets` MUST build a live-slot mask per segment excluding `self.catalog.tombstones.segment(seg)` (using `None` as "all live" when a segment has zero tombstones for O(1) counting).
   - Scoped `FileCollection::facets` already subtracts tombstones via `collect_segment_bounds` (`crates/core/src/query/files.rs:237-260`).
5. **Container sentinel keys are NEVER returned as facet buckets.**
   - `ScalarKey` orders keys as: `Null < Bool(false) < Bool(true) < Number < String("") .. < EmptyArray < NonEmptyArray < EmptyObject < NonEmptyObject`.
   - Enumeration MUST stop before `ScalarKey::EmptyArray` (`Bound::Excluded(&ScalarKey::EmptyArray)`).
   - `ScalarKey::Null` is included ONLY when `request.include_null == true` (default `false`).
6. **Prefix filtering semantics:**
   - When `request.prefix` is `Some(prefix)`:
     - Only `ScalarKey::String` keys match (nulls, bools, and numbers are skipped).
     - `CaseSensitivity::Sensitive`: uses exact byte-range bounds `[String(prefix), next_utf8_prefix(prefix))` (falling back to `Bound::Excluded(EmptyArray)` if every byte in `prefix` is `0xFF`). On `FlatFieldStore`, `resolve_bounds` binary-searches directly to the matching sub-slice in O(log K).
     - `CaseSensitivity::Insensitive`: scans only the string sub-range `[String(""), EmptyArray)`, folding each key with `crate::query::text::fold_into` into a reusable `String` scratch buffer (zero per-key heap allocations) and testing `folded_key.starts_with(&folded_prefix)`.
     - Empty prefix `Some("")` matches all `ScalarKey::String` keys.
7. **Unindexed or uncovered field handling:**
   - If no `IndexTarget::Field(path)` matches `request.path`, return `Err(Error::InvalidPredicate("field is not indexed"))`.
   - If the field index does not cover all segments (`covered_segments as usize != segment_count`), return `Err(Error::InvalidPredicate("field index does not cover all segments"))`.
   - Never silently fall back to scanning all source files for an unindexed facet path.
8. **Scoped queries on `FileCollection`:**
   - `FileCollection::facets` is `async` so scoped queries that require candidate verification (`!pending.is_empty()`) can reuse `plan_file_query` + `collect_segment_bounds` + `scan_files` (with `ScanSort::None` and `RetainStrategy::None`).
   - When `request.query` is `None` OR `pending.is_empty()` (exact-indexed scope), `scan_files` is skipped completely: **0 file opens, 0 candidate scans**.
   - Scoped queries ignore `query.sort`, `query.offset`, and `query.limit` — facets count over **all** records matching `query.terms`, not just one page.
9. **Ordering and pagination:**
   - `FacetOrder::KeyAsc`: ascending `ScalarKey` order (streams k-way merge across segments; stops early if `exact_total == false` is NOT requested? No: to keep `distinct_total` exact without extra complexity, merge all matching keys — dictionary cardinalities are bounded by segment keys — and slice `offset..offset + limit`).
   - `FacetOrder::KeyDesc`: descending `ScalarKey` order (reverse k-way merge).
   - `FacetOrder::CountDesc` *(default for facets)*: descending `count`, tie-breaking by ascending `ScalarKey` (deterministic across runs and backends!).
   - Buckets with `count == 0` (after scope intersection or tombstone subtraction) are NEVER emitted and NOT counted in `distinct_total`.
10. **Bounded seen-path discovery during ingestion (`SeenPathTrie`) & unified `known_fields()` API:**
    - During ingestion when `settings.auto_fts == true`, each worker maintains ONE compact `SeenPathTrie` (`crates/core/src/storage/paths.rs`) — **never per-record, never behind a lock during ingestion** — collapsing array indices so `items[0].owner` and `items[1].owner` share `items.owner`.
    - **Dynamic-key map protection (hard O(1) bounds):**
      - `SEEN_PATHS_MAX = 4_096` total non-root nodes per collection.
      - `SEEN_CHILDREN_MAX = 128` distinct child keys per parent object. If a parent object exceeds 128 distinct keys (e.g. a map of UUIDs/timestamps), mark that node `dynamic = true` and stop recording children beneath it!
    - **Zero extra parsing / traversal:** Piggyback directly on `walk.rs:visit_record` and replace the unindexed subtree `any_span` call (`walk.rs:276`) with `walk_text_and_paths` which already visits every `Event::Field(name, child)` for FTS. After the first few records warm up the trie, `enter(parent, key)` is a binary search over a tiny sorted slice with **zero heap allocations**.
    - **When `settings.auto_fts == false`:** Do **not** force traversal of unindexed subtrees (preserve the early `Break(())` fast path in `walk.rs:266-268`). `known_fields()` still returns all `IndexTarget::Field` paths marked `indexed: true`.
    - **Unified API:** Expose `Collection::known_fields(&self) -> Vec<KnownField>` and `FileCollection::known_fields(&self) -> Vec<KnownField>` returning the sorted union of indexed field paths (`indexed: true`) and discovered unindexed paths (`indexed: false`).
    - **Persistence & refresh:** Store `seen_paths: Arc<[Path]>` once in `manifest.bin` (`MANIFEST_FORMAT_VERSION + 1`, ~1–5 KiB) and merge newly discovered worker tries on `refresh()`. (`compact()` preserves `seen_paths` cleanly; stale deleted paths are harmless for autocomplete and get pruned on full rebuild.)
11. **Non-`file-ingestion` compatibility:**
    - All shared facet types, `SeenPathTrie`, `Collection::facets`, and `Collection::known_fields` live outside `#[cfg(feature = "file-ingestion")]`. Only `FileCollection::facets`, `FileCollection::known_fields`, and `manifest.bin` persistence are gated behind `#[cfg(feature = "file-ingestion")]`.

### Explicit Non-Goals

- Do **not** add numeric histogram bucketing, date histograms, or nested multi-level pivot aggregations (`GROUP BY a, b`).
- Do **not** add full-text token/word frequency clouds (facets read `FieldIndex` dictionaries only).
- Do **not** scan unindexed fields from disk to synthesize facets.
- Do **not** add a new on-disk cache for facet results.

---

## 3. Detailed Architecture & Step-by-Step Implementation Specification

Follow `docs/human/coding_style.md` and `docs/human/TIGER_STYLE.md` throughout:
- Doc-comment every `struct` and `enum`, plus every subtle invariant.
- Put all unit tests in separate `*.test.rs` files (`#[cfg(test)] #[path = "...test.rs"] mod tests;`).
- Keep every function `<= 70` lines and every line `<= 100` columns.
- Average at least 2 assertions per function (preconditions, bounds, paired invariants).
- Zero `unsafe` code.

---

### Step 1: Zero-Allocation Intersection & Counting Primitives (`crates/core/src/storage/slots.rs` & `flat.rs`)

#### 1A. `Slots::intersect_len` (`crates/core/src/storage/slots.rs`)

Add a non-allocating intersection cardinality method to `Slots`:

```rust
impl Slots {
    /// Count slots present in both sets without allocating a temporary `Slots`.
    pub(crate) fn intersect_len(&self, other: &Self) -> u64 {
        match (self, other) {
            (Self::One(a), b) => u64::from(b.contains(*a)),
            (a, Self::One(b)) => u64::from(a.contains(*b)),
            (Self::Sparse(a), Self::Sparse(b)) => intersect_sparse_len(a, b),
            (Self::Sparse(s), Self::Dense { words, .. })
            | (Self::Dense { words, .. }, Self::Sparse(s)) => intersect_sparse_dense_len(s, words),
            (Self::Dense { words: a, .. }, Self::Dense { words: b, .. }) => a
                .iter()
                .zip(b.iter())
                .map(|(x, y)| u64::from((x & y).count_ones()))
                .sum(),
        }
    }
}
```

Implement helpers:
- `intersect_sparse_len(a: &[u32], b: &[u32]) -> u64`: two-pointer merge count (assert `a` and `b` are strictly sorted in `debug_assert!`).
- `intersect_sparse_dense_len(slots: &[u32], words: &[u64]) -> u64`: checks `(words[slot / 64] >> (slot % 64)) & 1` for each `slot` with `(slot as usize / 64) < words.len()`.

#### 1B. Fast Posting Counting on `FlatFieldStore` (`crates/core/src/storage/flat.rs`)

Make `visit_posting_slots` available without `#[cfg(feature = "file-ingestion")]` (remove the feature gate on `visit_posting_slots` and `window_posting_each` if needed, or keep `visit_posting_slots` always compiled).

Add a dedicated zero-allocation posting record counter in `crates/core/src/storage/flat.rs`:

```rust
/// Count distinct record slots in `[0..count)` for one encoded posting.
/// When `has_terminal_array` is false, all slots are already in `[0..count)`.
/// When `scope` is `Some(mask)`, counts only slots present in `mask`.
pub(crate) fn count_posting_records(
    posting: &[u8],
    count: u32,
    has_terminal_array: bool,
    scope: Option<&Slots>,
) -> u64
```

Implementation rules (keep `<= 55` lines by delegating dense/sparse cases):
1. `assert!(!posting.is_empty());` and `assert!(count <= crate::segmentation::SEGMENT_RECORDS_MAX);`
2. **Fast path (`!has_terminal_array && scope.is_none()`):**
   - `POSTING_ONE`: return `1` (O(1)).
   - `POSTING_DENSE`: read `u32::from_le_bytes(posting[1..5])` and return it as `u64` (O(1)!).
   - `POSTING_SPARSE`: count LEB128 gaps with `visit_posting_slots` (zero allocation).
3. **Fast path (`!has_terminal_array && scope.is_some()`):**
   - `POSTING_ONE`: read `slot`, return `u64::from(mask.contains(slot))`.
   - `POSTING_DENSE` with `Slots::Dense { words, .. }`: iterate `posting[5..].chunks_exact(8)` zipped with `words` and sum `(p_word & m_word).count_ones()` (zero allocation!).
   - Otherwise: `visit_posting_slots(posting, |s| if mask.contains(s) { n += 1; })`.
4. **General path (`has_terminal_array == true`):**
   - Because a record `r < count` can appear at `r` (direct) AND `ELEMENT_BASE + r` (terminal array element), decode via `decode_slots(posting)`, collapse with `selected_slots` logic (`window(0..count, 0)` union `window(ELEMENT_BASE..ELEMENT_BASE + count, 0)`), and return `scope.map_or(collapsed.len(), |m| collapsed.intersect_len(m))`.
   - Fast sub-case for `POSTING_ONE`: a single slot `s` maps to `s % ELEMENT_BASE`; no `Slots` allocation needed — check `scope.map_or(1, |m| u64::from(m.contains(s % ELEMENT_BASE)))`!

Also add a raw-entry range iterator helper on `FlatFieldStore`:
```rust
/// Resolve key bounds into index range `(lo, hi)` and yield `(encoded_key, posting_bytes)`.
pub(crate) fn raw_range(
    &self,
    bounds: KeyBounds<'_, ScalarKey>,
) -> impl DoubleEndedIterator<Item = (&[u8], &[u8])> + '_
```
Using `resolve_bounds(bounds)` + `(lo..hi).map(|i| (self.key_slice(i), self.posting_slice(i)))`.
This avoids decoding `ScalarKey` for entries whose scoped count is `0` or whose case-folded prefix does not match!

---

### Step 2: Internal Field Index Accessors (`crates/core/src/storage/field.rs`, `backend.rs`, `index/mod.rs`)

1. In `crates/core/src/storage/backend.rs`:
   ```rust
   pub(crate) fn as_field(&self) -> Option<&FieldIndex> {
       match self {
           Self::Field(index) => Some(index),
           _ => None,
       }
   }
   ```
2. In `crates/core/src/index/mod.rs`:
   ```rust
   pub(crate) fn field_index(&self) -> Option<&crate::storage::FieldIndex> {
       self.backend.as_field()
   }
   ```
3. In `crates/core/src/storage/field.rs`:
   - Remove the `#[cfg(feature = "file-ingestion")]` gate on `FieldSegment::store_ref(&self)` so both `Collection` and `FileCollection` can inspect `Store::Flat` vs `Store::Memory`.
   - Add read-only accessors on `FieldSegment`:
     ```rust
     pub(crate) fn count(&self) -> u32 { self.count }
     pub(crate) fn has_terminal_array(&self) -> bool { self.has_terminal_array }
     ```
   - Add read-only accessors on `FieldIndex`:
     ```rust
     pub(crate) fn segments(&self) -> &[FieldSegment] { &self.stores }
     pub(crate) fn is_multivalued(&self) -> bool { self.is_multivalued }
     pub(crate) fn has_terminal_array(&self) -> bool { self.has_terminal_array }
     ```
   - Make `selected_slots` `pub(crate)` so `query/facet.rs` can reuse it directly for `Store::Memory` / `has_terminal_array` collapse without duplicating logic.

---

### Step 3: Public Facet Types & Core Enumeration Engine (`crates/core/src/query/facet.rs`)

Create `crates/core/src/query/facet.rs` and `crates/core/src/query/facet.test.rs`.
Declare `mod facet;` in `crates/core/src/query/mod.rs` and re-export from `crates/core/src/query/mod.rs` and `crates/core/src/lib.rs`:
`FacetBucket`, `FacetOrder`, `FacetPage`, `FacetRequest`, `KnownField`.

#### Public Types

```rust
/// Sort order for returned facet buckets.
#[derive(serde::Deserialize, serde::Serialize, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FacetOrder {
    /// Highest record count first, breaking ties by ascending scalar key.
    #[default]
    CountDesc,
    /// Ascending scalar key order (null < bool < number < string).
    KeyAsc,
    /// Descending scalar key order.
    KeyDesc,
}

/// Parameters for enumerating distinct indexed values and per-value record counts.
#[derive(Clone, Debug)]
pub struct FacetRequest<'a> {
    /// Indexed field path whose posting dictionary is enumerated.
    pub path: Path,
    /// Optional filter query restricting which records are counted.
    /// Sort, offset, and limit fields on `query` are ignored.
    pub query: Option<&'a Query<'a>>,
    /// Optional string prefix filter. When set, only string values are returned.
    pub prefix: Option<String>,
    /// Case sensitivity applied to `prefix` (default: `CaseSensitivity::Sensitive`).
    pub prefix_case: CaseSensitivity,
    /// Include explicit `null` values as a bucket (default: `false`).
    pub include_null: bool,
    /// Ordering applied to returned buckets (default: `FacetOrder::CountDesc`).
    pub order: FacetOrder,
    /// Number of leading buckets to skip after ordering (default: `0`).
    pub offset: u64,
    /// Maximum number of buckets to return (default: `100`; `0` returns counts metadata only).
    pub limit: usize,
}

impl<'a> FacetRequest<'a> {
    /// Construct a default unscoped facet request for `path` (top 100 by count).
    pub fn new(path: Path) -> Self {
        Self {
            path,
            query: None,
            prefix: None,
            prefix_case: CaseSensitivity::Sensitive,
            include_null: false,
            order: FacetOrder::CountDesc,
            offset: 0,
            limit: 100,
        }
    }
}

/// One distinct scalar value and the number of live records containing it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FacetBucket {
    pub value: Value,
    pub count: u64,
}

/// One page of enumerated facet buckets plus exact cardinality metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FacetPage {
    pub buckets: Vec<FacetBucket>,
    /// Total number of distinct matching values with `count > 0` before `offset`/`limit`.
    pub distinct_total: u64,
    /// True when more buckets exist after `offset + buckets.len()`.
    pub truncated: bool,
    /// Number of candidate records verified from source files to resolve `query` (0 when unscoped or exact-indexed).
    pub scanned_candidates: u64,
}

/// One field path known to a collection (indexed or observed during ingestion).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KnownField {
    /// Canonical dotted field path (arrays collapsed, e.g. `contributors.type`).
    pub path: Path,
    /// True when this path has a covering `FieldIndex` supporting O(log N) queries and `facets()`.
    pub indexed: bool,
    /// True when `indexed && scalar_order` (supports zero-scan indexed sorting).
    pub scalar_order: bool,
    /// True when the field index observed multiple values per record.
    pub is_multivalued: bool,
}
```

---

### Step 3A: Bounded Seen-Path Discovery (`crates/core/src/storage/paths.rs`, `walk.rs`, `build.rs`, `delta.rs`, `persist.rs`)

Create `crates/core/src/storage/paths.rs` and `crates/core/src/storage/paths.test.rs`.
Declare `pub(crate) mod paths;` in `crates/core/src/storage/mod.rs`.

#### Data Structure & Methods

```rust
/// Hard cap on total distinct discovered paths per collection (guards against dynamic-key maps).
pub(crate) const SEEN_PATHS_MAX: usize = 4_096;
/// Hard cap on distinct direct child keys under a single parent object before marking it dynamic.
pub(crate) const SEEN_CHILDREN_MAX: usize = 128;

const _: () = {
    assert!(SEEN_PATHS_MAX > 0);
    assert!(SEEN_CHILDREN_MAX > 0);
    assert!(SEEN_CHILDREN_MAX <= SEEN_PATHS_MAX);
};

/// One node in the bounded dotted-path trie (arrays collapsed transparently).
#[derive(Clone, Default)]
struct PathNode {
    /// Sorted by key name for O(log k) zero-allocation lookup (`len() <= SEEN_CHILDREN_MAX`).
    children: Vec<(Box<str>, u32)>,
    /// Set once distinct children exceed `SEEN_CHILDREN_MAX`; stops further descent under this node.
    dynamic: bool,
}

/// Bounded per-worker / per-collection trie of dotted field paths seen during ingestion.
#[derive(Clone)]
pub(crate) struct SeenPathTrie {
    nodes: Vec<PathNode>,
    count: usize,
}
```

Implement cohesive `<= 60`-line methods on `SeenPathTrie`:
1. `new() -> Self`: `nodes: vec![PathNode::default()]`, `count: 0`.
2. `enter(&mut self, parent: u32, key: &str) -> Option<u32>`:
   - `assert!((parent as usize) < self.nodes.len());`
   - If `self.nodes[parent as usize].dynamic`, return `None`.
   - `match self.nodes[parent as usize].children.binary_search_by(|(k, _)| k.as_ref().cmp(key))`:
     - `Ok(idx)` -> return `Some(self.nodes[parent as usize].children[idx].1)` (**zero heap allocation!**).
     - `Err(pos)` ->
       - If `self.nodes[parent as usize].children.len() >= SEEN_CHILDREN_MAX`: set `dynamic = true; return None;`.
       - If `self.count >= SEEN_PATHS_MAX`: return `None`.
       - Allocate `id = self.nodes.len() as u32`; `self.nodes.push(PathNode::default())`; `self.nodes[parent as usize].children.insert(pos, (key.into(), id))`; `self.count += 1`; return `Some(id)`.
3. `merge(&mut self, other: &Self)`: DFS merge `other` into `self` from root `0`, propagating `dynamic` flags and respecting `SEEN_CHILDREN_MAX` / `SEEN_PATHS_MAX`.
4. `to_paths(&self) -> Vec<Path>`: DFS emitting every non-root node as `Path(Vec<PathStep::Key(...)>)` in sorted lexicographic order (assert `result.len() == self.count`).
5. `from_paths(paths: &[Path]) -> Self`: inserts all `PathStep::Key` chains into a fresh trie (used on cache `open()` and `refresh()`).

#### Ingestion & Persistence Wiring

1. **`crates/core/src/storage/walk.rs`:**
   - Add `fn enter_path(&mut self, parent: u32, key: &str) -> Option<u32>` to `VisitSink` (returns `None` when `!self.needs_text()`, delegates to `seen_paths.enter(parent, key)` when `auto_fts == true`).
   - Pass `path_node: Option<u32>` into `visit_record` (`Some(0)` at root when `sink.needs_text()`, `None` otherwise):
     - On `Event::Field(name, child)`: compute `let next_node = path_node.and_then(|p| sink.enter_path(p, name));`. Pass `next_node` to recursive `visit_record` (when `end > start`) OR to `sink.index_child_text(child, next_node, depth + 1)` (when `end == start`).
     - On `Event::Element(child)`: pass the **same** `path_node` (collapsing array elements into their parent dotted path!).
   - In `IndexSink::index_child_text` and `ProjectSink::index_child_text`: replace the direct `any_span(child, depth, ...)` call with a 25-line helper `walk_text_and_paths(child, path_node, depth, &mut enter_path, &mut add_span)` that walks `child.read(...)` identically to `any_span`, calling `add_span` on `Event::Text|Number`, `enter_path` on `Event::Field(k, sub)`, and keeping `path_node` unchanged on `Event::Element(sub)`.
2. **Worker ownership (zero per-record overhead!):**
   - **Resident `Collection` (`crates/core/src/collection.rs`, `ingestion/build.rs`, `storage/build.rs`):** Each `SegmentBuilder` holds one `seen_paths: SeenPathTrie`, merged across workers after build into `Collection.seen_paths: Vec<Path>`.
   - **`FileCollection` (`walk.rs:Projector`, `files/build.rs`, `files/live.rs`, `files/delta.rs`, `files/catalog.rs`):**
     - Store `seen_paths: SeenPathTrie` directly on `Projector` (one per worker thread — **NOT** inside per-record `Projection`!).
     - Expose `Projector::into_seen_paths(self) -> SeenPathTrie` (or `take_seen_paths(&mut self) -> SeenPathTrie`).
     - At the end of each worker in `files/build.rs` and `files/delta.rs`, merge the worker's `SeenPathTrie` into `FileCatalog.seen_paths: Arc<[Path]>` (via `LiveState` on live build, or directly in `append_ingested_delta` on refresh).
3. **Persistence (`crates/core/src/ingestion/files/persist.rs`):**
   - Bump `MANIFEST_FORMAT_VERSION` by `+1` (currently `5 -> 6` against `main` `9d67e53b3a`). Keep `SEG_FORMAT_VERSION` unchanged!
   - Append `encode_settings_fields(&self.catalog.seen_paths, &mut body)` at the end of `manifest.bin` body (`serialize_manifest`), and decode with `decode_settings_fields` in `parse_manifest_body`!
   - On `compact()`: copy `self.catalog.seen_paths` unchanged into the compacted `FileCatalog`.

#### Core Enumeration Algorithm

Implement `pub(crate) fn enumerate_facets(...) -> Result<FacetPage, Error>` with exact signature:
```rust
/// Enumerate distinct values across all covered segments of `field_index`.
/// `scopes`: one entry per segment:
///   - `SegmentScope::All`: every slot `0..count` is live (no tombstones, no filter).
///   - `SegmentScope::Mask(slots)`: only slots in `slots` count (skip segment if `slots.is_empty()`).
pub(crate) enum SegmentScope<'a> {
    All,
    Mask(&'a Slots),
}
```

Step-by-step algorithm (split into cohesive `<= 70`-line helpers):

1. **`resolve_field_index(indexes: &[Index], segment_count: usize, path: &Path) -> Result<&FieldIndex, Error>`**:
   - Find index with `IndexTarget::Field(p) if p == path`.
   - Verify `index.info.covered_segments as usize == segment_count`.
   - Return `index.field_index().expect("field target uses FieldIndex")`.
2. **`prefix_upper_bound(prefix: &str) -> Option<ScalarKey>`**:
   - Computes the smallest byte sequence strictly greater than every UTF-8 string starting with `prefix` — note: **subtle UTF-8 gotcha!** Because `ScalarKey::String` holds a Rust `String` (must be valid UTF-8!), incrementing raw UTF-8 bytes can produce invalid UTF-8!
   - **Exact safe solution:** For `FlatFieldStore`, compare raw encoded bytes directly (`key_bytes.len() >= 1 + prefix.len() && key_bytes[0] == TAG_STRING && key_bytes[1..].starts_with(prefix.as_bytes())`) using `partition_point(|k| k[0] < TAG_STRING || (k[0] == TAG_STRING && &k[1..] < prefix.as_bytes()))` for `lo`, and advancing while `key_bytes[0] == TAG_STRING && key_bytes[1..].starts_with(prefix.as_bytes())` (or `partition_point` with raw byte prefix check for `hi`!).
   - For `Store::Memory` (`BTreeMap<ScalarKey, Slots>`): start at `Bound::Included(&ScalarKey::String(prefix.to_owned()))`, iterate forward while `matches!(key, ScalarKey::String(s) if s.starts_with(prefix))` and `break` immediately on the first non-matching key!
   - This avoids ANY invalid UTF-8 string construction and works identically on `Flat` and `BTree`!
3. **`segment_counts(seg: &FieldSegment, scope: SegmentScope<'_>, req: &FacetRequest<'_>, folded_prefix: Option<&str>, scratch: &mut String, totals: &mut BTreeMap<ScalarKey, u64>) -> Result<(), Error>`**:
   - If `seg.count() == 0` or `matches!(scope, SegmentScope::Mask(m) if m.is_empty())`, return `Ok(())`.
   - `let mask = match scope { SegmentScope::All => None, SegmentScope::Mask(m) => Some(m) };`
   - Determine bounds:
     - If `req.prefix.is_some()`: string sub-range only (`[String(""), EmptyArray)` for insensitive; prefix binary-search start for sensitive).
     - Else if `req.include_null`: `(Unbounded, Bound::Excluded(&ScalarKey::EmptyArray))`.
     - Else: `(Bound::Excluded(&ScalarKey::Null), Bound::Excluded(&ScalarKey::EmptyArray))`.
   - **Flat fast path (`Store::Flat(flat)`):**
     - Walk raw `(key_bytes, posting_bytes)` in the bounded slice.
     - For `Sensitive` prefix: `if !key_bytes[1..].starts_with(prefix_bytes) { break; }`.
     - For `Insensitive` prefix: decode UTF-8 `&key_bytes[1..]` via `std::str::from_utf8`, run `fold_into(s, scratch)`, `if !scratch.starts_with(folded_prefix) { continue; }`.
     - Compute `c = flat::count_posting_records(posting_bytes, seg.count(), seg.has_terminal_array(), mask)`.
     - If `c == 0`, skip decoding the key completely!
     - Else decode `key = flat::decode_key(key_bytes)` and `*totals.entry(key).or_insert(0) += c;`.
   - **Memory path (`Store::Memory` / fallback):**
     - Iterate `seg.store_ref().range(bounds)?`.
     - Apply the same prefix check (`break` on first non-prefix for `Sensitive`; `continue` for `Insensitive`).
     - Compute count:
       - If `seg.has_terminal_array()`: collapse with `selected_slots(seg, &posting.slots, true)` then `mask.map_or(collapsed.len(), |m| collapsed.intersect_len(m))`.
       - Else: `mask.map_or(posting.slots.len(), |m| posting.slots.intersect_len(m))`.
     - If `c > 0`, `*totals.entry(posting.key.into_owned()).or_insert(0) += c;`.
4. **`finalize_page(totals: BTreeMap<ScalarKey, u64>, req: &FacetRequest<'_>, scanned_candidates: u64) -> FacetPage`**:
   - `distinct_total = totals.len() as u64;`
   - Convert to `Vec<(ScalarKey, u64)>` (already sorted `KeyAsc` from `BTreeMap`!).
   - Order:
     - `FacetOrder::KeyAsc`: already ordered.
     - `FacetOrder::KeyDesc`: `entries.reverse();`.
     - `FacetOrder::CountDesc`: `entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));` (or if `offset + limit` is small, `select_nth_unstable_by` + sort prefix!).
   - Slice `offset..min(offset + limit, entries.len())`, convert each `ScalarKey` to `Value` via `scalar_key_to_value(key)`:
     - `ScalarKey::Null => Value::Null`
     - `ScalarKey::Bool(b) => Value::Bool(b)`
     - `ScalarKey::Number(n) => Value::Number(n.to_string().into())` *(add `Display` or `to_canonical_string()` on `NumberKey` — see Step 3B below!)*
     - `ScalarKey::String(s) => Value::String(s.into())`
     - Containers: `unreachable!("container sentinels excluded from facet range")`.
   - `truncated = (req.offset as usize).saturating_add(buckets.len()) < entries.len();`.

#### 3B. Canonical String Formatting on `NumberKey` (`crates/core/src/model/number.rs`)

`NumberKey` currently stores `{ negative: bool, coefficient: Box<str>, exponent: i64 }` (`crates/core/src/model/number.rs:9-14`) where `value = (-1)^negative * 0.<coefficient> * 10^exponent` (Wait: verify the exact exponent convention in `crates/core/src/model/number.rs` before implementing! Specifically check how `NumberKey::parse("1808")`, `"0"`, `"-0.05"`, `"1e20"` set `exponent` and `coefficient`!).
Implement `pub(crate) fn to_json_string(&self) -> String` in `crates/core/src/model/number.rs` with a round-trip unit test:
- Assert `NumberKey::parse(&key.to_json_string()) == Ok(key.clone())` for `0`, `1`, `-1`, `1808`, `0.5`, `0.000125`, `12.34`, `1e25`, `-1e-25`, max-length coefficients.
- Format integers without unnecessary scientific notation when `exponent` is within `-6..=20` (e.g., `1808` -> `"1808"`, `0.5` -> `"0.5"`, `0` -> `"0"`), and use `e` notation for extreme exponents so `Value::Number` never allocates gigabytes of zeros for `1e1000000`!

---

### Step 4: Wire Into `Collection` & `FileCollection`

#### 4A. `Collection` (`crates/core/src/query/facet.rs` or `execute.rs`)

```rust
impl<R: Record> Collection<'_, R> {
    /// Return all known field paths (both indexed fields and paths observed during ingestion),
    /// sorted lexicographically by path.
    pub fn known_fields(&self) -> Vec<KnownField> { ... }

    /// Enumerate distinct values and record counts from an indexed field dictionary.
    pub fn facets(&self, request: &FacetRequest<'_>) -> Result<FacetPage, Error> { ... }
}
```
- `known_fields()`: starts with a `BTreeMap<Path, KnownField>` seeded from `self.seen_paths` (`indexed: false, scalar_order: false, is_multivalued: false`), then inserts/overlays every `IndexTarget::Field(path)` from `self.indexes` with `indexed: true, scalar_order: info.scalar_order, is_multivalued: field_index.is_multivalued()` (note: requires `Ord` on `Path` and `PathStep` — derive `Ord, PartialOrd` in `crates/core/src/model/path.rs`!).
- When `request.query` is `None`: pass `SegmentScope::All` for every segment.
- When `request.query` is `Some(q)`: bind and plan `q` (ignoring `sort`/`offset`/`limit`), call `self.select(&plan, None)?` to obtain `Vec<SegmentHits>`, and map each segment to `SegmentScope::Mask(&hits.slots)`.

#### 4B. `FileCollection` (`crates/core/src/query/files.rs`)

```rust
impl<L: FileLoader> FileCollection<L> {
    /// Return all known field paths (both indexed fields and paths observed during ingestion),
    /// sorted lexicographically by path.
    pub fn known_fields(&self) -> Vec<KnownField> { ... }

    /// Enumerate distinct values and live record counts from an indexed field dictionary.
    /// Zero files are opened when `request.query` is `None` or fully satisfied by exact indexes.
    pub async fn facets(&self, request: &FacetRequest<'_>) -> Result<FacetPage, Error> { ... }
}
```
- **Unscoped (`request.query.is_none()`):**
  - For each segment `seg_idx`:
    - If `self.catalog.tombstones.segment(seg_idx)` is empty (`None` or `is_empty()`), use `SegmentScope::All`.
    - Otherwise build `live = Slots::all(seg_len); live.subtract(dead);` and pass `SegmentScope::Mask(&live)`.
  - `scanned_candidates = 0`. Zero async I/O!
- **Scoped (`request.query == Some(q)`):**
  - Clone `q` into `Query<'static>` (with `sort: Vec::new(), offset: 0, limit: None` — add an internal `Query::into_owned_filter_only` helper or require `Query<'static>` on `FileFacetRequest` / convert `q` via `Arc::new(Query::owned_terms(q))`).
    - *Simpler, cleaner choice:* Make `FacetRequest.query` be `Option<&'a Query<'static>>` OR accept `query: Option<Arc<Query<'static>>>` on `FileCollection::facets` — wait: to keep ONE unified `FacetRequest` struct usable on both `Collection` and `FileCollection`, give `Term::into_owned(&self) -> Term<'static>` (a tiny 25-line helper converting `Cow::Borrowed` -> `Cow::Owned` inside `Literal`)! Then `FacetRequest<'a>` works uniformly on both `Collection` and `FileCollection` with zero awkwardness!
  - Run `plan_file_query`, `collect_segment_bounds(&filter)` -> `(mut hits, pending)`.
  - If `!pending.is_empty()`: run `self.scan_files(filter, pending, ScanSort::None, RetainStrategy::None, Default::default()).await?`, merge verified hits back into `hits` (same helper as `select_page`), record `scanned_candidates = scan.candidates_scanned`.
  - Pass `SegmentScope::Mask(&seg_hits.slots)` per segment to `enumerate_facets`.

---

### Step 5: CLI & TUI Integration (`crates/cli/`)

#### 5A. CLI Facets Mode (`crates/cli/src/args.rs`, `runner.rs`, `output.rs`, `lib.rs`)

Add flags to `Arguments` in `crates/cli/src/args.rs`:
- `--fields`: list all `KnownField`s across selected collections (`path`, `indexed`, `scalar_order`, `is_multivalued`) in NDJSON or table format (mutually exclusive with `--tui`, `--facets`, `--locator-only`).
- `--facets <FIELD_PATH>`: enumerate distinct values and counts for an indexed field instead of returning hits (mutually exclusive with `--tui`, `--fields`, `--locator-only`, `--sort`).
- `--facet-prefix <PREFIX>`: optional prefix filter for `--facets`.
- `--facet-order <count|key|key-desc>`: default `count`.
- `--facet-null`: include explicit `null` values.
- Reuse existing `-i/--ignore-case` / `-s/--case-sensitive`, `--limit` (default `100` in facets mode), `--offset` (default `0`), and `query` / `--fts` / `--regex` as the optional scope filter!

Multi-collection merge in `crates/cli/src/runner.rs`:
- Run `col.facets(&req)` across each selected collection, merge buckets by `Value` (or canonical string/scalar key) summing counts, apply `FacetOrder`, `offset`, `limit`, and emit:
  - `OutputFormat::Ndjson`: `{ "protocol_version": 1, "type": "facet", "field": "...", "value": ..., "count": N }` + `facet_done` summary.
  - `OutputFormat::Table` / `Compact`: aligned `VALUE | COUNT` table with total distinct count footer.

#### 5B. TUI Filter Autocomplete (`crates/cli/src/tui/autocomplete.rs`, `app.rs`, `mod.rs`, `view.rs`)

Create `crates/cli/src/tui/autocomplete.rs` + `autocomplete.test.rs` with a pure, headless state machine:
- `enum CompletionKind { Field, Value { field: Path, quoted: bool } }`
- `struct CompletionItem { display: String, insert: String, badge: Option<&'static str>, count: Option<u64> }`
- `struct AutocompleteState { open: bool, replace_range: Range<usize>, kind: CompletionKind, items: Vec<CompletionItem>, selected: usize }`
- Trigger logic (`parse_completion_context(text: &str, cursor: usize) -> Option<CompletionContext>`):
  - Cursor right after `=`, `!=`, `?=`, `~`, `~i`, `<`, `<=`, `>`, `>=` (with optional whitespace and optional opening `'`/`"`): `CompletionKind::Value { field, prefix }`.
  - Cursor at start of a filter token (start of input, or after `&&`, `||`, `(`): `CompletionKind::Field { prefix }`.
- Data source:
  - `Field`: matches case-insensitively against the union of `col.known_fields()` across active collections (instant, in-memory, 0 I/O!). Rank **`indexed: true` paths first** (displaying `badge: Some("[idx]")`), followed by unindexed seen paths (`badge: None`), both alphabetically within their group.
  - `Value`: check if `field` is indexed (`indexed == true`) in at least one active collection. If indexed, call `col.facets(&FacetRequest { path, query: None, prefix: Some(prefix), prefix_case: CaseSensitivity::Insensitive, limit: 12, order: FacetOrder::CountDesc, .. })` across matching collections (0 file opens! Instant <1ms typing responsiveness). If unindexed, close/skip the value popup without touching disk!
- Keybindings in `Focus::Filter` (`crates/cli/src/tui/mod.rs`):
  - `Ctrl+Space`: explicitly open/refresh completion popup.
  - While typing in `Focus::Filter`: auto-update popup if already open (or when cursor enters a value position after an operator on an indexed field).
  - When `autocomplete.open`:
    - `Down` / `Up`: move `autocomplete.selected`.
    - `Tab` or `Enter`: accept selected item via `app.filter.replace(range.start, range.end, &item.insert)`, close popup, schedule query.
    - `Esc`: close popup without modifying filter text.
  - When `!autocomplete.open`: `Tab` / `BackTab` keeps existing focus-cycling behavior unchanged!
- Rendering (`crates/cli/src/tui/view.rs`): draw a compact anchored dropdown directly below the Filter bar showing up to 8 items with right-aligned `[idx]` badges (for fields) or `(count)` hints (for values).

---

## 4. Incremental Commit Plan

1. **Commit 1 (`storage + seen-path trie`):** Add `Slots::intersect_len`, `flat::count_posting_records`, `flat::FlatFieldStore::raw_range`, `NumberKey::to_json_string`, `Index::field_index` / `FieldSegment` accessors, `Ord` on `Path`/`PathStep`, and `crates/core/src/storage/paths.rs` (`SeenPathTrie`) + unit tests in `slots.test.rs`, `flat.test.rs`, `number.test.rs`, `paths.test.rs`.
2. **Commit 2 (`seen-path ingestion + manifest persistence`):** Wire `SeenPathTrie` into `walk.rs`, `SegmentBuilder`, `Projector`, `files/{build,live,delta,compact,persist}.rs` (`MANIFEST_FORMAT_VERSION + 1`) + persistence/refresh/dynamic-cap tests.
3. **Commit 3 (`core facets + known_fields`):** Add `crates/core/src/query/facet.rs`, `facet.test.rs`, `Term::into_owned`, `Collection::{facets, known_fields}`, and `FileCollection::{facets, known_fields}` + full parity tests (Flat & BTree, single & multi-segment, terminal arrays, dotted paths, tombstones, scoped exact vs scoped scan, prefixes, `CountDesc`/`KeyAsc`/`KeyDesc`, pagination).
4. **Commit 4 (`cli + tui + bench`):** Add `--facets` and `--fields` CLI flags & output, TUI `autocomplete.rs` + view/keybindings (`[idx]` badges + indexed value lookup), and Musenalm facet + seen-path regression cases in `bench_musenalm_json/main.rs` + full validation.

---

## 5. Verification, Unit Test Matrix & Benchmark Regression Plan

### Required Commands
```bash
cargo fmt --check
cargo test --workspace --all-targets --all-features
cargo test -p obj-core --no-default-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo run --release --example bench_musenalm_json -p obj-loader-json
```

### Required Unit Tests (`crates/core/src/query/facet.test.rs` & `storage/paths.test.rs`)
1. **Seen-path trie & dynamic-map guard (`paths.test.rs`):**
   - Nested objects & collapsed arrays (`{"items": [{"a": 1}, {"b": [{"c": 2}]}]}` -> `items`, `items.a`, `items.b`, `items.b.c`).
   - Per-node fanout cap (`SEEN_CHILDREN_MAX = 128`): inserting 500 UUID keys under `"map"` stops at 128, marks `"map"` dynamic, and never records keys under `"map.*"` afterwards.
   - Global cap (`SEEN_PATHS_MAX = 4_096`): never exceeds 4,096 nodes across single-worker or multi-worker `merge()`.
   - `FileCollection` `save()` -> `open()` (mmap & heap) -> `refresh()` (adds new path from added file) -> `compact()` preserves all `known_fields()`, and `auto_fts == false` still returns indexed fields without forcing unindexed subtree walks.
2. **Backend & segment parity:** Compare `facets()` across `FieldBackend::Flat` vs `FieldBackend::BTree`, and single-segment vs multi-segment (`segment_records = 3`), against an independent oracle traversal over JSON rows.
3. **Element-plane deduplication:** Record `{"items": [{"v": "a"}, {"v": ["a", "a"]}], "tags": ["x", "x"]}` counts `"a"` as `1` and `"x"` as `1`, never `2` or `3`.
4. **Container sentinels excluded:** Field with `[]`, `["a"]`, `{}`, `{"k": 1}`, `null`, `""` returns only `"a"` and `""` (and `null` iff `include_null == true`); never container keys.
5. **Prefix filtering:** Sensitive (`"Mü"` matches `"München"`, not `"münchen"`) and insensitive (`"str"` matches `"Straße"` and `"straße"`, non-strings excluded, empty prefix `Some("")` returns all strings only).
6. **Ordering & pagination:** `CountDesc` (with deterministic key tie-break), `KeyAsc`, `KeyDesc`, `offset`, `limit = 0`, `offset >= distinct_total`, `truncated` flag exactness.
7. **Scoped facets & tombstones (`FileCollection`):**
   - Unscoped after `delete_by_id` / `remove_file`: deleted records subtracted; keys dropping to count `0` disappear from `buckets` and `distinct_total`.
   - Exact-indexed scope (`year >= 1800`): `scanned_candidates == 0` and exact counts match oracle.
   - Scanner-verified scope (`preferred_title ~ "Almanach"`): `scanned_candidates > 0` and exact counts match oracle.
8. **Error paths:** Unindexed field path returns `Err(Error::InvalidPredicate(_))`; uncovered segment returns `Err(Error::InvalidPredicate(_))`.

### Required Benchmark Regression Cases (`crates/loader-json/examples/bench_musenalm_json/main.rs`)
Add a `facet_bench(collections)` function verifying independent oracle counts and asserting `scanned_candidates == 0` for unscoped & exact-indexed scopes:
1. `entries.known_fields()` contains both indexed fields (`edit_state`, `language`, `year` with `indexed == true`) and unindexed seen fields (`preferred_title` with `indexed == false`), with total count `<= SEEN_PATHS_MAX`.
2. Unscoped `entries` `edit_state` (`CountDesc`, top 10, `scanned_candidates == 0`).
3. Unscoped multivalued terminal-array `entries` `language` (`CountDesc`, top 10, `scanned_candidates == 0`).
4. Unscoped dotted-path-through-array `contents` `contributors.type` (`CountDesc`, top 10, `scanned_candidates == 0`).
5. Prefix-filtered `entries` `edit_state` with `prefix = Some("re")`, `CaseSensitivity::Insensitive` (`scanned_candidates == 0`).
6. Exact-indexed scoped `entries` `edit_state` with query `year >= 1800 && year < 1850` (`scanned_candidates == 0`).
7. Verify Musenalm index build time stays within 3% of base revision (confirming `SeenPathTrie` has negligible build overhead) and 150-query pass has zero regression.


## Implementation report

Completed December 1, 2026 on `integration/facet-dictionary-api` in
`/home/simon/source/obj-integration-facet-dictionary-api`. Work started from
merged main at `13d7460614`, which includes request cancellation. The integration
worktree is retained for merge review.

| Commit | Implementation |
| --- | --- |
| `0a5e3914fc` | Posting counts, scalar key formatting, field dictionary access and bounded path trie |
| `a252812211` | Path discovery in the FTS walk, live and delta ingestion, manifest v6 and compacted snapshots |
| `10660e471c` | Resident and file-backed facets, live-slot and scoped counts, cancellation, contiguous text projection and lifecycle tests |
| `a55159aaee` | CLI field and facet modes, global bucket counts, TUI completion and fixture benchmarks |

The CLI merges complete collection dictionaries before ordering and paging. The
filter popup uses active in-memory snapshots. Headless tests cover ranked fields,
quoted Unicode values, keyboard navigation and value completion after the source
file has been removed. The segment format remains at v3. Existing v5 manifests
require a cache rebuild to populate observed paths.

### Validation

- `cargo fmt --check` and `git diff --check` passed.
- `cargo test --workspace --all-targets --all-features` passed all 311 tests.
- `cargo test -p obj-core --no-default-features` passed 145 unit tests and three doctests.
- `cargo clippy --workspace --all-targets --all-features -- -D warnings` passed.
- `cargo run --release --example bench_musenalm_json -p obj-loader-json` passed on
  148,486 records. All 150 queries matched expected counts and page sizes. All
  five facet cases matched independently computed per-record counts and verified
  zero candidate records. The regex and modifier checks also passed.

### Performance

Release builds used Rust 1.100.0 on Linux with 32 available CPUs and default build
options. Both revisions read the same Musenalm fixture directory. Ten paired runs
alternated execution order. Build times sum the seven collection build durations.

| Median duration | Merged main | With facets | Change |
| --- | ---: | ---: | ---: |
| Build | 292.96 ms | 299.80 ms | +2.3% |
| 150-query pass | 694.08 ms | 665.35 ms | −4.1% |

Initial timing exceeded the 3% build budget. Staging text spans in a contiguous
UTF-8 buffer with explicit span boundaries reduced allocations and met the target.
Final single-run facet times ranged from 0.002 ms for the prefix filter to
0.114 ms for the indexed year scope. Timing depends on host load and dictionary
size. Insensitive prefixes examine the string portion of the dictionary.

All changes were made directly on the integration branch. No new dependencies or
subordinate worktrees were needed.

### Review Polish

- Split `FileCollection::facets_cancellable` (`crates/core/src/query/files.rs`) into `scoped_facets` and `unscoped_facets` to stay within the 70-line TigerStyle limit.
- Wrapped the two > 100-column lines in `crates/core/src/query/facet.rs` and `crates/cli/src/runner.rs`, updated the `MANIFEST_FORMAT_VERSION = 6` doc comment in `crates/core/src/ingestion/files/persist.rs`, added vertical spacing and invariant assertions in `paths.rs` and `facet.rs`.
- Expanded `find_operator` and `pattern` detection in `crates/cli/src/tui/autocomplete.rs` to handle all compound operators (`!~`, `!~i`, `?!=`, `?~`, `?~i`, `?!~`, `?!~i`, `?<`, `?<=`, `?>`, `?>=`) with unit test coverage.
- Re-validated `cargo fmt --check`, workspace tests, `--no-default-features`, and strict clippy.
