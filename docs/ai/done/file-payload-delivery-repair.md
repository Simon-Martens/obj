# Repair file payload delivery bugs, allocations, and TigerStyle violations

Fix two logic bugs, two performance/allocation regressions, and TigerStyle violations found during code review of `integration/file-payload-delivery` (`c81cd8b5f6`).

## Workflow and branch rules

- Follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`. Never write to `docs/human/`.
- **Reuse the existing integration branch and worktree:** `integration/file-payload-delivery` at `/home/simon/source/obj-integration-file-payload-delivery` (currently at `c81cd8b5f6`). Do **not** create a second `integration/` branch.
- Do not modify `docs/ai/done/file-payload-delivery.md`. When complete, move this repair task document to `docs/ai/done/file-payload-delivery-repair.md` with its own `## Implementation report`, commit, and push on `integration/file-payload-delivery`.
- Preserve the existing public API (`FileDelivery`, `FileResult<'a, 'b>`, `FileQuerySummary`, `FileCollection::execute`) and all existing passing tests.

---

## 1. Fix destructive partial eviction in `Retainer::consider`

**Location:** `crates/core/src/ingestion/files/scan.rs`

### The bug
Currently `Retainer::consider` pops entries from `self.heap` and deletes them from `self.entries` inside a `while` loop *before* knowing whether enough bytes/maps can actually be reclaimed from entries strictly worse than the incoming candidate:
- Example: `top_k = 10`, `capacity.bytes = 256 KiB`, heap holds `[rank 1 (80 KiB), rank 2 (80 KiB), rank 5 (80 KiB)]` (`free.bytes = 16 KiB`), and an incoming candidate has **rank 4 (150 KiB)**.
- Iteration 1 sees `rank 5 > rank 4` and destroys rank 5 (`free.bytes = 96 KiB`).
- Iteration 2 sees `rank 2 <= rank 4` and returns early without inserting rank 4.
- Rank 5 was evicted for nothing; Phase 2 must now reopen both rank 4 and rank 5.

### Required fix
Make eviction **atomic (all-or-nothing)** in `Retainer::consider`:

1. **Fast reject for `top_k`:** If `self.heap.len() >= top_k` and `self.heap.peek().unwrap().rank <= new_rank`, return immediately without inspecting or allocating anything.
2. **Pre-check reclaimability when space is short:** If `self.free.bytes < bytes || self.free.maps < maps`:
   - Call a pure helper `self.can_reclaim_for(&new_rank, bytes, maps) -> bool`:
     ```rust
     /// Prove that evicting only entries strictly worse than `incoming` frees enough budget.
     /// Because `BinaryHeap` pops the greatest `rank` first, every strictly worse entry is
     /// popped before any entry with `rank <= incoming`.
     fn can_reclaim_for(&self, incoming: &RetainRank, bytes: usize, maps: usize) -> bool {
         let mut free_bytes = self.free.bytes;
         let mut free_maps = self.free.maps;
         for entry in self.heap.iter() {
             if entry.rank > *incoming {
                 let retained = self.retained.get(entry.physical).expect("heap/map sync");
                 free_bytes += retained.heap_bytes();
                 free_maps += usize::from(retained.is_mapped());
                 if free_bytes >= bytes && free_maps >= maps {
                     return true;
                 }
             }
         }
         false
     }
     ```
   - If `can_reclaim_for` returns `false`, **return immediately without popping or removing any entry.**
3. **Commit eviction:** Only once space is guaranteed, evict via `self.evict_worst(&new_rank)` while `self.needs_eviction(top_k, bytes, maps)`:
   ```rust
   fn needs_eviction(&self, top_k: usize, bytes: usize, maps: usize) -> bool {
       self.heap.len() >= top_k || self.free.bytes < bytes || self.free.maps < maps
   }

   fn evict_worst(&mut self, incoming: &RetainRank) {
       let worst = self.heap.pop().expect("reclaimability pre-check guaranteed an entry");
       assert!(worst.rank > *incoming);
       let removed = self.retained.remove(worst.physical).expect("heap/map sync");
       self.free.bytes += removed.heap_bytes();
       self.free.maps += usize::from(removed.is_mapped());
       assert!(self.free.bytes <= self.capacity.bytes);
       assert!(self.free.maps <= self.capacity.maps);
   }
   ```
