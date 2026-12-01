# Task: Locale-Aware Sorting (Unicode Collation)

- **Task ID:** `locale-sorting`
- **Target Integration Branch:** `integration/locale-sorting`
- **Target Integration Worktree:** `../obj-integration-locale-sorting`
- **Base Revision:** `9d67e53b3a` (`main`)
- **Recommended Order:** 4 of 6 (independent; no on-disk format bump; adds optional `icu_collator` + `icu_locale` dependency under `locale-sort` feature)
- **Status:** Design locked — pending user authorization to start

---

## 1. Problem & Motivation

All string sorting in `obj-core` and `obj-cli` currently compares UTF-8 bytes directly (`a.cmp(b)`):
- `FieldIndex` stores `ScalarKey::String` in raw UTF-8 byte order (`crates/core/src/storage/flat.rs:345`).
- Resident `Collection` computed sort compares 32-byte UTF-8 prefixes and raw `str::cmp` (`crates/core/src/query/sort.rs:7-24, 151-166`).
- `FileCollection` computed/metadata/prefix sorting compares `ScalarKey::cmp` (`crates/core/src/ingestion/files/scan.rs:87-114`).
- `obj-cli` multi-collection sorted merging compares `Value::compare_scalar` (`crates/cli/src/runner.rs:724-751`).

For real literary and multilingual datasets like Musenalm (German titles/names containing `Ä`, `Ö`, `Ü`, `ä`, `ö`, `ü`, `ß`), raw UTF-8 byte order puts `"Zürich"` before `"Ährenlese"` (`'Z'` = `0x5A` < `'Ä'` = `0xC3 0x84`) and `"a"` after `"Z"` (`'Z'` = `0x5A` < `'a'` = `0x61`).

This task adds **Unicode Collation Algorithm (UCA) / CLDR locale-aware string sorting** powered by **ICU4X** (`icu_collator` + `icu_locale`), configurable per `Sort` clause (inline `COLLATE` syntax, Rust API, CLI `--locale`, and `obj.json`) with configurable strength and natural numeric ordering.

---

## 2. Locked Scope, Non-Goals & Architectural Decisions

All major architectural decisions below are **final**. Do not deviate from them or invent alternative abstractions.

### Locked Decisions

1. **Approved dependency & feature gating (`crates/core/Cargo.toml`):**
   - Add an optional Cargo feature on `obj-core`:
     ```toml
     [features]
     file-ingestion = ["dep:tokio", "dep:memmap2", "dep:memchr"]
     locale-sort = ["dep:icu_collator", "dep:icu_locale"]
     ```
   - Pin exact versions (`=x.y.z`, ICU4X 2.x with compiled CLDR data enabled, default features on `icu_collator` and `icu_locale`) in `crates/core/Cargo.toml` matching the repo's exact-version pinning policy.
   - Enable `locale-sort` in `crates/cli/Cargo.toml` (always on for CLI/TUI) and in `crates/loader-json/Cargo.toml` (dev-dependency or feature for `bench_musenalm_json`).
   - Keep `cargo test -p obj-core --no-default-features` compiling cleanly with zero warnings (without ICU4X, any `Sort` with `collation.is_some()` returns `Err(Error::InvalidPredicate("locale-aware sorting requires the locale-sort feature"))`).
2. **Zero on-disk index format changes.**
   - Do **not** alter `FlatFieldStore` key order or bump `SEG_FORMAT_VERSION` / `MANIFEST_FORMAT_VERSION`. Field indexes remain raw UTF-8 ordered for exact/range queries and default uncollated sorting.
