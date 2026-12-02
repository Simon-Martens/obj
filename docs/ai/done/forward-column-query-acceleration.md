# Task: Forward-Column Acceleration for Sorts, Relations & Scoped Facets

- **Task ID:** `forward-column-query-acceleration`
- **Depends On:** `forward-field-columns` (must be merged into `main` before starting this task!)
- **Target Integration Branch:** `integration/forward-column-query-acceleration`
- **Target Integration Worktree:** `../obj-integration-forward-column-query-acceleration`
- **Status:** Detailed implementation blueprint — pending `forward-field-columns` + explicit user authorization
- **Primary Crate:** `obj-core` (zero wire-format changes; zero public API breaking changes)

> **Instructions for the implementation agent:**
> - **Prerequisite check:** Before making any edits, confirm `FlatFieldStore::forward_keys` and `FlatFieldStore::forward_value` exist on `main`. If they do not, stop immediately and report the missing prerequisite.
> - Follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.
> - Work only in `../obj-integration-forward-column-query-acceleration` on branch `integration/forward-column-query-acceleration`. Never commit or push to `main`. Never write to `docs/human/`.
> - Follow every step below **in exact order**. Do not skip assertions, do not weaken error handling (`Error::ContainerSortKey`, `CancelToken`), and place all tests in dedicated `.test.rs` files.
> - Keep every function `<= 70` lines and every line `<= 100` columns. Add doc comments to every new struct/enum and comments explaining soundness invariants.

---

## 1. Goal & Expected Impact

With `forward-field-columns` in place, every `FlatFieldStore` supports `O(1)` `slot -> ScalarKey(s)` lookups without touching disk. This task wires those forward columns into the four query paths that currently open thousands of source JSON files (or scan thousands of dictionary keys) even when every required field is indexed:

1. **Zero-I/O compound sorts (`IndexedPrefix` / `MetadataPrefix`), collated/locale sorts (`SORT BY field COLLATE "..."`), and small-set indexed sorts (`total <= 256`)** in `crates/core/src/query/files.rs`.
2. **Zero-I/O relation `SORT BY` (e.g. `Q_REL_5`: `contents SORT BY entry.year`)** in `crates/core/src/query/relation_cache.rs` — cuts `Q_REL_5` from ~96,921 file opens / ~113 ms down to **0 file opens / ~2–5 ms**.
3. **Zero-I/O relation target extraction in `TargetValueCache::extract`** (speeds up `FieldExtractor` and `compare_columns` when target fields are indexed) in `crates/core/src/query/relation_cache.rs`.
4. **`O(hits)` scoped facets on selective queries (`mask.len() <= store.len() / 4`)** in `crates/core/src/query/facet.rs`.

---

## 2. Explicit Step-by-Step Implementation Plan

### Step 1: Add Forward Sort-Key Helpers on `FieldSegment`, `FieldIndex`, and `FileCollection`

