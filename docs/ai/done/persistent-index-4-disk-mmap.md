# Milestone 4: On-disk segment persistence and zero-copy `mmap` open

Persist sealed segments as immutable files (`seg_<id>.idx`) plus atomically replaced `tombstones.bin` and `manifest.bin`, back both `FlatFieldStore` and `Packed` FTS with zero-copy `Arc<Mmap>` slices (`FlatBytes::Mapped`), and expose `FileCollection::save` and `FileCollection::open_or_build`.

Read `docs/ai/README.md`, `docs/ai/goals/persistent-incremental-index.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md` before starting. Never write to `docs/human/`.

---

## 1. Branch, worktree, and TigerStyle rules

- **Reuse existing integration branch and worktree:** `integration/persistent-incremental-index` at `../obj-integration-persistent-incremental-index` (continuing directly on top of Milestone 3's pushed commit). Do **not** create a new `integration/` branch.
- **Prerequisite:** Milestone 3 (`persistent-index-3-delta-refresh.md`) must be completed and approved by the user first.
- **Mandatory TigerStyle rules:**
  - Hard **70-line limit per function** (signature through closing `}` after `cargo fmt`).
  - **≥ 2 meaningful assertions per function** plus compile-time assertions for format constants/sizes.
  - Comment every struct/enum and non-obvious invariant (`docs/human/coding_style.md`).
  - All tests in separate `.test.rs` files (`crates/core/src/ingestion/files/persist.test.rs`).
  - **Zero `unsafe` pointer casts** when reading binary files — always use `u16::from_le_bytes`, `u32::from_le_bytes`, `u64::from_le_bytes`, `i64::from_le_bytes`. The ONLY `unsafe` allowed is `memmap2::MmapOptions::new().map(&file)` on immutable `.idx` segment files written by `obj` itself (with an explicit safety comment!).
- **Stop after Milestone 4:** Commit and push `docs/ai/done/persistent-index-4-disk-mmap.md` with its implementation report, then **STOP and check in with the user** before starting Milestone 5.

---

## 2. Dual-backed `FlatBytes` for BOTH `FlatFieldStore` and `Packed` FTS

### 2.1 Extend `FlatBytes` (`crates/core/src/storage/flat.rs`)

```rust
/// Contiguous byte buffer backing an immutable sealed index section,
/// either heap-owned or zero-copy sliced from an immutable `mmap`ped segment file.
#[derive(Clone)]
pub(crate) enum FlatBytes {
    Owned(Arc<[u8]>),
    #[cfg(feature = "file-ingestion")]
    Mapped {
        map: Arc<memmap2::Mmap>,
        range: std::ops::Range<usize>,
    },
}

impl FlatBytes {
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            #[cfg(feature = "file-ingestion")]
            Self::Mapped { map, range } => &map[range.clone()],
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.as_slice().len()
    }
}
```

### 2.2 Dual-back `Packed` FTS (`crates/core/src/storage/packed.rs`)

Currently `Packed` stores `keys: Vec<u16>`, `ends: Vec<u32>`, `data: Vec<u8>`, `dense_bytes: usize`.
Refactor `Packed` to store ONE contiguous `FlatBytes` buffer (identical to `FlatFieldStore`!) once sealed:

- Keep a small `PackedBuilder` (with `keys: Vec<u16>`, `ends: Vec<u32>`, `data: Vec<u8>`, `dense_bytes: usize`) during `Channel::finish`, which packs `[keys_le_bytes (count * 2) | ends_le_bytes (count * 4) | data]` into `FlatBytes::Owned(buf.into())` and returns `Packed`:
  ```rust
  /// Immutable bigram channel backed by either owned memory or an `mmap`ped segment file.
  #[derive(Clone)]
  pub(super) struct Packed {
      bytes: FlatBytes,
      count: u32,
      ends_start: usize,
      data_start: usize,
      dense_bytes: usize,
  }
  ```
- **Safe zero-copy binary search on `keys`:**
  - `key_at(&self, index: usize) -> u16`: `u16::from_le_bytes(buf[index * 2..index * 2 + 2].try_into().unwrap())`
  - `end_at(&self, index: usize) -> u32`: `u32::from_le_bytes(buf[self.ends_start + index * 4..][..4].try_into().unwrap())`
  - Binary search `0..self.count as usize` comparing `self.key_at(mid).cmp(&key)` — **zero `unsafe`, zero deserialization!**
- Add `Packed::as_raw_bytes(&self) -> &[u8]` (literally `self.bytes.as_slice()`!) and `Packed::from_bytes(bytes: FlatBytes, count: u32, dense_bytes: usize) -> Result<Self, Error>` validating all bounds (`count * 2 + count * 4 <= bytes.len()`, last `end == data_len`, strictly increasing keys checked in debug or via header checksum).
- Similarly add `FlatFieldStore::as_raw_bytes(&self) -> &[u8]` and `FlatFieldStore::from_bytes(bytes: FlatBytes, count: u32, key_data_start: usize, posting_ends_start: usize, posting_data_start: usize) -> Result<Self, Error>` with strict bounds checks (never panic on a corrupt file — return `Err(Error::Storage(_))` so `open_or_build` cleanly rebuilds!).

---

## 3. Exact on-disk cache layout and wire format (`crates/core/src/ingestion/files/persist.rs`)

Create `crates/core/src/ingestion/files/persist.rs` (wired in `crates/core/src/ingestion/files/mod.rs`, tests in `persist.test.rs`).

### 3.1 Directory layout inside `cache_dir`

```text
<cache_dir>/
  manifest.bin        # Atomically replaced commit point (magic + version + schema hash + saved_at + file table + segment list)
  tombstones.bin      # Atomically replaced deletion masks + removed_files
  seg_00000001.idx    # Immutable sealed segment file (never modified after atomic rename)
  seg_00000002.idx    # Immutable sealed segment file
  ...
```

**Stable segment IDs (`segment_id: u64`):**
- Assign each `Segment` a monotonic `pub(super) disk_id: u64` (starting at `1`, tracked via `next_segment_id: u64` on `FileCatalog`).
- When `save(cache_dir)` runs after a delta `refresh()`:
  - Any `Segment` whose `seg_{disk_id:08}.idx` already exists on disk is **SKIPPED** (never rewritten!).
  - Only newly added delta segments are written to `seg_{disk_id:08}.idx.tmp` and atomically renamed to `seg_{disk_id:08}.idx`!
  - Write `tombstones.bin.tmp` → rename to `tombstones.bin`.
  - Write `manifest.bin.tmp` → rename to `manifest.bin` (**commit point — written LAST!**).
  - After `manifest.bin` is renamed, remove any orphaned `seg_*.idx` files in `cache_dir` whose ID is not in the live manifest (reclaiming disk space after `compact()`).

### 3.2 Exact binary formats (all little-endian, checksummed!)

Use a simple, zero-dependency 64-bit FNV-1a checksum (`fn checksum(bytes: &[u8]) -> u64`) covering the entire file body after the fixed header (magic + version + checksum).

#### A. Segment file: `seg_<disk_id:08>.idx`
Fixed header (32 bytes):
- `[0..8]`: magic `b"OBJSEG01"`
- `[8..12]`: format version `1u32`
- `[12..16]`: `record_count: u32`
- `[16..20]`: `field_count: u32`
- `[20..24]`: `flags: u32` (`bit 0`: `has_fts`)
- `[24..32]`: `checksum: u64` (FNV-1a over `[32..]`)

Body (starting at byte 32):
1. **Row catalog table** (`record_count` rows):
   - `row_id_bytes_len: u32` + `row_id_ends: [u32; record_count]` + `row_id_bytes: [u8; row_id_bytes_len]`
   - `row_locs`: `record_count` entries of `(file_id: u32, start: u64, end: u64)` (20 bytes each)
2. **Field index directory** (`field_count` entries, in `Settings.fields` order):
   - For each field:
     - `flags: u8` (`bit 0`: `scalar_order`, `bit 1`: `has_implicit_array`, `bit 2`: `has_terminal_array`)
     - `key_count: u32`
     - `key_data_rel: u32`, `posting_ends_rel: u32`, `posting_data_rel: u32`
     - `blob_offset: u64`, `blob_len: u64` (absolute byte range inside this `seg_*.idx` file!)
3. **FTS directory** (if `has_fts`):
   - For each of `adjacent` and `skip_one`:
     - `key_count: u32`, `dense_bytes: u32`, `blob_offset: u64`, `blob_len: u64`
4. **Raw zero-copy section blobs** (written verbatim from `FlatFieldStore::as_raw_bytes()` and `Packed::as_raw_bytes()`!):
   - When opening `seg_<id>.idx`, map the file ONCE with `Arc::new(unsafe { MmapOptions::new().map(&file)? })` and construct every `FlatFieldStore` and `Packed` by slicing `FlatBytes::Mapped { map: map.clone(), range: blob_offset..blob_offset + blob_len }`!
   - **Note:** If a collection was built with `FieldBackend::BTree` or `FtsBackend::BTree`, `save()` rejects or converts on write (spec: convert `BTree` field store / FTS to flat bytes when saving, or return `Err(Error::Storage("save requires flat/packed backends"))` — **cleanest choice:** convert `Memory(BTreeMap)` → `FlatFieldStore` and `BigramIndex::BTree` → `Packed` during `save()`, so `save()` works regardless of how the collection was built, while `open_or_build` always opens the flat `mmap`ped format!).

#### B. Tombstones file: `tombstones.bin`
Header (24 bytes):
- `[0..8]`: magic `b"OBJTMB01"`
- `[8..12]`: format version `1u32`
- `[12..16]`: `segment_count: u32`
- `[16..24]`: `checksum: u64` (FNV-1a over `[24..]`)

Body:
- `removed_file_count: u32` + `[u32; removed_file_count]` (removed `FileTable` IDs)
- For each of `segment_count` segments:
  - `encoded_len: u32` (`0` = empty `Slots`!) + encoded `Slots` bytes (reusing Milestone 1's `encode_slots` / `decode_slots`!)

#### C. Manifest file: `manifest.bin`
Header (48 bytes):
- `[0..8]`: magic `b"OBJMNF01"`
- `[8..12]`: format version `1u32`
- `[12..16]`: `flags: u32` (`bit 0`: `path_order`, `bit 1`: `auto_fts`)
- `[16..24]`: `schema_hash: u64` (deterministic hash over `Settings.fields` paths + `Settings.auto_fts` + `path_order`)
- `[24..32]`: `saved_at_secs: i64` + `[32..36]`: `saved_at_nanos: u32` (wall clock `SystemTime::now()` captured before saving — used by Milestone 5 for racy-edit protection!)
- `[36..40]`: `reserved: u32` (`0`)
- `[40..48]`: `checksum: u64` (FNV-1a over `[48..]`)

Body:
- `revision: u64`, `next_segment_id: u64`
- `segment_count: u32` + `[(disk_id: u64, record_count: u32); segment_count]`
- `file_count: u32`:
  - `path_bytes_len: u32` + `path_ends: [u32; file_count]` + `path_bytes: [u8]` (UTF-8 / OS-bytes via `OsStr` on Unix, UTF-8 on Windows; validate cleanly!)
  - For each file:
    - `status: u8` (`0` = not placed / removed, `1` = indexed, `2` = failed)
    - `has_version: u8` + `len: u64` + `mtime_secs: i64` + `mtime_nanos: u32` + `has_created: u8` + `created_secs: i64` + `created_nanos: u32`
    - If `status == 1`: `first: u64`, `count: u64`, `placement_rev: u64`, `has_range_order: u8` (+ `[u32; count]` if present)
- `failed_count: u32`:
  - Serialized `FailedFile` metadata (`path`, `version`, `kind`, `message`) — note: raw-text bigram index of failed files can be rebuilt cheaply from the handful of failed files on open or omitted if empty.

### 3.3 Checksum & corruption handling
- Every `open` step validates magic, version, checksum, `schema_hash`, and all slice offsets/lengths before constructing any `FlatFieldStore` or `Packed`.
- **On `manifest.bin` / `tombstones.bin`:** verify checksum before parsing.
- **On `seg_<id>.idx`:** verify header magic, version, and bounds (for fast ~1–5 ms `open`, validate header + directory bounds on open without faulting every data page into RAM; provide an opt-in `verify_checksums: bool` or `CacheOptions` flag so tests can verify full-file checksums and corrupt-file detection while default startup avoids touching every mapped page!).
  - **WAIT — THIS IS IMPORTANT:** If `open_or_build` hashed all 250 MiB of `seg_*.idx` files on every launch, startup would take ~80–150 ms instead of ~1–5 ms! Checking full checksums on the tiny `manifest.bin` + `tombstones.bin` (~few MB / 20 KB) + validating header & directory offsets on `seg_*.idx` keeps startup **< 5–10 ms**, while `CacheOptions { verify_segment_checksums: true }` lets tests and integrity tools verify every byte!

---

## 4. Exact public APIs (`crates/core/src/ingestion/files/persist.rs`, re-exported at `lib.rs`)

```rust
/// Result describing how [`FileCollection::open_or_build`] initialized the collection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OpenOutcome {
    /// Loaded directly from valid persisted segments in `cache_dir`.
    LoadedFromCache,
    /// Built fresh from source files and saved to `cache_dir`.
    Rebuilt(RebuildReason),
}

/// Why [`FileCollection::open_or_build`] rebuilt instead of reusing cached segments.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RebuildReason {
    MissingCache,
    IncompatibleVersion,
    SchemaChanged,
    CorruptCache,
}

/// Persistence options for [`FileCollection::open_or_build`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CacheOptions {
    /// Verify full FNV-1a checksums across all segment data blobs on open (slower, touches all pages).
    pub verify_segment_checksums: bool,
}
```

On `FileCollection<L>`:
```rust
    /// Persist any unsaved sealed segments, tombstones, and manifest into `cache_dir`.
    /// Existing immutable segment files are reused without rewriting.
    pub fn save(&self, cache_dir: impl AsRef<Path>) -> Result<(), Error>

    /// Open a persisted collection from `cache_dir` via zero-copy `mmap`, or build fresh and save
    /// if the cache is missing, incompatible, or corrupt.
    pub async fn open_or_build(
        loader: L,
        settings: Settings,
        options: BuildOptions,
        cache_dir: impl AsRef<Path>,
        cache_options: CacheOptions,
    ) -> Result<(Self, OpenOutcome), Error>

    /// Timestamp recorded when this collection was last saved (used by Milestone 5 racy-edit checks).
    pub fn saved_at(&self) -> Option<SystemTime>
```

---

## 5. Exhaustive tests (`crates/core/src/ingestion/files/persist.test.rs`)

Wire `#[cfg(test)] #[path = "persist.test.rs"] mod persist_tests;` in `crates/core/src/ingestion/files/mod.rs`:

1. **Full round-trip parity (`save` → `open_or_build`):**
   - Build a multi-segment collection with field indexes (all `ScalarKey` types: `Null`, `Bool`, `NumberKey`, `String`, arrays/objects), `auto_fts: true`, duplicate IDs, multi-record files, and tombstones (`remove_file` + `delete_handle`).
   - `save(cache_dir)`, then `open_or_build(...)` → assert `OpenOutcome::LoadedFromCache`.
   - Run the full query matrix (`Eq`, range `<`/`<=`/`>`/`>=`, FTS, unindexed scan, `InputOrder`/`Indexed`/`Computed` sorts, `FileDelivery::Locator` and `FileDelivery::Bytes`, `metadata(id)`, `record_id(path, range)`, `resolve(handle)`, `files()`) and assert **100% identical results** to the in-memory build!
2. **Incremental `refresh()` + `save()` reuses untouched segment files:**
   - Save base collection with 2 segments (`seg_00000001.idx`, `seg_00000002.idx`); record their `mtime` / inode.
   - Modify 1 source file, call `refresh()`, call `save(cache_dir)`.
   - Assert `seg_00000001.idx` and `seg_00000002.idx` were **not rewritten** (same inode & mtime), a new `seg_00000003.idx` appeared, and reopening via `open_or_build` sees the updated file!
3. **Orphan cleanup after `compact()` + `save()`:**
   - Compact dead segments, `save(cache_dir)`, assert unreferenced `seg_*.idx` files are deleted from `cache_dir`.
4. **Automatic fallback on every `RebuildReason`:**
   - Empty dir → `Rebuilt(MissingCache)`.
   - Mutate version field in `manifest.bin` → `Rebuilt(IncompatibleVersion)`.
   - Change `Settings.fields` or `auto_fts` → `Rebuilt(SchemaChanged)`.
   - Corrupt bytes in `manifest.bin`, `tombstones.bin`, or truncate `seg_00000001.idx` (and corrupt a payload byte with `verify_segment_checksums: true`) → `Rebuilt(CorruptCache)`.
   - Assert all four cleanly rebuild and overwrite with a valid cache so the NEXT `open_or_build` returns `LoadedFromCache`!
5. **Zero-copy `mmap` verification:**
   - Assert that `FlatFieldStore` and `Packed` opened from disk use `FlatBytes::Mapped` and return slices pointing inside the mapped file address range (not copied to heap `Vec`).

---

## 6. Validation and benchmarks

Run all workspace checks in `../obj-integration-persistent-incremental-index`:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test --workspace --doc --all-features --locked --offline
```

Verify every new/modified function is ≤ 70 lines.

**Release benchmarks on Musenalm (148,486 JSON files, warm & cold cache, 3+ runs median):**
1. **`save()` time and on-disk cache size** across the 7 Musenalm collections (report MB per collection and total segment file count).
2. **`open_or_build()` reopen time** (`LoadedFromCache` via `mmap` vs cold build time — expect **~1–10 ms** reopen vs 352 ms Linux / 1,350 ms macOS build!).
3. **Full 150-query `bench_musenalm_json` on `mmap`-loaded collections vs in-RAM collections:** compare total 150-query pass time, indexed-field queries, FTS queries, and process peak RSS (`/usr/bin/time -f %M` / `-l`)!
4. **Incremental `open_or_build` + `refresh()` (10 modified files) + `save()`** end-to-end time.

---

## 7. Milestone 4 Check-In Gate (STOP HERE)

1. Move this task to `docs/ai/done/persistent-index-4-disk-mmap.md`, append the `## Implementation report` with cache sizes, `open_or_build` startup times, `mmap` vs RAM 150-query comparison, RSS, and function line counts, commit, and push on `integration/persistent-incremental-index`.
2. **STOP and report to the user:**
   - Reopen latency (`open_or_build`), on-disk cache size, `mmap` vs RAM query performance, and RSS savings.
   - Confirm whether `open_or_build` + `refresh()` behaves as expected before moving to macOS `getattrlistbulk` optimization.
   - **Wait for explicit user approval before starting Milestone 5 (`persistent-index-5-macos-fast-refresh.md`).**

---

## Implementation report

### Metadata

- **Task ID:** `persistent-index-4-disk-mmap`
- **Completed:** 2026-11-30
- **Base commit (Milestone 3 tip):** `51b2a1578a`
- **Integration branch:** `integration/persistent-incremental-index`
- **Contributing commits (before this report commit):**
  - `5fd072cb5a` — `Implement on-disk segment persistence, atomic save, and zero-copy mmap open_or_build` (on `integration/persistent-incremental-index`)
  - `29f6dbd9a4` — `Add Milestone 4 persistence & mmap tests and fix rebuild segment overwrite` (subtask branch `task/persistent-index-4-disk-mmap/tests`, merged at `a889148013`)
  - `c3cf2728c1` — `Add persistence benchmark modes to bench_musenalm_json` (subtask branch `task/persistent-index-4-disk-mmap/bench`, merged at `58a81d408f`)
  - `fcec42918d` — `Optimize persistence path codec, pre-size Routes, and parallelize segment mmap open` (on `integration/persistent-incremental-index`)

### Summary of Changes

1. **Dual-backed zero-copy `FlatBytes`, `FlatFieldStore`, and `Packed` FTS (`crates/core/src/storage/`):**
   - Extended `FlatBytes` in `crates/core/src/storage/flat.rs` with `#[cfg(feature = "file-ingestion")] Mapped { map: Arc<memmap2::Mmap>, range: std::ops::Range<usize> }`, plus `FlatBytes::is_mapped()`.
   - Added `FlatFieldStore::{layout, from_bytes, from_memory_map, is_mapped}`, checked `try_decode_slots` (returns `Err(Error::Storage)` instead of panicking on malformed input), and `Store::as_flat_store` in `storage/flat.rs` and `storage/field.rs`.
   - Refactored `crates/core/src/storage/packed.rs` into `PackedBuilder` (for build time) and `FlatBytes`-backed `Packed` (single contiguous buffer `[keys_le | ends_le | data]` with zero-copy `from_le_bytes` binary search, `Packed::from_bytes`, `Packed::as_raw_bytes`, `Packed::dense_bytes`, `Packed::is_mapped`), and updated `storage/bigram.rs`, `storage/build.rs`, `storage/mod.rs`, and `storage/bigram.test.rs`.

2. **Stable segment disk IDs and persistence codecs (`crates/core/src/ingestion/files/`):**
   - Added monotonic `Segment::disk_id: u64`, `FileCatalog::{next_segment_id, saved_at}`, and identity-preserving `disk_id` assignment in `compact.rs` (preserves `disk_id` on clean base segments when `Row.loc.file` IDs are unchanged so `save()` skips rewriting untouched base segments; assigns fresh `disk_id` when file IDs shift).
   - Added `crates/core/src/ingestion/files/persist_codec.rs` with 64-bit FNV-1a checksum, deterministic `schema_hash`, bounds-checked `Cursor`, `SystemTime`/`FileVersion`/`FailedFile` binary codecs, zero-copy `path_as_bytes`, single-allocation `bytes_to_arc_path`, and atomic `write_atomic` (`.tmp` + rename).
   - Added `crates/core/src/ingestion/files/persist.rs` implementing:
     - Immutable `seg_<disk_id:08>.idx` files (32-byte header, row catalog table, field directory, optional FTS directory, verbatim raw `FlatFieldStore` and `Packed` blobs; automatic conversion when saving `FieldBackend::BTree` / `FtsBackend::BTree` collections).
     - Atomically replaced `tombstones.bin` (24-byte header, removed file IDs, per-segment encoded tombstone `Slots`) and commit-point `manifest.bin` (48-byte header with `schema_hash` and `saved_at`, revision, `next_segment_id`, segment list, file table including inline payloads, and `FailedFile` metadata).
     - Public APIs `FileCollection::{save, open_or_build, saved_at}`, `OpenOutcome`, `RebuildReason`, and `CacheOptions` re-exported from `crates/core/src/ingestion/files/mod.rs` and `crates/core/src/lib.rs`.
     - Parallel `open_segments_parallel` across up to 16 threads via `std::thread::scope` when opening more than 4 segment files, plus pre-sized `Routes::with_capacity` in `catalog.rs`.
     - Post-commit orphan cleanup deleting unreferenced `seg_*.idx` and stale `*.tmp` files.

3. **Bug caught and fixed during testing (`29f6dbd9a4`):**
   - `open_or_build` fallback rebuilds start fresh segment numbering at `disk_id = 1`; previously `save()` skipped writing `seg_00000001.idx` if a stale/corrupt/old-schema file with that ID already existed. Fixed via internal `write_cache(&self, dir, overwrite_segments: bool)` (`false` on incremental `save()`, `true` on `open_or_build` fallback rebuilds) and covered with regression test `fallback_same_field_count_schema_change_overwrites_segments`.

4. **Exhaustive persistence tests (`crates/core/src/ingestion/files/persist.test.rs`):**
   - Added 11 tests covering full round-trip query/delivery/metadata/route parity (all `ScalarKey` types, arrays/objects, FTS, duplicate IDs, multi-record files, tombstones), incremental `refresh()` + `save()` segment file reuse (verified via inode + mtime), orphan `.idx` cleanup after `compact()` + `save()`, all 4 `RebuildReason` fallback paths (missing, incompatible version, schema changed including same-field-count schema change, corrupt manifest/tombstones/truncated segment/payload byte with `verify_segment_checksums: true`), zero-copy `FlatBytes::Mapped` pointer-range verification, inline + `FailedFile` persistence, and BTree-backend save conversion.

5. **Musenalm persistence benchmarks (`crates/loader-json/examples/bench_musenalm_json/main.rs`):**
   - Added `--save-cache <dir>`, `--open-cache <dir>`, and `--persist-incremental-bench <dir>` benchmark modes.

### TigerStyle & `unsafe` Audit

- **Diff size:** 20 files changed, `+3944 / -58` lines across `51b2a1578a..fcec42918d`.
- **Function length:** **0 functions exceed the 70-line hard limit** across all 20 added/modified files (verified via automated AST/brace scanner after `cargo fmt`).
- **`unsafe` audit:** **Exactly 1 new `unsafe` block** in the entire milestone: `memmap2::MmapOptions::new().map(&file)` in `crates/core/src/ingestion/files/persist.rs:356` with an explicit safety comment documenting immutability of atomically renamed `seg_<id>.idx` files. Zero `unsafe` pointer casts anywhere in `flat.rs`, `packed.rs`, `persist_codec.rs`, `persist.rs`, or `persist.test.rs`.

### Validation Outcomes (on `fcec42918d`)

| Command | Result |
| --- | --- |
| `cargo fmt --all --check` | Passed |
| `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings` | Passed (0 warnings) |
| `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` | Passed (0 warnings) |
| `cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings` | Passed (0 warnings) |
| `cargo test --workspace --all-targets --all-features --locked --offline` | Passed (192 `obj-core` + 7 `obj-loader-json`) |
| `cargo test --workspace --doc --all-features --locked --offline` | Passed (5 doc tests) |
| `cargo test -p obj-core --no-default-features --locked --offline` | Passed (120 `obj-core` + 3 doc tests) |

### Musenalm Release Benchmarks (148,486 JSON files, Linux x86_64, i9-13900K, warm page cache)

Measured on release binary built from `fcec42918d` (`--save-cache`: 1 warmup + 3 measured runs; `--open-cache`, in-RAM baseline, and `--persist-incremental-bench`: 1 warmup + 5 measured runs; all values are medians).

#### 1. On-disk cache size & `save()` time (`--save-cache`, 3-run median)

| Collection | Records | Segment files | Cache size (MiB) | `save()` (ms) |
| --- | ---: | ---: | ---: | ---: |
| `agents` | 4,010 | 63 | 3.768 | 6.087 |
| `contents` | 133,948 | 70 | 64.946 | 92.238 |
| `entries` | 4,928 | 64 | 4.218 | 4.958 |
| `items` | 4,180 | 64 | 2.010 | 2.614 |
| `pages` | 8 | 2 | 0.008 | 0.037 |
| `places` | 210 | 5 | 0.071 | 0.126 |
| `series` | 1,202 | 20 | 0.946 | 1.136 |
| **Total (all 7)** | **148,486** | **288** | **76.056** (`79,750,790 B`) | **107.184** (build: `354.511 ms`) |

#### 2. `open_or_build()` (`mmap`) vs in-RAM full build + 150-query pass & peak RSS (5-run median)

| Metric | In-RAM build (5-run median) | `mmap` `--open-cache` (5-run median) | Delta |
| --- | ---: | ---: | ---: |
| Startup (`build_total_ms` vs `open_total_ms`) | `360.260 ms` | **`91.414 ms`** | **-74.6% (3.94× faster)** |
| 150-query pass (`query_pass_ms`) | `1906.906 ms` | `1916.755 ms` | +0.5% (parity) |
| Indexed 20-query subset (`indexed_20q_ms`) | `13.112 ms` | **`12.874 ms`** | -1.8% (parity) |
| FTS 29-query subset (`fts_29q_ms`) | `361.032 ms` | `380.546 ms` | +5.4% (first-touch minor page faults) |
| End-to-end total (`total_ms`) | `2273.870 ms` | **`2004.274 ms`** | **-11.9% (-269.6 ms)** |
| Process peak RSS (`/usr/bin/time -f %M`) | `351.602 MiB` | **`269.371 MiB`** | **-23.4% (-82.23 MiB)** |
| Correctness (`counts_matched` / `all_page_sizes_ok`) | `148/150`, `true` | `148/150`, `true` | Identical to `main` |

Per-collection `open_or_build()` breakdown (5-run median):
- `pages` (8 records): `0.035 ms`
- `places` (210 records): `0.224 ms`
- `series` (1,202 records): `0.782 ms`
- `items` (4,180 records): `2.544 ms`
- `agents` (4,010 records): `3.444 ms`
- `entries` (4,928 records): `3.753 ms`
- `contents` (133,948 records): `79.623 ms` (dominated by reconstructing the 133,948-entry in-memory `FileTable`, `Routes` `HashMap`s, and `Row` catalog from `manifest.bin` + 70 segment row tables; all field index and FTS blobs remain zero-copy `mmap`ped; optimization commit `fcec42918d` reduced total open from `120.4 ms` to `91.4 ms` and `contents` reopen from `~95 ms` to `62.2–79.6 ms`).

#### 3. Incremental `open_or_build` + 10-file update + `save()` + reopen (`--persist-incremental-bench` on `contents`, 5-run median)

| Step | Median latency | Details |
| --- | ---: | --- |
| `open_ms` | `81.095 ms` | 70 base segments opened via `mmap` |
| `update_10_ms` | **`1.071 ms`** | Exactly `10` source files opened (`update_10_opens = 10`) |
| `save_delta_ms` | `47.124 ms` | Writes only 1 new delta segment (`seg_00000071.idx`) + `tombstones.bin` + `manifest.bin`; skips all 70 base `.idx` files |
| `reopen_ms` | `62.215 ms` | Reopens 71 segments (`segments_before = 70` → `segments_after = 71`) |
| **Total end-to-end** | **`192.845 ms`** | All 4 phases combined |

### Worktree Status & Check-In Gate

- Subordinate Milestone 4 subtask worktrees (`../obj-task-persistent-index-4-disk-mmap-tests`, `../obj-task-persistent-index-4-disk-mmap-bench`) are merged and removed after pushing this report.
- Integration worktree `/home/simon/source/obj-integration-persistent-incremental-index` on `integration/persistent-incremental-index` is retained for Milestone 5 (`persistent-index-5-macos-fast-refresh.md`).
- **Stopped at Milestone 4 Check-In Gate** awaiting user approval before starting Milestone 5.
