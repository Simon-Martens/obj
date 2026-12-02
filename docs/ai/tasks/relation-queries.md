# Task: Querying Through Relation Fields (`relation-queries`)

- **Task ID:** `relation-queries`
- **Integration branch:** `integration/id-and-relation-scalar-keys` (continuation of `id-and-relation-scalar-keys`)
- **Status:** Specification ready for user review (do not implement until explicitly authorized)
- **Scope:** Forward cross-collection filtering through relation fields using simple dot paths (e.g. `entry.name = "Faust"`, `agents.agent.name ?= "Goethe"`, `entry.places.name ?= "Berlin"`), evaluated on the target collection(s) with indexed zero-read semijoins and unindexed fallback, `FileIndex` query/explain/facet APIs, CLI/TUI integration, and TUI relation path autocomplete.

---

## 1. Objective & Design Principles

Enable filtering records in a source collection by predicates evaluated on related records in one or more target collections using standard dotted path syntax:

```text
entry.preferred_title ~i "%frühling%"
entry.year >= 1800 && entry.year <= 1810
agents.agent.name ?= "Goethe"
entry.places.name ?= "Berlin"
!(entry.year < 1800) && type = "Gedicht"
```

### Core Architectural Invariants

1. **Zero query grammar changes:** Users traverse relations with ordinary `.` path syntax (`PathStep::Key`, `PathStep::Each`, `PathStep::Index`). No new join syntax or arrow operators are introduced.
2. **Evaluate on the target collection(s):** Every relation predicate evaluates its tail predicate directly on the referenced target collection(s) using `FileCollection`'s full query engine (field indexes, bigram FTS prefilters, temporal macros, tombstones, raw-fallback exclusion, cancellation). Target collections are never probed N+1 times per source record.
3. **Internal IDs everywhere, names at the public API boundary:**
   - All public APIs (`FileIndex`, `RelationEdge`, `Event::Relation`, `Literal::Relation`, `FacetBucket`) address collections strictly by **name** (`&str` / `String`).
   - All internal planner, resolver, truth-table, and posting hot paths address collections strictly by dense `u32` IDs (`CollectionId` in `FileIndex`, segment-local `u32` target IDs in `RelationTargets` / `ScalarKey::Relation`). Zero internal IDs leak publicly; zero collection names are stored or cloned in hot loops.
4. **Indexed fast path (0 source file reads) + exact unindexed fallback:**
   - When the source relation field is indexed in `Settings.fields`, relation semijoins probe `FileCollection::relation_slots` directly (`ScalarKey::Relation { target, id }`) with **zero source file reads** for single-valued hops, multi-valued `Quantifier::Any`, and `:exists`/`:null`.
   - When the source relation field is **not** in `Settings.fields`, `SeenPathTrie` (`seen_relations`, persisted in `manifest.bin` v10) still exposes the relation path and observed target collection(s), so the planner still evaluates the tail predicate **once** on the target collection(s), short-circuits immediately when 0 target IDs match, and verifies surviving source candidates against a compact in-memory target truth table.
5. **Simplicity & minimal surface area (Tiger Style):**
   - Reuse existing `FileFilter`, `Expr` 3-valued bitmap algebra (`Exact` / `Candidates` / `Scan`), `FileCatalog::rows_for_id` / `hit(ordinal).id`, `FieldIndex::relation_rows`, and `FileCollection` execution/delivery/sorting pipelines.
   - Zero overhead on queries that contain no relation hops (O(terms) no-op dispatch directly to existing `FileCollection` execution).
   - Keep functions `<= 70` lines, lines `<= 100` columns, explicit bounds (`RELATION_HOP_MAX`), and paired pre/postcondition assertions.

### Explicitly Out of Scope (Deferred to Later Tasks)

1. **Backlinks / reverse relation queries and backlinks display in CLI/TUI** (explicitly excluded from this task).
2. **`SORT BY` through relation paths** (e.g. `SORT BY entry.year`): return a clear `Error::InvalidPredicate("sorting through relation fields is not supported")` rather than silently treating the path as missing.
3. **Field-to-field comparisons across relations** (`Operand::Field` where either side crosses a relation hop, e.g. `entry.year = year`): return `Error::InvalidPredicate("field-to-field comparisons across relations are not supported")` rather than silently returning 0 hits.
4. **Target-side match evidence spans** (reading target records to extract byte highlights inside target files): during `collect_evidence` / `execute_with_evidence`, a matched relation predicate emits a `FieldMatch` for the **source** relation hop path (or suppresses target-body spans) without performing extra target file I/O. Full cross-record evidence highlights remain a follow-up.
5. **Resident in-memory multi-collection `Collection<'a, R>` join container:** Cross-collection execution lives on `FileIndex<L>` (which owns all loaded `FileCollection<L>` snapshots and internal `CollectionId`s).

---

## 2. Exact Semantics

Every relation predicate MUST match the exact logical semantics of `obj`'s local nested-path evaluation (`crates/core/src/query/predicate.rs`) as if each `Event::Relation { collection, id }` expanded in place to the live target record(s) in `collection` whose `@record.id == id`.

### 2.1 Path Resolution & Relation Prefix Splitting

Given a data path `P = [s_0, s_1, ..., s_{k-1}]` (`k >= 2`) evaluated against source collection `S`:

1. **Normalized relation-path lookup:**
   - `S.relations()` yields every observed `(rel_path, target_names)` from indexed `FieldIndex` entries and unindexed `seen_relations`.
   - Normalize `PathStep` sequences for prefix comparison by collapsing array traversal steps (`PathStep::Each` and `PathStep::Index(_)` are transparent for schema lookup, because `SeenPathTrie` collapses arrays and `Settings.fields` may declare `agents.agent` or `agents[*].agent` or `places[*]`).
   - Find the **shortest** strict prefix `H = P[..m]` (`1 <= m < k`) whose key-step sequence matches a known relation path in `S.relations()` (and ensure `P[m]` is NOT an array step belonging to `H` itself: i.e. trailing `PathStep::Each` / `PathStep::Index(_)` immediately following the relation key belong to `H` so `places[*].name` splits as `H = places[*]`, `tail = name`, and `places[0].name` splits as `H = places[0]`, `tail = name`).
   - Remaining suffix `T_path = P[m..]` (`!T_path.is_empty()`) is the **tail path** evaluated on each target collection.
2. **Exact path without suffix (`m == k`):**
   - A predicate on the relation field itself (e.g. `entry = "abc123"`, `entry:exists = true`, `agents.agent ?= "a1"`) does **not** split into a cross-collection join; it continues to run directly against `S`'s own relation scalar keys as implemented today.
3. **Multi-hop chains (`a.b.c`):**
   - After splitting `P` on `S` into `(H_1, tail_1)` targeting `{T_1, ...}`, the resolver recursively inspects `tail_1` against each loaded target `T_i`.
   - If `tail_1` itself has a known relation prefix `H_2` on `T_i`, it splits again into `(H_2, tail_2)` targeting `T_2`, and so on, until the remaining tail is a local path on the leaf collection.
   - **Cycle & depth bound:** Define `const RELATION_HOP_MAX: usize = 8;`. If hop depth exceeds `RELATION_HOP_MAX` (including cycles such as `a -> b -> a`), return `Error::InvalidPredicate("relation path exceeds maximum hop depth")`.
4. **No matching relation prefix:**
   - If no strict prefix of `P` is a known relation on `S`, `P` is a normal local path on `S` (zero relation planning cost). This also ensures multi-collection queries across `All collections` (e.g. `entry.year >= 1800` run across `contents`, `entries`, `places`) resolve the relation on `contents` and cleanly return 0 hits on `entries` and `places` without error.

### 2.2 Target Resolution Rules

For a hop `H` on `S` whose observed targets are `target_names`:

1. **ID-keyed lookup:** Resolve each target name once via `FileIndex::collection_id(name) -> Option<CollectionId>`.
2. **Unloaded target collections:**
   - If a target collection name is not currently loaded in `FileIndex`, references to that collection resolve to **zero target records** (dangling references). They do **not** raise an error.
   - If *none* of the observed target collections for `H` are loaded:
     - Positive value predicates (`=`, `!=`, `<`, `<=`, `>`, `>=`, `~`, `!~`, `~i`, `!~i`, `:length`, `:lower`, `:exists = true`, `:null = true`) match 0 target records (and 0 source records unless local nested objects exist at `H`).
     - `:exists = false` / `:null = false` (and `!(...)`) evaluate consistently with 0 resolved target occurrences.
3. **Dangling / deleted / raw target records:**
   - A relation pointing to an ID that does not exist in target collection `T`, was logically deleted (tombstoned), or is a raw-fallback record resolves to **no structured target record**.
   - Target subqueries run over `T`'s live structured records (`tombstones` and `raw_fallback` are excluded automatically by `FileCollection`'s existing query selection).
4. **Duplicate `@record.id` in target collection `T`:**
   - `obj` permits non-unique `@record.id` within a collection (`FileCatalog::rows_for_id(id)` returns `Vec<usize>`).
   - Every live structured record in `T` with `@record.id == id` is an occurrence reached by `Event::Relation { collection: T, id }`.
   - Under `Quantifier::Any`, an ID `id` passes if **any** live record in `T` with that ID matches `tail`.
   - Under `Quantifier::All`, an ID `id` has:
     - `has_pass`: at least one live record with `id` has `>= 1` passing occurrence on `tail`.
     - `has_fail`: at least one live record with `id` has `>= 1` failing occurrence on `tail`.
     - An ID passes `All` on its own iff `has_pass && !has_fail`.
5. **Polymorphic relation fields (multiple target collections at `H`):**
   - If `H` references both `T1` and `T2`, evaluate `tail` independently on `T1` and `T2`, keyed by `(CollectionId, id)`.
   - `(T1, "42")` and `(T2, "42")` remain completely distinct in both indexed postings (`ScalarKey::Relation { target: u32, id }`) and the in-memory truth table.

### 2.3 Quantifiers (`All` vs `Any`), Negation, and Modifiers

Matching `crates/core/src/query/predicate.rs`:

| Predicate Form | Exact Record-Level Semantics on Source Record `r` |
| --- | --- |
| **Ordinary comparison, `Quantifier::Any`** (`?=`, `?!=`, `?<`, `?<=`, `?>`, `?>=`, `?~`, `?!~`, `?~i`, `?!~i`, `:lower ?=`, `:length ?=`) | True iff **at least one** selected occurrence across all resolved target records (and any local nested object at `H`) matches the comparison. |
| **Ordinary comparison, `Quantifier::All`** (`=`, `!=`, `<`, `<=`, `>`, `>=`, `~`, `!~`, `~i`, `!~i`, `:lower =`, `:length =`) | True iff **at least one** occurrence is selected across all resolved target records (and any local nested object at `H`) **AND every** selected occurrence matches the comparison. Missing `H`, `null` at `H`, non-relation scalar at `H`, empty array at `H`, dangling refs, or targets missing `tail` contribute 0 occurrences (so `count == 0` -> false; a sibling target with missing `tail` does not fail `All` if another target supplies a matching `tail`, identical to `predicate.rs`). |
| **`:exists = true` / `:exists != false`** | True iff `tail:exists = true` on **at least one** resolved target record (or local nested object at `H`). |
| **`:exists = false` / `:exists != true`** | True iff `tail:exists = true` on **zero** resolved target records (and zero local nested objects at `H`). Includes missing `H`, `null`, dangling refs, and targets lacking `tail` — identical to `predicate.rs::matches_presence`. |
| **`:null = true` / `:null != false`** | True iff `tail:null = true` on **at least one** resolved target record (or local nested object at `H`). |
| **`:null = false` / `:null != true`** | True iff `tail:null = true` on **zero** resolved target records (and zero local nested objects at `H`) — identical to `predicate.rs::matches_presence`. |
| **Boolean negation `!(...)`** | Handled by `Expr::Not` over the leaf's exact truth value on `r`. E.g. `!(entry.year >= 1800)` matches records whose `entry` has `year < 1800`, missing `year`, missing `entry`, or dangling `entry`. |
| **Mixed local-object + relation field** | If some records in `S` have a local nested object at `H` (e.g. `{ "entry": { "title": "Inline" } }`) while others have `Event::Relation`, a record with an inline object evaluates `H.tail` locally, while a record with `Event::Relation` evaluates via the target truth table; an array containing both evaluates both under the predicate's quantifier. |
| **Mixed non-object scalar + relation field** | If some records in `S` have a plain `String`, `Number`, `Bool`, or `Null` at `H` (e.g. `"unlinked"`), those non-relation scalars cannot be traversed by `.tail` and contribute 0 occurrences (identical to traversing `a.b` when `a` is `"unlinked"`). |
| **Explicit positional index `H = places[0]`** | Only element `0` of `places` is traversed. Because `FieldIndex` flattens array elements onto `ELEMENT_BASE`, a positional index step `PathStep::Index(_)` in `H` uses indexed postings as `Candidates` (pruning to records referencing a matching target anywhere in `places`) and verifies position `0` on the source record! |

---

## 3. Execution Architecture

### 3.1 Target-First Semijoin Strategy

For each source collection `S` and compiled query `Q`:

```text
Query on FileIndex (source = S)
  │
  ├─ 1. Bind query terms once with pinned `now_utc_ns` (shared across all hops!)
  ├─ 2. Inspect compiled leaves + sort paths:
  │      - Reject relation paths in `query.sort` -> Error::InvalidPredicate
  │      - Reject relation paths in `Operand::Field` -> Error::InvalidPredicate
  │      - Detect relation leaves by matching strict path prefixes against `S.relations()`
  │      - Fast exit: if 0 relation leaves, delegate directly to `FileCollection` (0 overhead!)
  ├─ 3. Optional Single-Valued Conjunction Pushdown (Section 3.3):
  │      - Group top-level positive conjunction leaves sharing the SAME proven single-valued
  │        indexed hop `H` (no `Or`/`Not` wrapping) into one compound target subquery on each `T`.
  ├─ 4. Evaluate each relation leaf (or pushed group) on loaded target collection(s) `T`:
  │      - Run target subquery on `T` (recursively via `FileIndex` if `tail` has further hops!)
  │      - Extract live matching target record IDs from `T.catalog` in memory (0 extra file reads)
  │      - For `Quantifier::All` on multi-valued/positional/mixed hops, also compute failing target IDs
  │        so source verification needs 0 target file reads!
  ├─ 5. Map target IDs back to source `S` per-segment `Evidence`:
  │      - Indexed hop -> probe `S`'s `FieldIndex::relation_rows` via `u32` target IDs:
  │          * Single-valued, no local objects, no `Index(_)` step -> `Evidence::Exact(slots)` (0 source reads!)
  │          * Multi-valued `Any`, no local objects, no `Index(_)` step -> `Evidence::Exact(slots)` (0 source reads!)
  │          * `:exists` / `:null`, no local objects, no `Index(_)` step -> `Evidence::Exact(slots)` (0 source reads!)
  │          * Multi-valued `All`, or `Index(_)` step, or local objects present ->
  │            `Evidence::Candidates(slots)` (or `Scan` if local objects may match without relation)
  │            + compact in-memory `RelationTruthTable` for residual source verification
  │      - Unindexed hop (known via `seen_relations`):
  │          * If positive predicate and 0 target IDs matched and no local objects in `seen_paths` ->
  │            `Evidence::Exact(empty)` (0 source reads!)
  │          * Otherwise -> `Evidence::Scan` + compact in-memory `RelationTruthTable`
  └─ 6. Inject precomputed `RelationEvidence` into `FileFilter` and run normal `FileCollection`
        selection, residual file scanning, sorting, pagination, delivery, and raw-fallback handling!
```

