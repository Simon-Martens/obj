# Milestone 1: Flat field storage, swappable backends, and segment sizing

Implement a direct flat field-index builder and sealed sorted-array store (`FlatFieldStore`), make both field storage and bigram FTS storage selectable for apples-to-apples performance comparison, and support configurable segment record/byte limits — all **in-memory** as the foundation for Milestones 2–5.

Read `docs/ai/README.md`, `docs/ai/goals/persistent-incremental-index.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md` before starting. Never write to `docs/human/`.

---

## 1. Branch, worktree, and TigerStyle rules

- **Integration branch:** Create `integration/persistent-incremental-index` from `main` (base commit `9b44f8e3d1` or current `main` HEAD) and create the sibling worktree `../obj-integration-persistent-incremental-index`.
  - Milestones 2–5 will **reuse this exact branch and worktree**. Do not delete the worktree after completion.
- **Mandatory TigerStyle rules (verified before check-in):**
  - **Hard 70-line limit per function** (counting from `fn` signature through closing `}` after `cargo fmt`). Split helpers cleanly.
  - **Assertion density ≥ 2 meaningful assertions per function**, plus compile-time `const _: () = { ... };` assertions for all layout/limit constants.
  - **Comment every struct and enum**, and comment all non-obvious invariants or gotchas (`docs/human/coding_style.md`).
  - **All tests live in separate `.test.rs` files** (`#[cfg(test)] #[path = "...test.rs"] mod tests;`).
  - **Zero `unsafe` pointer casts** for binary encoding/decoding: always use `from_le_bytes` / `to_le_bytes`.
  - **No magic sentinels or overloaded `Option` meanings.** Use explicit enums and positive conditions.
- **Stop after Milestone 1:** After committing and pushing the completed task report to `docs/ai/done/persistent-index-1-flat-storage.md` on `integration/persistent-incremental-index`, **STOP and check in with the user**. Do NOT start Milestone 2 until the user explicitly authorizes it.

---

## 2. Current codebase anchors (`9b44f8e3d1`)

Inspect these files before editing:
- `crates/core/src/storage/mod.rs` — concrete `enum Store<Key>`, `enum Cursor<'store, Key>`, `enum DictionaryBackend`. Notice `const _: () = assert!(size_of::<Arc<Store<ScalarKey>>>() == size_of::<usize>());`.
- `crates/core/src/storage/field.rs` — `FieldSegment`, `FieldIndex`, `field_probe`, `range_bounds`.
- `crates/core/src/storage/packed.rs` — `Packed` (`keys: Vec<u16>`, `ends: Vec<u32>`, `data: Vec<u8>`, `dense_bytes: usize`) and `Column<'a>`. Notice `Packed::ends` is already `Vec<u32>`!
- `crates/core/src/storage/bigram.rs` — `BigramBuilder`, `BigramIndex { adjacent: Packed, skip_one: Packed }`.
- `crates/core/src/storage/build.rs` — `SegmentIndexes`, `SegmentBuilder`.
- `crates/core/src/storage/slots.rs` — `Slots::{One, Sparse, Dense}`.
- `crates/core/src/model/mod.rs` & `crates/core/src/model/number.rs` — `ScalarKey`, `NumberKey { negative: bool, coefficient: Box<str>, exponent: i64 }`.
- `crates/core/src/collection.rs` — `Settings`, `BuildOptions`.
- `crates/core/src/segmentation.rs` — `RECORDS_PER_SEGMENT: u32 = 4096`.
- `crates/core/src/ingestion/files/build.rs` — `Batch`, `Staging`, `RECORDS_PER_SEGMENT`.

---

## 3. Exact public configuration API

In `crates/core/src/collection.rs` (and re-export at `crates/core/src/lib.rs`):

```rust
/// Physical per-segment dictionary representation for field indexes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FieldBackend {
    /// Direct flat sorted byte arena (`FlatFieldStore`), built without `BTreeMap`.
    #[default]
    Flat,
    /// Legacy in-memory `BTreeMap<ScalarKey, Slots>` backend retained for benchmarking.
    BTree,
}

/// Physical per-segment posting representation for whole-record bigram FTS.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FtsBackend {
    /// Packed sparse LEB128 / dense bitset columns (`Packed`).
    #[default]
    Packed,
    /// Legacy `BTreeMap<u16, Slots>` bigram channels retained for benchmarking.
    BTree,
}
```

