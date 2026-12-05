# Task: Managed Concurrent Handles (`SharedFileCollection` / `SharedFileIndex`) & Post-`save()` `mmap` Remapping

- **Task ID:** `managed-concurrent-index-and-save-remap`
- **Target Integration Branch:** `integration/managed-concurrent-index-and-save-remap`
- **Target Integration Worktree:** `../obj-integration-managed-concurrent-index-and-save-remap`
- **Status:** Detailed implementation blueprint — ready for execution upon explicit user authorization
- **Affected Crates:** `obj-core`, `obj-loader-json` (plus minimal `mut` binding updates in tests/examples where `.save(...)` is called)
- **Format Change:** **None.** Zero changes to `MANIFEST_FORMAT_VERSION` (`13`), `SEG_FORMAT_VERSION` (`11`), `TOMB_FORMAT_VERSION` (`1`), `INDEX_FORMAT_VERSION` (`2`), or `JSON_LOADER_CONFIG_VERSION` (`6`).
- **New Dependencies:** **None.** (`tokio` already enables `features = ["rt-multi-thread", "sync", "macros"]` in `crates/core/Cargo.toml`.)

> **Strict instructions for the implementing agent:**
> - Read and follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md` before writing any code.
> - Work **only** in `../obj-integration-managed-concurrent-index-and-save-remap` on branch `integration/managed-concurrent-index-and-save-remap`. Never commit or push to `main`. Never write to `docs/human/`.
> - **Follow every step below in exact order.** Do not invent alternative type names, method names, signatures, module paths, or concurrency semantics. Every design decision has already been finalized.
> - Keep every function `<= 70` lines (after `cargo fmt`) and every line `<= 100` columns.
> - Add doc comments to every new struct, enum, and public method (`docs/human/coding_style.md`).
> - Include at least 2 meaningful assertions per non-trivial function (`docs/human/TIGER_STYLE.md`).
> - Put **all** tests in dedicated `.test.rs` files (`persist.test.rs`, `index_store.test.rs`, `shared.test.rs`, `crates/loader-json/src/index.test.rs`). Never put `#[test]` inside non-`.test.rs` source files.
> - Do **not** add any new `unsafe` blocks anywhere in this task (`open_collection_with_base` already contains the sole audited `mmap` path).
> - Run all shell validation commands chained with `&&` (or `set -euo pipefail`) so no failure is masked.

---

## 1. Problem & Goal

Two related gaps currently affect callers running `refresh()`, `compact()`, and `save()` in background tasks after opening a persisted cache:

1. **No internal serialization for concurrent modifications during maintenance:**
   - `FileCollection<L>` and `FileIndex<L>` are copy-on-write value snapshots (`&mut self` for mutations, `.clone()` to fork).
   - If a calling library opens a cache, clones it onto a background task to run `refresh()` / `compact()` / `save()`, and concurrently applies edits (e.g. `add_file`, `update_file`, `delete_by_id`, `remove_file`, `insert_collection`) on another thread/task, those edits either race with `save()`'s non-blocking OS cache lock or are silently lost when the refreshed clone is swapped back in.
2. **Heap delta/rebuilt segments remain on the heap after `save()`:**
   - `FileCollection::build_to_cache` and `FileIndexCacheBuilder::finish` persist segments to disk and immediately reopen them via zero-copy `mmap`, freeing heap memory.
   - By contrast, `FileCollection::save(&self, ...)` and `FileIndex::save(&self, ...)` currently leave newly created delta segments (from `refresh()` / `add_file()` / `add()`), rebuilt segments (from `compact()`), delta `FileTable` pages, and heap `Routes` resident in RAM even after sealing them to disk.

### Goal

1. **Part A — Automatic `mmap` remapping on `save(&mut self)`:**
   - Store `CacheOptions` on `FileCollection<L>` (defaulting to `CacheOptions::default()`, which has `use_mmap: true`).
   - Change `FileCollection::save` and `FileIndex::save` to take `&mut self`.
   - After atomically committing segments, tombstones, and manifests (`manifest.bin` / `index.bin`) — while still holding the exclusive `cache_writer` directory lock — reopen any collection whose `cache_options.use_mmap == true` via `open_collection_with_base(..., CacheOptions { verify_segment_checksums: false, use_mmap: true })` and swap the reopened collection into `self` (preserving `name`, `path_root`, `state`, and `cache_options`).
   - Collections opened with `CacheOptions { use_mmap: false, .. }` must **not** call `mmap`; instead they keep heap buffers and update `catalog.saved_at`.
   - `FileIndex::save` must commit all collections and `index.bin`, reopen all `use_mmap == true` collections into a temporary `Vec`, and swap them into `self.entries` only after all reopens succeed (no partial mutation on error).

2. **Part B — Separate managed concurrent handles (`SharedFileCollection<L>` and `SharedFileIndex<L>`):**
   - Keep `FileCollection<L>` and `FileIndex<L>` as pure immutable-style CoW snapshots with zero internal locking overhead.
   - Add two `Clone + Send + Sync + 'static` managed handles in `crates/core/src/ingestion/files/shared.rs`:
     - `SharedFileCollection<L>` + `FileCollectionWriteGuard<L>`
     - `SharedFileIndex<L: IndexLoader>` + `FileIndexWriteGuard<L>`
   - **Lock-free reads:** `snapshot(&self) -> Arc<FileCollection<L>>` / `Arc<FileIndex<L>>` is purely synchronous, holds a `std::sync::RwLock` only for an `Arc::clone` (nanoseconds), and **never** blocks behind `refresh()`, `compact()`, `save()`, or any other mutation.
   - **Serialized, awaitable modifications & maintenance:** Every modifying or maintenance method (`refresh`, `compact`, `save`, `apply_changes`, `add_file`, `update_file`, `add`, `add_record`, `delete_handle`, `delete_by_id`, `remove_file`, `build_collection`, `insert_collection`, `remove_collection`, `set_path_root`, `refresh_collection`, `refresh_all`, `compact_collection`, `compact_all`, and `write()`) is `async fn` and acquires an internal FIFO `Arc<tokio::sync::Mutex<()>>` write gate via `.lock_owned().await`.
     - While `refresh()`, `compact()`, `save()`, or a `write()` guard is running, any other modification **waits asynchronously** (yielding the Tokio worker so the rest of the program continues serving queries/UI/other tasks) until the active operation releases the gate, and then runs against the **newly published** snapshot so updates are never lost.
     - `save()` executes the blocking disk write + `mmap` remap inside `tokio::task::spawn_blocking` while moving the `OwnedMutexGuard<()>` into the blocking closure so even cancelling/dropping the `save()` future mid-flight keeps the write gate held until the disk write finishes (preventing overlapping `cache_writer` lock errors).
     - `write().await` returns an exclusive `FileCollectionWriteGuard<L>` / `FileIndexWriteGuard<L>` implementing `Deref`/`DerefMut` + `async fn save(&mut self, dir)` + `publish(&mut self)` + `commit(self)` so callers can run compound maintenance (e.g. `refresh` -> `compact` -> `save`) in one unbroken critical section, with automatic rollback on drop if an error occurs before `commit()`.
   - Add `SharedJsonCollection` and `SharedJsonIndex` type aliases in `obj-loader-json`.

