# Task: Bounded Page Selection & Range-Bounded Indexed Sort Seek

- **Task ID:** `bounded-page-selection`
- **Target Integration Branch:** `integration/bounded-page-selection`
- **Target Integration Worktree:** `../obj-integration-bounded-page-selection`
- **Status:** Detailed implementation blueprint — pending explicit user authorization
- **Primary Crate:** `obj-core` (no changes to `obj-loader-json`, `obj-cli`, or on-disk wire formats)

> **Instructions for the implementation agent:**
> - Follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.
> - Work only in `../obj-integration-bounded-page-selection` on branch `integration/bounded-page-selection`. Never commit or push to `main`. Never write to `docs/human/`.
> - Follow the steps below **in exact order**. Do not invent alternative architectures, do not skip assertions, and do not put tests inline in `.rs` files (put all tests in `.test.rs` files).
> - Keep every function `<= 70` lines and every line `<= 100` columns. Every new struct/enum must have a doc comment.

---

## 1. Problem & Measured Baseline

On this host (Intel Core i9-13900K, Linux, warm OS page cache, release builds), indexed `FileCollection` lookups with `limit = 50` hit a severe in-memory sorting cliff when matching rows are `< 12.5%` of the collection:

| Workload (`limit = 50`, zero file scans) | Hit Count (% of N) | 1 Client | 16 Clients | p50 (16c) |
| --- | ---: | ---: | ---: | ---: |
| `reviews` (1M docs) — `rating = 5` *(Record, 50 JSON files decoded)* | 690,759 (69.1%) | 6,460 / s | 55,916 / s | `287 µs` |
| `reviews` (1M docs) — `rating = <1..5>` *(Locator, 0 files read)* | 40k–120k (4–12%) | 307 / s | 3,052 / s | `6,243 µs` |
| `contents` (134k docs) — `contributors.type ?= "Autor:in"` *(Locator)* | 70,390 (52.5%) | 99,117 / s | 1,116,627 / s | `11.5 µs` |
| `contents` (134k docs) — `Q056` `pseudonym = true` *(Locator)* | 11,672 (8.7%) | ~925 / s | — | `~1,083 µs` |

Root causes in `obj-core`:
1. `FileCollection::input_order_page` (`crates/core/src/query/files.rs`) uses a hardcoded `total >= physical_len / 8` cutoff, otherwise materializes all `total` matching ordinals into a `Vec` and runs a full `O(M log M)` `sort_by_cached_key` just to return `start..start + count`. It also ignores when physical segment order already matches logical path order.
2. `merge::file_page` (`crates/core/src/query/merge.rs`) sorts the entire tied bucket with `ordinals.sort_by_cached_key` even when `skip + take << ordinals.len()` or physical order is already monotonic.
3. `FieldIndex::ordered` (`crates/core/src/storage/field.rs`) always opens cursors over `(Unbounded, Unbounded)` even when top-level `AND` filters constrain the primary sort field to a narrow scalar key range, and `merge::start_merge` opens cursors even on segments with zero hits.

---

## 2. Explicit Step-by-Step Implementation Plan

### Step 1: Add `is_monotonic` to `FileOrder` and `Catalog`

**File:** `crates/core/src/ingestion/files/catalog.rs`

1. Update `FileOrder` (around line 197):
   ```rust
   /// Logical file ordering, cumulative record bases, and physical monotonicity flag.
   pub(super) struct FileOrder {
       pub files: Vec<usize>,
       pub bases: Vec<usize>,
       pub is_monotonic: bool,
   }
   ```
2. Update `FileTable::order` (around lines 301–316) to compute `is_monotonic` in the existing loop:
   ```rust
   pub fn order(&self, revision: u64, path_order: bool) -> Arc<FileOrder> {
       let mut files: Vec<_> = (0..self.len)
           .filter(|&i| self[i].placed.get().is_some_and(|p| p.revision <= revision))
           .collect();
       if path_order && files.len() > 1 {
           self.sort_by_path(&mut files);
       }
       let mut bases = vec![0; self.len];
       let mut next = 0;
       let mut prev_physical_end = 0;
       let mut is_monotonic = true;
       for &i in &files {
           let placement = self[i].placed.get().unwrap();
           bases[i] = next;
           next += placement.count;
           if placement.count > 0 {
               // Nonempty files occupy disjoint physical ranges [first, first + count).
               // Physical order equals logical order iff nonempty placements never move backward.
               if placement.first < prev_physical_end {
                   is_monotonic = false;
               }
               prev_physical_end = placement.first + placement.count;
           }
       }
       assert_eq!(bases.len(), self.len);
       Arc::new(FileOrder {
           files,
           bases,
           is_monotonic,
       })
   }
   ```
   **Why this invariant is sound:**
   - Every placed file `i` has physical range `[placement.first, placement.first + placement.count)` and logical range `[bases[i], bases[i] + placement.count)`.
   - Within one file, physical and logical ordinals increase identically.
   - Across nonempty files in logical order `files`, if `placement.first >= prev_physical_end` holds for every file, then `physical_a < physical_b <=> logical_a < logical_b` for every pair of placed records.
   - Tombstoned files are already removed from `SegmentHits` before page selection, so monotonicity of all placed records implies monotonicity of all live records.
   - An updated file appended to a new tail segment produces a second `Source` with a larger `placement.first` sorted next to its old path, causing the next file in `files` to have `placement.first < prev_physical_end` and setting `is_monotonic = false`.

