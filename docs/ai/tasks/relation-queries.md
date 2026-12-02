# Task: Querying Through Relation Fields (`relation-queries`)

- **Task ID:** `relation-queries`
- **Integration branch:** `integration/id-and-relation-scalar-keys` (continuation of `id-and-relation-scalar-keys`)
- **Status:** Specification aligned with user review (do not implement until explicitly authorized)
- **Scope:** Forward cross-collection filtering (`entry.name = "Faust"`, `agents.agent.name ?= "Goethe"`, multi-hop `entry.places.name ?= "Berlin"`), cross-relation field-to-field comparisons (`entry.year = year`), cached computed `SORT BY` through relation fields (`SORT BY entry.year DESC`), mixed local-object + relation paths, `FileIndex` query/explain/facet APIs, CLI/TUI integration, and TUI relation field & value autocomplete.

---

## 1. Objective & Design Principles

Enable filtering and sorting records in a source collection by data fields on related records in one or more target collections using standard dotted path syntax:

```text
entry.preferred_title ~i "%frühling%"
entry.year >= 1800 && entry.year <= 1810
agents.agent.name ?= "Goethe"
entry.places.name ?= "Berlin"
entry.year = year
!(entry.year < 1800) && type = "Gedicht" SORT BY entry.year DESC, title ASC
```

### Core Architectural Invariants (User-Locked Decisions)

1. **Zero query grammar or AST changes:** Users traverse relations with ordinary `.` data paths (`PathStep::Key`, `PathStep::Each`, `PathStep::Index`). Target metadata fields after a hop (e.g. `entry.@file.size`) are not added; `entry.@record.id` is already expressed as `entry = "id"`.
2. **Evaluate filter predicates on the target collection(s):** Every literal/modified relation predicate evaluates its tail predicate directly on the referenced target collection(s) using `FileCollection`'s full query engine (field indexes, bigram FTS prefilters, temporal macros, tombstones, raw-fallback exclusion, cancellation). Target collections are never probed N+1 times per source record.
3. **Target identity is always `@record.id`:** `Event::Relation { collection, id }` always resolves against target collection `collection`'s catalog `@record.id` (`FileCatalog::rows_for_id(id)` / `catalog.hit(ordinal).id`), which is always O(1) in memory even when no `id` field is in `Settings.fields`.
4. **Unloaded target collections behave as dangling:** If a referenced target collection is not currently loaded in `FileIndex`, relations pointing to it resolve to zero target records (no error), matching dangling IDs and keeping multi-collection / partial-workspace queries working smoothly.
5. **Internal IDs everywhere, names at the public API boundary:**
   - All public APIs (`FileIndex`, `RelationEdge`, `Event::Relation`, `Literal::Relation`, `FacetBucket`) address collections strictly by **name** (`&str` / `String`).
   - All internal planner, resolver, truth-table, target-cache, and posting hot paths address collections strictly by dense `u32` IDs (`CollectionId` in `FileIndex`, segment-local `u32` target IDs in `RelationTargets` / `ScalarKey::Relation`). Zero internal IDs leak publicly; zero collection names are stored or cloned in hot loops.
6. **Indexed fast path (0 source file reads) + exact unindexed fallback:**
   - When the source relation field is indexed in `Settings.fields`, relation semijoins probe `FileCollection::relation_slots` directly (`ScalarKey::Relation { target, id }`) with **zero source file reads** for single-valued hops, multi-valued `Quantifier::Any`, and `:exists`/`:null` (when no local nested objects exist at the hop).
   - When the source relation field is **not** in `Settings.fields`, `SeenPathTrie` (`seen_relations`, persisted in `manifest.bin` v10) still exposes the relation path and observed target collection(s), so the planner still evaluates the tail predicate **once** on the target collection(s), short-circuits immediately when 0 target IDs match, and verifies surviving source candidates against a compact in-memory target truth table.
7. **One shared bounded `TargetValueCache` for relation `SORT BY` and cross-relation `Operand::Field`:**
   - Both `SORT BY` through relations (cached computed sort in v1) and cross-relation field-to-field comparisons (`entry.year = year`, `entry.year = other_entry.year`) resolve target records through one shared, memory-bounded query-scoped cache keyed strictly by `(CollectionId, target_ordinal: usize)`, loading each distinct referenced target record at most once.
8. **Simplicity & minimal surface area (Tiger Style):**
   - Reuse existing `FileFilter`, `Expr` 3-valued bitmap algebra (`Exact` / `Candidates` / `Scan`), `FileCatalog::rows_for_id` / `hit(ordinal).id`, `FieldIndex::relation_rows`, and `FileCollection` execution/delivery/sorting pipelines.
   - Zero overhead on queries that contain no relation hops (O(terms) no-op dispatch directly to existing `FileCollection` execution).
   - Keep functions `<= 70` lines, lines `<= 100` columns, explicit bounds (`RELATION_HOP_MAX`, `TARGET_CACHE_BYTES_MAX`), and paired pre/postcondition assertions.

### Explicitly Out of Scope (Deferred to Later Tasks)

1. **Backlinks / reverse relation queries and backlinks display in CLI/TUI.**
2. **Indexed-cursor zero-read relation sort optimization:** v1 uses cached computed sort for all relation `SORT BY` shapes; a dedicated indexed-cursor join sort can be added later only if benchmarks warrant it.
3. **Target metadata fields after a hop** (e.g. `entry.@file.size`).
4. **Target-side match evidence spans:** `MatchEvidence` emits a `FieldMatch` on the source relation hop path (e.g. `entry`, `MatchKind::Predicate`) with zero extra target file reads during evidence collection.
5. **Resident in-memory multi-collection `Collection<'a, R>` join container:** Cross-collection execution lives on `FileIndex<L>`.