1. **`crates/core/src/storage/field.rs`:**
   - Add a `pub(crate)` helper on `FieldSegment` to read raw `ScalarKey`s for a slot (`O(1)` on `Flat`, scan fallback on `BTree`):
     ```rust
     /// Append all indexed `ScalarKey`s for `slot` (ascending key order) into `out`.
     pub(crate) fn forward_keys(&self, slot: u32, out: &mut Vec<ScalarKey>) -> Result<(), Error> {
         assert!(slot < self.count);
         if let Store::Flat(store) = self.store.as_ref() {
             store.forward_keys(slot, out);
             return Ok(());
         }
         let element_slot = ELEMENT_BASE + slot;
         for entry in self.store.range((Unbounded, Unbounded))? {
             let entry = entry?;
             if entry.slots.contains(slot)
                 || (self.has_terminal_array && entry.slots.contains(element_slot))
             {
                 out.push(entry.key.into_owned());
             }
         }
         Ok(())
     }
     ```
   - Add a `pub(crate)` sort-key extractor on `FieldIndex` (enforces `Error::ContainerSortKey` and normalizes `Id`/`Relation` to `ScalarKey::String`, matching `ScalarKey::sort_key` in `crates/core/src/model/mod.rs`!):
     ```rust
     /// Read one single-valued sort key for `(segment, slot)` directly from the forward column.
     ///
     /// Caller must verify `!self.is_multivalued() && !self.has_terminal_array` first so implicit
     /// arrays cannot leak element values as direct sort keys.
     pub(crate) fn forward_sort_key(
         &self,
         segment: usize,
         slot: u32,
         logical_ordinal: u64,
         scratch: &mut Vec<ScalarKey>,
     ) -> Result<Option<ScalarKey>, Error> {
         assert!(!self.is_multivalued);
         assert!(!self.has_terminal_array);
         let seg = self
             .stores
             .get(segment)
             .ok_or_else(|| Error::Storage("missing segment for forward sort key".into()))?;
         scratch.clear();
         seg.forward_keys(slot, scratch)?;
         assert!(scratch.len() <= 1);
         let Some(key) = scratch.pop() else {
             return Ok(None);
         };
         if key.is_container() {
             return Err(Error::ContainerSortKey {
                 ordinal: logical_ordinal,
             });
         }
         Ok(Some(match key {
             ScalarKey::Id(id) | ScalarKey::Relation { id, .. } => ScalarKey::String(id),
             other => other,
         }))
     }

     /// Read a single-valued relation target `(collection_name, id)` for `(segment, slot)`.
     ///
     /// Caller must verify `!self.is_multivalued() && !self.has_terminal_array && !self.has_non_empty_object()`.
     #[cfg(feature = "file-ingestion")]
     pub(crate) fn forward_relation_hop<'a>(
         &'a self,
         segment: usize,
         slot: u32,
         scratch: &mut Vec<ScalarKey>,
     ) -> Result<Option<(&'a str, String)>, Error> {
         assert!(!self.is_multivalued);
         assert!(!self.has_terminal_array);
         assert!(!self.has_non_empty_object);
         let seg = self
             .stores
             .get(segment)
             .ok_or_else(|| Error::Storage("missing segment for relation hop".into()))?;
         scratch.clear();
         seg.forward_keys(slot, scratch)?;
         assert!(scratch.len() <= 1);
         match scratch.pop() {
             Some(ScalarKey::Relation { target, id }) => {
                 Ok(Some((seg.relation_targets.name(target), id)))
             }
             // Missing or any non-Relation scalar (null, bool, number, string, empty container)
             // produces no hop; `!has_non_empty_object` guarantees no inline object child exists.
             _ => Ok(None),
         }
     }
     ```

2. **`crates/core/src/query/files.rs`:**
   - Add two `pub(super)` field lookup helpers on `impl<L: FileLoader> FileCollection<L>`:
     ```rust
     /// Covering single-valued `FieldIndex` safe for direct `SORT BY` key extraction.
     pub(super) fn sort_field_index(&self, path: &crate::Path) -> Option<&crate::storage::field::FieldIndex> {
         if path.0.contains(&crate::PathStep::Each) {
             return None;
         }
         let index = self.indexes.iter().find(|idx| {
             idx.info.covered_segments as usize == self.segments.len()
                 && matches!(&idx.info.target, crate::IndexTarget::Field(p) if p == path)
         })?;
         let field = index.field_index()?;
         (!field.is_multivalued() && !field.has_terminal_array).then_some(field)
     }

     /// Covering single-valued relation `FieldIndex` with no inline non-empty objects.
     pub(super) fn pure_relation_field(
         &self,
         path: &crate::Path,
     ) -> Option<&crate::storage::field::FieldIndex> {
         let field = self.sort_field_index(path)?;
         let is_rel = field.domain_flags & crate::storage::field::DOMAIN_RELATION != 0;
         (is_rel && !field.has_non_empty_object()).then_some(field)
     }
     ```
   - Add a `SortSource` enum and resolver in `crates/core/src/query/files.rs`:
     ```rust
     /// One sort term resolved to an in-memory metadata or forward-column source.
     enum ForwardSortSource<'a> {
         Metadata(crate::MetadataField),
         Field(&'a crate::storage::field::FieldIndex),
     }
     ```
     Helper method on `FileCollection<L>`:
     ```rust
     fn resolve_forward_sorts(&self, sorts: &[crate::Sort]) -> Option<Vec<ForwardSortSource<'_>>> {
         let mut out = Vec::with_capacity(sorts.len());
         for sort in sorts {
             match &sort.path {
                 crate::Target::Metadata(field) => out.push(ForwardSortSource::Metadata(*field)),
                 crate::Target::Data(path) => {
                     out.push(ForwardSortSource::Field(self.sort_field_index(path)?));
                 }
             }
         }
         Some(out)
     }

     fn extract_forward_sort_keys(
         &self,
         sources: &[ForwardSortSource<'_>],
         metadata: &super::metadata::Metadata,
         physical: usize,
         scratch: &mut Vec<crate::model::ScalarKey>,
     ) -> Result<(u64, Vec<Option<crate::model::ScalarKey>>), Error> {
         let hit = self.catalog.hit(physical);
         let mut keys = Vec::with_capacity(sources.len());
         for source in sources {
             let key = match source {
                 ForwardSortSource::Metadata(field) => metadata.key(*field, &hit)?,
                 ForwardSortSource::Field(field) => field.forward_sort_key(
                     hit.handle.segment,
                     hit.handle.slot,
                     hit.ordinal,
                     scratch,
                 )?,
             };
             keys.push(key);
         }
         assert_eq!(keys.len(), sources.len());
         Ok((hit.ordinal, keys))
     }
     ```