3. Add an accessor on `Catalog` (next to `pub(crate) fn ordinal` around line 609):
   ```rust
   /// True when ascending physical ordinals already match logical input order.
   pub(crate) fn is_monotonic(&self) -> bool {
       self.order().is_monotonic
   }
   ```

---

### Step 2: Add `SortBounds` to `crates/core/src/storage/mod.rs`

**File:** `crates/core/src/storage/mod.rs`

Add `SortBounds` right below `pub(crate) type KeyBounds<'a, Key>` (keep all helper functions `<= 45` lines):

```rust
/// Validated scalar key interval derived from top-level conjunctive filters on a sort index.
///
/// `Range` always satisfies `BTreeMap::range` preconditions (never inverted, never equal excluded).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum SortBounds {
    #[default]
    Unbounded,
    Range {
        low: Bound<ScalarKey>,
        high: Bound<ScalarKey>,
    },
    Empty,
}

impl SortBounds {
    /// Construct validated bounds, collapsing inverted or empty intervals to `Empty`.
    pub(crate) fn from_range(low: Bound<ScalarKey>, high: Bound<ScalarKey>) -> Self {
        if !bounds_non_empty(&low, &high) {
            return Self::Empty;
        }
        if matches!((&low, &high), (Bound::Unbounded, Bound::Unbounded)) {
            return Self::Unbounded;
        }
        Self::Range { low, high }
    }

    /// Return the tightest interval containing keys present in both `self` and `other`.
    pub(crate) fn intersect(self, other: Self) -> Self {
        match (self, other) {
            (Self::Empty, _) | (_, Self::Empty) => Self::Empty,
            (Self::Unbounded, other) | (other, Self::Unbounded) => other,
            (
                Self::Range { low: l1, high: h1 },
                Self::Range { low: l2, high: h2 },
            ) => Self::from_range(max_lower(l1, l2), min_upper(h1, h2)),
        }
    }

    /// Return the smallest single interval covering all intervals in `ranges`.
    pub(crate) fn convex_hull(ranges: &[(Bound<ScalarKey>, Bound<ScalarKey>)]) -> Self {
        let mut iter = ranges.iter().filter(|(l, h)| bounds_non_empty(l, h));
        let Some((first_low, first_high)) = iter.next() else {
            return Self::Empty;
        };
        let mut low = first_low.clone();
        let mut high = first_high.clone();
        for (l, h) in iter {
            low = min_lower(low, l.clone());
            high = max_upper(high, h.clone());
        }
        Self::from_range(low, high)
    }

    /// Borrow bounds for `Store::range`. Returns `None` when the interval is `Empty`.
    pub(crate) fn as_key_bounds(&self) -> Option<KeyBounds<'_, ScalarKey>> {
        match self {
            Self::Unbounded => Some((Bound::Unbounded, Bound::Unbounded)),
            Self::Range { low, high } => {
                debug_assert!(bounds_non_empty(low, high));
                Some((low.as_ref(), high.as_ref()))
            }
            Self::Empty => None,
        }
    }
}
```

Implement the 5 pure private helper functions in the same file:

```rust
fn bounds_non_empty(low: &Bound<ScalarKey>, high: &Bound<ScalarKey>) -> bool {
    match (low, high) {
        (Bound::Unbounded, _) | (_, Bound::Unbounded) => true,
        (Bound::Included(a), Bound::Included(b)) => a <= b,
        (Bound::Included(a), Bound::Excluded(b))
        | (Bound::Excluded(a), Bound::Included(b))
        | (Bound::Excluded(a), Bound::Excluded(b)) => a < b,
    }
}

fn max_lower(a: Bound<ScalarKey>, b: Bound<ScalarKey>) -> Bound<ScalarKey> {
    match (a, b) {
        (Bound::Unbounded, other) | (other, Bound::Unbounded) => other,
        (Bound::Included(x), Bound::Included(y)) => Bound::Included(if x >= y { x } else { y }),
        (Bound::Excluded(x), Bound::Excluded(y)) => Bound::Excluded(if x >= y { x } else { y }),
        (Bound::Included(x), Bound::Excluded(y)) => {
            if x > y { Bound::Included(x) } else { Bound::Excluded(y) }
        }
        (Bound::Excluded(x), Bound::Included(y)) => {
            if y > x { Bound::Included(y) } else { Bound::Excluded(x) }
        }
    }
}

fn min_upper(a: Bound<ScalarKey>, b: Bound<ScalarKey>) -> Bound<ScalarKey> {
    match (a, b) {
        (Bound::Unbounded, other) | (other, Bound::Unbounded) => other,
        (Bound::Included(x), Bound::Included(y)) => Bound::Included(if x <= y { x } else { y }),
        (Bound::Excluded(x), Bound::Excluded(y)) => Bound::Excluded(if x <= y { x } else { y }),
        (Bound::Included(x), Bound::Excluded(y)) => {
            if x < y { Bound::Included(x) } else { Bound::Excluded(y) }
        }
        (Bound::Excluded(x), Bound::Included(y)) => {
            if y < x { Bound::Included(y) } else { Bound::Excluded(x) }
        }
    }
}

fn min_lower(a: Bound<ScalarKey>, b: Bound<ScalarKey>) -> Bound<ScalarKey> {
    match (a, b) {
        (Bound::Unbounded, _) | (_, Bound::Unbounded) => Bound::Unbounded,
        (Bound::Included(x), Bound::Included(y)) => Bound::Included(if x <= y { x } else { y }),
        (Bound::Excluded(x), Bound::Excluded(y)) => Bound::Excluded(if x <= y { x } else { y }),
        (Bound::Included(x), Bound::Excluded(y)) => {
            if x <= y { Bound::Included(x) } else { Bound::Excluded(y) }
        }
        (Bound::Excluded(x), Bound::Included(y)) => {
            if y <= x { Bound::Included(y) } else { Bound::Excluded(x) }
        }
    }
}

fn max_upper(a: Bound<ScalarKey>, b: Bound<ScalarKey>) -> Bound<ScalarKey> {
    match (a, b) {
        (Bound::Unbounded, _) | (_, Bound::Unbounded) => Bound::Unbounded,
        (Bound::Included(x), Bound::Included(y)) => Bound::Included(if x >= y { x } else { y }),
        (Bound::Excluded(x), Bound::Excluded(y)) => Bound::Excluded(if x >= y { x } else { y }),
        (Bound::Included(x), Bound::Excluded(y)) => {
            if x >= y { Bound::Included(x) } else { Bound::Excluded(y) }
        }
        (Bound::Excluded(x), Bound::Included(y)) => {
            if y >= x { Bound::Included(y) } else { Bound::Excluded(x) }
        }
    }
}
```