4. Allocate/retain the new payload (`reader.retain_owned(slot)`) **only after** steps 1–3 succeed.

---

## 2. Do not throttle `active_workers` on low/exhausted deferred retention budget

**Location:** `crates/core/src/ingestion/files/scan.rs`

### The bug
Lines 202–208 currently clamp `active_workers` using `.min((budget.bytes / read::WINDOW as usize).max(1)).min((budget.maps / 64).max(1))`.
When Pass 1 (`pending`) uses most or all of the 8 MiB query budget, Pass 2 (`deferred` computed sort) gets `budget.bytes < 512 KiB` (or `0`) and **silently serializes the entire deferred scan onto 1 single worker**, even on a 32-core CPU and even when Pass 2 has 0 bytes of retention budget left.

### Required fix
1. **Always keep full scan parallelism:**
   ```rust
   let active_workers = count.min(self.workers).max(1);
   ```
   Never reduce `active_workers` based on `RetainBudget`.
2. **Compute per-worker retention share without underflow:**
   ```rust
   let share = RetainBudget {
       bytes: budget.bytes / active_workers,
       maps: budget.maps / active_workers,
   };
   let worker_strategy = if share.bytes == 0 && share.maps == 0 {
       RetainStrategy::None
   } else {
       strategy
   };
   ```
   - On a 32-thread machine on Pass 1: `8 MiB / 32 = 256 KiB == WINDOW`, so every worker still retains full-window records.
   - On a deferred pass with small remaining budget (e.g. `1 MiB / 16 = 64 KiB`), all 16 workers still scan in parallel, records `<= 64 KiB` are still retained, and larger records cleanly fall back to Phase 2.
   - On a deferred pass with exhausted budget (`0`), `worker_strategy` becomes `RetainStrategy::None` and all workers scan at full speed with zero retention overhead.
   - `active_workers * share.bytes <= budget.bytes` and `active_workers * share.maps <= budget.maps` always hold by integer division, so `ScanOutput::budget_remaining()` can never underflow.
3. **Assert non-underflow in `ScanOutput::budget_remaining()`:**
   Compute `used_bytes` and `used_maps`, assert `assert!(used_bytes <= RETAIN_BYTES_MAX)` and `assert!(used_maps <= RETAIN_MAPPED_MAX)`, then subtract.

---

## 3. Eliminate per-record `Box<[u8]>` allocations in `Bounded` retention

**Locations:** `crates/core/src/ingestion/files/read.rs`, `crates/core/src/ingestion/files/scan.rs`, `crates/core/src/ingestion/files/delivery.rs`

### The problem
`bench_file_ingestion` showed that retaining 4,096 packed 64-byte buffered records in `Bounded` mode allocated a separate `Box<[u8]>` per record (`4,265` vs `144` allocations; `+64%` to `+153%` latency regression on packed scanned bytes).

### Required fix
In `Bounded` retention (which is strictly append-only — entries are never individually evicted!), append buffered record bytes into **one contiguous worker-local `Vec<u8>` arena** instead of allocating a `Box<[u8]>` per record.

Define in `crates/core/src/ingestion/files/read.rs` (replacing `RetainedPayload`):

```rust
/// One retained record payload inside a worker's retention store.
pub(crate) enum RetainedEntry {
    /// Subslice into `WorkerRetained::arena` (append-only `Bounded` buffered retention).
    Arena(std::ops::Range<usize>),
    /// Standalone owned slice (`TopK` buffered retention, where entries can be evicted individually).
    Owned(Box<[u8]>),
    /// Zero-copy slice into a shared read-only mapping (`build_mapped`).
    Mapped {
        map: Arc<memmap2::Mmap>,
        range: std::ops::Range<usize>,
    },
}

/// All payloads retained by one scan worker.
#[derive(Default)]
pub(crate) struct WorkerRetained {
    arena: Vec<u8>,
    entries: std::collections::HashMap<usize, RetainedEntry>,
}
```

