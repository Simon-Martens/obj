# Milestone 6: Multi-collection persistent index API, explicit `open`/`save`, and relative paths

Replace `open_or_build()` with explicit, caller-controlled `save(index_dir)` and `open(index_dir)` APIs supporting **multiple named collections inside one index directory**, storing collection source directories and file paths as **relative filepaths** for full relocatability, preserving inline (`add` / `add_record`) records losslessly, and ensuring full crash-safe `fsync` durability on `save()`.

Read `docs/ai/README.md`, `docs/ai/goals/persistent-incremental-index.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md` before starting. Never write to `docs/human/`.

---

## 1. Branch, worktree, and TigerStyle rules

- **Prerequisite:** Milestones 1–5 (`persistent-index-1` through `persistent-index-5`) must all be completed and approved first.
- **Reuse existing integration branch and worktree:** `integration/persistent-incremental-index` at `../obj-integration-persistent-incremental-index` (continuing directly on top of Milestone 5's pushed commit), unless the user directs a new branch after Milestone 5 merges.
- **Mandatory TigerStyle rules:**
  - Hard **70-line limit per function** (signature through closing `}` after `cargo fmt`).
  - **≥ 2 meaningful assertions per function** plus compile-time assertions for format constants/sizes.
  - Comment every struct/enum and non-obvious invariant (`docs/human/coding_style.md`).
  - All tests in separate `.test.rs` files (`crates/core/src/ingestion/files/index_store.test.rs` and `crates/loader-json/src/index.test.rs`).
  - **Zero new external crate dependencies** (compute relative paths with a small stdlib `Path` helper; zero `unsafe` pointer casts).
- **Stop after Milestone 6:** Commit and push `docs/ai/done/persistent-index-6-multi-collection-index-api.md` with its implementation report, then **STOP and check in with the user** for final merge review.

---

## 2. Explicit behavioral contract (NO magic automation)

1. **Remove `open_or_build()`:** Remove `FileCollection::open_or_build` and `OpenOutcome`. Opening an existing index and building a new index are two strictly separate caller choices:
   - **Way 1 — Build in memory, then `save(index_dir)`:**
     - Caller creates/populates an index (one or more named collections) and calls `save(index_dir)`.
     - `index_dir` (and any missing parent directories) is created automatically if it does not exist.
     - `save(index_dir)` writes only unsaved immutable `seg_<id>.idx` files plus `tombstones.bin`, `manifest.bin`, and `index.bin` atomically, cleans up orphaned segment files and removed collection subdirectories, and `fsync`s every new file (`sync_all`) plus batched directory syncs (`sync_dir` once after new segment renames, once after `manifest.bin`, and once after `index.bin`).
   - **Way 2 — Open an existing index from `index_dir`:**
     - Caller calls `open(index_dir, ...)` directly.
     - `open()` maps existing segments via zero-copy `mmap` and loads the collection list, saved `Settings`, loader config, relative source directories, file catalogs, inline records, and tombstones.
     - `open()` **never** auto-refreshes, **never** auto-compacts, and **never** silently rebuilds on error — missing, incompatible, schema-mismatched, or corrupt caches return an explicit typed `OpenError` so the caller decides whether to rebuild.
2. **No auto-refresh, no auto-compact:**
   - `refresh()` ONLY runs when explicitly invoked by the caller.
   - `compact(policy)` ONLY runs when explicitly invoked by the caller.
   - Mutations remain in memory until the caller explicitly calls `save(index_dir)`.

---

## 3. On-disk multi-collection directory layout & relative paths

```text
<index_dir>/
  index.bin                         # Top-level multi-collection manifest (atomically replaced commit point)
  collections/
    <collection_subdir>/            # Validated safe directory name (one per named collection)
      manifest.bin                  # Collection manifest (relative file paths + inline records + Settings)
      tombstones.bin                # Per-segment deletion masks + removed file handles
      seg_00000001.idx              # Immutable mmap-backed segment file
      seg_00000002.idx
      ...
```

### 3.1 Relative path storage & resolution (`crates/core/src/ingestion/files/relpath.rs`)

Create a small, zero-dependency, well-tested helper module `relpath.rs`:
- `pub(crate) fn normalize_lexical(path: &Path) -> PathBuf`:
  - Collapses `.` (`Component::CurDir`) and pops preceding `Component::Normal` segments on `..` (`Component::ParentDir`) without dereferencing symlinks. Needed because Rust's `std::path::absolute(...)` intentionally preserves `..` components.
- `pub(crate) fn compute_relative_path(from_dir: &Path, target: &Path) -> Result<PathBuf, Error>`:
  - Applies `normalize_lexical(&std::path::absolute(...)?)` to both paths.
  - Computes the shortest relative path from `from_dir` to `target` using `Component` prefix stripping + leading `..` segments (e.g., `from = /repo/cache/idx`, `target = /repo/data/entries` → `../../data/entries`).
  - On Windows, if paths sit on different drive prefixes where no relative path exists, returns an explicit `Error::Storage(...)`.
- `pub(crate) fn resolve_relative_path(base_dir: &Path, stored: &Path) -> PathBuf`:
  - Joins `base_dir.join(stored)` and applies `normalize_lexical` so resolved paths match `std::path::absolute(...)` consistently with `JsonLoader::new(dir)` and `record_id(path, range)`.

**How paths are persisted:**
1. **In top-level `index.bin`:**
   - For each named collection:
     - `name: String` (unique logical collection name, e.g. `"contents"`, `"entries"`)
     - `subdir: String` (safe, case-insensitively collision-free filesystem directory name under `collections/`: lowercase ASCII-safe names `[a-z0-9_-]+` map directly; names with uppercase/non-ASCII/special characters or case-insensitive collisions get a sanitized slug + deterministic FNV-1a hex suffix so `"Entries"` and `"entries"` never collide on macOS APFS or Windows NTFS)
     - `source_dir_rel: PathBuf` — the collection's source directory stored **relative to `<index_dir>`**!
     - `loader_meta: Vec<u8>` — opaque loader-owned metadata bytes (for `JsonLoader`: `recursive: bool`, `extensions: Vec<OsString>` — keeping `obj-core` filetype-agnostic).
     - `settings: Settings` (`fields: Vec<Path>`, `auto_fts: bool`) and `path_order: bool`, serialized directly so `open(index_dir)` reconstructs the full schema without requiring the caller to pass `Settings` again.
2. **In each collection's `manifest.bin`:**
   - Every disk-backed `Source::path` **and every `FailedFile::path`** is stored **relative to that collection's `source_dir`** (when saved via `FileIndex`) or **relative to `<cache_dir>`** (when saved standalone via `FileCollection::save`).
   - Record header flag `MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR` (`bit 2` in `manifest.bin` header `flags`) so the path base is self-describing and standalone `FileCollection::open` cannot silently mis-resolve a `FileIndex` collection subdir (and vice versa).
   - Store a unique per-collection `collection_uid: u64` on `FileCatalog` and in `manifest.bin` body (right after `next_segment_id`). When `save()` sees an existing `manifest.bin` on disk with a different `collection_uid` (e.g. after replacing a collection in `FileIndex` or saving a freshly rebuilt `FileCollection` over an older `cache_dir`), `save()` automatically sets `overwrite_segments = true` so stale `seg_00000001.idx` files from the prior collection are never silently reused!
   - On `open()`, each stored relative path (both `Source::path` and `FailedFile::path`) is resolved against the resolved base directory (`resolve_relative_path(&base_dir, &rel_path)`), so every `FileHit::path`, `FileCatalog::record_id`, `FileCollection::files`, `FileCollection::failures`, `FileDelivery::Bytes`, and `refresh()` comparison works identically even after moving the entire workspace directory.
   - Inline (file-less) sources added via `add(payload, id)` / `add_record(...)` continue to be stored with `FILE_STATUS_INLINE` + their raw `inline_bytes` and synthetic `<memory>/<id>` label — 100% lossless across `save` → `open`.

### 3.2 `index.bin` wire format (little-endian, checksummed)

Header (32 bytes):
- `[0..8]`: magic `b"OBJIDX01"`
- `[8..12]`: format version `1u32`
- `[12..16]`: `collection_count: u32`
- `[16..24]`: `revision: u64` (top-level index revision)
- `[24..32]`: `checksum: u64` (FNV-1a over `[32..]`)

Body (`[32..]`):
- For each of `collection_count` collections (sorted by `name`):
  - `name` (`u32` len + UTF-8 bytes)
  - `subdir` (`u32` len + UTF-8 bytes)
  - `source_dir_rel` (`u32` len + OS path bytes)
  - `flags: u8` (`bit 0`: `path_order`, `bit 1`: `auto_fts`)
  - `fields_count: u32` + serialized `Settings.fields` (`PathStep::Key` / `Index` / `Each`)
  - `loader_meta_len: u32` + `loader_meta` bytes

*(Bump `manifest.bin` format version from `2u32` (Milestone 5) to **`3u32`** when switching from absolute to relative paths and adding `collection_uid`, so legacy Milestone 4/5 caches cleanly report `OpenError::IncompatibleVersion`.)*

### 3.3 Full crash-safe `fsync` durability (`persist_codec.rs`)

- Update `write_atomic` to call `file.sync_all()?` before renaming `<file>.tmp` → `<file>` on **every** written file (new `seg_*.idx` files, `tombstones.bin`, `manifest.bin`, and `index.bin`).
- Batch `sync_dir(parent_dir)` (`File::open(parent_dir)?.sync_all()` on Unix; no-op on non-Unix) for crash safety without per-segment directory-fsync overhead:
  1. Write + `sync_all` + rename all new `seg_*.idx` files in a collection, then call `sync_dir(collection_dir)` **once**.
  2. Write + `sync_all` + rename `tombstones.bin` and `manifest.bin`, then call `sync_dir(collection_dir)` **once**.
  3. After all collections are saved and synced, write + `sync_all` + rename `index.bin`, then call `sync_dir(index_dir)` **once**.
  4. Only after the commit point is durable, remove orphaned `seg_*.idx` files and removed `collections/<old>` subdirs.

---

## 4. Exact public API changes

### 4.1 Explicit `OpenError` and `FileCollection::{open, save}` (`crates/core/src/ingestion/files/persist.rs`)

```rust
/// Why opening a persisted index or collection failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OpenError {
    MissingCache,
    IncompatibleVersion,
    SchemaChanged,
    CorruptCache(String),
    Io(String),
}
```
(Implement `Display` and `std::error::Error` for `OpenError`; remove `OpenOutcome`, `RebuildReason`, and `FileCollection::open_or_build`.)

On `FileCollection<L>`:
- `pub fn save(&self, cache_dir: impl AsRef<Path>) -> Result<(), Error>` — creates `cache_dir` if absent, writes unsaved segments + `tombstones.bin` + `manifest.bin` with relative paths and full `fsync` (overwriting segments if `collection_uid` changed).
- `pub fn open(loader: L, settings: Settings, options: BuildOptions, cache_dir: impl AsRef<Path>, cache_options: CacheOptions) -> Result<Self, OpenError>` — synchronous zero-copy `mmap` open resolving relative paths; returns `Err(OpenError::...)` without rebuilding if missing/incompatible/corrupt/path-base-mismatched.
- `pub fn settings(&self) -> &Settings` — exposes the collection's active indexed schema (useful after opening via `FileIndex::open`).

### 4.2 Multi-collection persistent index (`crates/core/src/ingestion/files/index_store.rs` & `crates/loader-json/src/index.rs`)

In `obj-core` (`crates/core/src/ingestion/files/index_store.rs`, re-exported as `FileIndex` and `IndexLoader` under `#[cfg(feature = "file-ingestion")]`):

```rust
/// Loader hook enabling a multi-collection [`FileIndex`] to persist and reconstruct
/// each collection's source directory (as a relative path) and loader settings.
pub trait IndexLoader: FileLoader + Sized {
    /// Source root directory for this loader (stored relative to `index_dir`).
    fn source_dir(&self) -> &Path;

    /// Serialize loader-specific configuration (e.g. `recursive`, `extensions`) into `out`.
    fn encode_config(&self, out: &mut Vec<u8>) -> Result<(), Error>;

    /// Reconstruct the loader from a resolved source directory and saved config bytes.
    fn decode_config(source_dir: PathBuf, config: &[u8]) -> Result<Self, Error>;
}
```

And the multi-collection container `FileIndex<L: IndexLoader>`:

```rust
/// Multi-collection persistent index holding named [`FileCollection`]s under one directory.
///
/// - Way 1: Create via `FileIndex::new()`, add collections (`build_collection` / `insert_collection`),
///   then call `save(index_dir)` (creates `index_dir` if absent).
/// - Way 2: Open an existing index via `FileIndex::open(index_dir, options, cache_options)` —
///   reconstructs every collection's loader and schema from stored relative paths and maps all
///   segments via `mmap` without auto-refreshing.
pub struct FileIndex<L: IndexLoader> {
    collections: BTreeMap<String, FileCollection<L>>,
    revision: u64,
}
```

Methods on `FileIndex<L>`:
- `pub fn new() -> Self`
- `pub fn open(index_dir: impl AsRef<Path>, options: BuildOptions, cache_options: CacheOptions) -> Result<Self, OpenError>`
- `pub fn save(&self, index_dir: impl AsRef<Path>) -> Result<(), Error>`
- `pub async fn build_collection(&mut self, name: impl Into<String>, loader: L, settings: Settings, options: BuildOptions) -> Result<&mut FileCollection<L>, Error>` (bumps `revision`)
- `pub fn insert_collection(&mut self, name: impl Into<String>, collection: FileCollection<L>) -> Option<FileCollection<L>>` (bumps `revision`)
- `pub fn remove_collection(&mut self, name: &str) -> Option<FileCollection<L>>` (bumps `revision` if present)
- `pub fn collection(&self, name: &str) -> Option<&FileCollection<L>>`
- `pub fn collection_mut(&mut self, name: &str) -> Option<&mut FileCollection<L>>`
- `pub fn collections(&self) -> impl Iterator<Item = (&str, &FileCollection<L>)>`
- `pub fn revision(&self) -> u64`
- `pub fn len(&self) -> usize` / `pub fn is_empty(&self) -> bool`

In `obj-loader-json` (`crates/loader-json/src/lib.rs` / `index.rs`):
- Implement `IndexLoader for JsonLoader` (`source_dir`, `encode_config`, `decode_config` for `recursive` + `extensions`).
- Export `pub type JsonIndex = obj_core::FileIndex<JsonLoader>;`.

---

## 5. Exhaustive tests (`index_store.test.rs` + `crates/loader-json/src/index.test.rs`)

1. **Way 1 (build + `save(path)` creating missing dir) and Way 2 (`open(path)`):**
   - Build a `JsonIndex` with 3 collections (`agents`, `entries`, `contents`) from sibling directories.
   - `save(index_dir)` where `index_dir` does not yet exist → creates `index_dir`, `index.bin`, and `collections/*`.
   - Reopen with **only** `JsonIndex::open(index_dir, BuildOptions::default(), CacheOptions::default())` (zero `Settings` or `source_dir`s passed by caller!) → verify all 3 collections open with `FlatBytes::Mapped`, identical schemas, identical query/FTS/sort/`FileDelivery::Bytes` results, and **zero disk opens on source JSON files during `open()`**.
2. **Full relocatability (relative paths):**
   - Build and save a multi-collection `JsonIndex` inside `<tmp>/workspace/my.index` indexing `<tmp>/workspace/data/a` and `<tmp>/workspace/data/b`.
   - **Move/rename the entire `<tmp>/workspace` directory** to `<tmp>/moved_workspace`.
   - Open `<tmp>/moved_workspace/my.index` via `JsonIndex::open(...)`:
     - Verify `files()`, `FileHit::path`, `FileDelivery::Bytes`, no-op `refresh()` (0 changes, 0 opens), and modifying a file inside `<tmp>/moved_workspace/data/a` + `refresh()` + `save()` all work seamlessly at the new location.
3. **Inline (file-less) record persistence inside multi-collection index:**
   - Add inline records via `add(payload, id)` and `add_record(...)` to a collection inside `JsonIndex`, `save(index_dir)`, reopen via `JsonIndex::open(index_dir, ...)` → assert exact query, FTS, `FileDelivery::Bytes` (with `delivery_files_opened == 0`), and `refresh()` preservation.
4. **No auto-refresh & no auto-compact:**
   - Modify a source file on disk, then call `JsonIndex::open(index_dir, ...)` → assert `open()` does NOT touch or refresh the modified file (returns cached state until caller explicitly calls `refresh()`).
5. **Explicit `OpenError` handling (no silent rebuild):**
   - Missing dir → `Err(OpenError::MissingCache)`.
   - Corrupt `index.bin`, `manifest.bin`, `tombstones.bin`, or `seg_*.idx` → `Err(OpenError::CorruptCache(_))`.
   - Mutated version field → `Err(OpenError::IncompatibleVersion)`.
   - Single-collection `FileCollection::open` with changed `Settings` → `Err(OpenError::SchemaChanged)`.
6. **Orphan collection subdir cleanup & collection replacement on `save()`:**
   - Remove a collection via `remove_collection("old")`, call `save(index_dir)` → assert its old subdirectory under `collections/` is removed from disk.
   - Replace an existing collection with a freshly built `FileCollection` (restarting at `disk_id = 1` with a new `collection_uid`), call `save(index_dir)`, reopen → assert the new records (NOT stale `seg_00000001.idx` bytes!) are loaded.
   - Verify case-insensitive collision safety (`"Entries"` and `"entries"` in the same `FileIndex` get distinct `collections/<subdir>/` paths and round-trip cleanly).
   - Verify `FailedFile` entries persist with relative paths and relocate cleanly when the workspace moves.
   - Verify standalone `FileCollection::open` rejects a `FileIndex` collection subdir whose `manifest.bin` has `PATHS_RELATIVE_TO_SOURCE_DIR` set (`Err(OpenError::CorruptCache(_))`).

---

## 6. Validation and benchmarks

Run all workspace checks in `../obj-integration-persistent-incremental-index`:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test --workspace --doc --all-features --locked --offline
```

Update `bench_musenalm_json`, `bench_amazon_reviews`, `persist.test.rs`, and `delta.test.rs` to use `JsonIndex` / `FileCollection::{save, open}` instead of `open_or_build`, and measure (3+ runs median):
1. Saving the entire 7-collection Musenalm `JsonIndex` into one `<index_dir>` (wall time + total disk size).
2. Opening the entire 7-collection Musenalm `JsonIndex` from `<index_dir>` (wall time + RSS, 0 source opens).
3. Full 150-query pass on the opened `JsonIndex` + relocated-path `open()` + no-op `refresh()` verification.

---

## 7. Milestone 6 Check-In Gate (STOP HERE)

1. Move this task to `docs/ai/done/persistent-index-6-multi-collection-index-api.md`, append the `## Implementation report` with validation outcomes, API summary, benchmarks, and function line counts, commit, and push on `integration/persistent-incremental-index`.
2. **STOP and report to the user** for final merge review.

---

## Implementation report

### Metadata

- **Task ID:** `persistent-index-6-multi-collection-index-api`
- **Completed:** 2026-12-01
- **Base commit (post-Milestone 5 + Amazon bench):** `a2eafa93ad`
- **Integration branch:** `integration/persistent-incremental-index`
- **Contributing commits (before this report commit):**
  - `135c2f65e0` — `Implement Milestone 6 core API: FileIndex, IndexLoader, JsonIndex, relative paths, and explicit open/save`
  - `8346f45c63` — `test(persistence): migrate FileCollection tests and add FileIndex/JsonIndex coverage` (subtask branch `task/persistent-index-6-multi-collection-index-api/tests`, merged at `a5f506d56f`)
  - `b6652ae845` — `Migrate loader-json benchmarks to JsonIndex and synchronous FileCollection::open` (subtask branch `task/persistent-index-6-multi-collection-index-api/bench`, merged at `63ad04cfd7`)

### Summary of Changes

1. **Relative path normalization & collision-free collection subdirs (`crates/core/src/ingestion/files/relpath.rs`):**
   - Implemented `normalize_lexical`, `normalize_absolute`, `compute_relative_from_normalized`, `compute_relative_path`, `resolve_relative_from_normalized`, `resolve_relative_path`, `safe_collection_subdir`, and `is_valid_subdir_component` (zero external dependencies, zero `unsafe`).
   - Explicit lexical `..` collapsing after `std::path::absolute` guarantees resolved paths match `JsonLoader::new` and `record_id()` across platforms.
   - `safe_collection_subdir` maps lowercase ASCII names directly while deterministically hashing uppercase/special/punctuation names so `"Entries"` and `"entries"` cannot collide on macOS APFS or Windows NTFS.

2. **Explicit synchronous `FileCollection::{open, save, settings}`, `OpenError`, `collection_uid`, and `fsync` durability (`persist.rs`, `persist_codec.rs`, `catalog.rs`, `live.rs`, `compact.rs`):**
   - Removed `FileCollection::open_or_build`, `OpenOutcome`, and `RebuildReason`; added typed `OpenError` (`MissingCache`, `IncompatibleVersion`, `SchemaChanged`, `CorruptCache(String)`, `Io(String)`) implementing `Display` and `std::error::Error`.
   - Bumped `manifest.bin` format version to **`3u32`**, storing relative paths for both `Source::path` and `FailedFile::path`, a self-describing `MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR` (`bit 2`) header flag, and a unique per-collection lineage `collection_uid: u64` (so replacing a collection or saving a fresh build over an existing dir atomically overwrites segments instead of reusing stale `seg_00000001.idx`).
   - Updated `write_atomic` to always call `file.sync_all()?` before atomic rename and added Unix `sync_dir` batched once after new segment renames, once after `manifest.bin`, and once after `index.bin`.
   - Added `FileCollection::settings(&self) -> &Settings`.

3. **Multi-collection `FileIndex` / `IndexLoader` & `JsonIndex` (`index_store.rs`, `crates/loader-json/src/index.rs`):**
   - Added `IndexLoader` trait (`source_dir`, `encode_config`, `decode_config`) and `FileIndex<L>` (`new`, synchronous `open`, `save`, `build_collection`, `insert_collection`, `remove_collection`, `collection`, `collection_mut`, `collections`, `revision`, `len`, `is_empty`) backed by checksummed `index.bin` (`OBJIDX01` v1) + `collections/<subdir>/` with post-commit orphan subdir cleanup.
   - Implemented `IndexLoader for JsonLoader` (persisting `recursive` and `extensions`) and exported `pub type JsonIndex = FileIndex<JsonLoader>;`.

4. **Tests & Benchmarks:**
   - Migrated `delta.test.rs` and `persist.test.rs` to synchronous `FileCollection::open` / `save` / `OpenError`.
   - Created `crates/core/src/ingestion/files/index_store.test.rs` (10 tests) and `crates/loader-json/src/index.test.rs` (4 tests) covering all 6 Milestone 6 test categories + all 8 review fixes.
   - Migrated `bench_musenalm_json` to `JsonIndex` (`save(index_dir)`, synchronous `JsonIndex::open(index_dir, ...)`, plus `--relocate-check`) and `bench_amazon_reviews` to synchronous `FileCollection::open`.

### TigerStyle & `unsafe` Audit

- **Milestone 6 diff:** 17 files changed, `+3,212 / -597` lines (`a2eafa93ad..63ad04cfd7`).
- **Function length (hard limit 70 lines):** **0 functions > 70 lines** across all 17 changed Rust files (max: `69` in `index_store.test.rs`, `67` in `persist.rs`, `66` in `bench_musenalm_json/main.rs`, `61` in `index_store.rs`, `47` in `loader-json/src/index.rs`, `32` in `relpath.rs`).
- **`unsafe` audit:** **0 new `unsafe` lines** added anywhere in Milestone 6.

### Validation Outcomes (Linux x86_64, `rustc 1.100.0`, commit `63ad04cfd7`)

| Command | Result |
| --- | --- |
| `cargo fmt --all --check` | Passed |
| `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings` | Passed (0 warnings) |
| `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` | Passed (0 warnings) |
| `cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings` | Passed (0 warnings) |
| `cargo test --workspace --all-targets --all-features --locked --offline` | Passed (205 `obj-core` + 18 `obj-loader-json` = **223 tests**) |
| `cargo test --workspace --doc --all-features --locked --offline` | Passed (5 doc tests) |
| `cargo test -p obj-core --no-default-features --locked --offline` | Passed (120 `obj-core` + 3 doc tests) |

### Musenalm `JsonIndex` & 1M Amazon Reviews Release Benchmarks (Linux x86_64, i9-13900K, warm page cache)

Measured on release binaries built from `63ad04cfd7` (Musenalm: `--save-cache` 1 warmup + 3 runs, `--open-cache` 1 warmup + 5 runs with RSS, `--m5-bench` 1 warmup + 3 runs, `--relocate-check` 3 runs; all medians).

#### 1. Musenalm 7-Collection `JsonIndex` (148,486 JSON files)

| Metric | Milestone 5 (`open_or_build`, abs paths) | Milestone 6 (`JsonIndex`, rel paths + `fsync`) | Delta |
| --- | ---: | ---: | ---: |
| Total on-disk cache size (`288` segments + `index.bin` `4.2 KiB`) | `77.41 MiB` | **`60.22 MiB`** (`63,145,464 B`) | **-22.2% (-17.2 MiB)** |
| Initial `save()` (`sync_all` per file + batched `sync_dir`) | `107.24 ms` *(no seg sync)* | `194.00 ms` *(full `fsync`)* | +86.8 ms for full crash durability |
| Synchronous `JsonIndex::open()` (all 7 collections, 0 `Settings`) | `98.76 ms` | **`80.22 ms`** | **-18.8% (4.54× faster than `363.9 ms` build)** |
| Full 150-query pass on opened `JsonIndex` | `1901.62 ms` | **`1882.84 ms`** | Parity (`148/150` counts, `150/150` pages) |
| Process peak RSS (`--open-cache`) | `273.67 MiB` | **`272.30 MiB`** | -23.5% vs RAM build (`356.2 MiB`) |
| No-op `refresh()` after `JsonIndex::open()` (148,486 files) | `144.93 ms` | **`121.68 ms`** | `148,486` unchanged, `0` opens |
| `touch` 50 unchanged `contents` files + `refresh()` | `116.25 ms` | **`101.24 ms`** | `50` metadata-only, `0` tombstones, `0` delta segs |
| Edit 10 `contents` files + `JsonIndex::save()` | `1.24 ms` + `51.71 ms` | **`1.17 ms` + `59.37 ms`** | Full `fsync` delta commit |
| Workspace relocation (`--relocate-check`, 10,140 files, 3 cols) | — | **`6.73 ms` open + `8.49 ms` refresh** | `10,140/10,140` paths relocated, `81/81` queries matched |

#### 2. Amazon Reviews 2023 (1,000,000 JSON files, `rating` + `helpful_vote` + `auto_fts`)

| Metric | Milestone 5 (abs paths) | Milestone 6 (rel paths + `fsync`) | Delta |
| --- | ---: | ---: | ---: |
| Cache size (`288` segments) | `444.28 MiB` | **`382.30 MiB`** | **-14.0% (-62.0 MiB)** |
| Peak RSS on `open` + queries | `748.78 MiB` | **`670.55 MiB`** | **-10.4% (-78.2 MiB)** |
| Initial `save()` (`sync_all` + batched `sync_dir`) | `628.19 ms` | `1,294.29 ms` | Full crash-safe `fsync` |
| Synchronous `open()` + 6 queries | `628.9 ms` + `128.2 ms` | `815.6 ms` + `135.6 ms` | Standalone cross-dir `../../..` normalization |

### Final Worktree Status & Check-In Gate

- Subordinate Milestone 6 subtask worktrees (`../obj-task-persistent-index-6-multi-collection-index-api-tests`, `../obj-task-persistent-index-6-multi-collection-index-api-bench`) are merged and removed after pushing this report.
- Integration worktree `/home/simon/source/obj-integration-persistent-incremental-index` on `integration/persistent-incremental-index` is clean and pushed.
- `main` (`9b44f8e3d1`) is untouched. **Stopped at the Milestone 6 Check-In Gate for final merge review.**