---

## 2. Exact Semantics

Every relation predicate and sort MUST match the exact logical semantics of `obj`'s local nested-path evaluation (`crates/core/src/query/predicate.rs` and `crates/core/src/query/sort.rs`) as if each `Event::Relation { collection, id }` expanded in place to the live structured target record(s) in `collection` whose `@record.id == id`.

### 2.1 Path Resolution & Relation Prefix Splitting

Given a data path `P = [s_0, s_1, ..., s_{k-1}]` (`k >= 2`) evaluated against source collection `S`:

1. **Normalized relation-path lookup:**
   - `S.relations()` yields every observed `(rel_path, target_names)` from indexed `FieldIndex` entries and unindexed `seen_relations`.
   - Normalize `PathStep` sequences for prefix comparison by collapsing array traversal steps (`PathStep::Each` and `PathStep::Index(_)` are transparent for schema lookup, because `SeenPathTrie` collapses arrays and `Settings.fields` may declare `agents.agent`, `agents[*].agent`, or `places[*]`).
   - Find the **shortest** strict prefix `H = P[..m]` (`1 <= m < k`) whose key-step sequence matches a known relation path in `S.relations()`, keeping any immediately trailing `PathStep::Each` / `PathStep::Index(_)` attached to `H` so `places[*].name` splits as `H = places[*]`, `tail = name`, and `places[0].name` splits as `H = places[0]`, `tail = name`.
   - Remaining suffix `T_path = P[m..]` (`!T_path.is_empty()`) is the **tail path** evaluated on each target collection.
2. **Exact path without suffix (`m == k`):**
   - A predicate on the relation field itself (e.g. `entry = "abc123"`, `entry:exists = true`, `agents.agent ?= "a1"`) does **not** split into a cross-collection join; it runs directly against `S`'s own relation scalar keys as implemented today.
3. **Multi-hop chains (`a.b.c`):**
   - After splitting `P` on `S` into `(H_1, tail_1)` targeting `{T_1, ...}`, the resolver recursively inspects `tail_1` against each loaded target `T_i`.
   - If `tail_1` itself has a known relation prefix `H_2` on `T_i`, it splits again into `(H_2, tail_2)` targeting `T_2`, and so on, until the remaining tail is a local path on the leaf collection.
   - **Cycle & depth bound:** Define `const RELATION_HOP_MAX: usize = 8;`. If hop depth exceeds `RELATION_HOP_MAX` (including cycles such as `a -> b -> a`), return `Error::InvalidPredicate("relation path exceeds maximum hop depth")`.
4. **No matching relation prefix:**
   - If no strict prefix of `P` is a known relation on `S`, `P` is a normal local path on `S` (zero relation planning cost). Multi-collection queries across `All collections` (e.g. `entry.year >= 1800` run across `contents`, `entries`, `places`) resolve the relation on `contents` and cleanly return 0 hits on `entries` and `places` without error.

### 2.2 Target Resolution Rules

For a hop `H` on `S` whose observed targets are `target_names`:

1. **ID-keyed lookup:** Resolve each target name once via `FileIndex::collection_id(name) -> Option<CollectionId>`.
2. **Unloaded target collections:**
   - If a target collection name is not currently loaded in `FileIndex`, references to that collection resolve to **zero target records** (dangling references, no error).
   - If *none* of the observed target collections for `H` are loaded:
     - Positive value predicates (`=`, `!=`, `<`, `<=`, `>`, `>=`, `~`, `!~`, `~i`, `!~i`, `:length`, `:lower`, `:exists = true`, `:null = true`) match 0 target records (and 0 source records unless local nested objects exist at `H`).
     - `:exists = false` / `:null = false` (and `!(...)`) evaluate consistently with 0 resolved target occurrences.
3. **Dangling / deleted / raw target records:**
   - A relation pointing to an ID that does not exist in target collection `T`, was logically deleted (tombstoned), or is a raw-fallback record resolves to **no structured target record**.
   - Target subqueries run over `T`'s live structured records (`tombstones` and `raw_fallback` are excluded automatically by `FileCollection`'s existing query selection).
4. **Duplicate `@record.id` in target collection `T`:**
   - `FileCatalog::rows_for_id(id)` returns all live ordinals in `T` with `@record.id == id`.
   - **Filtering:** Every live structured record in `T` with `@record.id == id` is an occurrence reached by `Event::Relation { collection: T, id }`.
     - Under `Quantifier::Any`, `id` passes if **any** live record in `T` with that ID matches `tail`.
     - Under `Quantifier::All`, `id` has `has_pass` (at least one live record with `id` has `>= 1` passing occurrence on `tail`) and `has_fail` (at least one live record with `id` has `>= 1` failing occurrence on `tail`).
   - **Sorting:** Deterministically select the first live structured target record in input order (`rows_for_id(id)` filtered for `!is_raw_fallback`, taking the first).
5. **Polymorphic relation fields (multiple target collections at `H`):**
   - If `H` references both `T1` and `T2`, evaluate `tail` independently on `T1` and `T2`, keyed by `(CollectionId, id)`.
   - `(T1, "42")` and `(T2, "42")` remain completely distinct in both indexed postings (`ScalarKey::Relation { target: u32, id }`) and internal caches/truth tables.

### 2.3 Filter Quantifiers (`All` vs `Any`), Negation, Modifiers, and Mixed Fields

Matching `crates/core/src/query/predicate.rs`:

