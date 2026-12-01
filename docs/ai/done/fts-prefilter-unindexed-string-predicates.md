# Task: Non-Empty Array `All` Semantics & Pre-filtering Unindexed String Predicates via Whole-Record FTS

- **Task ID:** `fts-prefilter-unindexed-string-predicates`
- **Target Integration Branch:** `integration/fts-prefilter-unindexed-string-predicates`
- **Target Integration Worktree:** `../obj-integration-fts-prefilter-unindexed-string-predicates`
- **Prerequisite:** **Assumes Task 1 (`fts-exact-codepoint-unigrams`) is already merged into `main` before this task starts.** This task integrates directly with Task 1's exact Unicode code-point channel (`codepoints: Packed<u32>` / `BTreeMap<u32, Slots>` and `TextProbe { grams, codepoints }`).
- **Status:** Completed on 2026-12-01

---

## 1. Problem & Motivation

This task combines two tightly coupled improvements:

### Part A: Require at least one element for `Quantifier::All` on arrays (no vacuous empty-array matches)
Currently in `crates/core/src/query/predicate.rs`, `Contains` (`~`, `!~`) already requires `state.count != 0` so an empty array `[]` never matches, whereas `=`, `!=`, `<`, `<=`, `>`, `>=` allow `state.count == 0` under `Quantifier::All` (which is what plain `=`, `!=`, `<`, etc. parse to in `crates/core/src/query/parser.rs:238-242`). As a result:
- `items.title = "Leipzig"` currently matches `{"items": []}`!
- `title = "Leipzig"` currently matches `{"title": []}`!
- `tags = 2` currently matches `{"tags": []}`!

**Required semantics (non-empty `All`):** On arrays, `Quantifier::All` (plain `=`, `!=`, `<`, `<=`, `>`, `>=`, and `[*]` forms) must mean **"at least one element exists, and every element satisfies the comparison"** — matching the non-empty rule `~` / `!~` already uses:
- `{"tags": [2, 2]}` matches `tags = 2` (`true`).
- `{"tags": [1, 2]}` does NOT match `tags = 2` (`false`; use `tags ?= 2` for "any element").
- `{"tags": []}` does NOT match `tags = 2` (`false`).
- `{"items": []}` does NOT match `items.title = "Leipzig"` (`false`).
- Explicit container equality `places = []` (`BoundValue::Container(Literal::Array([]))`, used by `Q113` and `Q117`) is **unaffected** because container comparisons set `flatten = false`, yielding `state.count == 1`.

### Part B: Pre-filter unindexed string predicates (`=`, `?=`, `~`, `?~`) using `TextIndex`
The query planner (`crates/core/src/query/plan.rs`) currently matches `IndexTarget::WholeRecord` (`TextIndex`) **only** against `BoundTerm::Fts(_)`. Any `BoundTerm::Predicate` on an unindexed field — or any `Comparison::Contains` (`~`, `?~`) even on an exact-indexed field — falls back to a full collection scan.