3. **Public data model (`crates/core/src/query/collation.rs` & `query/mod.rs`):**
   - Add `CollationStrength` and `SortCollation`:
     ```rust
     /// Unicode Collation Algorithm comparison level.
     #[derive(serde::Deserialize, serde::Serialize, Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
     #[serde(rename_all = "lowercase")]
     pub enum CollationStrength {
         /// Base letters only (ignores accents and case: "a" == "Á" == "A").
         Primary,
         /// Base letters and diacritics (ignores case: "a" == "A" < "ä").
         Secondary,
         /// Base letters, diacritics, and case (CLDR default).
         #[default]
         Tertiary,
         /// Includes punctuation/shifted differences.
         Quaternary,
         /// Code-point tie-breaker after quaternary.
         Identical,
     }

     /// Locale-aware Unicode collation settings for one `Sort` key.
     #[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq, Hash)]
     #[serde(deny_unknown_fields)]
     pub struct SortCollation {
         /// BCP-47 locale identifier (e.g. `"de-DE"`, `"en-US"`, `"sv-SE"`, `"und"`).
         pub locale: String,
         /// UCA comparison strength (default: `CollationStrength::Tertiary`).
         #[serde(default)]
         pub strength: CollationStrength,
         /// Compare embedded digit runs numerically (`"item2" < "item10"`).
         #[serde(default)]
         pub numeric: bool,
     }
     ```
   - Extend `Sort` in `crates/core/src/query/mod.rs:195-199`:
     ```rust
     #[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq)]
     #[serde(deny_unknown_fields)]
     pub struct Sort {
         pub path: Target,
         #[serde(default)]
         pub direction: SortDirection,
         #[serde(default)]
         pub collation: Option<SortCollation>,
     }
     ```
   - Adding `#[serde(default)]` preserves 100% backwards compatibility with existing JSON/Serde queries.
4. **Inline query syntax (`crates/core/src/query/parser.rs`):**
   - Extend `sort_clause` (`parser.rs:169-179`) to parse an optional `COLLATE` clause between `<path>` and `[ASC|DESC]` (and also accept `[ASC|DESC]` before `COLLATE`? Lock ONE canonical order to keep grammar unambiguous: `<path> [COLLATE <string>] [ASC|DESC]`):
     - Example: `SORT BY preferred_title COLLATE "de-DE" ASC`
     - Example: `SORT BY preferred_title COLLATE "de-DE" DESC, year ASC`
     - Optional shorthand suffixes inside the quoted collation spec OR BCP-47 Unicode extensions:
       - Support standard BCP-47 tags directly via `icu_locale::Locale::try_from_str` (including Unicode extensions like `"de-DE-u-kn-true"` or `"de-DE-u-ks-level1"`), **AND** support readable suffix modifiers separated by `:` inside the string:
         - `"de-DE"` -> `locale: "de-DE", strength: Tertiary, numeric: false`
         - `"de-DE:primary"` / `":secondary"` / `":tertiary"` / `":quaternary"` / `":identical"`
         - `"de-DE:numeric"` or `"de-DE:primary:numeric"` (any order after the first `:`, rejecting unknown modifiers with `Error::FilterSyntax`).
   - Implement `SortCollation::parse(spec: &str) -> Result<Self, Error>` and validate locale syntax during query planning (`sort::validate`), NOT lazily mid-sort!
5. **Exact planner routing rule (`crates/core/src/query/plan.rs:192-212`) — CRITICAL CORRECTNESS RULE:**
   - A `FieldIndex` stores strings in raw UTF-8 byte order, NOT collated order.
   - Therefore, in `plan_indexes`:
     - If `sort.path.metadata().is_some()`: `SortRoute::Metadata` / `SortRoute::MetadataPrefix` is STILL valid (metadata sorting happens in memory via `compare_key_slices`, which WILL use the compiled collator!).
     - If `sort.path.data().is_some()` AND `sort.collation.is_some()`: **NEVER select `SortRoute::Indexed` or `SortRoute::IndexedPrefix`!** Always route to `SortRoute::Computed`!
     - If `sort.path.data().is_some()` AND `sort.collation.is_none()` (even if a *secondary* tie-breaker `query.sort[1]` has `collation.is_some()`): `SortRoute::IndexedPrefix` IS still valid because primary ordering is uncollated and secondary buckets are sorted via `computed_order` / `prefix_page` using `query.sort[1..]`'s collators!
