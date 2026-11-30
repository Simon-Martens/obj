# Configure file-backed payload delivery and search metadata

Add configurable payload delivery (`FileDelivery`) and rich search/I/O metadata (`FileQuerySummary`) to `FileCollection::execute` in `obj-core`, while keeping `obj-core` completely filetype-agnostic and avoiding redundant `File::open` calls when candidate scanning already read the record bytes.

Follow all rules in `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`. Never write to `docs/human/`. Do all implementation in an `integration/file-payload-delivery` branch and sibling worktree (`../obj-integration-file-payload-delivery`).

---

## 1. Architecture context (do not violate these boundaries)

- **`obj-core` owns all file I/O; loaders never open files.** `JsonLoader` does not call `File::open`. During ingestion (`crates/core/src/ingestion/files/input.rs`) and candidate scanning (`crates/core/src/ingestion/files/read.rs`), `obj-core` opens files, checks `FileVersion` (`len` and `modified`), reads byte ranges into a reusable 256 KiB `WINDOW` buffer (or maps immutable files via `memmap2::Mmap` on `build_mapped`), and borrows `&[u8]` slices to `FileLoader`.
- **`obj-core` must remain filetype-agnostic.** Payload delivery yields raw `&[u8]` bytes for each record's exact byte range (`hit.range`), never parsed JSON or loader-specific types. A caller or loader wanting logical values (like `Q138`) decodes directly from the delivered `&[u8]` slice without reopening the file.
- **Retain already-read bytes (or `Arc<Mmap>`), never open `File` handles.** Holding `File` handles open across a scan hits OS file-descriptor limits (macOS defaults to 256 FDs) and still requires a second `seek` + `read_exact`. Retaining the already-read bytes in a strictly bounded page-aware structure eliminates both the second `File::open` and the second `read_exact` while capping memory and keeping FD usage at 1 open handle per worker.
- **Preserve the `Send` bound on the `execute` future.** Existing tests (e.g. `parallel_callbacks_borrow_the_same_mapping_and_keep_discovery_order` in `crates/core/src/ingestion/files/files.test.rs`) statically assert that the future returned by `FileCollection::execute` is `Send`. Every local variable held across an `.await` in `execute` must be `Send`.

---

## 2. Exact public API and re-exports

### 2.1 New public types

Define these three types under `#[cfg(feature = "file-ingestion")]` (recommended module: `crates/core/src/query/files.rs`, or a dedicated `crates/core/src/ingestion/files/delivery.rs` re-exported from `crates/core/src/ingestion/files/mod.rs`).

Re-export all three types from **both**:
- `crates/core/src/ingestion/files/mod.rs` (making them available as `obj_core::ingestion::{FileDelivery, FileResult, FileQuerySummary}`), and
- `crates/core/src/lib.rs` under `#[cfg(feature = "file-ingestion")]` (making them available as `obj_core::{FileDelivery, FileResult, FileQuerySummary}`).

Every struct and enum must have a doc comment (`docs/human/coding_style.md`).

```rust
/// Payload delivery mode for [`FileCollection::execute`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FileDelivery {
    /// Emit only record locators and file metadata (`FileHit`), performing zero delivery I/O.
    #[default]
    Locator,
    /// Emit record locators plus the exact `hit.range` bytes (`&[u8]`) for each page hit.
    Bytes,
}

/// One page hit yielded by [`FileCollection::execute`].
///
/// `hit` borrows immutable catalog metadata for the collection lifetime `'a` so callers may
/// collect `FileHit<'a>` values across the callback. `payload` borrows the exact `hit.range`
/// bytes for the callback lifetime `'b` when [`FileDelivery::Bytes`] is requested, and is
/// `None` when [`FileDelivery::Locator`] is requested.
#[derive(Clone, Copy, Debug)]
pub struct FileResult<'a, 'b> {
    pub hit: FileHit<'a>,
    pub payload: Option<&'b [u8]>,
}

