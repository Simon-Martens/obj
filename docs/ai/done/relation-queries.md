# Task: Querying Through Relation Fields (`relation-queries`)

- **Task ID:** `relation-queries`
- **Integration branch:** `integration/id-and-relation-scalar-keys` (worktree: `/home/simon/source/obj-integration-id-and-relation-scalar-keys`)
- **Base work:** Builds directly on `id-and-relation-scalar-keys` (`CollectionId` in `FileIndex`, `ScalarKey::Relation { target: u32, id }`, `FieldIndex::relation_targets()`, `SeenPathTrie` `seen_relations` in `manifest.bin` v10).
- **Status:** Detailed implementation blueprint ready for authorization. **Do not start implementing until the user explicitly authorizes it.**
- **Repository rules to follow strictly:**
  - Read `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.
  - Never modify anything in `docs/human/`.
  - Never commit to, merge into, or push to `main` / `master`. Work only in `/home/simon/source/obj-integration-id-and-relation-scalar-keys` on `integration/id-and-relation-scalar-keys`.
  - Keep functions `<= 70` lines, lines `<= 100` columns, use explicit bounds and paired pre/postcondition assertions, and run `cargo fmt --check`, strict `clippy`, full tests (including `--no-default-features`), and doctests.

---

## 1. Exact Scope & Locked Design Decisions

### In Scope
1. **Cross-collection filtering via simple dot paths** (zero parser or AST changes):
   - Single-hop: `entry.title = "Faust"`, `entry.year >= 1800`, `entry.title ~i "%frühling%"`
   - Nested local object -> relation hop: `agents.agent.name ?= "Goethe"`, `agents[*].agent.name ?= "Goethe"`
   - Array of relations: `places.name ?= "Berlin"`, `places.name = "Berlin"`, `places[0].name = "Berlin"`
   - Multi-hop chains (up to `RELATION_HOP_MAX = 8`): `entry.places.name ?= "Berlin"`, `entry.series.title ~i "%almanach%"`
   - Modifiers through relations: `entry.title:exists = true`, `entry.title:exists = false`, `entry.title:null = true`, `entry.title:null = false`, `entry.tags:length >= 2`, `entry.title:lower = "faust"`
   - Temporal macros through relations: `entry.date >= today`, `entry.date >= last 30d` (using one pinned `now_utc_ns` across all hops)
   - Arbitrary Boolean composition: `And`, `Or`, `Not` mixing local, metadata, FTS, regex, and relation leaves
   - Single-valued top-level positive `And` conjunction pushdown (`entry.year >= 1800 && entry.title ~i "%musen%"`)
   - Mixed local-object + relation fields (records with `{ "entry": { "title": "Inline" } }` alongside records with `{ "entry": Relation("entries", "e1") }`)
   - Mixed plain-scalar + relation fields (plain strings/numbers/nulls at a relation path contribute 0 target occurrences)
   - Polymorphic relations (one field pointing to multiple target collections, e.g. `author` -> `["agents", "orgs"]`)
   - Unindexed relation fields (paths not in `Settings.fields`, discovered via `SeenPathTrie` `seen_relations`)
   - Unloaded target collections (treated as dangling: 0 target hits, no error)
   - Cross-relation field-to-field comparisons (`Operand::Field`: `entry.year = year`, `year = entry.year`, `entry.year = other.year`, `entry.title = @record.id`)
2. **Cached computed `SORT BY` through relation fields:**
   - Single-hop (`SORT BY entry.year DESC`), multi-hop (`SORT BY entry.series.title ASC`), positional (`SORT BY places[0].name`), ICU4X collation (`SORT BY entry.preferred_title COLLATE de`), compound (`SORT BY entry.year DESC, title ASC`), and multi-collection `All collections` merge in CLI/TUI.
   - Semantics match local `Path::visit`: implicit array hop without `[0]` (e.g. `SORT BY places.name` where `places` is an array) yields `None` (sorted last); `[*]` returns `Error::WildcardSort`; container leaf returns `Error::ContainerSortKey { ordinal }`; duplicate target `@record.id` deterministically uses the first live structured target record in input order.
3. **`MatchEvidence` on relation predicates:**
   - Emits a `FieldMatch` on the **source relation hop path** (e.g. `Target::Data(Path("entry"))`, `MatchKind::Predicate`, `value: None`, `spans: vec![]`) with zero target file reads during evidence collection, while preserving accurate Boolean branch truth so sibling FTS/predicate evidence is never dropped.
4. **Public `FileIndex<L>` query APIs** (strictly by collection name `&str`, zero `CollectionId` leaked):
   - `FileIndex::explain`, `execute`, `execute_cancellable`, `execute_with_evidence_cancellable`, `execute_with_raw_cancellable`, `facets_cancellable`, `extract_field`.
5. **Diagnostics:** `AccessRoute::{RelationExact { index }, RelationCandidates { index }, RelationScan}`.
6. **CLI & TUI integration:**
   - Route CLI and TUI queries, `--diagnostic`, `--facets`, and multi-collection sorted merges through `JsonIndex` (`FileIndex<JsonLoader>`).
   - TUI autocomplete: field completion (`entry.<tab>`, `entry.places.<tab>`) and value completion (`entry.preferred_title = "F<tab>"`) through known indexed & unindexed relations.
7. **Tests & Benchmarks:** Independent brute-force reference oracle + exhaustive unit/integration/persistence/CLI/TUI tests + Musenalm relation query benchmarks.

### Explicitly Out of Scope (Do NOT Implement)
- Backlinks / reverse relation queries or backlinks display in CLI/TUI.
- Indexed-cursor zero-read relation sort optimization (use cached computed sort only in v1).
- Target metadata syntax after a hop (e.g. `entry.@file.size`). Keep parser & AST untouched.
- Target-body `MatchSpan` highlights in `MatchEvidence`.
- Resident in-memory `Collection<'a, R>` multi-collection join container.

---

## 2. Hard Invariants & Common Pitfalls (Read Before Writing Any Code)

The implementing agent MUST obey every item below:

1. **NEVER leak `CollectionId` or segment target `u32` IDs publicly.** Every `pub` function, struct, or enum uses `&str` / `String` for collection names. Inside `crates/core/src/query/relation*.rs`, use `CollectionId` (`u32`) and `RelationTargets` (`u32`) everywhere — do NOT put collection name `String`s inside per-record loops, `TargetValueCache` keys, or `RelationTruthTable` lookup sets.
2. **Target identity is ALWAYS `@record.id`.** Do NOT look up `id_fields()` to resolve relation targets. Always use `target_col.catalog.rows_for_id(id)` and `target_col.catalog.hit(ordinal).id`.
3. **ALWAYS exclude raw-fallback and tombstoned target records.**
   - `target_col.catalog.rows_for_id(id)` already skips tombstoned records, **but check `target_col.catalog.is_raw_fallback(handle)`** and skip raw-fallback records! A raw-fallback record in target collection `T` has no structured fields and MUST NOT be treated as a matching structured target record.
4. **NEVER block Tokio executor threads inside `FileLoader::scan` / `ScanQuery`.**
   - `ScanQuery::evaluate` is synchronous and runs on blocking workers.
   - `RelationTruthTable` is purely in-memory and synchronous -> safe inside `ScanQuery::evaluate`.
   - `TargetValueCache` performs async file reads (`target_col.load_value(handle).await`) -> **ONLY** run `TargetValueCache` in async phases (`resolve_relation_field_cmps` and `relation_sort_page`), NEVER inside `ScanQuery::evaluate`! Do NOT modify the `FileLoader` trait or `ScanQuery` public signatures.
5. **NEVER push conjunctions across multi-valued relation hops.**
   - `places.name ?= "Berlin" && places.name ?= "Weimar"` MUST NOT be combined into `name = "Berlin" && name = "Weimar"` on `places`.
   - Conjunction pushdown is ONLY allowed when ALL conditions in Section 4.4 hold (`!field.is_multivalued()`, `!field.has_non_empty_object()`, no `Each`/`Index` steps, top-level positive `And`, positive predicates, no duplicate target IDs in `T`).
6. **NEVER compute `Quantifier::All` `failing_ids` by inverting `<` / `!=` comparisons.**
   - A target with `{ "year": "unknown" }` fails `year >= 1800`, AND ALSO fails `year < 1800` (cross-type `<` is false).
   - Always compute `failing` target records via exact `non_empty \ all_pass` as specified in Section 4.5!
7. **NEVER let `PreparedEvidence` treat a relation leaf as a local path.**
   - If `PreparedEvidence::file` runs `predicate.matches(row)` on `entry.title = "Faust"` where `entry` is `Event::Relation`, it returns `false` and **wipes out all `MatchEvidence`** for the entire hit (including sibling FTS hits)! Follow Section 5.3 strictly.
8. **NEVER break `--no-default-features` compilation.**
   - `relation.rs`, `relation_cache.rs`, `FileIndex`, and `FileFilter` are gated under `#[cfg(feature = "file-ingestion")]`.
   - `AccessRoute::{RelationExact, RelationCandidates, RelationScan}` in `diagnostics.rs` is unconditional (no `cfg`), and `FlatFieldStore::get_raw` / `FieldIndex::has_non_empty_object` work under both default and `--no-default-features`.
9. **Zero overhead for non-relation queries.**
   - When a query has 0 relation filter leaves AND 0 relation sort keys, `FileIndex::execute*` / `explain` / `facets_cancellable` MUST delegate directly to `FileCollection` with zero extra allocations or scans.

---

## 3. Exact Storage & Diagnostics Changes (Phase 1)

### 3.1 `crates/core/src/storage/flat.rs`

Add two `pub(crate)` methods on `FlatFieldStore` right after `pub(crate) fn get(&self, target: &ScalarKey) -> Option<Slots>` (around line 1128):