6. **Non-string types and missing values remain completely unchanged:**
   - `Null` / missing values (`None`) ALWAYS sort **last** regardless of `SortDirection` or `SortCollation`.
   - Type rank order remains `Bool < Number < String < Null/Missing` (matching `ScalarKey` and `Literal::compare_scalar`).
   - `SortCollation` ONLY affects `String` vs `String` comparisons (and `Key::Text` vs `Key::Text`).
   - Ties under a lower strength (e.g., `"a"` vs `"A"` under `Primary`) break deterministically by the next `Sort` clause, and finally by physical/logical record `ordinal` ascending (existing tie-breaker).
7. **NO 32-byte UTF-8 prefix shortcut for collated keys (`crates/core/src/query/sort.rs`):**
   - **CRITICAL GOTCHA:** `sort.rs` currently stores `Key::Text(Prefix)` with the first 32 raw UTF-8 bytes and short-circuits `a.bytes.cmp(&b.bytes)` whenever prefixes differ. That is **INVALID** under Unicode collation (e.g., `"ä..."` vs `"z..."`, or `"A..."` vs `"b..."`).
   - When `sorts[i].collation.is_some()`, extract `Key::CollatedText(Box<str>)` (full string) and compare via `collators[i].compare(a, b)`!
   - When `sorts[i].collation.is_none()`, keep the existing zero-allocation `Key::Text(Prefix)` fast path 100% untouched (zero performance regression on default uncollated sorts!).
8. **Phase-1 top-k retainer MUST use the same collators (`crates/core/src/ingestion/files/scan.rs`):**
   - `RetainStrategy::Computed` currently stores `directions: Arc<[SortDirection]>` and compares via `compare_key_slices`.
   - Upgrade it to store `comparators: Arc<[CompiledSort]>` (each holding `{ direction: SortDirection, collation: Option<CompiledCollation> }`) so Phase-1 payload retention uses the **exact same order** as Phase-2 `computed_page`!
9. **Multi-collection merge in `obj-cli` MUST use the same collators (`crates/cli/src/runner.rs`):**
   - `execute_multi_sorted` (`runner.rs:567-751`) sorts merged hits across collections using `compare_sort_values`. Compile `CompiledCollation` once per `Sort` clause and pass it into `compare_sort_values` so multi-collection sorted output matches single-collection output identically.
10. **Collator compilation cost:**
    - Compile `icu_collator::CollatorBorrowed` (or `Collator` wrapped in `Arc` — check `Send + Sync` on ICU4X 2.x `CollatorBorrowed<'static>` / `Collator`!) **once per `Sort` clause per query**, NEVER per record comparison!
    - Expose a public helper `pub struct CompiledCollation` (or `pub fn compare_str(&self, a: &str, b: &str) -> Ordering`) from `obj-core` so `obj-cli`'s multi-collection merger doesn't need to depend directly on `icu_collator`!

### Explicit Non-Goals

- Do **not** build locale-specific collated `FieldIndex` dictionaries on disk (collated sorts use `SortRoute::Computed` / `Metadata`).
- Do **not** change filter range comparisons (`title >= "A"`) to use collation (filter `<`/`<=`/`>`/`>=` stays raw UTF-8 / `:lower` Unicode case-folded).
- Do **not** auto-detect OS system locale via `sys-locale` (default remains raw UTF-8 byte order unless caller/CLI/config explicitly sets a locale, keeping query results deterministic across machines).

---

## 3. Detailed Architecture & Step-by-Step Implementation Specification

Follow `docs/human/coding_style.md` and `docs/human/TIGER_STYLE.md` throughout:
- Doc-comment every `struct` and `enum`, plus every subtle invariant.
- Put all tests in separate `*.test.rs` files.
- Keep every function `<= 70` lines and every line `<= 100` columns.
- Average at least 2 assertions per function.
- Zero `unsafe` code.

