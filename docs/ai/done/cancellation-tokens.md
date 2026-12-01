# Task: Cooperative Request-Scoped Cancellation Tokens

- **Task ID:** `cancellation-tokens`
- **Target Integration Branch:** `integration/cancellation-tokens`
- **Target Integration Worktree:** `../obj-integration-cancellation-tokens`
- **Base Revision:** `9d67e53b3a` (`main`)
- **Recommended Order:** 1 of 6 (foundational plumbing; zero new dependencies, zero on-disk format bump)
- **Status:** Design locked — pending user authorization to start

---

## 1. Problem & Motivation

Today, cancelling an in-flight query relies on blunt `JoinHandle::abort()` (in `obj-cli` TUI `crates/cli/src/tui/app.rs:1051-1053`) or `tokio::select!` future drop (in `crates/cli/src/main.rs:38-41`), while synchronous `Collection::execute` cannot be cancelled at all outside returning an error from the hit callback after Phase 1 has already finished.

Dropping an async query future has three concrete problems:
1. **Unstopped blocking disk I/O:** `Reader::window` (`crates/core/src/ingestion/files/read.rs:264-269`) runs `reader.fill_batch(...)` inside `tokio::task::spawn_blocking`. Dropping the outer Tokio future does **not** abort a running `spawn_blocking` thread — it keeps opening and reading files in the background while the user is already typing the next keystroke in the TUI!
2. **Unstopped synchronous CPU loops:** `FileFilter::new` (segment index lookups), `Collection::select` / `verify`, `sort::computed_order`, `merge::indexed_order`, `metadata_page`, and `computed_page` run synchronously without checking cancellation until they return.
3. **No cooperative library API:** Embedders running long queries, timeouts, or interactive debouncing have no first-class `CancelToken` to pass to `Collection` or `FileCollection`.

---

## 2. Locked Scope, Non-Goals & Architectural Decisions

All major architectural decisions below are **final**. Do not deviate from them or invent alternative abstractions.

### Locked Decisions