> **Gotcha — why `bounds_non_empty` is critical:** `std::collections::BTreeMap::range` (used by `Store::Memory` and `Store::Counting`) **panics** if `start > end`, `(Excluded(x), Excluded(x))`, or `(Excluded(x), Included(x))`. `SortBounds::from_range` guarantees no invalid interval can ever reach `Store::range`.

---

### Step 3: Wire `ordered_range` and `Prepared::sort_bounds` through Storage & Index

1. **`crates/core/src/storage/field.rs`:**
   - Replace `FieldIndex::ordered` (line 819) with `FieldIndex::ordered_range`:
     ```rust
     pub(super) fn ordered_range(
         &self,
         segment: usize,
         bounds: KeyBounds<'_, ScalarKey>,
     ) -> Result<Cursor<'_, ScalarKey>, Error> {
         let store = self
             .stores
             .get(segment)
             .ok_or_else(|| Error::Storage("missing dictionary in covered segment".into()))?;
         Ok(store.store.range(bounds)?)
     }
     ```
   - Add two `pub(super)` helpers in `crates/core/src/storage/field.rs` so `backend.rs` does not duplicate `posting_key` / `range_bounds` / `DOMAIN_ID`:
     ```rust
     /// Derive scalar dictionary bounds for an exact or range `Prepared::Field` probe.
     pub(super) fn field_sort_bounds(
         comparison: Comparison,
         value: &BoundValue<'_>,
         key: &std::sync::OnceLock<ScalarKey>,
         verify: bool,
     ) -> Option<super::SortBounds> {
         if verify {
             return None;
         }
         let key = key.get_or_init(|| posting_key(value));
         if key.is_container() {
             return None;
         }
         if comparison == Comparison::Eq {
             return Some(super::SortBounds::from_range(
                 Bound::Included(key.clone()),
                 Bound::Included(key.clone()),
             ));
         }
         if comparison.is_range() {
             let (low, high) = range_bounds(key, comparison);
             return Some(super::SortBounds::from_range(low.cloned(), high.cloned()));
         }
         None
     }

     /// Derive dictionary bounds for a `Prepared::TextDomain` probe on a pure `Id` index.
     ///
     /// `Relation` keys carry segment-local `target: u32` IDs and must not be bounded globally.
     pub(super) fn text_domain_sort_bounds(
         &self,
         comparison: Comparison,
         text: &str,
         universal: bool,
     ) -> Option<super::SortBounds> {
         if universal || self.domain_flags != DOMAIN_ID {
             return None;
         }
         let exact = ScalarKey::Id(text.into());
         let first = Bound::Included(ScalarKey::Id(String::new()));
         let last = Bound::Excluded(ScalarKey::Relation {
             target: 0,
             id: String::new(),
         });
         let (low, high) = match comparison {
             Comparison::Eq => (Bound::Included(exact.clone()), Bound::Included(exact)),
             Comparison::Lt => (first, Bound::Excluded(exact)),
             Comparison::Le => (first, Bound::Included(exact)),
             Comparison::Gt => (Bound::Excluded(exact), last),
             Comparison::Ge => (Bound::Included(exact), last),
             _ => return None,
         };
         Some(super::SortBounds::from_range(low, high))
     }
     ```
     **Note:** Check `Bound::cloned` (stabilized in Rust 1.77, edition 2024 has it).

2. **`crates/core/src/storage/backend.rs`:**
   - Replace `Backend::ordered` (line 115) with `Backend::ordered_range`:
     ```rust
     pub(crate) fn ordered_range(
         &self,
         segment: usize,
         bounds: super::KeyBounds<'_, ScalarKey>,
     ) -> Result<Cursor<'_, ScalarKey>, Error> {
         match self {
             Self::Field(index) => index.ordered_range(segment, bounds),
             _ => Err(Error::Storage(
                 "backend does not provide ordered reads".into(),
             )),
         }
     }
     ```
   - Add `Prepared::sort_bounds(&self) -> Option<super::SortBounds>`:
     ```rust
     /// Conservative scalar key bounds implied when this leaf evaluates to true.
     pub(crate) fn sort_bounds(&self) -> Option<super::SortBounds> {
         match self {
             Self::Field {
                 comparison,
                 value,
                 key,
                 verify,
                 ..
             } => super::field::field_sort_bounds(*comparison, value, key, *verify),
             Self::Domain {
                 ranges, universal, ..
             } => (!universal).then(|| super::SortBounds::convex_hull(ranges)),
             Self::TextDomain {
                 index,
                 comparison,
                 value,
                 universal,
             } => index.text_domain_sort_bounds(*comparison, value, *universal),
             Self::TypedPattern { .. } | Self::Modifier { .. } | Self::Text { .. } => None,
             #[cfg(test)]
             Self::Stub { .. } => None,
         }
     }
     ```

