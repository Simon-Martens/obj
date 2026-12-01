# Task: Native Case-Insensitive Field Contains (`~i`) & Multi-Key `Sort` with Indexed Primary Prefix

- **Task ID:** `native-compound-sort-and-case-insensitive-contains`
- **Target Integration Branch:** `integration/native-compound-sort-and-case-insensitive-contains`
- **Target Integration Worktree:** `../obj-integration-native-compound-sort-and-case-insensitive-contains`
- **Base Revision:** `755529fc83` (`main`, after Tasks 1 & 2)
- **Status:** Pending user authorization to start

---

## 1. Problem & Motivation

After Task 1 (exact Unicode code points) and Task 2 (FTS pre-filtering for unindexed string predicates), two clusters of client-side workarounds remain near the top of the 150-query Musenalm benchmark (`1,295.5 ms` total):

1. **Client-side case-insensitive field contains (`~48 ms` across 5 queries):**
   - `Q072` (`entries`, `preferred_title:lower ~ "TASCHENBUCH"`): **23.39 ms** (`client filter`, 2,251 files)
   - `Q077` (`contents`, `preferred_title:lower ~ "FRÜHLING"`): **11.89 ms** (`client filter`, 2,012 files)
   - `Q070` (`agents`, `name:folded ~ "GOETHE"`): **6.23 ms** (`client filter`, 579 files)
   - `Q067` (`agents`, `name:lower ~ "goethe"`): **6.21 ms** (`client filter`, 579 files)
   - `Q063` (`places`, `name:lower ~ "LEIPZIG"`): **0.30 ms** (`client filter`, 1 file)
   - **Why slow:** `obj-core` only supports `CaseSensitivity` on `Term::Fts`, not on field `Contains` (`~`). The benchmark harness therefore has to request `FileDelivery::Bytes` for every FTS candidate and re-parse JSON single-threaded on the client.
   - **Fix (Part 1):** Add native case-insensitive field contains (`Comparison::ContainsInsensitive` / `Comparison::NotContainsInsensitive`, filter syntax `~i` / `!~i` / `?~i` / `?!~i`) using the same Unicode full non-Turkic case folding as `Term::Fts`, automatically pre-filtered via `TextIndex` folded bigrams (`AccessRoute::Candidates`, `verify: true`) and verified in parallel inside `scan()`.

2. **Client-side compound sorting (`~72 ms` across 3 JSON-field queries):**
   - `Q131` (`entries`, `year >= 1800 && year < 1850 ; SORT year ASC, preferred_title ASC ; LIMIT 50`): **36.04 ms** (`client compound sort`, **3,308** delivery file opens!)
   - `Q132` (`entries`, `year >= 1800 && year < 1850 ; SORT year DESC, preferred_title ASC ; LIMIT 50`): **34.98 ms** (`client compound sort`, **3,308** delivery file opens!)
   - `Q133` (`contents`, `entry = "00fx8ln651na0e3" ; SORT numbering ASC, preferred_title ASC ; LIMIT 50`): **0.69 ms** (`client compound sort`, **81** delivery file opens!)
   - **Why slow:** `Query.sort` is currently `Option<Sort>` (single key only). Multi-key sorts fall back to delivering **all** matching payloads to the client sequentially (`3,308` files for `Q131`/`Q132`!) just to return `LIMIT 50`, even though the primary sort key (`year` / `numbering`) is **already indexed**!
   - **Fix (Part 2):** Upgrade `Query.sort` from `Option<Sort>` to `Vec<Sort>` (`SORT BY a ASC, b DESC`), add `SortRoute::IndexedPrefix { index: usize }`, and stream equal-primary-key buckets from the primary index so **only tied buckets overlapping `[offset..offset + limit]`** are opened in one batched parallel scan to extract tie-breaker keys `sort[1..]`!
   - Expected effect: `Q131` & `Q132` drop from **3,308** file opens / **35–36 ms** to **~60–100** file opens / **~0.5–1 ms** (**~40–70× faster!**); `Q133` drops from **81** opens to near **0** (singleton `numbering` buckets have no tie to break!).

**Zero index format or persistence changes** are needed for either Part 1 or Part 2.

---

## 2. Scope & Hard Constraints

Before starting, read and follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.