### 3.2 Proving "No Local Nested Objects at `H`" (Zero-Read Exactness Condition)

To safely emit `Evidence::Exact(slots)` without scanning source files for inline objects at `H`, we need an O(1) proof that no record in `S` contains a non-empty local object at `H`:

1. **For indexed `FieldIndex` (`crates/core/src/storage/field.rs`):**
   - `FieldSegment` already records `ScalarKey::NonEmptyObject` whenever an object is visited at the indexed path!
   - Add a 1-bit cached flag `has_non_empty_object: bool` computed at `FieldIndex::seal()` (by probing `seg.store.get(&ScalarKey::NonEmptyObject)` once per segment during `seal()` — O(log K) once at build/open time, zero format bump needed!).
   - Expose `pub(crate) fn has_non_empty_object(&self) -> bool` on `FieldIndex`.
   - When `!field.has_non_empty_object()`, **zero** records in `S` have a local nested object at `H`!
2. **For unindexed `seen_relations` (`FileCatalog`):**
   - Check `seen_paths`: if `auto_fts == true`, `seen_paths` is not capped at `SEEN_PATHS_MAX` (or `H` has no child paths under `H` in `seen_paths`), we can check whether any path in `seen_paths` has `H` as a strict prefix.
   - Conservative rule (always sound): only assume `!has_local_objects` for unindexed `H` when `S.settings().auto_fts && S.catalog.seen_paths.len() < SEEN_PATHS_MAX` AND no path in `S.catalog.seen_paths` has `H` as a strict prefix! (Otherwise keep local-object evaluation enabled during residual scan.)

### 3.3 Single-Valued Conjunction Pushdown Optimization

Consider the common Musenalm query:
```text
entry.year >= 1800 && entry.year <= 1810 && entry.preferred_title ~i "%almanach%"
```

- When multiple top-level positive conjunction leaves share the **exact same hop `H`** on `S`, AND `H` is **proven single-valued** (`!field.is_multivalued()`, no `PathStep::Each`/`PathStep::Index`, no local objects, and none of the leaves are `:exists = false` / `:null = false`):
  - Pushing all of those leaves into a **single compound `Query`** on each target collection `T` (`year >= 1800 && year <= 1810 && preferred_title ~i "%almanach%"`) is **100% semantically equivalent** because each source record references at most one target record at `H` (assuming unique live target IDs; if a target ID has duplicate live records in `T`, guard or evaluate per-leaf when `T` has duplicate IDs — note `FileCatalog` can cheaply check or handle this during ID extraction!).
  - **Performance payoff:** Instead of scanning `entries` 3 times and probing `contents`'s `entry` postings for 2,000 + 2,000 + 500 IDs, `entries` runs **one** indexed conjunction yielding e.g. 12 IDs, and `contents` probes **12** posting keys!
- **Strict safety rule — NEVER push across multi-valued hops:**
  - If `field.is_multivalued()` (e.g. `places.name ?= "Berlin" && places.name ?= "Weimar"`), each leaf MUST be evaluated separately on the target collection because a single source record can link to multiple distinct target records!
- **Keep it simple:** Only push top-level positive conjunction leaves with identical single-valued hop `H` (no complex CNF/DNF algebraic rewriting). If all leaves in a pushed group are satisfied by a single `Exact(slots)` bitmap, attach that bitmap to the first leaf in the group and `Exact(all)` (or skip) for the remaining grouped leaves so `FileFilter`'s `Expr` stays structurally unchanged.

### 3.4 Target Outcome Computation (`TargetMatchSet`)

Define a compact internal result for evaluating one tail predicate on a single target collection `T: CollectionId`:

```rust
/// Result of evaluating a relation tail predicate on one loaded target collection.
pub(crate) struct TargetMatches {
    pub(crate) collection_id: CollectionId,
    /// Target record IDs that contribute at least one passing occurrence.
    pub(crate) passing_ids: Vec<Box<str>>,
    /// Target record IDs that contribute at least one failing occurrence
    /// (populated only when needed for `Quantifier::All` verification).
    pub(crate) failing_ids: Vec<Box<str>>,
}
```

How `passing_ids` and `failing_ids` are obtained from target collection `T`:

1. **Ordinary predicate with `Quantifier::Any`, or single-valued `Quantifier::All`, or `:exists` / `:null`:**
   - Run `T`'s selection (`select_live_ordinals(tail_query, cancel)` — returns live matching segment `Slots` without loading payloads or sorting!).
   - Collect distinct `T.catalog.hit(ordinal).id` for every surviving slot in `T` -> `passing_ids` (sorted & deduplicated).
   - **Duplicate target ID check for single-valued `Quantifier::All`:** If `T` has any ID in `passing_ids` with `rows_for_id(id).len() > 1`, verify whether another live record with that same `id` has a failing occurrence on `tail` (only checked for IDs that actually have `> 1` live row in `T`, so 0 overhead in the normal unique-ID case!).