---

### Step 2: Wire Forward Columns into `files.rs` (`prefix_page`, `SortRoute::Computed`, Small-Set `SortRoute::Indexed`)

**File:** `crates/core/src/query/files.rs`

1. **Avoid file scanning in `select_sections` (around lines 583–589) when `SortRoute::Computed` is forward-covered:**
   - Compute:
     ```rust
     let forward_computed = order.is_none()
         && route == SortRoute::Computed
         && self.resolve_forward_sorts(&query.sort).is_some();
     ```
   - Pass `forward_computed` to `scan_order(...)` and `retain_strategy(...)`:
     - In `scan_order`: `let sort = if !related && !forward_computed && route == SortRoute::Computed && page_possible { ScanSort::All } else { ScanSort::None };`
     - In `retain_strategy`: when `forward_computed` is true and `route == SortRoute::Computed`, return `RetainStrategy::Bounded` (NEVER `RetainStrategy::Computed`, because `scan_files` is running with `ScanSort::None`!).
       > **CRITICAL GOTCHA:** Returning `RetainStrategy::Computed` when `scan_files` runs with `ScanSort::None` will panic in `compare_key_slices` (`assert_eq!(a.len(), sorts.len())`)! Always return `RetainStrategy::Bounded` when `forward_computed` is true.

2. **Add `forward_computed_page` on `FileCollection<L>`:**
   - Constant: `const SMALL_INDEXED_SORT_MAX: usize = 256;` and `const SMALL_INDEXED_MIN_SEGMENTS: usize = 5;` (`const _: () = { assert!(SMALL_INDEXED_SORT_MAX > 0); assert!(SMALL_INDEXED_MIN_SEGMENTS > 1); };`).
   - Implement `forward_computed_page(&self, filter: &FileFilter, hits: &[SegmentHits], sources: &[ForwardSortSource<'_>], total: usize, start: usize, count: usize) -> Result<Vec<usize>, Error>`:
     - `assert!(count > 0); assert!(start + count <= total);`
     - Extract `ranks: Vec<(Vec<Option<ScalarKey>>, u64, usize)>` for every `physical` in `super::execute::input_order(hits)` using `extract_forward_sort_keys` (checking `filter.cancel.check_stride(i)?`).
     - Sort/select `start..start + count` by `scan::compare_key_slices(&a.0, &b.0, &filter.compiled).then_with(|| a.1.cmp(&b.1))`:
       - Let `end = start + count;`.
       - If `end < total`: `ranks.select_nth_unstable_by(end - 1, cmp); ranks.truncate(end);`
       - If `start > 0`: `ranks.select_nth_unstable_by(start, cmp);`
       - Sort `&mut ranks[start..end]` with `cmp`, collect `physical` ordinals, `assert_eq!(page.len(), count);`.

3. **Update `select_page` (around lines 950–989):**
   - On `SortRoute::Indexed { index }`:
     - If `total as usize <= SMALL_INDEXED_SORT_MAX && self.segments.len() >= SMALL_INDEXED_MIN_SEGMENTS` and `let Some(sources) = self.resolve_forward_sorts(&query.sort)`:
       - Call `self.forward_computed_page(&filter, &hits, &sources, total as usize, start, count)?`!
     - Otherwise keep the existing `merge::file_page(...)` call unchanged.
   - On `SortRoute::Computed`:
     - If `let Some(sources) = self.resolve_forward_sorts(&query.sort)`:
       - Call `self.forward_computed_page(&filter, &hits, &sources, total as usize, start, count)?`!
       - (Assert `deferred.is_empty()`!)
     - Otherwise keep the existing `self.computed_sort_page(...)` call unchanged.

4. **Update `prefix_page` (around lines 1170–1202):**
   - Replace the `if filter.query.sort[prefix..].iter().all(|s| s.path.metadata().is_some())` branch with:
     ```rust
     let keys = if let Some(sources) = self.resolve_forward_sorts(&filter.query.sort[prefix..]) {
         let mut scratch = Vec::new();
         let mut map = std::collections::HashMap::with_capacity(tied.len());
         for (i, physical) in tied.into_iter().enumerate() {
             cancel.check_stride(i)?;
             let (_, row_keys) = self.extract_forward_sort_keys(
                 &sources,
                 &filter.metadata,
                 physical,
                 &mut scratch,
             )?;
             map.insert(physical, row_keys);
         }
         map
     } else {
         // Existing `scan_files(..., ScanSort::SuffixOnly(prefix), ...)` branch unchanged.
     };
     ```
   - This handles ALL-metadata suffixes, ALL-indexed suffixes, AND mixed metadata + indexed suffixes with **0 file opens**!

