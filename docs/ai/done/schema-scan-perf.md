# Task Specification: Single-Pass Parallel Schema Scanning & Search-Pipeline Fusion

- **Task ID**: `schema-scan-perf`
- **Status**: Ready for implementation
- **Base**: `main` (`82401f3322`, which includes schema validation, `multiple_of`, `contains`, `content`, nested `unique`, and temporal bounds). Create integration branch `integration/schema-scan-perf` and worktree `../obj-integration-schema-scan-perf` from `main`.
- **Goal**: Make **unindexed** and **mixed (indexed + unindexed)** schema validation fast and scalable across large collections by:
  1. **Single-pass streaming record evaluation (`ScanPlan`)** — replace O(#scan_rules) repeated `record.read(...)` passes per record with **one** tree-driven streaming pass over all `RecordScan` rules (including nested `unique: true` extraction).
  2. **Single-pass unindexed `unique: true` (`KeyOccurrences`)** — eliminate double file opens (`4,096` → `2,048` files opened on 2,048 records) by fusing non-unique scan checks and compact unique-key occurrence tracking into one pass.
  3. **Bitmap-only indexed summarization in mixed schemas (`--validate`)** — never re-evaluate indexed rules per record when a schema mixes indexed and unindexed fields.
  4. **Piggybacking on `FileCollection`'s parallel search scanner (`scan.rs` / `workers::run`)** — parallelize schema scanning across `self.workers` with file-grouped coalesced read windows (`read::Reader`), reusable `L::Scratch`, deterministic deduplicated `FsStatCache`, and **fused search-filter + schema-validation + `RetainStrategy` payload retention** so filtered schema queries open each candidate file at most **once** instead of 2–3 times, and indexed schema rules prune `pending` search candidates *before* opening files!
- **Explicit Non-Goals (Out of Scope)**:
  - Adding new schema language features or changing public API / CLI flags / JSON output formats.
  - Using bigram/FTS indexes for schema validation (deferred; lossy cross-field bigrams cannot prove validity and only help a narrow `ValidOnly` subset).
  - Adding new third-party dependencies (`Cargo.toml` / `Cargo.lock` untouched).
  - Changing on-disk segment/manifest formats or touching `docs/human/`.

---

## 1. Repository Rules & Hard Constraints

Before starting, read `docs/ai/README.md`, `docs/ai/goals/`, `docs/human/TIGER_STYLE.md`, `docs/human/coding_style.md`, and `docs/human/reimplement.md`.

1. **Zero new dependencies**: Do not modify `Cargo.toml` or `Cargo.lock`.
2. **Feature independence**: `cargo test -p obj-core --no-default-features` MUST pass. `ScanPlan`, `KeyOccurrences`, single-pass record evaluation, and bitmap-only indexed summarization live in `crates/core/src/schema/` with zero Tokio dependency. Parallel file-worker scanning lives under `#[cfg(feature = "file-ingestion")]` in `crates/core/src/ingestion/files/` and `crates/core/src/query/`.
3. **TigerStyle discipline**:
   - Hard maximum of **70 lines per function** across all newly added and modified production functions.
   - Zero `unsafe` code.
   - Include paired precondition/postcondition `assert!` / `debug_assert!` invariants in all new functions (worker bounds, slice bounds, rule indices, `KeyOccurrences` transitions, `ScanPlan` subtree flags).
   - Standalone `*.test.rs` files only (never inline `mod tests`).
4. **Exact Behavioral Parity (STRICT)**:
   - Every `ValidationResult` (`valid`, `violations` including exact deterministic rule order, `path`, `ViolationKind`, `actual_value`, `truncated`) and every `SchemaSummary` (`checked`, `valid`, `invalid`, `by_rule`, `fs_stats_performed`) MUST match the existing semantics 100% — regardless of worker count (`workers = 1` vs `workers = 16`), JSON key ordering in source files, or segment boundaries!
   - `files_opened` and `candidates_scanned` MUST be strictly less than or equal to the base revision across every workload (and strictly halved on unindexed `unique` workloads and fused search+schema workloads).
   - **Zero-cost when unused**: Queries without an attached schema must have zero extra allocations or measurable latency regression.

---

## 2. Diagnosis of Current Bottlenecks (Exact Code Locations)

| # | Bottleneck | Current Code | Impact |
|---|---|---|---|
| 1 | **Re-parsing each record once per `RecordScan` rule** | `crates/core/src/schema/report.rs:230-258` loops `for (i, r) in self.rules.iter().enumerate()` calling `scan_rule::scan` (and `count_record` loops calling `extract::visit`). | A schema with 15 unindexed fields (`required` + `value`) re-streams/re-parses each record's JSON **~25–30×**. |
| 2 | **Serial single-threaded schema scanning** | `crates/core/src/query/file_schema.rs:168-195` (`schema_read`) calls `deliver_page` in 256-record chunks and executes `ex.inspect` / `ex.count_record` serially on the caller thread, segment by segment. | Does not scale across CPU cores; cannot reuse `read::Reader` coalesced windows across segments or retain page bytes (`RetainStrategy`). |
| 3 | **Mixed indexed + unindexed `--validate` re-checks indexed rules per record** | `crates/core/src/query/file_schema.rs:130-156` & `resident_schema.rs:70-85`: whenever `ex.needs_scan()` is true, `summarize_segment` is skipped and `ex.inspect` runs ALL rules (indexed + scan) for every record. | Wastes `forward_keys` + `key_failure` + `FieldViolation` string allocations on already-proven indexed rules during summary validation. |
| 4 | **Double file opens for unindexed `unique: true`** | `crates/core/src/query/file_schema.rs:97-111`: Pass 1 opens all files in `count_record`, then Pass 2 opens all files again in `schema_filter`. | Opens `2N` files (e.g. `4,096` files for `2,048` records) even for `--validate` / `ValidOnly` / `InvalidOnly`. |
| 5 | **Unfused search-filter scan + schema scan + delivery** | `crates/core/src/query/file_schema.rs:68-73` calls `select_live_ordinals_with_relations` (opens `pending` files via `scan_files`, discards decoded records & retained bytes), then `schema_filter` re-opens all matching files, then `deliver` re-opens final page files. | Up to **3 file opens per record** on filtered schema queries; indexed schema rules also fail to prune `pending` search candidates before opening files. |

---

## 3. Pillar 1: Single-Pass Streaming Scan Evaluator (`crates/core/src/schema/scan_plan.rs`)

### 3.1 Immutable `ScanPlan` Built Once in `Execution::new`

Create `crates/core/src/schema/scan_plan.rs` (with `scan_plan.test.rs`) defining a compact, immutable, `Send + Sync` plan indexed by `node_id: usize` (matching `CompiledSchema.nodes`):

```rust
/// Per-node `RecordScan` obligations compiled once from `rules` for single-pass traversal.
#[derive(Clone, Debug, Default)]
pub(super) struct NodeScan {
    /// True if this node or any descendant has a non-unique `RecordScan` rule.
    pub scan_subtree: bool,
    /// True if this node or any descendant has a `RecordScan` `Check::Unique` rule.
    pub unique_subtree: bool,
    pub required_rule: Option<usize>,
    pub value_rule: Option<usize>,
    pub keys_rule: Option<usize>,
    pub array_rule: Option<usize>,
    pub items_rule: Option<usize>,
    pub contains_rule: Option<usize>,
    pub unique_rule: Option<usize>,
}

/// Immutable single-pass traversal plan shared across parallel workers.
#[derive(Clone, Debug)]
pub(super) struct ScanPlan {
    pub nodes: Vec<NodeScan>,
    /// Total number of rules in `Execution.rules` (for sizing `by_rule` bitsets/counts).
    pub rule_count: usize,
    /// Rule indices of `RecordScan` `Check::Unique` rules (for compact worker maps).
    pub scan_unique_rules: Vec<usize>,
    /// True if any non-unique `RecordScan` rule exists.
    pub has_non_unique_scan: bool,
}
```

**Invariants (asserted in `ScanPlan::build`)**:
- `nodes.len() == schema.nodes.len()`.
- Every `RecordScan` rule in `rules` is assigned to its exact slot on `nodes[r.node]`, and `scan_subtree` / `unique_subtree` are propagated upward to every ancestor up to root (`node_id = 0`)!
  - **CRITICAL SUBTLETY**: How to propagate `unique_subtree` upward across `items` and `content.schema`?
    - In `CompiledSchema`, store `pub parent: Option<usize>` on `plan::Node` (set in `CompiledSchema::add` when pushing child nodes for `fields`, `items`, `contains`, `content_schema` — root has `parent: None`)!
    - Propagating upward is then a trivial 4-line loop:
      ```rust
      let mut cur = Some(r.node);
      while let Some(id) = cur {
          mark(&mut nodes[id]);
          cur = schema.nodes[id].parent;
      }
      ```
    - Assert that propagation terminates in `<= SCHEMA_DEPTH_MAX + 1` steps!

### 3.2 Three Single-Pass Entry Points (Zero Redundant Allocations!)

All three walk the record from root (`id = 0`) calling `record.read(...)` **AT MOST ONCE per visited container**, descending ONLY into fields/elements/content where `scan_subtree` (or `unique_subtree` when extracting unique keys) is `true`:

1. **Fast Bulk Summary / Filter Mode — `scan_plan::eval_bulk(...)`**:
   - Used by `--validate` (`summary == true`) and bulk `ValidOnly` / `InvalidOnly` filtering (`summary == false`).
   - **Signature**:
     ```rust
     pub(super) struct BulkOutcome {
         /// True if any non-unique `RecordScan` rule failed on this record.
         pub failed: bool,
     }

     /// Walk `record` once, evaluating all non-unique `RecordScan` rules and optionally extracting
     /// all `RecordScan` unique keys in the same pass.
     /// - When `failed_rules` is `Some(flags)` (`summary == true`), sets `flags[rule_idx] = true`
     ///   for each failing non-unique `RecordScan` rule without short-circuiting other rules, and
     ///   uses short-circuit `Collector::new(options, true)` internally so no `ViolationKind` /
     ///   `actual_value` strings are retained past detecting a rule failure!
     /// - When `failed_rules` is `None` (`ValidOnly` / `InvalidOnly` filter), short-circuits the
     ///   entire record walk immediately on the first failing non-unique `RecordScan` rule
     ///   (unless `on_unique` is `Some`, in which case unique extraction still completes!).
     pub(super) fn eval_bulk(
         v: &mut Validator<'_>,
         plan: &ScanPlan,
         record: &dyn Record,
         mut failed_rules: Option<&mut [bool]>,
         mut on_unique: Option<&mut dyn FnMut(usize, EnumKey)>,
     ) -> Result<BulkOutcome, Error>
     ```
   - **Check what happens inside `eval_bulk` at node `id`**:
     - `ns = &plan.nodes[id]`, `node = &v.schema.nodes[id]`.
     - If `!ns.scan_subtree && (on_unique.is_none() || !ns.unique_subtree)`: return immediately without even reading `record`!
     - On scalar / container value event `e`:
       - **Container descent is independent of `ns.value_rule`**: Whenever `matches!(e, Event::Object) && node.field.kind == SchemaType::Object`, set `frame.object = true`; whenever `matches!(e, Event::Array) && node.field.kind == SchemaType::Array`, set `frame.array = true` — even when `ns.value_rule.is_none()` (e.g. root `Object` or an indexed parent `Object` with unindexed children!).
       - If `let Some(ri) = ns.value_rule` (and not already marked failed):
         - Run `v.check_event_into(e, id, &mut path, &mut probe)` with `probe = Collector::new(v.options, true)?`.
         - If `!probe.result.valid`: mark rule `ri` failed (`outcome.failed = true`; if `failed_rules` is `Some`, set `flags[ri] = true`; if `failed_rules.is_none() && on_unique.is_none()`, return `Break(())` immediately!). Note: if `e` was NOT the expected container kind (`!frame.object && !frame.array`), we do not descend into children (`Break(())`), matching `record_eval.rs` and `scan_rule.rs` 100%.
       - If `on_unique.is_some()` and `let Some(ui) = ns.unique_rule`:
         - If `!matches!(e, Event::Null)` and `let Some(key) = canonical_event_key(e, v.options.strict_scalar_tags)?`:
           call `on_unique(ui, key)`.
       - If `on_unique.is_some()` and `let Some(content_id) = node.content_schema` and `plan.nodes[content_id].unique_subtree`:
         - If `e` is a string-like scalar (`!matches!(e, Event::Relation { .. })`, `e.string_text()`), decode + parse JSON and recurse into `eval_unique_only(&parsed, content_id, ...)` to extract unique keys! (On decode/parse failure, emit 0 keys and return `Ok(())`.)
     - On `Event::Object`:
       - Track `seen_required` bitset/vec ONLY for direct children whose `required_rule.is_some()` (note: a `SmallVec`-free fixed or `Vec<bool>` / `BTreeSet<usize>` of unseen children).
       - For each `Event::Field(k, child)`:
         - If `let Some(&next) = node.children.get(k)`:
           - Mark `next` seen (if `plan.nodes[next].required_rule.is_some()`).
           - If `plan.nodes[next].scan_subtree || (on_unique.is_some() && plan.nodes[next].unique_subtree)`:
             recurse on `(child, next)`.
         - Else if `let Some(ri) = ns.keys_rule`:
           - Mark rule `ri` failed!
       - After `record.read(...)`: for any child `child_id` of `node` with `plan.nodes[child_id].required_rule == Some(ri)` not in `seen`: mark rule `ri` failed!
     - On `Event::Array`:
       - Single loop over `Event::Element(child)` handles ALL FOUR array obligations simultaneously:
         1. `ns.array_rule`: count `len`, check `unique_items` via `Frame::duplicate`.
         2. `ns.items_rule`: probe `v.visit(child, node.item.unwrap(), &mut elem_path, &mut probe)` (short-circuiting `items_rule` once failed in `eval_bulk`!).
         3. `ns.contains_rule`: count `contains_matches += u64::from(v.contains_match(child, node, &mut elem_path)?)` (skipping further `contains_match` probes once `max.is_none() && contains_matches >= min`!).
         4. `on_unique.is_some()` and `node.item.is_some_and(|it| plan.nodes[it].unique_subtree)`: recurse into `node.item.unwrap()` with `unique_only` (only extracting unique keys — note: do NOT run `ns.items_rule` twice; either extract unique keys in the same `eval_bulk` recursion or pass `eval_scan = false` once `items_rule` already failed!).
       - After `record.read(...)`:
         - If `let Some(ri) = ns.array_rule`: check `min_items` / `max_items`.
         - If `let Some(ri) = ns.contains_rule`: check `contains_bounds()` against `contains_matches`.
   - **CRITICAL CHECK ON `ns.items_rule` + `unique_subtree` inside `items`**:
     - Notice that inside `items`, `node.item` has `direct == false`, so `plan.nodes[item_id]` has NO `required_rule`/`value_rule`/`keys_rule`/`array_rule`/`items_rule`/`contains_rule` (those are all validated recursively by `Validator::visit` under the enclosing `ns.items_rule`), ONLY `unique_rule` / `unique_subtree`!
     - Therefore:
       - If `ns.items_rule` is active: run `Validator::visit(child, item_id, ...)` (stopping once `items_rule` fails in bulk mode).
       - If `on_unique.is_some() && plan.nodes[item_id].unique_subtree`: run `eval_unique_only(child, item_id, ...)` (which walks ONLY `unique_subtree` edges, zero redundant checks!).
       - Wait: if `child` is a single object inside `items` (e.g. `contributors[].email`), `Validator::visit` + `eval_unique_only` can EVEN be combined, or keeping `eval_unique_only` separate on `child` is already O(1) on tiny array elements and keeps both functions `< 50` lines and bug-proof! **LOCK**: Keep `eval_unique_only` a clean `< 50`-line helper for `unique_subtree` extraction inside `items` / `content.schema` and for `unique_scope \ query_scope` records!

2. **Unique-Only Mode — `scan_plan::extract_all_unique(...)`**:
   - Used for records in `unique_scope \ query_scope` (when `UniquenessScope::Collection` is wider than a query filter) and for `Annotate` mode when `scan_unique() == true`.
   - Walks the record **ONCE** following ONLY `unique_subtree == true` edges (skipping all non-unique fields!), calling `on_unique(rule_idx, key)` for every `RecordScan` `Check::Unique` rule!

3. **Detailed Per-Hit Mode — `scan_plan::eval_detailed(...)`**:
   - Used ONLY during final hit delivery (`Execution::inspect(..., summary = false, short = false)`) for the small delivered page (e.g. 20–100 hits).
   - Walks the record **ONCE** for all non-unique `RecordScan` rules, collecting per-rule violations into `BTreeMap<usize, Collector>` (keyed by `rule_idx`).
   - Exact wiring in `Execution::inspect`:
     1. If `self.scan_plan.as_ref().is_some_and(|p| p.has_non_unique_scan)` and `let Some(rec) = record`: call `scan_plan::eval_detailed(&mut v, plan, rec)?` ONCE to produce `mut scan_violations: BTreeMap<usize, Collector>`.
     2. Iterate `for (i, r) in self.rules.iter().enumerate()` in exact ascending `rule_idx` order:
        - If `r.route == SeenPaths || self.failed[i].get(s).is_some_and(|m| !m.contains(slot))` → `continue`.
        - If `r.check == Check::Unique` → call `self.report_duplicate(i, s, slot, record, &mut local)?`.
        - Else if `r.route == ValidationRoute::RecordScan` → take `scan_violations.remove(&i)`.
        - Else → call `indexed_report(r, s, slot, &mut v, &mut local)?`.
        - Merge `local` into `out` and stop when `out.done()`.
   - **Guarantee**: Produces **100% byte-for-byte identical `ValidationResult`** (same violation ordering, same `truncated`, same `actual_value`) as the current per-rule `inspect` loop — regardless of JSON key ordering in the source file!
   - Also store `scan_plan: Option<Arc<ScanPlan>>` directly on `Execution<'a>` (constructed once in `Execution::new` when `needs_scan()` is `true`), so parallel workers share the `Arc<ScanPlan>` with zero cloning.

---

## 4. Pillar 2: Single-Pass Unindexed `unique: true` (`KeyOccurrences`)

### 4.1 Compact `KeyOccurrences` Map (`crates/core/src/schema/unique.rs`)

Add `KeyOccurrences` in `crates/core/src/schema/unique.rs` (zero heap allocation per unique key!):

```rust
/// Tracks occurrences of one canonical scalar key across live records in `UniquenessScope`.
#[derive(Clone, Debug)]
pub(crate) enum KeyOccurrences {
    /// Seen once at `(segment, slot)` — no heap allocation.
    Once { segment: u32, slot: u32 },
    /// Seen two or more times across one or more records.
    Duplicate {
        /// Total non-null scalar occurrences (includes intra-record duplicates).
        count: u64,
        /// Every `(segment, slot)` containing this key (deduplicated per record or merged into Slots).
        slots: Vec<(u32, u32)>,
    },
}

#[derive(Clone, Debug, Default)]
pub(crate) struct UniqueAccumulator(pub(crate) BTreeMap<EnumKey, KeyOccurrences>);
```

**Operations (all strictly < 35 lines, with paired assertions)**:
1. `UniqueAccumulator::record(&mut self, key: EnumKey, segment: u32, slot: u32)`:
   - If absent: insert `KeyOccurrences::Once { segment, slot }`.
   - If `Once { segment: s0, slot: sl0 }`: transition to `Duplicate { count: 2, slots: if (s0, sl0) == (segment, slot) { vec![(s0, sl0)] } else { vec![(s0, sl0), (segment, slot)] } }`!
     - Notice: if a single record has `[{"email": "a"}, {"email": "a"}]`, `count` becomes `2` while `slots` stores `(s0, sl0)` once!
   - If `Duplicate { count, slots }`: `*count += 1; if slots.last() != Some(&(segment, slot)) { slots.push((segment, slot)); }`.
   - Assert postcondition: for `Duplicate`, `count >= 2` and `!slots.is_empty()`.
2. `UniqueAccumulator::merge(&mut self, other: Self)` (merging worker-local accumulators after parallel scan!):
   - For each `(key, occ)` in `other.0`:
     - If absent in `self`: insert `(key, occ)`.
     - If `Once` + `Once` → `Duplicate { count: 2, slots: dedup([a, b]) }`.
     - If `Once` + `Duplicate` / `Duplicate` + `Once` / `Duplicate` + `Duplicate` → sum `count`, extend `slots`.
3. `UniqueAccumulator::finalize(self, segments: usize, scope: &[Slots]) -> (Counts, Vec<Slots>)`:
   - Allocates `failed: Vec<Slots> = vec![Slots::default(); segments]` and `counts = Counts::default()`.
   - For every `(key, occ)` in `self.0`:
     - Ignore `KeyOccurrences::Once { .. }`!
     - For `KeyOccurrences::Duplicate { count, slots }`:
       - Assert `count >= 2`.
       - Insert `(key, count)` into `counts.0`.
       - For `(seg, slot)` in `slots`: if `scope[seg as usize].contains(slot)`: `failed[seg as usize].insert(slot);`.
   - Returns `(counts, failed)`.

### 4.2 Why This Eliminates the Second File Pass

- During Pass 1 (parallel worker scan), each worker holds `local_uniques: Vec<UniqueAccumulator>` (one per `scan_unique_rules` entry) AND evaluates all non-unique `RecordScan` rules on every in-scope record in the **same single read**!
- After `workers::run` returns, the coordinator merges worker `local_uniques` (in deterministic order) and calls `finalize(segments, &scope)`:
  - `self.counts[rule_idx]` is populated (ready for `report_duplicate` during page delivery!).
  - `self.failed[rule_idx]` is populated with the exact `Vec<Slots>` of every record in `scope` that failed that unique rule!
- **Result**:
  - `schema_filter` NEVER opens files a second time!
  - In `measure.py --nested-unique` (unindexed scan), `files_opened` drops from **`4,096` → `2,048`** (2× fewer file opens!).
  - Even for resident `Collection::validate` / `execute_schema`, the second pass over resident records is completely eliminated!

---

## 5. Pillar 3: Bitmap-Only Indexed Summarization in Mixed Schemas

### 5.1 Split `Execution` Summary Accounting Cleanly (`crates/core/src/schema/report.rs`)

Currently `Execution::summarize_segment` only runs when `!ex.needs_scan()`. Fix this for **both** `FileCollection` and resident `Collection`:

1. Add `pub fn summarize_indexed_rules(&mut self, scope: &[Slots]) -> Vec<Slots>` on `Execution`:
   - For every segment `s` in `0..scope.len()`:
     - Computes `indexed_bad[s] = self.indexed_invalid(s)` (already bounded to `scope[s]`).
   - For every indexed rule `i` (`r.route != RecordScan && r.route != SeenPaths`):
     - `self.summary.by_rule[i].violating_records = self.failed[i].iter().map(Slots::len).sum();`
   - Returns `indexed_bad: Vec<Slots>`.
2. Add `pub fn finish_summary(&mut self, scope: &[Slots], total_bad: &[Slots], scan_rule_counts: &[u64])`:
   - Asserts `scope.len() == total_bad.len()` and `scan_rule_counts.len() == self.rules.len()`.
   - For `(s, bad)` in `scope.iter().zip(total_bad)`:
     - Assert `bad.len() <= s.len()`.
     - `self.summary.checked += s.len();`
     - `self.summary.invalid += bad.len();`
     - `self.summary.valid += s.len() - bad.len();`
   - For `(i, r)` in `self.rules.iter().enumerate()`:
     - If `r.route == ValidationRoute::RecordScan`:
       - If `r.check == Check::Unique`: `self.summary.by_rule[i].violating_records = self.failed[i].iter().map(Slots::len).sum();`
       - Else: `self.summary.by_rule[i].violating_records = scan_rule_counts[i];`
   - Updates `self.summary.fs_stats_performed = self.fs.stats_performed();`.
3. **Result**:
   - When a schema has 10 indexed fields + 1 unindexed field:
     - Indexed rules are summarized in O(1) via bitmap popcount (`summarize_indexed_rules`).
     - The scan pass ONLY evaluates the 1 unindexed rule (`ScanPlan` has `scan_subtree == true` for only that 1 field!).
     - `total_bad[s] = indexed_bad[s] ∪ scan_bad[s] ∪ scan_unique_bad[s]`.
     - Zero per-record evaluation of indexed rules during `--validate`!

---

## 6. Pillar 4: Thread-Safe Deterministic `FsStatCache` & `'static` `CatalogRelations`

To run schema validation inside `workers::run` (which spawns `'static + Send` Tokio tasks):

### 6.1 Shared Two-Level `SharedFsStatCache` (`crates/core/src/schema/syntax.rs`)

- Keep `FsStatCache` single-threaded for resident / `--no-default-features` paths, and add a tiny thread-safe wrapper `SharedFsStatCache` (using `std::sync::{Arc, Mutex}`, zero external crates!):
  - Inside `Execution`, store `fs: FsStatCache` as today; before spawning parallel workers, move or seed `Arc<Mutex<FsStatCache>>` (transferring any entries already cached during indexed `ex.prepare`!), and after workers finish, move the updated `FsStatCache` back into `Execution.fs`!
  - Each parallel worker wraps `&Arc<Mutex<FsStatCache>>` with a worker-local L1 `HashMap<Box<str>, FsStatus>` (capped at `FS_STAT_CACHE_MAX`):
    1. L1 lookup (zero locking!).
    2. On L1 miss: lock shared `Mutex<FsStatCache>`, call `shared.lookup_or_stat(path)` (which checks the shared L2 map and ONLY calls `std::fs::metadata` + increments `stats_performed` on L2 miss!), insert result into L1, unlock!
  - **Guarantees**:
    - Zero lock contention on repeated paths within a worker.
    - Hard memory bound preserved: both L1 and L2 stop inserting at `FS_STAT_CACHE_MAX` (65,536 entries), matching the existing `FsStatCache` behavior.
    - For up to `FS_STAT_CACHE_MAX` distinct paths, every unique filesystem path is `stat()`'d **at most once across all workers** and `SchemaSummary.fs_stats_performed` is **100% deterministic** regardless of worker count.
    - **Above `FS_STAT_CACHE_MAX`**: preserve the existing base behavior — stop inserting into L1/L2 and stat directly on each probe, counting every actual `std::fs::metadata` call in `fs_stats_performed` (slight scheduling-dependent variance on repeated overflow paths above 65,536 distinct paths is expected and acceptable to keep memory strictly bounded).

### 6.2 `'static` `CatalogRelations` (`crates/core/src/query/file_schema.rs`)

- Add:
  ```rust
  #[derive(Clone)]
  pub(super) struct CatalogRelations {
      catalogs: Arc<std::collections::BTreeMap<String, Arc<crate::ingestion::files::FileCatalog>>>,
  }
  ```
- Built from `&FileIndex<L>` in O(#collections) by cloning each collection's `Arc<FileCatalog>` (zero data copy!).
- Implements `RelationLookup` (`target_exists` checks `catalogs.get(collection)` → `rows_for_id` + `retain_live_structured`, identical to `FileIndex<L>`!).
- `Arc<dyn RelationLookup + Send + Sync>` (`RelationLookup: Send + Sync`) can be cloned directly into every parallel `workers::run` task!

---

## 7. Pillar 5: Piggybacking on `FileCollection`'s Parallel Search Infrastructure (`scan.rs`, `file_schema.rs`, `pipeline.rs`, `files.rs`)

### 7.1 Unified Parallel Worker Engine (Reuse `scan.rs` Patterns — Do NOT Duplicate I/O!)

Look at `crates/core/src/ingestion/files/scan.rs` (`scan_files`, `map_ordinals_parallel`, `eval_column_ordinals_parallel`):
- They ALL share the exact same fast I/O engine:
  1. Sort ordinals by `(r.file, r.start, r.end)` (`sort_by_cached_key`) for sequential file-grouped reads.
  2. Partition into work chunks: `size = ordinals.len().div_ceil(self.workers).clamp(1, read::BATCH * 8)`, `active_workers = count.min(self.workers).max(1)`.
  3. Spawn `workers::run(cancel, count, active_workers, ...)`.
  4. Each worker reuses ONE `read::Reader`, ONE `L::Scratch`, ONE `TextScratch`, and reads coalesced file windows (`reader.window(&cancel, &catalog, rest, &jobs).await?`).

Add ONE clean, reusable schema-aware parallel scanner in a new sibling module `crates/core/src/ingestion/files/schema_scan.rs` (declared inside `crates/core/src/ingestion/files/mod.rs` to keep `scan.rs` concise and under 70 lines per function). Make `Retainer` `pub(super)` in `crates/core/src/ingestion/files/scan.rs` so `schema_scan.rs` reuses `Retainer` directly with zero duplication!

**Exact worker inputs (all `'static + Send + Sync`, zero lifetime gymnastics)**:
- `loader: Arc<L>`, `catalog: Arc<FileCatalog>`, `filter: Arc<FileFilter>`
- `schema: Arc<CompiledSchema>`, `options: Arc<SchemaOptions>`, `plan: Arc<ScanPlan>`
- `fs: Arc<Mutex<FsStatCache>>` (wrapped inside each worker with an L1 `HashMap<Box<str>, FsStatus>`)
- `relations: Option<Arc<dyn RelationLookup + Send + Sync>>` (from `CatalogRelations`)
- `work: Vec<(usize, TaskKind)>` (sorted by `(r.file, r.start, r.end)` before partitioning across `workers::run`), where `TaskKind` is a 1-byte `#[derive(Clone, Copy)] enum` (`ScanOnly`, `FilterAndScan`, `ScanUnique`, `FilterAndScanUnique`, `UniqueOnly`, `FilterAndUnique`).
- **Exact record decoding & filter evaluation inside each worker**:
  - Call `loader.decode(hit.clone(), bytes, &mut scratch, &mut |record| { ... })` (identical to `eval_column_ordinals_worker` in `scan.rs:656`).
  - For `FilterAnd*` tasks: construct `ScanQuery { worker_text: Some(&mut text_scratch), filter: &pass.filter, bindings: &bindings, local_bindings: &local_bindings, segment, slot, sort, hit }` and call `request.evaluate(record, &mut text_scratch)?` (from `crates/core/src/query/file_filter.rs:688`) to evaluate the filter AND extract `ScanSort` keys in one call! If `result.0` is `None`, the record did not match the search filter — skip `ScanPlan` (for `FilterAndScanUnique`, still run `extract_all_unique` when `Collection` scope!).
  - For `ScanOnly` / `ScanUnique` tasks when `sort != ScanSort::None` (i.e. `FileSortPlan::ComputedScan` on a winning query hit): construct `ScanQuery { sort: ScanSort::SortOnly, .. }` and call `request.evaluate(record, &mut text_scratch)?` to extract the sort key on the already-decoded `record`, then pass `(ordinal, logical, &key, window.reader, j, mapped)` to `retainer.consider(...)`!

```rust
/// Result of one fused parallel filter + schema validation pass over file-backed records.
pub(crate) struct SchemaScanOutput {
    /// Ordinals that passed the search filter (when `eval_filter == true`) and are in query scope.
    pub matched_query: Vec<usize>,
    /// `(segment, slot)` pairs in query scope that failed any non-unique `RecordScan` rule.
    pub non_unique_bad: Vec<(u32, u32)>,
    /// Per-rule failure counts for non-unique `RecordScan` rules (only populated when `summary == true`).
    pub rule_counts: Vec<u64>,
    /// Merged `UniqueAccumulator` for each `scan_unique_rules` entry.
    pub uniques: Vec<UniqueAccumulator>,
    /// Optional retained payload bytes + sort keys for winning query hits (piggybacked `Retainer`!).
    pub verified: Vec<Verified>,
    pub retained: Vec<WorkerRetained>,
    pub candidates_scanned: u64,
    pub files_opened: u64,
}
```

### 7.2 Exact Execution Paths for All 6 Cases (LOCKED — Zero Ambiguity!)

Pass `retain: Option<QueryRetain>` (`struct QueryRetain { route: SortRoute, delivery: FileDelivery, related_sort: bool }`) into `schema_selection` (`None` for `--validate` summary, `Some(...)` from `pipeline::select`). When `Some(qr)`, resolve `sort_plan = FileSortPlan::resolve(self, qr.route, &filter.query.sort, qr.related_sort)`, `strategy = sort_plan.retain_strategy(&filter.query, qr.delivery, &filter.compiled)`, and `sort = if sort_plan.needs_scan_sort() { ScanSort::SortOnly / FilterAndSort } else { ScanSort::None }` once up front!

Let `bulk = summary || ex.options.mode != SchemaMode::Annotate` and `query_scoped_unique = ex.has_unique() && ex.options.uniqueness_scope == UniquenessScope::QueryScope`.

1. **Step 1 — Collect index bounds for the search filter (0 files opened)**:
   - Call `self.collect_segment_bounds(&filter)?` → `(mut certain, mut pending)`.
   - Strip raw-fallback rows (`self.catalog.split_raw_segment_hits(&mut certain, None)` and `self.catalog.retain_live_structured(&mut pending)`) — structured records only for schema validation; raw-fallback handling in `scan_stage` stays untouched.
2. **Step 2 — Pre-evaluate query-independent indexed schema rules BEFORE opening any files!**
   - Split `ex.prepare` into **Phase A (`prepare_phase_a`)** and **Phase B (`prepare_phase_b`)**:
     - **Phase A (runs BEFORE any file opens)** evaluates all indexed rules EXCEPT:
       1. `QueryScope` `IndexUniqueness` rules (which need the final search-matched `scope`), AND
       2. When `pending` is non-empty: any `IndexDictionary` rule whose node (or embedded `content.schema`) may perform filesystem `stat()` checks (`File` / `Directory` with effective `PathCheck::Exists`) — **LOCKED** so `fs_stats_performed` ONLY stats paths on records that actually match the search filter!
     - Scope passed to Phase A: `candidate_scope[s] = certain[s] ∪ pending_slots[s]`.
     - **Phase B (runs AFTER `pending` is filtered into final `scope`)** evaluates any deferred `QueryScope` `IndexUniqueness` or FS-checking `IndexDictionary` rules on the exact final `scope` (and intersects Phase A's `failed` bitmaps with the final `scope`!).
     - **Pre-pruning `pending` and `certain` (when `!summary && !query_scoped_unique`)**:
       - Let `pre_bad[s]` be the union of Phase A's `failed` bitmaps!
       - **If `mode == SchemaMode::ValidOnly`**:
         - Subtract `pre_bad[s]` from `certain[s]`.
         - Filter `pending.retain(|ord| !pre_bad[handle.segment].contains(handle.slot))`!
         - **Result**: Records already failing an indexed schema rule are **NEVER EVEN OPENED** to evaluate an unindexed search filter!
       - **If `mode == SchemaMode::InvalidOnly` and `!ex.needs_scan()` and Phase B has no deferred rules**:
         - Intersect `certain[s]` with `pre_bad[s]`.
         - Filter `pending.retain(|ord| pre_bad[handle.segment].contains(handle.slot))`!
         - **Result**: Records already proven valid by a fully-indexed schema are **NEVER EVEN OPENED** to evaluate an unindexed search filter!
3. **Step 3 — Dispatch to the exact minimal parallel pass**:
   - **Case A (`!ex.needs_scan()` — fully indexed schema)**:
     - If `pending` is non-empty:
       - For `summary == true` or `query_scoped_unique`: run existing parallel `scan_files` on `pending` (with `RetainStrategy::None` if `summary`, or the query's `ScanSort` + `RetainStrategy` if query!), insert verified into `certain`, then run `IndexUniqueness` (if `query_scoped_unique`), apply `ValidOnly`/`InvalidOnly` or `summarize_segment`!
       - For query mode without `query_scoped_unique` (`ValidOnly`/`InvalidOnly`): `pending` is ALREADY pre-pruned! Return `Selection` with `pending` (or run `scan_files` once in `scan_stage` with `ScanSort` + `RetainStrategy`!) so **`scan_stage` handles `pending` in ONE parallel pass with payload retention for delivery!**
     - If `pending` is empty: 0 files opened (existing O(1) bitmap fast path!).
   - **Case B (`ex.needs_scan() && !ex.scan_unique()` — non-unique scan rules only)**:
     - Build the single worklist of ordinals to read in parallel, tagging each ordinal with a 2-bit flag (`TaskKind`):
       - `FilterAndScan` (for `pending` ordinals): evaluate `filter` first; if matched, run `ScanPlan::eval_bulk` (unless `!summary && mode == InvalidOnly && pre_bad.contains(slot)`, in which case it's ALREADY a confirmed invalid winner without running `ScanPlan`!).
       - `ScanOnly` (for `certain` ordinals that need `ScanPlan`: in `summary == true`, ALL `certain`; in `ValidOnly`/`InvalidOnly`, `certain \ pre_bad`!).
     - Run **ONE parallel `scan_schema_parallel` pass** over the combined sorted worklist!
       - **Piggyback `ScanSort` + `RetainStrategy`**: When `!summary` (a `ValidOnly` / `InvalidOnly` query, and `!query_scoped_unique`), every winning ordinal (passing filter AND passing `ValidOnly`/`InvalidOnly`) immediately computes its `ScanSort` key and enters the worker's `Retainer` (`RetainStrategy`), returning `retained: Vec<WorkerRetained>` and `verified: Vec<Verified>` straight into `ScannedSelection`!
       - **Result**: Delivery (`deliver_sections`) reads winning hits from `scan.retained` in RAM with **ZERO extra file opens**!
     - If `query_scoped_unique` (indexed `unique: true` with `QueryScope`): after `matched_query` completes `scope`, run `IndexUniqueness` on final `scope` (0 files opened!) and combine with `non_unique_bad`!
   - **Case C (`ex.scan_unique()` — has at least one `RecordScan` `unique: true` rule)**:
     - **Payload retention & fallback (LOCKED)**: Never exceed the existing 8 MiB / 4,096-map `RetainBudget`. When `!summary` (a `ValidOnly` / `InvalidOnly` query), retain in-scope candidate payloads opportunistically using `RetainStrategy::Bounded` (skipping records already known to fail a non-unique rule when `mode == ValidOnly`) within the 8 MiB cap. After `KeyOccurrences` finalizes and the winning page is selected, any winning ordinal present in `scan.retained` is served from RAM (0 delivery opens); any winning ordinal evicted or absent from the 8 MiB cache falls back transparently to `deliver_page`'s normal disk read (exact same bounded-retention fallback `scan_files` already uses!).
     - **Subcase C1 (`UniquenessScope::QueryScope`)**:
       - Worklist = `pending` (`FilterAndScanUnique`) + `certain` (`ScanUnique` — for `summary`, run non-unique scan + unique extraction; for `ValidOnly`/`InvalidOnly`, run non-unique scan on `certain \ pre_bad` + unique extraction on all `certain`).
       - **ONE parallel `scan_schema_parallel` pass** resolves the search filter, runs non-unique `ScanPlan`, and populates `UniqueAccumulator` (`KeyOccurrences`) simultaneously!
       - Finalize `KeyOccurrences` → exact `counts` + `failed` bitmaps! Zero second file pass!
     - **Subcase C2 (`UniquenessScope::Collection`)**:
       - Worklist = union of all live structured ordinals (`unique_scope`), each tagged:
         - In `certain`: `ScanUnique` (non-unique `ScanPlan` + unique extraction; in `!summary`, skip non-unique `ScanPlan` if already in `pre_bad`!).
         - In `pending`: `FilterAndScanUnique` (extract unique keys ALWAYS; also evaluate `filter` and if matched, run non-unique `ScanPlan`!).
         - Outside `certain ∪ pending`: `UniqueOnly` (call `scan_plan::extract_all_unique` ONLY — skip filter and skip non-unique rules!).
       - **ONE parallel `scan_schema_parallel` pass** reads every live file AT MOST ONCE!
       - Finalize `KeyOccurrences` → exact `counts` + `failed` bitmaps! Zero second file pass!
   - **Case D (`SchemaMode::Annotate` with `ex.scan_unique() == true`)**:
     - Instead of serial `schema_read`, run parallel `scan_schema_parallel` with `UniqueOnly` (or `FilterAndUnique` for `QueryScope` with `pending`) across `workers::run` to populate `ex.counts` in parallel!
     - Per-hit annotation during `deliver` uses `scan_plan::eval_detailed` (single-pass per delivered hit!).

### 7.3 Preserving `Selection` + `RetainStrategy` Into `scan_stage` (`crates/core/src/query/files.rs`)

Extend `file_schema::Selection`:
```rust
pub(super) struct Selection {
    pub hits: Vec<SegmentHits>,
    /// Retained payloads and precomputed sort keys from a piggybacked schema scan.
    pub scan: crate::ingestion::scan::ScanOutput,
}
```
In `FileCollection::scan_stage`:
- When `selection` is `Some(sel)`:
  - Start with `let mut scan = sel.scan;` (preserving `verified`, `retained`, `candidates_scanned`, `files_opened`!).
  - If `pending` has raw-fallback ordinals (`raw.is_some()`), run `scan_files` ONLY on those raw-fallback ordinals using `scan.budget_remaining()`, and merge `raw_scan.verified`, `raw_scan.retained`, `raw_scan.files_opened`, `raw_scan.candidates_scanned` into `scan`!
  - For `FileSortPlan::ComputedScan`: `scan_order` computes `deferred` from `hits`; filter out any ordinal already present in `scan.verified` (via a `HashSet<usize>` of verified ordinals when `!scan.verified.is_empty()`) so `computed_sort_page` NEVER re-scans an ordinal whose sort key was already extracted during `schema_scan_parallel`!
  - Do NOT double-insert `sel.scan.verified` into `hits` (structured winners are already in `sel.hits`; only call `include_verified_hits` on newly scanned `raw_scan.verified` if any!).
  - Pass `scan` straight through to `ScannedSelection` so `select_local_page` and `deliver_sections` hit the in-memory retained payload cache with **zero delivery file opens** for pages within the 8 MiB retention budget!

### 7.4 Resident `Collection` Alignment (`crates/core/src/query/resident_schema.rs`)

Update `resident_schema.rs` to use the exact same `ScanPlan` + `KeyOccurrences` + `summarize_indexed_rules` / `finish_summary` machinery:
- Eliminate the double loop over resident records when `ex.scan_unique()` is true!
- Eliminate per-record re-evaluation of indexed rules in `Collection::validate`!
- Use `scan_plan::eval_bulk` for filtering/summary and `scan_plan::eval_detailed` for delivered hits!

---

## 8. Implementation Phases

### Phase 1: Core Single-Pass `ScanPlan`, `KeyOccurrences` & Split Summary (`obj-core`, no Tokio)
1. Add `pub parent: Option<usize>` on `plan::Node` in `crates/core/src/schema/plan.rs`.
2. Add `KeyOccurrences` and `UniqueAccumulator` in `crates/core/src/schema/unique.rs` (+ unit tests).
3. Add `crates/core/src/schema/scan_plan.rs` (+ `scan_plan.test.rs`) implementing `ScanPlan::build`, `eval_bulk`, `extract_all_unique`, and `eval_detailed`.
4. Add `summarize_indexed_rules` and `finish_summary` on `Execution` in `crates/core/src/schema/report.rs`, and wire `Execution::inspect` to use `scan_plan::eval_detailed` (maintaining exact deterministic rule-order violation parity!).
5. Update `crates/core/src/query/resident_schema.rs` to use single-pass `ScanPlan` + `KeyOccurrences` + bitmap-only indexed summarization.
6. Verify `cargo test -p obj-core --no-default-features` passes!

### Phase 2: Thread-Safe `SharedFsStatCache` & `'static` `CatalogRelations`
7. Add `SharedFsStatCache` (L1 worker-local + L2 `Arc<Mutex<FsStatCache>>`) in `crates/core/src/schema/syntax.rs` (gated or pure `std::sync`, zero new deps).
8. Add `CatalogRelations` in `crates/core/src/query/file_schema.rs` implementing `RelationLookup + Send + Sync + 'static`.

### Phase 3: Parallel Piggybacked Schema Scanner (`obj-core` `file-ingestion`)
9. Add `crates/core/src/ingestion/files/schema_scan.rs` reusing `workers::run`, file-location sorting `(file, start, end)`, `read::Reader` coalesced windows, `FileFilter` evaluation, `ScanSort`, and `Retainer` (`RetainStrategy`).
10. Rewire `crates/core/src/query/file_schema.rs`, `crates/core/src/query/pipeline.rs`, and `crates/core/src/query/files.rs` for all 6 cases in §7.2 (including pre-pruning `pending` with indexed schema rules, single-pass `KeyOccurrences`, and retaining payloads into `scan_stage`).
11. Remove the now-obsolete serial `schema_read` helper in `file_schema.rs` and any dead code in `scan_rule.rs`.

### Phase 4: Extensive Tests & Benchmarks (`obj-core`, `obj-loader-json`, `obj-cli`)
12. Add comprehensive correctness, parity, worker-determinism, I/O-accounting, and cancellation tests (§9).
13. Extend `crates/loader-json/examples/bench_schema_validation/measure.py` and run full before/after release benchmarks (§10).

---

## 9. Mandatory Test Matrix

1. **Single-pass `ScanPlan` unit & parity tests (`scan_plan.test.rs` & `schema.test.rs`)**:
   - Schema with 15+ unindexed fields (mixing `required`, `value`, `additional_fields: false`, `array`, `items`, `contains`, `content.schema`, `temporal`, `multiple_of`, nested objects, and nested `unique: true`):
     - Verify `eval_detailed` produces **byte-for-byte identical** `ValidationResult` (exact violation order, `truncated`, `actual_value`) regardless of JSON key order (`{"z": bad, "a": bad}` vs `{"a": bad, "z": bad}`).
     - Verify `eval_bulk` agrees 100% with `eval_detailed` on `valid` and per-rule `by_rule` counts.
     - Use a counting `Record` wrapper in a unit test to **explicitly assert `record.read()` is called ONCE per container** (not once per schema rule!) on a 15-field unindexed schema!
2. **`KeyOccurrences` & `UniqueAccumulator` tests (`unique.rs` / `schema.test.rs`)**:
   - Single occurrence (`Once`), intra-record duplicate (`count == 2`, 1 slot), cross-record duplicate (`count == 2`, 2 slots), multi-worker `merge()` across all 4 state combinations (`Once+Once`, `Once+Dup`, `Dup+Once`, `Dup+Dup`), and `QueryScope` vs `Collection` scope intersection.
3. **Mixed indexed + unindexed schema tests (`schema.test.rs` & `loader.test.rs`)**:
   - 5 indexed fields + 5 unindexed fields across multi-segment collections:
     - `--validate` produces exact `checked`, `valid`, `invalid`, and per-rule `by_rule` counts (indexed rules + scan rules).
     - `ValidOnly` and `InvalidOnly` with an unindexed search filter (`notes ~ "needle"`) prove **indexed pre-pruning**: assert `scan_files_opened` is strictly bounded by the surviving candidates (not all files in the collection!).
4. **Zero double-open & retained-delivery I/O assertions (`crates/loader-json/src/loader.test.rs`)**:
   - Unindexed `unique: true` + unindexed fields on `N` files:
     - `validate()` asserts `files_opened == N` (NOT `2 * N`!).
     - `query(...).schema(..., ValidOnly)` / `InvalidOnly` with `FileDelivery::Record` / `Bytes` asserts `scan_files_opened + delivery_files_opened <= N` (winning page payloads served from `RetainStrategy`, zero delivery re-opens!).
   - Fused unindexed search filter + unindexed schema on `N` files:
     - Assert `files_opened <= N` (single fused pass, never `2 * N`!).
   - `UniquenessScope::QueryScope` with unindexed search filter + indexed `unique: true` AND unindexed `unique: true` (verify `pre_bad` does NOT prematurely prune `QueryScope` uniqueness incorrectly!).
   - Shared `FsStatCache` across `workers = 1` vs `workers = 8` on 256 files referencing the same relative path: assert `fs_stats_performed == 1` identically in both runs!
   - Parallel cancellation (`CancelSource` cancelled mid-scan or pre-cancelled) returns `Error::Cancelled` cleanly.
   - Multi-worker determinism: run the randomized multi-segment parity test on `FileCollection` with `workers = 1` and `workers = 8` and assert identical `ValidationResult`s and `SchemaSummary`!

---

## 10. Verification & Benchmark Acceptance Criteria

Before archiving to `docs/ai/done/schema-scan-perf.md` and appending the implementation report:

1. `cargo fmt --all -- --check` passes.
2. `cargo clippy --workspace --all-targets -- -D warnings` passes.
3. `cargo test --workspace` and `cargo test --workspace --doc` pass.
4. `cargo test -p obj-core --no-default-features` passes.
5. Every newly added or modified production function is `<= 70` lines (`docs/human/TIGER_STYLE.md`).
6. Zero changes to `Cargo.toml`, `Cargo.lock`, or `docs/human/`.
7. **Release benchmarks** (comparing base `main` `82401f3322` vs. `integration/schema-scan-perf`, recording exact commands, CPU, worker counts, wall-clock medians, `files_opened`, and `candidates_scanned`):
   - **Benchmark A (Existing 2,048-doc `measure.py`)**:
     - Verify indexed validation stays neutral (~0.5 ms, 0 file opens).
     - Verify scan validation is substantially faster AND `files_opened` drops from **`4,096` → `2,048`** on the default and `--nested-unique` workloads!
   - **Benchmark B (Large unindexed many-field schema — e.g. 10,000 docs × 15 unindexed fields including `required`, `string`, `number`, `temporal`, `array`/`items`/`contains`, `unique`)**:
     - Compare base vs. implementation at `workers = 1` (isolates single-pass `ScanPlan` + single-pass `KeyOccurrences` speedup!) and `workers = 16` (shows parallel scaling!).
   - **Benchmark C (Fused search filter + schema validation — e.g. 10,000 docs with unindexed search predicate + unindexed schema in `ValidOnly` / `InvalidOnly`)**:
     - Compare base vs. implementation wall-clock ms and `files_opened` (proving single-pass fusion + indexed pre-pruning + `RetainStrategy` delivery reuse).
   - **Benchmark D (Schema-free query control)**:
     - Verify zero regression on queries without an attached schema.


## Implementation report

Completed `schema-scan-perf` on 2026-12-05. The damaged integration worktree was recreated at its last commit, `82401f3322`. Implementation commit `92332f1bff` is on `integration/schema-scan-perf`. All phases were implemented on that branch. The integration worktree at `/home/simon/source/obj-integration-schema-scan-perf` is retained for merge review. There were no subordinate worktrees.

### Execution changes

A compiled scan plan dispatches rules during container traversal and collects unique keys on the same pass. Worker-local occurrence maps preserve intra-record and cross-record duplicates. Finalization intersects duplicate slots with the requested scope and combines indexed and scanned violations in rule order. Resident and file-backed validation share the plan.

File workers process ranges in physical file order. Each decoded record supplies residual search predicates, schema checks, uniqueness keys, sort keys and retained page bytes as needed. Indexed failures can prune valid-only candidates before reads. Query-scoped uniqueness and filesystem checks use confirmed query membership. Workers share relation catalog handles and a bounded filesystem metadata cache.

The two approved limits apply. The shared cache holds up to 65,536 distinct paths. Overflow misses probe the filesystem directly and increment the syscall count each time, so scheduling can affect overflow counts. Late page selection uses the existing 8 MiB / 4,096 mapped-entry retention budget and reopens winning payloads absent from the cache. A regression test requires exactly two such reopens.

### Verification

| Command | Result |
| --- | --- |
| `cargo fmt --all -- --check` | Passed |
| `cargo clippy --workspace --all-targets -- -D warnings` | Passed |
| `cargo test --workspace` | 603 passed, including doc tests |
| `cargo test --workspace --doc` | 4 passed |
| `cargo test -p obj-core --no-default-features` | 245 passed |
| `git diff --cached --check` | Passed |

Tests compare ordered detailed violations against the previous evaluator, check container read counts, and exercise duplicate merging, scope intersection, indexed pre-pruning, sorted delivery, cancellation and retention overflow. The randomized file-backed comparison covers one and eight workers. For 256 files referencing the same filesystem path both worker counts perform one metadata probe. A separate 256-record single-file scan opens one file. Changed production functions were checked against the 70-line limit. Cargo manifests, the lockfile and human-maintained documentation are untouched.

### Release benchmarks

AMD Ryzen 7 5700G, 8 cores / 16 threads, Linux 7.2.13-200.fc44.x86_64, rustc 1.100.1. Both releases use the same toolchain and the runner's default temporary filesystem. Results are warmed medians. Wall time includes process startup. Engine time uses the CLI diagnostics. The 2,048-document fixture uses five measured samples per binary. The 10,000-document fixture uses seven and alternates binary order on the same fixture and cache. The runner asserts result counts and stable I/O counters.

```sh
# At base commit 82401f3322
cargo build --release -p obj-cli
cp target/release/obj /tmp/obj-scan-base-82401
# In the integration worktree
cargo build --release -p obj-cli
bench=crates/loader-json/examples/bench_schema_validation/measure.py
base=/tmp/obj-scan-base-82401
new=target/release/obj
for binary in "$base" "$new"; do
    python "$bench" "$binary" --workers 16
    python "$bench" "$binary" --workers 16 --nested-unique
done
for workers in 1 16; do
    python "$bench" "$new" --baseline "$base" --workers "$workers" --large
done
```

All pairs below show base → implementation. For validation, opens count source-file opens. For queries, opens are split into scan + delivery.

| 2,048 documents, 16 workers | Wall ms | Engine ms | Candidates scanned | Files opened |
| --- | ---: | ---: | ---: | ---: |
| Indexed | 3.98 → 3.88 | 0.49 → 0.49 | 0 → 0 | 0 → 0 |
| Unindexed | 30.69 → 6.42 | 26.84 → 2.81 | 4,096 → 2,048 | 4,096 → 2,048 |
| Nested unique, indexed | 3.03 → 3.22 | 0.14 → 0.14 | 0 → 0 | 0 → 0 |
| Nested unique, unindexed | 29.21 → 5.78 | 25.68 → 2.24 | 4,096 → 2,048 | 4,096 → 2,048 |

| 10,000 documents | Workers | Wall ms | Engine ms | Candidates scanned | Files opened |
| --- | ---: | ---: | ---: | ---: | ---: |
| validate | 1 | 169.08 → 96.57 | 163.45 → 91.53 | 20,000 → 10,000 | 20,000 → 10,000 |
| valid-only | 1 | 101.65 → 43.73 | 96.87 → 38.80 | 14,000 → 5,000 | 14,000 + 25 → 5,000 + 0 |
| invalid-only | 1 | 101.85 → 75.46 | 97.03 → 70.64 | 14,000 → 10,000 | 14,000 + 25 → 10,000 + 0 |
| fused-valid-only | 1 | 141.81 → 84.05 | 136.55 → 79.10 | 20,000 → 10,000 | 20,000 + 25 → 10,000 + 0 |
| fused-invalid-only | 1 | 141.27 → 84.68 | 136.08 → 79.74 | 20,000 → 10,000 | 20,000 + 25 → 10,000 + 0 |
| no-schema | 1 | 66.02 → 65.81 | 61.34 → 61.11 | 10,000 → 10,000 | 10,000 + 0 → 10,000 + 0 |
| validate | 16 | 171.44 → 22.09 | 165.79 → 17.82 | 20,000 → 10,000 | 20,000 → 10,000 |
| valid-only | 16 | 53.74 → 10.14 | 48.76 → 5.86 | 14,000 → 5,000 | 14,000 + 25 → 5,000 + 0 |
| invalid-only | 16 | 55.04 → 16.61 | 49.77 → 12.19 | 14,000 → 10,000 | 14,000 + 25 → 10,000 + 0 |
| fused-valid-only | 16 | 100.46 → 18.23 | 95.22 → 13.82 | 20,000 → 10,000 | 20,000 + 25 → 10,000 + 0 |
| fused-invalid-only | 16 | 100.54 → 19.05 | 95.44 → 14.66 | 20,000 → 10,000 | 20,000 + 25 → 10,000 + 0 |
| no-schema | 16 | 14.62 → 14.65 | 10.45 → 10.26 | 10,000 → 10,000 | 10,000 + 0 → 10,000 + 0 |

The mixed valid-only workload prunes half the corpus using the indexed gate. The invalid-only workload checks residual search membership even for indexed failures. Both fully unindexed query workloads halve scan opens and serve all 25 page payloads from retained bytes. The schema-free control exercises the existing query path with the same predicate, page size and corpus as the mixed queries.