2. **Multi-valued / positional / mixed `Quantifier::All`:**
   - Compute `passing_ids`: target IDs with `>= 1` passing occurrence on `tail` (run `tail` with `Quantifier::Any` on `T`).
   - Compute `failing_ids`: target IDs with `>= 1` failing occurrence on `tail` (run the **negated-comparison** leaf with `Quantifier::Any` on `T`! E.g. for `name = "Berlin"`, failing targets match `name ?!= "Berlin"`; for `year >= 1800`, failing targets match `year ?< 1800`; for `title ~i "%x%"`, failing targets match `title ?!~i "%x%"`; for `:length = 3`, failing targets match `:length ?!= 3`; for non-matching scalar types at `tail`, e.g. `year` is a string `"unknown"` while predicate is `year >= 1800`, see exact complement note below!).
   - **Exactness check for type mismatches in `failing_ids`:**
     - Watch out! In `obj`, if a target record has `{ "year": "unknown" }` (a string) and the query is `year >= 1800`, `"unknown"` is a **failing** occurrence under `Quantifier::All` (`"unknown" >= 1800` is false), **AND** `"unknown" < 1800` is ALSO false (cross-type `<` is false)!
     - Therefore, **do NOT approximate failing occurrences with `<`/`!=` inversion alone!**
     - Instead, compute `failing_ids` cleanly and 100% accurately:
       - A target record `t` in `T` has a failing occurrence for leaf predicate `P` iff `select(t, tail)` yields `>= 1` occurrence where `!P.occurrence_matches(occ)`.
       - Run `T`'s fast `select_live_ordinals` for `P_all` (`tail` with `Quantifier::All`) -> `all_pass_slots`.
       - Run `T`'s fast `select_live_ordinals` for `P_any` (`tail` with `Quantifier::Any`) -> `any_pass_slots`.
       - For any target record `t` in `any_pass_slots \ all_pass_slots`: `t` is GUARANTEED to have BOTH a passing and a failing occurrence -> its ID is in BOTH `passing_ids` and `failing_ids`!
       - For any target record `t` NOT in `any_pass_slots` that has `tail` present (checked via `tail:exists = true` — 0 file reads when `tail` is indexed!): if `tail` yields `>= 1` scalar occurrence (not an empty array `[]`), `t` is a failing target!
       - Even better — for **indexed** multi-valued `All`, notice we ONLY need `failing` status for target IDs that actually co-occur on the **pruned candidate source records** (`candidates = relation_slots(H, T, passing_ids)`), OR if `T` is small/indexed we compute the exact `failing_ids` bitmap via `present_slots(tail) \ empty_array_slots(tail) \ all_pass_slots`!
       - **Wait — verify that identity!**
         For any scalar predicate `P` on `tail` (with `Flatten::Recursive`):
         - A target record `t` contributes `0` scalar occurrences iff `tail` is missing OR `tail` is an empty array `[]` (or array of empty arrays).
         - Every other target record `t` contributes `>= 1` scalar occurrences.
         - Of those, `all_pass_slots` are the ones where **every** occurrence passes.
         - Therefore, every target record with `>= 1` scalar occurrence that is NOT in `all_pass_slots` has **`>= 1` failing occurrence**!
         - And for `Quantifier::All` on a source record `r` referencing target IDs `{id_1, ..., id_k}`:
           - `r` matches `H.tail <All>` iff:
             1. At least one `id_j` is in `passing_ids` (so `count >= 1` and at least one passes), AND
             2. **Zero** `id_j` are in `failing_ids` (so zero occurrences fail)!
         - **Even simpler for the indexed multi-valued `All` fast path:**
           - `candidates = union_{id in passing_ids} relation_slots(H, T, id)` (prunes 99.9% of source records!).
           - On `candidates`, we can EITHER:
             - (a) If `failing_ids` is already computed and small (`failing_ids.len() <= REVERSE_DISQUALIFY_CAP`, e.g. 1,024), subtract `relation_slots(H, T, failing_ids)` directly -> **`Evidence::Exact` with ZERO source file reads!**
             - (b) Otherwise, pass `candidates` as `Evidence::Candidates` and verify each candidate source record's referenced IDs against `RelationTruthTable` (`passing_set` + lazy/precomputed `failing_set`)!
           - Notice that **both (a) and (b) produce 100% bit-for-bit identical results**, and (a) avoids even reading candidate source files when `failing_ids` is small!

### 3.5 Compact In-Memory `RelationTruthTable` (Zero Strings in Hot Loops)

When residual source-record verification is needed (`Evidence::Candidates` or `Evidence::Scan`):

```rust
/// Per-leaf target lookup table used during residual source-record verification.
/// Stores target collection names once in `targets` and indexes membership by `(u32, &str)`.
pub(crate) struct RelationTruthTable {
    /// Hop path on the source collection (including any explicit `Each` / `Index` steps).
    pub(crate) hop_path: Path,
    /// Tail path (used ONLY if a source record contains a local nested object at `hop_path`).
    pub(crate) tail_path: Path,
    /// Whether local nested objects may exist at `hop_path` on the source collection.
    pub(crate) allow_local_objects: bool,
    /// Target collection name -> dense `u32` ID local to this truth table.
    targets: RelationTargets,
    /// Per local target `u32` ID: sorted `Box<str>` (or `HashSet<Box<str>>`) of passing IDs.
    passing: Vec<HashSet<Box<str>>>,
    /// Per local target `u32` ID: optional failing IDs (present only for `Quantifier::All`).
    failing: Vec<HashSet<Box<str>>>,
}
```