---

## 2. Exact Step-by-Step Implementation Plan

### Step 1: Track `CacheOptions` on `FileCollection<L>`

1. **Edit `crates/core/src/ingestion/files/mod.rs`:**
   - Add `pub(super) cache_options: CacheOptions,` field to `pub struct FileCollection<L>` (right next to `pub(super) options: BuildOptions,`).
   - Update `impl<L> Clone for FileCollection<L>` to copy `cache_options: self.cache_options,`.

2. **Edit `crates/core/src/ingestion/files/live.rs`:**
   - In `Publisher::snapshot`, initialize `cache_options: CacheOptions::default(),` when constructing `FileCollection`.

3. **Edit `crates/core/src/ingestion/files/persist/mod.rs`:**
   - Add parameter `cache_options: CacheOptions,` to `assemble_opened_collection(...)` and store `cache_options,` on the returned `FileCollection`.
   - Pass `cache_options` from `open_collection_with_base(...)` into `assemble_opened_collection(...)`.
   - Add public getter on `impl<L: FileLoader> FileCollection<L>`:
     ```rust
     /// Cache opening and post-save remapping options for this collection.
     pub fn cache_options(&self) -> CacheOptions {
         self.cache_options
     }
     ```

---

### Step 2: Remap Heap Segments & Catalog to `mmap` on `FileCollection::save(&mut self)`

**Edit `crates/core/src/ingestion/files/persist/mod.rs`:**

1. **Extract `write_cache_files` from `save_with_base` (keeping every function `<= 70` lines):**
   ```rust
   impl<L: FileLoader> FileCollection<L> {
       fn write_cache_files(
           &self,
           cache_dir: &Path,
           base_dir: &Path,
           relative_to_source_dir: bool,
       ) -> Result<SystemTime, Error> {
           assert!(cache_dir.is_dir());
           let base_norm = normalize_absolute(base_dir)?;
           let existing_uid = read_existing_collection_uid(&cache_dir.join("manifest.bin"));
           let overwrite_segments = existing_uid != Some(self.catalog.collection_uid);
           let saved_at = SystemTime::now();
           let mut live_ids = HashSet::with_capacity(self.catalog.sources.chunks.len());
           let mut wrote_segment = false;
           for segment in &self.catalog.sources.chunks {
               assert!(segment.disk_id > 0);
               live_ids.insert(segment.disk_id);
               let path = segment_file_path(cache_dir, segment.disk_id);
               if overwrite_segments || !path.exists() {
                   let bytes = serialize_segment(segment)?;
                   write_atomic(&path, &bytes)?;
                   wrote_segment = true;
               }
           }
           if wrote_segment {
               sync_dir(cache_dir)?;
           }
           let tomb_bytes = serialize_tombstones(&self.catalog.tombstones)?;
           write_atomic(&cache_dir.join("tombstones.bin"), &tomb_bytes)?;
           let manifest_bytes = serialize_manifest(
               &self.settings.loader_version,
               ManifestSchema::new(
                   self.loader(),
                   &self.settings,
                   self.catalog.path_order,
                   self.options.index_failed_as_raw_text,
               ),
               &self.catalog,
               &self.failures,
               saved_at,
               &base_norm,
               relative_to_source_dir,
           )?;
           write_atomic(&cache_dir.join("manifest.bin"), &manifest_bytes)?;
           sync_dir(cache_dir)?;
           cleanup_orphaned_segments(cache_dir, &live_ids)?;
           assert!(cache_dir.join("manifest.bin").exists());
           Ok(saved_at)
       }

       pub(super) fn save_with_base(
           &self,
           cache_dir: &Path,
           base_dir: &Path,
           relative_to_source_dir: bool,
       ) -> Result<SystemTime, Error> {
           assert!(!cache_dir.as_os_str().is_empty());
           fs::create_dir_all(cache_dir)?;
           let _writer = super::persist_codec::cache_writer(cache_dir)?;
           self.write_cache_files(cache_dir, base_dir, relative_to_source_dir)
       }

       pub(super) fn reopen_saved(
           &self,
           cache_dir: &Path,
           base_dir: &Path,
           relative_to_source_dir: bool,
       ) -> Result<Self, Error> {
           assert!(self.cache_options.use_mmap);
           assert!(cache_dir.join("manifest.bin").is_file());
           let remap_options = CacheOptions {
               verify_segment_checksums: false,
               use_mmap: true,
           };
           let mut reopened = open_collection_with_base(
               self.loader.clone(),
               &self.settings,
               self.options,
               cache_dir,
               base_dir,
               relative_to_source_dir,
               remap_options,
           )
           .map_err(|e| Error::Storage(e.to_string()))?;
           reopened.name = self.name.clone();
           reopened.path_root = self.path_root.clone();
           reopened.state = self.state.clone();
           reopened.cache_options = self.cache_options;
           assert_eq!(reopened.catalog.collection_uid, self.catalog.collection_uid);
           assert_eq!(reopened.catalog.revision, self.catalog.revision);
           Ok(reopened)
       }

       /// Persist any unsaved sealed segments, tombstones, and manifest into `cache_dir` with full
       /// `fsync` durability. Creates `cache_dir` if absent; existing immutable segments for the
       /// same collection lineage are reused without rewriting.
       ///
       /// When `cache_options().use_mmap` is `true` (the default), replaces the live in-memory
       /// segments and catalog with zero-copy `mmap` views of the saved cache before releasing the
       /// cache directory lock, freeing heap delta and catalog memory.
       pub fn save(&mut self, cache_dir: impl AsRef<Path>) -> Result<(), Error> {
           let dir = cache_dir.as_ref();
           assert!(!dir.as_os_str().is_empty());
           fs::create_dir_all(dir)?;
           let _writer = super::persist_codec::cache_writer(dir)?;
           let saved_at = self.write_cache_files(dir, dir, false)?;
           if self.cache_options.use_mmap {
               let reopened = self.reopen_saved(dir, dir, false)?;
               *self = reopened;
           } else {
               Arc::make_mut(&mut self.catalog).saved_at = Some(saved_at);
           }
           assert!(dir.join("manifest.bin").exists());
           Ok(())
       }
   }
   ```

   **Important invariants to preserve:**
   - Do **not** drop `_writer` before `reopen_saved` finishes. Holding `_writer` prevents any concurrent process from unlinking or replacing segment files between `cleanup_orphaned_segments` and `mmap`.
   - `reopened.cache_options` MUST preserve `self.cache_options` (not `remap_options`), while `open_collection_with_base` uses `verify_segment_checksums: false` because the files were just written by this call.
   - `reopened.name`, `reopened.path_root`, and `reopened.state` MUST be copied from `self`.
   - If `write_cache_files` or `reopen_saved` returns `Err(...)`, `*self` is left completely untouched.

