# Flatten `FileTable::pages` (`Vec<Arc<Vec<Arc<Source>>>>` → `Vec<Arc<[OnceLock<Source>]>>`)

Eliminate per-file `Arc<Source>` allocations and copy-on-write tail-page clones in `crates/core/src/ingestion/files/`:

- Replace `FileTable::pages: Vec<Arc<Vec<Arc<Source>>>>` with `Vec<Arc<[OnceLock<Source>]>>` (`PAGE = 256`), storing `Source` structs contiguously inline inside append-only slab pages.
- Remove `Arc<Source>` completely from `catalog.rs`, `input.rs`, `live.rs`, and `files.test.rs`.
- Let `input.rs` carry `(usize, Arc<Path>)` + `FileVersion` directly and have `Publisher::opened(file, version)` index `s.files[file]` under its existing mutex (matching `Publisher::failed` and `Publisher::publish`).

## Workflow and branch rules

- Follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`. Never write to `docs/human/`.
- **Reuse the existing integration branch and worktree:** `integration/simplify-index-storage-indirection` at `/home/simon/source/obj-integration-simplify-index-storage-indirection` (currently at `b228c98392`). Do **not** create a second `integration/` branch.
- Do not modify `docs/ai/done/simplify-index-storage-indirection.md`. When complete, move this task document to `docs/ai/done/simplify-file-table-pages.md` with its own `## Implementation report`, commit, and push on `integration/simplify-index-storage-indirection`.
- Never commit or push to `main`.
- Keep every modified/new production function `<= 70` lines and `<= 100` columns.

---

## 1. Flatten `FileTable` in `crates/core/src/ingestion/files/catalog.rs`

**Location:** `crates/core/src/ingestion/files/catalog.rs` (lines 109–161)

1. Replace `FileTable` storage and `PAGE` size:
   ```rust
   /// Append-only fixed pages let snapshots clone page references without per-file `Arc<Source>`
   /// allocations or copy-on-write page copies.
   #[derive(Default, Clone)]
   pub(super) struct FileTable {
       pages: Vec<Arc<[OnceLock<Source>]>>,
       len: usize,
   }

   impl FileTable {
       const PAGE: usize = 256;

       pub fn len(&self) -> usize {
           self.len
       }

       pub fn push(&mut self, file: Source) {
           if self.len.is_multiple_of(Self::PAGE) {
               let mut page = Vec::with_capacity(Self::PAGE);
               page.resize_with(Self::PAGE, OnceLock::new);
               self.pages.push(Arc::from(page));
           }
           assert!(
               self.pages[self.len / Self::PAGE][self.len % Self::PAGE]
                   .set(file)
                   .is_ok()
           );
           self.len += 1;
       }

       pub fn get(&self, i: usize) -> Option<&Source> {
           if i >= self.len {
               return None;
           }
           self.pages[i / Self::PAGE][i % Self::PAGE].get()
       }
   ```
   - `const _: () = assert!(FileTable::PAGE > 0);` (compile-time invariant).
   - Note why `i >= self.len` MUST be checked in `get`: a live snapshot shares the tail `Arc<[OnceLock<Source>]>` page with the builder, so slots at indices `>= snapshot.len` may be initialized later by `push`. Bounding by `self.len` ensures snapshots never observe files registered after the snapshot was cloned.
   - Note why `Vec::with_capacity` + `resize_with` + `Arc::from(page)` is used: avoids placing a `[OnceLock<Source>; 256]` array on the stack.
   - `FileTable::order` (lines 130–154) remains unchanged.

2. Update `Index<usize> for FileTable` (lines 156–161):
   ```rust
   impl std::ops::Index<usize> for FileTable {
       type Output = Source;
       fn index(&self, i: usize) -> &Self::Output {
           self.get(i).unwrap()
       }
   }
   ```
   *(All existing `&self.files[i]` / `self[i].path` / `self[i].placed` / `s.files[file]` call sites work directly on `&Source` with one fewer dereference.)*

---

## 2. Remove `Arc<Source>` from `Publisher` in `crates/core/src/ingestion/files/live.rs`

**Location:** `crates/core/src/ingestion/files/live.rs` (lines 104–137)