### In scope
- **Part 1 (Case-insensitive field contains):**
  - `Comparison::ContainsInsensitive` and `Comparison::NotContainsInsensitive` in `crates/core/src/query/mod.rs` and `term.rs`.
  - Filter parser operators `~i`, `!~i`, `?~i`, `?!~i` in `crates/core/src/query/parser.rs`.
  - Case-folded `Pattern` evaluation in `crates/core/src/query/predicate.rs` (reusing the caller's `folded: &mut String` scratch buffer — zero heap allocations per record!).
  - Folded-bigram-only FTS candidate pre-filtering for `ContainsInsensitive` in `crates/core/src/storage/text.rs`.
  - Wiring `Q063`, `Q067`, `Q070`, `Q072`, `Q077` natively in `crates/loader-json/examples/bench_musenalm_json/main.rs` and removing `Filter::Text` from `adapter.rs`.
- **Part 2 (Multi-key `Sort` with `IndexedPrefix`):**
  - Changing `Query.sort` from `Option<Sort>` to `Vec<Sort>` (with backwards-compatible `serde::Deserialize` accepting `null`, a single `Sort` object, or a `Vec<Sort>` array).
  - Comma-separated `SORT BY <path> [ASC|DESC], <path> [ASC|DESC], ...` in `crates/core/src/query/parser.rs`.
  - Adding `SortRoute::IndexedPrefix { index: usize }` in `crates/core/src/diagnostics.rs` and planning it in `crates/core/src/query/plan.rs`.
  - Implementing multi-key `Computed` sort AND `IndexedPrefix` bucketed tie-breaking in both in-memory `Collection` (`sort.rs`, `merge.rs`, `execute.rs`) and `FileCollection` (`merge.rs`, `file_filter.rs`, `files.rs`, `ingestion/files/scan.rs`).
  - Updating `crates/cli/` (`args.rs`, `runner.rs`, `output.rs`, `tui/app.rs`, `tui/view.rs`) and `crates/loader-json/examples/` (`bench_amazon_reviews.rs`, `bench_musenalm_json/main.rs`) for `Query.sort: Vec<Sort>` and `SortRoute::IndexedPrefix`.
  - Routing `Q131`, `Q132`, `Q133` natively in `bench_musenalm_json` (leaving `Q127`, which sorts on `@file.size`, in `adapter.rs`).
- Comprehensive tests in `.test.rs` files + full workspace validation & Musenalm before/after benchmarks.

### Out of scope (do NOT do these)
- **Do NOT** change on-disk segment/manifest/tombstone persistence formats (`persist.rs`).
- **Do NOT** add case-insensitive equality (`=i`) — only `~i` / `!~i` (`ContainsInsensitive` / `NotContainsInsensitive`).
- **Do NOT** try to route `@file.size` (`Q127`) natively in `obj-core` — file-metadata sorting stays in `bench_musenalm_json/adapter.rs`.
- **Do NOT** add new external crate dependencies or `unsafe` blocks.
- **Do NOT** edit `docs/human/` or commit directly to `main`.

---

## 3. Recommended Commit Sequence

Implement in two clean, independently testable commits on `integration/native-compound-sort-and-case-insensitive-contains` (push after each commit per `docs/ai/README.md`):

1. **Commit 1:** Part 1 — Native case-insensitive field contains (`~i` / `!~i`) + `TextIndex` pre-filtering + `bench_musenalm_json` routing for `Q063`/`Q067`/`Q070`/`Q072`/`Q077` + tests.
2. **Commit 2:** Part 2 — Native multi-key `Sort` (`Vec<Sort>`) + `SortRoute::IndexedPrefix` + `obj-cli` & `bench_musenalm_json` routing for `Q131`/`Q132`/`Q133` + tests.
3. **Commit 3:** Final benchmark data & completed task report moved to `docs/ai/done/native-compound-sort-and-case-insensitive-contains.md`.

---

## 4. Detailed Step-by-Step Plan — Part 1: Native Case-Insensitive Field Contains

### Step 1.1: Extend `Comparison` in `crates/core/src/query/mod.rs` and `term.rs`

1. In `crates/core/src/query/mod.rs` (lines 25–35), add two variants to `Comparison`:
   ```rust
   pub enum Comparison {
       Eq,
       Ne,
       Lt,
       Le,
       Gt,
       Ge,
       Contains,
       NotContains,
       ContainsInsensitive,
       NotContainsInsensitive,
   }
   ```
2. In `crates/core/src/query/term.rs` (lines 76–95), update `Comparison` helper methods:
   ```rust
   impl Comparison {
       pub(crate) fn is_contains(self) -> bool {
           matches!(
               self,
               Self::Contains
                   | Self::NotContains
                   | Self::ContainsInsensitive
                   | Self::NotContainsInsensitive
           )
       }

       pub(crate) fn is_positive_contains(self) -> bool {
           matches!(self, Self::Contains | Self::ContainsInsensitive)
       }

       pub(crate) fn contains_case(self) -> super::CaseSensitivity {
           match self {
               Self::ContainsInsensitive | Self::NotContainsInsensitive => {
                   super::CaseSensitivity::Insensitive
               }
               _ => super::CaseSensitivity::Sensitive,
           }
       }

       pub(crate) fn is_range(self) -> bool {
           matches!(self, Self::Lt | Self::Le | Self::Gt | Self::Ge)
       }
       // matches_order unchanged
   }
   ```
3. In `BoundValue::new` (`crates/core/src/query/term.rs:54-62`):
   - When `comparison.is_contains()`, pass `comparison.contains_case()` to `Pattern::new(s, comparison.contains_case())`.
4. In `BoundTerm::matches` (`crates/core/src/query/term.rs:45-50`):
   - Forward `folded: &mut String` to `p.matches(record, folded)` (already passed into `BoundTerm::matches`!).

---

### Step 1.2: Parse `~i`, `!~i`, `?~i`, `?!~i` in `crates/core/src/query/parser.rs`

In `crates/core/src/query/parser.rs` (lines 238–263):
- Keep the `?` quantifier prefix check unchanged (`?~i` → `Quantifier::Any` + `ContainsInsensitive`; `?!~i` → `Quantifier::Any` + `NotContainsInsensitive`).
- **CRITICAL TOKEN-BOUNDARY GUARD:** Match `!~i` and `~i` **before** `!~` and `~`, **ONLY** when the character immediately following `i` is NOT an identifier/field character (so `name ~ item` still parses as `name` `~` field `item`, while `name ~i "goethe"`, `name ~i"goethe"`, `name ~i 'goethe'`, `name ~i $p`, and `name ~i other_field` all parse cleanly!).
  - Specifically, add a small helper on `Parser`:
    ```rust
    /// Match a keyword-suffixed operator such as `~i` or `!~i` only at a token boundary
    /// so `field ~ item` is never misparsed as `field ~i tem`.
    fn eat_word_op(&mut self, token: &str) -> bool {
        let rest = self.rest();
        if !rest.starts_with(token) {
            return false;
        }
        let after = rest[token.len()..].chars().next();
        if after.is_some_and(|ch| ch.is_alphanumeric() || ch == '_' || ch == '.') {
            return false;
        }
        self.pos += token.len();
        true
    }
    ```
  - Check `self.eat_word_op("!~i")` → `NotContainsInsensitive` and `self.eat_word_op("~i")` → `ContainsInsensitive` before falling back to the existing `["!=", "!~", "<=", ">=", "=", "<", ">", "~"]` table.
  - Because `comparison.is_contains()` is `true`, `self.operand(comparison.is_contains())` automatically preserves `\%` / `\\` pattern escaping!
- Update the crate doc comment in `crates/core/src/lib.rs` (around line 35) to mention `~i` and `!~i`.

---

### Step 1.3: Case-folded `Pattern` evaluation in `crates/core/src/query/predicate.rs`

1. Update `Pattern` (`crates/core/src/query/predicate.rs:6-41`):
   ```rust
   /// Ordered literal fragments of a substring pattern. Only unescaped % is special.
   /// When `case == CaseSensitivity::Insensitive`, every fragment is pre-folded with
   /// Unicode full non-Turkic case folding.
   pub(crate) struct Pattern {
       parts: Vec<String>,
       case: CaseSensitivity,
   }
   ```
   - In `Pattern::new(pattern: &str, case: CaseSensitivity) -> Self`:
     - Parse `%` / `\%` / `\\` into raw non-empty fragments exactly as before.
     - If `case == CaseSensitivity::Insensitive`: fold each raw fragment in place using `crate::query::text::fold_into(&raw, &mut folded_frag)` (note: every non-empty raw fragment folds to a non-empty folded fragment!).
     - Assert `parts.iter().all(|p| !p.is_empty())`.
   - Expose:
     - `pub(crate) fn parts(&self) -> &[String] { &self.parts }`
     - `pub(crate) fn case(&self) -> CaseSensitivity { self.case }`
   - Add `pub(super) fn matches_folded(&self, text: &str, scratch: &mut String) -> bool`:
     ```rust
     match self.case {
         CaseSensitivity::Sensitive => self.matches(text),
         CaseSensitivity::Insensitive => {
             crate::query::text::fold_into(text, scratch);
             self.matches(scratch)
         }
     }
     ```
2. Thread `folded: &mut String` through `Predicate::matches`, `Predicate::fields`, `Predicate::compare_paths`, `event_matches`, and `compare_fields`:
   - In `event_matches`:
     ```rust
     (Event::Text(text), BoundValue::Pattern(pattern)) => {
         return Ok(pattern.matches_folded(text, folded) == comparison.is_positive_contains());
     }
     ```
     *(Notice: previously line 249 checked `== (comparison == Comparison::Contains)` — replacing that with `== comparison.is_positive_contains()` handles BOTH `Contains`/`NotContains` and `ContainsInsensitive`/`NotContainsInsensitive`!)*
   - In `compare_fields` (line 277):
     ```rust
     Event::Text(text) if comparison.is_contains() => {
         BoundValue::Pattern(Pattern::new(text, comparison.contains_case()))
     }
     ```
   - Verify `Predicate::matches` line 154 (`Ok(state.present && result && state.count != 0)`) still applies identically (non-empty `All`!).

---

### Step 1.4: Pre-filter `ContainsInsensitive` with folded bigrams in `crates/core/src/storage/text.rs`

1. Update `TextSource<'a>` in `crates/core/src/storage/text.rs`:
   ```rust
   /// Source text used by `TextIndex` to build bigram and exact code-point probes.
   pub(crate) enum TextSource<'a> {
       /// Whole-record FTS needle (case-sensitive or case-insensitive).
       Fts(&'a Needle<'a>),
       /// Non-empty case-sensitive string literal from an `=` / `?=` predicate.
       ExactText(&'a str),
       /// Non-empty literal fragments from a case-sensitive `~` / `?~` pattern.
       Pattern(&'a [String]),
       /// Pre-folded literal fragments from a case-insensitive `~i` / `?~i` pattern
       /// (at least one fragment has `len() >= 2` UTF-8 bytes).
       FoldedPattern(&'a [String]),
   }
   ```
2. In `TextIndex::prepare` (`BoundTerm::Predicate(p)` arm):
   - Add:
     ```rust
     (Comparison::ContainsInsensitive, Some(BoundValue::Pattern(pattern)))
         if pattern.parts().iter().any(|part| part.len() >= 2) =>
     {
         TextSource::FoldedPattern(pattern.parts())
     }
     ```
   - **CRITICAL INVARIANTS:**
     - `NotContainsInsensitive` (`!~i`, `?!~i`) MUST NOT be pre-filtered (same reason as `!~`: missing/non-string fields differ from negation).
     - `FoldedPattern` MUST ONLY be accepted if at least one pre-folded fragment has `part.len() >= 2` UTF-8 bytes! If all fragments are 1 ASCII byte (e.g. `name ~i "a"` or `name ~i "a%b"`), there are **zero** folded bigrams and we have **no** folded unigrams, so it must return `Err(ScanReason::UnsupportedComparison)` (which `choose_access` ignores, leaving `Scan(UnindexedPath)`).
     - `verify` MUST be `true` (`AccessRoute::Candidates`).
3. In `TextSource::probe`:
   - For `Self::FoldedPattern(parts)`:
     ```rust
     Self::FoldedPattern(parts) => {
         let mut grams = Vec::new();
         for part in *parts {
             if part.len() >= 2 {
                 grams.extend(bigram::query_keys(part));
             }
         }
         grams.sort_unstable();
         grams.dedup();
         assert!(!grams.is_empty());
         TextProbe {
             grams,
             codepoints: Vec::new(),
         }
     }
     ```
     - **CRITICAL:** `codepoints` MUST be empty (`Vec::new()`) for `FoldedPattern` because the code-point channel is unfolded/case-sensitive! Using unfolded code points on `~i` would cause false negatives (e.g. `"GOETHE"` would miss `"Goethe"`!).
     - Note that `part` in `Pattern` is ALREADY case-folded, so `bigram::query_keys(part)` produces the exact folded `Adjacent` and `SkipOne` `Gram`s without double-folding!

---

### Step 1.5: Wire `Q063`, `Q067`, `Q070`, `Q072`, `Q077` natively in `bench_musenalm_json`

**Files:** `crates/loader-json/examples/bench_musenalm_json/main.rs`, `crates/loader-json/examples/bench_musenalm_json/adapter.rs`

1. In `manifest_filter` (`main.rs:147-175`), add native filter translations:
   ```rust
   "Q063" => Some(r#"name ~i "LEIPZIG""#),
   "Q067" => Some(r#"name ~i "goethe""#),
   "Q070" => Some(r#"name ~i "GOETHE""#),
   "Q072" => Some(r#"preferred_title ~i "TASCHENBUCH""#),
   "Q077" => Some(r#"preferred_title ~i "FRÜHLING""#),
   ```
2. In `adapter.rs`, remove `Filter::Text` (and its unused `TextFinder`/`scan_bytes`/`CaseSensitivity` imports) and remove the `"Q063" | "Q067" | "Q070" | "Q072" | "Q077"` arms from `Filter::for_case` — leaving only `Filter::Metadata` for `Q109`, `Q111`, `Q119`, `Q124`, `Q149`.
3. In `main.rs::prepare` (lines 183–188), remove the now-obsolete `if let Some(adapter::Filter::Text { needle, .. }) = post` block!

---

## 5. Detailed Step-by-Step Plan — Part 2: Native Multi-Key `Sort` with `IndexedPrefix`

### Step 2.1: Upgrade `Query.sort` to `Vec<Sort>` and add `SortRoute::IndexedPrefix`

1. **`crates/core/src/query/mod.rs`:**
   - Change `Query`:
     ```rust
     pub struct Query<'a> {
         pub terms: Vec<Term<'a>>,
         #[serde(default, deserialize_with = "deserialize_sort")]
         pub sort: Vec<Sort>,
         pub offset: u64,
         pub limit: Option<u64>,
     }
     ```
   - Implement `deserialize_sort` so JSON `"sort": null`, `"sort": {"path": ..., "direction": ...}`, and `"sort": [{...}, {...}]` all deserialize cleanly:
     ```rust
     fn deserialize_sort<'de, D>(deserializer: D) -> Result<Vec<Sort>, D::Error>
     where
         D: serde::Deserializer<'de>,
     {
         #[derive(serde::Deserialize)]
         #[serde(untagged)]
         enum OneOrMany {
             One(Sort),
             Many(Vec<Sort>),
         }
         match Option::<OneOrMany>::deserialize(deserializer)? {
             None => Ok(Vec::new()),
             Some(OneOrMany::One(sort)) => Ok(vec![sort]),
             Some(OneOrMany::Many(sorts)) => Ok(sorts),
         }
     }
     ```
   - Update doc comments on `Sort` and `Query::parse` / `parse_with` to mention comma-separated `SORT BY <path> [ASC|DESC], ...`.
2. **`crates/core/src/diagnostics.rs`:**
   - Update `SortRoute`:
     ```rust
     /// How exact matches will be ordered before paging.
     #[derive(Clone, Copy, Debug, Eq, PartialEq)]
     pub enum SortRoute {
         InputOrder,
         Indexed { index: usize },
         /// Primary key streams from an index; tie-breaker keys are computed on demand
         /// only for equal-primary buckets overlapping the requested page.
         IndexedPrefix { index: usize },
         Computed,
     }
     ```

---

### Step 2.2: Parse comma-separated `SORT BY` clauses in `crates/core/src/query/parser.rs`

1. Replace `sort_clause()` return in `parse_query_with` (lines 48–62) with `sort_clauses() -> Result<Vec<Sort>, Error>`:
   ```rust
   /// Parse one or more comma-separated `<path> [ASC|DESC]` keys after `SORT BY`.
   fn sort_clauses(&mut self) -> Result<Vec<Sort>, Error> {
       let mut clauses = vec![self.sort_clause()?];
       loop {
           self.space();
           if !self.eat(",") {
               break;
           }
           self.space();
           clauses.push(self.sort_clause()?);
       }
       assert!(!clauses.is_empty());
       Ok(clauses)
   }
   ```
2. When no `SORT BY` clause is present, `sort` is `Vec::new()`.

---

### Step 2.3: Update sort planning in `crates/core/src/query/plan.rs`

1. Update `sort::validate(&query.sort)?` (`crates/core/src/query/sort.rs:49-54`) to validate **every** `Sort` in `sorts: &[Sort]` (rejecting `Error::WildcardSort` if any `sort.path.0.contains(&PathStep::Each)`).
2. In `plan_indexes` (`crates/core/src/query/plan.rs:172-181`):
   ```rust
   sort::validate(&query.sort)?;
   let sort = match query.sort.as_slice() {
       [] => SortRoute::InputOrder,
       [only] => indexes
           .iter()
           .position(|index| index.can_order(&only.path, segment_count))
           .map_or(SortRoute::Computed, |index| SortRoute::Indexed { index }),
       [first, ..] => indexes
           .iter()
           .position(|index| index.can_order(&first.path, segment_count))
           .map_or(SortRoute::Computed, |index| SortRoute::IndexedPrefix {
               index,
           }),
   };
   ```

---

### Step 2.4: Multi-key `Computed` sort & bucket tie-breaker in `crates/core/src/query/sort.rs`

1. Update `Rank`:
   ```rust
   /// Bounded sort keys and input-order tie breaker for one matched record.
   struct Rank {
       ordinal: usize,
       keys: Box<[Option<Key>]>,
   }
   ```
2. Update `rank(ordinal: usize, record: &dyn Record, sorts: &[Sort]) -> Result<Rank, Error>`:
   - Assert `!sorts.is_empty()`.
   - Allocate `let mut keys = Vec::with_capacity(sorts.len());` and extract one `Option<Key>` per `sort` in `sorts` (same `sort.path.visit` + `Error::ContainerSortKey { ordinal: ordinal as u64 }` check for every key!).
   - Return `Ok(Rank { ordinal, keys: keys.into_boxed_slice() })`.
3. Update `compare<R>(a: &Rank, b: &Rank, records: Records<'_, R>, sorts: &[Sort]) -> Result<Ordering, Error>`:
   - Assert `a.keys.len() == sorts.len() && b.keys.len() == sorts.len()`.
   - Loop `for ((ka, kb), sort) in a.keys.iter().zip(&b.keys).zip(sorts)`:
     - Compare `ka` vs `kb` (missing follows present regardless of direction; equal long `Prefix` falls back to visiting `sort` on both records via `text(...)`, just as today!).
     - Apply `sort.direction` (`Descending` reverses present comparison; missing still follows present!).
     - If `!directed.is_eq()`, return `Ok(directed)`.
   - After all keys tie, return `Ok(a.ordinal.cmp(&b.ordinal))`.
4. `computed_order<R>(records, matches, sorts: &[Sort], end: usize)`:
   - Same `WINDOW_MAX` top-k heap / full heapify logic, passing `sorts: &[Sort]` instead of `&Sort`.
   - Note: works identically for both 1 key and N keys, and also works directly on a single bucket for `SortRoute::IndexedPrefix` in in-memory `Collection`!

---

### Step 2.5: Equal-primary-key bucket streaming in `crates/core/src/query/merge.rs`

Look at `merge::file_page` (`crates/core/src/query/merge.rs:155-218`): it **already** pops equal-primary-key groups across all segments in sorted order, followed by the missing-primary-key group!

Factor out a clean shared bucket helper in `crates/core/src/query/merge.rs`:

```rust
/// One page-overlapping bucket of matching physical ordinals that all share the same
/// primary indexed key (or all lack the primary key).
pub(super) struct PrefixBucket {
    /// Matching ordinals in this equal-primary bucket.
    pub(super) ordinals: Vec<usize>,
    /// Number of entries to skip at the start of this bucket after sorting its tie-breakers.
    pub(super) skip: usize,
    /// Number of entries to take from this bucket after `skip`.
    pub(super) take: usize,
}
```

Implement `pub(super) fn prefix_buckets(index: &Index, matches: Vec<SegmentHits>, direction: SortDirection, mut skip: usize, mut count: usize) -> Result<Vec<PrefixBucket>, Error>`:
- Uses the exact same `Merge` heap loop as `file_page`:
  - Pops all segments sharing the current top `key` into `group: Vec<usize>`.
  - If `skip >= group.len()`: `skip -= group.len();` and **skip without emitting a bucket**!
  - Otherwise:
    - `let take = count.min(group.len() - skip);`
    - Push `PrefixBucket { ordinals: std::mem::take(&mut group), skip, take }`.
    - `skip = 0; count -= take;`
    - Stop as soon as `count == 0`!
  - If `count > 0` after the heap empties, collect all remaining missing-key slots across `merge.segments` into one final bucket and apply the same `skip`/`take` check!
- Notice:
  - Both `file_page` (`SortRoute::Indexed`) AND `IndexedPrefix` (in both `Collection::execute` and `FileCollection::select_page`) can share `prefix_buckets`!
  - Assert that `buckets.iter().map(|b| b.take).sum::<usize>() == original_count` (when `original_count > 0`)!
  - For `Q131` (`year >= 1800 && year < 1850`, `OFFSET 0 LIMIT 50`): `prefix_buckets` returns ONLY the `year = 1800` bucket (~60 ordinals) and stops immediately — never touching years `1801..1849`!

---

### Step 2.6: Wire `SortRoute::IndexedPrefix` in in-memory `Collection` (`crates/core/src/query/execute.rs`)

In `Collection::execute_plan` (`crates/core/src/query/execute.rs:70-91`):
- `SortRoute::InputOrder`: unchanged.
- `SortRoute::Indexed { index }`: `query.sort[0].direction` — unchanged.
- `SortRoute::IndexedPrefix { index }`:
  ```rust
  SortRoute::IndexedPrefix { index } => {
      let buckets = merge::prefix_buckets(
          &self.indexes[index],
          matches,
          query.sort[0].direction,
          start as usize,
          count as usize,
      )?;
      let mut ordered = Vec::with_capacity(count as usize);
      for bucket in buckets {
          if bucket.ordinals.len() == 1 {
              assert_eq!((bucket.skip, bucket.take), (0, 1));
              ordered.push(bucket.ordinals[0]);
          } else {
              let end = bucket.skip + bucket.take;
              let ranked = sort::computed_order(
                  self.records,
                  bucket.ordinals.into_iter(),
                  &query.sort[1..],
                  end,
              )?;
              for ordinal in ranked.skip(bucket.skip).take(bucket.take) {
                  ordered.push(ordinal?);
              }
          }
      }
      self.emit_page(0..count, total, ordered.into_iter().map(Ok), emit)
  }
  ```
  *Wait — double-check singleton `ContainerSortKey` validation on in-memory `Collection`!*
  If a bucket has `len == 1` and a record has a container at `sort[1]`, should we validate `sort[1..]` on that 1 delivered hit? Calling `sort::computed_order(self.records, bucket.ordinals.into_iter(), &query.sort[1..], 1)` on in-memory `Collection` is free (already in RAM, 1 record!) — or for `FileCollection` skipping file I/O on singleton buckets is huge for `Q133` (`81` → ~`0` file opens)! Let's keep `FileCollection` skipping file opens on singleton buckets when `!delivery.needs_bytes()`, and in `Collection` (in-memory) either validate or skip consistently — **actually, let's make BOTH consistent:** a singleton equal-primary bucket has no tie to break so secondary keys aren't needed to determine order (just like `offset >= total` skips sort key validation!). Document this explicitly in a comment and test it!
- `SortRoute::Computed`: pass `&query.sort` to `sort::computed_order(...)`.

---

### Step 2.7: Multi-key `Computed` + `IndexedPrefix` in `FileCollection` (`file_filter.rs`, `scan.rs`, `files.rs`)

1. **`crates/core/src/query/file_filter.rs`:**
   - Replace `sort: bool` on `ScanQuery` with `sort: ScanSort`:
     ```rust
     /// Which sort keys a file scan pass should extract.
     #[derive(Clone, Copy, Debug, Eq, PartialEq)]
     pub(crate) enum ScanSort {
         /// No sort keys needed.
         None,
         /// Verify filter predicates and extract all `query.sort[..]` keys.
         All,
         /// Skip filter re-evaluation (already verified matches) and extract `query.sort[1..]`.
         SuffixOnly,
     }
     ```
   - Update `ScanResult`:
     ```rust
     /// The result of checking a candidate with its optional computed ordering keys.
     pub struct ScanResult(pub(crate) Option<Result<Box<[Option<ScalarKey>]>, Error>>);
     ```
   - In `ScanQuery::evaluate_terms` (lines 270–310):
     - If `self.sort != ScanSort::SuffixOnly`: run `self.filter.expr.matches(...)` as before, returning `Ok(ScanResult(None))` on mismatch.
     - Determine `sorts`:
       ```rust
       let sorts = match self.sort {
           ScanSort::None => &[][..],
           ScanSort::All => &self.filter.query.sort[..],
           ScanSort::SuffixOnly => &self.filter.query.sort[1..],
       };
       ```
     - If `sorts.is_empty()`: return `Ok(ScanResult(Some(Ok(Box::default()))))` (zero heap allocation!).
     - Otherwise extract `Vec<Option<ScalarKey>>` of length `sorts.len()`, running the exact same `sort.path.visit` + `ScalarKey::from_value` + `ContainerSortKey` check for each `sort` in `sorts`, converting to `into_boxed_slice()`.

2. **`crates/core/src/ingestion/files/scan.rs`:**
   - Update `Verified`:
     ```rust
     pub(crate) type Verified = (usize, Result<Box<[Option<ScalarKey>]>, Error>);
     ```
   - Add multi-key comparison helper:
     ```rust
     pub(crate) fn compare_key_slices(
         a: &[Option<ScalarKey>],
         b: &[Option<ScalarKey>],
         directions: &[SortDirection],
     ) -> Ordering {
         assert_eq!(a.len(), directions.len());
         assert_eq!(b.len(), directions.len());
         for ((left, right), &dir) in a.iter().zip(b).zip(directions) {
             let ord = compare_keys(left.as_ref(), right.as_ref(), dir == SortDirection::Descending);
             if !ord.is_eq() {
                 return ord;
             }
         }
         Ordering::Equal
     }
     ```
   - Update `RetainStrategy` (`#[derive(Clone)]` instead of `Copy`):
     - `Computed { top_k: usize, directions: Arc<[SortDirection]> }`
   - Update `RetainRank::Computed`:
     - `keys: Cow<'a, [Option<ScalarKey>]>`, `logical: usize`, `directions: Arc<[SortDirection]>`
     - `Ord` calls `compare_key_slices(a.as_ref(), b.as_ref(), ad).then_with(|| i.cmp(j))`.
   - Update `ScanPass.sort: ScanSort` and `FileCollection::scan_files` parameter `sort: ScanSort` (cloning `strategy` per worker).

3. **`crates/core/src/query/files.rs`:**
   - Replace `query.sort.is_none()` assertions with `query.sort.is_empty()`.
   - In `execute`:
     - `let sort_mode = if route == SortRoute::Computed && page_possible { ScanSort::All } else { ScanSort::None };`
     - `deferred` / `pending` expansion applies only when `sort_mode == ScanSort::All` (NOT for `IndexedPrefix`!).
   - In `retain_strategy`:
     - For `SortRoute::Computed` with `Some(top_k)`: collect `directions: Arc<[SortDirection]>` from `query.sort.iter().map(|s| s.direction).collect()`.
     - For `SortRoute::IndexedPrefix`: return `RetainStrategy::Bounded` (or `None` when `!delivery.needs_bytes()`).
   - In `select_page` (`SortRoute::IndexedPrefix { index }`):
     ```rust
     SortRoute::IndexedPrefix { index } => {
         self.indexed_prefix_page(
             filter,
             index,
             hits,
             start,
             count,
             delivery,
             scan,
         )
         .await?
     }
     ```
   - Implement `indexed_prefix_page` cleanly:
     1. Call `let buckets = merge::prefix_buckets(&self.indexes[index], hits, query.sort[0].direction, start, count)?;`.
     2. Collect all ordinals belonging to tied buckets (`bucket.ordinals.len() > 1`) into `tie_ordinals: Vec<usize>`.
     3. If `!tie_ordinals.is_empty()`:
        - Choose `tie_strategy = if delivery.needs_bytes() { RetainStrategy::Bounded } else { RetainStrategy::None };`.
        - Run **ONE** parallel scan pass:
          ```rust
          let tie_scan = self
              .scan_files(
                  filter.clone(),
                  tie_ordinals,
                  ScanSort::SuffixOnly,
                  tie_strategy,
                  scan.budget_remaining(),
              )
              .await?;
          ```
        - Accumulate `scan.candidates_scanned += tie_scan.candidates_scanned`, `scan.files_opened += tie_scan.files_opened`, `scan.retained.extend(tie_scan.retained)`.
        - Build a lookup map `HashMap<usize, Box<[Option<ScalarKey>]>>` from `tie_scan.verified` (propagating any `Error::ContainerSortKey` immediately via `?`!).
     4. Assemble `page: Vec<usize>` (`Vec::with_capacity(count)`):
        - Extract `suffix_dirs: Vec<SortDirection> = query.sort[1..].iter().map(|s| s.direction).collect()`.
        - For each `bucket` in `buckets`:
          - If `bucket.ordinals.len() == 1`:
            - Assert `bucket.skip == 0 && bucket.take == 1`.
            - `page.push(bucket.ordinals[0]);`
          - Else:
            - Sort `bucket.ordinals` by `scan::compare_key_slices(&keys[a], &keys[b], &suffix_dirs).then_with(|| self.catalog.ordinal(*a).cmp(&self.catalog.ordinal(*b)))`.
            - `page.extend_from_slice(&bucket.ordinals[bucket.skip..bucket.skip + bucket.take]);`
     5. Assert `page.len() == count` and return `Ok(page)`.
   - In `computed_page`: pass `directions: &[SortDirection]` and sort with `scan::compare_key_slices`.

---

### Step 2.8: Update `crates/cli/` and `crates/loader-json/examples/`

1. **`crates/cli/src/args.rs`:**
   - Update `parse_sort_flag` (or add `parse_sort_flags(spec: &str) -> Result<Vec<Sort>, String>`) to split comma-separated sort specs outside quotes (so `--sort year:desc,preferred_title:asc` works, and single `--sort year:desc` returns a 1-element `Vec<Sort>`).
   - `parsed_sort(&self) -> Result<Vec<Sort>, String>`.
2. **`crates/cli/src/runner.rs`:**
   - In `build_query` (lines 218–225): check `!explicit_sort.is_empty()` and `!query.sort.is_empty()`, assign `query.sort = explicit_sort`.
   - In `execute_workspace` (line 420): `if !query.sort.is_empty() { execute_multi_sorted(..., &query.sort, ...) }`.
   - In `execute_multi_sorted` (line 543+): accept `sorts: &[Sort]`, extract `Vec<Option<Value>>` (one per `s` in `sorts`), and compare lexicographically across `sorts` before tie-breaking by `(col_idx, hit.ordinal)`.
3. **`crates/cli/src/output.rs`, `tui/app.rs`, `tui/view.rs`:**
   - Handle `SortRoute::IndexedPrefix { .. }` in `format_sort_route` (`"IndexedPrefixSort"`), `sort_route()` (priority: `Computed` > `IndexedPrefix` > `Indexed` > `InputOrder`), and TUI badge (`"IdxPrefixSort"`).
   - In `tui/app.rs:1052`: `let sort = q.sort.first()?.clone();`.
4. **`crates/loader-json/examples/bench_amazon_reviews.rs`:**
   - Update `q.sort = sort.into_iter().collect();`.
5. **`crates/loader-json/examples/bench_musenalm_json/main.rs`:**
   - In `prepare()` (lines 202–212):
     ```rust
     let has_meta_sort = c.sort.iter().any(|o| o.field.starts_with('@'));
     if !has_meta_sort {
         for order in &c.sort {
             query.sort.push(Sort {
                 path: order.field.parse()?,
                 direction: if order.descending {
                     SortDirection::Descending
                 } else {
                     SortDirection::Ascending
                 },
             });
         }
     }
     ```
   - In `run()` (line 402):
     ```rust
     let compound = c.sort.len() > 1 && c.sort.iter().any(|o| o.field.starts_with('@'));
     ```
   - Now `Q131`, `Q132`, and `Q133` run **100% natively** through `obj-core` (`SortRoute::IndexedPrefix`), while `Q127` (`@file.size DESC, name ASC`) stays on `client compound sort`!

---

## 6. Test Plan (All in `.test.rs` Files)

### Existing tests to update for `Query.sort: Vec<Sort>`
Update `query.sort = Some(...)` → `query.sort = vec![...]` and `query.sort = None` → `query.sort.clear()` across:
- `crates/core/src/query/query.test.rs`, `diagnostics.test.rs`, `filter.test.rs`
- `crates/core/src/ingestion/files/files.test.rs`, `delivery.test.rs`, `delta.test.rs`, `tombstones.test.rs`
- `crates/cli/src/runner.test.rs`, `args.test.rs`, `tui/app.test.rs`

### New tests to add

1. **Part 1 (`~i` / `!~i`):**
   - **`crates/core/src/query/filter.test.rs`:**
     - Parsing & evaluation of `~i`, `!~i`, `?~i`, `?!~i` (ASCII mixed case, German umlauts `"FRÜHLING"` ↔ `"Frühling"`, full Unicode case folding `"Straße"` ↔ `"STRASSE"`, `%` wildcards `"a%c"`, escaped `\%` / `\\`, field-to-field `a ~i b`).
     - Token boundary test: `name ~ item` parses as `Comparison::Contains` with `Operand::Field("item")` (NOT `~i`); `name ~i "item"` and `name ~i"item"` parse as `ContainsInsensitive`.
     - Empty array `[]` does NOT match `~i` or `!~i` (non-empty `All`).
   - **`crates/core/src/query/diagnostics.test.rs`:**
     - `name ~i "GOETHE"` and `name ?~i "FRÜHLING"` with `auto_fts = true` route to `AccessRoute::Candidates` (folded bigrams ONLY, matching both `"Goethe"` and `"goethe"` and `"GOETHE"` — proving unfolded code points are NOT intersected!).
     - `name ~i "a"` (1-byte folded fragment) routes to `AccessRoute::Scan(ScanReason::UnindexedPath)` and matches both `"a"` and `"A"` (no false negatives!).
     - `name ~i "ü"` (2-byte UTF-8 folded fragment) routes to `AccessRoute::Candidates` and matches both `"ü"` and `"Ü"`.
     - `name !~i "goethe"` routes to `AccessRoute::Scan(ScanReason::UnindexedPath)`.
     - `name ~i ""` / `name ~i "%%"` routes to `AccessRoute::Scan(ScanReason::UnindexedPath)`.
   - **`crates/core/src/ingestion/files/files.test.rs`:**
     - File-backed `preferred_title ~i "TASCHENBUCH"` opens ONLY FTS candidate files (not full collection) with `FileDelivery::Locator` and returns exact case-insensitive matches.

2. **Part 2 (Multi-key `Sort` & `IndexedPrefix`):**
   - **`crates/core/src/query/filter.test.rs`:**
     - Parsing `SORT BY year ASC, preferred_title DESC`, `SORT BY a, b, c DESC`, rejecting `SORT BY year ASC,`.
     - `serde_json` deserialization of `Query` with `"sort": null`, `"sort": {"path":"a","direction":"Ascending"}`, and `"sort": [{"path":"a","direction":"Ascending"},{"path":"b","direction":"Descending"}]`.
   - **`crates/core/src/query/query.test.rs` & `diagnostics.test.rs`:**
     - `explain()` returns `SortRoute::InputOrder` (0 keys), `SortRoute::Indexed` (1 indexed key), `SortRoute::IndexedPrefix` (2+ keys, primary indexed), `SortRoute::Computed` (primary unindexed).
     - Wildcard in secondary sort key (`SORT BY year ASC, tags[*] ASC`) returns `Err(Error::WildcardSort)`.
     - Full ordering parity between `IndexedPrefix` and `Computed` (no indexes) across: mixed ASC/DESC directions (`year DESC, title ASC`), missing primary keys (always last), missing secondary keys (always last within equal-primary bucket), offsets crossing bucket boundaries, offsets skipping entire buckets, singleton buckets, 3-key sorts, and input-ordinal final tie-breaking.
     - `ContainerSortKey` error when a secondary key in a tied overlapping bucket is a container (`[]` or `{}`).
   - **`crates/core/src/ingestion/files/files.test.rs`:**
     - **Zero-waste bucket scan count test:** Build a `FileCollection` with `year` indexed and 30 files across years `1800` (5 files), `1801` (5 files), `1802` (5 files), `1803` (15 files), with unindexed `title`.
       - `SORT BY year ASC, title ASC` with `offset = 0, limit = 4`: assert `summary.scan_files_opened == 5` (ONLY year `1800`, NOT all 30!) and exact sorted IDs!
       - `SORT BY year ASC, title ASC` with `offset = 5, limit = 5`: assert `summary.scan_files_opened == 5` (skips year `1800` completely, opens ONLY year `1801`!).
       - `SORT BY year DESC, title ASC` with `offset = 0, limit = 5`: assert `summary.scan_files_opened == 15` (ONLY year `1803`!).
       - Singleton buckets (`numbering` unique per record) with `FileDelivery::Locator`: assert `summary.scan_files_opened == 0`!
       - `FileDelivery::Bytes` with `IndexedPrefix`: assert retained payloads are reused (`delivery_files_opened == 0` for tied buckets!).
       - Combined unindexed filter + `IndexedPrefix` (`title ~ "needle" SORT BY year ASC, title ASC`): verify exact results and no stale filter re-evaluation bugs.
   - **`crates/cli/src/args.test.rs` & `runner.test.rs`:**
     - `--sort year:desc,preferred_title:asc` parses into 2 `Sort` entries and multi-collection sorted merge respects both keys.

---

## 7. Validation & Benchmark Plan

### Mandatory test & lint checks (run in integration worktree)

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings
cargo clippy -p obj-cli --no-default-features --all-targets --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test --workspace --doc --all-features --locked --offline
cargo test -p obj-core --no-default-features --locked --offline
cargo test -p obj-cli --no-default-features --all-targets --locked --offline
```

### Benchmarks (paired comparison against `755529fc83`)

```bash
cargo build --release --locked --offline -p obj-loader-json --example bench_musenalm_json
./target/release/examples/bench_musenalm_json > /tmp/warmup.json
./target/release/examples/bench_musenalm_json > /tmp/run1.json
./target/release/examples/bench_musenalm_json > /tmp/run2.json
./target/release/examples/bench_musenalm_json > /tmp/run3.json
```

### Acceptance criteria

1. **Correctness:**
   - All workspace tests, doc tests, and clippy checks pass with `-D warnings` (both all-features and no-default-features).
   - In `bench_musenalm_json`, 150/150 `page_size_ok == true`, and **150/150 exact total match** vs `755529fc83` (147/150 prototype counts).
   - `Q131`, `Q132`, `Q133`, `Q063`, `Q067`, `Q070`, `Q072`, `Q077` all report `route == "native"` (only `Q127` remains `client compound sort`, and only metadata queries `Q109`/`Q111`/`Q119`/`Q124`/`Q149` remain `client filter`).
   - Verify exact page ordering parity for `Q131`, `Q132`, `Q133` against the previous `adapter::compound` ordering (at least via a unit test or temporary verification script before finalizing).
2. **Expected query improvements (Musenalm 150-query suite vs `755529fc83`):**
   - `Q131` (`entries`, `SORT year ASC, preferred_title ASC`): drops from **36.0 ms / 3,308 delivery opens** to **< 2 ms / < 150 scan opens** (`delivery_files_opened == 0`).
   - `Q132` (`entries`, `SORT year DESC, preferred_title ASC`): drops from **35.0 ms / 3,308 delivery opens** to **< 2 ms / < 150 scan opens** (`delivery_files_opened == 0`).
   - `Q133` (`contents`, `SORT numbering ASC, preferred_title ASC`): drops from **0.69 ms / 81 delivery opens** to **< 0.5 ms** (`delivery_files_opened == 0`).
   - `Q072` (`entries`, `preferred_title ~i "TASCHENBUCH"`): drops from **23.4 ms** to **< 5 ms**.
   - `Q077` (`contents`, `preferred_title ~i "FRÜHLING"`): drops from **11.9 ms** to **< 4 ms**.
   - `Q067` & `Q070` (`agents`, `name ~i "goethe"` / `"GOETHE"`): drop from **~6.2 ms** to **< 3.5 ms**.
   - Full 150-query pass drops by **~95–110 ms** (`~1,295 ms → ~1,185–1,200 ms`).
3. **Zero ingestion or cache-size regression:**
   - Build wall time and persisted cache format/size are completely unchanged.

---

## 8. Common Pitfalls Checklist (Read Before Coding)

- [ ] **NEVER use unfolded `codepoints` for `ContainsInsensitive` (`~i`):** `TextSource::FoldedPattern` MUST pass `codepoints: Vec::new()` to `BigramIndex::candidates`!
- [ ] **Check `part.len() >= 2` for `ContainsInsensitive` FTS pre-filtering:** If every folded fragment is 1 ASCII byte (e.g. `name ~i "a"`), do NOT route to `TextIndex` (would panic on empty grams + empty codepoints!).
- [ ] **Parser boundary on `~i` / `!~i`:** `name ~ item` MUST parse as `Contains` with field operand `item`, NOT `ContainsInsensitive` with `tem`!
- [ ] **Missing sort keys ALWAYS follow present sort keys in BOTH `Ascending` and `Descending`:** Verify this for every secondary key in both `sort.rs` (`Key`) and `scan.rs` (`ScalarKey`).
- [ ] **Do NOT re-verify predicates in `ScanSort::SuffixOnly`:** Ordinals passed to the `IndexedPrefix` tie-breaker scan are already confirmed matches; skipping filter re-evaluation avoids redundant work and keeps `ScanSort::SuffixOnly` clean.
- [ ] **Keep `Q127` (`@file.size`) in `bench_musenalm_json/adapter.rs`:** `@file.size` is file metadata, not a JSON record path.
- [ ] **Feature flags (`--no-default-features`):** Gate any file-ingestion-only helpers (`ScanSort`, `accepts_input`, etc.) cleanly so `obj-core --no-default-features` and `obj-cli --no-default-features` pass `clippy -- -D warnings`.
- [ ] **Style rules:** Comment all new/changed structs and enums (`docs/human/coding_style.md`), keep all tests in `.test.rs` files, add assertions for invariants (`docs/human/TIGER_STYLE.md`).

## Implementation report

Completed on 2026-12-01 on `integration/native-compound-sort-and-case-insensitive-contains`, based on `755529fc83`. Both subtasks were implemented and pushed directly on the integration branch.

- `098a00b0ce` implements Unicode full case folding for field patterns, including the negative and existential forms, wildcard fragments and dynamic field operands. Eligible positive literal patterns use folded-bigram candidates and exact field verification.
- `684e3d82ae` implements ordered sort lists, legacy query deserialization, diagnostics, CLI merging and harness routing. The indexed primary groups cover complete ties across segments and omit suffix reads for singleton and skipped groups. The flat dictionary intersects encoded postings before decoding matching keys. The file query batches suffix reads and accounts for them in the query I/O totals.

### Validation

All eight commands in section 7 passed. The all-feature workspace and all-target run passed 259 tests, the workspace documentation run passed five, and the no-default-feature core and CLI runs passed 135 (including doc tests) and ten respectively. Both feature configurations passed Clippy with warnings denied. Tests cover Unicode and parser boundaries, sort deserialization, indexed/computed page parity, missing keys, container errors, cross-collection ties, and file opens and payload reuse for overlapping buckets.

### Benchmark results

Built the section 7 release example separately at the base and implementation revisions. After one warmup per revision, eight paired runs alternated execution order. All 150 queries retained their exact baseline totals and page sizes on every run. The same 147 totals match the prototype. Q020, Q027 and Q085 retain the baseline discrepancies. A temporary delivery callback recorded every ordinal and ID on both revisions for Q131–Q133. All three 50-entry sequences matched byte for byte.

| Query | Base median ms | Implementation median ms | Scan opens | Delivery opens |
| --- | ---: | ---: | ---: | ---: |
| Q063 | 0.083 | 0.202 | 1 | 0 |
| Q067 | 5.763 | 2.416 | 579 | 0 |
| Q070 | 5.919 | 2.831 | 579 | 0 |
| Q072 | 24.074 | 2.896 | 2,251 | 0 |
| Q077 | 11.596 | 2.355 | 2,012 | 0 |
| Q131 | 36.327 | 0.860 | 81 | 0 |
| Q132 | 36.389 | 0.700 | 103 | 0 |
| Q133 | 0.756 | 0.309 | 2 | 0 |

All eight queries use the native route. Q063 took an additional 0.119 ms at the median on its single candidate. Q127 retains metadata compound sorting. Only Q109, Q111, Q119, Q124 and Q149 retain client filtering. Median whole-suite query time fell from 1,301.862 ms to 1,181.947 ms, a reduction of 119.915 ms.

Summed collection build wall times in the suite had medians of 380.589 ms at baseline and 383.606 ms on the implementation. A separate `--build-only` comparison with one warmup and twelve alternating measured pairs yielded 369.769 ms and 368.230 ms. The ingestion and serialization paths are unchanged. Cache builds using `--segment-records 2048 --save-cache DIR` pinned to one CPU produced 61,654,973 bytes in 99 files on each revision. All 84 segment files matched byte for byte. Collection manifests include build-specific identifiers and timestamps.

The [benchmark artifact](../generated/native-compound-sort-and-case-insensitive-contains.json) contains individual suite and build samples, per-query results, page hashes and cache measurements. No deviations or new issues required approval. The integration worktree at `/home/simon/source/obj-integration-native-compound-sort-and-case-insensitive-contains` is retained pending merge.