| Predicate Form | Exact Record-Level Semantics on Source Record `r` |
| --- | --- |
| **Ordinary literal comparison, `Quantifier::Any`** (`?=`, `?!=`, `?<`, `?<=`, `?>`, `?>=`, `?~`, `?!~`, `?~i`, `?!~i`, `:lower ?=`, `:length ?=`) | True iff **at least one** selected occurrence across all resolved target records (and any local nested object at `H`) matches the comparison. |
| **Ordinary literal comparison, `Quantifier::All`** (`=`, `!=`, `<`, `<=`, `>`, `>=`, `~`, `!~`, `~i`, `!~i`, `:lower =`, `:length =`) | True iff **at least one** occurrence is selected across all resolved target records (and any local nested object at `H`) **AND every** selected occurrence matches the comparison. Missing `H`, `null` at `H`, non-relation scalar at `H`, empty array at `H`, dangling refs, or targets missing `tail` contribute 0 occurrences (so `count == 0` -> false; a sibling target with missing `tail` does not fail `All` if another target supplies a matching `tail`, identical to `predicate.rs`). |
| **`:exists = true` / `:exists != false`** | True iff `tail:exists = true` on **at least one** resolved target record (or local nested object at `H`). |
| **`:exists = false` / `:exists != true`** | True iff `tail:exists = true` on **zero** resolved target records (and zero local nested objects at `H`). Includes missing `H`, `null`, dangling refs, and targets lacking `tail` — identical to `predicate.rs::matches_presence`. |
| **`:null = true` / `:null != false`** | True iff `tail:null = true` on **at least one** resolved target record (or local nested object at `H`). |
| **`:null = false` / `:null != true`** | True iff `tail:null = true` on **zero** resolved target records (and zero local nested objects at `H`) — identical to `predicate.rs::matches_presence`. |
| **Boolean negation `!(...)`** | Handled by `Expr::Not` over the leaf's exact truth value on `r`. E.g. `!(entry.year >= 1800)` matches records whose `entry` has `year < 1800`, missing `year`, missing `entry`, or dangling `entry`. |
| **Cross-relation `Operand::Field`** (`entry.year = year`, `year = entry.year`, `entry.year = other.year`, `entry.title = @record.id`) | Evaluates left values and right values on `r` (following any relation hops via `TargetValueCache`, supporting multi-hop and mixed inline objects), and compares all selected `(left, right)` pairs under `quantifier` (`All`/`Any`), matching `predicate.rs::compare_paths` (returns false when either side selects 0 values). |
| **Mixed local-object + relation field** | If some records in `S` have an inline object at `H` (`{ "entry": { "title": "Inline" } }`) while others have `Event::Relation`, inline objects evaluate `tail` locally while relations resolve via the target collection; an array containing both combines both under the predicate's quantifier. |
| **Mixed non-object scalar + relation field** | Plain scalars (`Text`, `Number`, `Bool`, `Null`, `Id`) at `H` cannot be traversed by `.tail` and contribute 0 occurrences. |
| **Explicit positional index `H = places[0]`** | Only element `0` of `places` is traversed. Indexed postings on `places` still prune via `Evidence::Candidates`, and source verification checks element `0`. |

### 2.4 `SORT BY` Through Relation Fields Semantics

Matching `crates/core/src/query/sort.rs` and `Path::visit`:

1. **Single-valued relation hops (`SORT BY entry.year DESC`, `SORT BY entry.preferred_title COLLATE de`, multi-hop `SORT BY entry.series.title ASC`, compound `SORT BY entry.year DESC, title ASC`):**
   - Traverse `H` on the source record using `Path::visit` semantics.
   - If `H` resolves to `Event::Relation { collection, id }`, look up the first live structured target record for `(collection, id)` in `TargetValueCache` and extract `tail` recursively (up to `RELATION_HOP_MAX` hops).
   - If `H` resolves to an inline local object (mixed field), extract `tail` locally from that inline object.
   - If `H` is missing, `null`, a plain non-relation scalar, an unloaded collection, a dangling/deleted/raw target, or an implicit array without `[0]` (e.g. `SORT BY places.name` where `places` is an array): yields `None` (missing — sorts **after** all present values in both `Ascending` and `Descending`, identical to local `Path::visit`).
   - If `H` uses an explicit positional index (`SORT BY places[0].name`): selects element `0`, follows its relation, and sorts by its target's `name`.
   - If `SORT BY` path contains `PathStep::Each` (`SORT BY places[*].name`): returns `Error::WildcardSort` (already enforced by `sort::validate`).
   - If the final extracted target leaf is a container (`Array` or `Object`): returns `Error::ContainerSortKey { ordinal }` (identical to local `SORT BY`).
2. **Multi-collection `SORT BY` (CLI & TUI `All collections`):**
   - On collections where `entry` is a relation, `entry.year` resolves through `TargetValueCache`; on collections where `entry` is not a relation, `entry.year` resolves locally (`None` if absent) and sorts last in the merged page.
   - Works uniformly with ICU4X collations (`SortCollation`) and compound tie-breakers.

---

## 3. Execution Architecture

### 3.1 Target-First Semijoin Pipeline (Literal & Modified Filter Terms)

For each source collection `S` and compiled query `Q`:

