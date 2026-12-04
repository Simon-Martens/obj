# Task: Streaming Build-to-Disk (`build_to_cache`)

- **Task ID:** `streaming-build-to-cache`
- **Target Integration Branch:** `integration/streaming-build-to-cache`
- **Target Integration Worktree:** `../obj-integration-streaming-build-to-cache`
- **Status:** Detailed implementation blueprint — finalized via design review, pending explicit user authorization
- **Affected Crates:** `obj-core`, `obj-loader-json`, `obj-cli`
- **Format Change:** **None.** Zero changes to `MANIFEST_FORMAT_VERSION` (`12`), `SEG_FORMAT_VERSION` (`8`), `TOMB_FORMAT_VERSION` (`1`), or `JSON_LOADER_CONFIG_VERSION` (`3`).

> **Instructions for the implementation agent:**
> - Follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.
> - Work only in `../obj-integration-streaming-build-to-cache` on branch `integration/streaming-build-to-cache`. Never commit or push to `main`. Never write to `docs/human/`.
> - **Follow every step in exact order.** Do not invent alternative struct names, API signatures, staging directory names, or persistence layouts.
> - Keep every function `<= 70` lines and every line `<= 100` columns. Add doc comments to every new struct/enum. Put all tests in dedicated `.test.rs` files.
> - Do **not** add any new `unsafe` blocks anywhere in this task (`open_collection_with_base` already contains the sole audited `mmap` call).
> - Run all shell validation commands with `set -euo pipefail` (or chained with `&&`) so no test failure is ever masked.

---

## 1. Problem & Goal

Currently, building and persisting a collection (`FileCollection::build` followed by `col.save(cache_dir)`) has three drawbacks:

1. **All sealed segments stay on the heap until `save()` completes:** On Amazon Reviews 1M (FTS enabled), all 245 sealed segments (~388 MiB of flat fields + packed FTS + `Vec<Row>`) plus `Routes.first_by_id` (~75 MiB) stay in RAM simultaneously, pushing build+save peak RSS to **~1,143 MiB**.
2. **Serial segment serialization in `save()`:** After parallel ingestion finishes (~1.17 s on Amazon 1M), `save()` serializes and writes all 245 `seg_*.idx` files single-threaded (~1.28 s extra = **~2.45 s** total).
3. **Heavy post-build memory footprint:** After `build()` + `save()`, the returned `FileCollection` still holds all heap segments, heap `FileTable`, and heap `Routes` unless the caller drops it and manually calls `open()`.