3. **`crates/core/src/index/mod.rs`:**
   - Replace `Index::ordered` (line 66) with `Index::ordered_range`:
     ```rust
     pub(crate) fn ordered_range(
         &self,
         segment: usize,
         bounds: crate::storage::KeyBounds<'_, ScalarKey>,
     ) -> Result<Cursor<'_, ScalarKey>, Error> {
         assert!(self.info.scalar_order);
         self.backend.ordered_range(segment, bounds)
     }
     ```

---

### Step 4: Derive `Plan::sort_bounds` and Store on `FileFilter`

1. **`crates/core/src/query/plan.rs`:**
   - Add `pub(super) sort_bounds: crate::storage::SortBounds` to `Plan<'query>`.
   - Add helper `derive_sort_bounds` (under 30 lines):
     ```rust
     fn derive_sort_bounds(
         sort: SortRoute,
         terms: &[PlannedTerm<'_>],
         program: &[Instruction],
     ) -> crate::storage::SortBounds {
         let sort_index = match sort {
             SortRoute::Indexed { index } | SortRoute::IndexedPrefix { index } => index,
             _ => return crate::storage::SortBounds::Unbounded,
         };
         let mut bounds = crate::storage::SortBounds::Unbounded;
         let mut depth: usize = 0;
         for instruction in program {
             match *instruction {
                 Instruction::Save => depth += 1,
                 Instruction::Complement => {
                     assert!(depth > 0);
                     depth -= 1;
                 }
                 // Only depth == 0 leaves are guaranteed top-level conjunctive (AND) filters.
                 // Leaves inside Not or Or are always wrapped in Save..Complement (depth > 0).
                 Instruction::Leaf(leaf) if depth == 0 => {
                     if let Ok((term_index, prepared)) = &terms[leaf].access
                         && *term_index == sort_index
                         && let Some(term_bounds) = prepared.sort_bounds()
                     {
                         bounds = bounds.intersect(term_bounds);
                     }
                 }
                 Instruction::Leaf(_) => {}
             }
         }
         assert_eq!(depth, 0);
         bounds
     }
     ```
   - In `plan_indexes`, compute `let sort_bounds = derive_sort_bounds(sort, &terms, &bindings.program);` and include `sort_bounds` in `Ok(Plan { ... })`.

2. **`crates/core/src/query/file_filter.rs`:**
   - Add `pub(super) sort_bounds: crate::storage::SortBounds` to `FileFilter`.
   - In `FileFilter::new_with_relations`, initialize `sort_bounds: plan.sort_bounds.clone()`.

---

### Step 5: Update `crates/core/src/query/merge.rs` (Range Seek, Skip Empty Segments, Bounded Tie-Breaking)

**File:** `crates/core/src/query/merge.rs`

1. Add `const TOPK_HEAP_MAX: usize = 4096;` under `#[cfg(feature = "file-ingestion")]` with `const _: () = assert!(TOPK_HEAP_MAX > 0);`.
2. Change `SegmentCursor::entries` from `Cursor<'index, ScalarKey>` to `Option<Cursor<'index, ScalarKey>>`.
3. Update `start_merge` to accept `bounds: &crate::storage::SortBounds`:
   - Extract `let key_bounds = bounds.as_key_bounds();`
   - For each `(segment_index, hits)` in `matches.into_iter().enumerate()`:
     - Only open a cursor when `!hits.slots.is_empty()` **and** `let Some(key_bounds) = key_bounds`:
       ```rust
       let entries = if hits.slots.is_empty() {
           None
       } else if let Some(key_bounds) = key_bounds {
           Some(index.ordered_range(segment_index, key_bounds)?)
       } else {
           None
       };
       merge.segments.push(SegmentCursor { hits, entries });
       merge.push_group(segment_index)?;
       ```
   - In `Merge::push_group`:
     ```rust
     let segment = &mut self.segments[segment_index];
     if segment.hits.slots.is_empty() {
         return Ok(());
     }
     let Some(entries) = segment.entries.as_mut() else {
         return Ok(());
     };
     ```
     (Rest of `push_group` unchanged.)

4. Thread `bounds: &crate::storage::SortBounds` through `indexed_order`, `prefix_buckets`, `visit_buckets`, and `file_page`.