```text
Query on FileIndex (source = S)
  │
  ├─ 1. Bind query terms once with pinned `now_utc_ns` (shared across all hops!)
  ├─ 2. Inspect compiled leaves and `query.sort`:
  │      - Classify each leaf as:
  │          * Local (no strict relation prefix on `S`)
  │          * RelationLiteral / RelationModified (`Operand::Literal` crossing a relation hop on `S`)
  │          * RelationFieldCmp (`Operand::Field` where left and/or right crosses a relation hop on `S`)
  │      - Classify `query.sort` entries as Local / Metadata / RelationSort
  │      - Fast exit: if 0 relation leaves AND 0 relation sorts, delegate directly to
  │        existing `FileCollection` execution (0 overhead, 0 allocations!)
  ├─ 3. Single-Valued Conjunction Pushdown (Section 3.3):
  │      - Group top-level positive `And` RelationLiteral leaves sharing the SAME proven
  │        single-valued indexed hop `H` (no `Or`/`Not`, no local objects, no `:exists=false`/`:null=false`)
  │        into one compound target `Query` on each loaded target `CollectionId`.
  ├─ 4. Evaluate each relation leaf (or pushed group) on loaded target collection(s) `T`:
  │      - Run target selection on `T` (recursively via `FileIndex` if `tail` has further hops!)
  │      - Extract live matching target record IDs from `T.catalog` in memory (0 extra file reads)
  │      - Populate failing target IDs only when required for `Quantifier::All` verification
  ├─ 5. Map target IDs back to source `S` per-segment `Evidence`:
  │      - Indexed hop (`FieldIndex` covers `H`):
  │          * Single-valued, `!has_non_empty_object`, no `Index(_)` step -> `Evidence::Exact(slots)` (0 source reads!)
  │          * Multi-valued `Any`, `!has_non_empty_object`, no `Index(_)` step -> `Evidence::Exact(slots)` (0 source reads!)
  │          * `:exists` / `:null`, `!has_non_empty_object`, no `Index(_)` step -> `Evidence::Exact(slots)` (0 source reads!)
  │          * Multi-valued `All`, or `Index(_)` step, or `has_non_empty_object`:
  │              - If `!has_non_empty_object` -> `Evidence::Candidates(slots)` (pruned by `passing_ids`!)
  │              - If `has_non_empty_object` -> `Evidence::Scan` (inline objects may match without relation)
  │              - Attach compact `RelationTruthTable` for residual source verification
  │      - Unindexed hop (known via `seen_relations`):
  │          * If positive predicate, 0 matching target IDs across all targets, and no local objects
  │            under `H` in `seen_paths` -> `Evidence::Exact(empty)` (0 source reads!)
  │          * Otherwise -> `Evidence::Scan` + compact `RelationTruthTable`
  │      - Cross-relation `Operand::Field`:
  │          * `Evidence::Scan` + `RelationFieldEvaluator` backed by shared `TargetValueCache`
  ├─ 6. Inject `ResolvedRelations` into `FileFilter` and run `FileCollection` selection & residual scan
  └─ 7. If any `query.sort` key crosses a relation:
         - Run cached computed sort over surviving source ordinals using shared `TargetValueCache`
           (extracting local/metadata keys + relation keys, applying `CompiledSort` collations)
         - Deliver final page via existing `FileCollection::deliver_page`!
```

### 3.2 Proving "No Local Nested Objects at `H`" (Zero-Read Exactness Condition)

To safely emit `Evidence::Exact(slots)` without scanning source files for inline objects at `H`, while remaining 100% sound on mixed local-object + relation fields:

1. **For indexed `FieldIndex` (`crates/core/src/storage/field.rs`):**
   - `FieldSegment` already stores `ScalarKey::NonEmptyObject` whenever a non-empty object is visited at the indexed path.
   - Cache `has_non_empty_object: bool` on `FieldIndex` at `FieldIndex::seal()` by checking `seg.store.get(&ScalarKey::NonEmptyObject)` once per segment during `seal()` (O(log K) once at build/open time, zero on-disk format change!).
   - Expose `pub(crate) fn has_non_empty_object(&self) -> bool`.
   - When `!field.has_non_empty_object()`, **zero** records in `S` have a local nested object at `H` -> zero-read `Evidence::Exact` is 100% sound!
   - When `field.has_non_empty_object()`, mixed inline objects may exist -> fall back to `Evidence::Scan` with `allow_local_objects = true` in `RelationTruthTable` so both inline objects and relations evaluate accurately.
2. **For unindexed `seen_relations` (`FileCatalog`):**
   - Soundness rule: assume `!has_local_objects` only when `S.settings().auto_fts && S.catalog.seen_paths.len() < SEEN_PATHS_MAX` AND no path in `S.catalog.seen_paths` has `H` as a strict prefix. Otherwise set `allow_local_objects = true`.

### 3.3 Single-Valued Conjunction Pushdown

For top-level positive `And` leaves sharing the **exact same hop `H`** on `S` where:
- `H` has a covering `FieldIndex` with `!field.is_multivalued()` and `!field.has_non_empty_object()`,
- `H` contains no `PathStep::Each` / `PathStep::Index(_)`,
- All leaves in the group are `RelationLiteral` / `RelationModified` with positive target-matching semantics (not `:exists = false` / `:null = false`, not wrapped in `Or` or `Not`):

1. Combine the group's tail predicates into a single compound target `Query` (preserving pinned `now_utc_ns`) and evaluate it **once** on each loaded target `CollectionId`.
   - **Duplicate target ID guard:** If a target collection `T` has any matching ID with `rows_for_id(id).len() > 1`, check whether sibling live rows with that ID could satisfy different leaves of the conjunction independently (if any duplicate ID exists in `T`, fall back to per-leaf evaluation for `T` so duplicate-ID semantics stay 100% exact!).
2. Probe `S`'s `FieldIndex::relation_rows` **once** for the intersected target IDs -> `Evidence::Exact(slots)` on the group's representative leaf and `Evidence::Exact(all)` on the absorbed sibling leaves.
3. **Strict guard:** NEVER push conjunctions across multi-valued hops (`field.is_multivalued()`), because `places.name ?= "Berlin" && places.name ?= "Weimar"` can be satisfied by two different target records referenced by one source record.

### 3.4 Target Outcome Computation (`TargetMatches`)