```rust
    /// Binary search for an already-encoded canonical key slice without allocating.
    pub(crate) fn get_raw(&self, encoded: &[u8]) -> Option<Slots> {
        let index = self.find_raw(encoded)?;
        let slots = decode_slots(self.posting_slice(index));
        assert!(!slots.is_empty());
        Some(slots)
    }

    /// Return true when `encoded` exists in the flat dictionary without decoding its posting.
    pub(crate) fn contains_raw(&self, encoded: &[u8]) -> bool {
        self.find_raw(encoded).is_some()
    }

    fn find_raw(&self, encoded: &[u8]) -> Option<usize> {
        let count = self.count as usize;
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match cmp_encoded(self.key_slice(mid), encoded) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Some(mid),
            }
        }
        assert!(lo <= count);
        assert_eq!(lo, hi);
        None
    }
```

Also export `pub(crate) const TAG_RELATION: u8` and `pub(crate) const TAG_NON_EMPTY_OBJECT: u8` if currently private (check visibility in `flat.rs` and make them `pub(crate)`).

### 3.2 `crates/core/src/storage/field.rs`

1. Add `has_non_empty_object: bool` to `FieldIndex` (default `false` in `FieldIndex::new`):
   - Expose:
     ```rust
     /// True when any covered segment stored `ScalarKey::NonEmptyObject` at this field.
     pub(crate) fn has_non_empty_object(&self) -> bool {
         self.has_non_empty_object
     }
     ```
   - In `FieldIndex::seal(mut self, path: crate::Path, covered_slots: u64) -> Index`:
     Compute `self.has_non_empty_object` when `self.domain_flags & DOMAIN_RELATION != 0` (or unconditionally — it is a single O(log K) check per segment!):
     ```rust
     self.has_non_empty_object = self.stores.iter().any(|seg| match seg.store.as_ref() {
         Store::Flat(store) => store.contains_raw(&[super::flat::TAG_NON_EMPTY_OBJECT]),
         store => store
             .get(&ScalarKey::NonEmptyObject)
             .expect("sealed field store")
             .is_some(),
     });
     ```
2. Optimize `FieldIndex::relation_rows` to avoid per-ID `String` allocations on `Store::Flat` and support cooperative cancellation:
   - Change signature to:
     ```rust
     pub(crate) fn relation_rows<S: AsRef<str>>(
         &self,
         collection: &str,
         ids: Option<&[S]>,
         cancel: &crate::CancelToken,
     ) -> Result<Vec<Slots>, Error>
     ```
   - Implementation:
     - Keep a single reusable `let mut probe = Vec::new();` outside the segment loop.
     - For each segment `seg`:
       - `cancel.check()?;`
       - `let Some(target) = seg.relation_targets.lookup(collection) else { return Ok(Slots::default()); };`
       - When `let Some(ids) = ids`:
         - If `ids.is_empty()` -> return `Ok(Slots::default())`.
         - On `Store::Flat(store)`:
           ```rust
           for (i, id) in ids.iter().enumerate() {
               cancel.check_stride(i)?;
               probe.clear();
               probe.push(super::flat::TAG_RELATION);
               probe.extend_from_slice(&target.to_be_bytes());
               probe.extend_from_slice(id.as_ref().as_bytes());
               if let Some(slots) = store.get_raw(&probe) {
                   rows.union(&slots);
               }
           }
           ```
         - On non-flat `Store`: keep `seg.store.get(&ScalarKey::Relation { target, id: id.as_ref().into() })?` with `cancel.check_stride(i)?`.
       - When `ids.is_none()`: iterate `relation_bounds(target)` with `cancel.check_stride(i)?`.
       - If `seg.has_terminal_array`, collapse via `selected_slots(seg, &rows, true)`.
   - Update callers in `crates/core/src/collection.rs` and `crates/core/src/ingestion/files/mod.rs` to pass `&crate::CancelToken::none()` (and add `pub(crate) fn relation_slots_cancellable<S: AsRef<str>>(&self, path: &crate::Path, collection: &str, ids: &[S], cancel: &crate::CancelToken) -> Result<Vec<crate::storage::Slots>, Error>` on `FileCollection`).

### 3.3 `crates/core/src/diagnostics.rs`

Extend `AccessRoute`:
```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccessRoute {
    Metadata,
    Exact { index: usize },
    Candidates { index: usize },
    RelationExact { index: usize },
    RelationCandidates { index: usize },
    RelationScan,
    Scan(ScanReason),
}

impl AccessRoute {
    pub(crate) fn index(self) -> Option<usize> {
        match self {
            Self::Exact { index }
            | Self::Candidates { index }
            | Self::RelationExact { index }
            | Self::RelationCandidates { index } => Some(index),
            Self::Metadata | Self::RelationScan | Self::Scan(_) => None,
        }
    }
}
```
Update exhaustive matches in:
- `crates/cli/src/output.rs` (`format_access_route`):
  - `AccessRoute::RelationExact { .. } => "RelationExact"`
  - `AccessRoute::RelationCandidates { .. } => "RelationCandidates"`
  - `AccessRoute::RelationScan => "RelationScan"`
- `crates/cli/src/tui/app.rs` (around line 231, `RouteSeverity` mapping):
  - `AccessRoute::Metadata | AccessRoute::Exact { .. } | AccessRoute::RelationExact { .. } => RouteSeverity::Exact`
  - `AccessRoute::Candidates { .. } | AccessRoute::RelationCandidates { .. } => RouteSeverity::Candidates`
  - `AccessRoute::Scan(_) | AccessRoute::RelationScan => RouteSeverity::Scan`

### 3.4 `crates/core/src/ingestion/files/index_store.rs`

Confirm these `pub(crate)` methods exist on `FileIndex<L>` (already added in `b823f2e87c`):
- `pub(crate) struct CollectionId(pub(crate) u32);` (make the inner field `pub(crate)` or keep a `pub(crate) fn as_usize(self) -> usize { self.0 as usize }`)
- `pub(crate) fn collection_id(&self, name: &str) -> Option<CollectionId>`
- `pub(crate) fn collection_by_id(&self, id: CollectionId) -> Option<&FileCollection<L>>`
- `pub(crate) fn collection_name(&self, id: CollectionId) -> Option<&str>` (remove `#[allow(dead_code)]` once used by `query/relation.rs`)

---

## 4. Exact Relation Planner & Filter Engine (`crates/core/src/query/relation.rs`)

Create `crates/core/src/query/relation.rs` (gated `#[cfg(feature = "file-ingestion")]` in `crates/core/src/query/mod.rs`).

### 4.1 Constants & Core Data Structures

```rust
/// Maximum number of relation hops allowed in a single dotted path (guards cycles).
pub(crate) const RELATION_HOP_MAX: usize = 8;
const _: () = assert!(RELATION_HOP_MAX > 0 && RELATION_HOP_MAX <= 16);

/// Max failing target IDs for direct reverse-posting subtraction on multi-valued `All`.
/// Above this threshold, prune by `passing_ids` (`Candidates`) and verify on source records.
const REVERSE_DISQUALIFY_CAP: usize = 1024;
```

### 4.2 Exact Path Prefix Splitting Algorithm (`split_relation_path`)

```rust
pub(crate) struct RelationHop<'a> {
    /// Prefix of the query path up to and including the relation field (plus any immediately
    /// trailing `Each` / `Index` steps, e.g. `places[*]` or `places[0]`).
    pub(crate) hop_path: Path,
    /// Remaining non-empty suffix evaluated on the target collection(s) (e.g. `name`).
    pub(crate) tail_path: Path,
    /// Index into `source.indexes` if a covering `FieldIndex` matches this hop's key path
    /// (covering all `source.segments.len()` segments).
    pub(crate) field_index: Option<usize>,
    /// True if `hop_path` contains any `PathStep::Index(_)`.
    pub(crate) has_positional_index: bool,
    /// True if local nested objects may exist at `hop_path` on `source`.
    pub(crate) has_local_objects: bool,
    /// Observed target collection names from `source.relations()`.
    pub(crate) target_names: &'a [String],
    /// Loaded target `CollectionId`s resolved via `index.collection_id(name)`.
    pub(crate) loaded_targets: Vec<CollectionId>,
}
```

**Exact splitting algorithm** given `path: &Path`, `source: &FileCollection<L>`, `index: &FileIndex<L>`:
1. If `path.0.len() < 2`, return `None` (no strict prefix + non-empty tail possible).
2. Helper `key_steps(steps: &[PathStep]) -> impl Iterator<Item = &str>`: filters to `PathStep::Key(k)` only.
3. Walk candidate split indices `split_at` in `1..path.0.len()` in **ascending order** (shortest relation prefix first!):
   - Skip `split_at` if `matches!(path.0[split_at], PathStep::Each | PathStep::Index(_))` — trailing array steps immediately after a key belong to the hop, NOT to the tail!
   - Wait: also skip if `!matches!(path.0[split_at - 1], PathStep::Key(_) | PathStep::Each | PathStep::Index(_))` (always true, since `PathStep` has only those 3 variants).
   - Compare `key_steps(&path.0[..split_at])` against `key_steps(&rel_path.0)` for each `(rel_path, target_names)` in `source.relations()`.
   - On first match:
     - `hop_path = Path(path.0[..split_at].to_vec())`
     - `tail_path = Path(path.0[split_at..].to_vec())`
     - Assert `!hop_path.0.is_empty() && !tail_path.0.is_empty()`.
     - Look up `field_index`: find an index `idx` in `source.indexes` where:
       - `matches!(&i.info.target, IndexTarget::Field(p) if i.info.covered_segments as usize == source.segments.len() && paths_match_for_relation_index(p, &hop_path))`
       - **CRITICAL `paths_match_for_relation_index(indexed_path, hop_path)` rule:**
         - `Settings.fields` might index `places` (direct + terminal array), `places[*]`, `agents.agent`, or `agents[*].agent`.
         - An indexed field `indexed_path` covers `hop_path` for relation posting lookup iff `key_steps(&indexed_path.0)` equals `key_steps(&hop_path.0)` AND `indexed_path.0` contains NO `PathStep::Index(_)` (a positional index like `places[0]` in `Settings.fields` only covers index 0, whereas `places` or `places[*]` covers all elements!). If `indexed_path` has `PathStep::Index(i)`, it covers `hop_path` only when `indexed_path == hop_path`.
     - `has_positional_index = hop_path.0.iter().any(|s| matches!(s, PathStep::Index(_)))`.
     - `has_local_objects`:
       - If `let Some(idx) = field_index`: `source.indexes[idx].field_index().unwrap().has_non_empty_object()`.
       - Else (unindexed via `seen_relations`):
         - If `source.settings().auto_fts && source.catalog.seen_paths.len() < crate::storage::paths::SEEN_PATHS_MAX`:
           check whether ANY `seen` in `source.catalog.seen_paths.iter()` has `key_steps(&seen.0)` strictly starting with `key_steps(&hop_path.0)` (i.e. more key steps with the same prefix). If none -> `false`; if any -> `true`.
         - Else (auto_fts disabled or `seen_paths` hit cap): conservatively `true`.
     - `loaded_targets`: `target_names.iter().filter_map(|name| index.collection_id(name)).collect()`.
     - Return `Some(RelationHop { ... })`.
