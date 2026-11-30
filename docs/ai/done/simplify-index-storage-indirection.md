# Simplify Index, Storage, and Catalog Indirection (`Box`, `dyn`, `Arc`)

Remove four layers of crate-internal `Box`/`dyn`/`Arc` indirection in `crates/core` while preserving every seam needed for the upcoming disk-backed index milestone (including atomic segment store swapping, mixed in-memory + disk segments, `io::Result` error propagation, and `Cow` owned/borrowed postings):

- **Part 1 (C):** Replace `Arc<dyn Store<Key>>` + `Cursor = Box<dyn DoubleEndedIterator>` with closed enums `Arc<Store<Key>>` (an 8-byte thin pointer ready for atomic swaps) and `enum Cursor<'store, Key>` (zero heap allocation on `range()`).
- **Part 2 (A + B):** Replace `Box<dyn IndexBackend>` and `Prepared<'a>`'s two `Box<dyn Fn>` closures (`Lookup` + `Check`) with closed enums `Backend` and `Prepared<'a>` (plus `needs_verify() -> bool`), deleting `storage/index_backend.rs` and eliminating 1–2 heap allocations per query term.
- **Part 3 (D):** Inline `sources: Sources` inside `FileCatalog` instead of nesting `Arc<Sources>` inside `Arc<FileCatalog>`.

## Workflow and rules

- Follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`. Never write to `docs/human/`.
- Create a fresh `integration/simplify-index-storage-indirection` branch and worktree from `main` (`f0bd540366`). Never commit or push to `main`.
- Keep every modified/new production function `<= 70` lines and `<= 100` columns.
- No public API changes are intended or permitted (all modified types/traits except `FileCatalog`'s private field layout are crate-internal).
- Keep `quick-xml` and `htmlize` unconditional (do not touch feature flags).

---

## Part 1 (C): Closed `enum Store<Key>` and `enum Cursor<'store, Key>`

**Goal:** Eliminate `dyn Store<Key>` vtable dispatch and `Box<dyn DoubleEndedIterator>` heap allocations on every range probe and indexed-sort segment cursor, while keeping:
- `Arc<Store<ScalarKey>>` as a **thin 8-byte pointer** (`size_of::<Arc<Store<ScalarKey>>>() == size_of::<usize>()`), which supports lock-free atomic swapping for disk-backed segments and mixing memory + disk segments in one `Vec<Arc<Store<ScalarKey>>>`.
- `io::Result` on all read/write methods and `Cow<'store, ...>` in `get()` / `Posting` so a future `Store::Disk(DiskStore)` + `Cursor::Disk(DiskCursor)` slots in cleanly without changing callers.

### 1.1 Update `crates/core/src/storage/mod.rs`

1. Replace the `Cursor` type alias (`Box<dyn DoubleEndedIterator...>`) with a concrete enum:
   ```rust
   /// Ordered posting cursor over one segment dictionary.
   pub(crate) enum Cursor<'store, Key: Clone> {
       Memory(std::collections::btree_map::Range<'store, Key, Slots>),
       #[cfg(test)]
       Sorted(std::slice::Iter<'store, (Key, Slots)>),
       #[cfg(test)]
       Counting {
           inner: std::collections::btree_map::Range<'store, Key, Slots>,
           visited: &'store std::sync::atomic::AtomicUsize,
       },
   }
   ```
   Implement `Iterator<Item = io::Result<Posting<'store, Key>>>` and `DoubleEndedIterator` for `Cursor<'store, Key>`:
   - `Memory(iter)`: map `(key, slots)` to `Ok(Posting { key: Cow::Borrowed(key), slots: Cow::Borrowed(slots) })` in both `next` and `next_back`.
   - `Sorted(iter)`: map `(key, slots)` to `Ok(Posting { key: Cow::Owned(key.clone()), slots: Cow::Owned(slots.clone()) })` in both `next` and `next_back`.
   - `Counting { inner, visited }`: call `inner.next()` / `inner.next_back()`; when `Some((key, slots))`, call `visited.fetch_add(1, std::sync::atomic::Ordering::Relaxed)` and return `Ok(Posting { key: Cow::Borrowed(key), slots: Cow::Borrowed(slots) })`.

2. Replace `trait Store<Key>` with a closed `enum Store<Key>` and inherent methods:
   ```rust
   /// Per-segment ordered posting dictionary. Wrapped in `Arc<Store<Key>>` so
   /// sealed segments share ownership with snapshots and remain a thin pointer
   /// for future atomic swaps to disk-backed variants.
   pub(crate) enum Store<Key> {
       Memory(Memory<Key>),
       #[cfg(test)]
       Sorted(tests::Sorted<Key>),
       #[cfg(test)]
       Failing(&'static str),
       #[cfg(test)]
       Counting {
           inner: Memory<Key>,
           visited: std::sync::atomic::AtomicUsize,
       },
   }

   const _: () = assert!(
       size_of::<Arc<Store<crate::model::ScalarKey>>>() == size_of::<usize>()
   );
   ```
   Keep `struct Memory<Key>(BTreeMap<Key, Slots>);` with direct inherent methods (`insert`, `insert_existing`, `get`, `range` returning `btree_map::Range<'_, Key, Slots>`), and implement the four methods on `impl<Key: Clone + Ord> Store<Key>`:
   - `pub(crate) fn insert(&mut self, key: Key, slot: u32) -> io::Result<bool>`
     - `Memory(inner)` → `inner.insert(key, slot)`
     - `#[cfg(test)] Sorted(inner)` → `inner.insert(key, slot)`
     - `#[cfg(test)] Counting { inner, .. }` → `inner.insert(key, slot)`
     - `#[cfg(test)] Failing(_)` → `unreachable!("failing test store is read-only")`
   - `pub(crate) fn insert_existing(&mut self, key: &Key, slot: u32) -> io::Result<bool>`
     - Same dispatch (`Failing(_)` → `unreachable!(...)`).
   - `pub(crate) fn get(&self, key: &Key) -> io::Result<Option<Cow<'_, Slots>>>`
     - `Memory(inner)` | `Counting { inner, .. }` → `Ok(inner.0.get(key).map(Cow::Borrowed))`
     - `#[cfg(test)] Sorted(inner)` → `inner.get(key)`
     - `#[cfg(test)] Failing(message)` → `Err(io::Error::other(*message))`
   - `pub(crate) fn range(&self, bounds: KeyBounds<'_, Key>) -> io::Result<Cursor<'_, Key>>`
     - `Memory(inner)` → `Ok(Cursor::Memory(inner.0.range(bounds)))`
     - `#[cfg(test)] Sorted(inner)` → `Ok(Cursor::Sorted(inner.range(bounds)))`
     - `#[cfg(test)] Counting { inner, visited }` → `Ok(Cursor::Counting { inner: inner.0.range(bounds), visited })`
     - `#[cfg(test)] Failing(message)` → `Err(io::Error::other(*message))`

   Add `#[cfg(test)]` helpers on `Store<Key>` for `field.test.rs`:
   - `pub(crate) fn counting() -> Self`
   - `pub(crate) fn take_visits(&self) -> usize` (swaps `visited` with `0` using `Ordering::Relaxed`)

3. Update `DictionaryBackend::create`:
   ```rust
   impl DictionaryBackend {
       pub(crate) fn create<Key: Clone + Ord>(self) -> Arc<Store<Key>> {
           match self {
               Self::Memory => Arc::new(Store::Memory(Memory(BTreeMap::new()))),
               #[cfg(test)]
               Self::Sorted => Arc::new(Store::Sorted(tests::Sorted(Vec::new()))),
           }
       }
   }
   ```
   *(Notice `Send + Sync + 'static` bounds are no longer needed on `create`.)*

### 1.2 Update `crates/core/src/storage/storage.test.rs`

- Replace `impl<Key: Clone + Ord + Send + Sync> Store<Key> for Sorted<Key>` with inherent methods on `impl<Key: Clone + Ord> Sorted<Key>`:
  - `pub(super) fn insert(&mut self, key: Key, slot: u32) -> io::Result<bool>`
  - `pub(super) fn insert_existing(&mut self, key: &Key, slot: u32) -> io::Result<bool>`
  - `pub(super) fn get(&self, key: &Key) -> io::Result<Option<Cow<'_, Slots>>>`
  - `pub(super) fn range(&self, (low, high): KeyBounds<'_, Key>) -> std::slice::Iter<'_, (Key, Slots)>` (returns the slice iterator directly; `Store::range` wraps it in `Cursor::Sorted`).
- `both_backends_support_point_reads_and_bidirectional_ranges` continues to test both `DictionaryBackend::Memory` and `DictionaryBackend::Sorted` unchanged.

### 1.3 Update `crates/core/src/storage/field.rs` and `crates/core/src/storage/field.test.rs`

1. In `crates/core/src/storage/field.rs`:
   - `FieldSegment::store`: `pub(super) store: Arc<Store<ScalarKey>>` (drop `dyn`).
   - `FieldSegment::writable(&mut self) -> &mut Store<ScalarKey>` (drop `dyn ... + 'static`).
   - `FieldIndex::stores`: `stores: Vec<Arc<Store<ScalarKey>>>` (drop `dyn`).
   - `field_probe`: `store: &'index Store<ScalarKey>` (drop `dyn`).
2. In `crates/core/src/storage/field.test.rs`:
   - In `a_covered_storage_read_error_is_propagated`: delete `struct ReadFailure` + `impl Store<ScalarKey> for ReadFailure`; pass `store: std::sync::Arc::new(crate::storage::Store::Failing("failed point read"))`.
   - In `bounded_range_cursor_stops_after_matching_every_requested_slot`: delete `struct CountingStore` + `impl Store<ScalarKey> for CountingStore`; use `let mut store = Store::counting();` and assert `store.take_visits() == expected_visits`.

---

## Part 2 (A + B): Closed `enum Backend` and `enum Prepared<'a>` (zero `Box<dyn>`)

**Goal:** Remove `Box<dyn IndexBackend>`, `Box<Lookup<'a>>`, `Option<Box<Check<'a>>>`, and `crates/core/src/storage/index_backend.rs`. Replace them with closed crate-internal enums `Backend` and `Prepared<'a>`, where candidate verification is represented by `needs_verify() -> bool` and delegates directly to `BoundTerm::matches`.

### 2.1 Replace `crates/core/src/storage/index_backend.rs` with `crates/core/src/storage/backend.rs`

Delete `crates/core/src/storage/index_backend.rs` and create `crates/core/src/storage/backend.rs` (wired into `storage/mod.rs` as `mod backend; pub(crate) use backend::{Backend, Prepared};`):

```rust
//! Crate-internal index backends and prepared query probes.
use std::{borrow::Cow, sync::OnceLock};

use super::{Cursor, Slots, bigram::Gram, field::FieldIndex, text::TextIndex};
use crate::{
    Comparison, Error,
    diagnostics::{IndexInventory, ScanReason},
    model::ScalarKey,
    query::{
        term::{BoundTerm, BoundValue},
        text::Needle,
    },
};

/// One collection-wide index implementation spanning its covered segments.
pub(crate) enum Backend {
    Field(FieldIndex),
    Text(TextIndex),
    #[cfg(test)]
    Stub(TestTextBackend),
}

/// Test-only whole-record backend exercising multi-index fallback and exact vs candidate routes.
#[cfg(test)]
pub(crate) struct TestTextBackend {
    pub(crate) exact_needle: &'static str,
    pub(crate) exact_slots: Slots,
    pub(crate) candidate_needle: &'static str,
    pub(crate) candidate_slots: Slots,
}

/// One term bound to one backend without heap-allocating lookup or verifier closures.
pub(crate) enum Prepared<'a> {
    Field {
        index: &'a FieldIndex,
        comparison: Comparison,
        value: &'a BoundValue<'a>,
        key: OnceLock<ScalarKey>,
        verify: bool,
    },
    Text {
        index: &'a TextIndex,
        needle: &'a Needle<'a>,
        grams: OnceLock<Vec<Gram>>,
    },
    #[cfg(test)]
    Stub {
        slots: &'a Slots,
        verify: bool,
    },
}
```

Implement methods on `Backend`:
- `pub(crate) fn prepare<'a>(&'a self, term: &'a BoundTerm<'a>) -> Result<Prepared<'a>, ScanReason>`
  - `Self::Field(index)` → `index.prepare(term)`
  - `Self::Text(index)` → `index.prepare(term)`
  - `#[cfg(test)] Self::Stub(stub)` → match `term` as `BoundTerm::Fts(needle)` with `CaseSensitivity::Sensitive`:
    - `needle.literal == stub.exact_needle` → `Ok(Prepared::Stub { slots: &stub.exact_slots, verify: false })`
    - `needle.literal == stub.candidate_needle` → `Ok(Prepared::Stub { slots: &stub.candidate_slots, verify: true })`
    - otherwise → `Err(ScanReason::UnsupportedComparison)`
- `pub(crate) fn ordered(&self, segment: usize) -> Result<Cursor<'_, ScalarKey>, Error>`
  - `Self::Field(index)` → `index.ordered(segment)`
  - `_` → `Err(Error::Storage("backend does not provide ordered reads".into()))`
- `pub(crate) fn tally(&self, inventory: &mut IndexInventory) -> Result<(), Error>`
  - `Self::Field(index)` → `index.tally(inventory)`
  - `Self::Text(index)` → `index.tally(inventory)`
  - `#[cfg(test)] Self::Stub(stub)` → counts `distinct_keys = 2`, `posting_memberships = stub.exact_slots.len() + stub.candidate_slots.len()`, returns `Ok(())`.

Implement methods on `Prepared<'a>`:
- `pub(crate) fn needs_verify(&self) -> bool`
  - `Self::Field { verify, .. }` → `*verify`
  - `Self::Text { .. }` → `true`
  - `#[cfg(test)] Self::Stub { verify, .. }` → `*verify`
- `pub(crate) fn lookup(&self, segment: usize, input: Option<&Slots>) -> Result<Option<Cow<'a, Slots>>, Error>`
  - `Self::Field { index, comparison, value, key, .. }` → `index.lookup(segment, *comparison, value, key, input)`
  - `Self::Text { index, needle, grams }` → `index.lookup(segment, needle, grams, input)`
  - `#[cfg(test)] Self::Stub { slots, .. }` → `Ok((segment == 0).then_some(Cow::Borrowed(slots)))`

*(Also re-export `#[cfg(test)] pub(crate) use backend::TestTextBackend;` from `storage/mod.rs`.)*

### 2.2 Update `crates/core/src/storage/field.rs`

1. Remove `impl IndexBackend for FieldIndex`; make `prepare`, `lookup`, `ordered`, and `tally` inherent `pub(super)` methods on `FieldIndex`:
   - `FieldIndex::seal`: `Index::new(info, Backend::Field(self))`
   - `FieldIndex::prepare<'a>(&'a self, term: &'a BoundTerm<'a>) -> Result<Prepared<'a>, ScanReason>`:
     Keep all existing validation checks (lines 140–165), and return:
     ```rust
     Ok(Prepared::Field {
         index: self,
         comparison,
         value,
         key: std::sync::OnceLock::new(),
         verify,
     })
     ```
   - `FieldIndex::lookup<'a>(&'a self, segment: usize, comparison: Comparison, value: &BoundValue<'_>, key: &std::sync::OnceLock<ScalarKey>, input: Option<&Slots>) -> Result<Option<Cow<'a, Slots>>, Error>`:
     ```rust
     self.stores
         .get(segment)
         .map(|store| {
             field_probe(
                 store.as_ref(),
                 comparison,
                 key.get_or_init(|| posting_key(value)),
                 input,
             )
         })
         .transpose()
     ```
   - `FieldIndex::ordered(&self, segment: usize) -> Result<Cursor<'_, ScalarKey>, Error>` (body unchanged).
   - `FieldIndex::tally(&self, inventory: &mut IndexInventory) -> Result<(), Error>` (body unchanged).

### 2.3 Update `crates/core/src/storage/text.rs`

1. Remove `impl IndexBackend for TextIndex`; make `prepare`, `lookup`, and `tally` inherent `pub(super)` methods on `TextIndex`:
   - `TextIndex::seal`: `Index::new(info, Backend::Text(self))`
   - `TextIndex::prepare<'a>(&'a self, term: &'a BoundTerm<'a>) -> Result<Prepared<'a>, ScanReason>`:
     ```rust
     let BoundTerm::Fts(needle) = term else {
         return Err(ScanReason::UnsupportedComparison);
     };
     if needle.folded().len() < 2 {
         return Err(ScanReason::ShortNeedle);
     }
     Ok(Prepared::Text {
         index: self,
         needle,
         grams: OnceLock::new(),
     })
     ```
   - `TextIndex::lookup<'a>(&'a self, segment: usize, needle: &Needle<'_>, grams: &OnceLock<Vec<bigram::Gram>>, input: Option<&Slots>) -> Result<Option<Cow<'a, Slots>>, Error>`:
     ```rust
     Ok(self.0.get(segment).map(|store| {
         store.candidates(
             grams.get_or_init(|| bigram::query_keys(needle.folded())),
             input,
         )
     }))
     ```
   - `TextIndex::tally(&self, inventory: &mut IndexInventory) -> Result<(), Error>` (body unchanged).

### 2.4 Update `crates/core/src/index/mod.rs` and `crates/core/src/index/index.test.rs`

1. In `crates/core/src/index/mod.rs`:
   - Replace `backend: Box<dyn IndexBackend>` with `backend: Backend`.
   - `pub(crate) fn new(info: IndexInfo, backend: Backend) -> Self { Self { info, backend } }`
   - `pub(crate) fn prepare<'a>(&'a self, term: &'a BoundTerm<'a>) -> Result<Prepared<'a>, ScanReason> { self.backend.prepare(term) }`
2. In `crates/core/src/index/index.test.rs`:
   - Line 48–56 (`segments_share_slots_and_cover_records_even_with_missing_fields`):
     Replace `assert!(probe.check.is_none());` with `assert!(!probe.needs_verify());` and `(probe.lookup)(segment, None)` with `probe.lookup(segment, None)`.
   - Lines 273–374 (`whole_record_backends_choose_their_own_queries_and_verification`):
     Replace `struct Characters` + `impl IndexBackend for Characters` with `Backend::Stub(TestTextBackend { exact_needle: "x", exact_slots: x, candidate_needle: "ze", candidate_slots: Slots::all(2) })`.
     Verify the exact same assertions:
     - `"x"` hits `[0]`, route `AccessRoute::Exact { index: 1 }`, `work_by_term[0].candidates_checked == 0`.
     - After `collection.indexes.reverse()`, `"ze"` hits `[1]`, route `AccessRoute::Candidates { index: 0 }`, `work_by_term[0].candidates_checked == 2`, `work_by_term[0].candidates_rejected == 1`.

### 2.5 Update `crates/core/src/query/plan.rs`, `query/execute.rs`, and `query/file_filter.rs`

1. `crates/core/src/query/plan.rs`:
   - Line 25 (`PlannedTerm::route`): `Ok((index, query)) if query.needs_verify() => AccessRoute::Candidates { index: *index },`
2. `crates/core/src/query/execute.rs`:
   - In `Collection::apply` (lines 151–201):
     - Remove `let scan = |...| ...;` and the `let check: &crate::storage::Check<'_> = ...` binding.
     - Call `prepared.lookup(hits.segment.index() as usize, input)?` instead of `(prepared.lookup)(...)`.
     - Return early with `if !prepared.needs_verify() { return Ok(()); }`.
     - Call `let matched = self.verify(plan.predicate, hits.segment, &hits.slots, folded)?;`.
   - In `Collection::verify` (lines 203–218):
     - Take `predicate: &super::term::BoundTerm<'_>` instead of `check: &crate::storage::Check<'_>`.
     - Call `if predicate.matches(&self.records.view(ordinal), folded)?`.
3. `crates/core/src/query/file_filter.rs`:
   - Line 208: `let slots = prepared.lookup(segment, input.as_deref())?`
   - Line 218: `if prepared.needs_verify() { Evidence::Candidates(slots) } else { Evidence::Exact(slots) }`

---

## Part 3 (D): Inline `sources: Sources` inside `FileCatalog`

**Goal:** Eliminate the redundant `Arc<Sources>` nested inside `Arc<FileCatalog>` (one fewer `Arc` layer and allocation per snapshot).

1. **`crates/core/src/ingestion/files/catalog.rs`** (line 207):
   - Change `pub(crate) sources: Arc<Sources>,` to `pub(crate) sources: Sources,`.
2. **`crates/core/src/ingestion/files/live.rs`** (line 282):
   - Change `sources: Arc::new(sources),` to `sources,`.
3. **`crates/core/src/ingestion/files/read.rs`** (lines 223–266):
   - Change `Reader::window` parameter `sources: &Arc<Sources>` to `catalog: &Arc<super::FileCatalog>`.
   - Access `catalog.sources` inside `window` and clone `let catalog = catalog.clone();` into `tokio::task::spawn_blocking(move || { reader.fill_batch(&catalog.sources)?; Ok::<_, Error>(reader) })`.
   - Keep `fill_batch`, `fill`, `open`, `map` taking `&Sources` unchanged.
4. **`crates/core/src/ingestion/files/delivery.rs`** (lines 136–175):
   - Change `deliver_bytes` receiver from `&self` to `self: &Arc<Self>` (note: `use std::sync::Arc;`).
   - Line 170: change `reader.window(&self.sources, &missing, &jobs).await?` to `reader.window(self, &missing, &jobs).await?`.
   - Call site in `crates/core/src/query/files.rs:57` (`self.catalog.deliver_bytes(...)`) needs no change because `self.catalog` is already `Arc<FileCatalog>`.
5. **`crates/core/src/ingestion/files/scan.rs`** (line 330):
   - Change `reader.window(&self.catalog.sources, rest, &jobs).await?` to `reader.window(&self.catalog, rest, &jobs).await?`.
6. **`crates/core/src/ingestion/files/files.test.rs`** (lines 815–830):
   - In `truncating_an_open_file_between_scan_windows_reports_the_stale_path`, change `let sources = &files.catalog().sources;` to `let catalog = &files.catalog;` and pass `catalog` to both `reader.window(catalog, ...)` calls.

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
   - Confirm zero remaining occurrences of `IndexBackend`, `Box<Lookup`, `Box<Check`, `dyn Store`, `Box<dyn DoubleEndedIterator`, or `Arc<Sources>` in `crates/core/src`.
   - Confirm every modified/added production function in `crates/core/src` is `<= 70` lines and `<= 100` columns.

2. **Release benchmarks vs `main` (`f0bd540366`):**
   Compare alternating release runs of `main` (`f0bd540366`) and the new branch with identical lockfile, options, and fixtures:
   - `bench_slot_intersections` (pinned to CPU 0 with `taskset -c 0`, 1 warm-up + >= 16 alternating pairs). Expect parity or improvement on short queries and build (no per-term `Box<dyn Fn>` allocations, no `dyn Store` vtables).
   - `bench_file_ingestion` (`--features file-ingestion`, CPU 0 for 1w rows, fixed performance cores for 4w rows). Expect parity or slight improvement.
   - `bench_musenalm_json` (fixed performance cores, alternating pairs, identical schemas). Expect parity or improvement on build and query pass (especially indexed-sort and range queries where `Cursor` is no longer boxed and `Store` has no vtable).
   - Investigate any reproducible regression `> 5%` before completing the task.

3. **Completion:**
   - Move this task document to `docs/ai/done/simplify-index-storage-indirection.md`, append `## Implementation report` with verification and benchmark tables, commit, and push on `integration/simplify-index-storage-indirection`.

## Implementation report

Completed `simplify-index-storage-indirection` on 2026-11-30, based on `main`
at `f0bd540366`. All work was done on `integration/simplify-index-storage-indirection`.

- Field segments and snapshots share a thin `Arc<Store<Key>>`. A compile-time assertion
  checks its pointer width. Range and ordered reads return a concrete double-ended cursor.
  The store boundary retains fallible reads and writes plus borrowed or owned postings.
- Each index holds a concrete backend. Each planned term stores its lookup parameters
  inline and lazily computes a field key or text grams on first lookup. Exact lookups
  skip verification. Candidate and scan routes evaluate the bound predicate directly.
- A file catalog owns its sources. Blocking read jobs hold a reference-counted catalog
  snapshot until the window has been filled. Its source versions, file order, and index
  coverage therefore belong to the same snapshot.
- The sorted, counting, failing, and stub backend variants are test-only. Existing tests
  cover owned and borrowed postings, forward and reverse reads, bounded cursor consumption,
  storage errors, exact and candidate diagnostics, and truncation between scan windows.

### Verification

`cargo fmt --check` passed. Each strict Clippy configuration passed:

```sh
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo clippy -p obj-core --all-targets -- -D warnings
```

`cargo test --workspace` and `cargo test --workspace --all-features` each passed
138 core tests, 6 loader tests and 5 doctests. `cargo test -p obj-core --lib` passed
106 tests. Checked modified production functions against the 70-line and 100-column
limits. The six obsolete type patterns named in the task have zero matches in
`crates/core/src`.

### Release measurements

Built both revisions in the same worktree with rustc 1.100.0 on an Intel Core
i9-13900K, using the same lockfile, fixtures, and release commands:

```sh
cargo build --locked --release --features file-ingestion --example bench_file_ingestion --example bench_slot_intersections
cargo build --locked --release -p obj-loader-json --example bench_musenalm_json
```

Each series used one warm-up pair and then alternated which revision ran first.
The tables show medians. Slot queries ran on CPU 0 in 24 measured pairs over
32,768 records. File ingestion used 16 pairs over 4,096 records, retaining 1-worker
rows from CPU 0 runs and 4-worker rows from CPUs 0,2,4,6. Each file invocation
reports three internal samples per row, whose median counts once. Musenalm ran
eight pairs on CPUs 0,2,4,6,8,10,12,14 over the same seven collections. Slot and
file times are in microseconds except the slot build. Musenalm times are in
milliseconds, with build time summed across collections.

| Measurement | Main | Integration | Change |
| --- | ---: | ---: | ---: |
| Slot build (ms) | 18.838 | 18.854 | +0.1% |
| sparse/sparse | 0.770 | 0.737 | -4.3% |
| sparse/dense | 0.693 | 0.657 | -5.1% |
| dense/sparse | 0.751 | 0.733 | -2.4% |
| dense/dense | 1.144 | 1.126 | -1.5% |
| sparse then dense text | 3.229 | 3.229 | +0.0% |
| sparse then selective text | 2.541 | 2.497 | -1.7% |
| dense text then sparse | 1325.945 | 1372.744 | +3.5% |
| dense then selective text | 83.412 | 85.743 | +2.8% |
| field OR and subtraction | 1.907 | 1.879 | -1.5% |
| packed 1w build | 1726.000 | 1820.500 | +5.5% |
| packed 1w scan Locator | 672.500 | 676.000 | +0.5% |
| packed 1w scan Bytes | 970.500 | 955.000 | -1.6% |
| packed 1w all Bytes | 480.000 | 461.000 | -4.0% |
| separate 1w build | 9990.000 | 10398.000 | +4.1% |
| separate 1w scan Locator | 4255.000 | 4201.000 | -1.3% |
| separate 1w scan Bytes | 4499.000 | 4415.000 | -1.9% |
| separate 1w all Bytes | 3901.000 | 3872.000 | -0.7% |
| packed 4w build | 1416.000 | 1410.500 | -0.4% |
| packed 4w scan Locator | 346.500 | 352.000 | +1.6% |
| packed 4w scan Bytes | 563.500 | 531.000 | -5.8% |
| packed 4w all Bytes | 319.000 | 317.000 | -0.6% |
| separate 4w build | 4439.000 | 4383.500 | -1.3% |
| separate 4w scan Locator | 2367.000 | 2349.000 | -0.8% |
| separate 4w scan Bytes | 2541.500 | 2495.000 | -1.8% |
| separate 4w all Bytes | 3981.000 | 3964.500 | -0.4% |
| Musenalm build, seven collections (ms) | 450.589 | 447.437 | -0.7% |
| query_pass_ms | 3126.719 | 3062.776 | -2.0% |
| total_ms | 3578.368 | 3518.851 | -1.7% |
| Q035 | 0.012 | 0.012 | -3.9% |
| Q046 | 0.079 | 0.077 | -3.1% |
| Q052 | 0.937 | 0.911 | -2.7% |
| Q126 | 0.193 | 0.189 | -2.1% |
| Q134 | 1.053 | 1.009 | -4.1% |
| Q141 | 2.301 | 2.136 | -7.2% |
| Q150 | 1.639 | 1.524 | -7.0% |

All 150 queries agreed on matches, emitted rows, and candidates across both revisions
on all 148,486 records. All page-size checks passed. Both revisions retained the
historical manifest differences for Q020 (165 versus 163) and Q027 (2,114 versus 215).
Q035 and Q046 exercise ranges. Q134 and Q141 combine a range with a single sort key.

The packed single-worker build measured 5.5% slower in the first series. In 24 additional
alternating pairs on CPU 0 its median was 1,736 µs on main and 1,758 µs on integration
(+1.3%). Build input was 262,144 bytes on each revision. Median build allocations fell
from 12,461 to 12,459. The larger initial timing difference did not reproduce.

Global text query Q003 took 6.461 ms versus 7.005 ms (+8.4%) initially. Both binaries
opened 2,948 files for 2,948 candidates and returned 2,866 matches. Median cumulative scan
worker time fell from 23.50 to 23.07 ms. In a second eight-pair Musenalm series on the
same cores, Q003 took 6.566 versus 6.515 ms (−0.8%). The full query pass was 1.2% faster
on repeat and the Q141 range-and-sort query was 6.1% faster. The initial Q003 slowdown
did not reproduce.

Implementation commit `4285107006` is on the integration branch. No subtask worktrees
were created. The integration worktree remains at
`/home/simon/source/obj-integration-simplify-index-storage-indirection` for merge review.
