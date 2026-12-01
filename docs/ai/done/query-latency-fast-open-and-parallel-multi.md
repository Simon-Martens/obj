# Task: Eliminate First-Query `open()` Penalty & Optimize Multi-Collection Delivery

- **Task ID:** `query-latency-fast-open-and-parallel-multi`
- **Target Integration Branch:** `integration/query-latency-fast-open-and-parallel-multi`
- **Status:** Completed

---

## 1. Problem & Motivation

Empirical side-by-side profiling of `obj` CLI vs `bench_amazon_reviews` (1,000,000 files) and `examples/musenalm` (7 collections, ~146,000 files) revealed a large first-query latency spike after `FileCollection::open()`:

- `assemble_opened_collection` in `crates/core/src/ingestion/files/persist.rs` left `catalog.bases` as an empty `OnceLock::new()`.
- On the first query after `open()`, emitting the first `FileHit.ordinal` triggered `FileTable::order()` on the query thread, sorting all `N` filenames (`O(N log N)`) while re-indexing `FileTable` pages (`OnceLock::get()`) and re-parsing `Path::file_name()` inside every comparison.
- Single-shot CLI commands (and the first query after `open()` in any process) paid ~75 ms on 1M files and ~12–16 ms on Musenalm.

---

## 2. Implementation Summary

### `obj-core` (`1490a567ea`)
- **`crates/core/src/ingestion/files/catalog.rs`:** Optimized `FileTable::order()` (`sort_by_path`) to check `shared_parent` and extract flat `(&OsStr, usize)` (or `(&Path, usize)`) keys in a single pass, skip sorting entirely when `is_sorted_by_key` is already true, and tie-break deterministically by file index.
- **`crates/core/src/ingestion/files/persist.rs`:** In `map_manifest_segments`, precompute `manifest.files.order(manifest.revision, path_order)` on a scoped worker thread (`std::thread::scope`) concurrently with `routes` construction, and initialize `bases: OnceLock::from(mapped.order)` inside `assemble_opened_collection`. Zero wire-format changes (`MANIFEST_FORMAT_VERSION` unchanged).
- **`crates/core/src/ingestion/files/persist.test.rs`:** Added `open_precomputes_file_order_and_sort_by_path_handles_shared_and_mixed_parents` asserting `catalog.bases.get().is_some()` immediately after `open()` and testing shared-parent, mixed-parent, already-sorted, and `path_order = false` orderings.

### `obj-cli`
- **`crates/cli/src/runner.rs`:** Benchmark evaluation showed that spawning all 7 collections concurrently via `tokio::spawn` oversubscribed Tokio's blocking pool (`7 × workers` threads spawned simultaneously on first FTS scan, regressing 1st-query Musenalm ALL-7 from `7.3 ms` to `21.2 ms`) and caused 6× wasted delivery opens (`deliv_io=300` vs `50` on `edit_state = "Edited"`). Kept sequential collection scheduling (each collection already saturates CPU cores internally) and short-circuited `sub_delivery` to `FileDelivery::Locator` once `remaining_limit == Some(0)` so remaining collections never retain or decode unused payloads.
- **`crates/cli/src/runner.test.rs`:** Added assertions for multi-collection unsorted (`offset=0` with/without `limit`) and paged (`offset>0`) execution parity.

---

# Implementation report

## Validation Matrix

All checks passed with `--locked --offline`:
- `cargo fmt --all --check` — **PASS**
- `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings` — **PASS**
- `cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings` — **PASS**
- `cargo clippy -p obj-cli --no-default-features --all-targets --locked --offline -- -D warnings` — **PASS**
- `cargo test --workspace --all-targets --all-features --locked --offline` — **PASS**
- `cargo test --workspace --doc --all-features --locked --offline` — **PASS**
- `cargo test -p obj-core --no-default-features --locked --offline` — **PASS**
- `cargo test -p obj-cli --no-default-features --all-targets --locked --offline` — **PASS**

## Before / After Release Benchmarks

| Workload | Before | After | Speedup |
|---|---:|---:|---:|
| 1M Amazon Reviews — 1st query after `open()`, `rating = 5` (`bench_amazon_reviews`) | `70.40 ms` | **`0.29 ms`** | **243×** |
| 1M Amazon Reviews — 1st query after `open()`, `rating = 5` (CLI `Locator`) | `74.12 ms` | **`0.32 ms`** | **232×** |
| 1M Amazon Reviews — 1st query after `open()`, `rating = 5` (CLI `Record`, 50 hits) | `77.29 ms` | **`0.90 ms`** | **86×** |
| 1M Amazon Reviews — full 6-query `bench_amazon_reviews` pass | `112.89 ms` | **`48.71 ms`** | **2.3×** |
| Musenalm ALL 7 — 1st query after `open()`, `"Goethe"` (CLI `Locator`) | `20.04 ms` | **`7.33 ms`** | **2.7×** |
| Musenalm ALL 7 — 1st query after `open()`, `"Goethe"` (CLI `Record`, 50 hits = 770 KB) | `24.90 ms` | **`12.39 ms`** | **2.0×** |
| Musenalm `contents` (134k files) — 1st query after `open()`, `"Goethe"` (`Record`) | `13.94 ms` | **`3.19 ms`** | **4.4×** |
| Musenalm ALL 7 — `edit_state = "Edited"` (`Locator` / `Record`) | `0.17 ms` / `1.97 ms` | **`0.15 ms` / `2.80 ms`** (`deliv_io=50`) | Zero wasted opens |