Extend `BuildOptions` (keep `Default` backwards-compatible!):

```rust
/// Construction limits and backend selection for a single collection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BuildOptions {
    /// Defaults to available CPUs. One selects inline construction.
    pub max_workers: Option<NonZeroUsize>,
    /// Maximum records per sealed segment. `None` uses `RECORDS_PER_SEGMENT` (4,096).
    /// Must be a positive multiple of 64 (and `<= 65_536`).
    pub segment_records: Option<u32>,
    /// Maximum field-staging bytes before sealing a segment early. `None` uses `SEGMENT_BYTES_MAX` (8 MiB).
    pub segment_bytes: Option<usize>,
    /// Field-index dictionary backend.
    pub field_backend: FieldBackend,
    /// Whole-record bigram FTS storage backend.
    pub fts_backend: FtsBackend,
}
```

**Validation rule (in `BuildOptions::resolve_segment_records`):**
- Define `pub(crate) const SEGMENT_RECORDS_MAX: u32 = 65_536;` and `pub(crate) const SEGMENT_BYTES_MAX: usize = 8 * 1024 * 1024;`.
- Validate `segment_records` at build entry (`Collection::construct` and `LiveBuild::start`): if `Some(n)` and `(n == 0 || !n.is_multiple_of(64) || n > SEGMENT_RECORDS_MAX)`, return `Err(Error::Storage("segment_records must be a nonzero multiple of 64 up to 65536".into()))`.
- Keep existing `BuildOptions { max_workers: Some(...) }` call sites working by adding `..BuildOptions::default()` where needed (update workspace call sites cleanly).

---

## 4. Exact binary encoding for `ScalarKey` and `Slots` (`crates/core/src/storage/flat.rs`)

Create a new module `crates/core/src/storage/flat.rs` (wired in `crates/core/src/storage/mod.rs`, with tests in `crates/core/src/storage/flat.test.rs`).

### 4.1 Exact `ScalarKey` wire encoding (tag-prefixed, compact, zero allocations to compare)

Tag byte (MUST match `ScalarKey` variant order in `crates/core/src/model/mod.rs`!):
- `0u8` → `ScalarKey::Null` (total 1 byte)
- `1u8` + `0u8 | 1u8` → `ScalarKey::Bool(false | true)` (total 2 bytes)
- `2u8` + `neg: u8` (`0` or `1`) + `exp: [u8; 8]` (`exponent.to_le_bytes()`) + `coeff: &[u8]` (ASCII digits of `NumberKey::coefficient`) → `ScalarKey::Number` (total `10 + coeff.len()` bytes)
- `3u8` + `utf8: &[u8]` → `ScalarKey::String` (total `1 + utf8.len()` bytes)
- `4u8` → `ScalarKey::EmptyArray` (total 1 byte)
- `5u8` → `ScalarKey::NonEmptyArray` (total 1 byte)
- `6u8` → `ScalarKey::EmptyObject` (total 1 byte)
- `7u8` → `ScalarKey::NonEmptyObject` (total 1 byte)

**Critical helper requirements in `crates/core/src/model/number.rs`:**
- Add `pub(crate) fn parts(&self) -> (bool, i64, &str)` returning `(self.negative, self.exponent, &self.coefficient)`.
- Add `pub(crate) fn from_normalized_parts(negative: bool, exponent: i64, coefficient: &str) -> Self` (with assertions that `coefficient.bytes().all(|b| b.is_ascii_digit())` and when `coefficient.is_empty()`, `!negative && exponent == 0`).
- Add `pub(crate) fn cmp_parts(a: (bool, i64, &str), b: (bool, i64, &str)) -> Ordering` reusing the exact comparison logic from `Ord for NumberKey` so **comparing two encoded `ScalarKey` byte slices OR comparing an encoded `&[u8]` against a `&ScalarKey` requires ZERO heap allocations!**

**Write two zero-allocation comparators in `flat.rs`:**
1. `pub(crate) fn cmp_encoded(a: &[u8], b: &[u8]) -> Ordering` — compares two encoded `ScalarKey` slices identically to `ScalarKey::cmp`!
2. `pub(crate) fn cmp_encoded_to_key(encoded: &[u8], target: &ScalarKey) -> Ordering` — compares an encoded slice against a `&ScalarKey` identically to `decode_key(encoded).cmp(target)` with zero heap allocations!
3. `pub(crate) fn decode_key(encoded: &[u8]) -> ScalarKey` — used only when a `Cursor` actually yields a `Posting { key: Cow::Owned(...) }`.