---

### Step 3: Zero-I/O Relation `SORT BY` & Target Extraction (`crates/core/src/query/relation_cache.rs`)

**File:** `crates/core/src/query/relation_cache.rs`

1. **Define source sort plan for `RelationPageContext`:**
   ```rust
   /// How one sort term is extracted from the source collection without opening source files.
   enum SourceSortPlan<'a> {
       Metadata(crate::MetadataField),
       LocalField(&'a crate::storage::field::FieldIndex),
       RelationHop {
           field: &'a crate::storage::field::FieldIndex,
           tail_start: usize,
       },
   }
   ```
   Add helper on `RelationPageContext<'_, L>`:
   ```rust
   fn plan_forward_source_sorts(&self, sorts: &[crate::Sort]) -> Option<Vec<SourceSortPlan<'_>>> {
       let mut plans = Vec::with_capacity(sorts.len());
       for sort in sorts {
           match &sort.path {
               Target::Metadata(field) => plans.push(SourceSortPlan::Metadata(*field)),
               Target::Data(path) => {
                   if path.0.contains(&PathStep::Each) {
                       return None;
                   }
                   if let Some(field) = self.source.sort_field_index(path) {
                       plans.push(SourceSortPlan::LocalField(field));
                       continue;
                   }
                   // Look for a covering pure-relation prefix `path.0[..hop_len]` (1..path.0.len()).
                   let hop = (1..path.0.len()).find_map(|len| {
                       let prefix = Path(path.0[..len].to_vec());
                       self.source
                           .pure_relation_field(&prefix)
                           .map(|field| SourceSortPlan::RelationHop {
                               field,
                               tail_start: len,
                           })
                   })?;
                   plans.push(hop);
               }
           }
       }
       Some(plans)
   }
   ```

2. **Extract source `SortCell`s in memory in `RelationPageContext::rank` (lines 460–484):**
   - If `let Some(plans) = self.plan_forward_source_sorts(&filter.query.sort)`:
     - Loop over `ordinals` (checking `filter.cancel.check_stride(i)?`), build `cells` for each record via `extract_source_forward_cells(&plans, &filter.metadata, self.source, physical, &mut scratch)?`:
       - `Metadata(f)` => `SortCell::Ready(meta.key(*f, &hit)?)`
       - `LocalField(f)` => `SortCell::Ready(f.forward_sort_key(h.segment, h.slot, hit.ordinal, scratch)?)`
       - `RelationHop { field, tail_start }` => match `field.forward_relation_hop(h.segment, h.slot, scratch)?`:
         - `Some((collection, id))` => `SortCell::Hop { collection: collection.into(), id: id.into(), tail_start }`
         - `None` => `SortCell::Ready(None)`
     - **Skip `self.source.map_ordinals_parallel(...)` completely — `src_scanned = 0, src_opened = 0`!**
   - Otherwise keep the existing `self.source.map_ordinals_parallel(...)` branch unchanged.

3. **Zero-I/O target resolution for `SortCell::Hop`:**
   - Add helper `try_forward_target_sort_key`:
     ```rust
     /// Resolve a relation hop chain purely via target forward columns when every hop and the
     /// terminal field are covered. Returns `Ok(None)` to fall back to `cache.load()`.
     fn try_forward_target_sort_key<L: IndexLoader>(
         cache: &mut TargetValueCache<'_, L>,
         mut target: CollectionId,
         mut physical: usize,
         mut steps: &[PathStep],
         ordinal: u64,
         scratch: &mut Vec<ScalarKey>,
     ) -> Result<Option<Option<ScalarKey>>, Error> {
         let mut depth = 1usize;
         loop {
             check_depth(depth)?;
             let Some(col) = cache.index.collection_by_id(target) else {
                 return Ok(Some(None));
             };
             let handle = col.catalog.sources.handle(physical);
             let tail = Path(steps.to_vec());
             if let Some(field) = col.sort_field_index(&tail) {
                 let key = field.forward_sort_key(handle.segment, handle.slot, ordinal, scratch)?;
                 return Ok(Some(key));
             }
             let next_hop = (1..steps.len()).find_map(|len| {
                 let prefix = Path(steps[..len].to_vec());
                 col.pure_relation_field(&prefix).map(|field| (field, len))
             });
             let Some((field, hop_len)) = next_hop else {
                 return Ok(None); // Unindexed target field: caller falls back to file load.
             };
             let Some((next_col_name, next_id)) =
                 field.forward_relation_hop(handle.segment, handle.slot, scratch)?
             else {
                 return Ok(Some(None));
             };
             let Some((next_target, live)) = cache.live(next_col_name, &next_id) else {
                 return Ok(Some(None));
             };
             let Some(&next_first) = live.first() else {
                 return Ok(Some(None));
             };
             target = next_target;
             physical = next_first;
             steps = &steps[hop_len..];
             depth += 1;
         }
     }
     ```
   - **Update `prefetch_sort_targets` (lines 496–515):**
     - Pass `sorts: &[crate::Sort]` to `prefetch_sort_targets`.
     - Before pushing `first` into `by_target`, check if `target_col` has `sort_field_index(&Path(path.0[tail_start..].to_vec()))` (1-hop indexed target) — if so, **do NOT push `first` into `by_target`** (avoids opening any target files!).
     - Even simpler: if `target_can_forward_sort(self.index, target, &path.0[tail_start..])` is true, skip prefetching `first`!
   - **Update `resolve_sort_cells` (lines 583–596):**
     - When `cache.live(&collection, &id)` returns `Some((target, live))` with `Some(&first)`:
       - First call `if let Some(resolved) = try_forward_target_sort_key(cache, target, first, &path.0[tail_start..], ordinal, &mut scratch)? { break/use resolved; }`!
       - Only if it returns `Ok(None)` fall back to `cache.load(target, first, cancel).await?` + `cache.extract(...)`!