Trace residual evaluation of one source record `row` against a `RelationTruthTable`:
1. Walk `hop_path` on `row` (using `model::record` selection respecting `PathStep::Index` / `PathStep::Each` / implicit arrays):
   - On `Event::Relation { collection, id }`:
     - Look up `t = table.targets.lookup(collection)` (tiny 1–4 entry slice, L1 hit, 0 allocations).
     - Check `table.passing[t].contains(id)` (and for `All`, `table.failing[t].contains(id)`).
     - Update `(any_pass, any_fail)` counters.
   - On `Event::Object` / `Event::Field` (ONLY if `allow_local_objects`):
     - Evaluate the local tail predicate directly on the borrowed inline sub-record!
   - On any other scalar (`Text`, `Number`, `Bool`, `Null`, `Id`, etc.): ignore (0 occurrences).
2. Final truth:
   - `:exists` / `:null`: `(any_pass == expected) == (comparison == Comparison::Eq)`
   - `Quantifier::Any`: `any_pass`
   - `Quantifier::All`: `any_pass && !any_fail`
3. **Zero target file I/O, zero `String` allocations per source record!**

### 3.6 Probing Source Relation Postings Efficiently (`FieldIndex::relation_rows`)

Let's inspect `FieldIndex::relation_rows` in `crates/core/src/storage/field.rs`:
- Currently `relation_rows(&self, collection: &str, ids: Option<&[&str]>)` loops over `ids` and probes `seg.store.get(&ScalarKey::Relation { target, id: id.into() })` — **allocating a `String` per ID per segment!**
- Optimize `FieldIndex::relation_rows` as part of this task:
  - On `Store::Flat(flat)`: encode `[TAG_RELATION, target.to_be_bytes(), id.as_bytes()]` into a **single reusable stack/scratch `Vec<u8>` buffer** and probe `flat.get_raw(&buf)` directly — **ZERO heap allocations per probed target ID!**
  - Furthermore, because `passing_ids` is sorted and `FlatFieldStore` keys are sorted in `(target, id)` order, probing sorted IDs benefits from CPU cache locality (or two-pointer/galloping cursor when `ids.len()` is large!).
  - When `ids.len() == 0`, return empty `Slots` immediately without touching any segment.
  - When `ids` is passed as `&[Box<str>]` or `&[&str]`, check `CancelToken::check_stride` inside the loop so large joins remain cooperatively cancellable!

---

## 4. Public & Internal API Surface

### 4.1 `FileIndex<L>` Query API (`crates/core/src/ingestion/files/index_store.rs` & `crates/core/src/query/relation.rs`)

All public methods take collection **names** (`&str`), never `CollectionId`:

```rust
impl<L: IndexLoader> FileIndex<L> {
    /// Explain query plan for `collection`, resolving relation hops against sibling collections.
    pub fn explain(&self, collection: &str, query: &Query<'_>) -> Result<Explanation, Error>;

    /// Execute `query` against `collection`, resolving relation predicates on sibling collections.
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
}
```

- Missing `collection` name returns `Err(Error::InvalidPredicate("unknown collection"))` (or `ExecuteError::Query(...)`).
- Internal entry points operate strictly on `CollectionId`:
  - `pub(crate) async fn select_live_ordinals_by_id(&self, source: CollectionId, query: &Query<'_>, cancel: &CancelToken) -> Result<(Vec<SegmentHits>, u64), Error>`
  - `pub(crate) fn explain_by_id(&self, source: CollectionId, query: &Query<'_>) -> Result<Explanation, Error>`
- `FileQuerySummary` I/O accounting:
  - Sum target collection `candidates_scanned`, `scan_files_opened`, and `payload_bytes_read` from target subqueries into the returned `FileQuerySummary` so diagnostics and benchmarks honestly report **total** query work (both target and source I/O)!

### 4.2 Diagnostics (`crates/core/src/diagnostics.rs`)

Extend `AccessRoute` so `EXPLAIN` and CLI `--diagnostic` clearly distinguish relation routes:

```rust
pub enum AccessRoute {
    Metadata,
    Exact { index: usize },
    Candidates { index: usize },
    /// Indexed source relation hop resolved exactly via target subquery (0 source file reads).
    RelationExact { index: usize },
    /// Indexed source relation hop pruned candidates; residual verification checks source records.
    RelationCandidates { index: usize },
    /// Unindexed source relation hop; target evaluated once, source records scanned against truth table.
    RelationScan,
    Scan(ScanReason),
}
```

- Update `AccessRoute::index(self)` to return `Some(index)` for `RelationExact` and `RelationCandidates` as well (so `covered_segments` is reported accurately in `ExplainedTerm`).
- Update CLI `--diagnostic` formatting in `crates/cli/src/output.rs` to display `RelationExact`, `RelationCandidates`, and `RelationScan`.

### 4.3 `FileFilter` & `FileCollection` Internal Seam (`crates/core/src/query/file_filter.rs` & `crates/core/src/query/files.rs`)

Add an optional `RelationPlan` parameter (empty/none for single-collection `FileCollection::execute`) to internal `FileCollection` execution helpers:

- `FileFilter::new_with_relations(query, plan, collection, relations: Option<ResolvedRelations>, cancel)`
  - In `segment_evidence(...)`: if leaf `i` has precomputed `ResolvedRelationLeaf`, emit its segment `Evidence` (`Exact` / `Candidates` / `Scan`) directly instead of calling local index preparation!
  - In `FileFilter::matches_record(...)`: if leaf `i` has a `RelationTruthTable`, evaluate `table.matches(row, predicate, &mut scratch)` instead of local `predicate.matches(row)`!