5. Add `select_logical_page` under `#[cfg(feature = "file-ingestion")]` (split into two small helpers to stay well under 70 lines each):
   ```rust
   /// Select the `start..start + count` physical ordinals in logical order without sorting all hits.
   #[cfg(feature = "file-ingestion")]
   pub(super) fn select_logical_page(
       physical: impl Iterator<Item = usize>,
       total: usize,
       start: usize,
       count: usize,
       ordinal: impl Fn(usize) -> usize,
   ) -> Vec<usize> {
       assert!(count > 0);
       let end = start + count;
       assert!(end <= total);
       let page = if end <= TOPK_HEAP_MAX && end < total {
           select_logical_heap(physical, start, end, ordinal)
       } else {
           select_logical_partition(physical, total, start, end, ordinal)
       };
       assert_eq!(page.len(), count);
       page
   }

   #[cfg(feature = "file-ingestion")]
   fn select_logical_heap(
       physical: impl Iterator<Item = usize>,
       start: usize,
       end: usize,
       ordinal: impl Fn(usize) -> usize,
   ) -> Vec<usize> {
       assert!(end > 0);
       assert!(start < end);
       // Max-heap keeps the `end` smallest `(logical, physical)` pairs; root is the largest kept.
       let mut heap: BinaryHeap<(usize, usize)> = BinaryHeap::with_capacity(end);
       for phys in physical {
           let key = ordinal(phys);
           if heap.len() < end {
               heap.push((key, phys));
           } else if key < heap.peek().unwrap().0 {
               *heap.peek_mut().unwrap() = (key, phys);
           }
       }
       assert_eq!(heap.len(), end);
       let sorted = heap.into_sorted_vec();
       sorted[start..end].iter().map(|&(_, phys)| phys).collect()
   }

   #[cfg(feature = "file-ingestion")]
   fn select_logical_partition(
       physical: impl Iterator<Item = usize>,
       total: usize,
       start: usize,
       end: usize,
       ordinal: impl Fn(usize) -> usize,
   ) -> Vec<usize> {
       assert!(start < end);
       assert!(end <= total);
       let mut keyed: Vec<(usize, usize)> = Vec::with_capacity(total);
       keyed.extend(physical.map(|phys| (ordinal(phys), phys)));
       assert_eq!(keyed.len(), total);
       if end < total {
           keyed.select_nth_unstable_by_key(end - 1, |&(logical, _)| logical);
           keyed.truncate(end);
       }
       if start > 0 && end < total {
           keyed.select_nth_unstable_by_key(start, |&(logical, _)| logical);
       }
       let slice = if start > 0 && end < total {
           &mut keyed[start..end]
       } else {
           keyed.sort_unstable_by_key(|&(logical, _)| logical);
           return keyed[start..end].iter().map(|&(_, phys)| phys).collect();
       };
       slice.sort_unstable_by_key(|&(logical, _)| logical);
       slice.iter().map(|&(_, phys)| phys).collect()
   }
   ```
   *(Double-check `select_logical_partition`: when `end < total` and `start == 0`, it truncates to `end`, sorts `0..end`, and returns `0..end`. When `end < total` and `start > 0`, it partitions at `end - 1`, truncates to `end`, partitions at `start`, sorts only `start..end`, and returns `start..end`. When `end == total`, it sorts `0..total` and returns `start..end`. Every branch returns exact ascending logical order for `start..end`.)*

6. Update `merge::file_page` to accept `bounds: &crate::storage::SortBounds` and `is_monotonic: bool`:
   ```rust
   /// Resolve ties by logical input order when live segments interleave.
   #[cfg(feature = "file-ingestion")]
   #[allow(clippy::too_many_arguments)]
   pub(super) fn file_page(
       cancel: &crate::CancelToken,
       index: &Index,
       bounds: &crate::storage::SortBounds,
       matches: Vec<SegmentHits>,
       direction: SortDirection,
       is_monotonic: bool,
       ordinal: impl Fn(usize) -> usize,
       skip: usize,
       count: usize,
   ) -> Result<Vec<usize>, Error> {
       assert!(count > 0);
       let mut page = Vec::with_capacity(count);
       visit_buckets(
           cancel,
           index,
           bounds,
           matches,
           direction,
           skip,
           count,
           |ordinals, skip, take| {
               if is_monotonic {
                   // `Group::cmp` pops smaller `segment_index` first for equal keys in both
                   // ASC and DESC directions, and slots iterate ascending within each segment.
                   debug_assert!(ordinals.is_sorted_by_key(|&i| ordinal(i)));
                   page.extend_from_slice(&ordinals[skip..skip + take]);
               } else {
                   page.extend(select_logical_page(
                       ordinals.iter().copied(),
                       ordinals.len(),
                       skip,
                       take,
                       &ordinal,
                   ));
               }
           },
       )?;
       assert_eq!(page.len(), count);
       Ok(page)
   }
   ```

---

### Step 6: Update `execute.rs` and `files.rs` (`input_order_page` + Call Sites)

1. **`crates/core/src/query/execute.rs`:**
   - Line 154 (`SortRoute::Indexed { index }`):
     ```rust
     let ordinals = merge::indexed_order(
         cancel,
         &self.indexes[index],
         &plan.sort_bounds,
         matches,
         direction,
     )?;
     ```
   - Line 158 (`SortRoute::IndexedPrefix { index }`) and `prefix_ordinals`:
     - Pass `&plan.sort_bounds` into `prefix_ordinals`, which passes it to `merge::prefix_buckets(cancel, &self.indexes[index], sort_bounds, matches, sorts[0].direction, start, count)?`.