4. **Zero-I/O target lookup in `TargetValueCache::extract` (benefits `FieldExtractor` and `compare_columns`):**
   - Look up `TargetValueCache::extract` in `crates/core/src/query/relation_cache.rs` where `Value::Relation { collection, id }` loads `self.load(target, first, cancel).await?` and recurses with `steps`:
   - Before calling `self.load(target, first, cancel)`, check if `steps` is non-empty, `target_col = self.index.collection_by_id(target)` has `field = target_col.sort_field_index(&Path(steps.to_vec()))` AND `field.domain_flags & DOMAIN_RELATION == 0` (so no further relation hops are needed):
     - Read `match field.forward_value(handle.segment, handle.slot)?`:
       - `IndexedFieldValue::Missing` => `return Ok(None)`
       - `IndexedFieldValue::Scalar(v)` => `return Ok(Some(v))`
       - `IndexedFieldValue::Multiple(_) | IndexedFieldValue::Container` => fall through to `self.load(...)` so exact array order / container structure is preserved!
   - This preserves 100% exact semantics while making single-valued indexed target lookups in `FieldExtractor` (multi-collection CLI/TUI merges!) and `compare_columns` **zero-I/O**.

---

### Step 4: Fast Forward-Column Scoped Facets (`crates/core/src/query/facet.rs`)

**File:** `crates/core/src/query/facet.rs`

1. In `segment_counts` (right after `if seg.count == 0 || mask.is_some_and(Slots::is_empty) { return Ok(()); }`, around line 289):
   ```rust
   if let (Store::Flat(store), Some(mask)) = (seg.store.as_ref(), mask)
       && mask.len() <= u64::from(store.len()) / 4
   {
       return count_flat_forward_masked(
           store,
           seg,
           remap,
           mask,
           req,
           &mut prefix.filter,
           totals,
           cancel,
       );
   }
   ```
2. Add `count_flat_forward_masked` (`<= 45` lines):
   ```rust
   #[allow(clippy::too_many_arguments)]
   fn count_flat_forward_masked(
       store: &flat::FlatFieldStore,
       seg: &FieldSegment,
       remap: &[Option<u32>],
       mask: &Slots,
       req: &FacetRequest,
       filter: &mut PrefixFilter,
       totals: &mut BTreeMap<ScalarKey, u64>,
       cancel: &CancelToken,
   ) -> Result<(), Error> {
       assert!(!mask.is_empty());
       assert!(store.len() > 0);
       let has_prefix = req.prefix.is_some();
       let mut keys = Vec::new();
       for (i, slot) in mask.iter().enumerate() {
           cancel.check_stride(i)?;
           keys.clear();
           store.forward_keys(slot, &mut keys);
           for key in keys.drain(..) {
               if key.is_container() {
                   continue;
               }
               if !req.include_null && matches!(key, ScalarKey::Null) {
                   continue;
               }
               if has_prefix {
                   let matched = match &key {
                       ScalarKey::String(s) | ScalarKey::Id(s) => filter.matches_text(s),
                       ScalarKey::Relation { target, id } => {
                           filter.matches_relation(seg.relation_targets.name(*target), id)
                       }
                       _ => false,
                   };
                   if !matched {
                       continue;
                   }
               }
               *totals.entry(remap_key(key, remap)).or_default() += 1;
           }
       }
       Ok(())
   }
   ```
   **Why this is 100% identical to `count_flat_range`:**
   - `FlatFieldStore`'s forward column folds direct + `ELEMENT_BASE` planes and deduplicates `(doc_slot, key_idx)` — identical to `selected_slots(seg, &posting.slots, true)`.
   - Containers are skipped; `Null` is gated on `req.include_null`.
   - Prefix mode matches only `String`, `Id`, and `Relation` keys via `filter.matches_text` / `filter.matches_relation` — identical to `count_flat_range` + `count_flat_typed_prefix`.
   - `remap_key` remaps segment-local relation targets identically.