- `FileCollection::execute_with_raw_cancellable` simply calls the shared internal helper with `relations = None` — zero code duplication!

### 4.4 CLI & TUI Integration (`crates/cli/`)

1. **CLI runner (`crates/cli/src/runner.rs`):**
   - Pass the workspace `&JsonIndex` (`&FileIndex<JsonLoader>`) + target collection names `&[&str]` into `execute_on_collections_with_options` (instead of bare `&[(&str, &FileCollection<JsonLoader>)]`) so single-collection (`--collection contents`) AND multi-collection queries both resolve relations against all sibling collections loaded in the workspace!
   - Route `--facets` with a filter query through `FileIndex::facets_cancellable`.
   - Route `--diagnostic` `explain` through `FileIndex::explain`.
2. **TUI (`crates/cli/src/tui/app.rs` & `crates/cli/src/tui/autocomplete.rs`):**
   - Build a lightweight O(1) `Arc`-cloned `JsonIndex` snapshot from the loaded `CollectionSlot`s whenever executing a query (or maintain a cached `JsonIndex` snapshot updated on slot publish/refresh/compact).
   - Execute TUI queries through the `JsonIndex` snapshot so filtering `entry.preferred_title ~i "%frühling%"` works in both `All collections` and `Single(contents)` scope!
   - **TUI Field & Value Autocomplete (`crates/cli/src/tui/autocomplete.rs`):**
     - Pass `&JsonIndex` (or all loaded collections by name alongside the active scope collections) into `Autocomplete::update`.
     - **Field completion:** When the active prefix contains a `.` (or when listing fields for active collections), if a prefix matches a known relation path `rel` (from `col.relations()` — covering BOTH indexed and unindexed `seen_relations`!) targeting loaded collection `T`, suggest `rel.<target_field>` (up to 2 hops when the user types further dots, e.g. `entry.<tab>` -> `entry.preferred_title`, `entry.year`, `entry.places`; `entry.places.<tab>` -> `entry.places.name`) with a concise hint like `[rel->entries]`.
     - **Value completion:** When the cursor is on the RHS of a relation path (e.g. `entry.preferred_title = "F<tab>"`), follow the relation hop(s) to the target collection(s) `T` and run `FacetRequest` on `T`'s tail path (`preferred_title`) so live dictionary value completion works through relations too!

---

## 5. Planned Module & File Layout

| File | Responsibility |
| --- | --- |
| `crates/core/src/query/relation.rs` *(new)* | Relation path prefix decomposition, `RELATION_HOP_MAX` guard, target subquery orchestration, `TargetMatches` & `RelationTruthTable`, single-valued conjunction pushdown, `FileIndex` query/explain/facet entry points. |
| `crates/core/src/query/relation.test.rs` *(new)* | Exhaustive unit & integration tests (matrix of indexed/unindexed, single/multi-valued, `All`/`Any`, negation, modifiers, multi-hop, polymorphic, unloaded/dangling/tombstoned/duplicate targets, mixed local-object+relation, cycle guard, cancellation, zero-read assertions). |
| `crates/core/src/query/mod.rs` | Wire `#[cfg(feature = "file-ingestion")] mod relation;`. |
| `crates/core/src/query/file_filter.rs` | Accept optional `ResolvedRelations` in `FileFilter`; inject per-segment relation `Evidence` and residual `RelationTruthTable` evaluation. |
| `crates/core/src/query/files.rs` | Expose internal `execute_sections_with_relations`, `scoped_facets_with_relations`, and `select_live_ordinals` helpers reused by `query/relation.rs`. |
| `crates/core/src/query/evidence.rs` | Handle relation paths cleanly during evidence collection (emit source hop `FieldMatch` without panicking or failing on cross-collection paths). |
| `crates/core/src/storage/field.rs` | Cache `has_non_empty_object: bool` on `FieldIndex` at `seal()`; optimize `FieldIndex::relation_rows` with zero-allocation flat probe buffer + `CancelToken` stride checks. |
| `crates/core/src/storage/flat.rs` | Expose `pub(crate) fn get_raw(&self, encoded_key: &[u8]) -> Option<Slots>` (or `get_raw_into(&self, encoded_key: &[u8], out: &mut Slots)`) for zero-allocation relation posting probes. |
| `crates/core/src/diagnostics.rs` | Add `AccessRoute::RelationExact { index }`, `AccessRoute::RelationCandidates { index }`, `AccessRoute::RelationScan`. |
| `crates/core/src/ingestion/files/index_store.rs` | Expose `pub(crate)` helpers (`collection_id`, `collection_by_id`, `collection_name`, `collection_ids`) as needed by `query/relation.rs`. |
| `crates/cli/src/runner.rs`, `output.rs`, `main.rs` | Route CLI query/explain/facets through `JsonIndex` (`FileIndex<JsonLoader>`); format new `AccessRoute` variants in `--diagnostic`. |
| `crates/cli/src/tui/app.rs`, `autocomplete.rs` | Execute TUI queries through workspace `JsonIndex` snapshot; add relation field & value autocomplete (`entry.<tab>`). |
| `crates/loader-json/src/index.test.rs` | End-to-end persisted + reopened `JsonIndex` relation query tests (including incremental refresh & tombstones across linked collections). |
| `crates/loader-json/examples/bench_musenalm_json/` | Add Musenalm relation query benchmark cases & zero-regression measurement against non-relation baseline. |