---

### Step 1: Collation Module (`crates/core/src/query/collation.rs`)

Create `crates/core/src/query/collation.rs` and `crates/core/src/query/collation.test.rs`.
Declare `pub(crate) mod collation;` in `crates/core/src/query/mod.rs` and re-export `CollationStrength`, `CompiledCollation`, `SortCollation` in `crates/core/src/query/mod.rs` and `crates/core/src/lib.rs`.

#### Structs & Methods

```rust
/// Compiled, thread-safe Unicode collator ready for repeated string comparisons.
#[derive(Clone)]
pub struct CompiledCollation {
    #[cfg(feature = "locale-sort")]
    inner: std::sync::Arc<icu_collator::Collator>,
    #[cfg(not(feature = "locale-sort"))]
    _private: (),
}
```
*(Verify during implementation whether ICU4X 2.x exposes `CollatorBorrowed<'static>` or `Collator` implementing `Send + Sync`; wrap in `Arc` so `CompiledCollation` is cheaply `Clone + Send + Sync + 'static`.)*

Implement:
1. `SortCollation::new(locale: impl Into<String>) -> Self` (default `Tertiary`, `numeric: false`).
2. `SortCollation::parse(spec: &str) -> Result<Self, Error>`:
   - Split `spec` on `':'`: first part is `locale` (must be non-empty), remaining parts are case-insensitive modifiers:
     - `"primary"` -> `strength = Primary`
     - `"secondary"` -> `strength = Secondary`
     - `"tertiary"` -> `strength = Tertiary`
     - `"quaternary"` -> `strength = Quaternary`
     - `"identical"` -> `strength = Identical`
     - `"numeric"` -> `numeric = true`
     - duplicate strength modifier or unknown modifier -> `Err(Error::InvalidPredicate("invalid collation specification"))`.
3. `CompiledCollation::compile(spec: &SortCollation) -> Result<Self, Error>`:
   - Under `#[cfg(feature = "locale-sort")]`:
     - Parse `spec.locale` via `icu_locale::Locale::try_from_str(&spec.locale)` -> map error to `Err(Error::InvalidPredicate("invalid BCP-47 locale"))`.
     - Build `icu_collator::CollatorPreferences::from(&locale)` and `icu_collator::options::CollatorOptions`:
       - Set `strength` from `spec.strength`.
       - If `spec.numeric`, set `numeric = Some(NumericOrdering::On)` (or `CollatorPreferences.numeric_ordering = Some(CollationNumericOrdering::True)` per exact ICU4X 2.x API).
     - Construct `Collator::try_new(prefs, options)` -> map error to `Err(Error::InvalidPredicate("failed to initialize collator"))`.
   - Under `#[cfg(not(feature = "locale-sort"))]`:
     - Return `Err(Error::InvalidPredicate("locale-aware sorting requires the locale-sort feature"))`.
4. `CompiledCollation::compare(&self, left: &str, right: &str) -> std::cmp::Ordering`:
   - Calls `self.inner.compare(left, right)` (under `locale-sort`).
5. Internal comparator bundle used by `sort.rs`, `scan.rs`, and `files.rs`:
   ```rust
   /// Compiled direction and optional Unicode collator for one sort key.
   #[derive(Clone)]
   pub(crate) struct CompiledSort {
       pub(crate) direction: crate::SortDirection,
       pub(crate) collation: Option<CompiledCollation>,
   }

   impl CompiledSort {
       pub(crate) fn compile_all(sorts: &[crate::Sort]) -> Result<Vec<Self>, Error> { ... }
   }
   ```
   - `CompiledSort::compile_all` validates every `Sort.collation` upfront and returns `Vec<CompiledSort>` (assert `result.len() == sorts.len()`).
   - Provide `pub(crate) fn compare_str(&self, left: &str, right: &str) -> Ordering`:
     - Uses `collation.compare(left, right)` if `Some`, else `left.cmp(right)`.
     - Reverses ordering if `self.direction == SortDirection::Descending`.