---

## 3. Explicit Test Matrix (All in `.test.rs` Files)

1. **`crates/core/src/ingestion/files/files.test.rs`:**
   - `forward_compound_sort_prefix_opens_zero_files`:
     - Build a multi-segment `FileCollection` with `reject_scan: true` (panics/errors on any scan file open!) and indexed fields `group` + `rank`.
     - Run `SORT BY group ASC, rank DESC LIMIT 20 OFFSET 5` and `SORT BY @file.size ASC, rank ASC LIMIT 20` (`FileDelivery::Locator`).
     - Assert `summary.scan_files_opened == 0` and exact match against unindexed oracle!
     - Also test a record with a container (`[]` / `{}`) in `rank`: assert `Err(Error::ContainerSortKey { .. })` matches file-scanned behavior.
   - `forward_collated_sort_opens_zero_files` (gated `#[cfg(feature = "locale-sort")]` or using `CaseSensitivity`/default collation):
     - Build a `FileCollection` with `reject_scan: true` and indexed string field `name`.
     - Run `SORT BY name COLLATE "und-u-ks-level1" ASC LIMIT 20` (and `DESC`) with `FileDelivery::Locator` AND `FileDelivery::Bytes` (verifying `RetainStrategy::Bounded` never panics!).
     - Assert `summary.scan_files_opened == 0` and exact parity with an unindexed oracle.
   - `small_hit_set_indexed_sort_matches_merge_oracle`:
     - Build a 10-segment `FileCollection` (`segment_records: Some(32)`), query a selective filter matching ~25 rows (`<= 256` across `>= 5` segments) with `SORT BY num ASC` and `DESC` (including missing values and ties!).
     - Verify exact parity against unindexed oracle and `summary.scan_files_opened == 0`.
   - `multivalued_field_does_not_use_forward_sort`:
     - Build a `FileCollection` with an implicit array path `items.val` (indexed, `is_multivalued == true`).
     - Verify `SORT BY items.val ASC` still falls back to file scan and produces identical results to an unindexed collection (must not leak array element values as direct sort keys!).

2. **`crates/core/src/query/relation.test.rs`:**
   - `relation_sort_by_indexed_hop_and_target_opens_zero_files`:
     - Build a 2-collection `FileIndex` (`contents` with indexed `entry` relation -> `entries` with indexed `year`, plus missing/null `entry`, plus `entries` with missing `year`).
     - Run `contents SORT BY entry.year ASC LIMIT 20 OFFSET 5` and `DESC` (`FileDelivery::Locator`).
     - Assert `summary.scan_files_opened == 0`, `summary.candidates_scanned == 0`, and exact parity with an unindexed oracle!
   - `relation_two_hop_sort_opens_zero_files`:
     - 3-collection `FileIndex` (`contents.entry` -> `entries.series` -> `series.title`, all indexed).
     - Run `contents SORT BY entry.series.title ASC LIMIT 10` (`FileDelivery::Locator`), assert `scan_files_opened == 0` and exact parity!
   - `relation_sort_with_inline_object_falls_back_cleanly`:
     - Mixed collection where some rows have `entry: { "year": 1800 }` (`has_non_empty_object() == true`) and others have a relation. Verify `pure_relation_field` returns `None` and falls back to file scanning with exact parity!
   - `field_extractor_uses_forward_column_for_indexed_relation_target`:
     - Call `FieldExtractor::extract` on a record pointing to an indexed target field; assert `extractor.files_opened() == 0` and exact extracted value.

3. **`crates/core/src/query/facet.test.rs`:**
   - `scoped_facets_forward_path_matches_inverted_path_exactly`:
     - Build a multi-segment collection with high-cardinality field (`> 200` distinct keys per segment, including single-valued, multivalued/terminal-array, nulls, missing, and multi-target relations) and run scoped facets matching `5`, `20`, and `200` rows:
       - `include_null: false` and `true`
       - `prefix: None`, case-sensitive `prefix: Some(...)`, case-insensitive `prefix`, and relation `"col:pref"` prefix
       - `FacetOrder::CountDesc`, `KeyAsc`, `KeyDesc` with `offset` and `limit`
     - Compare `FieldBackend::Flat` (which triggers `count_flat_forward_masked` when `mask.len() <= store.len() / 4`) against `FieldBackend::BTree` (which always uses `count_store_range`): assert **100% identical `FacetPage`** on every case!