---

### Step 3: Remap Collections on `FileIndex::save(&mut self)`

**Edit `crates/core/src/ingestion/files/index_store.rs`:**

1. Change `pub fn save(&self, index_dir: impl AsRef<Path>) -> Result<(), Error>` to `pub fn save(&mut self, index_dir: impl AsRef<Path>) -> Result<(), Error>`.
2. Keep `save` and its remapping helper each `<= 70` lines:
   - **Phase 1 (Disk commit, holding `_writer` on `dir`):**
     - Same as today, except record `saved_times: Vec<(CollectionId, String, std::time::SystemTime)>` (or `(CollectionId, String)` + `saved_at` per collection) from `col.save_with_base(&col_dir, col.loader().source_dir(), true)?`.
     - `sync_dir(&collections_dir)?;`
     - Serialize and `write_atomic(&dir.join("index.bin"), &index_bytes)?;`
     - `sync_dir(dir)?;`
     - `cleanup_orphan_subdirs(&collections_dir, &live_subdirs)?;`
   - **Phase 2 (Remap helper `remap_saved_collections`, still holding `_writer` on `dir`):**
     ```rust
     fn remap_saved_collections(
         &mut self,
         collections_dir: &Path,
         saved: &[(CollectionId, String, std::time::SystemTime)],
     ) -> Result<(), Error> {
         assert_eq!(saved.len(), self.len());
         assert!(collections_dir.is_dir());
         let mut remapped = Vec::with_capacity(saved.len());
         let mut heap_saved_at = Vec::new();
         for (id, subdir, saved_at) in saved {
             let col = self.collection_by_id(*id).expect("live collection id");
             if col.cache_options().use_mmap {
                 let col_dir = collections_dir.join(subdir);
                 let reopened = col.reopen_saved(&col_dir, col.loader().source_dir(), true)?;
                 remapped.push((*id, reopened));
             } else {
                 heap_saved_at.push((*id, *saved_at));
             }
         }
         // Commit all in-memory swaps only after every collection reopened cleanly.
         for (id, reopened) in remapped {
             let entry = self.entries[id.0 as usize]
                 .as_mut()
                 .expect("live collection id");
             entry.collection = reopened;
         }
         for (id, saved_at) in heap_saved_at {
             let entry = self.entries[id.0 as usize]
                 .as_mut()
                 .expect("live collection id");
             Arc::make_mut(&mut entry.collection.catalog).saved_at = Some(saved_at);
         }
         Ok(())
     }
     ```
   - Call `self.remap_saved_collections(&collections_dir, &saved)?;` right after `cleanup_orphan_subdirs(&collections_dir, &live_subdirs)?;` and before `_writer` drops.
   - Note: `entry.has_relations` and `entry.name` stay intact on `CollectionEntry`. `self.root` is **not** changed unless already set (each collection's `path_root` is preserved by `reopen_saved`).

---

### Step 4: Update Existing `.save(...)` Call Sites for `&mut self`

Update bindings from `let x = ...` to `let mut x = ...` where existing tests or examples call `.save(...)` on an immutable binding. Check all 14 files in the workspace that call `.save(`:
- `crates/cli/src/runner.rs` (already `mut`, verify compiles)
- `crates/cli/src/tui/app.rs` (already `mut`, verify compiles)
- `crates/core/src/helpers/raw_text.test.rs`
- `crates/core/src/ingestion/files/delta.test.rs`
- `crates/core/src/ingestion/files/files.test.rs`
- `crates/core/src/ingestion/files/index_store.test.rs`
- `crates/core/src/ingestion/files/mapped_catalog.test.rs`
- `crates/core/src/ingestion/files/persist.test.rs`
- `crates/core/src/ingestion/files/tags.test.rs`
- `crates/core/src/query/relation.test.rs`
- `crates/loader-json/examples/bench_amazon_reviews.rs`
- `crates/loader-json/examples/bench_musenalm_json/main.rs`
- `crates/loader-json/src/index.test.rs`
- `crates/loader-json/src/loader.test.rs`

**Check carefully:** Do not alter the intent of any existing test. If any test saves a collection and then compares the pre-save heap snapshot to a reopened snapshot, clone before saving if needed (check `persist.test.rs` and `loader.test.rs` carefully when running `cargo test`).

---

### Step 5: Implement `SharedFileCollection<L>` and `SharedFileIndex<L>` (`crates/core/src/ingestion/files/shared.rs`)

Create `crates/core/src/ingestion/files/shared.rs` with these **exact** types, fields, traits, and methods. Every function must remain `<= 70` lines and every line `<= 100` columns.

#### 5.1 Internal Structs & Handle Definitions

```rust
//! Thread-safe single-writer handles over [`FileCollection`] and [`FileIndex`].
//!
//! Readers acquire an `Arc` snapshot in nanoseconds without waiting on maintenance or writes.
//! All mutations, `refresh()`, `compact()`, and `save()` operations serialize asynchronously
//! on an internal FIFO write gate so concurrent modifications wait cleanly and always apply
//! against the latest published snapshot.

use std::{
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use tokio::sync::{Mutex, OwnedMutexGuard};

use super::{
    CacheOptions, CompactPolicy, CompactSummary, FileCollection, FileIndex, FileLoader,
    FileMutation, IndexLoader, OpenError, RecordHandle, RefreshSummary,
};
use crate::{BuildOptions, CancelToken, Error, Record, Settings};

/// Shared snapshot slot and FIFO async write gate backing [`SharedFileCollection`].
struct SharedCollectionInner<L> {
    snapshot: RwLock<Arc<FileCollection<L>>>,
    write_gate: Arc<Mutex<()>>,
}

/// Thread-safe, cheaply cloneable single-writer handle over a [`FileCollection`].
///
/// Cloning shares the same live collection state across threads and tasks.
/// Reads via [`Self::snapshot`] are synchronous and lock-free with respect to maintenance.
/// All modifying and maintenance methods (`refresh`, `compact`, `save`, `apply_changes`,
/// `add_file`, `update_file`, `add`, `add_record`, `delete_handle`, `delete_by_id`,
/// `remove_file`, `set_path_root`, and `write`) await the internal write gate in FIFO order.
pub struct SharedFileCollection<L> {
    inner: Arc<SharedCollectionInner<L>>,
}

impl<L> Clone for SharedFileCollection<L> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<L> From<FileCollection<L>> for SharedFileCollection<L> {
    fn from(collection: FileCollection<L>) -> Self {
        Self::new(collection)
    }
}

/// Exclusive write session on a [`SharedFileCollection`].
///
/// While held, all other modifications, `refresh()`, `compact()`, and `save()` calls await
/// release in FIFO order while readers continue querying the last published snapshot.
/// Call [`Self::commit`] to publish changes and release the gate, or [`Self::publish`] to
/// expose intermediate state while keeping mutations halted. Dropping without calling
/// [`Self::commit`] discards unpublished changes and releases the gate.
pub struct FileCollectionWriteGuard<L> {
    inner: Arc<SharedCollectionInner<L>>,
    _gate: OwnedMutexGuard<()>,
    working: FileCollection<L>,
}

impl<L> Deref for FileCollectionWriteGuard<L> {
    type Target = FileCollection<L>;

    fn deref(&self) -> &Self::Target {
        &self.working
    }
}

impl<L> DerefMut for FileCollectionWriteGuard<L> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.working
    }
}
```

And the matching `FileIndex` handle and guard:

```rust
/// Shared snapshot slot and FIFO async write gate backing [`SharedFileIndex`].
struct SharedIndexInner<L: IndexLoader> {
    snapshot: RwLock<Arc<FileIndex<L>>>,
    write_gate: Arc<Mutex<()>>,
}

/// Thread-safe, cheaply cloneable single-writer handle over a multi-collection [`FileIndex`].
///
/// Cloning shares the same live index state across threads and tasks.
/// Reads via [`Self::snapshot`] are synchronous and never block behind maintenance or writes.
/// All collection mutations, `refresh_*`, `compact_*`, `save`, and `write` calls serialize in
/// FIFO order on the internal async write gate.
pub struct SharedFileIndex<L: IndexLoader> {
    inner: Arc<SharedIndexInner<L>>,
}

impl<L: IndexLoader> Clone for SharedFileIndex<L> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<L: IndexLoader> Default for SharedFileIndex<L> {
    fn default() -> Self {
        Self::new(FileIndex::new())
    }
}

impl<L: IndexLoader> From<FileIndex<L>> for SharedFileIndex<L> {
    fn from(index: FileIndex<L>) -> Self {
        Self::new(index)
    }
}

/// Exclusive write session on a [`SharedFileIndex`].
///
/// While held, all other modifications, refreshes, compactions, and saves wait in FIFO order
/// while readers continue querying the last published snapshot.
/// Call [`Self::commit`] to publish changes and release the gate, or [`Self::publish`] to
/// expose intermediate state while keeping mutations halted. Dropping without calling
/// [`Self::commit`] discards unpublished changes and releases the gate.
pub struct FileIndexWriteGuard<L: IndexLoader> {
    inner: Arc<SharedIndexInner<L>>,
    _gate: OwnedMutexGuard<()>,
    working: FileIndex<L>,
}

impl<L: IndexLoader> Deref for FileIndexWriteGuard<L> {
    type Target = FileIndex<L>;

    fn deref(&self) -> &Self::Target {
        &self.working
    }
}

impl<L: IndexLoader> DerefMut for FileIndexWriteGuard<L> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.working
    }
}
```

#### 5.2 Exact Methods on `SharedFileCollection<L>` and `FileCollectionWriteGuard<L>`

1. **On `impl<L> SharedFileCollection<L>`:**
   - `pub fn new(collection: FileCollection<L>) -> Self`
   - `pub fn snapshot(&self) -> Arc<FileCollection<L>>`:
     - `Arc::clone(&*self.inner.snapshot.read().unwrap())`
   - `pub fn is_busy(&self) -> bool`:
     - `self.inner.write_gate.try_lock().is_err()`

2. **On `impl<L> FileCollectionWriteGuard<L>`:**
   - `pub fn publish(&mut self)`:
     - `*self.inner.snapshot.write().unwrap() = Arc::new(self.working.clone());`
   - `pub fn commit(self)`:
     - `*self.inner.snapshot.write().unwrap() = Arc::new(self.working);`
     - (Note: `self._gate` drops after the snapshot swap completes.)

3. **On `impl<L: FileLoader> FileCollectionWriteGuard<L>`:**
   - `pub async fn save(&mut self, cache_dir: impl AsRef<Path>) -> Result<(), Error>`:
     - **MUST be cancel-safe:** clone `self.working` (O(1) `Arc` clone), move the clone + `PathBuf` into `tokio::task::spawn_blocking`, run `snapshot.save(&dir)?`, return `snapshot`, and assign `self.working = saved;`.
     - Do **not** `.take()` `self.working` out of an `Option` — cloning guarantees `self.working` always remains valid even if `tokio::select!` cancels `guard.save(&dir)`.

4. **On `impl<L: FileLoader> SharedFileCollection<L>`:**
   - `pub fn open(loader: L, settings: Settings, options: BuildOptions, cache_dir: impl AsRef<Path>, cache_options: CacheOptions) -> Result<Self, OpenError>`
   - `pub async fn build(loader: L, settings: Settings, options: BuildOptions) -> Result<Self, Error>`
   - `pub async fn build_to_cache(loader: L, settings: Settings, options: BuildOptions, cache_dir: impl AsRef<Path>, cache_options: CacheOptions, cancel: &CancelToken) -> Result<Self, Error>`
   - `pub async fn write(&self) -> FileCollectionWriteGuard<L>`:
     ```rust
     let gate = Arc::clone(&self.inner.write_gate).lock_owned().await;
     let working = (**self.inner.snapshot.read().unwrap()).clone();
     FileCollectionWriteGuard {
         inner: Arc::clone(&self.inner),
         _gate: gate,
         working,
     }
     ```
   - `pub async fn save(&self, cache_dir: impl AsRef<Path>) -> Result<(), Error>`:
     - **MUST move `gate: OwnedMutexGuard<()>` INTO `tokio::task::spawn_blocking`** so that even if the caller drops/cancels the `save()` future mid-flight, `write_gate` stays held until `working.save(&dir)` completes and releases the OS directory lock (`cache_writer`):
     ```rust
     pub async fn save(&self, cache_dir: impl AsRef<Path>) -> Result<(), Error> {
         let dir = cache_dir.as_ref().to_path_buf();
         assert!(!dir.as_os_str().is_empty());
         let gate = Arc::clone(&self.inner.write_gate).lock_owned().await;
         let inner = Arc::clone(&self.inner);
         tokio::task::spawn_blocking(move || {
             let _gate = gate;
             let mut working = (**inner.snapshot.read().unwrap()).clone();
             working.save(&dir)?;
             *inner.snapshot.write().unwrap() = Arc::new(working);
             Ok::<_, Error>(())
         })
         .await
         .map_err(|e| Error::Storage(e.to_string()))?
     }
     ```
   - `pub async fn refresh(&self) -> Result<RefreshSummary, Error>`:
     - `let mut guard = self.write().await; let summary = guard.refresh().await?; guard.commit(); Ok(summary)`
   - `pub async fn compact(&self, policy: CompactPolicy) -> Result<CompactSummary, Error>`:
     - `let mut guard = self.write().await; let summary = guard.compact(policy).await?; guard.commit(); Ok(summary)`
   - `pub async fn apply_changes(&self, mutation: FileMutation) -> Result<RefreshSummary, Error>`:
     - `let mut guard = self.write().await; let summary = guard.apply_changes(mutation).await?; guard.commit(); Ok(summary)`
   - `pub async fn add_file(&self, path: impl Into<PathBuf>) -> Result<RefreshSummary, Error>`:
     - `let mut guard = self.write().await; let summary = guard.add_file(path).await?; guard.commit(); Ok(summary)`
   - `pub async fn update_file(&self, path: impl Into<PathBuf>) -> Result<RefreshSummary, Error>`:
     - `let mut guard = self.write().await; let summary = guard.update_file(path).await?; guard.commit(); Ok(summary)`
   - `pub async fn add(&self, payload: impl Into<Vec<u8>>, id: impl Into<Arc<str>>) -> Result<Vec<RecordHandle>, Error>`:
     - `let mut guard = self.write().await; let handles = guard.add(payload, id).await?; guard.commit(); Ok(handles)`
   - `pub async fn add_record(&self, id: impl Into<Arc<str>>, payload: impl Into<Vec<u8>>, tags: &[&str], record: &(dyn Record + Sync)) -> Result<RecordHandle, Error>`:
     - Notice `record: &(dyn Record + Sync)` so the returned `Future` is `Send`!
     - `let mut guard = self.write().await; let handle = guard.add_record(id, payload, tags, record)?; guard.commit(); Ok(handle)`
   - `pub async fn delete_handle(&self, handle: RecordHandle) -> bool`:
     - `let mut guard = self.write().await; let deleted = guard.delete_handle(handle); if deleted { guard.commit(); } deleted`
   - `pub async fn delete_by_id(&self, id: &str) -> u64`:
     - `let mut guard = self.write().await; let deleted = guard.delete_by_id(id); if deleted > 0 { guard.commit(); } deleted`
   - `pub async fn remove_file(&self, path: impl AsRef<Path>) -> Option<u64>`:
     - `let mut guard = self.write().await; let deleted = guard.remove_file(path); if deleted.is_some() { guard.commit(); } deleted`
   - `pub async fn set_path_root(&self, root: impl AsRef<Path>)`:
     - `let mut guard = self.write().await; guard.set_path_root(root); guard.commit();`

5. **On `impl<L> FileCollection<L>` (in `shared.rs` or `mod.rs`):**
   - `pub fn into_shared(self) -> SharedFileCollection<L> { SharedFileCollection::new(self) }`

#### 5.3 Exact Methods on `SharedFileIndex<L>` and `FileIndexWriteGuard<L>`

1. **On `impl<L: IndexLoader> FileIndexWriteGuard<L>`:**
   - `pub fn publish(&mut self)`:
     - `*self.inner.snapshot.write().unwrap() = Arc::new(self.working.clone());`
   - `pub fn commit(self)`:
     - `*self.inner.snapshot.write().unwrap() = Arc::new(self.working);`
   - `pub async fn save(&mut self, index_dir: impl AsRef<Path>) -> Result<(), Error>`:
     - Same cancel-safe O(1)-clone + `spawn_blocking` pattern as `FileCollectionWriteGuard::save`:
     ```rust
     pub async fn save(&mut self, index_dir: impl AsRef<Path>) -> Result<(), Error> {
         let dir = index_dir.as_ref().to_path_buf();
         assert!(!dir.as_os_str().is_empty());
         let mut snapshot = self.working.clone();
         let saved = tokio::task::spawn_blocking(move || {
             snapshot.save(&dir)?;
             Ok::<_, Error>(snapshot)
         })
         .await
         .map_err(|e| Error::Storage(e.to_string()))??;
         self.working = saved;
         Ok(())
     }
     ```

2. **On `impl<L: IndexLoader> SharedFileIndex<L>`:**
   - `pub fn new(index: FileIndex<L>) -> Self`
   - `pub fn open(index_dir: impl AsRef<Path>, options: BuildOptions, cache_options: CacheOptions) -> Result<Self, OpenError>`
   - `pub fn open_with(index_dir: impl AsRef<Path>, options: BuildOptions, cache_options: CacheOptions, configure: impl FnMut(&str, L, &mut Settings) -> Result<L, Error>) -> Result<Self, OpenError>`
   - `pub fn snapshot(&self) -> Arc<FileIndex<L>>`
   - `pub fn is_busy(&self) -> bool`
   - `pub async fn write(&self) -> FileIndexWriteGuard<L>`
   - `pub async fn save(&self, index_dir: impl AsRef<Path>) -> Result<(), Error>`:
     - Same `OwnedMutexGuard<()>` moved into `tokio::task::spawn_blocking` pattern as `SharedFileCollection::save`.
   - `pub async fn refresh_collection(&self, name: &str) -> Result<RefreshSummary, Error>`:
     - Acquire `let mut guard = self.write().await;`.
     - Look up `let col = guard.collection_mut(name).ok_or(Error::InvalidPredicate("collection is not loaded"))?;`.
     - `let summary = col.refresh().await?;`
     - `guard.commit(); Ok(summary)`
   - `pub async fn refresh_all(&self) -> Result<Vec<(String, RefreshSummary)>, Error>`:
     - Acquire `let mut guard = self.write().await;`.
     - Collect sorted collection names: `let names: Vec<String> = guard.collections().map(|(n, _)| n.to_owned()).collect();`.
     - For each `name` in `names`: refresh `guard.collection_mut(&name).expect("listed collection exists").refresh().await?` and push `(name, summary)`.
     - Notice: if any collection errors, `?` drops `guard` without calling `commit()`, rolling back the entire batch atomically!
     - `guard.commit(); Ok(summaries)`
   - `pub async fn compact_collection(&self, name: &str, policy: CompactPolicy) -> Result<CompactSummary, Error>`:
     - Same pattern as `refresh_collection` (returns `Error::InvalidPredicate("collection is not loaded")` if absent).
   - `pub async fn compact_all(&self, policy: CompactPolicy) -> Result<Vec<(String, CompactSummary)>, Error>`:
     - Same atomic pattern as `refresh_all`.
   - `pub async fn build_collection(&self, name: impl Into<String>, loader: L, settings: Settings, options: BuildOptions) -> Result<(), Error>`:
     - `let mut guard = self.write().await; guard.build_collection(name, loader, settings, options).await?; guard.commit(); Ok(())`
   - `pub async fn insert_collection(&self, name: impl Into<String>, collection: FileCollection<L>) -> Option<FileCollection<L>>`:
     - `let mut guard = self.write().await; let prev = guard.insert_collection(name, collection); guard.commit(); prev`
   - `pub async fn remove_collection(&self, name: &str) -> Option<FileCollection<L>>`:
     - `let mut guard = self.write().await; let prev = guard.remove_collection(name); if prev.is_some() { guard.commit(); } prev`
   - `pub async fn set_path_root(&self, root: impl AsRef<Path>)`:
     - `let mut guard = self.write().await; guard.set_path_root(root); guard.commit();`

3. **On `impl<L: IndexLoader> FileIndex<L>`:**
   - `pub fn into_shared(self) -> SharedFileIndex<L> { SharedFileIndex::new(self) }`

---

### Step 6: Wire Re-Exports in `obj-core` and `obj-loader-json`

1. **`crates/core/src/ingestion/files/mod.rs`:**
   - Add `mod shared;`
   - Add `pub use shared::{FileCollectionWriteGuard, FileIndexWriteGuard, SharedFileCollection, SharedFileIndex};`
   - Add test module hook at the bottom:
     ```rust
     #[cfg(test)]
     #[path = "shared.test.rs"]
     mod shared_tests;
     ```

2. **`crates/core/src/lib.rs`:**
   - Inside `#[cfg(feature = "file-ingestion")] pub use ingestion::{ ... };`, add:
     `FileCollectionWriteGuard`, `FileIndexWriteGuard`, `SharedFileCollection`, `SharedFileIndex`.

3. **`crates/loader-json/src/index.rs` & `crates/loader-json/src/lib.rs`:**
   - In `crates/loader-json/src/index.rs`, right below `pub type JsonIndex = FileIndex<JsonLoader>;`, add:
     ```rust
     /// Thread-safe single-writer handle over a [`JsonIndex`].
     pub type SharedJsonIndex = obj_core::SharedFileIndex<JsonLoader>;

     /// Thread-safe single-writer handle over a JSON [`obj_core::FileCollection`].
     pub type SharedJsonCollection = obj_core::SharedFileCollection<JsonLoader>;
     ```
   - In `crates/loader-json/src/lib.rs`, update `pub use index::JsonIndex;` to:
     `pub use index::{JsonIndex, SharedJsonCollection, SharedJsonIndex};`

---

## 3. Mandatory Tests

All tests MUST live in dedicated `.test.rs` files. Add every test listed below:

### 3.1 Post-`save()` `mmap` Remapping Tests (`crates/core/src/ingestion/files/persist.test.rs` & `index_store.test.rs`)

1. **`save_remaps_built_and_delta_segments_to_mmap`** (`persist.test.rs`):
   - Build a `FileCollection` in memory (`FileCollection::build`). Assert `assert_all_segments_mapped(&col, false)` and `col.catalog.unchanged_base().is_none()`.
   - Call `col.save(&cache.0).unwrap()`.
   - Assert `assert_all_segments_mapped(&col, true)`, `col.catalog.unchanged_base().is_some()`, `col.catalog.routes.read().unwrap().ids_empty()`, `col.catalog.routes.read().unwrap().paths.is_empty()`, and `col.saved_at().is_some()`.
   - Record segment file timestamps for the base segments.
   - Modify one file on disk, add a new file on disk, and call `col.refresh().await.unwrap()`.
   - Assert the newly appended delta segment is initially heap-resident (`!last_seg_is_mapped`), while base segments remain mapped.
   - Call `col.save(&cache.0).unwrap()`.
   - Assert `assert_all_segments_mapped(&col, true)`, `col.catalog.unchanged_base().is_some()`, empty heap `routes`, unchanged base segment file stamps, and full query parity against a freshly `FileCollection::open(...)` instance.
2. **`save_remaps_compacted_segments_to_mmap`** (`persist.test.rs`):
   - Delete enough records to trigger compaction, run `col.compact(CompactPolicy::default()).await.unwrap()`, then `col.save(&cache.0).unwrap()`.
   - Assert `assert_all_segments_mapped(&col, true)`, `col.catalog.unchanged_base().is_some()`, empty heap `routes`, and query parity against a fresh `open()`.
3. **`save_preserves_name_path_root_and_state`** (`persist.test.rs`):
   - Set `.with_name("entries")` and `.with_path_root(&root)` on a `FileCollection`, call `col.save(&cache.0).unwrap()`, and assert `col.name() == Some("entries")`, `col.path_root` matches, and `col.state() == &BuildState::Complete`.
4. **`save_respects_use_mmap_false`** (`persist.test.rs`):
   - Open a saved cache with `CacheOptions { use_mmap: false, verify_segment_checksums: false }`.
   - Modify a file, run `col.refresh().await.unwrap()`, then `col.save(&cache.0).unwrap()`.
   - Assert `assert_all_segments_mapped(&col, false)` and `col.saved_at().is_some()`.
5. **`index_save_remaps_all_collections_to_mmap`** (`index_store.test.rs`):
   - Build a 2-collection `FileIndex`, call `index.save(&index_dir).unwrap()`, verify every collection has `all_segments_mapped == true`, `unchanged_base().is_some()`, empty heap `routes`, and preserved `name`/`path_root`.
   - Modify a file in one collection, run `index.collection_mut("a").unwrap().refresh().await.unwrap()`, call `index.save(&index_dir).unwrap()`, and assert all segments across all collections are `mmap`-backed again with full query parity.
6. **`index_save_error_leaves_index_unmodified`** (`index_store.test.rs`):
   - Hold an external `cache_writer` lock on `index_dir` (or on one collection subdir).
   - Call `index.save(&index_dir)` and assert `Err(...)`.
   - Assert the in-memory `FileIndex` revision, collection count, and query results are completely unchanged.

### 3.2 Concurrent Managed Handle Tests (`crates/core/src/ingestion/files/shared.test.rs`)

Use a deterministic gated test `FileLoader` backed by `Arc<tokio::sync::Notify>` (or `tokio::sync::Barrier`) — **never** rely on flaky `sleep()` timings for ordering assertions (only short `timeout` checks to verify a blocked task has *not* yet completed while the gate is held).

1. **`shared_handles_are_send_sync_clone_static`**:
   - Compile-time check asserting `SharedFileCollection<L>: Send + Sync + Clone + 'static`, `SharedFileIndex<L>: Send + Sync + Clone + 'static`, `FileCollectionWriteGuard<L>: Send + 'static`, `FileIndexWriteGuard<L>: Send + 'static`.
2. **`queries_run_lock_free_and_mutations_wait_during_refresh`**:
   - Pause `refresh()` mid-flight inside `discover_metadata()` using a gate (`entered_tx` + `release_notify`).
   - While `refresh()` is paused:
     - Assert `shared.is_busy()` is `true`.
     - Run a full query on `shared.snapshot()` and assert it completes immediately and sees the pre-refresh records.
     - Spawn `shared.delete_by_id("keep-or-delete")` and `shared.add_file(&added_path)` on separate tasks; verify neither finishes while the gate is held.
   - Release the gate -> await `refresh()` and both queued mutations.
   - Assert `shared.is_busy()` is `false` and the final `shared.snapshot()` reflects **all three**: the refreshed disk changes, the `delete_by_id`, AND the `add_file` (zero lost updates!).
3. **`mutations_wait_during_compact_and_apply_to_compacted_state`**:
   - Pause `compact()` mid-flight inside `records()` using the same deterministic gate.
   - Verify queries on `shared.snapshot()` succeed immediately while `compact()` is paused.
   - Queue `shared.delete_by_id(...)` and `shared.add(...)` while `compact()` is paused; verify they wait until `compact()` finishes and then apply cleanly on top of the compacted snapshot.
4. **`save_halts_mutations_and_remaps_live_snapshot_to_mmap`**:
   - Build a `SharedFileCollection` in memory (not yet mapped).
   - Run `shared.save(&cache.0).await.unwrap()`.
   - Assert the published `shared.snapshot()` has all segments `mmap`-backed (`is_mapped`), `unchanged_base().is_some()`, and empty heap `routes`.
   - Refresh with a new file -> run `shared.save(&cache.0)` concurrently with `shared.add_file(...)` -> verify both succeed with zero `"cannot lock cache"` errors and the final snapshot includes all files.
5. **`write_guard_compound_maintenance_publish_commit_and_rollback`**:
   - Acquire `let mut guard = shared.write().await;`.
   - Run `guard.refresh().await.unwrap()` and call `guard.publish()`.
   - Verify readers via `shared.snapshot()` immediately see the refreshed data **while** `shared.is_busy()` is still `true` and a spawned `shared.delete_by_id(...)` is still waiting!
   - Run `guard.compact(CompactPolicy::default()).await.unwrap()` and `guard.save(&cache.0).await.unwrap()`.
   - Call `guard.commit()` -> verify the waiting `delete_by_id` immediately completes, `is_busy()` returns `false`, and all changes are preserved.
   - In a second phase, acquire `let mut guard = shared.write().await;`, call `guard.delete_by_id(...)`, and `drop(guard)` without calling `commit()` -> verify the record is still live in `shared.snapshot()` and `is_busy()` is `false`.
6. **`cancelled_save_keeps_gate_until_disk_write_finishes`**:
   - Spawn `shared.save(&cache.0)` and immediately abort/drop the task handle after yielding so the blocking save is in flight; immediately run a second `shared.save(&cache.0).await`.
   - Assert the second `save()` waits for the first blocking save to finish and returns `Ok(())` (never fails with a cache lock error).
7. **`shared_file_index_serializes_refresh_all_compact_all_save_and_mutations`**:
   - Multi-collection `SharedFileIndex` with a gated loader on one collection:
     - Pause `refresh_all()`, verify `shared.snapshot().query_many(...)` runs lock-free during the pause, queue `insert_collection`, `compact_all`, and `save`, release gate, and assert all operations complete in order with zero lost updates and all collections `mmap`-backed after `save()`.
8. **`shared_file_index_refresh_all_rolls_back_atomically_on_error`**:
   - Configure collection `"a"` to have valid updates and collection `"b"`'s loader to return an error during `discover_metadata()`.
   - Call `shared.refresh_all().await` -> assert `Err(...)`.
   - Assert `shared.snapshot()` still has `"a"` at its **pre-refresh** state (atomic rollback) and `shared.is_busy() == false`.

### 3.3 `obj-loader-json` Integration Test (`crates/loader-json/src/index.test.rs`)

Add one end-to-end test `shared_json_index_background_refresh_compact_save_workflow`:
- Build and save a 2-collection `JsonIndex` (`entries`, `authors`), reopen via `SharedJsonIndex::open(...)`.
- Modify files on disk, spawn a background Tokio task running a compound `write().await` (`refresh` -> `compact` -> `save` -> `commit`) while the foreground runs `query_many` on `shared.snapshot()` and queues a `shared.insert_collection(...)` (or `delete_by_id` on `SharedJsonCollection`).
- Verify zero errors, zero lost updates, and exact query results before and after reopening from disk.

---

## 4. Validation & Completion Criteria

Run all commands in `../obj-integration-managed-concurrent-index-and-save-remap` and record results in the implementation report:

```bash
cargo fmt --all -- --check \
  && cargo clippy --workspace --all-targets --all-features -- -D warnings \
  && cargo test -p obj-core --no-default-features \
  && cargo test --workspace --all-features
```

### Benchmark Note
- `FileCollection::save` / `FileIndex::save` now includes an in-place `mmap` reopen (`open_segments_parallel` with `verify_segment_checksums: false`).
- Run a quick sanity check on `save` / `refresh` / `open` using the existing benchmark binary if dataset fixtures exist locally (e.g., `examples/musenalm`), or document in the implementation report why no query hot-path regression is introduced (queries still run directly on `Arc<FileCollection<L>>` / `Arc<FileIndex<L>>` with zero locks in the query path, and `open_segments_parallel` adds ~1-2 ms to `save()` while freeing heap segment RSS).

### Final Checklist Before Reporting Done
1. Every new or edited function is `<= 70` lines and every line is `<= 100` columns.
2. Zero new `unsafe` blocks and zero new external dependencies.
3. All tests pass across `--workspace --all-features` and `obj-core --no-default-features`.
4. Commit and immediately push on `integration/managed-concurrent-index-and-save-remap`.
5. Move this task document to `docs/ai/done/managed-concurrent-index-and-save-remap.md`, append the full `Implementation report`, commit, and push immediately.
6. Remove any temporary working copy in `docs/ai/current/` and leave `main` untouched.

## Blocker pending design decision

Task `managed-concurrent-index-and-save-remap` is implemented locally on its designated branch
and worktree. No commits have been pushed. The specified checks passed before adding the
regression below. The guard cancellation changes were authorized during implementation.

The Step 2 reuse rule accepts an existing segment from the same collection lineage by disk ID.
After a guard saves unpublished changes and drops, its successor can allocate that ID again.
The regression `saving_after_guard_rollback_preserves_the_next_writers_records` observes
`first, prior, second` after saving a published snapshot containing `first, later, second`.

Decision needed: authorize verifying segment content identity before reusing a matching disk ID,
or review another design. The existing segment format includes a content checksum. Checking
identity would allow the writer to replace a different segment atomically and retain unchanged
base segments. The existing rule demonstrably loses a subsequent writer's update. Resume on the
existing integration branch after the decision, and rerun the regression, suite and benchmark
before committing and pushing.

Approved: verify persisted segment identity with the existing header and file length. Resume on the existing integration branch and check rollback using two guards and a fresh reopen.

## Implementation report

Completed 2026-12-06 on `integration/managed-concurrent-index-and-save-remap` from
`77ef5eef3267e4126bf4a84dbc6280af94331c45`. Implementation commit
`76e789cdd25d0ec5c5a5df7a5d3f3d702a06d017` was pushed to origin. A single integration
worktree covered the task. Its path is `/home/simon/source/obj-integration-managed-concurrent-index-and-save-remap`.
It is retained for merge review. There were no subordinate worktrees.

### Implementation and approved corrections

- Mutable collection and index saves reopen persisted segments and the catalog under the cache
  writer lock. Heap-only collections retain owned storage and get the committed save timestamp.
  Index saves prepare every replacement before publishing any to memory.
- Managed collection and index handles serialize writers through a FIFO Tokio mutex. Snapshot
  readers hold the slot lock only to obtain an Arc. Publication drops the previous snapshot
  outside that lock. Both JSON aliases and core write guards are publicly exported.
- As approved, write guards share the owned write permit with their blocking save jobs. A
  per-guard save mutex also serializes retries after cancellation. Deterministic loader gates
  exercise retries, guard drop, guard commit, rollback, and reads during maintenance.
- The segment reuse blocker above is resolved. Opened segments carry the exact existing
  32-byte header and file length. Matches bypass serialization. Newly built or remapped
  segments start without an identity and compare their serialized header and length before
  reuse. Different contents at the same disk ID are replaced atomically. Cache formats,
  dependencies, and unsafe-block count are unchanged.
- The two-guard regression checks the exact live and reopened IDs after the first guard saves
  `prior` and drops and the second saves `later` and commits. Separate checks exercise
  equal-length files with different headers, matching headers with different lengths, unchanged
  base timestamps, and failure reopening the last collection of a mixed-backing index.

### Validation

The following chain passed in the integration worktree.

```sh
cargo fmt --all -- --check &&
cargo clippy --workspace --all-targets --all-features -- -D warnings &&
cargo test -p obj-core --no-default-features &&
cargo test --workspace --all-features
```

Core without default features passed 243 unit tests and 2 doctests. The all-feature workspace
passed 75 CLI, 476 core, and 74 JSON loader unit tests, plus 6 doctests. The staged diff passed
`git diff --cached --check`. Changed Rust functions and added Rust lines were checked against
the task's 70-line and 100-column limits.

### Musenalm performance

Linux x86_64, rustc 1.100.1, 16 available CPUs, default worker settings, release builds,
repository `target/` on btrfs. Both revisions used the existing `bench_musenalm_json` example.
The dataset contained seven collections and 148,486 records. The seed cache contained 41
segments. The build-to-cache query pass matched all 150 expected counts and page sizes.

```sh
cargo build --manifest-path ../obj/Cargo.toml --release -p obj-loader-json \
  --example bench_musenalm_json --target-dir target/base-build
cargo build --release -p obj-loader-json --example bench_musenalm_json
target/release/examples/bench_musenalm_json --build-to-cache target/approved-seed
```

For each incremental sample, copy the seed to a fresh sibling under `target/` using
`cp -a --reflink=auto`, then run each revision's binary with
`--persist-incremental-bench <copy>`. This preserved identical starting bytes and resolved source
paths. Five samples per revision alternated execution order. Values below are medians in ms.

| Operation | Base | Integration |
| --- | ---: | ---: |
| Open | 24.581 | 23.383 |
| Update ten files | 2.329 | 2.212 |
| Save delta | 224.892 | 237.574 |
| Reopen | 2.126 | 1.785 |
| Complete incremental operation | 253.986 | 265.030 |

All ten runs added and deleted ten records and appended one segment. Save includes checking
segment identities and remapping the live index. The incremental save median rose 12.682 ms
(5.6%). Individual save times ranged from 220.25 to 236.16 ms on base and 225.89 to 282.57 ms
on integration. The measurements combine serialization, filesystem durability and remapping.

Three runs per binary of `--refresh-bench` against each checkout's fixture measured no-op
refresh at 213.927/245.521 ms and compaction at 216.231/226.532 ms (base/integration).
Both revisions opened zero record files during no-op refresh and reclaimed ten tombstones
during compaction. To control for different checkout directories, three additional runs per
revision used `--m5-bench <copy>` with fresh sibling copies of the same seed. Median no-op
refresh was 243.552/248.034 ms, metadata-only refresh of 50 files was 180.957/175.578 ms,
and ten-file save was 233.095/229.556 ms. All six no-op refreshes saw 148,486 unchanged files.

The shared snapshot accessor clones one Arc. Writer-side value clones still use the existing
collection and index clone implementations, whose metadata copying can scale with snapshot
size. Segment identity comparison reads the stored header and length. Full payload checksum
verification remains controlled by the existing cache option. All requested checks passed.

### Review follow-up (`3104a93383`)

- Preserved `disk_identity` and `mmap`-backed `MappedRows` for clean reused segments in
  `append_clean_segments` (`compact.rs`) when file IDs are unchanged, keeping the O(1) header
  reuse fast path on post-compaction `save()`.
- Changed empty save paths in `FileCollection::save`, `FileIndex::save`, `SharedFileCollection`,
  `SharedFileIndex`, and write guards to return `Err(Error::Storage(_))` instead of panicking,
  documented Windows `use_mmap` re-save caveats and `SharedFileIndex::build_collection` locking,
  promoted cheap control-plane `debug_assert!`s to `assert!`, and fixed vertical spacing.
- Added multi-segment `compact() -> save()` identity/timestamp reuse coverage in `persist.test.rs`
  plus wrapper/error/empty-path tests in `shared.test.rs`.
- Re-validated: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo test -p obj-core --no-default-features` (243 unit + 2 doctests), and `cargo test --workspace --all-features` (75 CLI, 479 core, 74 JSON loader unit + 6 doctests) all passed.