1. **Zero new crate dependencies.** Do **not** add `tokio-util`. Implement `CancelSource` and `CancelToken` in `crates/core/src/query/cancel.rs` using `std::sync::atomic::AtomicBool` + `std::sync::Arc`, plus `#[cfg(feature = "file-ingestion")] tokio::sync::Notify` for async wakeups.
2. **Zero-cost fast path for non-cancellable callers (`CancelToken::none()`):**
   - Represent `CancelToken` internally as `Option<Arc<CancelState>>`:
     ```rust
     /// Shared cancellation state between a `CancelSource` and its cloned tokens.
     struct CancelState {
         cancelled: AtomicBool,
         #[cfg(feature = "file-ingestion")]
         notify: tokio::sync::Notify,
     }

     /// Read-only cooperative cancellation handle passed into query execution.
     #[derive(Clone, Default)]
     pub struct CancelToken(Option<Arc<CancelState>>);
     ```
   - `CancelToken::none()` is `CancelToken(None)` — **zero heap allocation**, **zero atomic loads** (`if let Some(state) = &self.0`), so existing un-cancelled `execute(...)` calls have zero measurable overhead.
   - `CancelSource` holds `Arc<CancelState>` and provides `new()`, `token() -> CancelToken`, `cancel()`, `is_cancelled() -> bool`.
   - `CancelSource` does **NOT** auto-cancel on `Drop` (dropping a `CancelSource` while keeping a `CancelToken` leaves the token active unless `cancel()` was explicitly called; provide `CancelGuard` or explicit `.cancel()` in callers so accidental drops don't abort queries).
3. **Preserve 100% backwards compatibility on existing `execute` methods:**
   - Keep existing signatures unchanged:
     - `Collection::execute` -> delegates to `execute_cancellable(query, &CancelToken::none(), emit)`
     - `Collection::execute_with_diagnostics` -> delegates to `execute_with_diagnostics_cancellable(query, &CancelToken::none(), emit)`
     - `FileCollection::execute` -> delegates to `execute_cancellable(query, delivery, &CancelToken::none(), emit)`
   - Add the cancellable variants:
     - `Collection::execute_cancellable<E>(&self, query: &Query, cancel: &CancelToken, emit: impl FnMut(Hit<'a, R>) -> Result<(), E>) -> Result<QuerySummary, ExecuteError<E>>`
     - `Collection::execute_with_diagnostics_cancellable<E>(&self, query: &Query, cancel: &CancelToken, emit: impl FnMut(Hit<'a, R>) -> Result<(), E>) -> Result<QueryDiagnostics, ExecuteError<E>>`
     - `FileCollection::execute_cancellable<'a, E>(&'a self, query: impl Into<Arc<Query<'static>>>, delivery: FileDelivery, cancel: &CancelToken, emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>) -> Result<FileQuerySummary, ExecuteError<E>>`
   - (If `facets` from `facet-dictionary-api` is already present when implementing, add `facets_cancellable` too; otherwise `facets` can adopt `CancelToken` cleanly.)
4. **Uniform `Error::Cancelled` semantics and sentinel fix:**
   - Update `Error::Cancelled`'s `Display` message in `crates/core/src/query/error.rs:56` from `"file build cancelled"` to `"operation cancelled"`.
   - **CRITICAL BUG GUARD (`crates/core/src/query/files.rs:206-212`):** `deliver_decoded_page` currently uses `Err(Error::Cancelled)` as an internal sentinel when the user's `emit` callback returns `Err(err)`, then inspects `if let Some(err) = callback_err.take() { return Err(ExecuteError::Callback(err)); }` afterwards. Keep checking `callback_err.take()` **FIRST** before returning `ExecuteError::Query(Error::Cancelled)` — that way a user callback error ALWAYS maps to `ExecuteError::Callback(err)`, while a real `cancel.check()?` returns `ExecuteError::Query(Error::Cancelled)`!
5. **Cancellation checkpoints (low-overhead, bounded latency):**
   - Check `cancel.check()?` at every phase boundary and at stride `CHECK_STRIDE = 64` inside tight CPU loops (amortizing the atomic load to < 1 ns/record):
     1. **Entry & Planning:** start of `execute_cancellable`, before/after `bind` & `plan`, per segment in `Collection::select` and `FileFilter::new`, per leaf in `Collection::apply` and `segment_evidence`.
     2. **Resident verification & sorting:** every 64 candidates in `Collection::verify`, every 64 rows in `sort::computed_order` (key extraction & heap drain), per key-group refill in `merge::indexed_order` / `visit_buckets`, per hit in `emit_page`.
     3. **Async file scanning (`FileCollection`):**
        - `workers::run`: cancel check before starting each worker loop iteration AND race worker `JoinSet` progress against `cancel.cancelled()` so `tasks.abort_all()` triggers immediately on cancel!
        - `ScanPass::scan_worker`: check `cancel.check()?` before `jobs.next()`, before `reader.window(...)`, and before each `loader.scan(...)` call.
        - `Reader::window` (`crates/core/src/ingestion/files/read.rs:223-276`): check `cancel.check()?` before acquiring `jobs.budget` and before `tokio::task::spawn_blocking`.
        - **`Reader::fill_batch` (`crates/core/src/ingestion/files/read.rs:278+`):** pass `cancel.clone()` into the `spawn_blocking` closure and call `cancel.check()?` **before every file open / seek / read** inside `fill_batch`! This guarantees blocking I/O threads abort immediately instead of draining an entire 256 KiB batch of files after cancellation.
     4. **File sorting & pagination:** `collect_segment_bounds` (per segment), `select_page` entry, `metadata_page` (every 64 ordinals during key extraction + before sort), `prefix_page` (per bucket), `computed_page` (before sort), `merge::file_page` (per bucket).
     5. **Payload delivery:** `deliver_page` entry, `Locator` loop (per hit), `deliver_bytes` (`crates/core/src/ingestion/files/delivery.rs:171-230`: before every window read and before every `emit` callback), `deliver_decoded_page` (before every `loader.decode` call).
6. **Race-free async notification (`CancelToken::cancelled`):**
   - Under `#[cfg(feature = "file-ingestion")]`, implement `pub async fn cancelled(&self)` strictly with the classic race-free pattern:
     ```rust
     pub async fn cancelled(&self) {
         let Some(state) = &self.0 else {
             std::future::pending::<()>().await;
             return;
         };
         loop {
             let notified = state.notify.notified();
             if state.cancelled.load(Ordering::Acquire) {
                 return;
             }
             notified.await;
         }
     }
     ```
     Notice `state.notify.notified()` is created **before** checking `state.cancelled.load(...)` and awaited in a loop, eliminating the lost-wakeup race between `cancel()` and `notified().await`!
7. **CLI & TUI integration:**
   - **CLI (`crates/cli/src/main.rs`, `runner.rs`, `lib.rs`):** Create one `CancelSource` in `main.rs`, wire `tokio::signal::ctrl_c()` to call `cancel_source.cancel()`, and pass `&cancel_token` into `run_cli` -> `execute_on_collections` -> `FileCollection::execute_cancellable`. On `ExecuteError::Query(Error::Cancelled)` exit with `ExitCode::Cancelled` (130).
   - **TUI (`crates/cli/src/tui/app.rs`):** Store `query_cancel: Option<CancelSource>` alongside `query_task: Option<JoinHandle<()>>` on `App`:
     - In `launch_query`: call `if let Some(prev) = self.query_cancel.take() { prev.cancel(); }` BEFORE dropping/aborting `query_task`, create a fresh `CancelSource`, store it in `self.query_cancel`, and pass `source.token()` into `execute_on_collections`.
     - Also cancel `self.query_cancel` immediately inside `schedule_query()` (as soon as the user types a new character, don't even wait 120ms debounce for an obsolete background query to keep burning CPU/disk!), in `trigger_rebuild`, and on TUI exit!
     - Silently ignore `ExecuteError::Query(Error::Cancelled)` when `generation` has advanced (never flash a spurious `"operation cancelled"` error banner in the TUI!).

### Explicit Non-Goals

- Do **not** add `CancelToken` to `FileLoader::records` / `LiveBuild` (it already has `LiveBuild::cancel()`).
- Do **not** add `CancelToken` to `FileCollection::save` / `compact` / `refresh` in this task (query execution only).
- Do **not** add nested/hierarchical parent-child `CancelSource` trees.

---

## 3. Detailed Architecture & Step-by-Step Implementation Specification

Follow `docs/human/coding_style.md` and `docs/human/TIGER_STYLE.md` throughout:
- Doc-comment every `struct` and `enum`, plus every subtle invariant.
- Put all tests in separate `*.test.rs` files.
- Keep every function `<= 70` lines and every line `<= 100` columns.
- Average at least 2 assertions per function.
- Zero `unsafe` code.

---

### Step 1: `CancelSource` & `CancelToken` (`crates/core/src/query/cancel.rs`)

Create `crates/core/src/query/cancel.rs` and `crates/core/src/query/cancel.test.rs`.
Declare `mod cancel;` in `crates/core/src/query/mod.rs` and re-export `CancelSource`, `CancelToken` from `crates/core/src/query/mod.rs` and `crates/core/src/lib.rs`.

```rust
use crate::Error;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Check stride for tight synchronous loops to amortize atomic loads.
pub(crate) const CHECK_STRIDE: usize = 64;

const _: () = {
    assert!(CHECK_STRIDE > 0);
    assert!(CHECK_STRIDE.is_power_of_two());
};

/// Shared cancellation flag and optional async wakeup notifier.
struct CancelState {
    cancelled: AtomicBool,
    #[cfg(feature = "file-ingestion")]
    notify: tokio::sync::Notify,
}

/// Owner that can trigger cooperative cancellation for all tokens minted from it.
#[derive(Clone)]
pub struct CancelSource(Arc<CancelState>);

impl Default for CancelSource {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelSource {
    /// Create a fresh, active (non-cancelled) cancellation source.
    pub fn new() -> Self {
        Self(Arc::new(CancelState {
            cancelled: AtomicBool::new(false),
            #[cfg(feature = "file-ingestion")]
            notify: tokio::sync::Notify::new(),
        }))
    }

    /// Mint a cloneable read-only token linked to this source.
    pub fn token(&self) -> CancelToken {
        CancelToken(Some(Arc::clone(&self.0)))
    }

    /// Signal cancellation to all linked tokens. Idempotent and thread-safe.
    pub fn cancel(&self) {
        if !self.0.cancelled.swap(true, Ordering::Release) {
            #[cfg(feature = "file-ingestion")]
            self.0.notify.notify_waiters();
        }
    }

    /// Report whether cancellation has been triggered.
    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }
}

/// Read-only handle checked cooperatively during query planning, scanning, sorting, and delivery.
#[derive(Clone, Default)]
pub struct CancelToken(Option<Arc<CancelState>>);

impl CancelToken {
    /// A zero-allocation token that is never cancelled.
    pub const fn none() -> Self {
        Self(None)
    }

    /// Report whether this token has been cancelled.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        match &self.0 {
            Some(state) => state.cancelled.load(Ordering::Acquire),
            None => false,
        }
    }

    /// Return `Err(Error::Cancelled)` if cancellation was triggered.
    #[inline]
    pub fn check(&self) -> Result<(), Error> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Wait until cancellation is triggered. Never resolves for `CancelToken::none()`.
    #[cfg(feature = "file-ingestion")]
    pub async fn cancelled(&self) {
        let Some(state) = &self.0 else {
            std::future::pending::<()>().await;
            return;
        };
        loop {
            let notified = state.notify.notified();
            if state.cancelled.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
}
```

Update `crates/core/src/query/error.rs:56`:
- Change `Self::Cancelled => f.write_str("file build cancelled")` -> `Self::Cancelled => f.write_str("operation cancelled")`.
- Check if any existing unit test asserts the exact string `"file build cancelled"` and update it if so.

---

### Step 2: Propagate Through Resident `Collection` Execution (`execute.rs`, `sort.rs`, `merge.rs`)

1. **`crates/core/src/query/execute.rs`:**
   - Add `execute_cancellable` and `execute_with_diagnostics_cancellable` taking `cancel: &CancelToken`.
   - Thread `cancel: &CancelToken` through:
     - `execute_plan`: call `cancel.check()?` at entry and before sorting.
     - `select`: call `cancel.check()?` at the start of every segment iteration and before every `self.apply(...)`.
     - `verify`: track `checked: usize`; check `if (checked & (CHECK_STRIDE - 1)) == 0 { cancel.check()?; }` inside `for slot in slots.iter()`.
     - `emit_page`: call `cancel.check()?` before each `emit(Hit { ... })`.
2. **`crates/core/src/query/sort.rs`:**
   - Add `cancel: &CancelToken` parameter to `computed_order` (L60):
     - Check `cancel.check()?` every `CHECK_STRIDE` items while extracting keys and pushing onto the heap (`top_ranks` / `Vec::push`), and inside the heapsort/drain iterator `next()` (every `CHECK_STRIDE` pops, yielding `Some(Err(Error::Cancelled))`).
3. **`crates/core/src/query/merge.rs`:**
   - Store `cancel: CancelToken` inside `Merge<'index>` (clone is O(1) or `None` zero-cost).
   - Check `self.cancel.check()?` inside `Merge::next` whenever refilling a segment cursor (`self.refill`) or popping a new `Group` from `self.heap`.
   - Pass `cancel: &CancelToken` to `indexed_order`, `prefix_buckets`, `visit_buckets`, and `file_page`.

---

### Step 3: Propagate Through Async `FileCollection` Execution (`files.rs`, `file_filter.rs`, `scan.rs`, `read.rs`, `delivery.rs`, `workers.rs`)

1. **`crates/core/src/query/file_filter.rs`:**
   - Pass `cancel: &CancelToken` to `FileFilter::new` (L147) and `segment_evidence`:
     - Call `cancel.check()?` at entry, at each segment loop iteration (L171), and before each term lookup inside `segment_evidence`.
2. **`crates/core/src/ingestion/files/workers.rs`:**
   - Update `workers::run` (L34-63) to accept `cancel: CancelToken`:
     - Check `cancel.check()?` before spawning tasks.
     - In the join loop:
       ```rust
       while !tasks.is_empty() {
           tokio::select! {
               biased;
               _ = cancel.cancelled() => {
                   tasks.abort_all();
                   return Err(Error::Cancelled);
               }
               joined = tasks.join_next() => {
                   match joined {
                       Some(Ok(Ok(()))) => {}
                       Some(Ok(Err(err))) => { tasks.abort_all(); return Err(err); }
                       Some(Err(join_err)) => { ... }
                       None => break,
                   }
               }
           }
       }
       ```
     - Note `biased;` ensures cancellation wins immediately even if a task finished simultaneously.
3. **`crates/core/src/ingestion/files/read.rs`:**
   - Update `Reader::window` (L223) to accept `cancel: &CancelToken`:
     - Call `cancel.check()?` before acquiring `jobs.budget` AND right after acquiring `jobs.budget` before `spawn_blocking`.
     - Clone `let blocking_cancel = cancel.clone();` and move it into `spawn_blocking(move || reader.fill_batch(&catalog.sources, &blocking_cancel))`.
   - Update `Reader::fill_batch` (L278+):
     - Call `cancel.check()?` at the top of the per-file / per-job loop **before** `File::open`, `seek`, or `read_exact`!
     - Also check `cancel.check()?` in any inline/mapped fill helper loop.
4. **`crates/core/src/ingestion/files/scan.rs`:**
   - Store `cancel: CancelToken` on `ScanPass` (passed from `FileCollection::scan_files`).
   - Inside `ScanPass::scan_worker` (L341-389):
     - Call `self.cancel.check()?` before `jobs.next()`, pass `&self.cancel` into `reader.window(...)`, and call `self.cancel.check()?` before each `self.loader.scan(...)` call.
5. **`crates/core/src/ingestion/files/delivery.rs`:**
   - Update `FileCatalog::deliver_bytes` (L171-230) to accept `cancel: &CancelToken`:
     - Call `cancel.check()?` before each window chunk, pass `cancel` into `reader.window(...)`, and call `cancel.check()?` before each `emit` invocation.
6. **`crates/core/src/query/files.rs`:**
   - Add `FileCollection::execute_cancellable` taking `cancel: &CancelToken`.
   - Pass `cancel` to:
     - `plan_file_query` -> `FileFilter::new`
     - `collect_segment_bounds` (check per segment)
     - `scan_files`
     - `select_page` (`metadata_page`, `prefix_page`, `computed_sort_page`, `computed_page`, `merge::file_page`, `merge::prefix_buckets`)
     - `deliver_page` -> `Locator` loop, `deliver_bytes`, `deliver_decoded_page`.
   - In `deliver_decoded_page` (L171-222):
     - Check `cancel.check()?` before `loader.decode(...)` and before invoking user `emit`.
     - Preserve callback-error precedence: `if let Some(err) = callback_err.take() { return Err(ExecuteError::Callback(err)); }` MUST remain before propagating `Err(Error::Cancelled)`!

---

### Step 4: Wire Into `obj-cli` and TUI (`crates/cli/`)

1. **`crates/cli/src/runner.rs`:**
   - Add `cancel: &CancelToken` to `execute_on_collections`, `execute_single`, `execute_multi_unsorted`, and `execute_multi_sorted`.
   - Check `cancel.check()?` between collections in `execute_multi_unsorted` and `execute_multi_sorted`, and every 64 items during multi-collection key extraction/sorting.
   - Pass `cancel` into `col.execute_cancellable(...)`.
2. **`crates/cli/src/main.rs` & `lib.rs`:**
   - Create `let cancel_source = CancelSource::new();` and spawn a lightweight Ctrl-C listener task (`tokio::spawn(async move { if tokio::signal::ctrl_c().await.is_ok() { ctrl_c_source.cancel(); } })`) in CLI (non-TUI) mode.
   - Pass `&cancel_source.token()` into `run_cli_with_cancel`.
   - Map `ExecuteError::Query(Error::Cancelled)` to `ExitCode::Cancelled` cleanly.
3. **`crates/cli/src/tui/app.rs`:**
   - Add `query_cancel: Option<CancelSource>` field to `App` (next to `query_task`).
   - Add helper `fn cancel_active_query(&mut self)`:
     ```rust
     fn cancel_active_query(&mut self) {
         if let Some(source) = self.query_cancel.take() {
             source.cancel();
         }
         if let Some(handle) = self.query_task.take() {
             handle.abort();
         }
     }
     ```
   - Call `self.cancel_active_query()` in:
     - `schedule_query()` (immediately stops stale query on keystroke!)
     - `launch_query()` (before creating the new `CancelSource` and spawning)
     - `trigger_rebuild()` and `App` shutdown/quit path.
   - In `launch_query`: create `let source = CancelSource::new(); let token = source.token(); self.query_cancel = Some(source);` and pass `&token` into `execute_on_collections`.
   - In the spawned task, if `execute_on_collections` returns `Err(ExecuteError::Query(Error::Cancelled))`, simply return without sending an error banner `AppEvent`.

---

## 4. Incremental Commit Plan

1. **Commit 1 (`cancel primitives + Collection`):** Add `crates/core/src/query/cancel.rs` + `cancel.test.rs`, update `Error::Cancelled` Display, and wire `Collection::execute_cancellable` through `execute.rs`, `sort.rs`, and `merge.rs` + unit tests.
2. **Commit 2 (`FileCollection`):** Wire `CancelToken` through `FileCollection::execute_cancellable`, `file_filter.rs`, `workers.rs`, `read.rs` (`fill_batch` blocking I/O), `scan.rs`, and `delivery.rs` + unit tests (pre-cancelled, mid-scan, mid-blocking-I/O, mid-delivery, callback error vs cancel).
3. **Commit 3 (`cli + tui + bench`):** Wire `CancelSource`/`CancelToken` into `crates/cli` (`runner.rs`, `main.rs`, `tui/app.rs`) + TUI headless cancellation test + Musenalm benchmark zero-overhead verification.

---

## 5. Verification, Unit Test Matrix & Benchmark Regression Plan

### Required Commands
```bash
cargo fmt --check
cargo test --workspace --all-targets --all-features
cargo test -p obj-core --no-default-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo run --release --example bench_musenalm_json -p obj-loader-json
```

### Required Unit Tests (`crates/core/src/query/cancel.test.rs`)
1. **Token mechanics:** `CancelToken::none()` never cancels; `CancelSource::cancel()` is idempotent and flips all cloned tokens; `cancelled().await` resolves both when already cancelled before awaiting AND when cancelled concurrently from another task (no lost-wakeup race).
2. **Pre-cancelled `Collection::execute_cancellable`:** Returns `Err(ExecuteError::Query(Error::Cancelled))` with `0` hits emitted on both indexed and unindexed queries.
3. **Mid-execution `Collection` cancel:** Cancel from inside the `emit` callback after hit 1 on a 1,000-row collection -> returns `Err(ExecuteError::Query(Error::Cancelled))` immediately without emitting hit 2; verify callback returning `Err(MyErr)` still returns `Err(ExecuteError::Callback(MyErr))` (not `Cancelled`).
4. **Pre-cancelled & mid-scan `FileCollection::execute_cancellable`:**
   - Pre-cancelled returns `Err(ExecuteError::Query(Error::Cancelled))` with `0` files opened.
   - Custom test `FileLoader` that triggers `source.cancel()` on the 2nd `scan()` call over 500 files: verify `execute_cancellable` returns `Err(ExecuteError::Query(Error::Cancelled))` and stops far short of scanning all 500 files!
   - Mid-delivery cancel during `FileDelivery::Record` / `BytesAndRecord`: verify `callback_err` returns `ExecuteError::Callback`, while `source.cancel()` returns `ExecuteError::Query(Error::Cancelled)`.
5. **TUI `App` test (`crates/cli`):** Calling `schedule_query()` cancels the previous `CancelSource` immediately.

### Required Benchmark Verification
- Run `bench_musenalm_json` before and after (3 alternating runs) to prove `CancelToken::none()` adds **0% regression** to the 150-query Musenalm pass.
- Add a quick smoke assertion in `bench_musenalm_json` verifying a pre-cancelled `CancelSource` aborts a full-scan Musenalm query in `< 1 ms` with `Error::Cancelled`.


## Implementation report

Completed 2026-12-01 on `integration/cancellation-tokens` from `main` at `9d67e53b3a`. The integration worktree at `/home/simon/source/obj-integration-cancellation-tokens` remains available for merge.

| Commit | Change |
| --- | --- |
| `5879856399` | Added cancellation sources and tokens, resident query and diagnostics APIs, and checkpoints in selection, verification, sorting, and callbacks. |
| `1d6d3b9e69` | Propagated the token across file planning, scan workers, blocking reads, sorting, and delivery. A callback that cancels and returns its own error retains that error. |
| `791025b5df` | Wired CLI Ctrl-C and TUI query replacement, rebuild, and shutdown. Added the pre-cancelled benchmark assertion. |

The original execution APIs supply a non-cancellable token that allocates nothing and performs no atomic loads. File queries use the existing optional Tokio dependency and its macros feature. Neither the dependency lockfile nor the index format changed. Cancellation is cooperative. A system call or synchronous loader callback already in progress can finish before the next checkpoint. No facet API existed on the base revision. All work was performed directly on the integration branch.

### Validation

- `cargo fmt --check` and strict workspace Clippy passed.
- `cargo test --workspace --all-targets --all-features --locked --offline` passed 304 tests. `cargo test -p obj-core --no-default-features --locked --offline` passed 142 tests and three doctests.
- Regression tests cover token clones and notifications, pre-cancelled execution, resident callback precedence, stopping a 500-file scan on its second loader call, cancellation before a queued blocking read opens a deleted file, and all four file delivery modes. The headless TUI test verifies immediate cancellation during debounce.
- A live CLI process received SIGINT during repeated queries against a temporary JSON collection and exited with status 130.
- `cargo run --release --example bench_musenalm_json -p obj-loader-json --locked --offline` passed all 150 original queries, 17 modifier checks, six regex/FTS checks, and the sub-millisecond pre-cancellation assertion.
- Three alternating release-binary runs per revision used the same Linux x86_64 host and the full 148,486-record Musenalm fixture. Original query-pass times were 704.05, 697.95, and 691.72 ms. Integration times were 667.12, 693.14, and 757.95 ms. The median fell from 697.95 to 693.14 ms (0.7%). The spread includes a slower integration run. These measurements show no median regression and do not establish an exact zero overhead.

No unresolved implementation issues. The original task and its local active copy are eligible for removal after this report is pushed.

### Review Polish

- Extracted `Collection::prefix_ordinals` from `Collection::execute_plan` (`crates/core/src/query/execute.rs`) and `catalog_term_evidence` from `segment_evidence` (`crates/core/src/query/file_filter.rs`) so both stay within the 70-line TigerStyle limit.
- Added vertical spacing between `RunError` items and restored the doc comment placement on `execute_on_collections` in `crates/cli/src/runner.rs`.
- Re-validated `cargo fmt --check`, `cargo test --workspace --all-targets --all-features`, `cargo test -p obj-core --no-default-features`, and `cargo clippy --workspace --all-targets --all-features -- -D warnings`.