---

## 6. Phased Implementation Plan (Recommended Subtasks)

1. **Phase 1 — Core Storage & `FileCollection` Primitives:**
   - Add `FlatFieldStore::get_raw` (zero-allocation relation posting lookup) and `FieldIndex::has_non_empty_object()` + cancellable zero-alloc `relation_rows`.
   - Add `AccessRoute::{RelationExact, RelationCandidates, RelationScan}` in `diagnostics.rs`.
   - Add internal `FileCollection::select_live_ordinals` and `FileFilter` relation-leaf hook (`ResolvedRelations` + `RelationTruthTable`).
2. **Phase 2 — Relation Planner & `FileIndex` Query Engine (`query/relation.rs`):**
   - Implement path prefix matching (handling `Each` / `Index` steps cleanly), `RELATION_HOP_MAX` cycle/depth guard, and validation errors for unsupported relation `SORT BY` and cross-relation `Operand::Field`.
   - Implement target subquery evaluation (`TargetMatches`), single-valued conjunction pushdown, multi-hop recursion, polymorphic targets, unloaded/dangling/tombstoned/duplicate target IDs, and `:exists` / `:null` / `:length` / `:lower`.
   - Implement public `FileIndex::{execute*, explain, facets_cancellable}` APIs strictly by collection name.
   - Handle relation leaves cleanly in `query/evidence.rs`.
3. **Phase 3 — CLI & TUI Integration + Autocomplete:**
   - Wire `crates/cli/src/runner.rs`, `output.rs`, `main.rs`, and `tui/app.rs` through `JsonIndex`.
   - Implement relation path & value completion in `crates/cli/src/tui/autocomplete.rs`.
4. **Phase 4 — Exhaustive Testing, Oracle Parity, and Musenalm Benchmarks:**
   - Write comprehensive unit, integration, persistence/refresh/tombstone, and CLI/TUI tests.
   - Add an independent brute-force reference oracle test in `relation.test.rs` that expands every record's relations from raw decoded `Value`s and asserts 100% hit-set parity across randomized/matrix queries (indexed vs unindexed, flat vs btree, single-hop vs multi-hop, `All` vs `Any`, `And`/`Or`/`Not`, modifiers, tombstones, mixed objects/scalars).
   - Run full workspace verification (`cargo fmt --check`, strict `clippy`, all feature matrices, doctests) and release Musenalm benchmarks verifying zero source file reads on indexed relation joins and zero regression on existing queries.

---

## 7. Acceptance Criteria

1. **Functional correctness & oracle parity:**
   - Single-hop (`entry.title = "Faust"`), nested-object-hop (`agents.agent.name ?= "Goethe"`), array-hop (`places.name ?= "Berlin"`, `places[0].name = "Berlin"`), and multi-hop (`entry.places.name ?= "Berlin"`, `entry.series.title ~i "%almanach%"`) queries return exact results matching an independent brute-force reference evaluator.
   - `Quantifier::All` vs `Quantifier::Any`, `And` / `Or` / `Not`, `:exists`, `:null`, `:length`, `:lower`, temporal macros (`today`, `last 30d`), regex/contains (`~`, `!~`, `~i`, `!~i`), and compound filters combining local + relation terms all match exact semantics.
   - Polymorphic relations (one field pointing to multiple target collections), unloaded target collections, dangling IDs, tombstoned target records, raw-fallback target records, duplicate target `@record.id`s, mixed relation + plain scalar fields, and mixed relation + local nested object fields all behave cleanly without errors or false positives.
   - Cyclic relation schemas (e.g. `a -> b -> a`) are bounded by `RELATION_HOP_MAX` and return `Error::InvalidPredicate` when exceeded.
   - Unsupported relation `SORT BY` and cross-relation `Operand::Field` return `Error::InvalidPredicate` clearly.
2. **Performance & I/O guarantees:**
   - Indexed single-valued hops, indexed multi-valued `Any` hops, and indexed `:exists`/`:null` hops execute with **0 source file reads** (`candidates_scanned == 0` on source when target is also indexed; verified in tests and Musenalm benchmarks).
   - Unindexed relation hops evaluate the target collection **once** (no N+1 target reads) and short-circuit with **0 source file reads** when 0 target IDs match a positive predicate.
   - Non-relation queries show zero measurable regression on `bench_musenalm_json`.
3. **API & Internal ID discipline:**
   - Zero internal `CollectionId` or segment target `u32` IDs appear in any public signature or output.
   - Zero collection name strings are stored or cloned in hot posting/verification loops.
4. **CLI & TUI usability:**
   - CLI `--collection contents 'entry.preferred_title ~i "%musen%"'` and `All collections` queries work out of the box, `--diagnostic` shows `RelationExact` / `RelationCandidates` / `RelationScan`, and TUI `entry.<tab>` autocompletes target collection fields and values.
5. **Quality gates:**
   - `cargo fmt --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo test --workspace --all-targets --all-features`, `cargo test -p obj-core --no-default-features`, and `cargo test --workspace --doc --all-features` all pass.