**Invariant to test exhaustively:** For every pair `(a, b)` across all 8 `ScalarKey` variants (including negative/zero/positive/fractional/scientific `NumberKey`s, empty & Unicode strings, bools, null, containers):
- `cmp_encoded(&enc(a), &enc(b)) == a.cmp(&b)`
- `cmp_encoded_to_key(&enc(a), &b) == a.cmp(&b)`
- `decode_key(&enc(a)) == a`

### 4.2 Exact `Slots` wire encoding (tag-prefixed, compact, reusable across `FlatFieldStore` and Milestone 4 disk files)

Encode a non-empty sorted slice of deduplicated `slot: u32` values into `posting_bytes: &mut Vec<u8>`:
- Tag `0u8` + `slot.to_le_bytes()` (5 bytes total) → `Slots::One(slot)` when `count == 1`.
- Otherwise compute `dense_words = (last_slot / 64) as usize + 1`, `dense_bytes = 1 + 4 + dense_words * 8` (1-byte tag + `u32` member count + `u64` LE words):
  - Try sparse LEB128 gap encoding first (tag `1u8` + unsigned LEB128 gaps, starting from `previous = 0`): if `sparse_len < dense_bytes`, keep sparse.
  - Otherwise truncate back to `start`, write tag `2u8` + `(count as u32).to_le_bytes()` + `dense_words` little-endian `u64` bitset words!

Write `pub(crate) fn decode_slots(bytes: &[u8]) -> Slots` (matching tag `0`, `1`, `2`, asserting non-empty input and exact byte consumption).
Also write `pub(crate) fn slots_contains(bytes: &[u8], target: u32) -> bool` (fast-path for `Slots::One` probe without allocating a `Vec`!) if helpful for `field_probe`.

### 4.3 `FlatFieldStore` data structure (dual-ready for Milestone 4 `mmap`)

Design `FlatFieldStore` using a clean backing enum right away (or `FlatBytes`) so Milestone 4 only adds the `Mapped(Arc<Mmap>, Range<usize>)` variant without rewriting lookup logic:

```rust
/// Backing byte storage for flat sealed index sections.
/// Milestone 4 adds a `Mapped` variant backed by `Arc<memmap2::Mmap>`.
#[derive(Clone)]
pub(crate) enum FlatBytes {
    Owned(Arc<[u8]>),
}

impl FlatBytes {
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
        }
    }
}
```

And `FlatFieldStore` itself stores ONE contiguous byte buffer (or 4 section ranges inside one `FlatBytes` buffer — **one contiguous `FlatBytes` buffer is even cleaner for `mmap` in Milestone 4!!**):

```rust
/// Sealed, immutable sorted field dictionary backed by flat little-endian arrays.
///
/// Layout inside `bytes`:
/// - `key_ends`: `count` little-endian `u32` end offsets into `key_data`
/// - `key_data`: concatenated encoded `ScalarKey` slices
/// - `posting_ends`: `count` little-endian `u32` end offsets into `posting_data`
/// - `posting_data`: concatenated encoded `Slots` slices
#[derive(Clone)]
pub(crate) struct FlatFieldStore {
    bytes: FlatBytes,
    count: u32,
    key_ends_start: usize,
    key_data_start: usize,
    posting_ends_start: usize,
    posting_data_start: usize,
}
```

**Look how clean this single-buffer layout is:**
- Reading `key_end(i)`: `u32::from_le_bytes(buf[key_ends_start + i*4 ..][..4].try_into().unwrap()) as usize`.
- Reading `key_slice(i)`: `&buf[key_data_start + prev_end .. key_data_start + end]`.
- Reading `posting_slice(i)`: `&buf[posting_data_start + prev_end .. posting_data_start + end]`.
- `get(&self, target: &ScalarKey) -> Option<Slots>`: binary search `0..self.count as usize` using `cmp_encoded_to_key(self.key_slice(mid), target)`, decode only the winning posting!
- `range(&self, bounds: KeyBounds<'_, ScalarKey>) -> FlatCursor<'_>`: binary search `lo` and `hi` indices (`0..=count`) using `cmp_encoded_to_key`, then yield `lo..hi` forward (`next`) or backward (`next_back`) — **implementing `DoubleEndedIterator` in 15 lines!**
- **Zero `unsafe`, zero pointer casts, 100% ready for Milestone 4 `mmap`!**