Methods on `WorkerRetained`:
- `pub(crate) fn is_empty(&self) -> bool { self.entries.is_empty() }`
- `pub(crate) fn len(&self) -> usize { self.entries.len() }`
- `pub(crate) fn remove(&mut self, ordinal: usize) -> Option<RetainedEntry>`
- `pub(crate) fn slice(&self, entry: &RetainedEntry) -> &[u8]`
- `pub(crate) fn clear_entries(&mut self)` (drops all remaining off-page `Owned` slices and `Arc<Mmap>` handles)
- `pub(crate) fn drop_arena(&mut self)` (replaces `self.arena = Vec::new()` when no page hit uses `RetainedEntry::Arena`)
- `pub(crate) fn heap_bytes(&self) -> usize`: returns `self.arena.len()` plus `bytes.len()` of all `RetainedEntry::Owned(bytes)` entries.
- `pub(crate) fn mapped_count(&self) -> usize`: count of `RetainedEntry::Mapped` entries.

In `Reader` (`crates/core/src/ingestion/files/read.rs`):
- Keep `retain_owned(&self, slot: usize) -> RetainedEntry` (for `TopK` mode and mapped records: `Mapped` when `span.map` is `Some(i)` and `span.start != span.end`, else `Owned`).
- Add `retain_into_arena(&self, slot: usize, arena: &mut Vec<u8>) -> RetainedEntry` (for `Bounded` mode):
  - `assert!(slot < self.spans.len());`
  - If `span.map` is `Some(i)` and `span.start != span.end`: return `RetainedEntry::Mapped { map: self.maps[i].clone(), range: span.start..span.end }`.
  - Else: `let bytes = self.bytes(slot); let start = arena.len(); arena.extend_from_slice(bytes); RetainedEntry::Arena(start..arena.len())`.

In `Retainer` (`scan.rs`):
- In `RetainStrategy::Bounded`: call `reader.retain_into_arena(slot, &mut self.retained.arena)`.
  - Pre-reserve `arena` lazily or allow geometric growth capped naturally by `self.capacity.bytes` (note: charge `bytes = len` against `self.free.bytes`, so `arena.len()` never exceeds `self.capacity.bytes`).
- In `RetainStrategy::InputOrder` / `RetainStrategy::Computed` (`TopK`): call `reader.retain_owned(slot)` so individual evictions free heap memory immediately.
- `ScanOutput.retained` becomes `Vec<WorkerRetained>`.

---

## 4. Replace the second `HashMap` in `deliver_bytes` with a page-aligned `Vec`

**Location:** `crates/core/src/ingestion/files/delivery.rs`

### The problem
`FileCatalog::deliver_bytes` currently builds a second `HashMap<usize, RetainedPayload>` by scanning all worker maps per page ordinal, then calls `retained.get(&ordinal)` twice per hit inside the delivery loop.

### Required fix
1. Define a tiny page-aligned lookup entry:
   ```rust
   /// Retained payload resolved for one position on the output page.
   struct PageRetained {
       worker: usize,
       entry: RetainedEntry,
   }
   ```
2. Build `page_retained: Vec<Option<PageRetained>>` via `extract_page_retained(page, &mut workers)`:
   - If `workers.is_empty()` (zero-scan queries like `Q137`/`Q138`), return `Vec::new()` immediately (zero allocation, zero iterations!). Look up via `page_retained.get(pos).and_then(Option::as_ref)`.
   - Otherwise, allocate `page_retained` of length `page.len()` and `arena_used = vec![false; workers.len()]`. For each `(pos, &ordinal)` in `page.iter().enumerate()`:
     - Find and remove `ordinal` from `workers`. If found as `(worker_idx, entry)`:
       - If `matches!(entry, RetainedEntry::Arena(_))`, set `arena_used[worker_idx] = true`.
       - Store `page_retained[pos] = Some(PageRetained { worker: worker_idx, entry })`.
   - Immediately release all off-page retained memory before opening any Phase 2 files:
     ```rust
     for (worker, &used) in workers.iter_mut().zip(&arena_used) {
         worker.clear_entries();
         if !used {
             worker.drop_arena();
         }
     }
     ```
