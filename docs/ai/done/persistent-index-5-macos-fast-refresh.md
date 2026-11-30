# Milestone 5: Fast macOS `refresh()` (`getattrlistbulk`), racy-edit guard, and 2-tier content hash

Accelerate `JsonLoader::discover_metadata` on macOS using `getattrlistbulk(2)` (fetching `(name, len, mtime, crtime)` for 148,486+ files with zero per-file `File::open()` calls), add the racy-edit `mtime >= saved_at` guard, and add an optional 2-tier content fingerprint so `touch`/`git checkout` never re-parses unchanged bytes.

Read `docs/ai/README.md`, `docs/ai/goals/persistent-incremental-index.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md` before starting. Never write to `docs/human/`.

---

## 1. Branch, worktree, and TigerStyle rules

- **Reuse existing integration branch and worktree:** `integration/persistent-incremental-index` at `../obj-integration-persistent-incremental-index` (continuing directly on top of Milestone 4's pushed commit). Do **not** create a new `integration/` branch.
- **Prerequisite:** Milestone 4 (`persistent-index-4-disk-mmap.md`) must be completed and approved by the user first.
- **Mandatory TigerStyle rules:**
  - Hard **70-line limit per function** (signature through closing `}` after `cargo fmt`).
  - **≥ 2 meaningful assertions per function** plus compile-time assertions for buffer/struct bounds.
  - Comment every struct/enum, every `unsafe` FFI call, and every macOS ABI gotcha (`docs/human/coding_style.md`).
  - All tests in separate `.test.rs` files.
  - **Zero new external crate dependencies** (`libc` is already in the workspace; add `libc` to `crates/loader-json/Cargo.toml` under `[target.'cfg(target_os = "macos")'.dependencies]` using the workspace/locked version already in `Cargo.lock`!).
- **Stop after Milestone 5:** Commit and push `docs/ai/done/persistent-index-5-macos-fast-refresh.md`, then **STOP and present the final end-to-end report for merge review**.

---

## 2. Part A: macOS `getattrlistbulk(2)` in `obj-loader-json`

Create `crates/loader-json/src/discovery_macos.rs` gated by `#[cfg(target_os = "macos")]` (wired in `crates/loader-json/src/discovery.rs`).

### 2.1 Exact `getattrlistbulk(2)` attributes and buffer rules

- Buffer size: `const BULK_BUFFER_BYTES: usize = 128 * 1024;` (128 KiB reusable `Vec<u8>` across directories, aligned to 8 bytes via `Vec<u64>` of length `BULK_BUFFER_BYTES / 8` so `u32`/`u64`/`timespec` reads are naturally aligned, while still reading fields safely with `from_ne_bytes`!).
- Open each directory with `O_RDONLY | O_DIRECTORY | O_CLOEXEC` (`CString` path). Close the FD via a tiny RAII `OwnedFd` (from `std::os::fd::OwnedFd` — zero FD leaks!).
- Configure `libc::attrlist`:
  ```rust
  let mut attrlist = libc::attrlist {
      bitmapcount: libc::ATTR_BIT_MAP_COUNT as u16,
      reserved: 0,
      commonattr: libc::ATTR_CMN_RETURNED_ATTRS
          | libc::ATTR_CMN_NAME
          | libc::ATTR_CMN_ERROR
          | libc::ATTR_CMN_OBJTYPE
          | libc::ATTR_CMN_CRTIME
          | libc::ATTR_CMN_MODTIME,
      volattr: 0,
      dirattr: 0,
      fileattr: libc::ATTR_FILE_DATALENGTH,
      forkattr: 0,
  };
  ```
- **CRITICAL macOS ABI GOTCHAS (verify every single one!):**
  1. **Exact attribute order in returned entry buffer** (defined by Apple `getattrlist(2)` man page — attributes ALWAYS appear in bit-order within `commonattr`, then `volattr`, `dirattr`, `fileattr`, `forkattr`!):
     - First 4 bytes of every entry: `entry_len: u32` (total byte length of this entry; advance `cursor += entry_len as usize` — NEVER assume tightly packed without respecting `entry_len`!).
     - Second: `returned: libc::attribute_set_t` (5 × `u32` = 20 bytes: `commonattr`, `volattr`, `dirattr`, `fileattr`, `forkattr`). **ALWAYS check bits in `returned` before reading each subsequent field!**
     - Third (if `returned.commonattr & ATTR_CMN_NAME != 0`): `attrreference_t` (`dataoffset: i32`, `length: u32`, 8 bytes). The NUL-terminated UTF-8 filename starts at `(offset_of_attrref_field_in_entry + dataoffset)` with length `length` (strip trailing NUL bytes!).
     - Fourth (if `returned.commonattr & ATTR_CMN_ERROR != 0`): `entry_err: u32` (4 bytes). If `entry_err != 0`, return `Err(Error::Reader(...))` for that directory entry.
     - Fifth (if `returned.commonattr & ATTR_CMN_OBJTYPE != 0`): `obj_type: u32` (`libc::fsobj_type_t`: `VREG = 1`, `VDIR = 2`, `VLNK = 5`).
       - Skip symlinks (`obj_type != VREG && obj_type != VDIR`) — matching portable `discovery::walk` which skips symlinks!
     - Sixth (if `returned.commonattr & ATTR_CMN_CRTIME != 0`): `timespec` (`tv_sec: i64`, `tv_nsec: i64` on 64-bit macOS, 16 bytes) → convert to `Option<SystemTime>`.
     - Seventh (if `returned.commonattr & ATTR_CMN_MODTIME != 0`): `timespec` (16 bytes) → convert to `SystemTime`.
     - Eighth (if `returned.fileattr & ATTR_FILE_DATALENGTH != 0`): `data_len: i64` (`off_t`, 8 bytes; present ONLY for regular files `VREG`, absent for directories `VDIR`!).
  2. **Loop termination:** Call `libc::getattrlistbulk(fd.as_raw_fd(), &mut attrlist, buf.as_mut_ptr().cast(), buf_len, 0)` in a loop until it returns `0` (end of directory). If `< 0`, convert `io::Error::last_os_error()` into `Error::Reader(...)`.
  3. **Timestamp conversion helper (`timespec_to_system_time`):** Handle both non-negative and negative `tv_sec` safely (before `UNIX_EPOCH` via `UNIX_EPOCH.checked_sub(...)`, at/after `UNIX_EPOCH` via `UNIX_EPOCH.checked_add(...)`) and validate `0 <= tv_nsec < 1_000_000_000`.
  4. **Extension matching & recursion:** Match `self.extensions` identically to `discovery::walk` (case-sensitive suffix check after last `.`), and if `obj_type == VDIR && recursive`, push `dir.join(name)` onto `directories` stack!
  5. **Parity guarantee:** Return the exact same `Vec<DiscoveredFile>` set (paths, `len`, `modified`, `created`) as `discovery::walk` + `fs::metadata` on macOS!

### 2.2 Wire into `JsonLoader::discover_metadata` (`crates/loader-json/src/lib.rs`)

- Override `discover_metadata(&self)` on `impl FileLoader for JsonLoader`:
  - On `#[cfg(target_os = "macos")]`: run `discovery_macos::walk_metadata(...)` inside `tokio::task::spawn_blocking`.
  - On all other OSes (Linux, Windows): run `discovery::walk_metadata(...)` (portable `read_dir` + `fs::metadata`) inside `tokio::task::spawn_blocking`.
  - *(This also speeds up Linux/Windows slightly over the default `discover` channel round-trip because it avoids channel batching when only metadata is needed!)*

---

## 3. Part B: Racy-edit guard (`mtime >= saved_at`)

In `crates/core/src/ingestion/files/delta.rs` (inside `FileCollection::refresh`):

- Read `let saved_at = self.saved_at();` (persisted in `manifest.bin` in Milestone 4, and also recorded as `Some(SystemTime::now())` at the completion of every `build` / `apply_changes`!).
- During `refresh()` comparison for an active file with matching `(existing.len, existing.modified) == (disc.len, disc.modified)`:
  - **Racy check:** If `saved_at.is_some_and(|t| disc.modified >= t)`:
    - Treat the file as **potentially dirty** (cannot trust `(len, mtime)` alone because it was modified within the same timestamp tick as the snapshot!).
    - Route it through the 2-tier content-hash check (Part C) — or directly to `mutation.updated` if no hash is present.
  - Otherwise (`disc.modified < saved_at`): guaranteed unchanged → **skip `File::open()` completely!**

---

## 4. Part C: 2-tier content hash (avoid re-indexing touched-but-identical files)

### 4.1 Capture a fast 64-bit content hash during ingestion (for free!)

- While `Input::read` (`crates/core/src/ingestion/files/input.rs`) already has the file's `bytes: &[u8]` in RAM, compute a fast 64-bit content fingerprint `content_hash: u64` (using the same FNV-1a / 64-bit hash helper, or xxHash-style word loop — zero new dependencies; takes < 0.2 ns/byte in L1 cache, ~1 ms across all 148,486 Musenalm files!).
- Store `pub(crate) content_hash: Option<u64>` on `Source` (via `OnceLock<u64>` or inside `FileVersion` — **keep `FileVersion` public fields clean** by storing `content_hash: OnceLock<u64>` on `Source` and persisting it in `manifest.bin` alongside each file's metadata, bumping manifest format version or adding a `content_hash: u64` + `has_hash: u8` field in `manifest.bin`!).

### 4.2 Fast-path metadata-only update in `refresh()`

During `FileCollection::refresh`:
- When an existing indexed file has `disc.len == existing.len` AND **either** `disc.modified != existing.modified` (e.g., `touch` or `git checkout`) **or** `disc.modified >= saved_at` (racy edit):
  - Open that candidate file (only the few dirty/racy files, NEVER the 148k clean files!), read its bytes, compute `new_hash`, and compare against `existing.content_hash`:
    - **If `new_hash == existing_hash`:** the bytes did NOT change! Do **not** tombstone, do **not** re-parse JSON, do **not** build a delta segment! Simply update the file's recorded `FileVersion` (`modified`, `created`) in the catalog (via snapshot-safe tail detach / `FileCatalog` metadata update) and count it in `RefreshSummary.files_metadata_only`!
    - **If `new_hash != existing_hash` (or `disc.len != existing.len`):** push to `mutation.updated` for full re-indexing into a delta segment!
- Add `pub files_metadata_only: u64` to `RefreshSummary` (default `0`).

---

## 5. Exhaustive tests

Create `crates/loader-json/src/discovery_macos.test.rs` (wired under `#[cfg(all(test, target_os = "macos"))]`) and add cross-platform refresh tests in `crates/core/src/ingestion/files/delta.test.rs` & `persist.test.rs`:

1. **macOS `getattrlistbulk` exact parity test (`#[cfg(target_os = "macos")]`):**
   - Create a fixture directory with flat files, nested subdirectories (`recursive = true` and `false`), multiple extensions, non-matching extensions, empty files (`0` bytes), non-empty files, symlinks to files and symlinks to directories (including symlink cycles!), and > 2,000 files (forcing multiple 128 KiB `getattrlistbulk` buffer refills!).
   - Compare `discovery_macos::walk_metadata` output (sorted by path) against portable `discovery::walk_metadata`: assert **exact equality** of every path, `len`, `modified`, and `created`!
2. **Racy-edit guard test (all platforms):**
   - Build and save a collection; explicitly set a file's `mtime` equal to `collection.saved_at()` while modifying its bytes to the **same byte length** (same `len`, same `mtime`!).
   - Call `refresh()`: assert the racy file IS detected, re-indexed, and searchable under its new content!
3. **2-tier content hash test (`touch` without byte change, all platforms):**
   - Build and save a collection; update a file's `mtime` forward by +10 seconds without changing its bytes.
   - Call `refresh()`: assert `files_metadata_only == 1`, `files_updated == 0`, `records_added == 0`, `records_deleted == 0`, `segments_added == 0`, and `deleted_records() == 0`!
   - Call `refresh()` a second time: assert `files_unchanged == N`, `files_metadata_only == 0`, and **zero** files opened!
4. **End-to-end persisted lifecycle (`open_or_build` → `refresh` → `save` → `open_or_build`):**
   - Build 100 JSON files, `save(cache_dir)`.
   - Modify 2 files, touch 2 unchanged files, add 1 file, delete 1 file on disk.
   - `open_or_build` → `LoadedFromCache`, then `refresh()` → assert `files_unchanged == 95`, `files_metadata_only == 2`, `files_updated == 2`, `files_added == 1`, `files_removed == 1`, and only 5 files opened total (2 touched + 2 modified + 1 added)!
   - `save(cache_dir)` → reopen via `open_or_build` → assert 100% query & byte-delivery parity!

---

## 6. Validation and benchmarks

Run all repository validation commands in `../obj-integration-persistent-incremental-index`:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test --workspace --doc --all-features --locked --offline
```

Verify every new/modified function is ≤ 70 lines.

**Release benchmarks (Musenalm 148,486 JSON files, warm cache, 3+ runs median, recording OS/CPU/rustc/RSS):**
1. **End-to-end startup + freshness check:**
   - Cold full build (`FileCollection::build`)
   - Persisted `open_or_build()` (`LoadedFromCache` via `mmap`)
   - `open_or_build()` + `refresh()` with 0 changes (compare Linux portable vs macOS `getattrlistbulk(2)` if run on macOS, or note clearly if benchmarked on Linux and provide exact macOS reproduction command!)
   - `open_or_build()` + `refresh()` after editing 10 files + `save()`
   - `open_or_build()` + `refresh()` after `touch`ing 50 unchanged files (verifying 0 tombstones and 0 delta segments!)
2. **Full 150-query `bench_musenalm_json`** on `open_or_build` (`mmap`) vs fresh build (`Flat` + `Packed`), confirming 150/150 page sizes and 148/150 expected counts.

---

## 7. Milestone 5 Final Check-In Gate (STOP FOR MERGE REVIEW)

1. Move this task to `docs/ai/done/persistent-index-5-macos-fast-refresh.md`, append the `## Implementation report` with full validation results, end-to-end startup/refresh/query benchmark tables across Milestones 1–5, and function line counts, commit, and push on `integration/persistent-incremental-index`.
2. Verify all subordinate subtask worktrees (if any) are removed and the integration worktree `../obj-integration-persistent-incremental-index` is clean and pushed.
3. **STOP and report the completed 5-milestone integration branch to the user for merge review** (never merge into or commit onto `main`).

---

## Implementation report

### Metadata

- **Task ID:** `persistent-index-5-macos-fast-refresh`
- **Completed:** 2026-11-30
- **Base commit (Milestone 4 tip):** `59dfba133f`
- **Roadmap base commit (`main`):** `9b44f8e3d1`
- **Integration branch:** `integration/persistent-incremental-index`
- **Contributing commits (before this report commit):**
  - `5a6fa6e0cf` — `Implement macOS getattrlistbulk discovery, racy-edit guard, and 2-tier content hash`
  - `94366b69e4` — `Add Milestone 5 tests for getattrlistbulk parser, racy-edit guard, and 2-tier refresh` (subtask branch `task/persistent-index-5-macos-fast-refresh/tests`, merged at `dcc545443f`)
  - `0dec355ac4` — `Add --m5-bench mode to bench_musenalm_json` (subtask branch `task/persistent-index-5-macos-fast-refresh/bench`, merged at `5ad89858d3`)
  - `5c0ea5d06a` — `Fix clippy lints in build::parse and persist_codec::content_hash_64`

### Summary of Changes

1. **Part A — macOS `getattrlistbulk(2)` & portable parallel `walk_metadata` (`crates/loader-json/`):**
   - Added `[target.'cfg(target_os = "macos")'.dependencies] libc = "=0.2.191"` to `crates/loader-json/Cargo.toml` and updated `Cargo.lock` offline using the already-locked `libc 0.2.191` crate (zero new external dependencies).
   - Created pure-Rust, zero-`unsafe` `crates/loader-json/src/discovery_macos_parse.rs` (compiled on macOS and under `#[cfg(test)]` on all platforms) implementing `parse_bulk_buffer`, `parse_single_entry`, and pre-epoch-safe `timespec_to_system_time`.
   - **Verified macOS XNU ABI details directly against Apple `getattrlist(2)` / `getattrlistbulk(2)` man pages and `libc 0.2.191` source:**
     - `ATTR_CMN_ERROR` (`0x2000_0000`) is packed **immediately after `ATTR_CMN_RETURNED_ATTRS`** (and before `ATTR_CMN_NAME`), only when `returned.commonattr & ATTR_CMN_ERROR != 0` — correcting the field order note in Section 2.1 above!
     - `ATTR_CMN_ERROR`, `VREG` (`1`), `VDIR` (`2`), `VLNK` (`5`) are not exported by `libc 0.2.191`, so they are defined explicitly as typed constants alongside compile-time assertions verifying every `libc::ATTR_*` constant and struct size (`attribute_set_t == 20`, `attrreference_t == 8`, `timespec == 16`, `off_t == 8`) on macOS.
     - Apple `getattrlist(2)` aligns all attributes (including 64-bit `timespec` and `off_t`) to **4-byte boundaries**, never 8-byte boundaries; reading via `from_ne_bytes` from `&[u8]` avoids all alignment UB.
   - Created `crates/loader-json/src/discovery_macos.rs` (`#[cfg(target_os = "macos")]`) with a reusable 128 KiB 8-byte-aligned `Vec<u64>` buffer, `O_RDONLY | O_DIRECTORY | O_CLOEXEC` + `OwnedFd` RAII directory descriptor, `EINTR` retry, `ENOENT` skip for concurrently unlinked files, symlink skipping, and single-entry `fs::metadata` fallback if an exotic filesystem omits `MODTIME`/`DATALENGTH`.
   - Added portable parallel `discovery::walk_metadata` (reusing `has_matching_extension` and up to 16 stat worker threads) in `crates/loader-json/src/discovery.rs` and wired `JsonLoader::discover_metadata` in `crates/loader-json/src/lib.rs`.

2. **Part B — Racy-edit guard (`mtime >= saved_at`):**
   - Recorded `saved_at = Some(SystemTime::now())` upon `BuildState::Complete` in `crates/core/src/ingestion/files/live.rs`, upon `commit_file_delta` in `delta.rs`, and upon metadata-only / racy-clean verification in `FileCollection::refresh` (advancing monotonically via wall time captured before `discover_metadata()`).
   - Inside `diff_discovered_files` / `classify_active_file` (`delta.rs`), any active file with matching `(len, modified)` where `saved_at.is_some_and(|t| version.modified >= t)` is routed through 2-tier content-hash verification instead of being blindly skipped.

3. **Part C — 2-tier content hash & metadata-only `refresh()` updates:**
   - Added fast deterministic 4-lane 64-bit `content_hash_64(&[u8]) -> u64` using `as_chunks::<32>()` / `as_chunks::<8>()` in `crates/core/src/ingestion/files/persist_codec.rs`.
   - Captured `content_hash` in `Input::read` (`input.rs`) while file bytes are hot in L1 cache, propagated via `FileExtent` (`build.rs` → `live.rs`) with zero extra mutex acquisitions, stored in `Source.content_hash: OnceLock<u64>` (`catalog.rs`), preserved across `clone_snapshot`, `delta.rs`, and `compact.rs`, and persisted in `manifest.bin` (`MANIFEST_FORMAT_VERSION = 2` in `persist.rs`).
   - Added snapshot-safe page copy-on-write `FileTable::update_versions` in `catalog.rs`, `RefreshSummary.files_metadata_only: u64`, and off-async `verify_hash_candidates` via `tokio::task::spawn_blocking` in `delta.rs` so `touch` / `git checkout` on unchanged bytes updates only `FileVersion` with zero tombstones, zero delta segments, and zero JSON re-parses.

4. **Tests & Benchmarks:**
   - Created `crates/loader-json/src/discovery_macos.test.rs` (7 cross-platform unit tests covering synthetic `getattrlistbulk` buffers, `ATTR_CMN_ERROR`, pre-epoch `timespec`, malformed inputs, and portable `walk_metadata`, plus 1 `#[cfg(target_os = "macos")]` live 2,100+ file kernel parity test).
   - Added `racy_edit_same_len_and_mtime_eq_saved_at_is_detected` and `touch_without_byte_change_updates_metadata_only` to `crates/core/src/ingestion/files/delta.test.rs`, and `persisted_open_refresh_touch_edit_add_delete_save_reopen` to `crates/core/src/ingestion/files/persist.test.rs`.
   - Added `--m5-bench <cache_dir>` and delegated `TimedLoader::discover_metadata` to `JsonLoader::discover_metadata` in `crates/loader-json/examples/bench_musenalm_json/main.rs` (with RAII `RestoreMtimes` drop guard ensuring Musenalm file timestamps are always restored).

### TigerStyle & `unsafe` Audit

- **Milestone 5 diff:** 18 files changed, `+2091 / -48` lines (`59dfba133f..5c0ea5d06a`).
- **Cumulative 5-milestone diff (`9b44f8e3d1..5c0ea5d06a`):** 54 files changed, `+15,323 / -338` lines.
- **Function length (hard limit 70 lines):** **0 functions > 70 lines** across all 16 modified/added Rust files:
  - `crates/core/src/ingestion/files/build.rs`: max `69` (`parse`)
  - `crates/core/src/ingestion/files/catalog.rs`: max `40` (`clone_snapshot`)
  - `crates/core/src/ingestion/files/compact.rs`: max `65` (`rebuild_inline_sources`)
  - `crates/core/src/ingestion/files/delta.rs`: max `59` (`diff_discovered_files`)
  - `crates/core/src/ingestion/files/delta.test.rs`: max `64`
  - `crates/core/src/ingestion/files/input.rs`: max `63` (`read`)
  - `crates/core/src/ingestion/files/live.rs`: max `65` (`publish`)
  - `crates/core/src/ingestion/files/persist.rs`: max `67` (`serialize_segment`)
  - `crates/core/src/ingestion/files/persist.test.rs`: max `65`
  - `crates/core/src/ingestion/files/persist_codec.rs`: max `52` (`content_hash_64`)
  - `crates/loader-json/src/discovery.rs`: max `35` (`walk_metadata`)
  - `crates/loader-json/src/discovery_macos.rs`: max `46` (`handle_parsed_entry`)
  - `crates/loader-json/src/discovery_macos_parse.rs`: max `67` (`parse_single_entry`)
  - `crates/loader-json/src/discovery_macos.test.rs`: max `63`
  - `crates/loader-json/src/lib.rs`: max `32` (`discover`)
  - `crates/loader-json/examples/bench_musenalm_json/main.rs`: max `70` (`run`; max new/modified fn `58`)
- **`unsafe` audit:** Only 4 documented FFI `unsafe` blocks added in `crates/loader-json/src/discovery_macos.rs` (`libc::open`, `OwnedFd::from_raw_fd`, `libc::getattrlistbulk`, `slice::from_raw_parts` over initialized `Vec<u64>`). Zero `unsafe` in `discovery_macos_parse.rs` and all test files.

### Validation Outcomes (Linux x86_64, `rustc 1.100.0`, commit `5c0ea5d06a`)

| Command | Result |
| --- | --- |
| `cargo fmt --all --check` | Passed |
| `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings` | Passed (0 warnings) |
| `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` | Passed (0 warnings) |
| `cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings` | Passed (0 warnings) |
| `cargo test --workspace --all-targets --all-features --locked --offline` | Passed (195 `obj-core` + 14 `obj-loader-json` = **209 tests**) |
| `cargo test --workspace --doc --all-features --locked --offline` | Passed (5 doc tests) |
| `cargo test -p obj-core --no-default-features --locked --offline` | Passed (120 `obj-core` + 3 doc tests) |

*(Note: macOS live `getattrlistbulk(2)` compilation, `macos_getattrlistbulk_matches_portable_walk_metadata` parity test, and macOS APFS benchmark could not be executed in this Linux environment; exact macOS reproduction commands are provided below.)*

### Musenalm Release Benchmarks (148,486 JSON files, Linux x86_64, Intel Core i9-13900K, `rustc 1.100.0`, warm page cache)

Measured on release binary built from `5c0ea5d06a` (1 warmup + 3 runs for `--save-cache`; 1 warmup + 5 runs for `--open-cache`, in-RAM baseline, and `--m5-bench`; all values are medians).

#### 1. Milestone 5 end-to-end startup, freshness, touch-50, and edit-10 (`--m5-bench`, 5-run median)

| Scenario | Median latency | Key invariants verified |
| --- | ---: | --- |
| Cold full build (`FileCollection::build`, `Flat` + `Packed` + `content_hash_64`) | `369.07 ms` | 148,486 files; peak RSS `356.19 MiB` |
| Initial `--save-cache` (manifest v2 + 292 immutable `.idx` segments) | `107.24 ms` | Cache size `77.41 MiB` (`81,166,056 B`) |
| Persisted `open_or_build()` (`LoadedFromCache` via `mmap`, all 7 collections) | **`98.08 ms`** | `contents`: `85.44 ms`; **3.76× faster** than cold build |
| `refresh()` with 0 changes (all 7 collections, Linux parallel `walk_metadata`) | **`144.93 ms`** | `contents`: `128.98 ms`; `148,486` unchanged, **`0` opens**, `0` metadata-only |
| `open_or_build()` + `refresh()` (0 changes, combined startup + freshness) | **`243.01 ms`** | **-34.2%** vs Linux cold build (expected ~5–9× faster on macOS APFS) |
| `refresh()` after `touch`ing 50 unchanged `contents` files | **`116.25 ms`** | **`files_metadata_only = 50`**, `0` loader opens, **`0` segments added**, **`0` deleted records** |
| Incremental edit 10 `contents` files + `save()` | **`1.24 ms` + `51.71 ms`** | `edit_10_opens = 10`; writes only 1 delta `.idx` (`74 → 75`), skips 74 base `.idx` files |

#### 2. Full 150-query `bench_musenalm_json`: `mmap` (`--open-cache`) vs in-RAM fresh build (5-run median)

| Metric | In-RAM fresh build | `mmap` `--open-cache` | Delta |
| --- | ---: | ---: | ---: |
| Startup (`build` vs `open_or_build`) | `369.07 ms` | **`98.76 ms`** | **-73.2% (3.74× faster)** |
| 150-query pass (`query_pass_ms`) | `1901.53 ms` | `1901.62 ms` | +0.005% (exact parity) |
| Indexed 20-query subset (`indexed_20q_ms`) | `13.21 ms` | **`12.84 ms`** | -2.8% |
| FTS 29-query subset (`fts_29q_ms`) | `359.50 ms` | `370.84 ms` | +3.2% |
| Total wall time (`total_ms`) | `2266.47 ms` | **`2004.12 ms`** | **-11.6% (-262.4 ms)** |
| Process peak RSS (`/usr/bin/time -f %M`) | `356.19 MiB` | **`273.67 MiB`** | **-23.2% (-82.52 MiB)** |
| Correctness (`counts_matched` / `all_page_sizes_ok`) | `148/150`, `true` | `148/150`, `true` | Identical to `main` (`9b44f8e3d1`) |

#### 3. Milestones 1–5 Cumulative Summary (`integration/persistent-incremental-index`)

| Milestone | Key Deliverables | Highlight Metric (Musenalm 148,486 files, Linux i9-13900K) |
| --- | --- | --- |
| **M1** ([done](docs/ai/done/persistent-index-1-flat-storage.md)) | `FlatFieldStore`, swappable `FieldBackend`/`FtsBackend`, configurable segment limits, Tokio EOF yield fix | Build `-11%` faster vs `BTree`, `338 → 288` MiB flat layout foundation, `0` regressions |
| **M2** ([done](docs/ai/done/persistent-index-2-tombstones.md)) | Per-segment `Tombstones`, `FileCollection::{Clone, delete_handle, delete_by_id, remove_file}`, snapshot isolation | Remove 1,000 files in `~0.11 ms`, 10% tombstones query parity |
| **M3** ([done](docs/ai/done/persistent-index-3-delta-refresh.md)) | `apply_changes`, `add_file`, `update_file`, `refresh`, `compact`, file-less `add`/`add_record` | Update 10 files in `1.1 ms` (`10` opens), selective `compact()` skips clean base segments |
| **M4** ([done](docs/ai/done/persistent-index-4-disk-mmap.md)) | `FlatBytes::Mapped` (`FlatFieldStore` + `Packed` FTS), `seg_<id>.idx`, atomic `tombstones.bin`/`manifest.bin`, `save`/`open_or_build` | `76.1 MiB` on disk, `91.4 ms` reopen (`3.9×` faster), `-82 MiB` (-23%) peak RSS, query parity |
| **M5** *(this report)* | macOS `getattrlistbulk(2)`, portable parallel `walk_metadata`, `mtime >= saved_at` racy guard, 4-lane `content_hash_64` + `files_metadata_only` | `144.9 ms` no-op refresh (`0` opens), `50` touched files = `0` tombstones/`0` delta segments, `209` unit + `5` doc tests passing |

### macOS Verification & Benchmark Commands (for local macOS run)

```bash
# 1. Verify zero warnings + live getattrlistbulk(2) 2,100+ file parity test on macOS
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test -p obj-loader-json macos_getattrlistbulk_matches_portable_walk_metadata -- --nocapture

# 2. Run release benchmarks on Musenalm (macOS APFS)
cargo build --release --locked --offline -p obj-loader-json --example bench_musenalm_json
CACHE_DIR=$(mktemp -d)
./target/release/examples/bench_musenalm_json --save-cache "$CACHE_DIR"
/usr/bin/time -l ./target/release/examples/bench_musenalm_json --open-cache "$CACHE_DIR"
./target/release/examples/bench_musenalm_json --m5-bench "$CACHE_DIR"
rm -rf "$CACHE_DIR"
```

### Final Worktree Status & Merge Review Gate

- Subordinate Milestone 5 subtask worktrees (`../obj-task-persistent-index-5-macos-fast-refresh-tests`, `../obj-task-persistent-index-5-macos-fast-refresh-bench`) are merged and removed after pushing this report.
- Integration worktree `/home/simon/source/obj-integration-persistent-incremental-index` on `integration/persistent-incremental-index` is clean and pushed to `origin/integration/persistent-incremental-index`.
- `main` (`9b44f8e3d1`) is untouched. **Stopped at the Milestone 5 Final Check-In Gate for user review and macOS verification before any merge into `main`.**