### 4.4 `FlatFieldBuilder` (direct flat construction — NO `BTreeMap`!)

```rust
/// Reusable per-worker staging buffers for one indexed field.
/// Cleared without releasing capacity when each segment seals.
#[derive(Default)]
pub(crate) struct FlatFieldBuilder {
    /// Concatenated encoded `ScalarKey` bytes for every occurrence in the open segment.
    raw_keys: Vec<u8>,
    /// `(key_start, key_end, slot)` triples sorted and grouped on seal.
    entries: Vec<(u32, u32, u32)>,
}
```

Methods on `FlatFieldBuilder`:
1. `pub(crate) fn reset(&mut self)`: `self.raw_keys.clear(); self.entries.clear();` (retains capacity across segments!).
2. `pub(crate) fn staging_bytes(&self) -> usize`: `self.raw_keys.len() + self.entries.len() * size_of::<(u32, u32, u32)>()`.
3. `pub(crate) fn push_event(&mut self, slot: u32, event: crate::Event<'_>) -> Result<(), Error>`: encodes `event` directly into `self.raw_keys` (ZERO `String` allocation!) and pushes `(start, end, slot)` to `self.entries`.
4. `pub(crate) fn push_key(&mut self, slot: u32, key: &ScalarKey)`: encodes `key` into `self.raw_keys` and pushes `(start, end, slot)` to `self.entries`.
5. `pub(crate) fn finish(&mut self) -> FlatFieldStore`:
   - If `self.entries.is_empty()`: return empty `FlatFieldStore`.
   - `self.entries.sort_unstable_by(|a, b| cmp_encoded(&self.raw_keys[a.0 as usize..a.1 as usize], &self.raw_keys[b.0 as usize..b.1 as usize]).then_with(|| a.2.cmp(&b.2)));`
   - Single linear pass over `self.entries` grouping consecutive equal keys:
     - Deduplicate equal `slot` values within a key group (multivalued fields like `language: ["ger", "ger"]` can emit the same `(key, slot)` twice!).
     - Append unique key slice to `key_data` and end offset to `key_ends`.
     - Encode deduplicated sorted slots into `posting_data` and end offset to `posting_ends`.
   - Pack `[key_ends_le_bytes | key_data | posting_ends_le_bytes | posting_data]` into one exact-sized `Vec<u8>` → `FlatBytes::Owned(buf.into())`.
   - Call `self.reset()` so capacities stay warm on the worker for the next segment!
   - Assert postconditions: `assert_eq!(store.len(), distinct_keys);` and `assert_eq!(buf.len(), posting_data_start + posting_data.len());`.

### 4.5 Wiring `FlatFieldStore` into `Store<Key>`, `Cursor`, `FieldSegment`, and `SegmentBuilder`

1. In `crates/core/src/storage/mod.rs`:
   - Notice `Store<Key>` is generic over `Key`, while `FlatFieldStore` is specialized to `ScalarKey` (or `Store` can be specialized to `ScalarKey` since `ScalarKey` is the ONLY non-test key type! Check `grep -rn "Store<" crates/core/src/` — if tests use `Store<u32>` or `Store<&str>`, either keep `Store<ScalarKey>` concrete or store `Flat(FlatFieldStore)` on a `FieldStore` enum!).
   - **Cleanest approach (check call sites first!):** If `storage.test.rs` only tests `Store<ScalarKey>` (or small keys), make `Store::Flat(FlatFieldStore)` either via a small `FieldKey` helper or specialize `Store` to `ScalarKey` (keeping `size_of::<Arc<Store<ScalarKey>>>() == size_of::<usize>()`!).
   - Add `Cursor::Flat(flat::FlatCursor<'store>)` to `Cursor<'store, ScalarKey>`.
   - Note: `Store::Flat` is **read-only** (sealed); `Store::insert` on `Flat` is `unreachable!("flat store is immutable once sealed")`.