```rust
/// Result of evaluating a relation tail predicate on one loaded target collection.
pub(crate) struct TargetMatches {
    pub(crate) collection_id: CollectionId,
    /// Sorted, deduplicated target `@record.id`s contributing >= 1 passing occurrence.
    pub(crate) passing_ids: Vec<Box<str>>,
    /// Sorted, deduplicated target `@record.id`s contributing >= 1 failing occurrence
    /// (populated only when needed for `Quantifier::All` verification).
    pub(crate) failing_ids: Vec<Box<str>>,
}
```

1. **`Quantifier::Any`, single-valued `Quantifier::All`, `:exists`, `:null`:**
   - Run `T`'s live selection (`select_live_ordinals(tail_query, cancel)` -> live matching segment `Slots`, zero payload loads).
   - Collect distinct `T.catalog.hit(ordinal).id` -> `passing_ids`.
   - For single-valued `Quantifier::All` with duplicate live target IDs (`rows_for_id(id).len() > 1`): disqualify any ID that also has a live failing row in `T`.
2. **Multi-valued / positional / mixed `Quantifier::All`:**
   - Compute `all_pass` slots on `T` (`tail` with `Quantifier::All`) and `any_pass` slots on `T` (`tail` with `Quantifier::Any`) -> `passing_ids` from `any_pass`.
   - Compute `non_empty` slots on `T` (target records yielding `>= 1` selected value on `tail`, i.e. `tail:exists = true` excluding empty arrays `[]`, handling type mismatches like `{ year: "unknown" }` with `year >= 1800` accurately!).
   - Every live target record in `non_empty \ all_pass` has `>= 1` failing occurrence -> collect their IDs into `failing_ids`.
   - On indexed multi-valued `All` with `!has_non_empty_object` and no `Index(_)`:
     - `candidates = relation_slots(H, T, passing_ids)`.
     - If `failing_ids.len() <= REVERSE_DISQUALIFY_CAP` (e.g. `1024`): subtract `relation_slots(H, T, failing_ids)` directly -> **`Evidence::Exact` with 0 source file reads!**
     - Otherwise emit `Evidence::Candidates(candidates)` + `RelationTruthTable` (verifying only the pruned candidates against in-memory `passing`/`failing` sets — zero target reads!).

### 3.5 Compact In-Memory `RelationTruthTable` (Zero Strings in Hot Loops)

```rust
pub(crate) struct RelationTruthTable {
    pub(crate) hop_path: Path,
    pub(crate) tail_path: Path,
    pub(crate) allow_local_objects: bool,
    targets: RelationTargets,
    passing: Vec<HashSet<Box<str>>>,
    failing: Vec<HashSet<Box<str>>>,
}
```

During residual verification of a source record `row`:
- Walk `hop_path` on `row` respecting `PathStep::Index` / `PathStep::Each` / implicit arrays.
- On `Event::Relation { collection, id }`: look up `t = table.targets.lookup(collection)` (1–4 entry slice in L1, 0 allocs) and check `passing[t].contains(id)` / `failing[t].contains(id)`.
- On `Event::Object` / `Event::Field` (only if `allow_local_objects`): evaluate the local tail predicate directly on the borrowed inline sub-record.
- Combine under `Quantifier::All` / `Quantifier::Any` / `:exists` / `:null`.

### 3.6 Shared Bounded `TargetValueCache` (Relation `SORT BY` & Cross-Relation `Operand::Field`)

```rust
const TARGET_CACHE_BYTES_MAX: usize = 64 * 1024 * 1024; // 64 MiB hard bound per query

/// Query-scoped bounded cache of decoded target records keyed strictly by `(CollectionId, ordinal)`.
/// Shared by relation `SORT BY` and cross-relation `Operand::Field` evaluation.
pub(crate) struct TargetValueCache<'a, L: IndexLoader> {
    index: &'a FileIndex<L>,
    // Keyed strictly by `(CollectionId, target_ordinal)` — zero collection name strings.
    entries: HashMap<(CollectionId, usize), Arc<Value>>,
    approx_bytes: usize,
}
```

How `TargetValueCache` works:
1. **Lookup:** Given `(target_col_id: CollectionId, id: &str)`:
   - Look up live structured ordinals in `index.collection_by_id(target_col_id).catalog.rows_for_id(id)`.
   - For each ordinal, check `entries.get(&(target_col_id, ordinal))`:
     - Hit -> return cloned `Arc<Value>` in O(1) (0 file reads!).
     - Miss -> decode via `target_col.load_value(handle)` (counting I/O in `FileQuerySummary`!), estimate bytes, and insert if `approx_bytes + est <= TARGET_CACHE_BYTES_MAX` (if full, return the decoded `Arc<Value>` without exceeding the memory bound — or evict/clear cleanly so memory stays strictly bounded).
2. **Used by cross-relation `Operand::Field` (`entry.year = year`, `entry.year = other.year`, `entry.title = @record.id`):**
   - For each surviving source candidate (already pruned by any indexed terms in `FileFilter`!), extract all selected left values and right values by walking the path on the borrowed source record, recursively crossing any `Event::Relation` hops via `TargetValueCache` (up to `RELATION_HOP_MAX`, and handling inline local objects when present), then evaluate the comparison under `Quantifier::All` / `Quantifier::Any`.
   - Note: because `FileFilter::matches_record` runs on blocking scan workers, pre-loading or synchronous `block_in_place` / async pre-resolution on surviving candidate handles keeps async file reads clean without blocking Tokio executor threads! (Design note: prefer collecting candidate ordinals after indexed pruning and resolving relation `Operand::Field` / relation `SORT BY` in an async phase using `TargetValueCache::get_or_load(...).await` so all target file I/O stays 100% async and cleanly updates `FileQuerySummary`!)