3. In the Phase 2 loop, index `page_retained.get(pos).and_then(Option::as_ref)` in **O(1)** (zero `HashMap` lookups, zero hashing!).
4. Keep `PageSlot` index-based (`Retained(usize)` storing `page_pos`, or `Missing { page_pos: usize, slot: usize }`) so there are no borrow lifetimes inside `plan: Vec<PageSlot>` across `.await`.

---

## 5. TigerStyle refactoring and assertions

Follow every rule in `docs/human/TIGER_STYLE.md` and `docs/human/coding_style.md`:

### 5.1 Enforce the hard 70-line function limit

Every function in `crates/core/src/query/files.rs`, `crates/core/src/ingestion/files/scan.rs`, `crates/core/src/ingestion/files/delivery.rs`, and `crates/core/src/ingestion/files/read.rs` (modified/added functions) MUST be **≤ 70 lines** (counting from `fn` signature to closing `}`).

Required splits:
- **`crates/core/src/query/files.rs`** (`execute` is currently 148 lines):
  - `FileCollection::execute` (≤ 60 lines): top-level orchestration (`started`, `plan`, `collect_segment_bounds`, `scan_files`, `select_page`, delivery dispatch, postcondition assertions).
  - `FileCollection::collect_segment_bounds` (≤ 25 lines): builds `(Vec<SegmentHits>, Vec<usize>)` (`hits`, `pending`).
  - `FileCollection::select_page` (≤ 65 lines): handles `count == 0`, `InputOrder` (dense/sparse), `Indexed`, and `Computed` (including `defer` second scan and sort).
- **`crates/core/src/ingestion/files/scan.rs`** (`scan_files` is currently 103 lines):
  - `FileCollection::scan_files` (≤ 55 lines): sorts ordinals, computes `active_workers` and `share`, runs `workers::run`, aggregates `ScanOutput`.
  - `scan_worker` (≤ 50 lines): runs one worker's `jobs.next()` / `reader.window` / `loader.scan` / `retainer.consider` loop.
  - `Retainer::consider` (≤ 55 lines), using pure helpers `Retainer::can_reclaim_for` (≤ 25 lines) and `Retainer::evict_worst` (≤ 20 lines).
- **`crates/core/src/ingestion/files/delivery.rs`**:
  - `FileCatalog::deliver_bytes` (≤ 65 lines), extracting `extract_page_retained` (≤ 35 lines) and `plan_delivery_window` (≤ 35 lines).

### 5.2 Eliminate magic sentinels and overloaded states

- **Remove `top_k = 0` sentinel in `Retainer::consider`:** match `self.strategy` directly into explicit `Bounded` vs `TopK` helper paths instead of encoding `Bounded` as `top_k = 0`.
- **Replace overloaded `HeapEntry.key: Option<ScalarKey>`:** use an explicit `RetainRank` enum:
  ```rust
  /// Rank of a retained candidate. Greater means worse (appears later on the output page)
  /// so `BinaryHeap::pop` always evicts the worst-ranked entry first.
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
  ```
- **Assert direction invariant in `Ord for RetainRank`:**
  - On `(Self::Computed { descending: a_desc, .. }, Self::Computed { descending: b_desc, .. })`, **`assert_eq!(a_desc, b_desc);`** (never silently sort by `a_desc.cmp(b_desc)`!).
  - On mismatched variants, `unreachable!("all heap entries in one retainer share one rank variant")`.

### 5.3 Fix compound conditions and negative phrasing