/// Counts, wall timings, and file-I/O counters from a completed [`FileCollection::execute`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileQuerySummary {
    /// Exact total matches across the snapshot, including matches outside the requested page.
    pub total: u64,
    /// Number of hits delivered to the callback (bounded by `offset` and `limit`).
    pub emitted: u64,
    /// Snapshot revision queried (`FileCollection::revision()`).
    pub revision: u64,
    /// Whether this snapshot comes from a completed build (`BuildState::Complete`).
    pub complete: bool,
    /// Total wall-clock duration of `execute` in nanoseconds.
    pub elapsed_ns: u128,
    /// Wall-clock duration in nanoseconds from start of `execute` until the first hit is emitted.
    /// `None` when `emitted == 0`.
    pub first_hit_ns: Option<u128>,
    /// Number of candidate records verified by `FileLoader::scan` during Phase 1.
    pub candidates_scanned: u64,
    /// Number of `File::open` calls performed during Phase 1 candidate scanning.
    pub scan_files_opened: u64,
    /// Number of `File::open` calls performed during Phase 2 payload delivery.
    pub delivery_files_opened: u64,
    /// Total payload bytes delivered from Phase 1 retained bytes/mappings without a Phase 2 read.
    pub payload_bytes_reused: u64,
    /// Total payload bytes read from disk during Phase 2 delivery.
    pub payload_bytes_read: u64,
}
```

### 2.2 Exact `FileCollection::execute` signature

In `crates/core/src/query/files.rs`:

```rust
impl<L: FileLoader> FileCollection<L> {
    /// Execute an owned or `Arc`-shared query with the requested payload delivery mode.
    /// Hits arrive in exact page order.
    pub async fn execute<'a, E>(
        &'a self,
        query: impl Into<Arc<Query<'static>>>,
        delivery: FileDelivery,
        mut emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<FileQuerySummary, ExecuteError<E>>
```

**Critical Rust lifetime requirement (do not change this):**
- `FileResult<'a, 'b>` MUST keep `'a` (borrowing `&'a self`) separate from `'b` (higher-ranked lifetime `for<'b>` on `emit`).
- Why: existing callers such as `crates/loader-json/src/loader.test.rs` (`ids.push(r.hit.id)`) and `crates/loader-json/examples/bench_musenalm_json/main.rs` (`hits.push(r.hit)`) store `r.hit` or `r.hit.id` past the end of the callback (`'a`), while `r.payload` borrows from Phase 1 retained buffers or Phase 2 reusable `read::Reader` windows (`'b`) with zero per-hit heap cloning.
- Never fold `'b` into `'a` or make `'b` a method-level lifetime parameter.

### 2.3 Required invariants on `FileQuerySummary`

1. `emitted == query.limit.unwrap_or(total).min(total.saturating_sub(query.offset.min(total)))`.
2. `revision == self.revision()`.
3. `complete == matches!(self.state(), BuildState::Complete)`.
4. `first_hit_ns`:
   - Start `let started = Instant::now();` at the very beginning of `execute`, before `plan::bind`.
   - Record `first_hit_ns.get_or_insert_with(|| started.elapsed().as_nanos())` immediately **before** invoking `emit(result)` on the first emitted hit (after Phase 2 has loaded the first hit's bytes, if any, matching `Collection::execute_with_diagnostics` in `crates/core/src/query/execute.rs`).
   - Remains `None` when `emitted == 0`.
5. `elapsed_ns = started.elapsed().as_nanos()` immediately before returning `Ok(FileQuerySummary { .. })`.
6. Under `FileDelivery::Locator`:
   - Every emitted `FileResult` has `payload == None`.
   - `delivery_files_opened == 0`, `payload_bytes_reused == 0`, `payload_bytes_read == 0`.
7. Under `FileDelivery::Bytes`:
   - Every emitted `FileResult` has `payload == Some(bytes)` with `bytes.len() as u64 == hit.range.end - hit.range.start`.
   - `payload_bytes_reused + payload_bytes_read == sum(hit.range.end - hit.range.start)` over all emitted hits.
   - When `emitted == 0` (including `query.limit == Some(0)`): `delivery_files_opened == 0`, `payload_bytes_reused == 0`, `payload_bytes_read == 0`.
8. When `emit` returns `Err(err)`, `execute` immediately stops delivering and returns `Err(ExecuteError::Callback(err))` without reading further Phase 2 windows.

---

## 3. Changes to `read.rs` and `workers.rs`

### 3.1 `crates/core/src/ingestion/files/read.rs`

1. Change `const GAP: u64 = 256;` to `pub(crate) const GAP: u64 = 256;` and `pub(super) const WINDOW` / `BATCH` to `pub(crate)` so `query/files.rs` and `scan.rs` use the exact same constants (no duplicated magic numbers).
2. Change `Reader` and `Window` visibility from `pub(super)` to `pub(crate)` (along with `Reader::window` and `Reader::bytes`).
3. Add `files_opened: u64` field to `Reader` (initialized to `0` by `#[derive(Default)]`).
4. Inside `Reader::open`, immediately after `let file = File::open(&source.path)?;` succeeds, increment `self.files_opened += 1;`. Do **not** alter `verify_version` or `Mmap` caching behavior.
5. Add two helper methods on `Reader`:
   ```rust
   /// Return and reset the count of `File::open` calls performed by this reader.
   pub(crate) fn take_files_opened(&mut self) -> u64 {
       std::mem::take(&mut self.files_opened)
   }

   /// Snapshot the record's exact byte slice for delivery reuse.
   /// Mapped collections clone the `Arc<Mmap>` (zero copy); buffered collections copy the slice.
   pub(crate) fn retain(&self, slot: usize) -> RetainedPayload {
       let span = self.spans[slot];
       match span.map {
           Some(i) => RetainedPayload::Mapped {
               map: self.maps[i].clone(),
               range: span.start..span.end,
           },
           None => RetainedPayload::Owned(self.buffer[span.start..span.end].into()),
       }
   }
   ```
6. Define `RetainedPayload` (in `read.rs` or a sibling `retain.rs` module):
   ```rust
   /// Record bytes retained from Phase 1 scanning to avoid reopening the file in Phase 2.
   pub(crate) enum RetainedPayload {
       /// Heap copy of `[loc.start..loc.end]` for a buffered collection.
       Owned(Box<[u8]>),
       /// Zero-copy slice into a shared read-only mapping for `build_mapped`.
       Mapped {
           map: Arc<memmap2::Mmap>,
           range: Range<usize>,
       },
   }

   impl RetainedPayload {
       pub(crate) fn as_slice(&self) -> &[u8] {
           match self {
               Self::Owned(bytes) => bytes,
               Self::Mapped { map, range } => &map[range.clone()],
           }
       }

       /// Heap bytes owned by this retained entry. Shared mappings charge zero heap bytes.
       pub(crate) fn heap_bytes(&self) -> usize {
           match self {
               Self::Owned(bytes) => bytes.len(),
               Self::Mapped { .. } => 0,
           }
       }

       pub(crate) fn is_mapped(&self) -> bool {
           matches!(self, Self::Mapped { .. })
       }
   }
   ```

### 3.2 `crates/core/src/ingestion/files/workers.rs`

1. Change `pub(super) struct Jobs` to `pub(crate) struct Jobs`.
2. Add a small constructor for single-task sequential Phase 2 delivery:
   ```rust
   impl Jobs {
       /// Budget holder for sequential Phase 2 delivery without spawning worker tasks.
       pub(crate) fn single() -> Self {
           Self {
               next: 0.into(),
               len: 0,
               budget: Default::default(),
           }
       }
   }
   ```

---

## 4. Phase 1 (`scan.rs`): bounded page-aware byte retention

### 4.1 Retention constants

Define in `crates/core/src/ingestion/files/scan.rs` (or `retain.rs`):

- `const RETAIN_BYTES_MAX: usize = 8 * 1024 * 1024;` — total per-query retained heap byte budget across workers (8 MiB).
- `const RETAIN_MAPPED_MAX: usize = 4096;` — cap on simultaneously retained `Arc<Mmap>` handles across workers to avoid hitting Linux `vm.max_map_count` on huge mapped collections.
- `const RETAIN_TOPK_MAX: usize = 4096;` — maximum `offset + limit` window size that uses the top-K heap; larger windows fall back to bounded greedy retention.

### 4.2 Retention configuration passed from `query/files.rs` into `scan_files`

```rust
/// How Phase 1 candidate scanning retains matched record bytes for Phase 2 delivery.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RetainStrategy {
    /// Do not retain bytes (`FileDelivery::Locator`, or `query.limit == Some(0)`).
    None,
    /// Retain up to the best `top_k` matches in logical input order (`catalog.ordinal(i)` asc).
    InputOrder { top_k: usize },
    /// Retain up to the best `top_k` matches by computed `(ScalarKey, logical_ordinal)`.
    Computed { top_k: usize, descending: bool },
    /// Retain matched payloads greedily up to the per-worker byte/mapping budget.
    /// Used for `SortRoute::Indexed`, `limit == None`, or `offset + limit > RETAIN_TOPK_MAX`.
    Bounded,
}
```

How `query/files.rs` computes `strategy`:
- If `delivery == FileDelivery::Locator || query.limit == Some(0)` → `RetainStrategy::None`.
- Otherwise compute `top_k = query.limit.and_then(|l| query.offset.checked_add(l)).and_then(|n| usize::try_from(n).ok()).filter(|&k| k > 0 && k <= RETAIN_TOPK_MAX)`:
  - `SortRoute::InputOrder` with `Some(top_k)` → `RetainStrategy::InputOrder { top_k }`
  - `SortRoute::Computed` with `Some(top_k)` → `RetainStrategy::Computed { top_k, descending }` (where `descending = query.sort.as_ref().unwrap().direction == SortDirection::Descending`)
  - All other cases (`SortRoute::Indexed`, `limit == None`, or `offset + limit > RETAIN_TOPK_MAX`) → `RetainStrategy::Bounded`.

### 4.3 Per-worker budget computation

In `scan_files`, after computing `count` (number of job chunks):
- `let active_workers = count.min(self.workers).max(1);`
- `let worker_byte_budget = (RETAIN_BYTES_MAX / active_workers).max(read::WINDOW as usize);`
- `let worker_mapped_budget = (RETAIN_MAPPED_MAX / active_workers).max(64);`

### 4.4 Exact `RetainRank` ordering (do not invert!)

We store retained entries in a Rust `BinaryHeap<HeapEntry>` (which is a **max-heap**, so `peek()` returns the **greatest** item). Therefore `HeapEntry` MUST order **worse** (later-on-page) items as `Ordering::Greater` so `heap.pop()` always evicts the **worst** match!

```rust
/// Rank of a retained candidate. Greater means WORSE (appears later on the output page)
/// so `BinaryHeap::pop` evicts the worst-ranked entry first.
#[derive(Eq, PartialEq)]
enum RetainRank {
    InputOrder {
        logical: usize,
    },
    Computed {
        key: Option<ScalarKey>,
        logical: usize,
        descending: bool,
    },
}

impl Ord for RetainRank {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::InputOrder { logical: a }, Self::InputOrder { logical: b }) => a.cmp(b),
            (
                Self::Computed {
                    key: a,
                    logical: ia,
                    descending,
                },
                Self::Computed {
                    key: b,
                    logical: ib,
                    ..
                },
            ) => {
                // Missing (`None`) sort keys ALWAYS follow present (`Some`) keys regardless of direction.
                // Therefore `None` is worse (Greater) than `Some(_)`.
                let key_ord = match (a, b) {
                    (Some(a), Some(b)) if *descending => b.cmp(a),
                    (Some(a), Some(b)) => a.cmp(b),
                    (None, None) => std::cmp::Ordering::Equal,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (Some(_), None) => std::cmp::Ordering::Less,
                };
                key_ord.then_with(|| ia.cmp(ib))
            }
            _ => unreachable!("all entries in one retainer share one strategy"),
        }
    }
}

impl PartialOrd for RetainRank {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Heap item pairing rank with physical catalog index.
#[derive(Eq, PartialEq)]
struct HeapEntry {
    rank: RetainRank,
    physical: usize,
}
// Implement Ord/PartialOrd comparing `rank`, then `physical`.
```

**Why per-worker top-K is mathematically lossless for the page:**
If a scanned candidate lands in the global top `k = offset + limit` of `certain ∪ pending`, then at most `k - 1` elements precede it globally, so at most `k - 1` elements precede it inside that worker's slice of `pending`. Thus every scanned page hit survives per-worker top-K pruning (as long as the kept hits fit within `worker_byte_budget` and `worker_mapped_budget`).

### 4.5 Exact `Retainer::consider` algorithm (no wasted allocations!)

Inside each worker's scan loop, when `loader.scan(request, window.reader.bytes(j), &mut scratch).await?.0` returns `Some(key)`:

1. Always push `(ordinal, key_clone_or_move)` to `out` (exact `total` and sort keys are never affected by retention).
   - **Note:** For `RetainStrategy::Computed`, if `key` is `Err(_)` (deferred sort-key error), skip retention (the query will fail during Phase 2 sorting anyway). If `key` is `Ok(ref opt_key)`, clone `opt_key` only when the candidate actually enters the retainer.
2. Call `retainer.consider(ordinal, &key, &window.reader, j, &catalog)`:
   - If `RetainStrategy::None`: return immediately.
   - Let `record_len = window.reader.bytes(j).len()`.
   - If `record_len as u64 > read::WINDOW`: return immediately (oversized records are never speculatively retained; Phase 2 will read them under exclusive budget if they land on the page).
   - Determine `new_heap_bytes = if catalog.sources.mapped && record_len > 0 { 0 } else { record_len }` and `new_mapped = usize::from(catalog.sources.mapped && record_len > 0)`.
   - If `new_heap_bytes > byte_budget || new_mapped > mapped_budget`: return immediately.
   - **Branch A (`RetainStrategy::Bounded`):**
     - If `heap_bytes + new_heap_bytes <= byte_budget && mapped_count + new_mapped <= mapped_budget`:
       - Call `let payload = reader.retain(j);`
       - Update `heap_bytes += payload.heap_bytes(); mapped_count += usize::from(payload.is_mapped());`
       - Insert `(ordinal, payload)` into `entries`.
   - **Branch B (`RetainStrategy::InputOrder { top_k }` or `RetainStrategy::Computed { top_k, descending }`):**
     - Build `new_rank` (for `Computed`, if `key` is `Err(_)`, return).
     - **Fast reject before allocating:** If `heap.len() >= top_k` and `heap.peek().is_some_and(|worst| new_rank >= worst.rank)`, return immediately without calling `reader.retain(j)`!
     - If `heap.len() >= top_k`: pop `worst` from `heap`, remove `worst.physical` from `entries`, subtract its `heap_bytes` and `is_mapped()`.
     - Evict worst entries while `heap_bytes + new_heap_bytes > byte_budget || mapped_count + new_mapped > mapped_budget`:
       - If `heap.peek().is_some_and(|worst| worst.rank > new_rank)`:
         - Pop `worst`, remove `worst.physical` from `entries`, subtract its `heap_bytes` and `is_mapped()`.
       - Else:
         - All entries currently in `heap` are strictly better-ranked than `new_rank` and fill the budget; return without retaining `new_rank`.
     - Now `heap.len() < top_k`, `heap_bytes + new_heap_bytes <= byte_budget`, and `mapped_count + new_mapped <= mapped_budget`:
       - Call `let payload = reader.retain(j);`
       - Update `heap_bytes += payload.heap_bytes(); mapped_count += usize::from(payload.is_mapped());`
       - Insert `(ordinal, payload)` into `entries` and push `HeapEntry { rank: new_rank, physical: ordinal }` into `heap`.

### 4.6 `ScanOutput` returned by `scan_files`

```rust
/// Result of one Phase 1 candidate scan pass.
pub(crate) struct ScanOutput {
    pub(crate) verified: Vec<Verified>,
    pub(crate) retained: Vec<HashMap<usize, RetainedPayload>>,
    pub(crate) candidates_scanned: u64,
    pub(crate) files_opened: u64,
}
```

- When `ordinals.is_empty()`, return `ScanOutput` with empty vecs and zero counters without spawning tasks.
- Inside each worker:
  - Increment local `candidates_scanned += 1` once per `loader.scan(...)` invocation.
  - At the end of the worker task, collect `let files_opened = reader.take_files_opened();` and return `(out, retainer.entries, candidates_scanned, files_opened)`.
- In `scan_files`, aggregate `verified`, push each non-empty worker `HashMap` into `retained` (avoiding an extra full-map copy), and sum `candidates_scanned` and `files_opened`.
- Note on `defer == true` in `query/files.rs`: when `defer` triggers a second `scan_files` call for `deferred` hits, append `scan2.verified` to `verified`, extend `retained_maps` with `scan2.retained`, and add `scan2.candidates_scanned` and `scan2.files_opened` to the totals.

---

## 5. Phase 2 (`query/files.rs`): page selection and hybrid delivery

### 5.1 Unify page selection into `page: Vec<usize>`

In `FileCollection::execute`:
1. Compute `total`, `start = query.offset.min(total) as usize`, `count = query.limit.unwrap_or(total).min(total - start as u64) as usize`.
2. Build `page: Vec<usize>` containing the exact `count` physical record indices in final page order (only when `count > 0`):
   - `SortRoute::InputOrder` (dense path): collect `matches.skip(start).take(count)`.
   - `SortRoute::InputOrder` (sparse path): collect `rows.into_iter().skip(start).take(count)`.
   - `SortRoute::Indexed { index }`: `merge::file_page(...)` already returns `Vec<usize>`.
   - `SortRoute::Computed`: run deferred scan if `defer`, sort `ranks`, collect `ranks.into_iter().skip(start).take(count).map(|(_, i)| i)`.
3. Immediately after `page` is built:
   - If `delivery == FileDelivery::Locator || page.is_empty()`:
     - Drop `retained_maps` immediately.
     - For each `ord` in `page`: record `first_hit_ns` if `None`, call `emit(FileResult { hit: self.catalog.hit(ord), payload: None }).map_err(ExecuteError::Callback)?`.
     - Return `Ok(FileQuerySummary { .. })` with `delivery_files_opened: 0`, `payload_bytes_reused: 0`, `payload_bytes_read: 0`.

### 5.2 Extract only page hits from `retained_maps`, then drop everything else

When `delivery == FileDelivery::Bytes && !page.is_empty()`:

```rust
let mut retained: HashMap<usize, RetainedPayload> = HashMap::new();
for &ord in &page {
    for map in &mut retained_maps {
        if let Some(payload) = map.remove(&ord) {
            retained.insert(ord, payload);
            break;
        }
    }
}
// Free all non-page retained bytes and mappings before any Phase 2 disk I/O.
drop(retained_maps);
```

### 5.3 Hybrid chunked delivery loop (exact page order + bounded memory + coalesced reads)

```rust
/// One slot in a bounded Phase 2 delivery window.
enum PageSlot {
    Retained(usize),
    Missing { ordinal: usize, slot: usize },
}
```

Use a small helper function (not a capturing closure, to keep borrow checking trivial):
```rust
fn emit_result<'a, E>(
    catalog: &'a FileCatalog,
    started: Instant,
    first_hit_ns: &mut Option<u128>,
    emit: &mut impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    ordinal: usize,
    payload: Option<&[u8]>,
) -> Result<(), ExecuteError<E>> {
    if first_hit_ns.is_none() {
        *first_hit_ns = Some(started.elapsed().as_nanos());
    }
    emit(FileResult {
        hit: catalog.hit(ordinal),
        payload,
    })
    .map_err(ExecuteError::Callback)
}
```

Then run the Phase 2 loop:
```rust
let mut reader = read::Reader::default();
let jobs = workers::Jobs::single();
let mut chunk_plan = Vec::with_capacity(read::BATCH);
let mut chunk_missing = Vec::with_capacity(read::BATCH);
let mut pos = 0;

while pos < page.len() {
    // Fast path: emit consecutive retained hits immediately with zero Reader overhead.
    while pos < page.len() {
        let ord = page[pos];
        let Some(payload) = retained.get(&ord) else {
            break;
        };
        let bytes = payload.as_slice();
        emit_result(&self.catalog, started, &mut first_hit_ns, &mut emit, ord, Some(bytes))?;
        payload_bytes_reused += bytes.len() as u64;
        pos += 1;
    }
    if pos >= page.len() {
        break;
    }

    // Build one bounded window matching `Reader::window`'s exact BATCH/WINDOW/GAP budget.
    chunk_plan.clear();
    chunk_missing.clear();
    let mut missing_budget = 0u64;
    while pos < page.len() && chunk_plan.len() < read::BATCH {
        let ord = page[pos];
        if retained.contains_key(&ord) {
            chunk_plan.push(PageSlot::Retained(ord));
            pos += 1;
        } else {
            let loc = self.catalog.sources.row(ord).loc;
            let len = loc.end - loc.start;
            let next = missing_budget
                .saturating_add(len)
                .saturating_add(if chunk_missing.is_empty() { 0 } else { read::GAP });
            if !chunk_missing.is_empty() && next > read::WINDOW {
                break;
            }
            let slot = chunk_missing.len();
            chunk_missing.push(ord);
            missing_budget = next;
            chunk_plan.push(PageSlot::Missing { ordinal: ord, slot });
            pos += 1;
        }
    }

    let window = reader
        .window(&self.catalog.sources, &chunk_missing, &jobs)
        .await?;
    assert_eq!(window.count, chunk_missing.len());

    for entry in &chunk_plan {
        match *entry {
            PageSlot::Retained(ord) => {
                let bytes = retained[&ord].as_slice();
                emit_result(&self.catalog, started, &mut first_hit_ns, &mut emit, ord, Some(bytes))?;
                payload_bytes_reused += bytes.len() as u64;
            }
            PageSlot::Missing { ordinal: ord, slot } => {
                let bytes = window.reader.bytes(slot);
                emit_result(&self.catalog, started, &mut first_hit_ns, &mut emit, ord, Some(bytes))?;
                payload_bytes_read += bytes.len() as u64;
            }
        }
    }

    drop(window);
    delivery_files_opened += reader.take_files_opened();
}
```

**Verify every subtle case in this loop:**
- **Empty record (`loc.start == loc.end`):** `len == 0`, `Reader::window` opens and verifies the file, `window.reader.bytes(slot)` returns `&[]`, `payload_bytes_read += 0`. Works for both buffered and `build_mapped`.
- **Oversized record (`len > read::WINDOW`):** When it is the first missing record in `chunk_missing`, `!chunk_missing.is_empty()` is `false`, so it is accepted alone; the next missing record breaks immediately; `Reader::window` acquires the exclusive guard and `Window::drop` frees the oversized buffer right after emission.
- **Multi-record file spanning multiple windows:** `reader` stays alive across `while pos < page.len()` iterations, keeping `reader.current` open when the next window starts in the same file — avoiding redundant `File::open` calls.
- **Stale file mutated between build and Phase 2:** `Reader::window` calls `verify_version` and returns `Err(Error::StaleSource(_))` → `Err(ExecuteError::Query(Error::StaleSource(_)))`.
- **Callback error:** `?` drops `window` cleanly and returns `Err(ExecuteError::Callback(e))` immediately without opening further windows.

---

## 6. Exhaustive checklist of call sites to update

Update every existing `FileCollection::execute` caller in the workspace:

1. `crates/core/src/query/files.rs` — new signature, `FileDelivery`, `FileResult`, `FileQuerySummary`, Phase 2 hybrid delivery.
2. `crates/core/src/ingestion/files/read.rs` — `files_opened`, `take_files_opened`, `retain`, `RetainedPayload`, `pub(crate)` constants/methods.
3. `crates/core/src/ingestion/files/workers.rs` — `pub(crate) struct Jobs`, `Jobs::single()`.
4. `crates/core/src/ingestion/files/scan.rs` — `RetainStrategy`, `RetainRank`, `Retainer`, `ScanOutput`, per-worker stats.
5. `crates/core/src/ingestion/files/mod.rs` & `crates/core/src/lib.rs` — re-export `FileDelivery`, `FileResult`, `FileQuerySummary`.
6. `crates/core/src/ingestion/files/files.test.rs` — update all existing `.execute(...)` calls (pass `FileDelivery::Locator`, read `r.hit`, compare `(summary.total, summary.emitted)` against direct `QuerySummary` where `assert_eq!` was used).
7. `crates/core/src/ingestion/files/publication.test.rs` — update all 3 `.execute(...)` calls (pass `FileDelivery::Locator`, read `r.hit`) and assert `summary.revision` and `summary.complete` (`false` on live partial snapshot, `true` after `finish()`).
8. `crates/core/examples/bench_file_ingestion.rs` — update `.execute(query, FileDelivery::Locator, |_| ...)` and add a `FileDelivery::Bytes` measurement pass (see Section 8).
9. `crates/loader-json/src/loader.test.rs` — update `ids()` helper to pass `FileDelivery::Locator` and read `r.hit.id`.
10. `crates/loader-json/examples/bench_musenalm_json/main.rs` — migrate payload delivery and report `FileQuerySummary` counters (see Section 7).

*(In-memory `Collection::execute` in `crates/core/src/query/execute.rs` and its tests are **not** changed.)*

---

## 7. Benchmark updates (`bench_musenalm_json`)

In `crates/loader-json/examples/bench_musenalm_json/main.rs`:

1. Update `deliver(c: &Case, hit: &FileHit<'_>, payload: Option<&[u8]>) -> Result<(), Error>`:
   - `"locator"` => `black_box((hit.id, hit.path, hit.range.clone()));`
   - `"bytes"` =>
     - When `Some(bytes)` is supplied by `FileDelivery::Bytes`, call `black_box(bytes);` (no `fs::read`!).
     - Only fall back to `fs::read(hit.path)?` if `payload` is `None` (should never happen for native cases, only if an adapter-post-filter case ever used `"bytes"`).
   - `"logical"` =>
     - When `Some(bytes)` is supplied by `FileDelivery::Bytes`, decode directly via `black_box(obj_core::helpers::json_from_slice(bytes).map_err(|e| Error::Reader(e.to_string()))?);` (no `fs::read`!).
     - Only fall back to `adapter::document(hit)?` if `payload` is `None`.
2. In `run(c, collections)`:
   - For `post || compound` branch: pass `FileDelivery::Locator`, extract `r.hit` (`hits.push(r.hit)`).
   - For the native `else` branch:
     - Select `let delivery = if c.return_mode == "locator" { FileDelivery::Locator } else { FileDelivery::Bytes };`.
     - Call `let summary = col.execute(scoped, delivery, |r| emit(&r.hit, r.payload)).await?;`.
     - Sum `summary.total`, `summary.candidates_scanned`, `summary.scan_files_opened`, `summary.delivery_files_opened`, `summary.payload_bytes_reused`, `summary.payload_bytes_read` across collections touched by the case.
3. Update `route` classification:
   - `Q137` (`return_mode == "bytes"`, native query + native `FileDelivery::Bytes`) → `"native"`.
   - `Q138` (`return_mode == "logical"`, native `FileDelivery::Bytes` + client JSON decode) → `"client decode"`.
4. Include the aggregated counters (`scan_files_opened`, `delivery_files_opened`, `payload_bytes_reused`, `payload_bytes_read`) in each query's output JSON object.
5. Verify `bench_musenalm_json` still passes `page_size_ok = 150/150` and `count_ok = 148/150` (the 2 existing numeric FTS `"1808"` cases on `Q020` and `Q027`), and that `Q137` now reports `route == "native"` and `payload_bytes_read > 0`.

---

## 8. Required unit and integration tests

Add tests in `crates/core/src/ingestion/files/files.test.rs` (or a new `crates/core/src/ingestion/files/delivery.test.rs` wired with `#[cfg(test)] #[path = "delivery.test.rs"] mod delivery_tests;` per `docs/human/coding_style.md`) and `crates/loader-json/src/loader.test.rs`:

1. **Exact slice & multi-record parity (`FileDelivery::Bytes` vs `FileDelivery::Locator`):**
   - Multi-record file (several records at different byte offsets in one file) and multi-file collection: assert `payload == Some(expected_exact_slice)` for every emitted hit (strictly `hit.range`, never the full file), and `payload == None` under `FileDelivery::Locator`.
   - Empty record (`0..0`) delivers `Some(&[])`.
   - Oversized record (`len > read::WINDOW`, e.g. 300 KiB) delivers exact bytes without exceeding budget or leaking buffer capacity.
2. **Zero-reopen guarantee on scanned queries:**
   - Buffered collection (`FileCollection::build`), run:
     - an FTS query (`"needle"`),
     - an unindexed field filter, and
     - a `SortRoute::Computed` query (both `Ascending` and `Descending`, including records with missing sort keys)
     with `FileDelivery::Bytes` and `offset = 0, limit = Some(10)`.
   - Assert `summary.scan_files_opened > 0`, **`summary.delivery_files_opened == 0`**, `summary.payload_bytes_reused == expected_total_bytes`, and `summary.payload_bytes_read == 0`.
3. **Zero-scan exact-index delivery:**
   - Indexed equality filter + indexed sort (`SortRoute::Indexed`) with `FileDelivery::Bytes`.
   - Assert `summary.candidates_scanned == 0`, `summary.scan_files_opened == 0`, `summary.payload_bytes_reused == 0`, `summary.payload_bytes_read == expected_total_bytes`.
   - For a single multi-record file returning 20 page hits, assert `summary.delivery_files_opened == 1` (coalesced single open).
4. **High-match top-K pruning & byte-budget eviction fallback:**
   - Build a collection with enough matching records to exceed `RETAIN_BYTES_MAX` (or use a test helper / large records ~100 KiB × 120 files = 12 MiB > 8 MiB) with `limit = Some(5)` (fits in budget → `delivery_files_opened == 0`) AND with `limit = None` (exceeds budget → partial reuse + Phase 2 fallback: `payload_bytes_reused > 0`, `payload_bytes_read > 0`, `delivery_files_opened > 0`, exact byte & order parity for all 120 hits).
   - Also test `Computed` sort with missing (`None`) keys under top-K pruning in both `Ascending` and `Descending` directions to verify `None` keys are always evicted before `Some(_)` keys!
5. **Hybrid `certain` + `pending` page:**
   - Query combining an exact-indexed branch and a scanned branch (`OR` or `defer == true` computed sort) so the final page contains both retained scanned hits and un-scanned `certain` hits interleaved in page order.
   - Assert exact page order, exact bytes, `payload_bytes_reused > 0`, `payload_bytes_read > 0`, and `delivery_files_opened` opens only the non-retained files.
6. **Mapped collection zero-copy (`build_mapped`):**
   - Run a scanned query with `FileDelivery::Bytes`: assert `delivery_files_opened == 0`, `payload_bytes_reused == expected_bytes`, `payload_bytes_read == 0`, and exact slice content.
   - Run an exact-index query with `FileDelivery::Bytes`: assert exact slice content and `scan_files_opened == 0`.
7. **Edge cases & metadata invariants:**
   - `limit = Some(0)` under `FileDelivery::Bytes`: `emitted == 0`, `first_hit_ns == None`, `delivery_files_opened == 0`, `payload_bytes_reused == 0`, `payload_bytes_read == 0`.
   - `offset >= total` under `FileDelivery::Bytes`: same zero-delivery guarantees.
   - Stale file mutated on disk after build before an exact-index `FileDelivery::Bytes` query returns `Err(ExecuteError::Query(Error::StaleSource(_)))`.
   - Callback returning `Err("stop")` stops immediately after the failing hit and returns `Err(ExecuteError::Callback("stop"))`.
   - `Send` compile-time check: `fn assert_send<T: Send>(_: T) {}` called on `files.execute(query, FileDelivery::Bytes, |r| { .. })`.
   - Live partial snapshot (`publication.test.rs`): `summary.complete == false` and `summary.revision == snapshot.revision()` before `finish()`, and `summary.complete == true` after `finish()`.
8. **`JsonLoader` integration test (`crates/loader-json/src/loader.test.rs`):**
   - Run a scanned FTS query with `FileDelivery::Bytes`, parse `r.payload.unwrap()` with `obj_core::helpers::json_from_slice`, verify parsed JSON matches expected documents, and assert `summary.delivery_files_opened == 0` and `summary.payload_bytes_reused > 0`.

---

## 9. Validation and benchmark measurements

Run all repository validation commands in the integration worktree:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test --workspace --doc --all-features --locked --offline
```

Run release-mode benchmarks comparing the integration branch against the base revision (warm filesystem cache, recording hardware, OS, Rust version, and revision):

1. `bench_musenalm_json`:
   - Compare `Q137` (`bytes`), `Q138` (`logical`), `Q139` (`locator`), and total 150-query pass time against the base revision.
   - Also run a small comparison on scanned Musenalm queries (e.g. `Q005`, `Q011`, `Q023`, `Q025`, `Q141`) requesting `FileDelivery::Bytes` vs. `FileDelivery::Locator` + client `fs::read(hit.path)`, reporting `scan_files_opened`, `delivery_files_opened` (confirming `0` for native `Bytes` reuse!), elapsed time, and peak RSS.
2. `bench_file_ingestion`:
   - Compare `FileDelivery::Locator` and `FileDelivery::Bytes` on both `packed = true` (single multi-record file) and `packed = false` (4,096 files), confirming zero-reopen on scanned queries and single-open coalescing on multi-record files.

Move this completed task document to `docs/ai/done/file-payload-delivery.md`, append the implementation report per `docs/ai/README.md`, and commit and push on `integration/file-payload-delivery`.

## Implementation report

Completed 2026-11-30 on `integration/file-payload-delivery` from `be1f7b80a5`. The integration worktree is `/home/simon/source/obj-integration-file-payload-delivery`, retained for merge review. All three subtask branches have been merged and pushed. Their clean worktrees are eligible for removal after the report push.

File queries accept a delivery mode and return exact counts, snapshot identity, timings and scan/delivery I/O counters. Locators can outlive the callback. Exact-range payloads are borrowed for one callback. The same window budget, source checks and range coalescing serve both scanning and delivery. Page order is preserved across reads and retained hits.

Implementation commits on the `task/file-payload-delivery/` branches were `b5b0028ffb` (retention), `89abcd0d23` (delivery), and `cf51d1ba6d` (coverage). Integration commits `54b3eafcb3` and `e0e9e61b74` updated benchmarks and checked accounting across deferred scans and both file layouts.

Two implementation details reconcile constraints in the specification. Rust's existing `FileHit` stores a `Range<u64>`, so `FileResult` derives `Clone` and `Debug` and omits `Copy`. Retaining scans cap the worker count when the minimum per-worker share would exceed the query budget. A deferred sort scan shares the remaining budget from the first pass. Per-worker retention can fall back to delivery reads when a worker's share fills.

### Validation

- `cargo fmt --all --check` passed.
- `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings` passed.
- `cargo test --workspace --all-targets --all-features --locked --offline` passed 101 core and 6 loader tests.
- `cargo test --workspace --doc --all-features --locked --offline` passed 5 doctests.

Tests exercise buffered and mapped slices, empty and oversized records, missing sort keys, hybrid and deferred pages, stale sources, callback errors and live snapshot metadata.

### Release measurements

Fedora 44, Linux 7.3.3-200.fc44.x86_64, Intel Core i9-13900K (32 logical CPUs), rustc 1.100.0. Built both examples with `cargo build --release --features file-ingestion --example bench_musenalm_json --example bench_file_ingestion --locked --offline`. Measurements compare base `be1f7b80a5` and integrated implementation `aebba1f5b5`. The follow-up `e0e9e61b74` added assertions and was checked with another release file-ingestion run.

The bundled Musenalm fixture has 148,486 records across seven collections. The table gives warm-cache medians from three full `target/release/examples/bench_musenalm_json` runs per revision following a warm-up. All 150 pages had the expected size. Counts matched in 148 cases on both revisions. Existing numeric FTS discrepancies were Q020 (165 vs 163 expected) and Q027 (2,114 vs 215 expected).

| Case | Base ms | Integrated ms | Integrated I/O |
| --- | ---: | ---: | --- |
| Q137 bytes | 0.263 | 0.468 | Native, 50 delivery opens, 54,704 bytes read |
| Q138 logical | 0.394 | 0.609 | Client decode, 50 delivery opens, 54,704 bytes read |
| Q139 locator | 0.119 | 0.152 | Zero scan and delivery opens |
| 150-query pass | 2,886.7 | 2,869.5 | Median process peak RSS 361,892 KiB base and 381,360 KiB integrated |

Q137 and Q138 have no candidates to scan, so reuse cannot save an open. Native delivery dispatches a blocking window that verifies source versions and reads 50 separate files. The base callbacks directly read each file. A same-snapshot check alternated native delivery and the client read fallback for 40 warmed pairs per case. Median native/client times were 0.253/0.169 ms for Q137 and 0.500/0.384 ms for Q138. The two paths through the locator control Q139 measured 0.105/0.106 ms.

The benchmark's `--scan-client` and `--scan-bytes` options request the same five 50-hit pages. Each table entry gives the median from three runs per mode. Each client page added 50 callback file opens beyond the reported engine opens. Native delivery added zero opens and zero payload bytes read in every case.

| Case | Scan opens in either mode | Native bytes reused | Client ms | Native ms |
| --- | ---: | ---: | ---: | ---: |
| Q005 | 1,262 | 739,231 | 4.524 | 4.505 |
| Q011 | 579 | 739,231 | 3.163 | 2.288 |
| Q023 | 12,554 | 58,170 | 11.276 | 11.261 |
| Q025 | 67,748 | 56,172 | 53.404 | 52.634 |
| Q141 | 982 | 123,366 | 1.978 | 2.036 |

The five-query pass measured 75.0 ms for client reads and 73.2 ms for native bytes. Median process peak RSS from GNU time (`/usr/bin/time -f %M`) was 296,192 KiB and 290,956 KiB respectively and includes collection building.

The following are warm-cache medians in microseconds from the three timed samples in `target/release/examples/bench_file_ingestion`. Each layout contains 4,096 64-byte records. Both scanned delivery modes had zero delivery opens. Native bytes reused all 262,144 bytes. Reading an unscanned page opened the packed file once across all windows and opened 4,096 separate files in the other layout.

| Layout | Workers | Base scanned locator | Integrated scanned locator | Integrated scanned bytes | Integrated unscanned bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| Packed | 1 | 876 | 760 | 1,247 | 335 |
| Packed | 4 | 355 | 402 | 1,018 | 583 |
| Separate files | 1 | 8,076 | 4,945 | 5,037 | 4,079 |
| Separate files | 4 | 2,452 | 2,212 | 2,714 | 5,637 |

For tightly packed buffered records, retaining every scanned hit adds a per-record payload allocation. The one-worker packed fixture measured 4,265 query allocations for scanned bytes and 144 for locators. This cost is visible even with zero delivery opens.
