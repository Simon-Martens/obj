# Milestone 3: In-memory delta / ADD segments, `refresh()`, and `compact()`

Add incremental file ingestion (`apply_changes`, `add_file`, `update_file`), portable metadata-diff `refresh()` (zero `File::open()` on unchanged files), and segment compaction (`compact()`) to `FileCollection` — all **in-memory** on top of Milestone 2's tombstones.

Read `docs/ai/README.md`, `docs/ai/goals/persistent-incremental-index.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md` before starting. Never write to `docs/human/`.

---

## 1. Branch, worktree, and TigerStyle rules

- **Reuse existing integration branch and worktree:** `integration/persistent-incremental-index` at `../obj-integration-persistent-incremental-index` (continuing directly on top of Milestone 2's pushed commit). Do **not** create a new `integration/` branch.
- **Prerequisite:** Milestone 2 (`persistent-index-2-tombstones.md`) must be completed and approved by the user first.
- **Mandatory TigerStyle rules:**
  - Hard **70-line limit per function** (signature through closing `}` after `cargo fmt`).
  - **≥ 2 meaningful assertions per function** plus compile-time assertions for constants.
  - Comment every struct/enum and non-obvious invariant (`docs/human/coding_style.md`).
  - All tests in separate `.test.rs` files (`crates/core/src/ingestion/files/delta.test.rs`).
- **Stop after Milestone 3:** Commit and push `docs/ai/done/persistent-index-3-delta-refresh.md` with its implementation report, then **STOP and check in with the user** before starting Milestone 4.

---

## 2. Exact public types and APIs

### 2.1 Discovery metadata hook on `FileLoader` (`crates/core/src/ingestion/files/mod.rs`)

Add a lightweight metadata struct and a default method on `FileLoader` (so existing custom loaders keep compiling with zero changes, while Milestone 5 lets `JsonLoader` override it with `getattrlistbulk(2)` on macOS!):

```rust
/// File path and metadata collected without opening the file's contents.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredFile {
    pub path: PathBuf,
    pub version: FileVersion,
}
```

Add to `pub trait FileLoader`:

```rust
    /// Discover source files with their current `(len, modified, created)` metadata
    /// without reading file contents. Defaults to calling `discover` + `std::fs::metadata`.
    fn discover_metadata(
        &self,
    ) -> impl Future<Output = Result<Vec<DiscoveredFile>, Error>> + Send {
        default_discover_metadata(self)
    }
```

Implement `default_discover_metadata`:
1. Call `self.discover(Discovery { tx, workers })` collecting all `PathBuf`s.
2. On `tokio::task::spawn_blocking`, call `std::fs::metadata(&path)` for each path to populate `FileVersion { len, modified, created: meta.created().ok() }` (skipping files that vanished with `ErrorKind::NotFound` during the race).
3. Return `Vec<DiscoveredFile>`.

### 2.2 Delta change request and summary (`crates/core/src/ingestion/files/delta.rs`)

Create `crates/core/src/ingestion/files/delta.rs` (re-export public types from `ingestion/files/mod.rs` and `lib.rs` under `#[cfg(feature = "file-ingestion")]`):

```rust
/// Explicit file-level mutations to apply atomically to a `FileCollection`.
#[derive(Clone, Debug, Default)]
pub struct FileMutation {
    pub added: Vec<PathBuf>,
    pub updated: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
}

/// Counts and wall timings from an incremental mutation or `refresh()` call.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RefreshSummary {
    pub files_added: u64,
    pub files_updated: u64,
    pub files_removed: u64,
    pub files_unchanged: u64,
    pub files_failed: u64,
    pub records_added: u64,
    pub records_deleted: u64,
    pub segments_added: u32,
    pub elapsed_ns: u128,
}

/// Thresholds controlling when `compact()` rewrites segments.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompactPolicy {
    /// Rewrite any segment whose deleted ratio `deleted / total` meets or exceeds this fraction (e.g. `0.20`).
    pub min_deleted_ratio: f64,
    /// Merge small trailing delta segments when more than this many segments have fewer than `segment_records / 2` live rows.
    pub max_small_segments: usize,
}

impl Default for CompactPolicy {
    fn default() -> Self {
        Self {
            min_deleted_ratio: 0.20,
            max_small_segments: 8,
        }
    }
}
```

### 2.3 Public methods on `FileCollection<L>`

First, store `settings: Settings` and `options: BuildOptions` on `FileCollection<L>` (populated in `Publisher::snapshot` in `live.rs`!) so `FileCollection` knows its schema, backend choices, and worker/segment limits during incremental updates and compaction.

Add these methods on `impl<L: FileLoader> FileCollection<L>`:

```rust
    /// Apply added, updated, and removed files atomically by tombstoning old slots
    /// and appending fresh sealed delta segment(s) for added/updated files.
    pub async fn apply_changes(
        &mut self,
        mutation: FileMutation,
    ) -> Result<RefreshSummary, Error>

    /// Convenience wrapper: add a single new file (or update it if already indexed).
    pub async fn add_file(&mut self, path: impl Into<PathBuf>) -> Result<RefreshSummary, Error>

    /// Convenience wrapper: re-ingest an existing file into a delta segment and tombstone its old slots.
    pub async fn update_file(&mut self, path: impl Into<PathBuf>) -> Result<RefreshSummary, Error>

    /// Walk the loader's sources via `discover_metadata`, diff `(len, modified)` against the catalog,
    /// and call `apply_changes` only for added, modified, or removed files.
    /// Never calls `File::open()` on unchanged files.
    pub async fn refresh(&mut self) -> Result<RefreshSummary, Error>

    /// Compact tombstoned or overly fragmented delta segments while keeping clean full base segments untouched.
    pub async fn compact(&mut self, policy: CompactPolicy) -> Result<CompactSummary, Error>
```

Define `CompactSummary`:
```rust
/// Work performed by [`FileCollection::compact`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CompactSummary {
    pub segments_before: u32,
    pub segments_after: u32,
    pub segments_reused: u32,
    pub segments_rebuilt: u32,
    pub tombstones_reclaimed: u64,
    pub elapsed_ns: u128,
}
```

---

## 3. Exact delta ingestion algorithm (`apply_changes`)

### 3.1 Rejecting unsafe mapped mutations
- If `self.catalog.sources.mapped` is `true` and any file in `mutation.updated` is being replaced on disk, remember `build_mapped` requires immutable files for the lifetime of active mappings! Still allow `apply_changes` only if `mapped == false`, OR return `Err(Error::Reader("incremental updates are not supported on build_mapped collections".into()))` when `self.catalog.sources.mapped` is `true`. Document this clearly!

### 3.2 Normalize and deduplicate `FileMutation`
- Deduplicate paths within `added`, `updated`, `removed`.
- If a path appears in `removed` AND `added`/`updated`, treat it as `updated` (if currently active) or `added` (if not currently active).
- If a path in `added` is already an active (non-removed) indexed file in `self.catalog`, move it to `updated` so callers never accidentally create duplicate active paths for the same file!
- If a path in `updated` is not currently active in `self.catalog`, move it to `added`.
- If a path in `removed` is not currently active in `self.catalog`, ignore it.
- If after normalization all three lists are empty, return `Ok(RefreshSummary { elapsed_ns, ..Default::default() })` immediately without bumping `revision`!

### 3.3 Snapshot-safe copy-on-write on `FileCatalog` and `Routes`

**CRITICAL GOTCHA — do NOT corrupt earlier snapshots!**
- `FileCatalog` holds `routes: Arc<RwLock<Routes>>` and `sources: Sources` (`files: FileTable`, `chunks`, `ranges`).
- Before mutating `self.catalog`:
  1. Call `let catalog = Arc::make_mut(&mut self.catalog);`.
  2. Clone `Routes` into a fresh `Arc<RwLock<Routes>>` if `Arc::strong_count(&catalog.routes) > 1` (or unconditionally create a detached `Routes` clone on `make_mut`) so any earlier `FileCollection` snapshot keeps its original `routes` untouched!
  3. Clear `catalog.bases = OnceLock::new();` so `FileOrder` recomputes lazily on next access with the new delta files included.
  4. **Check `FileTable::push` with shared pages:** Look at `catalog.rs:125-137`! Because `FileTable` stores `pages: Vec<Arc<[OnceLock<Source>]>>` and `FileTable::push` writes into the tail slot `self.pages[self.len / PAGE][self.len % PAGE]`, if an earlier snapshot cloned `FileTable` at `self.len = 5` and BOTH the earlier snapshot and the mutated collection tried to push at slot 5, the second `slot.set(source)` would **panic**!
     - **Required fix in `FileTable::push_detached` (or `FileTable::detach_tail`):** Before pushing new `Source`s onto a cloned `FileTable`, if the last page has `Arc::strong_count > 1` and `!self.len.is_multiple_of(Self::PAGE)`, copy the initialized prefix (`0..self.len % Self::PAGE`) of that last page into a fresh `Arc<[OnceLock<Source>]>` page (or simply start a new page? No — `get(i)` indexes `i / PAGE` and `i % PAGE`, so copying only the ≤ 255 initialized `Source` entries — or cloning the last page's `Source` metadata into a new page — keeps `i / PAGE` math intact!).
     - Even simpler: implement `Source::clone_snapshot(&self)` copying `path`, `version`, `opened`, `placed`, `failure` (with a fresh empty `Mutex<Weak<Mmap>>`) and clone ONLY the partial tail page (≤ 255 entries) when `Arc::strong_count(&last_page) > 1`! Add a dedicated unit test that snapshots `FileCollection`, calls `add_file` on BOTH the original and the clone, and asserts zero panics and complete isolation!

### 3.4 Ingest `added` + `updated` into fresh sealed delta segment(s)

Reuse the **exact existing ingestion worker logic** (`crates/core/src/ingestion/files/build.rs`):
1. Factor a small internal helper in `build.rs` (≤ 60 lines) that takes `loader: Arc<L>`, `settings: &Settings`, `options: BuildOptions`, `paths: Vec<PathBuf>` and runs `Input::read` + `parse` + `Batch` + `Staging` across `options.workers(paths.len()).max(1)` workers, returning:
   - `new_sources: Vec<(Source, Option<FileExtent>, Option<FailedFile>)>`
   - `new_segments: Vec<Arc<Segment>>` (already sealed with `FlatFieldStore` / `Packed` FTS!)
   - *(Note: `Location.file` inside each `Row` of `new_segments` must be assigned the final `FileTable` handle IDs starting at `base_file_id = catalog.sources.files.len()`!)*
2. **Atomic commit onto `self` (only after all workers succeed — if a fatal `Storage`/`Cancelled` error occurs, `self` is completely unchanged!):**
   - Tombstone all old slots for `removed` and `updated` files (and mark their old file IDs in `removed_files`, removing any old `FailedFile` entry for those paths).
   - Push each new `Source` into `catalog.sources.files` (with `placed.revision = new_revision`, `placed.first` offset by old `physical_len`).
   - Append each new `Arc<Segment>` to `catalog.sources.chunks`, call `segmentation::append(&mut catalog.sources.ranges, segment.indexes.count)?`, and call `catalog.tombstones.push_segment()`.
   - Index new paths (`routes.paths.insert(path, new_file_id)`) and new record IDs (`routes.index_id(&row.id, physical_row)`).
   - Append any new `FailedFile`s to `self.failures`.
   - Rebuild `self.segments = catalog.sources.ranges.clone();` and `self.indexes = SegmentIndexes::assemble(self.settings.clone(), catalog.sources.chunks.iter().map(|s| s.indexes.clone()).collect(), None);`.
   - Increment `catalog.revision += 1`.
   - Assert invariants:
     - `assert_eq!(self.segments.len(), catalog.sources.chunks.len());`
     - `assert_eq!(self.segments.len(), catalog.tombstones.segment_count());`

---

## 4. Exact `refresh()` diffing algorithm (zero `File::open()` on unchanged files)

In `FileCollection::refresh(&mut self)`:
1. Call `let discovered = self.loader.discover_metadata().await?;` (no `File::open()` on any file!).
2. Build a lookup of discovered paths: `HashMap<&Path, FileVersion>`.
3. Walk active files currently in `self` (both indexed files via `self.catalog` and `self.failures`):
   - **Present in `discovered`:**
     - Compare `(existing_version.len, existing_version.modified)` with `(disc.version.len, disc.version.modified)`:
       - Equal (and file is not failed, and not newer than `saved_at` once Milestone 4/5 adds `saved_at`) → `files_unchanged += 1` (do **not** open!).
       - Different → push `path` to `mutation.updated`.
   - **Missing from `discovered`:**
     - Push `path` to `mutation.removed`.
4. Any path in `discovered` that was NOT an active file in `self`:
   - Push `path` to `mutation.added`.
5. Call `let mut summary = self.apply_changes(mutation).await?;`
6. Set `summary.files_unchanged = unchanged;` and `summary.elapsed_ns = started.elapsed().as_nanos();`.
7. Return `Ok(summary)`.

---

## 5. Exact `compact()` algorithm (reuse clean base segments!)

**Key performance property:** Compacting 5 small delta segments after editing 20 files out of 148,486 MUST **NOT** reopen the 148,466 untouched files in clean base segments!

How `compact(&mut self, policy: CompactPolicy)` achieves this cleanly:
1. Classify every existing segment `s` in `0..self.segments.len()`:
   - `total = self.segments[s].count()`
   - `deleted = self.catalog.tombstones.segment(s).len() as u32`
   - `live = total - deleted`
   - A segment is **dirty** if:
     - `live == 0` (completely dead — simply drop it with zero I/O!), OR
     - `(deleted as f64 / total as f64) >= policy.min_deleted_ratio`, OR
     - it is one of the small segments (`live < segment_records / 2`) when total small segments `> policy.max_small_segments`.
   - Otherwise, the segment is **clean**!
   - **Edge case (multi-segment files):** If a file spans segments `[s, s+1]` and one of its segments is marked dirty, mark ALL segments touched by that file as dirty so no file is split across a reused segment and a rebuilt segment!
2. If zero segments are dirty, return `CompactSummary` with `segments_rebuilt = 0` immediately!
3. Otherwise:
   - **Clean segments (`segments_reused`):** Keep their `Arc<Segment>` (including their already-built `FlatFieldStore` and `Packed` FTS!) without opening a single source file! Remap only their `Location.file` indices if file IDs are compacted (or keep `FileTable` file IDs for clean files intact and compact only when all segments rebuild — keeping a clean file-ID mapping table is trivial: just keep `FileTable` entries for clean files in place, or clone `Segment` rows with remapped `Location.file` while reusing `segment.indexes.clone()` which has ZERO `Location.file` references!!).
     - **LOOK HOW CLEAN THAT IS:** `Segment.indexes` (`FlatFieldStore` + `Packed` FTS) only stores segment-local `slot: u32` (`0..count`) — it has **ZERO** references to global `file_id` or global `ordinal`! So reusing `segment.indexes.clone()` across compaction is 100% O(1) `Arc::clone`!!
   - **Dirty segments (`segments_rebuilt`):** Collect the live active file paths belonging to dirty segments (excluding `removed_files` and files whose every record was deleted via `delete_handle`/`delete_by_id`), re-ingest ONLY those paths via the delta ingestion pipeline into fresh packed segments (respecting any remaining partial-file `delete_handle` tombstones? Document clearly: `compact()` re-ingests live files from disk, so if a multi-record file had individual records tombstoned via `delete_handle`, re-tombstone those exact `(path, range)` rows after re-ingestion or mark those specific files as kept-with-tombstones — re-applying per-`(path, range)` tombstones on those few files is 10 lines and preserves 100% exact semantics!).
4. Reassemble `FileCatalog` with fresh `Tombstones::new(new_segments.len())` (with `tombstones_reclaimed` reported in `CompactSummary`), new `Routes`, new `self.segments`, new `self.indexes`, and increment `catalog.revision += 1`.

---

## 6. Exhaustive tests (`crates/core/src/ingestion/files/delta.test.rs`)

Wire `#[cfg(test)] #[path = "delta.test.rs"] mod delta_tests;` in `crates/core/src/ingestion/files/mod.rs`:

1. **`add_file`, `update_file`, `remove_file` end-to-end:**
   - Start with 10 JSON files, query FTS + indexed field + computed sort + `FileDelivery::Bytes`.
   - `add_file` (new file), `update_file` (modify content + indexed field + sort key on disk), `remove_file` (delete file on disk).
   - Assert exact match counts, exact sorted order, exact delivered bytes, `catalog().len()`, `metadata(id)`, `record_id(path, range)`, and `files()`.
2. **Repeated updates to the same path + remove-then-re-add same path:**
   - Update `a.json` 3 times in a row; remove `a.json`, re-create `a.json` with different content, call `add_file("a.json")`. Verify only the latest version is visible in every query and lookup.
3. **`refresh()` zero-open guarantee on unchanged files:**
   - Wrap a loader counting `records()` invocations (`open` count).
   - Build 50 files, modify 2 files, add 1 file, delete 1 file, leave 46 files untouched.
   - Call `refresh()`: assert `files_unchanged == 46`, `files_updated == 2`, `files_added == 1`, `files_removed == 1`, and **only 3 files were opened/parsed** (zero opens on the 46 unchanged files!).
   - Call `refresh()` a second time with no changes: assert `files_unchanged == 49`, 0 opens, revision unchanged!
4. **Failed file recovery and quarantine via `refresh()`:**
   - Corrupt `b.json` on disk → `refresh()` tombstones old `b.json` records and moves `b.json` into `failed_files()` (searchable via `search_failed`).
   - Fix `b.json` on disk → `refresh()` removes `b.json` from `failed_files()` and restores it to normal search!
5. **`compact()` clean-segment reuse and tombstone reclamation:**
   - Build 3 segments (`segment_records = Some(64)`, 192 files).
   - Modify 20 files in segment 2 (leaving segments 0 and 1 100% clean!).
   - Call `compact(CompactPolicy::default())`: assert `segments_reused == 2`, `segments_rebuilt >= 1`, `tombstones_reclaimed == 20`, **zero files from segments 0 and 1 were reopened**, and full query + byte-delivery parity holds!
   - Also test deleting all records in one segment → `compact()` drops that segment completely with 0 file opens!
6. **Snapshot isolation under `FileTable` growth:**
   - Clone `FileCollection` when `FileTable` has a partial tail page (`len = 5`), call `add_file` on **both** the original and the clone with different new files → assert zero panics and each collection sees only its own added file!
7. **Multi-record file partial `delete_handle` preserved across `compact()`:**
   - Multi-record file with 4 records; `delete_handle` record 1; trigger `compact()`; assert record 1 stays deleted and records 0, 2, 3 remain live with exact bytes.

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

**Release benchmarks on Musenalm (148,486 JSON files, warm cache, 3 runs median):**
1. **`refresh()` with 0 changed files** (portable `discover_metadata` baseline — sets the exact baseline Milestone 5's `getattrlistbulk` will beat!). Report wall time and confirm `0` files opened.
2. **`refresh()` after modifying 10 files** (in a temporary copy or via `apply_changes` with 10 modified files): report wall time, `records_added`, `records_deleted`, and confirm only 10 files were opened.
3. **`compact()` after 10 delta refreshes** (verifying clean base segments are reused with 0 opens on untouched base files).
4. **Full 150-query `bench_musenalm_json`** confirming zero regression vs Milestone 2.

---

## 8. Milestone 3 Check-In Gate (STOP HERE)

1. Move this task to `docs/ai/done/persistent-index-3-delta-refresh.md`, append the `## Implementation report` with validation results, benchmarks, and function line counts, commit, and push on `integration/persistent-incremental-index`.
2. **STOP and report to the user:**
   - Incremental update, `refresh()`, and `compact()` timings and verification results.
   - Portable `refresh()` no-op baseline time (so we know what Milestone 5 will improve).
   - **Wait for explicit user approval before starting Milestone 4 (`persistent-index-4-disk-mmap.md`).**

---

## Implementation report

- **Task ID:** `persistent-index-3-delta-refresh`
- **Date:** 2026-11-30
- **Base commit on integration branch:** `6871dcf1c1` (Milestone 2 completion; `main` base `9b44f8e3d1`)
- **Integration branch:** `integration/persistent-incremental-index`
- **Integration worktree:** `../obj-integration-persistent-incremental-index` (retained for Milestones 4–5)
- **User configuration decisions:** Retained `RECORDS_PER_SEGMENT = 4096`; included **both** file-backed incremental operations (`apply_changes`, `add_file`, `update_file`, `refresh`, `compact`) **and** file-less in-memory record ingestion (`add(payload, id)` and `add_record(id, payload, record)`).
- **Contributing branches and implementation commits (all pushed prior to this report commit):**
  - `5a9cf64db9` — `Add incremental delta ingestion, inline add/add_record, refresh(), and compact()`
  - `task/persistent-index-3-delta-refresh/tests` (`0048d91ad8`, merged in `b6ebc462ea`) — `Add exhaustive delta, refresh, compact, and inline record tests`
  - `task/persistent-index-3-delta-refresh/bench` (`132e3931bd`, merged in `fd6efb8b42`) — `bench(loader-json): add --refresh-bench mode to bench_musenalm_json`
  - `8ca036f71f` — `Propagate dirty spanning files to fixed point during compaction`
  - `ea12fb9df8` — `Optimize delta lookup, routes COW, refresh diffing, and batch worker sizing`

### Summary of changes

- **Discovery metadata & inline loader hooks (`crates/core/src/ingestion/files/mod.rs`, `delta.rs`, `crates/loader-json/src/lib.rs`, `crates/core/src/lib.rs`):**
  - Added `DiscoveredFile`, default `FileLoader::discover_metadata` (portable `discover` + parallel `std::fs::metadata` on `spawn_blocking`, zero `File::open()`), and default `FileLoader::inline_records` (implemented on `JsonLoader`).
  - Re-exported `CompactPolicy`, `CompactSummary`, `DiscoveredFile`, `FileMutation`, and `RefreshSummary` from `obj_core`.
- **Snapshot-safe delta ingestion & file-less in-memory records (`delta.rs`, `build.rs`, `catalog.rs`, `read.rs`, `live.rs`):**
  - Added `Source::inline_bytes: Option<Arc<[u8]>>`, `Source::clone_snapshot`, `FileTable::push_detached` (detaching shared partial tail pages while preserving `LiveBuild` page sharing in `FileTable::push`), and zero-open inline reading in `Reader::fill`.
  - Implemented `FileCollection::{apply_changes, add_file, update_file, refresh, add, add_record}` with `build_mapped` rejection, `O(|mutation|)` active-path lookup, copy-on-write `Routes` detachment, zero-clone `refresh()` metadata diffing, and batch-sized `build::run_paths` without first-batch fragmentation.
- **Clean-segment-reusing compaction (`compact.rs`, `tombstones.rs`):**
  - Implemented `FileCollection::compact(CompactPolicy)` with fixed-point spanning-file propagation, clean-segment reuse via `Arc::clone` of `Segment.indexes` (zero opens on clean base files), dead-segment dropping with zero I/O, partial-file `delete_handle` tombstone preservation, and zero-disk-I/O packing of small inline segments.
- **Exhaustive tests & refresh benchmark (`delta.test.rs`, `loader.test.rs`, `bench_musenalm_json/main.rs`):**
  - Added 13 new tests (12 in `delta.test.rs` + 1 end-to-end `JsonLoader` test in `loader.test.rs`) covering all 7 Milestone 3 scenarios plus full file-less `add`/`add_record` query, delivery, delete, refresh, and compact parity.
  - Added `--refresh-bench` mode to `bench_musenalm_json` with open-count verification via `BuildTimes::records_opens`.

### TigerStyle & code audit

- Audited all 13 added/modified `.rs` files in Milestone 3 (`6871dcf1c1..HEAD`):
  - **Function length:** Zero violations (> 70 lines). Max function across all touched files is `70` lines (pre-existing `run` in `bench_musenalm_json`); max new/modified function is `64` lines (`inline_compact_packs_small_segments_with_zero_disk_opens` in `delta.test.rs`).
  - **Unsafe usage:** Zero new `unsafe`.
  - **Assertions & comments:** Compile-time constant assertions, ≥ 2 meaningful assertions per new function, doc comments on all new structs/enums, separate `.test.rs` files.

### Validation outcomes

All checks passed cleanly with 0 warnings and 0 failures:
- `cargo fmt --all --check` — **passed**
- `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings` — **passed**
- `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` — **passed**
- `cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings` — **passed**
- `cargo test --workspace --all-targets --all-features --locked --offline` — **passed** (`181` core + `7` loader-json tests)
- `cargo test --workspace --doc --all-features --locked --offline` — **passed** (`5` doc tests)
- `cargo test --workspace --all-targets --locked --offline` — **passed** (`181` core + `7` loader-json tests)
- `cargo test -p obj-core --no-default-features --locked --offline` — **passed** (`120` core + `3` doc tests)

### Benchmarks (`bench_musenalm_json`, 148,486 JSON files, 5-run medians)

- **Environment:** Fedora 44, Linux `7.3.3-200.fc44.x86_64`, Intel Core i9-13900K (24 cores / 32 threads), `rustc 1.100.0`, release profile, warm OS page cache, RSS via `/usr/bin/time -f %M`.

#### 1. Incremental refresh, delta update, and compaction (`--refresh-bench`)

| Benchmark | Result (5-run median) | Verification |
|---|---:|---|
| No-op `refresh()` across all 7 collections (148,486 files) | **140.1 ms** (`contents` 133,948 files: **123.9 ms**) | `files_unchanged = 148,486`, **`opens = 0`** |
| `apply_changes` updating 10 files (cloned `contents`) | **4.99 ms** | `opens = 10`, `records_added = 10`, `records_deleted = 10`, `segments_added = 1` |
| `compact()` after 10 sequential delta refreshes (`contents`) | **144.7 ms** | `segments: 85 → 33` (`32` clean base reused, `1` packed rebuilt), `tombstones_reclaimed = 20`, `opens = 2,876` (zero opens on 131,072 clean base records) |

#### 2. Full 150-query pass vs Milestone 2 (`flat / packed / 4096`)

| Metric | Milestone 2 (`f080b15f3b`) | Milestone 3 (`ea12fb9df8`) | Delta |
|---|---:|---:|---:|
| Build total | 359.7 ms | **354.0 ms** | -1.6% (no regression) |
| 150-query pass | 1873.1 ms | 1898.2 ms | +1.3% (within run noise vs M1 1915.2 ms) |
| Indexed 20Q (`Q044`–`Q060`, `Q134`–`Q136`) | 13.08 ms | 13.95 ms | +0.87 ms |
| FTS 29Q (`Q001`–`Q029`) | 358.5 ms | 361.4 ms | +0.8% |
| Peak RSS | 327.6 MiB | **323.3 MiB** | -4.3 MiB |

### Worktree status

- Merged subordinate worktrees `../obj-task-persistent-index-3-delta-refresh-tests` and `../obj-task-persistent-index-3-delta-refresh-bench` removed after verification.
- Integration worktree `../obj-integration-persistent-incremental-index` (`integration/persistent-incremental-index`) retained intact for Milestones 4–5.