2. **`crates/core/src/query/files.rs`:**
   - Line 952 (`SortRoute::Indexed { index }`):
     ```rust
     SortRoute::Indexed { index } => merge::file_page(
         &filter.cancel,
         &self.indexes[index],
         &filter.sort_bounds,
         hits,
         query.sort[0].direction,
         self.catalog.is_monotonic(),
         |ordinal| self.catalog.ordinal(ordinal),
         start,
         count,
     )?,
     ```
   - Line 962 (`SortRoute::IndexedPrefix { index }`):
     ```rust
     let buckets = merge::prefix_buckets(
         &filter.cancel,
         &self.indexes[index],
         &filter.sort_bounds,
         hits,
         query.sort[0].direction,
         start,
         count,
     )?;
     ```
   - Replace `FileCollection::input_order_page` (lines 1029–1049) with three small, clean functions (`<= 35` lines each):
     ```rust
     fn input_order_page(
         &self,
         hits: &[SegmentHits],
         total: usize,
         start: usize,
         count: usize,
     ) -> Vec<usize> {
         assert!(count > 0);
         let end = start + count;
         assert!(end <= total);
         if self.catalog.is_monotonic() {
             let page = monotonic_input_page(hits, start, count);
             debug_assert!(page.is_sorted_by_key(|&p| self.catalog.ordinal(p)));
             return page;
         }
         let physical_len = self.catalog.physical_len();
         if total >= physical_len.div_ceil(8) {
             return self
                 .try_stream_input_page(hits, start, count, None)
                 .expect("unbounded stream collects full page");
         }
         // Estimate probes needed to find `end` matches when walking logical catalog order.
         let expected_probes = (end as u128).saturating_mul(physical_len as u128) / (total as u128);
         if expected_probes < (total as u128) / 2 {
             // Cap probes so late-clustered matches bail out and fall back to O(total) selection.
             let budget = (total / 2).max(end.saturating_mul(4)).min(physical_len);
             if let Some(page) = self.try_stream_input_page(hits, start, count, Some(budget)) {
                 return page;
             }
         }
         merge::select_logical_page(
             super::execute::input_order(hits),
             total,
             start,
             count,
             |ordinal| self.catalog.ordinal(ordinal),
         )
     }

     fn try_stream_input_page(
         &self,
         hits: &[SegmentHits],
         start: usize,
         count: usize,
         budget: Option<usize>,
     ) -> Option<Vec<usize>> {
         assert!(count > 0);
         let mut page = Vec::with_capacity(count);
         let mut skipped = 0usize;
         for (step, (physical, handle)) in self.catalog.input_record_handles().enumerate() {
             if budget.is_some_and(|limit| step >= limit) {
                 return None;
             }
             if !hits[handle.segment].slots.contains(handle.slot) {
                 continue;
             }
             if skipped < start {
                 skipped += 1;
                 continue;
             }
             page.push(physical);
             if page.len() == count {
                 return Some(page);
             }
         }
         assert_eq!(page.len(), count);
         Some(page)
     }
     ```
     And free function `monotonic_input_page` in `files.rs`:
     ```rust
     fn monotonic_input_page(hits: &[SegmentHits], start: usize, count: usize) -> Vec<usize> {
         assert!(count > 0);
         let mut page = Vec::with_capacity(count);
         let mut skip = start;
         for seg in hits {
             let len = seg.slots.len() as usize;
             if skip >= len {
                 skip -= len;
                 continue;
             }
             for slot in seg.slots.iter().skip(skip) {
                 page.push(seg.segment.ordinal(slot));
                 if page.len() == count {
                     return page;
                 }
             }
             skip = 0;
         }
         assert_eq!(page.len(), count);
         page
     }
     ```

---

## 3. Explicit Test Matrix (All in `.test.rs` Files)

Add unit and integration tests covering every branch and edge case. Do **not** skip any item below:

1. **`crates/core/src/storage/storage.test.rs` — `SortBounds` unit tests:**
   - `sort_bounds_intersect_and_empty`:
     - `Unbounded ∩ Range` = `Range`
     - `[10, 20) ∩ [15, 25]` = `[15, 20)`
     - `[10, 20) ∩ [20, 30]` = `Empty`
     - `(10, 20) ∩ [10, 10]` = `Empty`
     - `(10, 10)` via `from_range` = `Empty` (must never produce `Range` that panics `BTreeMap::range`)
     - `(Included(10), Excluded(10))` and `(Excluded(10), Included(10))` = `Empty`
     - `(Included(10), Included(10))` = `Range { Included(10), Included(10) }`
     - `Included(x)` vs `Excluded(x)` tie in `max_lower` picks `Excluded(x)`; in `min_upper` picks `Excluded(x)`.
   - `sort_bounds_convex_hull`:
     - Empty slice => `Empty`
     - Disjoint intervals `[1, 3]` and `[10, 20)` => `[1, 20)`
     - Unbounded endpoints preserved correctly.