---

### Step 2: Query Parser & Planner Updates (`crates/core/src/query/parser.rs`, `plan.rs`, `sort.rs`)

1. **`crates/core/src/query/parser.rs` (`sort_clause`, L169-179):**
   - After `let path = self.target()?; self.space();`:
   - Check `let collation = if self.eat_keyword("collate") { self.space(); let spec = self.string(false)?; Some(SortCollation::parse(&spec)?) } else { None };`
   - Then parse optional `ASC` / `DESC` as before.
   - Return `Ok(Sort { path, direction, collation })`.
   - Note: `SortCollation::parse` errors at parse time on malformed `:modifier` tokens; full BCP-47 locale validation runs in `sort::validate` so `Query::parse` and Serde-constructed `Query` validate identically.
2. **`crates/core/src/query/sort.rs` (`validate`, L49-58):**
   - In addition to rejecting `PathStep::Each`, validate every `sort.collation` by compiling it (or calling `CompiledCollation::compile`), so `explain()` and `execute()` reject bad locales immediately before scanning any records!
3. **`crates/core/src/query/plan.rs` (`plan_indexes`, L192-212):**
   - In the `Some(sort)` data-sort branch:
     ```rust
     Some(sort) if sort.collation.is_some() => SortRoute::Computed,
     Some(sort) => {
         let index = indexes.iter().position(|index| {
             index.can_order(sort.path.data().expect("data sort"), segment_count)
         });
         ...
     }
     ```
   - For metadata sorts (`sort.path.metadata().is_some()`): `SortRoute::Metadata` / `MetadataPrefix` remains unchanged because `metadata_page` uses `compare_key_slices` with compiled collators.

---

### Step 3: Resident `Collection` Collated Sort (`crates/core/src/query/sort.rs`)

Update `crates/core/src/query/sort.rs`:
1. Extend `enum Key`:
   ```rust
   enum Key {
       Null,
       Bool(bool),
       Number(NumberKey),
       Text(Prefix),
       /// Full UTF-8 string retained when Unicode collation prevents byte-prefix shortcuts.
       CollatedText(Box<str>),
   }
   ```
2. Update `computed_order` to accept `sorts: &[Sort]` and compile `compiled = CompiledSort::compile_all(sorts)?` once at the start of `computed_order`.
3. Update `extract_key` (`sort.rs:93-115`):
   - Pass `collated: bool` (`compiled[slot].collation.is_some()`).
   - For `Event::Text(s)`:
     - If `collated`: return `Key::CollatedText(s.into())`.
     - Else: keep existing `Key::Text(Prefix::from(s))`.
4. Update `compare` (`sort.rs:136-178`):
   - Match `(Key::CollatedText(a), Key::CollatedText(b))` -> `compiled[i].collation.as_ref().expect("collated key").compare(a, b)` (then reverse for `Descending`).
   - Keep `(Key::Text(a), Key::Text(b))` byte-prefix path 100% unchanged!
   - Keep cross-type rank `Key::rank` assigning `CollatedText` the exact same rank (`2`) as `Text`.

---

### Step 4: `FileCollection` Collated Sort & Phase-1 Retainer (`crates/core/src/ingestion/files/scan.rs` & `query/files.rs`)