3. **Used by cached computed `SORT BY` through relations (`SORT BY entry.year DESC, title ASC`):**
   - Runs in an async phase after selection produces surviving live ordinals on `S`:
     - Extract sort keys for each surviving source ordinal:
       - `MetadataField` -> `metadata.key(field, &hit)`
       - Local data path -> `ScalarKey::sort_key` on source record
       - Relation sort path -> follow hop(s) via `Path::visit` + `TargetValueCache::first_live(col_id, id).await` (recursively up to `RELATION_HOP_MAX`), extracting final `ScalarKey::sort_key` (returning `Error::ContainerSortKey` on container leaf, `None` on missing/array/dangling/unloaded)!
     - Rank using existing bounded top-k / `CompiledSort` collation comparator (`scan::compare_key_slices`), tie-breaking by input ordinal!
   - **Multi-collection CLI/TUI merge (`crates/cli/src/runner.rs`):**
     - Add a `FileIndex::sort_key_value(&self, collection: &str, path: &Path, row: &dyn Record)` (async helper using `TargetValueCache`) so `runner.rs::ranked_sort_keys` extracts relation sort keys seamlessly when merging sorted pages across `All collections`!

### 3.7 Zero-Allocation Source Posting Probes (`FieldIndex::relation_rows`)

Optimize `FieldIndex::relation_rows` (`crates/core/src/storage/field.rs`) and `FlatFieldStore` (`crates/core/src/storage/flat.rs`):
- Add `FlatFieldStore::get_raw_into(&self, encoded_key: &[u8], out: &mut Slots)` (or `get_raw(&self, encoded_key: &[u8]) -> Option<Slots>`).
- In `FieldIndex::relation_rows`, reuse one scratch `Vec<u8>` buffer (`[TAG_RELATION, target.to_be_bytes(), id.as_bytes()]`) per segment instead of allocating a `String` per target ID per segment, and check `CancelToken::check_stride` inside the probe loop.

---

## 4. Public & Internal API Surface

### 4.1 `FileIndex<L>` Query API (`crates/core/src/query/relation.rs`)

All public methods take collection **names** (`&str`), never `CollectionId`:

```rust
impl<L: IndexLoader> FileIndex<L> {
    /// Explain query plan for `collection`, resolving relation hops against sibling collections.
    pub fn explain(&self, collection: &str, query: &Query<'_>) -> Result<Explanation, Error>;

    /// Execute `query` against `collection`, resolving relation filters and sorts on sibling collections.
    pub async fn execute<'a, E>(
        &'a self,
        collection: &str,
        query: impl Into<Arc<Query<'static>>>,
        delivery: FileDelivery,
        emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<FileQuerySummary, ExecuteError<E>>;

    pub async fn execute_cancellable<'a, E>(
        &'a self,
        collection: &str,
        query: impl Into<Arc<Query<'static>>>,
        delivery: FileDelivery,
        cancel: &CancelToken,
        emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<FileQuerySummary, ExecuteError<E>>;

    pub async fn execute_with_evidence_cancellable<'a, E>(
        &'a self,
        collection: &str,
        query: impl Into<Arc<Query<'static>>>,
        delivery: FileDelivery,
        options: EvidenceOptions,
        cancel: &CancelToken,
        emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<FileQuerySummary, ExecuteError<E>>;

    pub async fn execute_with_raw_cancellable<'a, E>(
        &'a self,
        collection: &str,
        query: impl Into<Arc<Query<'static>>>,
        delivery: FileDelivery,
        evidence: Option<EvidenceOptions>,
        raw_options: RawQueryOptions,
        cancel: &CancelToken,
        emit_structured: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
        emit_raw: impl for<'b> FnMut(RawFallbackResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<FileQuerySummary, ExecuteError<E>>;

    /// Enumerate facets for `collection`, supporting relation filters in `req.query`.
    pub async fn facets_cancellable(
        &self,
        collection: &str,
        req: &FacetRequest<'_>,
        cancel: &CancelToken,
    ) -> Result<FacetPage, Error>;

    /// Resolve a data path (including relation hops) to a sort/display value for multi-collection merges.
    pub async fn extract_field(
        &self,
        collection: &str,
        record: &dyn Record,
        path: &Path,
    ) -> Result<Option<Value>, Error>;
}
```

- Missing `collection` name returns `Err(Error::InvalidPredicate("unknown collection"))`.
- Internal entry points operate strictly on `CollectionId`:
  - `pub(crate) async fn select_live_ordinals_by_id(&self, source: CollectionId, query: &Query<'_>, cancel: &CancelToken) -> Result<(Vec<SegmentHits>, TargetIoSummary), Error>`
  - `pub(crate) fn explain_by_id(&self, source: CollectionId, query: &Query<'_>) -> Result<Explanation, Error>`
- `FileQuerySummary` aggregates both target and source `candidates_scanned`, `scan_files_opened`, and `payload_bytes_read` so benchmarks and diagnostics report honest total I/O.

### 4.2 Diagnostics (`crates/core/src/diagnostics.rs`)

Extend `AccessRoute` so `EXPLAIN` and CLI `--diagnostic` clearly report relation routes:

```rust
pub enum AccessRoute {
    Metadata,
    Exact { index: usize },
    Candidates { index: usize },
    /// Indexed source relation hop resolved exactly via target subquery (0 source file reads).
    RelationExact { index: usize },
    /// Indexed source relation hop pruned candidates; residual verification checks source records.
    RelationCandidates { index: usize },
    /// Unindexed source relation hop (or cross-relation field comparison).
    RelationScan,
    Scan(ScanReason),
}
```

- `AccessRoute::index(self)` returns `Some(index)` for `RelationExact` and `RelationCandidates` so `covered_segments` is reported accurately.
- `SortRoute::Computed` is reported for cached computed relation sorts.

### 4.3 `MatchEvidence` Handling (`crates/core/src/query/evidence.rs`)