1. Change `Publisher::register` to return `Result<Vec<(usize, Arc<Path>)>, Error>`:
   ```rust
   pub fn register(&self, paths: Vec<PathBuf>) -> Result<Vec<(usize, Arc<Path>)>, Error> {
       let mut s = self.state.lock().unwrap();
       if s.state != BuildState::Building {
           return Err(Error::Cancelled);
       }
       let mut routes = self.routes.write().unwrap();
       let mut out = Vec::with_capacity(paths.len());
       for path in paths {
           let path: Arc<Path> = path.into();
           let id = s.files.len();
           if routes.paths.contains_key(&path) {
               return Err(Error::Reader(format!(
                   "duplicate source path {}",
                   path.display()
               )));
           }
           routes.paths.insert(path.clone(), id);
           s.files.push(Source::new(path.clone()));
           out.push((id, path));
       }
       Ok(out)
   }
   ```
2. Change `Publisher::opened` to take `(file: usize, version: FileVersion)` (no `&Source` argument), indexing `s.files[file]` under the existing mutex just like `Publisher::failed` and `Publisher::publish`:
   ```rust
   pub fn opened(&self, file: usize, version: FileVersion) -> Result<(), Error> {
       let mut s = self.state.lock().unwrap();
       if s.state != BuildState::Building {
           return Err(Error::Cancelled);
       }
       s.visible_files += 1;
       let source = &s.files[file];
       source.version.set(version).unwrap();
       source.opened.set(s.revision + 1).unwrap();
       self.advance(&mut s, [file]);
       Ok(())
   }
   ```

---

## 3. Remove `Arc<Source>` from `crates/core/src/ingestion/files/input.rs`

**Location:** `crates/core/src/ingestion/files/input.rs`

1. Drop `catalog::Source` import and replace `Arc<Source>` with `Arc<Path>`:
   ```rust
   pub(super) type SourcesBatch = VecDeque<(usize, Arc<Path>)>;
   type Pending = (usize, Arc<Path>, File, FileVersion);
   ```
2. Update `Loaded` to hold `path: Arc<Path>` and `version: FileVersion` directly:
   ```rust
   /// One opened file and its payload inside the worker's current bounded window.
   pub(super) struct Loaded {
       pub id: usize,
       path: Arc<Path>,
       version: FileVersion,
       span: Span,
   }
   ```
3. Update `Input::record`:
   ```rust
   pub fn record<'a>(&'a self, f: &'a Loaded) -> FileInput<'a> {
       let bytes = match &f.span {
           Span::Buffer(r) => &self.bytes[r.clone()],
           Span::Mapping(m) => m,
       };
       FileInput {
           path: &f.path,
           version: f.version,
           bytes,
       }
   }
   ```
4. Update `Input::read` and `open_source`:
   - Destructure `(id, path, mut file, version)` / `(id, path)`.
   - On `Ok(span)`, push `Loaded { id, path, version, span }`.
   - On `Err(e)` in `read`, pass `path` (moved, no `.clone()` needed!) to `FailedFile::new(path, Some(version), FailureKind::Read, e.to_string(), None)`.
   - In `open_source(id: usize, path: Arc<Path>, publisher: &Publisher) -> Result<Option<Pending>, Error>`:
     - `File::open(&path)`
     - On `Ok((file, version))`: call `publisher.opened(id, version)?;` and return `Ok(Some((id, path, file, version)))`.
     - On `Err(error)`: pass `path` (moved, no `.clone()` needed!) to `FailedFile::new(path, None, FailureKind::Open, error.to_string(), None)`.

---

## 4. Tests in `crates/core/src/ingestion/files/files.test.rs`

1. In `file_table_orders_normalized_siblings_and_parent_components` (line 678):
   Change `table.push(Arc::new(source));` to `table.push(source);`.
2. Add a focused unit test `file_table_snapshots_share_pages_without_exposing_later_entries`:
   - Create a `FileTable`, push 2 entries, clone `let snapshot = table.clone();`.
   - Push enough additional entries into `table` to cross at least one page boundary (e.g., total `260` entries).
   - Assert:
     - `snapshot.len() == 2` and `snapshot.get(2).is_none()` (later entries in the shared tail page are hidden by `snapshot.len()`).
     - `std::ptr::eq(&snapshot[0], &table[0])` and `std::ptr::eq(&snapshot[1], &table[1])` (zero COW page copies; `Source` identity preserved).
     - Setting `table[0].placed` is visible through `snapshot[0].placed`, and `table[259]` is readable on `table` while `snapshot.get(259).is_none()`.