1. **`crates/core/src/ingestion/files/scan.rs`:**
   - Update `compare_keys` and `compare_key_slices`:
     ```rust
     pub(crate) fn compare_keys(
         a: Option<&ScalarKey>,
         b: Option<&ScalarKey>,
         spec: &CompiledSort,
     ) -> Ordering {
         match (a, b) {
             (None, None) => Ordering::Equal,
             (None, Some(_)) => Ordering::Greater,
             (Some(_), None) => Ordering::Less,
             (Some(ScalarKey::String(x)), Some(ScalarKey::String(y))) => spec.compare_str(x, y),
             (Some(x), Some(y)) => {
                 let order = x.cmp(y);
                 if spec.direction == SortDirection::Descending {
                     order.reverse()
                 } else {
                     order
                 }
             }
         }
     }
     ```
     - Note: Check `ScalarKey::Null` vs `None` — preserve exact existing behavior of `compare_keys` in `scan.rs:87-97`! (Specifically, inspect lines 87-114 of `scan.rs` before editing so `ScalarKey::Null` handling stays identical!)
   - Update `RetainStrategy::Computed`:
     - Replace `directions: Arc<[SortDirection]>` with `sorts: Arc<[CompiledSort]>`.
     - Update `RetainRank::cmp` (`scan.rs:163`) to call `compare_key_slices(&self.keys, &other.keys, &self.sorts)`.
2. **`crates/core/src/query/files.rs`:**
   - Compile `compiled_sorts: Arc<[CompiledSort]> = Arc::from(CompiledSort::compile_all(&query.sort)?)` once in `execute` right after `plan_file_query`.
   - Pass `&compiled_sorts` to:
     - `RetainStrategy::Computed { top_k, sorts: compiled_sorts.clone() }`
     - `metadata_page` (uses `&compiled_sorts`)
     - `prefix_page` (uses `&compiled_sorts[prefix..]`)
     - `computed_page` (uses `&compiled_sorts`)

---

### Step 5: CLI & TUI Integration (`crates/cli/`)