2. **`crates/core/src/query/query.test.rs` — Range-bounded indexed sort tests (resident `Collection`):**
   - `indexed_sort_range_bounds_skip_out_of_range_keys`:
     - Build a collection with 1,000 numeric records (`0..1000`) using `Store::counting()` (or `FieldBackend::Flat` + `Store::counting()` test helper).
     - Query `n >= 400 && n < 410 SORT BY n ASC LIMIT 5` and `SORT BY n DESC LIMIT 5`.
     - Verify exact results AND assert `Store::take_visits()` visited only the ~10 in-range keys (not 400+ keys!).
   - `indexed_sort_bounds_soundness_matrix`:
     - Compare `Collection::execute` results against a brute-force reference for all of:
       - `n = 42 SORT BY n ASC` / `DESC`
       - `n > 10 && n <= 20 SORT BY n ASC` / `DESC`
       - `n > 20 && n < 10 SORT BY n ASC` (contradictory empty range — must return 0 hits without panicking on `FieldBackend::Memory` or `FieldBackend::Flat`)
       - `n < 5 || n > 990 SORT BY n ASC` (`OR` must NOT tighten bounds)
       - `!(n >= 10 && n <= 20) SORT BY n ASC` (`NOT` must NOT tighten bounds)
       - `n:null = true SORT BY n ASC` (modifier must NOT drop missing rows)
       - `n = null SORT BY n ASC` (exact `Null` match)
       - Compound sort `SortRoute::IndexedPrefix` (`n >= 10 && n <= 20 SORT BY n ASC, label DESC`)
       - Typed domain fields (`Date`, `Datetime`, `Time`, `Ip`, `Id`, and `Relation` — verify `Relation` still sorts accurately with multiple segments and distinct target intern tables).
       - Mixed-type field (numbers + strings + nulls + missing) with `n >= 10 SORT BY n ASC`.

3. **`crates/core/src/ingestion/files/files.test.rs` — `FileOrder::is_monotonic`, `input_order_page`, and `merge::file_page` tests:**
   - `file_order_monotonic_detection`:
     - Ordered discovery (`sender.ordered`) with `path_order = true` => `catalog.is_monotonic() == true`.
     - Reverse-ordered discovery with `path_order = true` => `catalog.is_monotonic() == false`.
     - `remove_file` (tombstone only) on a monotonic build => `catalog.is_monotonic()` stays `true`, and `input_order_page` skips tombstoned records identically to full sort.
     - `apply_changes` updating an early file (appending a new segment at the tail) => `catalog.is_monotonic() == false`.
     - Multi-record files (e.g., 3 records per file) in both monotonic and non-monotonic orderings.
   - `input_order_page_matches_full_sort_oracle`:
     - Test ALL 4 internal paths of `input_order_page` against a reference full-sort over `catalog.ordinal(p)`:
       1. Monotonic fast path (`is_monotonic == true`) with `offset = 0`, `offset > 0` spanning multiple segments, `limit = 1`, `limit = 50`, `limit = None`, and tombstones.
       2. Non-monotonic high-density streaming (`total >= N / 8`).
       3. Non-monotonic mid-selectivity budgeted streaming (succeeds within budget) AND **adversarial late-clustered hits** (all matches in the final 5% of logical path order so `try_stream_input_page` exhausts `budget` and falls back to `select_logical_page`).
       4. Non-monotonic `select_logical_heap` (`end <= 4096`) and `select_logical_partition` (`end > 4096`, both `start == 0` and `start > 0`, and `end == total`).
   - `indexed_sort_file_page_large_tie_bucket`:
     - Build a multi-segment `FileCollection` with large equal-key tie groups (e.g., 5,000 rows sharing `group = 1`), both monotonic and non-monotonic (post-delta update), testing `SORT BY group ASC LIMIT 25 OFFSET 10` and `SORT BY group DESC LIMIT 25 OFFSET 10`, verifying exact logical tie order against full sort.
   - `indexed_sort_range_seek_on_file_collection`:
     - Multi-segment `FileCollection` (both `build` and `save`/`open` `mmap`) running `x >= 100 && x < 200 SORT BY x ASC LIMIT 20 OFFSET 5` and `DESC`, verifying exact count, exact page, and zero scan files opened.

---

## 4. Mandatory Validation & Benchmark Commands

Run all commands in the integration worktree (`../obj-integration-bounded-page-selection`) with `--locked --offline`:

### A. Formatting, Lint, and Full Test Suite
```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test -p obj-core --no-default-features --locked --offline
cargo test --workspace --doc --all-features --locked --offline
```

### B. Benchmarks (Base vs. Integration on the Same Host & Fixture)
1. **Musenalm 150-query release benchmark** (compare median of 3 warm runs against base commit):
   ```bash
   cargo build --release --locked --offline -p obj-loader-json --example bench_musenalm_json
   ./target/release/examples/bench_musenalm_json --legacy-only
   ```
   - Verify 150/150 `count_ok` and `page_size_ok`.
   - Record before/after times for `Q050`, `Q051`, `Q052`, `Q053`, `Q054`, `Q055`, `Q056`, `Q134`–`Q136`, `Q139`, and `query_pass_ms`.
2. **Amazon Reviews 1M-file benchmark** (compare base vs. integration):
   ```bash
   cargo build --release --locked --offline -p obj-loader-json --example bench_amazon_reviews
   ./target/release/examples/bench_amazon_reviews --ram-queries --no-fts
   ```
   - Record before/after latency for `eq_rating_5`, `range_upvotes_ge_10`, `compound_rating5_upvotes_ge_5`, `sorted_top50_upvotes_desc`, plus a quick check of mid-selectivity `rating = 1..4` (`limit = 50`, `Locator`) confirming the ~6.2 ms cliff is eliminated.

---

## 5. Non-Goals (Do Not Change)

- Do **not** alter `QuerySummary` / `FileQuerySummary` exact `total` semantics.
- Do **not** change any on-disk `.idx` or `manifest.bin` format.
- Do **not** modify `docs/human/`.
- Do **not** add external crate dependencies.

## Implementation report