- Replace `if !worst.compare(key, logical).is_gt()` with positive `if worst.rank <= new_rank`.
- Replace 3-way compound conditions with named predicate helpers (e.g. `self.needs_eviction(top_k, bytes, maps)`) or clear nested `if`/`else` branches.
- In `crates/loader-json/examples/bench_musenalm_json/main.rs`, replace the negated CLI check with an explicit `match`:
  ```rust
  let (build_only, client_read, scan_comparison) = match (args.next(), args.next()) {
      (None, None) => (false, false, false),
      (Some(arg), None) if arg == "--build-only" => (true, false, false),
      (Some(arg), None) if arg == "--scan-client" => (false, true, true),
      (Some(arg), None) if arg == "--scan-bytes" => (false, false, true),
      _ => return Err("usage: bench_musenalm_json [--build-only|--scan-client|--scan-bytes]".into()),
  };
  ```

### 5.4 Add compile-time and runtime assertions (≥ 2 assertions per function)

Add these explicit assertions:

1. **Compile-time constant assertions** (in `scan.rs`):
   ```rust
   const _: () = {
       assert!(RETAIN_BYTES_MAX >= read::WINDOW as usize);
       assert!(RETAIN_MAPPED_MAX >= 64);
       assert!(RETAIN_TOPK_MAX > 0);
       assert!(read::WINDOW >= read::GAP);
       assert!(read::BATCH > 0);
   };
   ```
2. **In `read.rs`:**
   - `window_budget`: `assert!(WINDOW >= GAP);` (covered at compile time) and `assert!(first || budget <= WINDOW);`
   - `retain_owned` / `retain_into_arena`: `assert!(slot < self.spans.len());`
3. **In `scan.rs`:**
   - `ScanOutput::budget_remaining`: `assert!(used_bytes <= RETAIN_BYTES_MAX); assert!(used_maps <= RETAIN_MAPPED_MAX);`
   - `Retainer::consider`:
     - `assert!(self.free.bytes <= self.capacity.bytes);`
     - `assert!(self.free.maps <= self.capacity.maps);`
     - `assert!(self.retained.insert(ordinal, entry).is_none());`
     - In top-K path: `assert_eq!(self.heap.len(), self.retained.len()); assert!(self.heap.len() <= top_k);`
   - `Retainer::evict_worst`:
     - `assert!(worst.rank > *incoming);`
     - `assert!(self.free.bytes <= self.capacity.bytes);`
     - `assert!(self.free.maps <= self.capacity.maps);`
   - `scan_files`:
     - `assert!(active_workers > 0);`
     - `assert!(active_workers <= self.workers);`
4. **In `delivery.rs`:**
   - `deliver_bytes`:
     - Preconditions: `assert!(!page.is_empty()); assert_eq!(summary.emitted, page.len() as u64);`
     - Before `reader.window(...)`: `assert!(!missing.is_empty());`
     - After `reader.window(...)`: `assert_eq!(window.count, missing.len());`
     - Paired range check on every emitted hit: `assert_eq!(bytes.len() as u64, loc.end - loc.start);`
     - Postcondition: `assert_eq!(summary.payload_bytes_reused + summary.payload_bytes_read, expected_bytes);`
5. **In `query/files.rs`:**
   - Postconditions before returning `Ok(summary)`:
     - `assert_eq!(summary.first_hit_ns.is_some(), summary.emitted > 0);`
     - `if delivery == FileDelivery::Locator { assert_eq!(summary.delivery_files_opened, 0); assert_eq!(summary.payload_bytes_reused, 0); assert_eq!(summary.payload_bytes_read, 0); }`

---

## 6. New regression tests (`crates/core/src/ingestion/files/delivery.test.rs`)

Add dedicated tests covering every fixed bug:

1. **Non-destructive partial eviction test (direct unit test of `Retainer` or end-to-end query test):**
   - Set up a retainer with `capacity.bytes = 256 * 1024`, `top_k = 10`, containing 3 entries of `80 KiB` each at logical ordinals `[1, 2, 5]` (`16 KiB` free).
   - Offer a candidate at logical ordinal `4` with size `150 KiB`.
   - Assert ordinal `4` is **not** inserted AND ordinal `5` is **still present** in `entries` and `heap` (`entries.len() == 3`, `free.bytes == 16 * 1024`).
   - Then offer a candidate at logical ordinal `0` with size `150 KiB` (which *can* fit by evicting ordinals `5` and `2`, freeing `160 KiB` → `176 KiB >= 150 KiB`).
   - Assert ordinal `0` **is** inserted, ordinals `5` and `2` are evicted, ordinal `1` remains, and `heap.len() == entries.len() == 2`.