- When `execute_with_evidence*` runs on a query containing relation predicate(s):
  - Matched relation predicates emit a `FieldMatch` for the **source relation hop path** (e.g. `Target::Data(Path("entry"))`, `MatchKind::Predicate`) with zero extra target file reads.
  - Non-relation predicates and FTS terms in the same query continue emitting their normal spans and `FieldMatch` entries.

### 4.4 CLI & TUI Integration (`crates/cli/`)

1. **CLI runner (`crates/cli/src/runner.rs`):**
   - Pass `&JsonIndex` + target collection names `&[&str]` into `execute_on_collections_with_options`, so both `--collection contents` and `All collections` queries resolve relations against every collection loaded in the workspace.
   - Use `FileIndex::facets_cancellable`, `FileIndex::explain`, and `FileIndex::extract_field` (for multi-collection sorted page merging on relation sort keys!).
   - Display `RelationExact`, `RelationCandidates`, and `RelationScan` in `--diagnostic` output (`crates/cli/src/output.rs`).
2. **TUI (`crates/cli/src/tui/app.rs` & `crates/cli/src/tui/autocomplete.rs`):**
   - Maintain / construct an O(1) `Arc`-backed `JsonIndex` snapshot from loaded `CollectionSlot`s and execute all TUI queries through it (supporting both `All collections` and `Single(i)` scope).
   - **TUI Field Autocomplete:** When typing a field path (e.g. `entry.` or `entry.places.`), traverse known relations (`col.relations()` — covering BOTH indexed and unindexed `seen_relations`) into loaded target collections (up to 2 hops as the user types `.`) and suggest `rel.<target_field>` with a concise hint (e.g. `[rel->entries]`).
   - **TUI Value Autocomplete:** When completing values on a relation path (e.g. `entry.preferred_title = "F<tab>"`), follow the relation hop(s) to the target collection(s) and run `FacetRequest` on the target's tail path (`preferred_title`).

---

## 5. Planned Module & File Layout

| File | Responsibility |
| --- | --- |
| `crates/core/src/query/relation.rs` *(new)* | Relation path prefix decomposition, `RELATION_HOP_MAX` guard, single-valued conjunction pushdown, target subquery orchestration (`TargetMatches`), `RelationTruthTable`, `FileIndex` query/explain/facet/extract entry points. |
| `crates/core/src/query/relation_cache.rs` *(new)* | Bounded `TargetValueCache` (`TARGET_CACHE_BYTES_MAX`), async relation `SORT BY` key extraction + top-k ordering, and cross-relation `Operand::Field` evaluation. |
| `crates/core/src/query/relation.test.rs` *(new)* | Exhaustive unit/integration tests + independent brute-force reference oracle verifying 100% parity across all feature combinations. |
| `crates/core/src/query/mod.rs` | Wire `#[cfg(feature = "file-ingestion")] mod relation;` and `mod relation_cache;`. |
| `crates/core/src/query/file_filter.rs` | Accept optional `ResolvedRelations` in `FileFilter`; inject per-segment relation `Evidence` and residual `RelationTruthTable` evaluation. |
| `crates/core/src/query/files.rs` | Expose internal `execute_sections_with_relations`, `scoped_facets_with_relations`, and `select_live_ordinals` helpers reused by `query/relation.rs`. |
| `crates/core/src/query/evidence.rs` | Emit source-hop `FieldMatch` for matched relation predicates without target file reads. |
| `crates/core/src/storage/field.rs` | Cache `has_non_empty_object: bool` on `FieldIndex` at `seal()`; optimize `FieldIndex::relation_rows` with zero-alloc flat probe buffer + `CancelToken` stride checks. |
| `crates/core/src/storage/flat.rs` | Expose `pub(crate) fn get_raw(&self, encoded_key: &[u8]) -> Option<Slots>` for zero-allocation relation posting probes. |
| `crates/core/src/diagnostics.rs` | Add `AccessRoute::{RelationExact, RelationCandidates, RelationScan}`. |
| `crates/core/src/ingestion/files/index_store.rs` | Expose `pub(crate)` `CollectionId` helpers needed by `query/relation.rs` and `relation_cache.rs`. |
| `crates/cli/src/runner.rs`, `output.rs`, `main.rs` | Route CLI query/explain/facets/sorted-merge through `JsonIndex`; display new `AccessRoute` variants. |
| `crates/cli/src/tui/app.rs`, `autocomplete.rs` | Execute TUI queries through workspace `JsonIndex` snapshot; add relation field & value autocomplete (`entry.<tab>` and `entry.title = "F<tab>"`). |
| `crates/loader-json/src/index.test.rs` | End-to-end persisted + reopened `JsonIndex` relation filter, sort, refresh, and tombstone tests. |
| `crates/loader-json/examples/bench_musenalm_json/` | Add Musenalm relation query benchmark cases & zero-regression measurement against non-relation baseline. |

---

## 6. Phased Implementation Plan

1. **Phase 1 — Core Storage & `FileCollection` Primitives:**
   - Add `FlatFieldStore::get_raw` (zero-allocation relation posting lookup), `FieldIndex::has_non_empty_object()`, and cancellable zero-alloc `relation_rows`.
   - Add `AccessRoute::{RelationExact, RelationCandidates, RelationScan}` in `diagnostics.rs`.
   - Add internal `FileCollection::select_live_ordinals` and `FileFilter` relation-leaf hooks (`ResolvedRelations` + `RelationTruthTable`).
2. **Phase 2 — Relation Planner & `FileIndex` Filtering (`query/relation.rs`):**
   - Implement path prefix matching (handling `Each` / `Index` steps cleanly), `RELATION_HOP_MAX` cycle/depth guard, and single-valued conjunction pushdown.
   - Implement target subquery evaluation (`TargetMatches`), multi-hop recursion, polymorphic targets, unloaded/dangling/tombstoned/raw/duplicate target IDs, mixed local-object+relation paths, and `:exists` / `:null` / `:length` / `:lower`.
   - Implement `MatchEvidence` source-hop reporting without target file reads.