With Part A in place, **every** positive string equality (`=`, `?=`, `[*] =`) and substring pattern (`~`, `?~`) guarantees at least one scalar string element matching the literal(s) in the record. Because `TextIndex` indexes every scalar string/number span across the entire record (with both folded bigrams and Task 1's exact unfolded Unicode code points), using `TextIndex` as a `Candidates` pre-filter (`needs_verify() == true`) is **100% sound for both `Quantifier::Any` and `Quantifier::All`** with **zero ingestion cost, zero storage overhead, and zero persistence format changes**.

### High-impact queries improved in Musenalm (150-query suite)

| Query | Collection | Predicate | Baseline scans | Baseline ms | Expected effect |
| --- | --- | --- | ---: | ---: | --- |
| `Q095` | `contents` | `contributors.agents ?= "lngx6eyfw5qrzas"` | 133,948 | 88.6 | Pruned to **0 scans** (<0.1 ms) |
| `Q100` | `contents` | `language ?= "ger"` | 133,948 | 88.1 | Heavy pruning (0 results) |
| `Q076` | `contents` | `preferred_title ~ "Liebe"` | 133,948 | 89.8 | Pruned to ≤12,554 scans (~8–10 ms) |
| `Q078` | `contents` | `incipit_statement ~ "Der"` | 133,948 | 89.3 | Pruned by `"Der"` bigrams + exact `'D'` |
| `Q096` | `contents` | `contributors.type ?= "Autor:in"` | 133,948 | 90.2 | Pruned to records containing `"Autor:in"` (~70k) |
| `Q099` | `contents` | `musenalm_type ?~ "Lied"` | 133,948 | 91.4 | Pruned by `"Lied"` bigrams + exact `'L'` |
| `Q145` | `contents` | `FTS "Lied" ; contributors.type ?= "Autor:in"` | 67,748 | 50.2 | Conjunction intersects both in `TextIndex` (~41k) |
| `Q088` | `entries` | `agents.agent ?= "lngx6eyfw5qrzas"` | 4,928 | 5.5 | Pruned to ~5 scans |
| `Q083` | `entries` | `!(places ?= "d7kbujq7399g22j")` | 4,928 | 5.2 | `Not(Candidates(S))` scans only ~888 uncertain files |
| `Q085` | `entries` | `language[*] = "ger"` | 4,928 | 5.1 | Pre-filtered via `TextIndex("ger")`; count updates `4,925 → 4,922` (excludes 3 `language: []` entries) |
| `Q066`/`Q068` | `agents` | `name ~ "Goethe"` / `"%Goethe%"` | 4,010 | 7.1–7.5 | Pruned to ≤579 scans |
| `Q104` | `agents` | `data.gnd.gender.label ?= "Weiblich"` | 4,010 | 7.5 | Pruned to ~106 scans |
| `Q101`/`Q102` | `series` | `entries ?= "00fx..."` / `related_entries.entry ?= "00fx..."` | 1,202 | 0.9–1.1 | Pruned to ~1 / ~0 scans |
| `Q061` | `places` | `name = "Leipzig"` | 210 | 0.4 | Pruned to **1 scan** |
| `Q030`, `Q062`, `Q071`, `Q073`, `Q075`, `Q079`, `Q081`, `Q084`, `Q086`, `Q087`, `Q089`, `Q091`, `Q093`, `Q094`, `Q103`, `Q105`, `Q143` | various | Unindexed `=`, `?=`, `~`, `?~` | full collection | — | Pruned via `TextIndex` (bigrams + exact codepoints) |

---

## 2. Scope & Hard Constraints

Before starting, verify that Task 1 (`fts-exact-codepoint-unigrams`) is merged on `main`, and read and follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.

### In scope
- Updating `crates/core/src/query/predicate.rs` so all scalar/field comparisons require at least one compared element (`state.count != 0`, `pairs > 0`, `left_selection.count > 0 && right_selection.count > 0`) — removing vacuous empty-array matching and the dead `empty_scope` field — and exposing `Pattern::parts(&self) -> &[String]`.
- Updating the comment in `crates/core/src/storage/field.rs` around `Quantifier::All && Each` (keep the guard itself; a field dictionary posting still cannot prove *all* elements of a multivalued array like `[1, 2]` equal `2` without verifying!).
- Generalizing `Prepared::Text` (`crates/core/src/storage/backend.rs`) and `TextIndex` (`crates/core/src/storage/text.rs`) to prepare and look up both `BoundTerm::Fts` and sound `BoundTerm::Predicate` string terms (`Eq` and `Contains`, both `Any` and `All`), integrating directly with Task 1's `TextProbe { grams, codepoints }`.
- Updating `choose_access` in `crates/core/src/query/plan.rs` to fall back to `IndexTarget::WholeRecord` when no `IndexTarget::Field` index handles a `BoundTerm::Predicate`, while preserving exact `Field` index priority and original `ScanReason`s when `WholeRecord` cannot help.
- Updating `accepts_input` in `crates/core/src/query/file_filter.rs` (via `Prepared::accepts_input()`) so conjunctions pass `input: Option<&Slots>` into `Prepared::Text` for both `Fts` and `Predicate` terms.
- Updating affected tests (`filter.test.rs`, `files.test.rs`) and adding comprehensive soundness, empty-array, edge-case, and file-scan tests in `.test.rs` files.
- Running the full validation suite and Musenalm before/after benchmarks.

### Out of scope (do NOT do these)
- **Do NOT** change `Quantifier::All` to `Quantifier::Any`: `tags = 2` on `{"tags": [1, 2]}` must remain **`false`** (`All` still requires every element to match, just with at least 1 element).
- **Do NOT** break container equality `places = []` (`BoundValue::Container`).
- **Do NOT** modify `BigramBuilder`, `BigramIndex`, `Packed`, or on-disk persistence (`persist.rs`) — zero index/storage format changes are needed.
- **Do NOT** set `needs_verify() = false` for predicate terms routed through `TextIndex` — predicates routed through whole-record FTS MUST ALWAYS verify (`AccessRoute::Candidates`, `verify: true`).
- **Do NOT** pre-filter `BoundValue::Number`, `BoundValue::Bool`, `BoundValue::Null`, `BoundValue::Container`, or `Operand::Field`.
- **Do NOT** pre-filter `Comparison::Ne`, `Comparison::NotContains`, or range comparisons (`<`, `<=`, `>`, `>=`).
- **Do NOT** add any selectivity threshold or heuristic skipping — apply the pre-filter unconditionally whenever a predicate is sound and has at least one non-empty literal string fragment.
- **Do NOT** edit `crates/loader-json/examples/bench_musenalm_json/counts.json` (it records the prototype jq baseline; document `Q085` = 4,922 vs prototype 4,925 in the implementation report alongside `Q020` and `Q027`).
- **Do NOT** edit anything in `docs/human/` or commit directly to `main`.

---

## 3. Exact Soundness Rules for `TextIndex` Pre-filtering

With Part A in place (`state.count != 0` required for all comparisons), every `BoundTerm::Predicate(p)` passed to `TextIndex::prepare` MUST satisfy this exact truth table. If a predicate does not match, `TextIndex::prepare` returns `Err(ScanReason::UnsupportedComparison)` (which `choose_access` ignores on the fallback path so the original `ScanReason` is preserved):

| Condition | Allowed? | Exact reason |
| --- | --- | --- |
| `p.literal()` is `None` (`Operand::Field`) | **NO** | Comparing two fields of the same record has no literal string to look up. |
| `p.comparison == Comparison::Eq` AND `literal == BoundValue::Text(s)` AND `!s.is_empty()` (for **both** `Quantifier::Any` and `Quantifier::All`) | **YES** | Non-empty `All` and `Any` both guarantee `state.count >= 1`, so at least one selected value must equal `s` (case-sensitive). Empty `""` (`Q120`) has no grams/codepoints and must return `Err`. |
| `p.comparison == Comparison::Contains` (`~`, `?~`) AND `literal == BoundValue::Pattern(pat)` AND `!pat.parts().is_empty()` (for **both** `Quantifier::Any` and `Quantifier::All`) | **YES** | `Contains` guarantees `state.count >= 1`, and `Pattern::matches` requires **every** literal fragment in `pat.parts()` to appear in order (case-sensitively) inside a single string span. Empty `pat.parts()` (e.g. `""`, `"%%"`) matches any string and must return `Err`. |
| `p.comparison` is `Ne`, `NotContains` (`!~`), `Lt`, `Le`, `Gt`, `Ge` | **NO** | `NotContains` returns `false` on missing/non-string fields (not equivalent to `!Contains`), and `Ne`/ranges do not imply literal string containment. |
| `literal` is `Number`, `Bool`, `Null`, `Container` | **NO** | Numbers normalize (`1808 == 1808.0 == 1.808e3`) so the raw JSON text span may not contain the query's numeric spelling; `Bool`/`Null` are not indexed in `TextIndex`; containers are structural. |

**Note on `Term::Not(inner)` (e.g., `Q083` `!(places ?= "d7kbujq7399g22j")`):**
- `Term::Not` compiles to `[Save, Leaf(inner), Complement]` (`crates/core/src/query/plan.rs:80-84`), so `choose_access` plans the positive inner `BoundTerm::Predicate`.
- When the inner leaf returns `Evidence::Candidates(S)`, `Expr::bounds` automatically computes `Not(Candidates(S))` as `definite = all \ S`, `possible = all` — so records outside `S` are accepted immediately without opening their files, and only uncertain slots in `S` are scanned!

---

## 4. Detailed Step-by-Step Implementation Plan

---

### Step 1: Enforce non-empty `All` semantics & expose `Pattern::parts()`

**File:** `crates/core/src/query/predicate.rs`

1. Add a crate-internal accessor on `Pattern` (lines 9–41):
   ```rust
   impl Pattern {
       // ... existing new() and matches() ...

       /// Non-empty literal substrings that must all appear in order inside a matching string.
       pub(crate) fn parts(&self) -> &[String] {
           debug_assert!(self.0.iter().all(|part| !part.is_empty()));
           &self.0
       }
   }
   ```
2. Update the three return expressions in `Predicate` to require at least one compared element (`count > 0` / `pairs > 0`) for ALL comparisons (not just `is_contains()`):
   - In `Predicate::matches` (line 151):
     ```rust
     // BEFORE:
     Ok(state.present && result && (state.count != 0 || !self.comparison.is_contains()))
     // AFTER:
     Ok(state.present && result && state.count != 0)
     ```
     *Double-check:* When `value` is `BoundValue::Container(_)` (e.g., `places = []`), `flatten` is `false`, so `walk` (line 335) increments `state.count += 1` before calling `emit` — thus `places = []` has `state.count == 1` and still matches `{"places": []}`!
   - In `Predicate::fields` (lines 182–184):
     ```rust
     // BEFORE:
     Ok(state.present
         && result
         && (pairs > 0 || state.empty_scope && !self.comparison.is_contains()))
     // AFTER:
     Ok(state.present && result && pairs > 0)
     ```
   - In `Predicate::compare_paths` (lines 225–231):
     ```rust
     // BEFORE:
     Ok(Some(
         left_selection.present
             && right_selection.present
             && result
             && (!self.comparison.is_contains()
                 || left_selection.count > 0 && right_selection.count > 0),
     ))
     // AFTER:
     Ok(Some(
         left_selection.present
             && right_selection.present
             && result
             && left_selection.count > 0
             && right_selection.count > 0,
     ))
     ```
3. Clean up `Selection` (lines 297–303 & 373–376):
   - Remove the now-unused `empty_scope: bool` field from `Selection` and the `state.empty_scope = true;` assignment in `walk` (so `-D warnings` has zero dead-field warnings).
   - **Keep** `if array && count == 0 && !matches!(step, PathStep::Index(_)) { state.present = true; }` in `walk` (so an empty array inside a paired `a[*]` element in `compare_paths` still counts as present-and-failed `Some(false)` rather than absent `None`, and `state.multi` stays set for `independently_multivalued_fields_are_ambiguous_even_with_one_inner_array`).

**File:** `crates/core/src/storage/field.rs` (lines 197–202)
- Keep the guard `if predicate.quantifier == crate::Quantifier::All && predicate.path.0.contains(&PathStep::Each)` intact (because a field posting for `tags[*]` cannot prove every element of a multivalued array like `[1, 2]` equals `2` without verification!), and update the comment above it to:
  ```rust
  // Wildcard dictionary postings cannot prove every element of a multivalued array matches.
  ```

---

### Step 2: Generalize `Prepared::Text` and `TextIndex` to accept sound predicates (integrated with Task 1)

**Files:** `crates/core/src/storage/text.rs`, `crates/core/src/storage/backend.rs`

1. In `crates/core/src/storage/text.rs`, define `TextSource<'a>` (comment the enum per `docs/human/coding_style.md`):
   ```rust
   /// Source text used by `TextIndex` to build bigram and exact code-point probes.
   pub(crate) enum TextSource<'a> {
       /// Whole-record FTS needle (case-sensitive or case-insensitive).
       Fts(&'a Needle<'a>),
       /// Non-empty case-sensitive string literal from an `=` / `?=` predicate.
       ExactText(&'a str),
       /// Non-empty literal fragments from a case-sensitive `~` / `?~` pattern.
       Pattern(&'a [String]),
   }
   ```
2. Update `Prepared::Text` in `crates/core/src/storage/backend.rs`:
   - Replace `needle: &'a Needle<'a>` with `source: TextSource<'a>`.
   - Keep `probe: OnceLock<TextProbe>` and `verify: bool` from Task 1.
   - Add `pub(crate) fn accepts_input(&self) -> bool` on `Prepared<'a>`:
     ```rust
     pub(crate) fn accepts_input(&self) -> bool {
         match self {
             Self::Field { comparison, .. } => comparison.is_range(),
             Self::Text { .. } => true,
             #[cfg(test)]
             Self::Stub { .. } => false,
         }
     }
     ```
     *(Why `Stub => false`: `Prepared::Stub::lookup` ignores `input`, whereas `file_filter::segment_evidence` assumes `lookup` intersected with `input` whenever `accepts_input` is `true`.)*
3. Update `TextIndex::prepare` in `crates/core/src/storage/text.rs`:
   - For `BoundTerm::Fts(needle)`: keep Task 1's exact logic unchanged (`Sensitive` + 1 char → `verify: false`; `Sensitive` + ≥2 chars → `verify: true`; `Insensitive` + `folded().len() < 2` → `Err(ScanReason::ShortNeedle)`; `Insensitive` + `folded().len() >= 2` → `verify: true`), storing `source: TextSource::Fts(needle)`.
   - For `BoundTerm::Predicate(predicate)`:
     ```rust
     BoundTerm::Predicate(predicate) => {
         let source = predicate_text_source(predicate).ok_or(ScanReason::UnsupportedComparison)?;
         Ok(Prepared::Text {
             index: self,
             source,
             probe: OnceLock::new(),
             verify: true,
         })
     }
     ```
   - Implement `predicate_text_source<'a>(predicate: &'a Predicate<'a>) -> Option<TextSource<'a>>` following Section 3:
     ```rust
     fn predicate_text_source<'a>(predicate: &'a Predicate<'a>) -> Option<TextSource<'a>> {
         let value = predicate.literal()?;
         match (predicate.comparison, value) {
             (Comparison::Eq, BoundValue::Text(text)) if !text.is_empty() => {
                 Some(TextSource::ExactText(text))
             }
             (Comparison::Contains, BoundValue::Pattern(pat)) if !pat.parts().is_empty() => {
                 Some(TextSource::Pattern(pat.parts()))
             }
             _ => None,
         }
     }
     ```
4. Update `TextIndex::lookup` in `crates/core/src/storage/text.rs` to build `TextProbe` from `TextSource`:
   - `TextSource::Fts(needle)`: identical to Task 1.
   - `TextSource::ExactText(text)`:
     - Assert `!text.is_empty()`.
     - Derive exact code points via `bigram::query_codepoints(text)` (from Task 1 — always non-empty, handles even 1-char strings like `name = "a"` or `name = "ü"`!).
     - Collect folded bigrams into `grams` (either via `bigram::folded_pairs(text, |g| grams.push(g))` + `sort_unstable`/`dedup`, or `fold_into` + `bigram::query_keys` if `folded.len() >= 2`).
     - Return `TextProbe { grams, codepoints }`.
   - `TextSource::Pattern(parts)`:
     - Assert `!parts.is_empty()`.
     - Collect across every `part` in `parts`:
       - Assert `!part.is_empty()`.
       - Push all `u32::from(ch)` for `ch in part.chars()` into `codepoints`.
       - Collect folded bigrams for `part` into `grams`.
     - Sort and dedup both `grams` and `codepoints`.
     - Assert `!codepoints.is_empty()`.
     - Return `TextProbe { grams, codepoints }`.
   - Call `store.candidates(&probe.grams, &probe.codepoints, input)` — reusing Task 1's unified adaptive column intersection with zero extra code!

   *Important note on `bigram::folded_pairs`:* Task 1 (`0413f0c882`) gated `bigram::folded_pairs` and its `use crate::query::text::for_each_folded;` import behind `#[cfg(feature = "file-ingestion")]` in `crates/core/src/storage/bigram.rs`. If you call `bigram::folded_pairs` from `text.rs`, remove those two `#[cfg(feature = "file-ingestion")]` attributes so `--no-default-features` compiles cleanly (or stick to `fold_into` + `bigram::query_keys`). Make sure `grams.sort_unstable(); grams.dedup();` is called afterward.

---

### Step 3: Update `choose_access` in the query planner

**File:** `crates/core/src/query/plan.rs`

Update `choose_access` (lines 189–211) so that:
1. **Primary pass (exact target match):**
   - `BoundTerm::Predicate(p)` checks every `IndexTarget::Field(field)` where `field == p.path`.
   - `BoundTerm::Fts(_)` checks every `IndexTarget::WholeRecord`.
   - If any primary index returns `Ok(prepared)` → return immediately (`Field` indexes ALWAYS win over `WholeRecord` regardless of index ordering!).
   - If a primary index returns `Err(reason)` → update `fallback = reason` (so e.g. `year != 1808` records `UnsupportedComparison`, while an unindexed field keeps `UnindexedPath`).
2. **Fallback pass (only for `BoundTerm::Predicate(_)` when primary pass did not return `Ok`):**
   - Iterate `indexes` for `IndexTarget::WholeRecord`.
   - Call `index.prepare(term)`.
   - If `Ok(prepared)` → assert `prepared.needs_verify()` (defensive invariant: `WholeRecord` is never exact for a field predicate!) and return `Ok((id, prepared))`.
   - If `Err(_)` → **do NOT overwrite `fallback`**! Keep the original `ScanReason::UnindexedPath` or `ScanReason::UnsupportedComparison` from step 1.

Verify every route:
- Indexed `year = 1808`: primary pass hits `Field("year")` → `AccessRoute::Exact { index: field_id }`.
- Indexed `edit_state ~ "Ed"` (`Contains` on an indexed string field): primary pass hits `Field("edit_state")` → `Err(UnsupportedComparison)` → fallback pass hits `WholeRecord` → `Ok` → `AccessRoute::Candidates { index: fts_id }`!
- Indexed `language[*] = "ger"` (`All` + `Each` on an indexed wildcard field): primary pass hits `Field("language[*]")` → `Err(UnsupportedComparison)` → fallback pass hits `WholeRecord` → `Ok` → `AccessRoute::Candidates { index: fts_id }`!
- Indexed `year != 1808`: primary pass hits `Field("year")` → `Err(UnsupportedComparison)` → fallback pass hits `WholeRecord` → `Err` (ignored) → `Err(ScanReason::UnsupportedComparison)` (unchanged!).
- Unindexed `preferred_title ~ "Liebe"`, `name = "Leipzig"`, `contributors.type ?= "Autor:in"`, `language[*] = "ger"` with `auto_fts = true`: primary pass finds no field → fallback pass hits `WholeRecord` → `AccessRoute::Candidates { index: fts_id }`!
- Unindexed `other = 1`, `other = null`, `other = true` with `auto_fts = true`: primary pass finds no field (`fallback = UnindexedPath`) → fallback pass hits `WholeRecord` → `Err` (ignored) → `Err(ScanReason::UnindexedPath)` (unchanged!).
- Unindexed `preferred_title ~ "Liebe"` with `auto_fts = false`: primary pass finds no field, no `WholeRecord` exists → `Err(ScanReason::UnindexedPath)` (unchanged!).

---

### Step 4: Pass `input` into `Prepared::Text` for predicate conjunctions in `file_filter.rs`

**File:** `crates/core/src/query/file_filter.rs`

At lines 196–199 in `segment_evidence`:
```rust
// BEFORE:
let accepts_input = match term.predicate {
    BoundTerm::Fts(_) => true,
    BoundTerm::Predicate(predicate) => predicate.comparison.is_range(),
};

// AFTER:
let accepts_input = prepared.accepts_input();
```

*(Note: in-memory `Collection::apply` in `crates/core/src/query/execute.rs:165` already passes `input` unconditionally when `work.is_none()`, so no change is needed there.)*

---

### Step 5: Update Existing Tests & Add Comprehensive New Tests

#### 5a. Existing tests to update
1. **`crates/core/src/query/filter.test.rs` (non-empty `All` array semantics):**
   - Lines ~145–163 (`rows[2] = json!({"tags":[]})`): remove `2` from expected slices for `tags = 2` (`&[1]`), `tags[*] = 2` (`&[1]`), `tags != 2` (`&[0]`), `tags > 1` (`&[1]`), `tags >= 2` (`&[1]`), `tags < 3` (`&[1]`), `tags <= 2` (`&[1]`), `tags = null` (`&[4]`), `tags != null` (`&[0, 1, 5, 6]`).
   - Lines ~185 & 190 (`rows[2] = json!({"items":[]})`):
     - `("items.v = 2", &[1, 5, 6])` (was `&[1, 2, 5, 6]`)
     - `("!(items.v = 2)", &[0, 2, 3, 4])` (was `&[0, 3, 4]`)
   - Lines ~234 & 236 (`rows[2] = json!({"a":[]})`):
     - `("a[*].x = a[*].y", &[1])` (was `&[1, 2]`)
     - `("a[*].x != a[*].y", &[0])` (was `&[0, 2]`)
   - Line ~467 (`rows[0]` has `"v": []`):
     - `("items[*].v[*].left = items[*].v[*].right", &[])` (was `&[0]`)
2. **`crates/core/src/ingestion/files/files.test.rs` (lines 1020–1029):**
   - `mixed` parses `r#"other = "beta" && "headphones" SORT BY other ASC"#` on a collection with `auto_fts = true` (`infos[0]` = `Field("tag")`, `infos[1]` = `WholeRecord`).
   - Update `mixed.terms[0].route` assertion to `AccessRoute::Candidates { index: 1 }`!
   - Also assert that a non-string unindexed predicate (e.g., `other = 1` or `other = null`) still routes to `AccessRoute::Scan(ScanReason::UnindexedPath)`.

*(Check `crates/core/src/query/diagnostics.test.rs`: lines 134–172 use `auto_fts: false`, so they remain unchanged and passing! Also verify `filter.test.rs:558` `independently_multivalued_fields_are_ambiguous_even_with_one_inner_array` still passes!)*

#### 5b. New tests to add (in `.test.rs` files)
1. **`crates/core/src/query/filter.test.rs`:**
   - Explicit empty-array non-matching tests for `title = "Leipzig"` on `{"title": []}`, `items.title = "Leipzig"` on `{"items": []}`, `language[*] = "ger"` on `{"language": []}`, alongside `{"language": ["ger"]}` (`true`), `{"language": ["ger", "fre"]}` (`false` for `=`, `true` for `?=`), and explicit container equality `places = []` (`true` on `{"places": []}`, `false` on `{"places": ["a"]}`).
2. **`crates/core/src/query/query.test.rs` & `crates/core/src/query/diagnostics.test.rs`:**
   - **Unindexed `=`, `?=`, and `[*]=` with `Candidates` route:**
     - `name = "Goethe"` on `[{"name":"Goethe"}, {"name":"goethe"}, {"note":"Goethe"}, {"name":"Schiller"}, {"name":[]}]` → route is `AccessRoute::Candidates { index: fts_idx }`, `candidates_checked == 2` (`"Goethe"` and `"note":"Goethe"` — `"goethe"` is pruned by Task 1's exact `'G'` and `[]` is pruned!), `candidates_rejected == 1`, `output_slots == 1`.
     - `language[*] = "ger"` on `[{"language":["ger"]}, {"language":["ger","fre"]}, {"language":[]}, {"note":"ger"}]` → route is `AccessRoute::Candidates { index: fts_idx }`, matches ONLY index `0` (verifying `All` still rejects `["ger", "fre"]` and rejects `[]`!).
   - **Unindexed `~` and `?~` with multi-fragment `%` patterns and escaped `\%`:**
     - `title ~ "Almanach"`, `title ~ "%Goethe%"`, `title ~ "Leip%Wien"`, `title ~ "100\\%"` → all route to `AccessRoute::Candidates { index: fts_idx }`, prune non-matching records, and return exact matches.
   - **Single-char unindexed string predicates (integrating with Task 1):**
     - `tag = "a"`, `tag ?= "a"`, and `tag ~ "ü"` on unindexed `tag` with `auto_fts = true` → route to `AccessRoute::Candidates { index: fts_idx }` (NOT `Exact` and NOT `Scan`), prune records without `'a'` / `'ü'`, and verify the field match (so `{"other": "a"}` and `{"tag": []}` are rejected!).
   - **`Contains` (`~`) on an exact-indexed string field:**
     - Collection with `fields: [path("title")], auto_fts: true`, query `title ~ "Liebe"` → falls through `Field("title")` to `WholeRecord` (`AccessRoute::Candidates`), pruning non-matching records.
     - Query `title = "Liebe"` on the same collection → STILL uses `Field("title")` (`AccessRoute::Exact { index: 0 }`), NOT `WholeRecord`!
   - **Soundness exclusions (MUST remain `Scan` and match accurately):**
     - `title = ""`, `title ~ ""`, `title ~ "%%"` → route is `Scan(UnindexedPath)`, return exact matches.
     - `title !~ "foo"` (`NotContains`) and `places ?!= "bar"` (`Ne`) → route is `Scan(UnindexedPath)`, preserve missing-field semantics.
     - `year = 1808` (unindexed numeric field) on record `{"year": 1.808e3}` and `{"year": 1808.0}` → route is `Scan(UnindexedPath)`, matches both!
     - `flag = true` and `meta = null` (unindexed bool/null) → route is `Scan(UnindexedPath)` (NOT `UnsupportedComparison`!).
     - `year != 1808` on indexed `year` with `auto_fts = true` → route is STILL `Scan(UnsupportedComparison)`.
   - **`Term::Not` wrapping an unindexed string predicate:**
     - `!(places ?= "Leipzig")` and `!(title = "Leipzig")` with `auto_fts = true` → inner term routes to `Candidates`, returns exact complement (including records where the field is missing or `[]`).
   - **Conjunction with indexed field or FTS:**
     - `year = 1808 && preferred_title ~ "Liebe"` and `FTS "Lied" && contributors.type ?= "Autor:in"` → verify exact results and that candidate set is narrowed by intersection.
3. **`crates/core/src/ingestion/files/files.test.rs`:**
   - **File-backed scan count assertions:**
     - Build a `FileCollection` with `auto_fts = true` and ~20 JSON files including a file with `{"title": []}` and only 2 files containing `"rare_needle"` (1 in `title`, 1 in `notes`).
     - Run `title = "rare_needle"`, `title ?= "rare_needle"`, and `title ~ "rare_needle"` → assert `summary.scan_files_opened == 2` (NOT 20!) and `summary.total == 1` (and `{"title": []}` does NOT match!).
     - Run `title = "never_present_xyz"` → assert `summary.scan_files_opened == 0` and `summary.total == 0`.
     - Run `!(title = "rare_needle")` and `!(title ?= "rare_needle")` → assert `summary.scan_files_opened == 2` (NOT 20!) and `summary.total == 19` (including `{"title": []}`).
     - Run `year = 1808 && title ~ "rare_needle"` (where 5 files have `year = 1808`, only 1 of which has `"rare_needle"`) → assert `summary.scan_files_opened == 1`.

---

## 5. Validation & Benchmark Plan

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

### Benchmarks (compare against post-Task-1 `main`)

Run 1 warm-up pass + 3 measured passes (or paired alternating passes) in release mode:

```bash
cargo build --release --locked --offline -p obj-loader-json --example bench_musenalm_json
./target/release/examples/bench_musenalm_json > /tmp/warmup.json
./target/release/examples/bench_musenalm_json > /tmp/run1.json
./target/release/examples/bench_musenalm_json > /tmp/run2.json
./target/release/examples/bench_musenalm_json > /tmp/run3.json
./target/release/examples/bench_musenalm_json --fts-backend btree > /tmp/btree.json
rm -rf /tmp/warmup.json /tmp/run1.json /tmp/run2.json /tmp/run3.json /tmp/btree.json
```

### Acceptance criteria

1. **Correctness:**
   - All workspace tests and clippy checks pass with `-D warnings`.
   - In `bench_musenalm_json`, 150/150 `page_size_ok == true`, and **exact match** on 149/150 query totals vs post-Task-1 `main`; the **one** intentional change is `Q085` (`language[*] = "ger"`), which changes from `4,925` to **`4,922`** (excluding the 3 entries with `"language": []`, giving 147/150 prototype `counts.json` matches alongside `Q020` = 165 and `Q027` = 2,114).
   - `Q113` (`places = []` = 951) and `Q117` (`contributors = []` = 63,520) remain exact.
   - `FtsBackend::Packed` and `FtsBackend::BTree` return identical totals on all 150 queries.
2. **Expected query improvements (Musenalm 150-query suite):**
   - `Q095` (`contributors.agents ?= "lngx6eyfw5qrzas"`): `scan_files_opened` drops from **133,948** to **0**, time from **~88.6 ms** to **< 1 ms**.
   - `Q100` (`language ?= "ger"`): `scan_files_opened` drops substantially below **133,948**.
   - `Q076` (`preferred_title ~ "Liebe"`): `scan_files_opened` drops from **133,948** to **≤ 12,554**, time from **~89.8 ms** to **< 15 ms**.
   - `Q078` (`incipit_statement ~ "Der"`): `scan_files_opened` drops substantially below **133,948** (benefiting from Task 1's exact `'D'` + `"der"` bigrams).
   - `Q096` (`contributors.type ?= "Autor:in"`), `Q099` (`musenalm_type ?~ "Lied"`), `Q145` (`FTS "Lied" ; contributors.type ?= "Autor:in"`): significant drop in `scan_files_opened` and elapsed ms.
   - `Q061` (`places`, `name = "Leipzig"`): `scan_files_opened` drops from **210** to **1**.
   - `Q083` (`!(places ?= "d7kbujq7399g22j")`): `scan_files_opened` drops from **4,928** to **~888**.
   - `Q085`, `Q088`, `Q101`, `Q102`, `Q104`, `Q066`, `Q068`, `Q030`, `Q071`, `Q073`, `Q075`: large drops in `scan_files_opened` and elapsed ms.
3. **Zero ingestion/storage regression:**
   - Build wall time and persisted cache size are unchanged relative to post-Task-1 `main`.

---

## 6. Common Pitfalls Checklist (Read Before Coding)

- [ ] **Do NOT turn `Quantifier::All` into `Quantifier::Any`:** `tags = 2` on `{"tags": [1, 2]}` must stay `false`; only empty arrays (`count == 0` / `pairs == 0`) stop matching `All`.
- [ ] **Do NOT break `places = []` container equality:** Keep `flatten = !matches!(value, BoundValue::Container(_))` so `BoundValue::Container` still increments `state.count` to `1`.
- [ ] **Keep `field.rs` `All && Each` guard:** Even with non-empty `All`, a field dictionary posting for `tags[*]` still cannot prove all elements of `[1, 2]` match without verification.
- [ ] **NEVER return `verify: false` (`AccessRoute::Exact`) for a field predicate routed through `TextIndex`:** Even for 1-char `tag = "a"`, `TextIndex` only proves `'a'` appears *somewhere* in the record — verification MUST check `tag` specifically (and for `All`, check that *every* element matches).
- [ ] **NEVER pre-filter `BoundValue::Number`:** JSON numbers normalize (`1.808e3 == 1808`), so raw FTS text may not contain `"1808"`.
- [ ] **NEVER let a failed `WholeRecord` fallback overwrite `ScanReason`:** Unindexed `other = 1` must keep `ScanReason::UnindexedPath`; indexed `year != 1808` must keep `ScanReason::UnsupportedComparison`.
- [ ] **Always prefer `IndexTarget::Field` over `IndexTarget::WholeRecord`:** Run exact field-index matching first before trying `WholeRecord` fallback.
- [ ] **Check `Prepared::accepts_input()` in `file_filter.rs`:** `Prepared::Text` MUST accept `input` so conjunctions like `Q145` intersect inside `TextIndex` rather than scanning both terms' candidates.
- [ ] **Check `#[cfg(feature = "file-ingestion")]` if calling `bigram::folded_pairs`:** Remove the gate in `bigram.rs` if `text.rs` calls it, and verify `--no-default-features` compiles with zero warnings.
- [ ] **Style rules:** Comment all new structs/enums (`docs/human/coding_style.md`), keep tests in `.test.rs` files, add assertions for invariants (`docs/human/TIGER_STYLE.md`).

## Implementation report

Implemented on 2026-12-01 in commit `f3d20f8b5f` on `integration/fts-prefilter-unindexed-string-predicates`, based on the Task 1 merge `3d323dd436`. The integration worktree is `/home/simon/source/obj-integration-fts-prefilter-unindexed-string-predicates` and is scheduled for cleanup after the merge. There were no subordinate branches.

Universal scalar comparisons now require a selected value, and field-to-field comparisons require a compared pair. A typed empty-array literal still compares the container itself. The planner uses an eligible field index first, then whole-record FTS postings for nonempty string equality and literal pattern fragments. Both universal and existential predicates verify candidates against the specified field. Each wildcard fragment starts its own bigram sequence. Positive conjunctions can narrow the posting lookup with preceding terms. The public query-language documentation reflects the new semantics.

All eight validation commands in section 5 passed. The all-feature workspace suite ran 253 tests plus five doc tests. Core with default features disabled passed 128 tests and three doc tests. CLI with default features disabled passed nine tests. Coverage includes empty, missing and mixed arrays, paired fields, structural equality, scans and indexed execution, literal escaping, index priority, negation, conjunction, file opens, and tombstones.

### Musenalm results

Linux on an Intel Core i9-13900K, Rust 1.100.0. Built the release example with the command in section 5. Ran one warm-up per binary followed by six paired passes of `bench_musenalm_json` against the same 148,486 records. Alternated baseline-first and implementation-first order. The table gives medians. [Full per-query measurements and build samples](../generated/fts-prefilter-unindexed-string-predicates.json)

| Measurement | Task 1 | Task 2 |
| --- | ---: | ---: |
| 150-query suite | 1,771.70 ms | 1,306.52 ms |
| Build, sum of seven collections | 373.21 ms | 380.81 ms |
| Q061, place name equality | 210 scans, 0.35 ms | 1 scan, 0.07 ms |
| Q076, title contains Liebe | 133,948 scans, 93.17 ms | 11,146 scans, 10.70 ms |
| Q083, negated place ID | 4,928 scans, 4.78 ms | 888 scans, 1.61 ms |
| Q085, all languages equal ger | 4,928 scans, 4.77 ms | 4,924 scans, 5.34 ms |
| Q095, absent contributor ID | 133,948 scans, 92.07 ms | 0 scans, 0.26 ms |
| Q145, text and contributor type | 64,024 scans, 48.81 ms | 42,752 scans, 35.02 ms |

All 150 page sizes passed. The packed and BTree backends agreed on all 150 totals. Compared with Task 1, 149 totals matched and Q085 fell from 4,925 to 4,922 as specified. The prototype expectation file matched 147 totals. Q020 and Q027 still returned 165 and 2,114. Q113 and Q117 retained their explicit empty-container totals of 951 and 63,520.

Q085's expected large scan reduction cannot be obtained from a whole-record candidate index under the required field verification rule. It has 4,922 matching files, all of which require verification. The implemented probe leaves only two additional files to verify. The median for this query rose by 0.57 ms. No field-specific postings or selectivity heuristics were added.

For the storage comparison, ran both release binaries using one CPU with `--segment-records 2048 --save-cache DIR` to make the segment boundaries reproducible. Both caches were exactly 61,654,910 bytes, and all 84 segment files were byte-identical. The revised binary also ran the suite with `--open-cache` on the default-parallelism Task 1 cache. All pages passed and the prototype count comparison returned the expected 147 matches.

A separate ingestion-only check used one warm-up and ten alternating pairs with `--build-only`. Median build times were 366.34 ms on Task 1 and 363.80 ms on Task 2.

### Acceptance

On 2026-12-01 the user accepted the measured Q085 performance exception and approved the merge into `main`. Benchmark evidence was committed in `20ee08c610`.