2. **Deferred scan preserves parallelism when Pass 1 exhausts the retention budget:**
   - Build a collection with `workers(2)` where Pass 1 (`pending`) retains ~8 MiB (`budget_remaining().bytes < WINDOW`), and Pass 2 (`defer == true`: `SortRoute::Computed`, `certain > 0 && certain <= query.offset`) scans `certain` hits using a `Gate` (like existing `parallel_callbacks_borrow_the_same_mapping_and_keep_discovery_order` in `files.test.rs`) proving that **2 workers run concurrently** during the deferred pass instead of serializing onto 1 worker!
   - Also assert exact ordered bytes, `payload_bytes_reused + payload_bytes_read == expected_bytes`, and no underflow.
3. **Packed `Bounded` arena reuse:**
   - Verify multi-record `Bounded` (`limit = None`) scan retains all slices via `RetainedEntry::Arena` and delivers exact bytes with `delivery_files_opened == 0`.
   - Also test a mixed case where one worker retains via `Arena` and another worker's retained entries are all off-page (`!arena_used`) to verify off-page arenas are dropped cleanly while on-page arenas deliver exact bytes.

---

## 7. Validation and re-measurement

In `/home/simon/source/obj-integration-file-payload-delivery`:

1. Verify every modified/added function in `query/files.rs`, `scan.rs`, `delivery.rs`, and `read.rs` is ≤ 70 lines.
2. Run all repository checks:
   ```bash
   cargo fmt --all --check
   cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
   cargo test --workspace --all-targets --all-features --locked --offline
   cargo test --workspace --doc --all-features --locked --offline
   ```
3. Run release-mode benchmarks comparing `be1f7b80a5` (base), `c81cd8b5f6` (pre-repair), and the repaired tip:
   - `target/release/examples/bench_file_ingestion` — confirm packed 1-worker scanned-bytes allocations drop sharply from `4,265` and latency improves over `c81cd8b5f6`.
   - `target/release/examples/bench_musenalm_json` (default, `--scan-client`, `--scan-bytes`) — confirm `page_size_ok = 150/150`, `count_ok = 148/150`, `delivery_files_opened == 0` on all five scanned `--scan-bytes` cases, and no regressions vs `c81cd8b5f6`.
4. Move this task to `docs/ai/done/file-payload-delivery-repair.md`, append the implementation report (with before/after allocation & benchmark tables), commit, and push on `integration/file-payload-delivery`.

## Implementation report

Completed `file-payload-delivery-repair` on 2026-11-30 in `/home/simon/source/obj-integration-file-payload-delivery`. Repair base `c81cd8b5f6`, integrated code `8d68fdd67c`, branch `integration/file-payload-delivery`. The integration worktree is retained for merge review. The three merged subtask worktrees are eligible for cleanup after the report push.

### Changes and regression coverage

- `0321898828` on `task/file-payload-delivery-repair/scan` verifies that enough worse-ranked entries can be reclaimed before eviction starts. Computed ranks borrow the key until admission. The regression checks the failed rank-4 offer leaves all three entries and 16 KiB free, then checks rank 0 evicts exactly ranks 5 and 2. Scan workers receive equal shares of the remaining budget and keep their configured parallelism.
- `d9d1967c56` on `task/file-payload-delivery-repair/storage` packs bounded buffered records into a worker-local arena, keeps evictable payloads individually owned and shares mapped ranges. Page extraction resolves each ordinal to its worker and entry once, releases off-page entries and unused arenas, then delivers by page position. Tests verify contiguous slices across reader windows and that unused arena capacity drops to zero. A worker arena with at least one page hit remains live through delivery.
- `b3f020a954` on `task/file-payload-delivery-repair/query` separates planning, candidate bounds, page selection and result delivery, and checks the timing and I/O postconditions.
- `6c4b76ad89` adds the deferred-scan regression and the explicit benchmark argument match. Two workers retain exactly 8 MiB during the first pass, then rendezvous on the two deferred hits. The test timed out on the pre-repair implementation. It passes on the integrated code, including the ordered byte comparison and exact reused/read counters.