---

## Validation and Benchmarks

1. **Static & test gates:**
   - `cargo fmt --check`
   - `cargo clippy --workspace --all-targets -- -D warnings`
   - `cargo clippy --workspace --all-targets --all-features -- -D warnings`
   - `cargo clippy -p obj-core --all-targets -- -D warnings`
   - `cargo test --workspace`
   - `cargo test --workspace --all-features`
   - `cargo test -p obj-core --lib`
   - Confirm zero remaining occurrences of `Arc<Source>` or `Arc::make_mut` in `crates/core/src`.
   - Confirm every modified production function in `crates/core/src` stays `<= 70` lines and `<= 100` columns.

2. **Release benchmarks vs `main` (`f0bd540366`):**
   - Run alternating release benchmarks of `bench_file_ingestion` (`--features file-ingestion`, CPU 0 for 1w rows, CPUs 0,2,4,6 for 4w rows, 1 warm-up + >= 16 alternating pairs) comparing `main` (`f0bd540366`) and the updated branch. Record both timings **and** build allocation counts (`separate 1w build` / `separate 4w build` should show ~4,096 fewer allocations from eliminating per-file `Arc<Source>`).
   - Run `bench_musenalm_json` (fixed performance cores, alternating pairs) against `main` (`f0bd540366`) to confirm zero regressions across the full build + 150-query suite.
   - Investigate any reproducible regression `> 5%` before completing the task.

3. **Completion:**
   - Move this task document to `docs/ai/done/simplify-file-table-pages.md`, append `## Implementation report`, commit, and push on `integration/simplify-index-storage-indirection`.

## Implementation report

Completed `simplify-file-table-pages` on 2026-11-30 on the existing
`integration/simplify-index-storage-indirection` branch. Implementation commit
`45d61c5436` builds on `b228c98392`.

Each shared page holds 256 inline, once-initialized sources. Registration initializes
the next slot and then advances the length. Snapshot lookup checks the snapshot's
own length before accessing the shared slot, including on a partially filled page.
The publisher records open metadata by file ID under the state mutex. Input workers
retain the shared path and descriptor version for pending, loaded, and failed files.

The new regression test clones a two-entry table, appends through entry 259, verifies
both original source addresses and their shared placement, and checks that both a later
entry on the same page and an entry on the next page are hidden from the snapshot.

### Validation

- `cargo fmt --check` passed.
- `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo clippy --workspace --all-targets --all-features -- -D warnings`, and
  `cargo clippy -p obj-core --all-targets -- -D warnings` passed.
- `cargo test --workspace` and `cargo test --workspace --all-features` each passed
  139 core tests, 6 loader tests, and 5 doctests. `cargo test -p obj-core --lib`
  passed 106 tests.
- The two prohibited source patterns have zero matches in `crates/core/src`.
  Modified production functions satisfy the 70-line and 100-column limits.

### Release benchmarks

Compared the saved release binaries for main at `f0bd540366` with the updated branch,
using the same worktree fixture paths, Cargo.lock, Rust 1.100.0 and Intel Core i9-13900K.
This comparison includes the preceding storage indirection changes.

```sh
cargo build --locked --release --features file-ingestion --example bench_file_ingestion --example bench_slot_intersections
cargo build --locked --release -p obj-loader-json --example bench_musenalm_json
```

Each series used a warm-up pair and alternated the order of the measured pairs. The
file fixture contains 4,096 records of 64 bytes. One-worker rows used CPU 0, and
four-worker rows used CPUs 0,2,4,6, with 24 measured pairs for each affinity.
Each file invocation contributed its median internal sample. Musenalm ran eight
measured pairs on CPUs 0,2,4,6,8,10,12,14 over 148,486 records. Timings are
medians in microseconds for file ingestion and milliseconds for Musenalm. Musenalm
build time sums the seven collection build times.