1. **CLI Arguments (`crates/cli/src/args.rs`):**
   - Add `--locale <BCP47>` (default locale applied to `--sort` clauses that don't specify a collation).
   - Add `--collation-strength <primary|secondary|tertiary|quaternary|identical>` (requires `--locale` or applies to `"und"` if set without `--locale` — lock: if `--collation-strength` or `--numeric-sort` is set without `--locale`, default `locale` to `"und"`).
   - Add `--numeric-sort` (sets `numeric: true` on the default collation).
2. **`obj.json` Config (`crates/cli/src/config.rs`):**
   - Add optional `#[serde(default)] pub locale: Option<String>` on `ConfigFile` and `CollectionConfigFile` (collection overrides workspace default; CLI `--locale` overrides both).
   - Store parsed `default_collation: Option<SortCollation>` on `WorkspaceConfig` / `CollectionSpec`.
3. **Query Builder & Multi-Collection Merge (`crates/cli/src/runner.rs`):**
   - In `build_query`: attach default `SortCollation` to any `Sort` clause whose `collation` is `None`.
   - In `execute_multi_sorted` (`runner.rs:567-751`): compile `CompiledSort::compile_all(&query.sort)?` (or `Vec<Option<CompiledCollation>>` using `obj_core::CompiledCollation::compile`) and pass into `compare_sort_values` (`runner.rs:724-751`):
     - When both values are `Value::String(a)` and `Value::String(b)` and `collation` is `Some(c)`: use `c.compare(a, b)` (reversed if `Descending`).
     - Otherwise delegate to existing `Value::compare_scalar`.
4. **TUI Sort Picker (`crates/cli/src/tui/app.rs`, `view.rs`):**
   - Preserve the configured `default_collation` when toggling sort fields/directions in the Sort overlay, and display active locale (e.g. `SORT: preferred_title ↑ [de-DE]`) in the status bar when non-`None`.

---

## 4. Incremental Commit Plan

1. **Commit 1 (`collation core`):** Add `icu_collator` + `icu_locale` behind `locale-sort` feature in `crates/core/Cargo.toml`, implement `crates/core/src/query/collation.rs` + `collation.test.rs`, add `Sort.collation`, parser `COLLATE` syntax, and `sort::validate`.
2. **Commit 2 (`core execution`):** Wire `plan.rs` (`SortRoute::Computed` on collated data sort), `sort.rs` (`Key::CollatedText`), `scan.rs` (`CompiledSort` + `RetainStrategy::Computed`), and `files.rs` (`metadata_page`, `prefix_page`, `computed_page`) + full parity unit tests.
3. **Commit 3 (`cli + tui + bench`):** Wire CLI `--locale` / `--collation-strength` / `--numeric-sort`, `obj.json` `locale`, `runner.rs` multi-collection collated merge, TUI status display, and Musenalm collated sort regression cases in `bench_musenalm_json/main.rs`.

---

## 5. Verification, Unit Test Matrix & Benchmark Regression Plan

### Required Commands
```bash
cargo fmt --check
cargo test --workspace --all-targets --all-features
cargo test -p obj-core --no-default-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo run --release --example bench_musenalm_json -p obj-loader-json
```

### Required Unit Tests (`crates/core/src/query/collation.test.rs`)
1. **German vs Swedish locale divergence:** Sort `["Ähren", "Zürich", "Öl", "Aachen", "äpfel"]`:
   - `de-DE` (standard DIN 5007-1): `"Aachen" < "Ähren" < "äpfel" < "Öl" < "Zürich"` (umlauts fold near base letters, NOT after `'Z'`).
   - `sv-SE`: `'Ä'` and `'Ö'` sort **after** `'Z'`!
   - Uncollated (`None`): raw UTF-8 puts `'A' < 'Z' < 'Ä' < 'Ö' < 'ä'`.
2. **Strength levels:**
   - `Primary`: `"cafe"`, `"Café"`, `"CAFE"` tie (broken deterministically by record ordinal).
   - `Secondary`: `"cafe" == "CAFE" < "Café"`.
   - `Tertiary`: `"cafe" < "CAFE" < "Café"`.
3. **Numeric ordering (`numeric: true`):** `"vol 2" < "vol 10" < "vol 100"` (vs `"vol 10" < "vol 100" < "vol 2"` when `numeric: false`).
4. **Long string (> 32 bytes) collation parity:** Verify strings differing only after byte 32 AND differing in byte 0 (`"Ä" + 40*'a'` vs `"Z" + 40*'a'`) sort identically on `Collection` and `FileCollection` (catches any accidental 32-byte `Prefix` usage!).
5. **Planner route & index bypass:** Verify `explain()` returns `SortRoute::Computed` for `SORT BY title COLLATE "de-DE" ASC` even when `title` has a `scalar_order` field index, while `SORT BY year ASC, title COLLATE "de-DE" ASC` returns `SortRoute::IndexedPrefix` and sorts tied years by `de-DE`.
6. **Phase-1 retainer consistency (`FileCollection`):** Top-`k` (`limit = 5`, `offset = 2`) with `FileDelivery::Bytes` and `COLLATE "de-DE"` returns exact same ordered IDs and payloads as `FileDelivery::Locator` and `Collection`.
7. **Metadata collated sort:** `SORT BY @file.name COLLATE "de-DE:numeric" ASC` sorts filenames naturally with 0 file opens.
8. **Error handling:** Invalid BCP-47 tag (`"not_a_real_locale_!!!"`), invalid modifier (`"de-DE:bogus"`), and `--no-default-features` error path.
9. **CLI multi-collection merge (`crates/cli`):** Two collections sorted by `title COLLATE "de-DE"` merge in exact collated order.

### Required Benchmark Regression Cases (`crates/loader-json/examples/bench_musenalm_json/main.rs`)
Add a `collation_bench(collections)` section verifying:
1. `entries`: `SORT BY preferred_title COLLATE "de-DE" ASC` (`limit = 25`, verify first/last title ordering matches independent ICU4X sort over all 4,928 entries and `"Ä..."` sorts before `"B..."`, not after `"Z..."`).
2. `entries`: `year >= 1800 && year < 1810 SORT BY year ASC, preferred_title COLLATE "de-DE:primary" ASC` (verifies `IndexedPrefix` + secondary collated bucket sort).
3. Verify uncollated 150-query Musenalm pass has **zero performance regression** vs base revision.


## Implementation report

Completed `locale-sorting` on 2026-12-01 on `integration/locale-sorting`. Implementation started from merged main `92f4eb5921`. The design document names the earlier comparison revision `9d67e53b3a`.

### Implementation

- `4794113154` added the optional `locale-sort` feature, exact ICU4X 2.4.0 dependencies with compiled data, public collation settings, Serde defaults, inline COLLATE syntax and planning-time validation. The CLI enables the feature. JSON loader benchmarks enable it through a development dependency.
- `e27ffa5eee` shared planned comparators across resident and file-backed sorting, worker payload retention, metadata sorting and prefix buckets. A collated primary data key uses computed ordering and retains its full text. An uncollated indexed primary can still use the field index with a collated secondary key. Metadata prefixes compare equivalence using the same ICU collator as sorting.
- `cd397476a5` added CLI flags, workspace and collection defaults, multi-collection merging, TUI locale badges and sort-picker coverage. Explicit inline collation takes priority. A standalone `--sort` can issue a sorted query. The two benchmark cases verify each returned ordinal against an independent in-memory ordering.
- All implementation commits are on the integration branch. The index representation and on-disk format versions are unchanged.

### Validation

Using rustc 1.100.0 on Linux:

- `cargo fmt --check` and `cargo clippy --workspace --all-targets --all-features -- -D warnings` passed.
- `cargo test --workspace --all-targets --all-features` passed all 325 tests.
- `cargo test -p obj-core --no-default-features` passed 150 unit tests and three doctests. Its normal dependency tree contains no ICU crates. Planning a collated query in this configuration reports the required feature.
- `cargo run --release --example bench_musenalm_json -p obj-loader-json` passed all 150 ordinary query count and page-size checks. German title order over all 4,928 entries returned the expected 25 ordinals in 7.96 ms. Sorting the 741 entries dated 1800–1809 by indexed year and German primary-strength title returned the expected 25 in 0.53 ms.
- The uncollated 150-query pass was timed with the three release binaries in rotating order, 12 runs per revision. Median query-pass times were 682.79 ms for the implementation, 690.74 ms for merged main and 692.59 ms for the specification revision. Neither comparison showed a median regression. These are elapsed-time measurements on the local machine.

### Behavior and scope decisions

- A merged page requires one comparator per key. A selection with a shared collection default uses it. When collection defaults differ, the workspace default applies to the whole selection. The CLI locale overrides both levels. Strength or numeric flags used alone select `und`.
- The specification describes explicit null both as always last and as retaining the existing ordering. Following its compatibility and string-only comparison requirements, explicit JSON null retains its existing scalar rank and missing fields remain last in either direction.
- No preferred title in this fixture begins with Ä. The benchmark checks the full fixture order and separately asserts that German Ährenlese precedes Briefe. Resident and file-backed tests include initial umlauts and German/Swedish divergence.
- The integration worktree is `/home/simon/source/obj-integration-locale-sorting`, retained for merge. There were no subordinate worktrees or outstanding issues.

### Review Polish

- Fixed `default_collation` precedence in `crates/cli/src/config.rs` so `--numeric-sort` and `--collation-strength` preserve a configured `obj.json` locale (falling back to `"und"` only when neither `--locale` nor `obj.json` sets a locale), and parse collation modifier specs via `SortCollation::parse`.
- Extracted `collection_from_config` and `adhoc_collection` from `from_file` / `from_adhoc` to stay within the 70-line TigerStyle limit, and moved `#[cfg(test)] mod tests;` to the bottom of `crates/core/src/query/collation.rs` with clean vertical spacing.
- Re-validated `cargo fmt --check`, workspace tests, `--no-default-features`, and strict clippy.