4. If no prefix matches, return `None`.

**Exact cycle/depth check:**
- Pass `depth: usize` (starts at `0` on the outermost query).
- Before descending into a hop, check:
  ```rust
  if depth >= RELATION_HOP_MAX {
      return Err(Error::InvalidPredicate(
          "relation path exceeds maximum hop depth",
      ));
  }
  ```
- Pass `depth + 1` into recursive calls on target collections.
- **IMPORTANT:** Run this depth validation in `explain_by_id` too, so `FileIndex::explain` detects cycles identically to `execute`!

### 4.3 Classifying Compiled Query Leaves

Given `bindings: &plan::Bindings<'_>` and `query: &Query<'_>`:
For each leaf `(leaf_idx, bound_term)` in `bindings.terms.iter().enumerate()`:

1. `BoundTerm::Fts(_) | BoundTerm::Regex(_)` -> `LeafKind::Local`.
2. `BoundTerm::Predicate(p)`:
   - Check left path: if `p.left_meta.is_none()`, call `split_relation_path(p.path, source, index)`.
   - Check right operand:
     - If `p.literal().is_some()`:
       - If left split returned `Some(hop)` -> `LeafKind::RelationLiteral(hop)`.
       - Else -> `LeafKind::Local`.
     - If `p` has `Operand::Field(right_target)` (add `pub(crate) fn right_data_path(&self) -> Option<&Path>` on `Predicate` in `crates/core/src/query/predicate.rs`!):
       - Check right split if `p.right_meta.is_none()`: `split_relation_path(right_path, source, index)`.
       - If EITHER left OR right split is `Some(_)` -> `LeafKind::RelationFieldCmp { left_has_rel, right_has_rel }`.
       - Else -> `LeafKind::Local`.

Also classify `query.sort`:
- First run existing `sort::validate(&query.sort)?` (which rejects `PathStep::Each` with `Error::WildcardSort` and compiles ICU4X collations).
- Check `has_relation_sort`: true if ANY `s` in `&query.sort` has `s.path.data().is_some_and(|p| split_relation_path(p, source, index).is_some())`.
- Also validate hop depth (`<= RELATION_HOP_MAX`) recursively on every relation sort path and every relation `Operand::Field` path upfront!

**Fast Exit Check:**
- If ALL leaves are `LeafKind::Local` AND `!has_relation_sort`:
  - Return immediately and call `source`'s normal `FileCollection` methods (`execute_sections`, `explain`, `facets_cancellable`) with ZERO overhead!

### 4.4 Exact Single-Valued Conjunction Pushdown

Run ONLY when the query's `plan.program` is a pure top-level positive conjunction:
`let positive_conjunction = bindings.program.iter().all(|i| matches!(i, Instruction::Leaf(_)));`

If `positive_conjunction`:
- Group leaf indices by `(field_index: usize)` where ALL of the following hold for the leaf:
  1. Leaf is `LeafKind::RelationLiteral(hop)`
  2. `let Some(idx) = hop.field_index`
  3. `!hop.has_positional_index && !hop.has_local_objects`
  4. `!source.indexes[idx].field_index().unwrap().is_multivalued()`
  5. Leaf predicate is NOT negative-presence (`!(matches!(p.modifier, Some(Modifier::Exists | Modifier::Null)) && !want_found(p))`)