### Validation

| Command or check | Result |
| --- | --- |
| `cargo fmt --all --check` | Passed |
| `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings` | Passed |
| `cargo test --workspace --all-targets --all-features --locked --offline` | 105 core and 6 loader tests passed |
| `cargo test --workspace --doc --all-features --locked --offline` | 5 doctests passed |
| Physical lines from function signature through closing brace after rustfmt | All prescribed limits passed. Largest functions in query, scan, delivery and reader modules measured 63, 54, 59 and 53 lines respectively. |

`execute` measured 57 lines, `collect_segment_bounds` 16 and `select_page` 63. The scan worker measured 49 lines, `consider` 50, the reclaimability check 14 and the eviction helper 9. Page extraction measured 25 lines and window planning 34.

### Release benchmarks

Compared the original base `be1f7b80a5`, pre-repair `c81cd8b5f6` and repaired `8d68fdd67c`. Measurements used an Intel Core i9-13900K (32 logical CPUs), Fedora 44, Linux 7.3.3-200.fc44.x86_64, Rust 1.100.0 and the bundled fixtures. Binaries were built with `cargo build --release --locked --offline --features file-ingestion --example bench_file_ingestion --example bench_musenalm_json`. Each binary received a warm-up run. Five subsequent rounds rotated the revision order on the same host.

**File ingestion.** Each cell reports median query time in microseconds / query allocations over 15 timed samples from `target/release/examples/bench_file_ingestion`. Each layout contains 4,096 records of 64 bytes. The base supported locator delivery only.

| Layout and workers | Base locator | Pre-repair locator | Repaired locator | Pre-repair scanned bytes | Repaired scanned bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| Packed, 1 | 869 / 133 | 972 / 144 | 739 / 142 | 1,443 / 4,265 | 932 / 170 |
| Packed, 4 | 331 / 195 | 359 / 206 | 319 / 204 | 706 / 4,355 | 528 / 291 |
| Separate, 1 | 4,475 / 141 | 5,638 / 152 | 4,649 / 150 | 5,891 / 4,273 | 5,130 / 178 |
| Separate, 4 | 2,483 / 260 | 2,548 / 270 | 2,283 / 269 | 2,850 / 4,420 | 2,486 / 356 |

On the packed one-worker scan, allocating the arena reduced allocations by 96% and median scanned-bytes latency by 35%. Both scanned modes had zero delivery opens. The unscanned packed page still required a single delivery open.

**Musenalm.** Median query pass times in milliseconds over five runs of `target/release/examples/bench_musenalm_json`, `--scan-client` and `--scan-bytes`, on 148,486 records. The base predates the two comparison flags.

| Measurement (ms) | Base | Pre-repair | Repaired |
| --- | ---: | ---: | ---: |
| Full 150-query pass | 2,854.306 | 2,853.393 | 2,840.018 |
| Q137 bytes | 0.265 | 0.470 | 0.415 |
| Q138 logical | 0.396 | 0.607 | 0.614 |
| Q139 locator | 0.118 | 0.152 | 0.153 |
| Five scanned pages, client reads | — | 73.473 | 73.257 |
| Five scanned pages, native bytes | — | 72.923 | 73.297 |

All full runs passed 150/150 page sizes and 148/150 reference counts. Q020 and Q027 retain the known numeric FTS discrepancies. Across all five native-byte runs, every scanned case (Q005, Q011, Q023, Q025 and Q141) had zero delivery opens, zero delivery reads, and reused 739,231, 739,231, 58,170, 56,172 and 123,366 bytes respectively. The native five-query median rose 0.374 ms (0.5%). Individual passes spanned 72.64–75.59 ms before repair and 70.65–74.92 ms after repair.