---

## 4. Mandatory Validation & Benchmark Commands

Run all commands in `../obj-integration-forward-column-query-acceleration` with `--locked --offline`:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test -p obj-core --no-default-features --locked --offline
cargo test --workspace --doc --all-features --locked --offline
```

### Benchmarks (Base vs. Integration on the Same Host & Fixture)
1. **Musenalm relation benchmark (`bench_musenalm_json --relations`, 5 warm runs):**
   - Record before/after `Scan files opened`, `Candidates scanned`, and `Median ms` for `Q_REL_1`–`Q_REL_6` — specifically verify **`Q_REL_5`** drops from `96,921` file opens / `~113 ms` to **`0` file opens / single-digit ms**!
2. **Musenalm full 480-query benchmark (`bench_musenalm_json`, 3 warm runs):**
   - Verify 480/480 exact counts and page sizes; specifically record `Q139` (`entry = "..." SORT BY numbering ASC`), facet benchmarks, collation benchmarks, and total query pass time.
3. **Amazon Reviews 1M benchmark (`bench_amazon_reviews --ram-queries --no-fts`):**
   - Verify zero regressions on all stock queries.

---

## 5. Non-Goals

- Do **not** modify on-disk formats (`SEG_FORMAT_VERSION`, `MANIFEST_FORMAT_VERSION` stay unchanged from `forward-field-columns`).
- Do **not** rewrite `compare_columns` source scanning in this task (only target lookup via `TargetValueCache::extract` is accelerated here; full zero-I/O local `a < b` column predicates can be a tiny separate follow-up if needed).
- Do **not** modify `docs/human/`.

## Blocker

On 2026-12-02 both local and remote main were at 2a144ab47c and lacked the two required
FlatFieldStore methods. The prerequisite is implemented, validated and pushed on
integration/forward-field-columns at 4ebd5afaac. Its worktree is
/home/simon/source/obj-integration-forward-field-columns. The acceleration branch and worktree
have not been created. The repository reserves merges to main for explicit authorization.

Resume after the prerequisite lands on main, or after explicit approval to merge it locally
or to base the second implementation on the first integration branch. A local fast-forward
allows the task to follow its specified main-based prerequisite without updating remote main.

Resolved 2026-12-03. The user merged the prerequisite and authorized continuation. Both methods exist on main at 4ebd5afaac.

## Implementation report

Completed 2026-12-03 on `integration/forward-column-query-acceleration` at implementation
commit `2f83ff5ad7`. Base `4ebd5afaac` contains forward columns on main. The integration
worktree at `/home/simon/source/obj-integration-forward-column-query-acceleration` is retained
for merge. There were no subordinate branches.

Covered prefix suffixes, collated sorts and selective indexed sorts read keys from forward
columns. Page selection uses the query comparator and logical record order for ties. A scan
that verifies a filter can retain bytes independently of where the sort keys are obtained.
Queries that require exact containers or traversal through mixed inline objects still use the
decoded-record path.

Covered one-hop and multi-hop relation sorts read source and target keys directly.
A relation prefix takes precedence over a local dotted index, which can cover inline data
without covering the related record. The extractor and field comparisons can read a covered
scalar on the target. Source verification for field comparisons still follows the existing
query plan. Sparse scoped facets count each slot's deduplicated keys and remap local targets.

The initial per-row relation sort reached zero opens in 43 ms. Profiling on Q_REL_5 showed
that sharing scalar ranks across references to the same target reduced ranking to 3.4 ms,
while building its source hit mask still dominated elapsed time. The implementation therefore
also shares ranks across source dictionary symbols for single-term relation sorts and scans
the relation dictionary once for broad target-ID sets. Small target-ID sets use point probes.
These optimizations use the existing segment format. No dependency or public API change was
needed.

### Validation

The six commands in section 4 passed on the integration result. Workspace all-target tests
passed 457 tests (56 CLI, 355 core, 46 loader). Core without default features passed 185 unit
tests and two doctests. Workspace doctests passed six tests. Both Clippy runs denied warnings.
A temporary-filesystem quota caused an earlier validation run to fail while writing fixtures.
Removing task-owned scratch cache copies and rerunning the complete validation resolved it.

The new coverage includes a ten-segment small-hit sort with missing values and ties,
compound and metadata-prefix sorts, locator and bytes delivery, verified filters with
forward-computed collation, implicit arrays, container errors, mixed inline/relation values,
two-hop ordering, indexed target extraction, and selective facets versus BTree across segments.
Tests use 64 rows per segment for file collections, the minimum supported by BuildOptions.

### Benchmarks

Both revisions used release binaries compiled with Cargo --locked --offline on Linux x86_64,
Intel Core i9-13900K (32 logical CPUs), rustc 1.100.0. Each comparison alternated revision
order after a warmup pair. The benchmarks ran as separate processes. Median query-pass times
exclude index construction. The combined Musenalm time sums the legacy and extended passes
within each run before taking the median.

- bench_musenalm_json --relations, five measured runs per revision.
- bench_musenalm_json, three measured runs per revision on the seven-collection Musenalm fixture.
  All 480 counts and page sizes and all extended evidence and scan checks passed in each run.
  The collation checks independently compared emitted ordinals with ICU-ordered reference pages.
- bench_amazon_reviews --ram-queries --no-fts, five measured runs per revision against the
  same 1M reviews directory. All four stock queries matched in count and emitted page size.
- Additional candidate save/open runs verified 150/150 Musenalm checks and all six stock Amazon
  queries with FTS enabled. These ran against actual persisted cache directories.

| Relation query | Matches | Base ms | Candidate ms | Source and target scans, base → candidate | Files opened, base → candidate |
| --- | --- | --- | --- | --- | --- |
| Q_REL_1 | 25726 | 3.108 | 2.418 | 0 → 0 | 0 → 0 |
| Q_REL_2 | 24962 | 2.117 | 2.549 | 423 → 423 | 423 → 423 |
| Q_REL_3 | 514 | 0.019 | 0.021 | 0 → 0 | 0 → 0 |
| Q_REL_4 | 13662 | 2.014 | 1.380 | 0 → 0 | 0 → 0 |
| Q_REL_5 | 95153 | 120.012 | 6.466 | 96921 → 0 | 96921 → 0 |
| Q_REL_6 | 25726 | 82.074 | 83.515 | 133948 → 133948 | 133948 → 133948 |

| Musenalm query pass | Base ms | Candidate ms |
| --- | --- | --- |
| query_pass_ms | 713.509 | 711.550 |
| extended_pass_ms | 1418.793 | 1053.888 |
| combined_query_ms | 2132.303 | 1761.324 |
| Q139 (81 matches, 50 emitted) | 0.155 | 0.028 |

| Facet (collection.field, scope or prefix) | Base ms | Candidate ms |
| --- | --- | --- |
| entries.edit_state all | 0.007 | 0.007 |
| entries.language all | 0.018 | 0.017 |
| contents.contributors.type all | 0.016 | 0.015 |
| entries.edit_state prefix re | 0.002 | 0.002 |
| entries.edit_state scoped | 0.133 | 0.126 |

| Collation query | Base ms | Candidate ms |
| --- | --- | --- |
| SORT BY preferred_title COLLATE "de-DE" ASC | 10.811 | 8.137 |
| year >= 1800 && year < 1810 SORT BY year ASC, preferred_title COLLATE "de-DE:primary" ASC | 0.615 | 0.558 |

| Amazon Reviews, 1M records, FTS disabled | Base ms | Candidate ms |
| --- | --- | --- |
| pass | 3.138 | 3.121 |
| eq_rating_5 | 0.281 | 0.228 |
| range_upvotes_ge_10 | 1.184 | 1.292 |
| compound_rating5_upvotes_ge_5 | 1.491 | 1.469 |
| sorted_top50_upvotes_desc | 0.169 | 0.164 |

The stock collation fixture leaves preferred_title unindexed. Its timings include file reads.
The indexed collation regression test separately verifies zero scan-file opens on both locator
and bytes delivery. The selective facet oracle exercises both forward and inverted counting.

[Full per-query measurements and persisted-cache checks](../generated/forward-column-query-acceleration.json)

Five additional alternating runs rechecked the slower medians. Q_REL_2 measured 2.202 → 2.546
ms and Q_REL_6 measured 77.159 → 77.054 ms (base → candidate). They still verify 423 and
133,948 records respectively. The Amazon range query measured 1.205 → 1.183 ms.
It is an unsorted single-field range and uses the existing posting-based route. Timing samples
from both series are included in the measurements.

An instrumented run counted the reverse lookup strategy by segment. Q_REL_2 looked up 250
target IDs using the existing point-probe route on all 33 source segments. Q_REL_5 looked up
3,821 target IDs using the broad-join route on all 33. Forcing point probes below 256 IDs
in a temporary build produced a Q_REL_2 median of 2.592 ms in five trials. This ruled out
the new broad-join route as the cause of the Q_REL_2 difference. Its timing regression
remains visible in the report. The temporary diagnostics were removed.