3. **Phase 3 — Bounded `TargetValueCache`, Relation `SORT BY`, and Cross-Relation `Operand::Field` (`query/relation_cache.rs`):**
   - Implement memory-bounded `TargetValueCache` keyed by `(CollectionId, target_ordinal)`.
   - Implement async cached computed `SORT BY` through single-hop/multi-hop/positional/compound/collated relation paths (matching `Path::visit` and `sort::validate` semantics, first live row for duplicate target IDs).
   - Implement cross-relation `Operand::Field` residual evaluation (`entry.year = year`, `year = entry.year`, `entry.year = other.year`, `entry.title = @record.id`).
   - Expose public `FileIndex::{execute*, explain, facets_cancellable, extract_field}` strictly by collection name.
4. **Phase 4 — CLI & TUI Integration + Autocomplete:**
   - Route CLI (`runner.rs`, `output.rs`, `main.rs`) and TUI (`app.rs`) through workspace `JsonIndex` snapshots, including multi-collection relation `SORT BY` merging.
   - Implement relation field (`entry.<tab>`, `entry.places.<tab>`) and value (`entry.title = "F<tab>"`) autocomplete in `crates/cli/src/tui/autocomplete.rs`.
5. **Phase 5 — Exhaustive Testing, Oracle Parity, and Musenalm Benchmarks:**
   - Add an independent brute-force reference oracle in `relation.test.rs` that expands every record's relations from raw decoded `Value`s and asserts 100% hit-set and sort-order parity across indexed vs unindexed, flat vs btree, single-hop vs multi-hop, `All` vs `Any`, `And`/`Or`/`Not`, modifiers, `Operand::Field`, `SORT BY`, mixed objects/scalars, tombstones, raw fallbacks, duplicate IDs, polymorphic targets, unloaded targets, and cycles.
   - Add persisted/reopened/refreshed `JsonIndex` tests in `crates/loader-json/src/index.test.rs` and CLI/TUI tests (including autocomplete) in `crates/cli/`.
   - Run full workspace checks (`cargo fmt --check`, strict `clippy`, all feature matrices, doctests) and release Musenalm benchmarks verifying 0 source file reads on indexed relation joins and zero regression on non-relation queries.

---

## 7. Acceptance Criteria

1. **Functional correctness & oracle parity:**
   - Single-hop (`entry.title = "Faust"`), nested-object-hop (`agents.agent.name ?= "Goethe"`), array-hop (`places.name ?= "Berlin"`, `places[0].name = "Berlin"`), and multi-hop (`entry.places.name ?= "Berlin"`, `entry.series.title ~i "%almanach%"`) filters match the independent brute-force reference oracle 100%.
   - `Quantifier::All` vs `Quantifier::Any`, `And`/`Or`/`Not`, `:exists`, `:null`, `:length`, `:lower`, temporal macros (`today`, `last 30d`), contains (`~`, `!~`, `~i`, `!~i`), single-valued conjunction pushdown, and cross-relation `Operand::Field` (`entry.year = year`, `entry.year = other.year`) match exact local-path semantics.
   - `SORT BY` through relation fields (`SORT BY entry.year DESC`, `SORT BY entry.preferred_title COLLATE de`, `SORT BY places[0].name`, compound `SORT BY entry.year DESC, title ASC`, and multi-collection `All collections` merge) matches the oracle; implicit array hops yield missing (sorted last), `[*]` returns `Error::WildcardSort`, container leaf returns `Error::ContainerSortKey`, and duplicate target `@record.id` uses the first live target row deterministically.
   - Polymorphic relations, unloaded target collections (treated as dangling), dangling IDs, tombstoned/raw target records, duplicate target `@record.id`s, mixed relation + plain scalar fields, and mixed relation + local nested object fields all behave cleanly without false positives or errors.
   - Cyclic relation schemas (e.g. `a -> b -> a`) are bounded by `RELATION_HOP_MAX` and return `Error::InvalidPredicate` when exceeded.
2. **Performance & I/O guarantees:**
   - Indexed single-valued hops, indexed multi-valued `Any` hops, and indexed `:exists`/`:null` hops (without local objects at the hop) execute with **0 source file reads** (`candidates_scanned == 0` on source when target is also indexed; verified in tests and Musenalm benchmarks).
   - Unindexed relation hops evaluate the target collection **once** (no N+1 target reads) and short-circuit with **0 source file reads** when 0 target IDs match a positive predicate.
   - `TargetValueCache` loads each distinct referenced target record at most once per query and stays strictly bounded by `TARGET_CACHE_BYTES_MAX`.
   - Non-relation queries show zero measurable regression on `bench_musenalm_json`.
3. **API & Internal ID discipline:**
   - Zero internal `CollectionId` or segment target `u32` IDs appear in any public signature or output.
   - Zero collection name strings are stored or cloned in hot posting, truth-table, or cache loops.
4. **CLI & TUI usability:**
   - CLI `--collection contents 'entry.preferred_title ~i "%musen%" SORT BY entry.year DESC'` and `All collections` queries work end-to-end, `--diagnostic` shows `RelationExact`/`RelationCandidates`/`RelationScan`, `--evidence` emits source-hop `FieldMatch` without target reads, and TUI `entry.<tab>` / `entry.title = "F<tab>"` autocompletes target fields and values.
5. **Quality gates:**
   - `cargo fmt --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo test --workspace --all-targets --all-features`, `cargo test -p obj-core --no-default-features`, and `cargo test --workspace --doc --all-features` all pass.