2. In `crates/core/src/storage/build.rs` and `field.rs`:
   - Give `SegmentBuilder` a `field_builders: Vec<FlatFieldBuilder>` (used when `field_backend == FieldBackend::Flat`, empty when `FieldBackend::BTree`).
   - When `FieldBackend::Flat`:
     - `walk.rs` / `Projection::apply` writes into `SegmentBuilder::field_builders[f]` (updating `FieldSegment`'s boolean flags `scalar_order`, `has_implicit_array`, `has_terminal_array` identically!).
     - `SegmentBuilder::finish` calls `builder.finish()` on each `FlatFieldBuilder` and sets `batch.fields[f].store = Arc::new(Store::Flat(flat_store))`.
     - `SegmentBuilder::staging_bytes()` sums `field_builders[f].staging_bytes()` so `ingestion/files/build.rs` (`Batch::add`) can seal early when `staging_bytes >= segment_bytes`!
   - When `FieldBackend::BTree`:
     - Preserves the exact existing `Store::Memory(BTreeMap)` path unchanged!
3. In `crates/core/src/ingestion/files/build.rs`:
   - Pass `BuildOptions` (including `segment_records`, `segment_bytes`, `field_backend`, `fts_backend`) into `Batch::new` and `Staging::new` (via `Publisher`).
   - In `Batch::add`: seal when `self.index.count == self.segment_records || self.builder.staging_bytes() >= self.segment_bytes`.
   - In `Staging::emit` / `Staging::commit`: use `self.segment_records` instead of hardcoded `RECORDS_PER_SEGMENT` everywhere (watch `Staging::commit` line 152: sum actual `part.rows.len()` across `self.parts` instead of assuming every sealed part has exactly `RECORDS_PER_SEGMENT` rows, because byte-budget sealing can seal a part early with fewer rows!!).
   - **CRITICAL GOTCHA:** Double-check `Staging::commit` line 152! Because byte-budget sealing can seal a private part with `< segment_records` rows, compute `let count = self.parts.iter().map(|s| s.rows.len()).sum::<usize>() + self.tail.len();`!

---

## 5. Swappable bigram FTS backend (`crates/core/src/storage/bigram.rs`)

Keep `BigramIndex` swappable with **zero vtable overhead** using a concrete enum:

```rust
/// Physical storage backing for one segment's two bigram channels.
pub(crate) enum BigramIndex {
    /// Packed sparse LEB128 / dense bitset columns (default, mmap-ready).
    Packed {
        adjacent: Packed,
        skip_one: Packed,
    },
    /// Legacy `BTreeMap<u16, Slots>` channels retained for perf comparisons.
    BTree {
        adjacent: std::collections::BTreeMap<u16, Slots>,
        skip_one: std::collections::BTreeMap<u16, Slots>,
    },
}
```

- `BigramBuilder::new(backend: FtsBackend)`:
  - When `FtsBackend::Packed`: runs the exact existing `Channel::finish` → `BigramIndex::Packed { adjacent, skip_one }`.
  - When `FtsBackend::BTree`: calls `Channel::finish_btree` (reusing `Channel::publish` logic to collect `BTreeMap<u16, Slots>`) → `BigramIndex::BTree { adjacent, skip_one }`.
- `BigramIndex::candidates(&self, keys, input)`:
  - `Self::Packed` → exact existing `Column::intersect` path.
  - `Self::BTree` → look up each `Gram` in `adjacent`/`skip_one`, sort shortest-first, intersect `Slots` (and `input`).
- `BigramIndex::visit(&self, emit)`:
  - Supports `TextIndex::tally` cleanly for both variants (either via a tiny `GramColumn<'a>` enum or `visit_stats` reporting `(Gram, members, payload_bytes)`).

---

## 6. Exhaustive tests (`flat.test.rs` + existing test suites)

Create `crates/core/src/storage/flat.test.rs` and update `storage.test.rs`, `bigram.test.rs`, `files.test.rs`:

1. **Key encoding & comparator parity:** Test all 8 `ScalarKey` variants (`Null`, `Bool`, negative/zero/positive/huge-exponent/fractional `NumberKey`, empty & Unicode `String`, `EmptyArray`, `NonEmptyArray`, `EmptyObject`, `NonEmptyObject`) — verify `cmp_encoded`, `cmp_encoded_to_key`, and `decode_key` match `ScalarKey::cmp` for every pair!
2. **`Slots` encoding round-trip:** `One(0)`, `One(65535)`, `Sparse` (2, 10, 50 slots with small & large gaps), `Dense` (contiguous 0..4096, alternating bits, 65,536 slots) — verify exact round-trip and deduplication when duplicate `(key, slot)` pairs are pushed.
3. **`FlatFieldStore` vs `Memory` (`BTreeMap`) query parity:** Run the full matrix of `Eq`, `Lt`, `Le`, `Gt`, `Ge`, forward `Cursor::next`, reverse `Cursor::next_back`, mixed `next`/`next_back`, `InputOrder`/`Indexed` sorts, empty stores, and multivalued arrays (`language[*]`) comparing `FieldBackend::Flat` against `FieldBackend::BTree` — assert identical results and identical `IndexInventory` counts!
4. **`FtsBackend::Packed` vs `FtsBackend::BTree` parity:** Verify identical candidates, counts, and `tally` distinct-key/membership counts across Unicode folding, short needles, empty segments, and multi-segment collections.
5. **Byte-budget early sealing & custom `segment_records`:**
   - Test `segment_records = Some(64)`, `Some(4096)`, `Some(16384)`, `Some(65536)` and verify invalid values (`Some(0)`, `Some(100)`, `Some(65600)`) return `Err(Error::Storage(_))`.
   - Test `segment_bytes = Some(4096)` with large repeated strings so a single multi-record file triggers early byte-budget sealing — verify exact search counts, `record_id`, `metadata`, and `Staging::commit` row counts!
6. **Worker buffer reuse:** Assert `FlatFieldBuilder` retains `raw_keys` and `entries` capacity across consecutive sealed segments (zero growth after warmup on fixed-size records).

---

## 7. Validation and benchmarks

Run all workspace checks in `../obj-integration-persistent-incremental-index`:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test --workspace --doc --all-features --locked --offline
```

Verify every new/modified function is ≤ 70 lines.

**Release benchmarks to run and report (warm cache, 3+ runs median, recording hardware/OS/rustc/RSS):**
1. **`bench_musenalm_json` (148,486 records, 150 queries):** Compare all combinations:
   - `FieldBackend::BTree` + `FtsBackend::Packed` + `segment_records = 4096` (baseline)
   - `FieldBackend::Flat` + `FtsBackend::Packed` + `segment_records = 4096`
   - `FieldBackend::Flat` + `FtsBackend::BTree` + `segment_records = 4096` (FTS backend comparison!)
   - `FieldBackend::Flat` + `FtsBackend::Packed` + `segment_records = 16384`
   - `FieldBackend::Flat` + `FtsBackend::Packed` + `segment_records = 65536`
   Report build time, 150-query pass time, key indexed-field query timings (`Q044`–`Q060`, `Q134`–`Q136`), key FTS query timings (`Q001`–`Q029`), and peak RSS (`/usr/bin/time -f %M` on Linux or `/usr/bin/time -l` on macOS).
2. **`bench_file_ingestion`:** Confirm zero regression on packed & separate layouts.

---

## 8. Milestone 1 Check-In Gate (STOP HERE)

1. Move this task to `docs/ai/done/persistent-index-1-flat-storage.md`, append the `## Implementation report` with the full benchmark comparison table and function line-count check, commit, and push on `integration/persistent-incremental-index`.
2. **STOP and report to the user:**
   - Validation results, benchmark comparison (`Flat` vs `BTree` fields, `Packed` vs `BTree` FTS, and `4,096` vs `16,384` vs `65,536` segment sizes + RSS).
   - Recommend which default `segment_records` value to adopt going into Milestone 2.
   - **Wait for explicit user approval before starting Milestone 2 (`persistent-index-2-tombstones.md`).**

---

## Implementation report

- **Task ID:** `persistent-index-1-flat-storage`
- **Date:** 2026-11-30
- **Base `main` commit:** `9b44f8e3d1`
- **Integration branch:** `integration/persistent-incremental-index`
- **Integration worktree:** `../obj-integration-persistent-incremental-index` (retained for Milestones 2–5)
- **Contributing branches and implementation commits (all pushed prior to this report commit):**
  - `e7159ff603` — `Add FieldBackend, FtsBackend, segment sizing options, and NumberKey part helpers`
  - `task/persistent-index-1-flat-storage/flat-field` (`c351e2cc6c`, merged in `8f666b0835`) — `Implement FlatFieldStore, direct FlatFieldBuilder, and byte-budget segment sizing`
  - `task/persistent-index-1-flat-storage/fts-backend` (`9002b93e47`, merged in `eab8025a4c`) — `Add swappable Packed and BTree backends to BigramIndex`
  - `4d788001ad` — `Wire FtsBackend through SegmentBuilder and benchmark CLI`
  - `4530dcce99` — `Remove redundant clone on Copy BuildOptions in benchmark`
  - `daf9c50d31` — `Yield before final worker seal to avoid Tokio LIFO-slot serialization`

### Summary of changes

- **Public configuration (`crates/core/src/collection.rs`, `crates/core/src/lib.rs`, `crates/core/src/segmentation.rs`):**
  - Added `FieldBackend::{Flat, BTree}` (default `Flat`), `FtsBackend::{Packed, BTree}` (default `Packed`), `BuildOptions::{segment_records, segment_bytes, field_backend, fts_backend}`, and validation (`SEGMENT_RECORDS_MAX = 65_536`, `SEGMENT_BYTES_MAX = 8 MiB`).
  - Added `NumberKey::{parts, from_normalized_parts, cmp_parts}` in `crates/core/src/model/number.rs` for zero-allocation comparison of encoded numbers.
- **Direct flat field storage (`crates/core/src/storage/flat.rs`, `flat.test.rs`, `mod.rs`, `field.rs`, `build.rs`, `walk.rs`, `projection.rs`):**
  - Implemented tag-prefixed binary `ScalarKey` and `Slots` encodings (`One`, LEB128 `Sparse`, `Dense` bitset) with zero-allocation `cmp_encoded`, `cmp_encoded_to_key`, and `slots_contains`, zero `unsafe`, and `FlatBytes::Owned(Arc<[u8]>)` ready for Milestone 4 `mmap`.
  - Implemented `FlatFieldBuilder` (reusable per-worker `raw_keys` + `(start, end, slot)` staging buffers, sort/dedup/pack on seal without `BTreeMap`) and `FlatFieldStore` + `FlatCursor` (`DoubleEndedIterator`) integrated into concrete `Store::Flat` and `Cursor::Flat`.
  - Wired `segment_records` and `segment_bytes` early sealing into `ingestion/build.rs` and `ingestion/files/build.rs`, fixing `Staging::commit` to sum actual sealed part row counts and adding `Staging::clear` / `Batch::clear` rollback.
- **Swappable bigram FTS backend (`crates/core/src/storage/bigram.rs`, `bigram.test.rs`, `text.rs`):**
  - Converted `BigramIndex` into concrete enum `Packed { adjacent, skip_one } | BTree { adjacent, skip_one }` with `BigramBuilder::with_backend(FtsBackend)`, `Channel::finish_btree`, and `GramColumn<'a>`.
- **Benchmark CLI & Tokio EOF parallelism fix (`crates/loader-json/examples/bench_musenalm_json/main.rs`, `crates/core/src/ingestion/files/build.rs`):**
  - Added `--field-backend flat|btree`, `--fts-backend packed|btree`, `--segment-records N`, and `--segment-bytes N` flags to `bench_musenalm_json`.
  - Diagnosed and fixed a Tokio LIFO-slot serialization chain at worker EOF (`tokio::task::yield_now().await` before final `batch.publish(&p)`), which eliminated a ~265 ms build-time cliff on large segments (`segment_records >= 8192`).

### TigerStyle & code audit

- Audited all 24 added/modified `.rs` files under `crates/` since `9b44f8e3d1`:
  - **Function length:** Every new and modified function is **≤ 70 lines** (maximum in `flat.rs` is 45 lines; maximum in `bigram.rs` is 30 lines; `worker` in `ingestion/files/build.rs` is 62 lines).
  - **Unsafe usage:** **Zero `unsafe`** added anywhere.
  - **Assertions & comments:** Compile-time `const _: () = { ... };` layout/limit assertions present; ≥ 2 meaningful assertions per new function; all new structs/enums documented; tests placed in separate `.test.rs` files.

### Validation outcomes

All checks passed cleanly with 0 warnings and 0 failures:
- `cargo fmt --all --check` — **passed**
- `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings` — **passed**
- `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` — **passed**
- `cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings` — **passed**
- `cargo test --workspace --all-targets --all-features --locked --offline` — **passed** (`155` core + `6` loader-json tests)
- `cargo test --workspace --doc --all-features --locked --offline` — **passed** (`5` doc tests)
- `cargo test --workspace --all-targets --locked --offline` — **passed** (`155` core + `6` loader-json tests)
- `cargo test -p obj-core --no-default-features --locked --offline` — **passed** (`120` core + `3` doc tests)

### Benchmarks

- **Environment:** Fedora 44, Linux `7.3.3-200.fc44.x86_64`, Intel Core i9-13900K (24 cores / 32 threads), `rustc 1.100.0`, release profile, warm OS page cache.
- **Correctness:** Across all configurations in `bench_musenalm_json` (148,486 records, 150 queries), all 150 queries produced **100% identical `(total, emitted, page_size_ok, count_ok)`** to `main` (`9b44f8e3d1`), with `150/150` `page_size_ok == true`.

#### `bench_musenalm_json` (5-run medians; RSS via `/usr/bin/time -f %M`)

| Configuration | Build Total | After Discovery | Worker Insert CPU | 150-Query Pass | Indexed 20Q (`Q044`–`Q060`, `Q134`–`Q136`) | FTS 29Q (`Q001`–`Q029`) | Peak RSS |
|---|---:|---:|---:|---:|---:|---:|---:|
| `main` (`9b44f8e3d1`) | 340.0 ms | 103.6 ms | 660.7 ms | 1907.5 ms | 7.94 ms | 363.5 ms | 336.4 MiB |
| `btree / packed / 4096` | 370.2 ms | 107.6 ms | 673.3 ms | 1895.1 ms | 8.17 ms | 362.4 ms | 340.4 MiB |
| `flat / packed / 4096` | 362.3 ms | 110.8 ms | 591.0 ms | 1915.2 ms | 12.99 ms | 366.0 ms | 326.7 MiB |
| `flat / btree / 4096` | 369.9 ms | 116.5 ms | 600.7 ms | 1910.8 ms | 12.86 ms | 365.4 ms | 387.7 MiB |
| `flat / packed / 16384` | 365.2 ms | 115.6 ms | 596.8 ms | 1837.5 ms | 12.15 ms | 350.7 ms | 328.5 MiB |
| `flat / packed / 32768` | 363.7 ms | 114.7 ms | 595.1 ms | 1833.7 ms | 12.14 ms | 349.2 ms | 335.6 MiB |
| `flat / packed / 65536` | 368.6 ms | 114.0 ms | 597.2 ms | 1836.5 ms | 12.10 ms | 343.9 ms | 331.6 MiB |

#### `bench_file_ingestion` (vs `main` `9b44f8e3d1`)

Zero regression on both packed and separate layouts (identical build allocation counts: `12,457` packed-1w, `12,495` packed-4w, `29,139` separate-1w; matching build and query timings within normal run-to-run noise).

### Key findings & recommended `segment_records` default for Milestone 2

1. **`Flat` vs `BTree` field backend (at 4,096):** Direct flat construction reduces cumulative worker insert CPU by **12.2%** (`591.0 ms` vs `673.3 ms`) and saves **13.7 MiB** peak RSS (`326.7 MiB` vs `340.4 MiB`), while producing contiguous mmap-ready buffers. Indexed-field 20Q total is `12.99 ms` vs `8.17 ms` (+0.24 ms/query average from on-the-fly key/posting decode during scans).
2. **`Packed` vs `BTree` FTS backend (at 4,096):** `FtsBackend::Packed` matches `FtsBackend::BTree` on FTS query speed (`366.0 ms` vs `365.4 ms`) while saving **61.0 MiB** peak RSS (`326.7 MiB` vs `387.7 MiB`, -15.7%) and building faster (`362.3 ms` vs `369.9 ms`).
3. **Recommended default `segment_records` for Milestone 2:** **`16,384`** (currently still `4,096` via `RECORDS_PER_SEGMENT` until approved). `16,384` captures essentially the full query speedup (`1837.5 ms` vs `1915.2 ms`, -4.1%, within 4 ms of `32768`/`65536`), keeps build wall time flat (`365.2 ms`), keeps peak RSS lowest among large sizes (`328.5 MiB`), and preserves 4× finer compaction granularity than `65,536` once tombstones and incremental compaction arrive in Milestones 2–4.

### Worktree status

- Merged subordinate worktrees `../obj-task-persistent-index-1-flat-storage-flat-field` and `../obj-task-persistent-index-1-flat-storage-fts-backend` removed after verification.
- Integration worktree `../obj-integration-persistent-incremental-index` (`integration/persistent-incremental-index`) retained intact for Milestones 2–5.