**Goal:** Add a streaming `build_to_cache` path (and a scoped `FileIndexCacheBuilder` for multi-collection indexes) that:
1. Writes each sealed `seg_{disk_id:08}.idx` directly to a private staging directory (`cache_dir/.build-<uid:016x>/`) **on the worker thread as soon as `seal_work` completes** — serializing and writing segments **in parallel** and immediately dropping their `SegmentIndexes` and `Vec<Row>` heap buffers.
2. Starts `next_disk_id` at `max_existing_seg_id(cache_dir) + 1` so promoting staged segments **never overwrites** any preexisting live `seg_*.idx` file before `manifest.bin` flips (crash-safe and Windows-mmap-safe).
3. Skips populating `Routes.first_by_id` during the build, recording only compact `(fnv1a_64(id), physical: u32)` pairs (12 bytes/record), and drops `routes` right after encoding `failures` before assembling `manifest.bin`.
4. Supports explicit cooperative cancellation via `CancelToken` (wired to Ctrl-C in `obj-cli`), stopping workers cleanly mid-flight and deleting all `.build-*` staging directories on drop without touching any preexisting valid cache.
5. Stages multi-collection `FileIndex` builds through a scoped `FileIndexCacheBuilder` (one shared `BuildOptions`, dropping each collection's `Publisher` immediately after staging so peak RSS across N collections is `max(collection_i)`), promoting all collections together with `index.bin` on `finish()`, and reopening via `FileIndex::open` in **< 2 ms**.

### Target Outcomes
- **Amazon 1M (FTS) `build_to_cache` peak RSS:** `<= 680 MiB` (down from ~1,143 MiB for `build` + `save`, `>= 40%` reduction).
- **Amazon 1M (FTS) `build_to_cache` total wall time:** faster than `build_ms + save_ms` on `main` (target `<= 2,100 ms` vs ~2,450 ms).
- **Amazon 1M (no FTS) `build_to_cache` peak RSS:** `<= 620 MiB` (down from ~808 MiB).
- **Musenalm (7 collections) `build_to_cache` peak RSS:** `<= 220 MiB` (down from ~373 MiB).
- **Post-build query parity:** 100% exact totals, page sizes, ordering, relations, and `FileVersion` metadata compared to `build` + `save` + `open` (150/150 Musenalm, 6/6 Amazon FTS, 4/4 Amazon no-FTS).

---

## 2. Explicit Step-by-Step Implementation Plan

### Step 1: Staging Spill Sink, Safe `disk_id` Allocation & Row-Only Reader (`crates/core/src/ingestion/files/persist.rs`)

Add these exact types and helpers in `crates/core/src/ingestion/files/persist.rs`:

1. **Add `max_existing_segment_id` helper:**
   ```rust
   /// Scan `cache_dir` for existing `seg_<id>.idx` files and return the highest ID (`0` if none
   /// or if `cache_dir` does not exist yet).
   fn max_existing_segment_id(cache_dir: &Path) -> Result<u64, Error> {
       let entries = match fs::read_dir(cache_dir) {
           Ok(entries) => entries,
           Err(err) if err.kind() == ErrorKind::NotFound => return Ok(0),
           Err(err) => return Err(err.into()),
       };
       let mut max_id = 0u64;
       for entry in entries {
           let entry = entry?;
           let name = entry.file_name();
           if let Some(name) = name.to_str()
               && let Some(rest) = name.strip_prefix("seg_")
               && let Some(stem) = rest.strip_suffix(".idx")
               && let Ok(id) = stem.parse::<u64>()
           {
               max_id = max_id.max(id);
           }
       }
       Ok(max_id)
   }
   ```

2. **Define `SpilledSegment`, `SegmentSpillSink`, and `StagedCollectionCache`:**
   ```rust
   /// Compact metadata retained in RAM after a sealed segment is spilled to disk.
   pub(super) struct SpilledSegment {
       pub(super) disk_id: u64,
       pub(super) count: u32,
       /// `fnv1a_64(row.id.as_bytes())` per slot (`0..count`), computed before dropping `rows`.
       pub(super) row_hashes: Vec<u64>,
   }

   /// Thread-safe worker sink writing sealed segments into a private staging directory.
   /// Automatically deletes `stage_dir` on drop unless [`Self::mark_promoted`] was called.
   pub(super) struct SegmentSpillSink {
       stage_dir: PathBuf,
       next_disk_id: std::sync::atomic::AtomicU64,
       promoted: std::sync::atomic::AtomicBool,
   }

   /// Staged collection cache ready for two-phase promotion into `cache_dir`.
   /// Automatically cleans up its staging directory on drop unless promoted.
   pub(super) struct StagedCollectionCache {
       pub(super) cache_dir: PathBuf,
       pub(super) created_cache_dir: bool,
       pub(super) sink: Arc<SegmentSpillSink>,
       pub(super) segment_ids: Vec<u64>,
   }
   ```
   Implement on `SegmentSpillSink`:
   - `pub(super) fn new(cache_dir: &Path, collection_uid: u64) -> Result<Self, Error>`:
     - `assert_ne!(collection_uid, 0);`
     - `let base_id = max_existing_segment_id(cache_dir)?;`
     - `let first_id = base_id.checked_add(1).ok_or_else(|| Error::Storage("segment ID overflow".into()))?;`
     - `fs::create_dir_all(cache_dir)?;`
     - `let stage_dir = cache_dir.join(format!(".build-{collection_uid:016x}"));`
     - If `stage_dir.exists()`: `fs::remove_dir_all(&stage_dir)?;`
     - `fs::create_dir_all(&stage_dir)?;`
     - Return `Ok(Self { stage_dir, next_disk_id: AtomicU64::new(first_id), promoted: AtomicBool::new(false) })`.
   - `pub(super) fn spill_segment(&self, segment: &Segment) -> Result<SpilledSegment, Error>`:
     - `let count = segment.indexes.count;`
     - `assert_eq!(segment.rows.len(), count as usize);`
     - `let disk_id = self.next_disk_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);`
     - `assert!(disk_id > 0);`
     - Compute `row_hashes`:
       ```rust
       let mut row_hashes = Vec::with_capacity(count as usize);
       for slot in 0..count {
           row_hashes.push(fnv1a_64(segment.rows.id(slot).as_bytes()));
       }
       ```
     - Call `let bytes = serialize_segment(segment)?;`
     - Call `write_staged_file(&segment_file_path(&self.stage_dir, disk_id), &bytes)?;`
     - Return `Ok(SpilledSegment { disk_id, count, row_hashes })`.
   - `pub(super) fn next_segment_id(&self) -> u64`:
     - `self.next_disk_id.load(std::sync::atomic::Ordering::Acquire)`
   - `pub(super) fn stage_dir(&self) -> &Path`: `&self.stage_dir`
   - `pub(super) fn mark_promoted(&self)`:
     - `self.promoted.store(true, std::sync::atomic::Ordering::Release);`
   - `impl Drop for SegmentSpillSink`:
     - If `!self.promoted.load(std::sync::atomic::Ordering::Acquire)`:
       `let _ = fs::remove_dir_all(&self.stage_dir);`
   - `impl Drop for StagedCollectionCache`:
     - If `!self.sink.promoted.load(std::sync::atomic::Ordering::Acquire)`:
       `let _ = fs::remove_dir_all(self.sink.stage_dir());`
       `if self.created_cache_dir { let _ = fs::remove_dir(&self.cache_dir); }` (only removes if empty!).

3. **Add `write_staged_file` helper:**
   ```rust
   fn write_staged_file(path: &Path, bytes: &[u8]) -> Result<(), Error> {
       use std::io::Write;
       let mut file = File::create(path)?;
       file.write_all(bytes)?;
       file.sync_all()?;
       Ok(())
   }
   ```

4. **Update `cleanup_orphaned_segments` in `persist.rs`:**
   In addition to removing `*.tmp` files and unreferenced `seg_*.idx` files, also remove stale `.build-*` staging directories left behind by hard crashes:
   ```rust
   if name.starts_with(".build-") && entry.file_type().is_ok_and(|ft| ft.is_dir()) {
       let _ = fs::remove_dir_all(entry.path());
       continue;
   }
   ```
   **IMPORTANT:** Only call `cleanup_orphaned_segments` AFTER the current build's `stage_dir` has already been promoted and removed.

5. **Add `open_segment_rows_only` and `detect_spilled_duplicate_ids` helpers (used only on rare hash collisions / real duplicate IDs):**
   ```rust
   fn open_segment_rows_only(
       path: &Path,
       expected_count: u32,
   ) -> Result<super::mapped_catalog::MappedRows, Error> {
       let mut file = File::open(path)?;
       let mut header = [0u8; SEG_HEADER_BYTES + 4];
       file.read_exact(&mut header)?;
       if &header[..8] != SEG_MAGIC
           || word(&header, 8) != SEG_FORMAT_VERSION
           || word(&header, 12) != expected_count
       {
           return Err(Error::Storage("invalid spilled segment header".into()));
       }
       let id_bytes_len = word(&header, SEG_HEADER_BYTES) as usize;
       let section_len = 4usize
           .checked_add(expected_count as usize * 4)
           .and_then(|n| n.checked_add(id_bytes_len))
           .and_then(|n| {
               n.checked_add(expected_count as usize * super::mapped_catalog::ROW_LOC_BYTES)
           })
           .ok_or_else(|| Error::Storage("spilled row section overflow".into()))?;
       let mut buf = vec![0u8; section_len];
       buf[..4].copy_from_slice(&header[SEG_HEADER_BYTES..]);
       file.read_exact(&mut buf[4..])?;
       super::mapped_catalog::MappedRows::from_bytes(
           FlatBytes::Owned(buf.into()),
           expected_count,
           false,
           usize::MAX,
       )
   }
   ```
   ```rust
   fn detect_spilled_duplicate_ids(
       id_index: &[(u64, u32)],
       segments: &[(u64, u32)],
       ranges: &[segmentation::SegmentRange],
       stage_dir: &Path,
   ) -> Result<bool, Error> {
       let mut cache: std::collections::HashMap<usize, super::mapped_catalog::MappedRows> =
           std::collections::HashMap::new();
       for group in id_index.chunk_by(|a, b| a.0 == b.0) {
           if group.len() <= 1 {
               continue;
           }
           let mut seen: HashSet<String> = HashSet::with_capacity(group.len());
           for &(_, physical) in group {
               let phys = physical as usize;
               let seg_idx = ranges.partition_point(|r| r.ordinals().end <= phys);
               let slot = (phys - ranges[seg_idx].ordinals().start) as u32;
               let rows = match cache.entry(seg_idx) {
                   std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                   std::collections::hash_map::Entry::Vacant(e) => {
                       let (disk_id, count) = segments[seg_idx];
                       let path = segment_file_path(stage_dir, disk_id);
                       e.insert(open_segment_rows_only(&path, count)?)
                   }
               };
               if !seen.insert(rows.id(slot).to_owned()) {
                   return Ok(true);
               }
           }
       }
       Ok(false)
   }
   ```

6. **Factor out shared manifest assembly & implement staged finalization + two-phase promotion in `persist.rs`:**
   - Extract the shared 128-byte header + meta + padding + catalog + checksum assembly from `serialize_manifest` into `assemble_manifest_bytes(inputs: ManifestHeaderInputs, meta: Vec<u8>, writer: CatalogWriter) -> Result<Vec<u8>, Error>` so both `serialize_manifest` and spilled builds use **one single wire-format encoder**.
   - Extract `CatalogWriter::encode_order_from(&mut self, files: &FileTable, source_revision: u64, order: &FileOrder, physical_len: usize) -> Result<(), Error>` so both paths share exact monotonicity & `order_files`/`order_bases` logic.
   - Share failure-entry encoding via `encode_failed_files_with_lookup(failures, base_norm, lookup, out)` (passing `|path| catalog.lookup_path(path)` in `serialize_manifest`, and looking up in `routes.paths` with `needs_lexical_cleanup` fallback in the spilled path).
   - **Drop `routes` immediately after encoding `meta` (which includes `failures`) and BEFORE calling `CatalogWriter` / `assemble_manifest_bytes`!** This frees ~40 MiB on Amazon 1M before allocating the manifest buffer.
   - Implement three clean promotion helpers on `StagedCollectionCache`:
     - `pub(super) fn write_staged_manifest(sink: &SegmentSpillSink, inputs: SpilledManifestInputs<'_>) -> Result<(), Error>`:
       1. Write `tombstones.bin` into `sink.stage_dir()` (`Tombstones::new(segments.len())`) via `write_staged_file`.
       2. Encode `meta`, **drop `routes_paths`**, build `CatalogWriter` (`files`, `paths`, `aux`, sorted `path_index`, pre-sorted `id_index`, `has_duplicate_ids`, `encode_order_from`), call `assemble_manifest_bytes(...)`, and write `manifest.bin` into `sink.stage_dir()` via `write_staged_file`.
       3. Call `sync_dir(sink.stage_dir())?`.
     - `pub(super) fn promote_segments(&self) -> Result<(), Error>`:
       1. For every `&disk_id` in `&self.segment_ids`: rename `stage_dir/seg_{disk_id:08}.idx` -> `cache_dir/seg_{disk_id:08}.idx` (guaranteed non-colliding because `disk_id > max_existing_segment_id`!).
       2. Call `sync_dir(&self.cache_dir)?`.
     - `pub(super) fn promote_metadata_and_cleanup(&self) -> Result<(), Error>`:
       1. Rename `stage_dir/tombstones.bin` -> `cache_dir/tombstones.bin`.
       2. Rename `stage_dir/manifest.bin` -> `cache_dir/manifest.bin`.
       3. Call `sync_dir(&self.cache_dir)?`.
       4. Call `self.sink.mark_promoted()` and `fs::remove_dir(self.sink.stage_dir())?`.
       5. Build `live_ids: HashSet<u64>` from `&self.segment_ids` and call `cleanup_orphaned_segments(&self.cache_dir, &live_ids)?`.
     - *(For single-collection `build_to_cache`, simply call `staged.promote_segments()?` followed by `staged.promote_metadata_and_cleanup()?`! For multi-collection `FileIndexCacheBuilder::finish()`, call `promote_segments()` on ALL collections first, then `promote_metadata_and_cleanup()` on each collection + atomic `index.bin` + `cleanup_orphan_subdirs`!)*

---

### Step 2: Worker Spilling, `CancelToken`, and `Publisher` Integration (`live.rs` & `build.rs`)

1. **`crates/core/src/ingestion/files/live.rs`:**
   - Define `PublishedSegment`:
     ```rust
     /// One sealed segment ready for publication: heap-resident or already spilled to disk.
     pub(super) enum PublishedSegment {
         InMemory(Arc<Segment>),
         Spilled(super::persist::SpilledSegment),
     }
     ```
   - Add two fields to `State`:
     ```rust
     pub(super) spilled_segments: Vec<(u64, u32)>,
     pub(super) spilled_id_index: Vec<(u64, u32)>,
     ```
     (Initialized to `Vec::new()` in `Publisher::new`.)
   - Add two fields to `Publisher`:
     ```rust
     pub(super) spill: Option<Arc<super::persist::SegmentSpillSink>>,
     pub(super) cancel: crate::CancelToken,
     ```
     - Keep `Publisher::new(...)` setting `spill: None` and `cancel: crate::CancelToken::none()`.
     - Add `pub(super) fn new_spilled(settings: Settings, options: BuildOptions, path_order: bool, collection_uid: u64, sink: Arc<super::persist::SegmentSpillSink>, cancel: crate::CancelToken) -> Self`:
       - Sets `mapped: false`, `spill: Some(sink)`, `cancel`, `unobserved: AtomicBool::new(true)`, and `state.collection_uid = collection_uid`.
   - **Check `self.cancel.check()?` in `Publisher::register`, `Publisher::opened`, and `Publisher::publish`** (right before locking `self.state`), returning `Err(Error::Cancelled)` immediately when cancelled!
   - Update `Publisher::publish(&self, segments: Vec<PublishedSegment>, files: Vec<FileExtent>) -> Result<(), Error>`:
     - Check `self.cancel.check()?`.
     - If `self.spill.is_some()` (**spilled path — do NOT lock `self.routes`!**):
       ```rust
       for seg in segments {
           let PublishedSegment::Spilled(seg) = seg else {
               unreachable!("spilled publisher received in-memory segment");
           };
           assert!(seg.disk_id > 0);
           assert_eq!(seg.row_hashes.len(), seg.count as usize);
           state.spilled_id_index.reserve(seg.row_hashes.len());
           for (slot, hash) in seg.row_hashes.into_iter().enumerate() {
               let physical = u32::try_from(next_row + slot)
                   .map_err(|_| Error::Storage("record count exceeds u32".into()))?;
               state.spilled_id_index.push((hash, physical));
           }
           next_row += seg.count as usize;
           state.spilled_segments.push((seg.disk_id, seg.count));
           segmentation::append(&mut state.ranges, seg.count)?;
       }
       ```
     - Else (**in-memory path**): exact existing logic (`segment.rows.index_into(&mut routes, next_row)`, assign `disk_id`, push to `state.chunks` and `state.ranges`).
     - `record_file_placements(&mut state, files, first, next_row, revision, observed)` runs identically for both paths.
   - Update `LiveBuild::progress`: `segments: state.chunks.len() + state.spilled_segments.len()`.

2. **`crates/core/src/ingestion/files/build.rs`:**
   - Update `PendingGroup::segments` to `Vec<Option<PublishedSegment>>`, `Publication` to `(Vec<PublishedSegment>, Vec<FileExtent>)`, and `PublishQueue::insert` to accept `PublishedSegment`.
   - **Check `publisher.cancel.check()?` in:**
     - The discovery/batch loop in `worker_loop` (at the top of each batch received from `rx`, and between files inside a batch via `publisher.cancel.check()?`), so cancellation stops ingestion promptly even on large directories!
     - `seal_work` right before calling `sink.spill_segment(&segment)?`!
     - When `run_workers` observes `Err(Error::Cancelled)` from any task, abort remaining tasks (`tasks.abort_all()`) and propagate `Err(Error::Cancelled)` cleanly (note: `run_workers` already aborts on first error!).
   - Update `seal_work` return type to `Result<PublishedSegment, Error>`:
     ```rust
     fn seal_work<'a>(
         work: SealWork,
         sealer: &mut Option<SegmentBuilder<'a>>,
         publisher: &'a Publisher,
         workers: usize,
     ) -> Result<PublishedSegment, Error> {
         let segment = match work {
             SealWork::Ready(segment) => segment,
             SealWork::Build(rows) => {
                 let (rows, indexes) = seal_projected(rows.into_iter(), sealer, publisher, workers)?;
                 assert_eq!(rows.len(), indexes.count as usize);
                 Arc::new(Segment {
                     disk_id: 0,
                     rows: super::mapped_catalog::SegmentRows::Owned(rows),
                     indexes,
                 })
             }
             SealWork::Repack(parts) => repack_work(parts, sealer, publisher, workers)?,
         };
         if let Some(sink) = &publisher.spill {
             publisher.cancel.check()?;
             return Ok(PublishedSegment::Spilled(sink.spill_segment(&segment)?));
         }
         Ok(PublishedSegment::InMemory(segment))
     }
     ```
     *(Extract the `Repack` arm into a small helper `repack_work` so `seal_work` stays `<= 70` lines.)*

---

### Step 3: `FileCollection::build_to_cache`, `FileIndexCacheBuilder`, `JsonLoader`, and `obj-cli`

1. **`crates/core/src/ingestion/files/persist.rs` (single-collection streaming build):**
   - Implement `pub(super) async fn stage_collection_to_cache<L: FileLoader>(...) -> Result<StagedCollectionCache, Error>`:
     ```rust
     pub(super) async fn stage_collection_to_cache<L: FileLoader>(
         loader: Arc<L>,
         settings: Settings,
         options: BuildOptions,
         cache_dir: &Path,
         base_dir: &Path,
         relative_to_source_dir: bool,
         cancel: &crate::CancelToken,
     ) -> Result<StagedCollectionCache, Error>
     ```
     Exact execution steps:
     1. `cancel.check()?;`
     2. Validate `!cache_dir.as_os_str().is_empty()`, `validate_fields(&settings.fields)?`, `segment_records = options.resolve_segment_records()?`, `segment_bytes = options.resolve_segment_bytes()?`, `base_norm = normalize_absolute(base_dir)?`.
     3. Record `let created_cache_dir = !cache_dir.exists();`.
     4. Generate `collection_uid = super::live::next_collection_uid()`.
     5. Create `sink = Arc::new(SegmentSpillSink::new(cache_dir, collection_uid)?)`.
     6. Create `publisher = Arc::new(Publisher::new_spilled(settings.clone(), options, loader.path_order(), collection_uid, sink.clone(), cancel.clone()))`.
     7. Run `super::build::run(loader.clone(), publisher.clone(), (segment_records, segment_bytes)).await`:
        - On `Err(e)`: call `publisher.end(if matches!(e, Error::Cancelled) { BuildState::Cancelled } else { BuildState::Failed(e.clone()) })`, drop `publisher` & `sink` (which deletes `.build-*` automatically!), and if `created_cache_dir` remove empty `cache_dir`, then return `Err(e)`.
        - On `Ok(())`: check `cancel.check()?` (cleaning up on cancel!), then call `publisher.end(BuildState::Complete)`.
     8. Unwrap `publisher = Arc::try_unwrap(publisher).ok().expect("unique publisher after build::run")`:
        - Take `state = publisher.state.into_inner().unwrap()`, `routes = publisher.routes`, `seen = publisher.seen.into_inner().unwrap()`.
        - `let mut id_index = std::mem::take(&mut state.spilled_id_index);`
        - `id_index.sort_unstable();`
        - `cancel.check()?;`
        - `let has_duplicate_ids = detect_spilled_duplicate_ids(&id_index, &state.spilled_segments, &state.ranges, sink.stage_dir())?;`
        - `let order = state.final_bases.as_deref().expect("completed build has file order");`
        - `let saved_at = state.completed_at.unwrap_or_else(SystemTime::now);`
        - `let segment_ids: Vec<u64> = state.spilled_segments.iter().map(|&(id, _)| id).collect();`
        - Call `write_staged_manifest(&sink, SpilledManifestInputs { ... })?` (which drops `routes` right after encoding `meta` and before building `CatalogWriter` + `assemble_manifest_bytes`!).
     9. **Drop `state`, `seen`, and `publisher` before returning `StagedCollectionCache`!**
     10. Return `Ok(StagedCollectionCache { cache_dir: cache_dir.to_path_buf(), created_cache_dir, sink, segment_ids })`.

   - Add public method on `impl<L: FileLoader> FileCollection<L>`:
     ```rust
     /// Build a collection while streaming each sealed segment directly to `cache_dir`, then
     /// reopen it via zero-copy `mmap` (`CacheOptions`). Preexisting cache files in `cache_dir`
     /// remain untouched if the build fails or is cancelled.
     pub async fn build_to_cache(
         loader: L,
         settings: Settings,
         options: BuildOptions,
         cache_dir: impl AsRef<Path>,
         cache_options: CacheOptions,
         cancel: &crate::CancelToken,
     ) -> Result<Self, Error> {
         let dir = cache_dir.as_ref();
         let loader = Arc::new(loader);
         let staged = stage_collection_to_cache(
             loader.clone(),
             settings.clone(),
             options,
             dir,
             dir,
             false,
             cancel,
         )
         .await?;
         cancel.check()?;
         staged.promote_segments()?;
         staged.promote_metadata_and_cleanup()?;
         drop(staged);
         open_collection_with_base(loader, &settings, options, dir, dir, false, cache_options)
             .map_err(|e| Error::Storage(e.to_string()))
     }
     ```

2. **`crates/core/src/ingestion/files/index_store.rs` (`FileIndexCacheBuilder` — re-export from `ingestion/files/mod.rs`, `ingestion/mod.rs`, and `crates/core/src/lib.rs` under `#[cfg(feature = "file-ingestion")]`):**
   - Define `StagedIndexEntry` and `FileIndexCacheBuilder<L: IndexLoader>`:
     ```rust
     /// Pending metadata for one staged collection inside a [`FileIndexCacheBuilder`].
     struct StagedIndexEntry {
         name: String,
         subdir: String,
         source_dir: PathBuf,
         path_order: bool,
         settings: Settings,
         loader_meta: Vec<u8>,
         staged: super::persist::StagedCollectionCache,
     }

     /// Scoped multi-collection streaming cache builder.
     ///
     /// Each collection is built directly into a private staging directory and its build state is
     /// dropped immediately. If any collection fails, is cancelled, or the builder is dropped
     /// before [`Self::finish`], all staging directories are deleted and any preexisting cache in
     /// `index_dir` remains untouched.
     pub struct FileIndexCacheBuilder<L: IndexLoader> {
         index_dir: PathBuf,
         index_norm: PathBuf,
         collections_dir: PathBuf,
         created_index_dir: bool,
         created_collections_dir: bool,
         options: BuildOptions,
         cache_options: CacheOptions,
         cancel: crate::CancelToken,
         entries: Vec<StagedIndexEntry>,
         seen_names: HashSet<String>,
         seen_subdirs_lower: HashSet<String>,
         finished: bool,
         _loader: std::marker::PhantomData<L>,
     }
     ```
   - Add constructor on `impl<L: IndexLoader> FileIndex<L>`:
     ```rust
     /// Start a scoped streaming multi-collection build into `index_dir`.
     pub fn cache_builder(
         index_dir: impl AsRef<Path>,
         options: BuildOptions,
         cache_options: CacheOptions,
         cancel: &crate::CancelToken,
     ) -> Result<FileIndexCacheBuilder<L>, Error>
     ```
     Implementation:
     - `cancel.check()?;`
     - Validate `!index_dir.as_os_str().is_empty()`, `options.resolve_segment_records()?`, `options.resolve_segment_bytes()?`.
     - Compute `index_norm = normalize_absolute(dir)?`, `collections_dir = dir.join("collections")`.
     - Record `created_index_dir = !dir.exists()`, `created_collections_dir = !collections_dir.exists()`.
   - Implement on `impl<L: IndexLoader> FileIndexCacheBuilder<L>`:
     - `pub async fn add_collection(&mut self, name: impl Into<String>, loader: L, settings: Settings) -> Result<(), Error>`:
       1. `self.cancel.check()?;`
       2. Validate `!name.is_empty()` and `!self.seen_names.contains(&name)` (else `Error::Reader("duplicate collection name".into())`).
       3. Compute `subdir = safe_collection_subdir(&name)` and reject case-insensitive collision (`self.seen_subdirs_lower.contains(&subdir.to_ascii_lowercase())`).
       4. Capture `source_dir = loader.source_dir().to_path_buf()`, `path_order = loader.path_order()`, and `let mut loader_meta = Vec::new(); loader.encode_config(&mut loader_meta)?;`.
       5. Compute `col_dir = self.collections_dir.join(&subdir)`.
       6. Call `let staged = super::persist::stage_collection_to_cache(Arc::new(loader), settings.clone(), self.options, &col_dir, &source_dir, true, &self.cancel).await?;`
       7. Insert `name` into `seen_names`, `subdir.to_ascii_lowercase()` into `seen_subdirs_lower`, and push `StagedIndexEntry { name, subdir, source_dir, path_order, settings, loader_meta, staged }` into `self.entries`.
     - `pub fn finish(mut self) -> Result<FileIndex<L>, Error>`:
       1. `self.cancel.check()?;`
       2. `fs::create_dir_all(&self.collections_dir)?;`
       3. **Phase 1 (non-destructive segment promotion across ALL collections):**
          - For every `entry` in `&self.entries`: `entry.staged.promote_segments()?;`
       4. **Phase 2 (metadata + `index.bin` commit):**
          - For every `entry` in `&self.entries`: `entry.staged.promote_metadata_and_cleanup()?;`
          - `sync_dir(&self.collections_dir)?;`
          - Serialize `index.bin` directly from `&self.entries` (extract a shared `encode_index_entry_parts` helper used by both `encode_index_entry` and `serialize_staged_index_manifest` so wire format logic is never duplicated; use `revision = 1` or `self.entries.len() as u64`, matching `FileIndex::build_collection`!).
          - `write_atomic(&self.index_dir.join("index.bin"), &index_bytes)?;`
          - `sync_dir(&self.index_dir)?;`
       5. **Phase 3 (orphan subdir cleanup & zero-copy reopen):**
          - Build `live_subdirs: HashSet<String>` from `self.entries` and call `cleanup_orphan_subdirs(&self.collections_dir, &live_subdirs)?;`.
          - Set `self.finished = true;`.
          - Reopen via `FileIndex::open(&self.index_dir, self.options, self.cache_options).map_err(|e| Error::Storage(e.to_string()))`.
     - `impl<L: IndexLoader> Drop for FileIndexCacheBuilder<L>`:
       - If `!self.finished`:
         - `self.entries.clear();` (drops every `StagedCollectionCache`, deleting all `.build-*` staging dirs and any empty newly created collection dirs!)
         - If `self.created_collections_dir`: `let _ = fs::remove_dir(&self.collections_dir);`
         - If `self.created_index_dir`: `let _ = fs::remove_dir(&self.index_dir);`

3. **`crates/loader-json/src/lib.rs` (on `impl JsonLoader`):**
   - Add:
     ```rust
     /// Build a persisted [`FileCollection`] by streaming sealed segments directly to `cache_dir`.
     pub async fn build_to_cache(
         self,
         options: BuildOptions,
         cache_dir: impl AsRef<Path>,
         cache_options: obj_core::CacheOptions,
         cancel: &obj_core::CancelToken,
     ) -> Result<FileCollection<Self>, Error> {
         let settings = self.settings.clone();
         FileCollection::build_to_cache(self, settings, options, cache_dir, cache_options, cancel)
             .await
     }

     /// Build this loader as a named collection inside a [`obj_core::FileIndexCacheBuilder`].
     pub async fn build_into_cache(
         self,
         builder: &mut obj_core::FileIndexCacheBuilder<Self>,
         name: impl Into<String>,
     ) -> Result<(), Error> {
         let settings = self.settings.clone();
         builder.add_collection(name, self, settings).await
     }
     ```

4. **`crates/cli/src/runner.rs` & `crates/cli/src/lib.rs`:**
   - Add helper `async fn build_index_to_cache(config: &WorkspaceConfig, cache_dir: &Path, cancel: &obj_core::CancelToken) -> Result<JsonIndex, RunError>`:
     - Creates `let mut builder = JsonIndex::cache_builder(cache_dir, config.build_options, config.cache_options, cancel).map_err(map_build_error)?;`
     - Loops `for spec in &config.collections`, calling `spec.make_loader().map_err(RunError::Failed)?.build_into_cache(&mut builder, spec.name.clone()).await.map_err(|e| map_col_error(&spec.name, e))?;`
     - Calls `builder.finish().map_err(map_build_error)`.
     - Where `Error::Cancelled` maps to `RunError::Cancelled`, and all other errors map to `RunError::Failed(...)`.
   - Add `pub async fn open_or_build_cancellable(config: WorkspaceConfig, do_refresh: bool, do_rebuild: bool, do_compact: bool, cancel: &obj_core::CancelToken) -> Result<Self, RunError>` on `OpenedWorkspace` (with existing `open_or_build` delegating to `open_or_build_cancellable(..., &CancelToken::none()).await.map_err(|e| e.to_string())` so TUI tests stay concise, OR update `lib.rs::prepare(args, cwd, cancel)` to call `open_or_build_cancellable` and return `ExitCode::Cancelled` on `RunError::Cancelled`!).
   - In `open_or_build_cancellable`:
     - When `cache_dir` is `Some(cache_dir)` and no matching cache was opened:
       - Capture `let had_cache = cache_dir.join("index.bin").exists();` **before** calling `build_index_to_cache(&config, cache_dir, cancel).await?`.
       - Replace `build_index(&config).await?` + `built.save(cache_dir)` with `build_index_to_cache(&config, cache_dir, cancel).await?`.
       - Keep `build_index(&config)` for the `cache_dir.is_none()` (`StartupMode::BuiltInMemory`) branch.
   - In `crates/cli/src/lib.rs`: pass `cancel` into `prepare(args, cwd, cancel)` so Ctrl-C during a cold build or `--rebuild` exits cleanly with `ExitCode::Cancelled` and leaves no `.build-*` artifacts!

---

### Step 4: Add `--build-to-cache DIR` Mode to Benchmarks

1. **`crates/loader-json/examples/bench_amazon_reviews.rs`:**
   - Add `BuildToCache(PathBuf)` variant to `BenchMode` and `--build-to-cache DIR` CLI flag.
   - Implementation:
     - Times `FileCollection::build_to_cache(loader, settings, options, &cache_dir, CacheOptions::default(), &CancelToken::none()).await?` -> `build_to_cache_ms`.
     - Computes `cache_stats(&cache_dir)` -> `cache_bytes`, `cache_mib`, `segment_files`.
     - Runs the standard query pass (`run_queries`) directly on the returned `col` -> `query_pass_ms`, verifying exact totals and page sizes.
     - Prints JSON `{ "mode": "build-to-cache", "auto_fts": ..., "records": ..., "segment_files": ..., "cache_bytes": ..., "cache_mib": ..., "build_to_cache_ms": ..., "query_pass_ms": ..., "queries": [...] }`.

2. **`crates/loader-json/examples/bench_musenalm_json/main.rs`:**
   - Add `BuildToCache(PathBuf)` variant to `PersistMode` and `--build-to-cache DIR` CLI flag.
   - Implementation:
     - Uses `let mut builder = JsonIndex::cache_builder(&cache_dir, options, CacheOptions::default(), &CancelToken::none())?;`, calls `builder.add_collection(name, loader, settings).await?` for all 7 Musenalm collections, then `let index = builder.finish()?;` -> `build_to_cache_ms`.
     - Computes `total_cache_bytes` and `total_segment_files`.
     - Runs the 150-query legacy pass directly on the returned `index` (verifying `counts_matched == 150` and `all_page_sizes_ok == true`) -> `query_pass_ms`.
     - Prints JSON `{ "mode": "build-to-cache", "build_to_cache_ms": ..., "query_pass_ms": ..., "total_cache_bytes": ..., "total_segment_files": ..., "counts_matched": ..., "all_page_sizes_ok": ... }`.

---

## 3. Explicit New Tests (All in `.test.rs` Files)

1. **`crates/core/src/ingestion/files/persist.test.rs`:**
   - `build_to_cache_matches_build_save_open_across_all_features`:
     - Fixture containing: multi-segment corpus (`>= 150` files with `segment_records = 64`), multi-record JSONL file with non-monotonic ranges (`range_order`), duplicate IDs spanning **different** segments (verifying `detect_spilled_duplicate_ids` sets `has_duplicate_ids() == true`), an empty file (`0` records), and a malformed file (`index_failed_as_raw_text = true`).
     - Run BOTH `build_to_cache(..., CacheOptions { use_mmap: true, .. }, &CancelToken::none())` and `build_to_cache(..., CacheOptions { use_mmap: false, verify_segment_checksums: true }, &CancelToken::none())`.
     - Verify:
       - Returned collection is `mmap`-backed (`catalog.unchanged_base().is_some()`, `routes` overlay is empty).
       - Zero `.build-*` staging directories remain in `cache_dir`.
       - Exact query parity (structured hits, raw fallback hits, `record_id`, `metadata(dup_id)`, `has_duplicate_ids()`, `failures()`, `file_entry`) against a `build` + `save` + `open` reference.
       - Subsequent `update_file`, `remove_file`, `refresh`, `save`, reopen, and `compact` work identically.
   - `build_to_cache_rebuild_uses_fresh_disk_ids_and_cleans_old_segments`:
     - Build initial cache in `cache_dir` (producing `seg_00000001.idx`..`seg_00000003.idx`).
     - Call `build_to_cache` again on the same `cache_dir` while holding the first reopened `FileCollection` alive (keeping old `seg_00000001..03.idx` mapped!).
     - Verify the new build's `seg_*.idx` disk IDs are strictly `> 3`, old `seg_00000001..03.idx` were cleaned up after `manifest.bin` flipped, and both the old in-memory snapshot and the newly returned collection query cleanly!
   - `build_to_cache_empty_collection_roundtrips`:
     - Empty data directory -> `build_to_cache` succeeds with `len() == 0`, `manifest.bin` exists, reopen succeeds.
   - `build_to_cache_failure_and_cancellation_preserve_existing_cache`:
     - Build and save a valid initial cache into `cache_dir` (recording its `manifest.bin` bytes and query results).
     - Test (a) loader failure mid-build (after at least one segment spills) AND (b) `CancelSource` cancelled before/during build.
     - Assert `build_to_cache` returns `Err(...)` (specifically `Err(Error::Cancelled)` for cancellation).
     - Assert **no `.build-*` directory remains** in `cache_dir`.
     - Assert `manifest.bin` is byte-for-byte unchanged and reopening `cache_dir` returns the exact original records!
   - `build_to_cache_giant_file_repack_spills_cleanly`:
     - Multi-worker build with a giant multi-record file triggering `SealWork::Repack` -> `build_to_cache` succeeds with exact record count, ordering, and query results.

2. **`crates/core/src/ingestion/files/index_store.test.rs`:**
   - `file_index_cache_builder_preserves_relations_and_atomicity_on_failure`:
     - Build a 2-collection index (`entries` + `contents` with relations) via `FileIndex::cache_builder` + `add_collection` + `finish`.
     - Verify relation queries work immediately on the returned index AND after `FileIndex::open(...)`, and verify no `.build-*` dirs remain in `collections/*`.
     - Now start a second `FileIndex::cache_builder` on the **same** `index_dir`: succeed on `add_collection("entries", ...)` with modified data, then fail or cancel on `add_collection("contents", ...)` and drop the builder.
     - Verify **no `.build-*` directories remain**, `index.bin` and `collections/entries/manifest.bin` are **byte-for-byte unchanged**, and `FileIndex::open` returns the exact original 2-collection index!

3. **`crates/loader-json/src/index.test.rs`:**
   - `json_loader_build_to_cache_and_build_into_cache`:
     - Exercise `JsonLoader::build_to_cache` and `JsonLoader::build_into_cache` with typed fields + relations + `auto_fts(false)`.

4. **`crates/cli/src/runner.test.rs`:**
   - `open_or_build_cancellable_stops_rebuild_and_preserves_cache`:
     - Verify cancelling the `CancelToken` passed to `OpenedWorkspace::open_or_build_cancellable` returns `Err(RunError::Cancelled)` and leaves any preexisting cache directory intact with zero `.build-*` dirs.

---

## 4. Mandatory Validation Suite

Run all commands in `../obj-integration-streaming-build-to-cache` with `set -euo pipefail`:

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

---

## 5. Release Benchmark Protocol (`--save-cache` vs `--build-to-cache`)

Build release binaries:
```bash
cargo build --release -p obj-loader-json --example bench_musenalm_json --example bench_amazon_reviews --locked --offline
```
Measure peak RSS with `/usr/bin/time -f %M` (KiB). Run **1 warmup + 3 alternating measured runs** per configuration (using fresh temp cache dirs per run and removing them afterward). Save raw samples and medians to `docs/ai/generated/streaming-build-to-cache.json` and summarize in the Implementation Report:

1. **Amazon Reviews 1M (FTS enabled):**
   - `--save-cache DIR` (`build_ms`, `save_ms`, `build_ms + save_ms`, peak RSS) vs `--build-to-cache DIR` (`build_to_cache_ms`, `query_pass_ms`, peak RSS).
   - Verify 6/6 exact counts and page sizes.
2. **Amazon Reviews 1M (`--no-fts`):**
   - `--no-fts --save-cache DIR` vs `--no-fts --build-to-cache DIR`.
   - Verify 4/4 exact counts and page sizes.
3. **Musenalm (7 collections, 148,486 files):**
   - `--legacy-only --save-cache DIR` (`build_ms`, `save_total_ms`, `build_ms + save_total_ms`, peak RSS) vs `--legacy-only --build-to-cache DIR` (`build_to_cache_ms`, `query_pass_ms`, peak RSS).
   - Verify 150/150 exact counts and `all_page_sizes_ok == true`.
4. **Verify Target Thresholds (Section 1):**
   - Amazon 1M FTS `--build-to-cache` peak RSS `<= 680 MiB` and faster total wall time than `build_ms + save_ms` (`<= 2,100 ms`).
   - Amazon 1M no-FTS `--build-to-cache` peak RSS `<= 620 MiB`.
   - Musenalm `--build-to-cache` peak RSS `<= 220 MiB`.

---

## 6. Non-Goals

- Do **not** replace `FileTable` / `routes.paths` during build or rewrite `assemble_manifest_bytes` to stream to disk (separate optional follow-up if `< 500 MiB` Amazon build RSS is ever needed).
- Do **not** change `LiveBuild` or in-memory `FileCollection::build` behavior.
- Do **not** change any on-disk format version (`manifest.bin` v12, `seg_*.idx` v8, `tombstones.bin` v1, `JsonLoader` config v3).
- Do **not** add any new `unsafe` blocks or modify `docs/human/`.

## Promotion decision pending

The prescribed publication sequence replaces tombstones.bin before manifest.bin.
Opening the old manifest with a different segment count then fails the existing
tombstone count check. An indexed rebuild also replaces each collection manifest
and cleans old segments while the old index.bin still addresses those directories.
An I/O error or crash between these operations can expose a mixed generation.

Choose the specified sequence with a documented commit-time failure window, or
authorize a different publication design to guarantee crash-atomic replacement.
Staging and cancellation before promotion can preserve the previous cache in
either design. The public guarantee, cleanup and promotion code depend on this choice.

Base ce70354b1a. The uncommitted Step 1 staging prototype is in
../obj-integration-streaming-build-to-cache on integration/streaming-build-to-cache.
The shared manifest encoder, staged segment writes and duplicate-ID reader compile.
All 25 existing persistence tests passed. No task commits have been pushed.
Resume Step 1 promotion when the user selects the required guarantee.
Decision 2026-12-04: use specified promotion sequence and document its crash window.

## Implementation report

Completed 2026-12-04. Task `streaming-build-to-cache` was implemented directly on
`integration/streaming-build-to-cache` in commit `21c90773b0`, from base `ce70354b1a`.
The integration worktree is `../obj-integration-streaming-build-to-cache` and is retained for
the merge decision. There were no subordinate branches or worktrees.

### Implementation and publication

Workers serialize sealed segments in parallel into private staging directories and release the
segment buffers after each write. Disk IDs start above the largest existing segment ID. Duplicate
ID checks use compact hash and physical-position pairs and read individual staged rows to
resolve collisions. The ordinary and staged save paths share manifest encoding. Successful
collection and index builds return reopened mmap-backed data, including non-monotonic ordering
tables. JsonLoader exposes both paths, and CLI cold builds and rebuilds use cancellable staging.

Streaming defaults to at most six workers. Callers can override this with
`BuildOptions::max_workers`. Registering file metadata during discovery, reusing parent path
prefixes, keeping each worker's read/parse/encode work on one thread and releasing completed
build state reduced allocator pressure enough to meet the process RSS targets. A directory
handle guards staging cleanup and segment ID allocation against overlapping writers without
adding files. Validation ran on Linux. Windows directory sharing was not exercised.

**Crash window during promotion.** Before promotion, failure or cancellation discards staging and
preserves the previous cache. Promotion installs segments, replaces each collection's
`tombstones.bin` before its `manifest.bin`, and replaces `index.bin` after the collection
manifests. A crash or I/O error between those replacements can leave old and new metadata
visible together. An old collection manifest can reject a new tombstone segment count. An old
index can address collections already promoted to the new generation. Recovery can require a
rebuild. This is the user-approved sequence used by the existing save paths. The original disk
layout and format versions are preserved.

### Validation

All eight commands in section 4 passed on the integration result. The all-feature workspace
ran 479 tests. The minimal core and CLI configurations ran 187 and 38 tests, respectively.
All six doc tests passed. The added coverage includes staging cleanup after a spill, giant-file
repacking, duplicate IDs, heap/mmap parity, conflicting writers, index relations, JSON loader
wrappers and CLI cancellation. In a separate CLI process, SIGINT during a rebuild after its
first staged segment returned status 130. Every original cache file compared byte-for-byte
equal, no staging directory remained, and the previous cache reopened.

### Release measurements

Medians below exclude one warmup and use three measured runs with alternating invocation
order. Wall time covers build and persistence. Peak RSS covers the whole measured process,
including queries in the streaming mode. The comparison mode ran its queries after reopening
in a separate process. Both revisions used the release build and commands in section 5.
The host had 32 logical CPUs, an Intel Core i9-13900K, Linux x86_64 and rustc 1.100.0.
The [raw samples, commands, medians and parity digests](../generated/streaming-build-to-cache.json)
include the separate open measurements and the CPU-affinity comparison.

| Dataset | Build + save | Streaming build | Build + save peak | Streaming peak |
| --- | ---: | ---: | ---: | ---: |
| Amazon 1M, FTS | 2,414.7 ms | 1,968.8 ms | 1,134.7 MiB | 551.9 MiB |
| Amazon 1M, no FTS | 2,109.3 ms | 1,420.1 ms | 800.7 MiB | 516.3 MiB |
| Musenalm, seven collections | 411.1 ms | 559.0 ms | 367.0 MiB | 206.1 MiB |

All specified thresholds passed. Musenalm reopened 148,486 records in 1.49 ms.
Its default streaming build took 148 ms longer while saving 161 MiB at peak. To investigate,
both modes ran again with affinity restricted to the same six performance cores
(`taskset -c 0,2,4,6,8,10`). Build plus save then took 643.3 ms and streaming took 539.6 ms.
The main comparison reflects the defaults a caller receives on the full host.

Counts and page sizes matched for all 150 Musenalm cases and all six FTS and four no-FTS
Amazon cases. A separate diagnostic compared ordered emitted hits on identical source files.
It captured query ID, record ID, ordinal, path, byte range and FileVersion for every hit from
the newly returned streaming collection or index and the conventionally saved and reopened
cache. All 6,153 Musenalm hits, 300 Amazon FTS hits and 200 Amazon no-FTS hits matched.
The six relation cases also matched on all 150 emitted hits and on all six total counts.

### Review follow-up

Replaced the fixed six-worker streaming cap with dynamic worker sizing (`spill_worker_limit` in
`crates/core/src/ingestion/files/build.rs`) derived from available CPUs, Linux host/cgroup
available memory, `auto_fts`, and segment limits (selecting 8 FTS / 16 no-FTS workers on the
32-CPU host), switched the Windows directory writer lock to `FILE_ADD_FILE` +
`FILE_SHARE_READ | FILE_SHARE_DELETE`, added mid-batch `Shared::shutdown` checks for sibling
failures/drops, cleaned up newly created empty cache/index directories on early lock/sink errors,
and made `.build-*` orphan cleanup tolerant of `file_type()` errors. All `fmt`, `clippy`, and
test checks passed (`481` all-feature workspace tests).

Updated paired medians (1 warmup + 3 measured pairs, alternating order):

| Dataset | Build + save | Streaming build (dynamic) | Build + save peak | Streaming peak |
| --- | ---: | ---: | ---: | ---: |
| Amazon 1M, FTS | 2,475.1 ms | 1,867.4 ms (-24.6%) | 1,144.0 MiB | 563.1 MiB (-50.8%) |
| Amazon 1M, no FTS | 2,174.7 ms | 1,283.3 ms (-41.0%) | 808.8 MiB | 535.4 MiB (-33.8%) |
| Musenalm, seven collections | 424.8 ms | 484.8 ms (+14.1%) | 365.8 MiB | 215.0 MiB (-41.2%) |