| Build allocations | Main | Integration | Difference |
| --- | ---: | ---: | ---: |
| packed 1w | 12461 | 12458 | -3 |
| packed 4w | 12499 | 12496 | -3 |
| separate 1w | 33227 | 29155 | -4072 |
| separate 4w | 33745 | 29673 | -4072 |

For separate files, both worker counts saved 4,072 allocations per build. The fixture
needs 16 pages of 256 slots versus four old pages of 1,024 slots. Fewer per-file
allocations account for the reduction, with page construction offsetting part of it.

| Measurement | Main | Integration | Change |
| --- | ---: | ---: | ---: |
| packed 1w build | 1766.500 | 1734.500 | -1.8% |
| packed 1w scan Locator | 680.500 | 687.000 | +1.0% |
| packed 1w scan Bytes | 945.500 | 923.500 | -2.3% |
| packed 1w all Bytes | 465.000 | 467.000 | +0.4% |
| separate 1w build | 10013.000 | 10860.500 | +8.5% |
| separate 1w scan Locator | 4213.500 | 4211.000 | -0.1% |
| separate 1w scan Bytes | 4431.500 | 4400.500 | -0.7% |
| separate 1w all Bytes | 3878.500 | 3850.000 | -0.7% |
| packed 4w build | 1407.500 | 1438.000 | +2.2% |
| packed 4w scan Locator | 360.000 | 354.500 | -1.5% |
| packed 4w scan Bytes | 561.500 | 526.000 | -6.3% |
| packed 4w all Bytes | 321.500 | 322.000 | +0.2% |
| separate 4w build | 4491.000 | 4496.500 | +0.1% |
| separate 4w scan Locator | 2431.500 | 2370.000 | -2.5% |
| separate 4w scan Bytes | 2565.500 | 2501.500 | -2.5% |
| separate 4w all Bytes | 3999.500 | 3934.500 | -1.6% |
| Musenalm build, seven collections (ms) | 459.100 | 440.899 | -4.0% |
| query_pass_ms | 3137.347 | 3062.027 | -2.4% |
| total_ms | 3598.055 | 3502.587 | -2.7% |
| Q035 | 0.012 | 0.011 | -9.8% |
| Q046 | 0.079 | 0.074 | -7.0% |
| Q052 | 0.933 | 0.907 | -2.8% |
| Q126 | 0.187 | 0.194 | +3.8% |
| Q134 | 1.040 | 1.001 | -3.8% |
| Q141 | 2.213 | 2.146 | -3.0% |
| Q150 | 1.430 | 1.555 | +8.7% |

### Timing follow-up

The separate-file, one-worker build measured 8.5% slower in the first series. Repeated
the CPU-0 benchmark with 30 measurements per revision, balancing all six execution
orders among main, the previous integration tip, and the updated branch. Separate-file
build medians were 10.301 ms, 10.028 ms, and 10.746 ms respectively. The updated
branch was 4.3% slower than main by those medians and 7.2% slower than the previous
integration tip. The median of within-round differences versus main was +2.2%.
The allocation savings therefore did not translate into a faster single-worker build
on this fixture.

Across both eight-pair Musenalm series, all 150 queries had identical match, emitted,
and candidate counts on both revisions. Page-size checks passed. Both revisions retained
the existing Q020 and Q027 count differences against the historical manifest. The second
series measured a 1.0% faster total collection build and a 0.5% faster full query pass.
Q150 was the only query with a median slowdown above 5% in both full-suite series.

Q150 measured 1.430 versus 1.555 ms in the full suite, then 1.213 versus 1.634 ms
on repeat. Both revisions scanned 477 candidates and opened 477 files. Cumulative
scan-worker time was slightly lower on integration in both comparisons. To isolate
repeat execution, ran the same benchmark with a temporary manifest alternating Q047
and Q150 on the original fixtures. Each of six measured runs per revision discarded
eight warm queries of each kind and timed 64 more. Q150 medians were 1.341 ms on main,
1.334 ms before this follow-up, and 1.247 ms after it. Q047 medians were 0.624,
0.574, and 0.618 µs respectively. Q150's slowdown was specific to its full-suite
measurements here. The timing data do not establish its cause.

No subordinate worktrees were created. The integration worktree remains at
`/home/simon/source/obj-integration-simplify-index-storage-indirection` for merge review.