- For any group with `leaf_indices.len() >= 2`:
  - Check whether every loaded target `T` in `hop.loaded_targets` has unique live IDs OR handle duplicates per-target:
    - Specifically, for each `target_id: CollectionId` in `hop.loaded_targets`:
      - Build one compound `Query<'static>` whose `terms` are the tail terms of every leaf in the group, with `now_utc_ns: Some(pinned_now)`.
      - Run `select_live_ordinals_by_id(target_id, &compound_query, depth + 1, cancel).await?` -> matching live target ordinals -> `passing_ids`.
      - **Duplicate target ID check:** Check if any `id` in `passing_ids` has `> 1` live structured row in `target_col.catalog.rows_for_id(id)`. Also, if `target_col.catalog.has_duplicate_ids()` (or if any `rows_for_id(id).len() > 1` is encountered):
        - Wait: even simpler and 100% sound! If two distinct live rows in `T` share `@record.id = "x"`, row 1 might match `year >= 1800` and row 2 might match `title ~i "%x%"` — the compound query on `T` would miss `"x"`, whereas per-leaf evaluation would match `"x"`!
        - Check `target_col.catalog.has_duplicate_ids()` (a cheap helper or 1-line check: `rows.len()` vs `unique_ids.len()` in `Routes::by_id`! Let's check `catalog.rs`: `routes.read().unwrap().by_id.len() < catalog.physical_len()`!).
        - **OH! Look how exact and O(1) that check is:**
          Add `pub(crate) fn has_duplicate_ids(&self) -> bool` on `FileCatalog` checking `self.routes.read().unwrap().by_id.len() < self.physical_len()` (when `physical_len == by_id.len()`, EVERY ID in the catalog is 100% unique — O(1) check, zero iteration!).
        - If `!target_col.catalog.has_duplicate_ids()` -> run the pushed compound query on `T`!
        - If `target_col.catalog.has_duplicate_ids()` -> skip pushdown for that group and fall back to normal per-leaf evaluation!
  - Probe `source`'s `FieldIndex` at `idx` ONCE per loaded target with `passing_ids` -> union into `group_slots: Vec<Slots>` (one per segment).
  - Attach `Evidence::Exact(group_slots[seg])` to the first leaf in the group, and `Evidence::Exact(Slots::all(seg_count))` to the absorbed sibling leaves in the group!
  - Record each absorbed leaf's `AccessRoute` as `AccessRoute::RelationExact { index: idx }` and its evidence hop path as `Some(hop.hop_path.clone())`.

### 4.5 Exact Per-Leaf Target Evaluation (`eval_relation_leaf`)

For each non-absorbed `LeafKind::RelationLiteral(hop)` at `leaf_idx` with bound predicate `p` and original owned `Term<'static>` leaf:

1. **Construct tail `Term<'static>`:**
   - Replace `path: Target::Data(_)` with `Target::Data(hop.tail_path.clone())`, keeping `comparison`, `modifier`, `quantifier`, and `operand` (with temporal macros already resolved via `pinned_now`!).
2. **Determine whether negative presence (`:exists = false`, `:exists != true`, `:null = false`, `:null != true`):**
   - `let is_presence_negated = matches!((p.modifier, p.literal()), (Some(Modifier::Exists | Modifier::Null), Some(BoundValue::Bool(expected))) if (*expected != (p.comparison == Comparison::Eq)));`
   - When `is_presence_negated`:
     - Build the **positive** tail query (`tail:exists = true` or `tail:null = true`) and evaluate on each loaded target `T` -> `found_ids`.
     - If `!hop.has_local_objects && !hop.has_positional_index && hop.field_index.is_some()`:
       - Compute `found_slots` via `relation_rows` across all loaded targets.
       - For each segment `seg`: `exact_slots = Slots::all(seg_count) \ found_slots[seg]`!
       - Emit `Evidence::Exact(exact_slots)` (`AccessRoute::RelationExact { index }`) — **0 source file reads!**
     - Else:
       - Build `RelationTruthTable` storing `found_ids` in `passing`, with `negate_presence = true`.
       - Emit `Evidence::Scan` (`AccessRoute::RelationScan` or `RelationCandidates`).
       - Done for this leaf!
3. **Determine whether we need `failing_ids`:**
   - Let `single_valued_indexed = hop.field_index.is_some_and(|idx| !source.indexes[idx].field_index().unwrap().is_multivalued()) && !hop.has_positional_index && !hop.has_local_objects;`
   - Let `need_failing = p.quantifier == Quantifier::All && !matches!(p.modifier, Some(Modifier::Exists | Modifier::Null)) && (!single_valued_indexed || any_loaded_target_has_duplicate_ids);`
4. **Evaluate on each loaded target `T: CollectionId` in `hop.loaded_targets`:**
   - **If `!need_failing`:**
     - Run `select_live_ordinals_by_id(T, &tail_query, depth + 1, cancel).await?` -> `(seg_hits, target_io)`.
     - Extract sorted, deduplicated `passing_ids: Vec<Box<str>>` from all non-raw-fallback live ordinals in `seg_hits`.
     - `failing_ids = Vec::new()`.
   - **If `need_failing` (`Quantifier::All` on multi-valued / positional / mixed / duplicate-ID target):**
     - **Step 4a (`all_pass`):** Run `tail_query` with `Quantifier::All` on `T` -> `all_pass_hits` (live structured target slots where every selected occurrence passes and `>= 1` occurrence exists).
     - **Step 4b (`any_pass`):** Run `tail_query` with `Quantifier::Any` on `T` -> `any_pass_hits` (live structured target slots where `>= 1` occurrence passes).
       - `passing_ids` = distinct IDs from `any_pass_hits` (for single-valued duplicate-ID targets, we will disqualify any ID that is also in `failing_ids`).
     - **Step 4c (`non_empty` -> `failing_ids`):**
       - We need every live structured target slot on `T` that produces `>= 1` selected value for `tail_path` (excluding missing paths and empty arrays `[]`), and is NOT in `all_pass_hits`!
       - **Exact rule for `non_empty`:**
         - If `p.modifier == Some(Modifier::Length)` or `matches!(p.literal(), Some(BoundValue::Container(_)))`:
           - `predicate.rs` uses `Flatten::None`, so ANY present value at `tail_path` produces `>= 1` occurrence!
           - `non_empty_hits` = `select_live_ordinals_by_id(T, tail:exists = true)`.
         - Otherwise (ordinary scalar comparison or `:lower`, which uses `Flatten::Recursive`):
           - A record has `>= 1` scalar occurrence iff `tail:exists = true` AND `tail != []` (not an empty array; wait: what about nested empty arrays `[[]]`? Notice `tail:exists = true` with `FieldIndex` is 0-scan, and subtracting `ScalarKey::EmptyArray` covers `[]`; for total soundness on `[[]]`, any record with `tail:exists = true` that is NOT in `all_pass_hits` can be checked: if `T` has a covering `FieldIndex` on `tail` and `!field.has_terminal_array`, `tail:exists = true` is ALREADY exact because there are no arrays at all! If `tail` has arrays or is unindexed, run a single lightweight check `has_any_flattened_scalar(record, tail)` — or a tiny helper predicate `tail ?!= <impossible>`? WAIT — `BoundTerm::HasScalar(tail_path)` is a 10-line internal helper or even simpler: `non_empty` via `tail:exists = true` minus empty arrays when un-nested, and on scanned records check `select(row, tail, Flatten::Recursive)` has `count > 0`!).
           - **Concrete 10-line exact rule (zero ambiguity):**
             Add a tiny internal `has_non_empty_selection(target_col, tail_path, &all_pass_hits, depth, cancel)`:
             - First get `exists_hits = select_live_ordinals_by_id(T, tail:exists = true, depth + 1, cancel).await?`.
             - Subtract `all_pass_hits` from `exists_hits` -> `remaining_hits` (only target records where `tail` exists AND did NOT pass `All`!).
             - If `tail_path` has a covering `FieldIndex` on `T` with `!field.has_terminal_array`: EVERY slot in `remaining_hits` has `>= 1` scalar occurrence -> `failing_hits = remaining_hits` (**0 file reads on `T`!**).
             - Otherwise (arrays present at `tail_path` or unindexed `tail_path`): for `remaining_hits` (excluding `ScalarKey::EmptyArray` if indexed), verify `select(row, tail_path, Flatten::Recursive)` yields `count > 0` (if `count > 0`, it failed!).
       - Collect distinct IDs from `failing_hits` -> `failing_ids` (sorted, deduplicated).
5. **Map `TargetMatches` back to source `S` per-segment `Evidence`:**
   - **Case A: Indexed hop (`let Some(idx) = hop.field_index`) AND `!hop.has_local_objects` AND `!hop.has_positional_index`:**
     - Compute `pass_slots[seg]` by unioning `source.relation_slots_cancellable(&hop_indexed_path, target_name, &tm.passing_ids, cancel)` across all `tm` in `target_matches` (note: `source.relation_slots_cancellable` subtracts source tombstones; for `FileFilter` evidence, tombstones are subtracted again in `collect_segment_bounds` — both are idempotent!).
     - **Subcase A1 — Single-valued (`!field.is_multivalued()`):**
       - If any target had duplicate IDs, remove any ID in `tm.failing_ids` from `tm.passing_ids` before probing!
       - Emit `Evidence::Exact(pass_slots[seg])`, `AccessRoute::RelationExact { index: idx }`. **ZERO source file reads!**
     - **Subcase A2 — Multi-valued with `Quantifier::Any` or `:exists = true` or `:null = true`:**
       - Emit `Evidence::Exact(pass_slots[seg])`, `AccessRoute::RelationExact { index: idx }`. **ZERO source file reads!**
     - **Subcase A3 — Multi-valued with `Quantifier::All`:**
       - Total failing IDs across targets: `total_failing = target_matches.iter().map(|tm| tm.failing_ids.len()).sum::<usize>()`.
       - If `total_failing <= REVERSE_DISQUALIFY_CAP`:
         - Compute `fail_slots[seg]` via `relation_slots_cancellable(..., &tm.failing_ids, cancel)` across all targets and do `pass_slots[seg].subtract(&fail_slots[seg])`!
         - Emit `Evidence::Exact(pass_slots[seg])`, `AccessRoute::RelationExact { index: idx }`. **ZERO source file reads!**
       - Else:
         - Emit `Evidence::Candidates(pass_slots[seg])`, `AccessRoute::RelationCandidates { index: idx }`, and attach `RelationTruthTable` (with `allow_local_objects = false`).
   - **Case B: Indexed hop (`let Some(idx) = hop.field_index`) WITH `hop.has_positional_index` AND `!hop.has_local_objects`:**
     - Compute `pass_slots[seg]` (necessary upper bound: any record matching `places[0].name` must contain a passing target somewhere in `places`!).
     - If all `pass_slots` are empty -> emit `Evidence::Exact(empty)` (`RelationExact { index: idx }`).
     - Else emit `Evidence::Candidates(pass_slots[seg])`, `AccessRoute::RelationCandidates { index: idx }`, and attach `RelationTruthTable` (`allow_local_objects = false`).
   - **Case C: Unindexed hop (`hop.field_index.is_none()`) OR `hop.has_local_objects == true`:**
     - If `!hop.has_local_objects` AND every `tm.passing_ids.is_empty()` (0 matching targets across all loaded collections):
       - Emit `Evidence::Exact(Slots::default())` (`AccessRoute::RelationScan`). **ZERO source file reads!**
     - Else:
       - Emit `Evidence::Scan` (`AccessRoute::RelationScan`) and attach `RelationTruthTable` (with `allow_local_objects = hop.has_local_objects`).

### 4.6 Exact `RelationTruthTable::matches` Implementation

```rust
pub(crate) struct RelationTruthTable {
    hop_path: Path,
    tail_term: Term<'static>, // Only used when `allow_local_objects == true`
    now: i128,
    allow_local_objects: bool,
    quantifier: Quantifier,
    presence_mode: Option<(Modifier, bool)>, // Some((Exists|Null, want_found))
    targets: RelationTargets,
    passing: Vec<HashSet<Box<str>>>,
    failing: Vec<HashSet<Box<str>>>,
}
```

Exact `matches(&self, row: &dyn Record, scratch: &mut String) -> Result<bool, Error>`:
1. Initialize `let mut any_pass = false; let mut any_fail = false;`.
2. Bind local tail predicate lazily ONLY if `self.allow_local_objects` and an inline object is actually encountered (`BoundTerm::bind_with(&self.tail_term, self.now)?`).
3. Traverse `self.hop_path` on `row` using `predicate::select` with `Flatten::Recursive` (so implicit arrays, `PathStep::Each`, and `PathStep::Index` behave identically to `predicate.rs`! Note: for inline objects, stop recursion at `Event::Object` / `Event::Field` — i.e., flatten arrays along `hop_path`, NOT objects!):
   - Specifically, write a 25-line helper `visit_hop_targets(row, &hop_path.0, &mut |val| ...)`:
     - Walks `hop_path.0` step-by-step:
       - `PathStep::Key(k)` on `Event::Object`: descend into matching `Event::Field(name, child)` where `name == k`.
       - `PathStep::Key(_)` on `Event::Array`: **implicitly flatten array elements** (recursively call `visit_hop_targets(elem, remaining_steps, emit)`), matching `predicate.rs`!
       - `PathStep::Each` on `Event::Array`: descend into every `Event::Element(elem)` with `rest`.
       - `PathStep::Index(idx)` on `Event::Array`: descend ONLY into element `idx` with `rest`.
     - When `steps.is_empty()`:
       - On `Event::Array`: recursively flatten elements (terminal array of relations, e.g. `places: [p1, p2]`).
       - On `Event::Relation { collection, id }`:
         - If `let Some(t) = self.targets.lookup(collection)`:
           - `let t = t as usize;`
           - `any_pass |= self.passing[t].contains(id);`
           - `if !self.failing.is_empty() { any_fail |= self.failing[t].contains(id); }`
       - On `Event::Object` (if `self.allow_local_objects`):
         - Evaluate inline sub-record against `tail_term`:
           - If `self.presence_mode.is_some()`: check positive `tail:exists = true` / `tail:null = true` -> `any_pass |= found`.
           - Else if `self.quantifier == Quantifier::Any`: `any_pass |= tail_pred_any.matches(val, scratch)?`.
           - Else (`Quantifier::All`):
             - Check `tail_pred_any` and `tail_pred_all` (or walk occurrences directly on `val` with `tail_pred.matches`!):
               - If `val` has `>= 1` passing occurrence -> `any_pass = true`.
               - If `val` has `>= 1` failing occurrence -> `any_fail = true`.
       - On any other scalar (`Null`, `Bool`, `Number`, `Text`, `Id`, domain scalar): ignore (0 occurrences).
4. Return final boolean:
   - If `let Some((_, want_found)) = self.presence_mode`: `Ok(any_pass == want_found)`
   - Else if `self.quantifier == Quantifier::Any`: `Ok(any_pass)`
   - Else (`Quantifier::All`): `Ok(any_pass && !any_fail)`

---

## 5. Exact `TargetValueCache`, Cross-Relation `Operand::Field`, Relation `SORT BY`, and Evidence (Phases 2–3)

### 5.1 `crates/core/src/query/relation_cache.rs` — Bounded `TargetValueCache`

```rust
pub(crate) const TARGET_CACHE_BYTES_MAX: usize = 64 * 1024 * 1024;
const _: () = assert!(TARGET_CACHE_BYTES_MAX >= 1024 * 1024);

/// Query-scoped bounded cache of decoded target records keyed strictly by `(CollectionId, ordinal)`.
pub(crate) struct TargetValueCache<'a, L: IndexLoader> {
    index: &'a FileIndex<L>,
    entries: HashMap<(CollectionId, usize), Arc<Value>>,
    approx_bytes: usize,
    pub(crate) files_opened: u64,
    pub(crate) records_loaded: u64,
}
```

Exact methods:
- `pub(crate) async fn load_ordinal(&mut self, col_id: CollectionId, ordinal: usize, cancel: &CancelToken) -> Result<Option<Arc<Value>>, Error>`:
  1. `cancel.check()?;`
  2. If `let Some(val) = self.entries.get(&(col_id, ordinal))`: return `Ok(Some(val.clone()))`.
  3. `let col = self.index.collection_by_id(col_id).expect("valid CollectionId");`
  4. `let handle = col.catalog.sources.handle(ordinal);`
  5. If `col.catalog.tombstones.is_deleted(handle) || col.catalog.is_raw_fallback(handle)`: return `Ok(None)`.
  6. `let value = Arc::new(col.load_value(handle).await?);`
  7. `self.records_loaded += 1; self.files_opened += 1;`
  8. Estimate `est = approx_value_bytes(&value) + 64;` (recursive sum of `String`/`Vec`/`BTreeMap` heap sizes, bounded by `DEPTH_MAX`).
  9. If `self.approx_bytes.saturating_add(est) <= TARGET_CACHE_BYTES_MAX`:
     - `self.entries.insert((col_id, ordinal), value.clone());`
     - `self.approx_bytes += est;`
  10. Return `Ok(Some(value))`.
- `pub(crate) async fn load_all_for_id(&mut self, col_id: CollectionId, id: &str, cancel: &CancelToken) -> Result<Vec<Arc<Value>>, Error>`:
  - Fetches `ordinals = col.catalog.rows_for_id(id)` (all live ordinals), loads each non-raw-fallback ordinal via `load_ordinal`, returns `Vec<Arc<Value>>`.
- `pub(crate) async fn load_first_for_id(&mut self, col_id: CollectionId, id: &str, cancel: &CancelToken) -> Result<Option<Arc<Value>>, Error>`:
  - Fetches `ordinals = col.catalog.rows_for_id(id)`, finds the first non-raw-fallback ordinal (in input order), calls `load_ordinal`, returns `Option<Arc<Value>>`.

### 5.2 Exact Async Evaluation for Cross-Relation `Operand::Field` (`entry.year = year`)

When `has_relation_field_cmp == true`:
1. Build `FileFilter` with every `LeafKind::RelationFieldCmp` leaf given `Evidence::Scan` (all other leaves — local indexed, relation literal indexed, metadata, `@record.id` — produce their full exact/candidate `Evidence`!).
2. Run `source.collect_segment_bounds(&filter)?` -> `(mut hits, pending)`:
   - `hits` contains ordinals **already proven TRUE** by `Expr::bounds` (e.g. `type = "Gedicht" || entry.year = year` where `type = "Gedicht"` matched!).
   - `pending` contains ONLY the pruned candidates whose truth depends on residual / `RelationFieldCmp` leaves!
3. For each ordinal in `pending` (skipping raw-fallback records — wait: handle raw-fallback separately via `has_raw` just like `select_sections`!):
   - `cancel.check_stride(i)?;`
   - Load source record value asynchronously (`let val = source.load_value(handle).await?`, counting I/O in `summary.candidates_scanned` and `summary.scan_files_opened`!).
   - Evaluate `filter.expr` asynchronously over leaves:
     - If `filter.evidence[seg][leaf].truth(slot)` is `Some(b)` -> `b`.
     - Else if leaf is `RelationTruthTable` -> `table.matches(&val, &mut scratch)?`.
     - Else if leaf is `RelationFieldCmp` -> `eval_relation_field_cmp(source_id, &val, &hit, &metadata, pred, &mut cache, cancel, &mut scratch).await?`.
     - Else (local/metadata/FTS/regex leaf) -> evaluate via `bindings[leaf]` / `metadata.matches` / `finders[leaf]`.
   - If `true`, insert `handle.slot` into `hits[handle.segment].slots`!
4. **Exact `eval_relation_field_cmp`:**
   - Extract `left_vals: Vec<Value>` (either metadata value if `left_meta.is_some()`, or `extract_relation_values(source_id, &val, pred.path, flatten, &mut cache, 0, cancel).await?`).
   - Extract `right_vals: Vec<Value>` (either metadata value if `right_meta.is_some()`, or `extract_relation_values(source_id, &val, right_path, flatten, &mut cache, 0, cancel).await?`).
   - If `left_vals.is_empty() || right_vals.is_empty()`: return `Ok(false)`.
   - Compare all `(l, r)` pairs via `literal::compare_values` / `predicate::compare_literal_values` under `pred.comparison` and `pred.quantifier` (`All` requires every pair to match; `Any` requires any pair to match), matching `predicate.rs::compare_paths`!
   - **Helper `extract_relation_values`:** recursively walks `path` on `(col_id, &Value)`, flattening arrays, crossing `Value::Relation { collection, id }` via `index.collection_id(&collection)` + `cache.load_all_for_id(target_id, &id, cancel).await?` (incrementing `depth + 1`, checking `depth < RELATION_HOP_MAX`), and also traversing inline `Value::Object` when present!

### 5.3 Exact Async Evaluation for Cached Computed Relation `SORT BY`

When `has_relation_sort == true`:
1. Run selection on `source` with `ScanSort::None` (do NOT sort inside `scan_files`), producing all surviving live structured `hits: Vec<SegmentHits>` (plus `raw_page` sorted by metadata-only keys as usual).
2. Compute `total = hits.iter().map(|h| h.slots.len()).sum()`, `start = query.offset.min(total) as usize`, `count = query.limit.unwrap_or(total).min(total - start as u64) as usize`.
3. If `count == 0`: return empty `page` immediately (**0 sort reads!**).
4. Collect surviving physical ordinals `ordinals: Vec<usize>` via `execute::input_order(&hits)`.
5. For each `(i, &physical)` in `ordinals.iter().enumerate()`:
   - `cancel.check_stride(i)?;`
   - `let hit = source.catalog.hit(physical);`
   - Decode source record `val` once per surviving ordinal (only if any sort key is `Target::Data(_)` — always true here since `has_relation_sort == true`).
   - Build `keys: Box<[Option<ScalarKey>]>` for every `sort` in `&query.sort`:
     - `Target::Metadata(f)` -> `metadata.key(f, &hit)?`
     - `Target::Data(p)` -> `resolve_sort_scalar_key(source_id, &val, p, hit.ordinal, &mut cache, 0, cancel).await?`
       - **Exact `resolve_sort_scalar_key`:**
         - Walks `p.0` on `current_val` using `Path::visit` semantics:
           - `PathStep::Key(k)` on `Value::Object(map)` -> `map.get(k)` (if `None`, return `Ok(None)`).
           - `PathStep::Key(_)` on `Value::Array(_)` -> return `Ok(None)` (matches local `Path::visit` implicit-array stop!).
           - `PathStep::Index(idx)` on `Value::Array(arr)` -> `arr.get(idx as usize)` (if `None`, return `Ok(None)`).
           - `PathStep::Each` -> unreachable (`sort::validate` already rejected `PathStep::Each` with `Error::WildcardSort`).
           - **Crossing a relation:** Whenever the current value is `Value::Relation { collection, id }` AND there are remaining steps `&p.0[step_idx..]`:
             - Check `if depth >= RELATION_HOP_MAX { return Err(Error::InvalidPredicate("relation path exceeds maximum hop depth")); }`.
             - Look up `let Some(target_col) = index.collection_id(collection) else { return Ok(None); };`.
             - `let Some(target_val) = cache.load_first_for_id(target_col, id, cancel).await? else { return Ok(None); };`.
             - Recurse: `resolve_sort_scalar_key(target_col, &target_val, &remaining_path, source_ordinal, cache, depth + 1, cancel).await`.
           - When all steps are consumed:
             - Convert leaf `Value` via `ScalarKey::sort_key(leaf)?`.
             - If `scalar.is_container()` -> return `Err(Error::ContainerSortKey { ordinal: source_ordinal })`.
             - Return `Ok(Some(scalar))`.
   - Push `(keys, hit.ordinal, physical)` into `ranks`.
6. Sort `ranks` using existing `scan::compare_key_slices(&a.0, &b.0, compiled).then(a.1.cmp(&b.1))` (with `cancel.check()`), and take `&ranks[start..start + count]` -> `page: Vec<usize>`.
7. Deliver `page` via existing `source.deliver_page(...)`!
8. Also expose `FileIndex::extract_field(&self, collection: &str, record: &dyn Record, path: &Path) -> Result<Option<Value>, Error>` using the exact same `Path::visit` + relation-hop logic (with a local `TargetValueCache`) for `crates/cli/src/runner.rs` multi-collection sorted page merges!

### 5.4 Exact `MatchEvidence` Integration (`crates/core/src/query/evidence.rs`)

Add an optional relation overlay to `PreparedEvidence::file`:
```rust
#[cfg(feature = "file-ingestion")]
pub(super) struct RelationEvidenceContext<'a> {
    /// Per leaf index: `Some(source_hop_path)` for relation leaves, `None` for normal leaves.
    pub(super) hops: &'a [Option<Path>],
    /// Per leaf index: precomputed boolean truth for this delivered hit.
    pub(super) truth: &'a [bool],
}
```
- Update `Row<'a>` in `evidence.rs` to hold `#[cfg(feature = "file-ingestion")] relation: Option<RelationEvidenceContext<'a>>`.
- In `Collector::leaf(&mut self, leaf, row, index, collect)`:
  - At the very start of `Collector::leaf`, check:
    ```rust
    #[cfg(feature = "file-ingestion")]
    if let Some(rel) = &row.relation
        && let Some(hop_path) = &rel.hops[index]
    {
        let matched = rel.truth[index];
        if matched && collect {
            self.push_match(FieldMatch {
                target: Target::Data(hop_path.clone()),
                term_index: index,
                kind: MatchKind::Predicate,
                value: None,
                value_start: 0,
                spans: Vec::new(),
            });
        }
        return Ok(matched);
    }
    ```
- Where does `truth: Vec<bool>` come from for each delivered hit `(segment, slot)`?
  - In `FileIndex::execute_with_raw_cancellable`, for each delivered hit in `page` (only e.g. 25 rows!):
    - For each relation leaf `i`:
      - If `filter.evidence[seg][i].truth(slot)` is `Some(b)` -> `b`.
      - Else if `filter.relation_tables[i]` is `Some(table)` -> `table.matches(delivered_row, &mut scratch)?`.
      - Else (`RelationFieldCmp`) -> use the boolean already recorded during async verification of `pending` (stored in a small `HashMap<usize, Vec<bool>>` for surviving `pending` ordinals — zero extra target reads!).
- Also update `PreparedEvidence::catalog_only(&self)`: when `relation_hops` has any `Some(_)` that needs `RelationTruthTable`, `internal` delivery requests `Record` only if needed; when all relation leaves are `Exact`, `truth` is known purely from `filter.evidence[seg][i].truth(slot)` (**0 extra source reads even with `--evidence` when no FTS/local body term is present**!).

---

## 6. Exact `FileFilter` & `FileCollection` Seam Changes

### 6.1 `crates/core/src/query/file_filter.rs`

1. Add a crate-internal struct holding precomputed relation data for one `FileFilter`:
   ```rust
   pub(crate) struct ResolvedRelations {
       /// Per leaf index: `Some(per_segment_evidence)` overrides local index/scan evidence.
       pub(crate) evidence: Vec<Option<Vec<Evidence>>>,
       /// Per leaf index: `Some(table)` overrides local `BoundTerm::matches` during residual scan.
       pub(crate) tables: Vec<Option<Arc<super::relation::RelationTruthTable>>>,
   }
   ```
2. Add `relation_tables: Vec<Option<Arc<super::relation::RelationTruthTable>>>` field to `FileFilter`.
3. Add `FileFilter::new_with_relations(..., relations: Option<ResolvedRelations>, cancel)` (existing `FileFilter::new` calls `Self::new_with_relations(..., None, cancel)`):
   - In `segment_evidence(...)`: right at the start of the `for (i, term)` loop, check:
     ```rust
     if let Some(rel_ev) = relations.as_ref().and_then(|r| r.evidence[i].as_ref()) {
         let proof = rel_ev[segment].clone();
         if positive_conjunction && matches!(&proof, Evidence::Exact(s) if s.is_empty()) {
             break;
         }
         terms.push(proof);
         continue;
     }
     ```
   - In `ScanQuery::matches(&self, i: usize, row: &dyn Record, scratch: &mut String)`:
     ```rust
     if let Some(table) = self.filter.relation_tables.get(i).and_then(Option::as_ref) {
         return table.matches(row, scratch);
     }
     ```
   - Make `Evidence` `#[derive(Clone)]` (it wraps `Slots` which is already `Clone`).
   - Expose `pub(super) fn expr_matches(...)` helper on `FileFilter` so `relation.rs`'s async `RelationFieldCmp` phase reuses the exact same `self.expr` Boolean tree!

### 6.2 `crates/core/src/query/files.rs`

Expose these crate-internal helpers on `FileCollection<L>` (reused by `query/relation.rs` with zero code duplication):
1. `pub(crate) async fn select_live_ordinals_with_relations(...) -> Result<(Vec<SegmentHits>, ScanOutput), Error>`:
   - Plans + runs `collect_segment_bounds` + `scan_files(..., ScanSort::None, RetainStrategy::None)` + subtracts raw-fallback slots, returning live structured `Vec<SegmentHits>` and `ScanOutput` (so target subqueries never allocate payloads, sort keys, or `OwnedHit`s!).
2. `pub(crate) async fn execute_sections_with_relations(...)` and `pub(crate) async fn scoped_facets_with_relations(...)`:
   - Existing `execute_sections` and `scoped_facets` simply pass `relations = None` and `relation_sort = false`!

---

## 7. Exact CLI & TUI Changes (Phase 4)

### 7.1 `crates/cli/src/runner.rs`

1. Add `pub(crate) async fn execute_on_index_with_options(index: &JsonIndex, selected_names: &[&str], query: &Query<'static>, delivery: FileDelivery, evidence: SectionEvidence, cancel: &CancelToken) -> Result<ExecutedQuery, RunError>`:
   - Single selected collection (`selected_names.len() == 1`): calls `index.explain(name, query)` and `index.execute_with_raw_cancellable(name, ...)`.
   - Multiple selected collections: calls `index.explain(name, query)` and `index.execute_with_raw_cancellable(name, ...)` for each `name` in `selected_names`.
   - In `execute_multi_sorted` (`Candidates::collect`): when extracting sort keys for cross-collection merging, use `index.extract_field(name, row, p).await` for data paths (or fast local `extract_field(row, p)` when `index.collection(name).relations()` has no matching prefix for `p`, zero async overhead for non-relation sorts!).
2. Update `Workspace::execute_sections` (`crates/cli/src/runner.rs:495`):
   - Call `execute_on_index_with_options(&self.index, &names, query, delivery, evidence, cancel).await` directly!
3. Keep existing `pub async fn execute_on_collections*` functions working without breaking any existing tests:
   - Construct a lightweight `JsonIndex` from `&[(&str, &FileCollection<JsonLoader>)]` (O(1) `Arc` clones per collection) and delegate to `execute_on_index_with_options`!
4. Update `collection_facets` (used by CLI `--facets` and TUI value autocomplete) to also accept `&JsonIndex` + selected names when a filter query is present, calling `index.facets_cancellable(name, req, cancel).await`.

### 7.2 `crates/cli/src/tui/app.rs`

1. Add helper on `App`:
   ```rust
   fn workspace_index_and_scope(&self) -> (JsonIndex, Vec<String>) {
       let mut index = JsonIndex::new();
       for slot in &self.slots {
           if let Some(col) = &slot.collection {
               index.insert_collection(slot.spec.name.clone(), col.clone());
           }
       }
       let selected = match self.scope {
           Scope::All => self
               .slots
               .iter()
               .filter(|s| s.collection.is_some())
               .map(|s| s.spec.name.clone())
               .collect(),
           Scope::Single(idx) => self
               .slots
               .get(idx)
               .filter(|s| s.collection.is_some())
               .map(|s| vec![s.spec.name.clone()])
               .unwrap_or_default(),
       };
       (index, selected)
   }
   ```
2. In `start_query` (around line 1100): use `let (index, selected) = self.workspace_index_and_scope();` and call `crate::runner::execute_on_index_with_options(&index, &name_refs, ...)`.
3. In `complete_filter` (around line 1185): pass `&index` and `&selected` into `self.autocomplete.update(&self.filter, explicit, &index, &selected)`.

### 7.3 `crates/cli/src/tui/autocomplete.rs`

Update `AutocompleteState::update(&mut self, input: &Input, explicit: bool, index: &JsonIndex, selected: &[String])`:

1. **Field completion (`CompletionKind::Field`):**
   - Collect local `known_fields()` from each `selected` collection (same as today).
   - **Relation hop expansion:** When `ctx.prefix` contains `.` (or when completing a prefix matching `<rel_path>.`):
     - For each `selected` collection `col`, iterate `(rel_path, target_names)` in `col.relations()` (covers both indexed and unindexed `seen_relations`!).
     - Format `rel_prefix = format_field_path(rel_path)` (e.g. `"entry"`, `"agents.agent"`).
     - If `ctx.prefix` (case-folded) starts with `format!("{rel_prefix}.")` (or `rel_prefix` starts with `ctx.prefix` when `ctx.prefix` already ends with `.`):
       - For each `target_name` in `target_names`, if `let Some(target_col) = index.collection(target_name)`:
         - For each `f` in `target_col.known_fields()`:
           - `candidate = format!("{rel_prefix}.{}", format_field_path(&f.path))`
           - If `candidate` (case-folded) starts with `prefix`: add with hint `format!("[rel->{target_name}]")` (or `"[idx rel->entries]"` if both hop and target field are indexed).
         - **Second hop support:** If `ctx.prefix` has a further `.` matching `<rel_prefix>.<rel2>.`, expand one more hop (capped at 2 hops in autocomplete to stay instant and uncluttered!).
   - Also keep top-level relation fields visible with a subtle hint `[rel->entries]` (or `[idx rel->entries]`) so users immediately see which fields can be dotted into!
2. **Value completion (`CompletionKind::Value(path)`):**
   - For each `selected` collection `col`:
     - Follow known relation prefix hops in `path` against `index` (up to `RELATION_HOP_MAX`):
       - E.g. `path = entry.preferred_title` on `contents` -> resolves hop `entry` to `entries` with tail `preferred_title`!
     - Collect all `(resolved_col, resolved_tail_path)` pairs where `resolved_col` has an index on `resolved_tail_path`, and run `collection_facets` with `FacetRequest::new(resolved_tail_path)`!
     - If `path` has no relation prefix, keep existing behavior unchanged.

---

## 8. Exhaustive Test & Oracle Specification (Phase 5)

### 8.1 Independent Brute-Force Reference Oracle (`crates/core/src/query/relation.test.rs`)

Write a completely independent ~120-line brute-force oracle in `relation.test.rs` that:
1. Decodes EVERY live non-raw-fallback record in EVERY collection of a `FileIndex` into raw `Value`s.
2. Evaluates any filter `Term` and `Sort` directly on decoded `Value`s by expanding `Value::Relation { collection, id }` recursively against the target collection's decoded `Value`s (supporting `All`/`Any`, `And`/`Or`/`Not`, `:exists`, `:null`, `:length`, `:lower`, `Operand::Field`, mixed inline objects, plain scalars, arrays, positional `[0]`, duplicate target IDs, unloaded collections, and `SORT BY`).
3. Asserts **100% identical hit IDs, totals, and sort order** between `FileIndex::execute*` and the brute-force oracle across ALL of the following test scenarios:

### 8.2 Mandatory Test Matrix

1. **Single-hop indexed & unindexed parity:**
   - `entry.title = "Faust"`, `entry.year >= 1800 && entry.year <= 1810`, `entry.title ~i "%früh%"`, `entry.title != "Other"`.
   - Test with BOTH `FieldBackend::Flat` and `FieldBackend::BTree`, AND with source relation field IN `Settings.fields` vs NOT in `Settings.fields` (unindexed `seen_relations`).
   - Assert **`candidates_scanned == 0`** (0 source file reads!) when both source hop and target field are indexed!
2. **Single-valued conjunction pushdown:**
   - `entry.year >= 1800 && entry.title ~i "%faust%"` on single-valued indexed `entry`.
   - Verify exact results AND verify multi-valued `places.name ?= "Berlin" && places.name ?= "Weimar"` is **NOT** erroneously pushed together (record linking to BOTH Berlin and Weimar MUST match!).
3. **Quantifier `All` vs `Any` on multi-valued relations:**
   - Record with `places: [Berlin, Weimar]`:
     - `places.name ?= "Berlin"` -> TRUE (`RelationExact`, 0 source reads!)
     - `places.name = "Berlin"` -> FALSE (Weimar fails `All`!)
     - `places.name = "Berlin"` on record with `places: [Berlin, Berlin]` or `places: [Berlin, NoNamePlace]` -> TRUE!
   - Cross-type failure under `All`: target with `{ year: "unknown" }` alongside `{ year: 1805 }` on `entries.year >= 1800` -> FALSE (must NOT be fooled by `"unknown" < 1800 == false`!).
   - Empty array `places: []` -> FALSE for both `All` and `Any`.
   - Exercise both `failing_ids.len() <= REVERSE_DISQUALIFY_CAP` (0 source reads) and `Candidates` verification fallback.
4. **Nested local object + positional index hops:**
   - `agents.agent.name ?= "Goethe"`, `agents[*].agent.name ?= "Goethe"`, `places[0].name = "Berlin"`, `places[1].name = "Weimar"`.
5. **Multi-hop chains & cycle guard:**
   - 2-hop (`content -> entry -> series.title`) and 3-hop (`a -> b -> c -> d.val`) chains, indexed and unindexed.
   - Cyclic schema (`a.next -> b`, `b.next -> a`): query within `RELATION_HOP_MAX` succeeds; query exceeding `RELATION_HOP_MAX` returns `Err(Error::InvalidPredicate(_))` without stack overflow.
6. **Modifiers & Boolean negation:**
   - `entry.title:exists = true`, `entry.title:exists = false` (must include missing `entry`, `null` `entry`, dangling `entry`, unloaded target, AND target missing `title`!), `entry.title:null = true`, `entry.title:null = false`, `entry.tags:length >= 2`, `entry.title:lower = "faust"`.
   - `!(entry.year >= 1800)`, `!(entry.year >= 1800) || places.name ?= "Berlin"`.
   - Assert 0 source file reads for indexed `:exists = true`, `:exists = false`, `:null = true`, `:null = false`.
7. **Polymorphic targets, unloaded targets, dangling IDs, tombstones, raw fallbacks, duplicate target IDs:**
   - Field `author` pointing to both `"agents"` and `"orgs"`, where both collections have a record with `@record.id = "42"` (different names) -> no cross-collection ID collision!
   - Target collection `"orgs"` removed / not loaded -> treated as dangling (0 hits for `orgs`, `"agents"` still matches, no error!).
   - Target record deleted via `delete_by_id` / `remove_file` -> source record referencing it no longer matches!
   - Target record is a malformed raw-fallback record -> never matches structured relation queries!
   - Target collection has two live records with the same `@record.id = "dup"` (one with `year: 1800`, one with `year: 1900`):
     - `entry.year ?= 1800` -> TRUE; `entry.year = 1800` -> FALSE (second row fails `All`); `SORT BY entry.year` uses first live row (`1800`) deterministically.
8. **Mixed fields (local object + relation + plain scalar on the same path):**
   - Record 1: `{ "entry": { "title": "Inline" } }`
   - Record 2: `{ "entry": Relation("entries", "e1") }` (where `e1.title == "Linked"`)
   - Record 3: `{ "entry": "plain-string" }`
   - `entry.title = "Inline"` matches Record 1; `entry.title = "Linked"` matches Record 2; `entry.title:exists = false` matches Record 3; `SORT BY entry.title ASC` orders Record 1 (`"Inline"`), Record 2 (`"Linked"`), Record 3 (`None` last)!
9. **Cross-relation `Operand::Field`:**
   - `entry.year = year`, `year = entry.year`, `entry.year = other_entry.year`, `entry.title = @record.id`, combined with indexed sibling terms (`type = "Gedicht" && entry.year = year`) and negation (`!(entry.year = year)`).
10. **`SORT BY` through relation fields:**
    - `SORT BY entry.year DESC`, `SORT BY entry.title ASC`, `SORT BY entry.series.title ASC`, `SORT BY places[0].name ASC`, `SORT BY entry.year DESC, title ASC` (compound), `SORT BY entry.title COLLATE de` (ICU4X collation).
    - Implicit array hop `SORT BY places.name` -> treated as missing (sorted last by ordinal).
    - `SORT BY places[*].name` -> `Err(Error::WildcardSort)`.
    - `SORT BY entry.tags` (where `tags` is an array on `entries`) -> `Err(Error::ContainerSortKey { .. })`.
11. **`MatchEvidence`, `explain`, `facets_cancellable`, and `CancelToken`:**
    - `execute_with_evidence` on `"Goethe" && entry.year >= 1800` emits BOTH FTS evidence for `"Goethe"` AND `FieldMatch { target: Target::Data(Path("entry")), kind: MatchKind::Predicate, .. }`.
    - `FileIndex::explain` returns `RelationExact`, `RelationCandidates`, `RelationScan`, and `SortRoute::Computed` accurately.
    - `FileIndex::facets_cancellable` scopes facets by a relation filter (e.g. facet on `type` where `entry.year >= 1800`).
    - Pre-cancelled `CancelToken` returns `Error::Cancelled` cleanly.
12. **Persistence & incremental refresh (`crates/loader-json/src/index.test.rs`):**
    - Save `JsonIndex`, reopen via `JsonIndex::open` (mmap), run indexed + unindexed relation filter & sort queries, refresh target collection with modified/added/deleted target files, re-run and verify updated hits!
13. **CLI & TUI tests (`crates/cli/`):**
    - CLI `--collection contents 'entry.preferred_title ~i "%früh%" SORT BY entry.year DESC'` and `All collections` merged sort & `--diagnostic` & `--evidence`.
    - TUI autocomplete test: typing `entry.` suggests `entry.preferred_title`, `entry.year`, etc.; typing `entry.preferred_title = "F` suggests matching values from `entries`!

---

## 9. Benchmarks & Verification Commands

### Mandatory Quality Gates (Run After Every Phase / Before Completion)

```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets --all-features
cargo test -p obj-core --no-default-features
cargo test --workspace --doc --all-features
```

### Release Benchmark Verification (`bench_musenalm_json`)

1. Add Musenalm relation query cases to `crates/loader-json/examples/bench_musenalm_json/` (using the existing Musenalm fixture if present on the host, with schema relation declarations such as `contents.entry -> entries`, `contents.agents.agent -> agents`, `entries.places -> places`, `entries.series -> series`):
   - Q_REL_1: `contents`: `entry.year >= 1800 && entry.year <= 1810` (indexed single-valued pushdown — verify **`candidates_scanned == 0`**!)
   - Q_REL_2: `contents`: `entry.preferred_title ~i "%musen%"` (indexed single-hop FTS-prefiltered target — verify 0 source reads!)
   - Q_REL_3: `contents`: `agents.agent.name ?= "Goethe"` or `entries`: `places.name ?= "Berlin"` (indexed multi-valued `Any` — verify 0 source reads!)
   - Q_REL_4: `contents`: `entry.places.name ?= "Berlin"` (indexed 2-hop chain — verify 0 source reads!)
   - Q_REL_5: `contents`: `entry.year >= 1800 SORT BY entry.year DESC LIMIT 25` (cached computed relation sort!)
   - Q_REL_6: Unindexed source relation parity case (verify exact hit count parity with Q_REL_1!).
2. Run 5 alternating release rounds comparing existing non-relation Musenalm query timings against the pre-task base commit (`fc7291b0dc` / `38a80fa00c`) to confirm **zero regression** on non-relation queries.
3. Record exact commands, environment, dataset, hit counts, I/O counters (`candidates_scanned`, `scan_files_opened`), and median timings in the completion report when moving this task to `docs/ai/done/relation-queries.md`.

---

## 10. Step-by-Step Execution Checklist for Implementing Agent

Follow these phases in order; do not skip validation between phases:

1. **Phase 1:** Implement `FlatFieldStore::{get_raw, contains_raw}`, `FieldIndex::{has_non_empty_object, relation_rows}`, `AccessRoute::{RelationExact, RelationCandidates, RelationScan}`, and `FileFilter` / `FileCollection` internal seams (`ResolvedRelations`, `select_live_ordinals_with_relations`). Run `cargo test --workspace --all-features` + `--no-default-features`. Commit & push.
2. **Phase 2:** Create `crates/core/src/query/relation.rs` (path splitting, `RELATION_HOP_MAX`, pushdown, `TargetMatches`, `RelationTruthTable`, `FileIndex::explain` & filter execution) and update `crates/core/src/query/evidence.rs`. Add core filter unit tests. Run full tests & clippy. Commit & push.
3. **Phase 3:** Create `crates/core/src/query/relation_cache.rs` (`TargetValueCache`, cached computed relation `SORT BY`, cross-relation `Operand::Field`, `FileIndex::extract_field`, `FileIndex::facets_cancellable`). Wire public `FileIndex` APIs cleanly by name. Run full tests & clippy. Commit & push.
4. **Phase 4:** Update `crates/cli/src/{runner.rs, output.rs, main.rs}` and `crates/cli/src/tui/{app.rs, autocomplete.rs}`. Add CLI & TUI autocomplete tests. Run full tests & clippy. Commit & push.
5. **Phase 5:** Add independent brute-force reference oracle + complete test matrix in `relation.test.rs`, persistence/refresh tests in `crates/loader-json/src/index.test.rs`, and Musenalm relation benchmark cases. Run all quality gates + release benchmarks, move task document to `docs/ai/done/relation-queries.md` with full Implementation Report, commit & push.

## Implementation report

Completed `relation-queries` on 2026-12-02 in
`/home/simon/source/obj-integration-id-and-relation-scalar-keys` on
`integration/id-and-relation-scalar-keys`. Implementation started at
`e78c9aa636` (specification revision). The performance baseline was `fc7291b0dc`.
All phases landed directly on the integration branch.

| Commit | Changes |
| --- | --- |
| `75765b625a` | Raw relation postings, cancellable planning and structured target selection |
| `263cad46bf` | Named workspace query entry points, reverse joins, Boolean filters, diagnostics and source-hop evidence |
| `d1d45c13ab` | Target value cache, relation ordering, field comparisons and scoped facets |
| `ce138d12cc` | CLI and TUI execution, merged ordering, diagnostics, evidence and completion |
| `0bcdc5c879` | Decoded-record oracle, mmap refresh coverage, Musenalm cases and refinements to candidate verification, evidence, sorting and the local execution path |

The oracle compares source IDs and order on indexed and unindexed relations with
both field backends. Other tests exercise cancellation, bounded traversal,
duplicate target IDs, mixed inline and linked records, ICU ordering, scoped
facets, evidence on a paged Boolean query, mmap reopen, and target refresh after
updates, additions and deletions.

### Quality gates

| Command | Outcome |
| --- | --- |
| `cargo fmt --check` | Passed |
| `cargo clippy --workspace --all-targets --all-features -- -D warnings` | Passed |
| `cargo test --workspace --all-targets --all-features` | 393 passed |
| `cargo test -p obj-core --no-default-features` | 167 unit tests and 2 doctests passed |
| `cargo test --workspace --doc --all-features` | 6 passed |

### Release measurements

Fedora Linux 7.3.3-200.fc44.x86_64, Intel Core i9-13900K (32 logical CPUs),
rustc 1.100.0. The repository Musenalm fixture contains 133,948 contents,
4,928 entries, 4,010 agents, 4,180 items, 8 pages, 210 places and 1,202 series.

Built both revisions with `cargo build --release -p obj-loader-json --example bench_musenalm_json`
(the base additionally used `--target-dir /tmp/obj-rel-base-target`). Ran
`target/release/examples/bench_musenalm_json` and
`/tmp/obj-rel-base-target/release/examples/bench_musenalm_json` once each
to warm the host, then five paired rounds, alternating which binary ran first.
The detached base worktree's data directory pointed to the feature fixture for
this comparison so both processes read the same files. The original directory
was restored afterward.

| 150-query pass (ms) | Round 1 | Round 2 | Round 3 | Round 4 | Round 5 | Median |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Base | 776.5 | 738.5 | 723.0 | 725.7 | 724.4 | 725.7 |
| Feature | 703.7 | 695.1 | 690.0 | 687.1 | 703.2 | 695.1 |

All 150 queries agreed on total hits, emitted counts, candidates scanned and
scan files opened in every measured round. The shared-fixture median was 4.2%
lower on the feature branch. Earlier runs with separate fixture copies varied
from roughly even to 2.4% slower on the feature branch.

Ran `target/release/examples/bench_musenalm_json --relations` five times.
Each case requested up to 25 locators. The counters below come from query
execution and exclude index construction.

| Case | Total hits | Candidates scanned | Scan files opened | Median ms |
| --- | ---: | ---: | ---: | ---: |
| Q_REL_1, indexed year range | 25,726 | 0 | 0 | 4.199 |
| Q_REL_2, title match | 24,962 | 0 | 0 | 2.173 |
| Q_REL_3, entries linked to Berlin | 514 | 0 | 0 | 0.038 |
| Q_REL_4, two hops to Berlin | 13,662 | 0 | 0 | 3.250 |
| Q_REL_5, computed year ordering | 95,153 | 0 | 96,921 | 1528.419 |
| Q_REL_6, unindexed year range | 25,726 | 133,948 | 133,948 | 85.481 |

The four indexed filter cases performed no scan-file opens. Computed sorting
reads source sort inputs and caches resolved targets. The unindexed range
checked every source candidate and returned the same 25,726 hits as the
indexed range.

### Planner and syntax details

The parser and AST are unchanged. Collation names use existing quoted syntax
(e.g. `COLLATE "de"`), and the temporal tests use `@today` and `@now - 30d`.
The planner conservatively verifies array shapes when an explicit wildcard
index cannot prove coverage for an implicit path that can also hold scalar
relations. This can add source reads. For large universal comparisons,
explain can advertise a candidate plan before execution knows the actual
number of disqualifying identities.

The detached benchmark worktree was removed after restoring the fixture and
verifying it was clean. The integration worktree is retained for merge review.

### Review fixes (`1dd3320363`)

Following code review of `ea9516871b`, commit `1dd3320363` fixed all identified
correctness, I/O accounting, performance, and style issues:

- **Honest I/O accounting:** Propagated nested target `candidates_scanned` and
  `files_opened` out of `target_hits`, `RelationPageContext::rank`,
  `compare_columns`, `facets_cancellable`, and CLI `FieldExtractor` merges.
- **Indexed universal selection (`FieldIndex::leaf_slots`):** Eliminated a full
  target collection scan on universal multivalued relation predicates when the
  target field is indexed (including terminal arrays with `[]` / `[[]]`).
- **Cross-relation `Operand::Field` correctness & pre-filtering:** Recursively
  flattened nested terminal arrays in `TargetValueCache::values`, implemented
  shared `[*]` wildcard scoping in `TargetValueCache::compare`, and pre-filtered
  `compare_columns` pending rows in parallel on cheaper local/relation terms
  before loading target records.
- **Parallel zero-DOM relation `SORT BY`:** Replaced serial full-record `Value`
  loading in `RelationPageContext::rank` with parallel file-grouped streaming
  extraction (`map_ordinals_parallel`), parallel unique first-hop target
  prefetch, and bounded top-k heap selection (`TOPK_HEAP_MAX = 4096`), cutting
  `Q_REL_5` median latency from `1,528.4 ms` to `113.0 ms` (13.5x faster).
- **Hot-path hygiene:** Resolved `Hop.targets: Vec<CollectionId>` once in
  `split`, pre-bound mixed inline-object fallback terms once per worker
  (`BoundLocal`), skipped redundant `segment_evidence` when `selected` is set,
  reused a single `FieldExtractor` cache across CLI multi-collection merges,
  completed `complete_evidence` on raw pages, and short-circuited empty
  single-target `resolve_literal` disqualification probes.
- **TUI autocomplete:** Normalized `[*]` / `[i]` and case-folding in
  `complete_fields` and `value_targets`, fixed 2nd-hop expansion through
  wildcard relations, and gated `[idx rel->...]` on indexed non-positional hops.
- **Tiger Style & tests:** Split >70-line functions (`evidence.rs::leaf`,
  `file_filter.rs::segment_evidence`, `runner.rs::Candidates::collect`), wrapped
  >100-column lines, and added regression tests in `relation.test.rs`,
  `runner.test.rs`, and `app.test.rs` (399 workspace tests passing, 167
  `--no-default-features` tests passing, 0 clippy warnings).

Updated 5-run release medians for `target/release/examples/bench_musenalm_json --relations`
(same host and fixture; `Q_REL_2` now reports its true FTS-narrowed `entries`
target verification count):

| Case | Total hits | Candidates scanned | Scan files opened | Median ms |
| --- | ---: | ---: | ---: | ---: |
| Q_REL_1, indexed year range | 25,726 | 0 | 0 | 3.102 |
| Q_REL_2, title match (`~i`) | 24,962 | 423 | 423 | 2.279 |
| Q_REL_3, entries linked to Berlin | 514 | 0 | 0 | 0.043 |
| Q_REL_4, two hops to Berlin | 13,662 | 0 | 0 | 3.319 |
| Q_REL_5, computed year ordering | 95,153 | 96,921 | 96,921 | 113.024 |
| Q_REL_6, unindexed year range | 25,726 | 133,948 | 133,948 | 77.100 |