Completed `bounded-page-selection` on 2026-12-02. Base `7c32ea504c`, implementation
`ce785ff0f1`, branch `integration/bounded-page-selection`. Worktree
`/home/simon/source/obj-integration-bounded-page-selection` is retained for merge review.
One agent implemented and validated the change directly on the integration branch.

### Changes

The catalog computes physical monotonicity once per snapshot. Monotonic input pages skip whole
segments by hit count. Other pages can stream in logical order, with a probe budget for sparse
queries, or select by logical ordinal using a bounded heap or partition. Indexed file sort ties
reuse this selection and preserve ascending logical order in either sort direction.

For indexed sorts and indexed sort prefixes, the planner intersects validated scalar bounds from
top-level conjunctions on the primary sort index. The merge opens range cursors on segments
with hits. Tests compare output with full-sort and scan oracles across offsets, tombstones,
updates, typed fields, missing keys, mixed types, compound sorts and mmap reopen. A counting
dictionary test isolates the sort reads from predicate evaluation on 1,000 numeric keys and
requires 5–10 sort visits for a five-row page in either direction.

### Validation

| Command | Outcome |
| --- | --- |
| `cargo fmt --all --check` | Passed |
| `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings` | Passed |
| `cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings` | Passed |
| `cargo test --workspace --all-targets --all-features --locked --offline` | 408 passed |
| `cargo test -p obj-core --no-default-features --locked --offline` | 172 unit tests and 2 doctests passed |
| `cargo test --workspace --doc --all-features --locked --offline` | 6 passed |

### Benchmarks

Both revisions used the same i9-13900K host, Linux 7.3.3, Rust 1.100.0,
release builds, and warm filesystem cache. Commands ran from the integration worktree.

```sh
cargo build --release --locked --offline -p obj-loader-json --example bench_musenalm_json
./target/release/examples/bench_musenalm_json --legacy-only
cargo build --release --locked --offline -p obj-loader-json --example bench_amazon_reviews
./target/release/examples/bench_amazon_reviews --ram-queries --no-fts
```

Musenalm results are medians of three timed runs after a warm-up for each revision. Runs
were paired by revision. Every run passed both count and page-size checks for all 150 queries.

| Musenalm | Base ms | Integration ms |
| --- | ---: | ---: |
| query_pass_ms | 665.2676 | 662.4448 |
| Q050 | 0.0441 | 0.0550 |
| Q051 | 0.1940 | 0.2311 |
| Q052 | 1.9568 | 1.9079 |
| Q053 | 0.2968 | 0.3040 |
| Q054 | 1.5832 | 1.5198 |
| Q055 | 1.3391 | 1.2890 |
| Q056 | 1.1084 | 0.0547 |
| Q134 | 1.6624 | 1.6082 |
| Q135 | 1.8313 | 1.8088 |
| Q136 | 1.9801 | 1.8944 |
| Q139 | 0.1548 | 0.1606 |

Amazon used the same 1,000,000 review files with FTS disabled and Locator delivery.
Each table entry is the median of three runs of the stock benchmark.

| Amazon query | Base ms | Integration ms |
| --- | ---: | ---: |
| eq_rating_5 | 0.2075 | 0.2001 |
| range_upvotes_ge_10 | 3.8307 | 1.2006 |
| compound_rating5_upvotes_ge_5 | 5.0723 | 1.4391 |
| sorted_top50_upvotes_desc | 0.2306 | 0.1553 |

A temporary driver reused the Amazon example's loader, index settings and runtime. It issued
`rating = 1` through `rating = 4` with a 50-row Locator page. The single-client measurement
cycled through the ratings 101 times and discarded the first cycle. For the concurrent
measurement, 16 clients shared one built collection, warmed up five times each per rating,
then synchronized and ran 100 timed queries each. Every concurrent request returned 50 rows
with zero scan files opened.

| Rating | Base p50 ms, 1 client | Integration p50 ms, 1 client | Base p50 ms, 16 clients | Integration p50 ms, 16 clients |
| --- | ---: | ---: | ---: | ---: |
| 1 | 7.3481 | 0.2447 | 8.9701 | 0.2611 |
| 2 | 4.8908 | 0.2311 | 5.3481 | 0.2499 |
| 3 | 7.7297 | 0.2355 | 9.2000 | 0.2481 |
| 4 | 0.1748 | 0.1125 | 0.1679 | 0.1310 |

The mid-selectivity latency drop reproduced with both one and 16 clients. Individual short
queries varied between runs. An earlier paired Musenalm series measured 673.5 ms on base and
729.6 ms on integration for the full pass. The table above repeats that comparison with other
task validation and build jobs finished. Q056 improved in both series.

All requested checks ran. The integration branch is ready for merge. No subordinate worktrees
or open task issues remain.

### Full 480-query Musenalm validation

On 2026-12-02, the default release command
`./target/release/examples/bench_musenalm_json` ran Q001–Q480 on base
`7c32ea504c` and integration `eab2a4759a`. Each revision had one warm-up and three
timed runs, alternating base and integration. All 480 IDs were present exactly once in
every run. All counts matched their recorded expectations, and all applicable page-size,
zero-scan and evidence checks passed.

| Query pass | Base median ms | Integration median ms |
| --- | ---: | ---: |
| Q001–Q150 | 672.22 | 664.86 |
| Q151–Q480 | 1416.27 | 1438.77 |
| All 480 | 2105.88 | 2102.80 |

The combined timing is the median of each run’s two query-pass times added together.
It excludes setup, index builds and ancillary benchmark cases.
