# Task: Query Modifiers (`:lower`, `:null`, `:exists`, `:length`) & No-`[*]` Field Index Registration

- **Task ID:** `query-modifiers`
- **Target Integration Branch:** `integration/query-modifiers`
- **Target Integration Worktree:** `../obj-integration-query-modifiers`
- **Base Revision:** `a841784933` (`main`)
- **Status:** Design locked — pending user authorization to start

---

## 1. Problem & Motivation

Two tightly coupled gaps limit query expressiveness and index utilization in `obj-core`:

1. **Missing `:modifier` syntax:** Users cannot write `:lower`, `:null`, `:exists`, or `:length` directly in filter expressions. `bench_musenalm_json/main.rs` currently translates ~20 queries by hand into workaround filters (`data.description != null || data.description = null`, `contributors[0] != null || contributors[0] = null`, etc.), and `name:lower = "goethe"` cannot be expressed at all.
2. **`[*]` mismatch on field index registration:** Currently, registering an array-traversed field requires `[*]` (e.g., `contributors[*].type`, `language[*]`, `contributors[*].conjecture`), whereas queries naturally use dotted paths without `[*]` (`contributors.type ?= "Autor:in"`, `contributors.conjecture ?= true`, `language ?= "ger"`). Because `choose_access` checks exact `field == p.path` equality and `walk.rs` marks implicit array traversal as `has_implicit_array = true` (disabling the index!), **15+ Musenalm queries miss their built field indexes** — causing `Q097`/`Q098` to full-scan 133,948 files (~78 ms each) and `Q096` to FTS-prefilter 70,390 files (~46 ms) instead of 0-scan exact field lookups!

Combining both in one task gives clean, `[*]`-free index path registration AND fast indexed evaluation for `:exists`, `:null`, `:length`, and `:lower`.

---

## 2. Locked Scope & Design Decisions

### Part A: No-`[*]` Field Index Registration & Multivalued Field Indexes
- **Registering plain dotted paths without `[*]`** (e.g., `contributors.type`, `contributors.conjecture`, `contributors.uncertain`, `language`, `carrier_type`, `items.owner`, `items.media`, `media`, `musenalm_type`, `data.gnd.gender.label`) transparently traverses arrays during indexing!
- **How `walk.rs` changes:**
  - When routing a `PathStep::Key(_)` step and encountering an `Event::Array`, instead of setting `has_implicit_array = true` and abandoning the branch, **descend into every array element** with the same `Prefix` node active (matching `record::select` query semantics!) and mark the field segment `is_multivalued = true` (`scalar_order = false`).
  - When a target field's own value is an `Event::Array` (terminal array, e.g. `language: ["ger", "fre"]`):
    - Emit `ScalarKey::EmptyArray` (if len == 0) or `ScalarKey::NonEmptyArray` (if len > 0) — preserving `:length = 0 / > 0` and `= []`!
    - **AND** emit every scalar element inside the array into the same `FieldSegment` dictionary (recursively if nested arrays), setting `is_multivalued = true` and `scalar_order = false`.
  - If a user/schema still passes `[*]` in a legacy path (or we normalize `PathStep::Each` out when registering — see details below), both stay consistent; canonical registration syntax omits `[*]`.
- **How `FieldIndex::prepare` (`field.rs`) handles `is_multivalued`:**
  - When `is_multivalued == false` (single-valued field): unchanged — `Exact` for both `Quantifier::Any` and `Quantifier::All`, and `scalar_order = true` for `SORT BY`.
  - When `is_multivalued == true`:
    - `Quantifier::Any` (`?=`, `?>`, `?>=`, `?<`, `?<=`) on scalar literals → **`AccessRoute::Exact` (`verify: false`, 0 file scans!)** because the posting for key `V` is the exact set of records with *at least one* element equal to `V`.
    - `Quantifier::All` (`=`, `<`, etc.) on scalar literals → postings cannot prove *every* element matches; for `=` return `AccessRoute::Candidates` (`verify: true`) narrowed by the posting for `V` (Wait: note an empty array `[]` satisfies universal `=` in `obj`? Verify empty-array universal semantics and union `EmptyArray` into candidates if universal `=` accepts `[]`!), or fall back to scan for non-Eq ranges.
    - Container `EmptyArray` (`= []`) / `:length = 0` / `:length > 0` → **`AccessRoute::Exact` (0 scans!)** via `ScalarKey::EmptyArray` / `ScalarKey::NonEmptyArray`.
    - `SORT BY` → `scalar_order` is `false` when `is_multivalued == true` (falls back to computed sort / rejects ambiguous multivalued sort as before).

### Part B: Supported Modifiers (`:exists`, `:null`, `:length`, `:lower`)
**Explicitly out of scope:** `:?` (non-empty check) is **dropped** per user decision.

Grammar extension in `crates/core/src/query/parser.rs`:
```text
term := target (":" modifier)? quantifier? operator operand
modifier := "exists" | "null" | "length" | "lower"
```

#### 1. `:exists` (`= true | false`, `!= true | false`)
- Tests whether the path resolves to **at least one** value in the record (including explicit `null`, `""`, `[]`, `{}`). Missing field/intermediate key → `false`.
- Requires `=` or `!=` and a boolean literal operand (`true` / `false`).
- **Indexed fast path (O(1), 0 scans):**
  - Add a `present: Slots` bitmap per `(segment, field)` in `FieldSegment`.
  - Add a 1-bit `all_present` flag: when every slot `0..count` in the segment has the field present, **0 bitmap bytes** are stored on disk or in RAM!
  - Lookup: `:exists = true` → `present`; `:exists = false` → `Slots::all(count) - present`.
- **Unindexed fallback:** Exact evaluation in `predicate.rs` via `path.visit`.

#### 2. `:null` (`= true | false`, `!= true | false`)
- Tests whether the path resolves to an **explicit JSON `null`** (distinct from missing!).
- Missing field → `false` for `:null = true`, `true` for `:null = false`.
- Multivalued path (e.g. `[null, "a"]`) → `:null = true` is true if any selected occurrence is `null`.
- Requires `=` or `!=` and a boolean literal operand.
- **Indexed fast path (0 extra storage, 0 scans):**
  - Single O(log K) point lookup of `ScalarKey::Null` (`TAG_NULL = 0`, already in `FlatFieldStore`!).
  - `:null = false` → `Slots::all(count) - null_slots`.
- **Unindexed fallback:** Exact evaluation in `predicate.rs`.

#### 3. `:length` (`=`, `!=`, `<`, `<=`, `>`, `>=` with numeric operand, optional `?` quantifier)
Supports **both arrays AND strings**:
- **Arrays:** Number of elements in the array.
  - **Indexed fast path (0 extra storage, 0 scans):**
    - `= 0`, `<= 0`, `< 1` → exact lookup of `ScalarKey::EmptyArray`.
    - `> 0`, `>= 1`, `!= 0` → exact lookup of `ScalarKey::NonEmptyArray`.
    - Arbitrary array lengths (`>= 3`, `= 2`, `< 5`) → **stays on the scanner** (no extra length dictionary stored, per user decision!).
    - Note: when `FieldSegment` contains BOTH arrays AND strings (mixed types on the same field), combine the array `Slots` with the string-length `Slots` below!
- **Strings:** Length in Unicode scalar values (`str::chars().count()`, so `"München":length = 7`).
  - **Indexed fast path (0 extra storage, 0 file scans!):**
    - Every distinct string value is ALREADY stored as `ScalarKey::String(s)` in `FlatFieldStore`!
    - For `= 0` / `<= 0` / `< 1` on a string-only field: single O(log K) point lookup of `ScalarKey::String("")`!
    - For `> 0` / `>= 1` / `!= 0`: range scan of `ScalarKey::String` excluding `""` (or `all_strings - String("")`).
    - For ANY length comparison (`:length = 5`, `:length >= 10`, `:length < 20`): scan the contiguous `ScalarKey::String` entries directly inside the in-memory/mmap'd `FlatFieldStore` (evaluating `cmp(len(s), target)` on each distinct key and unioning matching `Slots` — **0 source-file opens!**).
- Non-array, non-string values (numbers, bools, null, objects) and missing paths do not match `:length`.

#### 4. `:lower` (`=`, `!=`, `<`, `<=`, `>`, `>=`, `~`, `!~`, with optional `?` quantifier)
- Uses **full Unicode case folding** (`unicode-casefold` / `query::text::fold_into`), matching FTS and `~i` (so `"ß"` matches `"ss"` and `"Straße":lower = "strasse"`).
- **Contains (`field:lower ~ "TEXT"`, `field:lower !~ "TEXT"`, `?~`, `?!~`):**
  - Lowers directly to `Comparison::ContainsInsensitive` / `NotContainsInsensitive` — automatically getting FTS folded-bigram pre-filtering + SIMD verification!
- **Equality (`field:lower = "text"`, `?= "text"`):**
  - Pre-filtered by `TextIndex` folded bigrams (`AccessRoute::Candidates`, `verify: true`) whenever the folded literal has ≥ 2 bytes; verified in `predicate.rs` using the caller's reusable `folded: &mut String` scratch buffer (zero per-record heap allocation!).
  - On an **indexed** field (`FieldIndex`), we can optionally ALSO check if the field dictionary has low cardinality, or use the FTS prefilter (already fast & general).
- **Range / inequality (`!=`, `<`, `<=`, `>`, `>=`):**
  - Verified in `predicate.rs` by folding the record's string value into the scratch buffer and comparing against the pre-folded RHS literal.
  - Non-string values do not match `:lower` comparisons.

---

## 3. Persistence Impact (`seg_<id>.idx` & `manifest.bin`)

Updating `FieldSegment` to store `present: Slots` + `all_present` + `is_multivalued`:
- Bump `SEG_FORMAT_VERSION` (`2` → `3`) and `MANIFEST_FORMAT_VERSION` (`4` → `5`) in [`crates/core/src/ingestion/files/persist.rs`](../../../crates/core/src/ingestion/files/persist.rs).
- Per `docs/human/coding_style.md`, no backwards compatibility with old caches is needed (`OpenError::IncompatibleVersion` triggers a clean rebuild).
- Field flags byte in `seg_<id>.idx`:
  - bit 0: `scalar_order`
  - bit 1: `is_multivalued` (replaces `has_implicit_array`)
  - bit 2: `has_terminal_array`
  - bit 3: `all_present` (when set, `present` bitmap is omitted = **0 extra bytes**!)
- When `all_present == 0`, encode `present: Slots` using existing `encode_slots` / `try_decode_slots` right alongside the field section in `seg_<id>.idx`.

---

## 4. Recommended Commit Sequence

1. **Commit 1:** No-`[*]` field index traversal & multivalued postings (`walk.rs`, `field.rs`, `plan.rs`, `flat.rs`, `persist.rs` v3 with `present: Slots` + `all_present` flag) + tests + update `fixture.rs` / `examples/musenalm/obj.json` to register plain dotted paths.
2. **Commit 2:** `Modifier` enum (`Exists`, `Null`, `Length`, `Lower`) in `query/mod.rs`, `parser.rs`, `term.rs`, and scanner evaluation in `predicate.rs` (arrays + strings for `:length`, full Unicode casefold for `:lower`) + comprehensive `filter.test.rs` tests.
3. **Commit 3:** Indexed fast paths for `:exists` (`present` bitmap), `:null` (`ScalarKey::Null`), `:length` (array `EmptyArray`/`NonEmptyArray` + string dictionary key scan with 0 file opens), and `:lower =` (FTS prefilter) + `bench_musenalm_json/main.rs` cleanup + full workspace validation & before/after Musenalm benchmarks.

---

## 5. Validation & Acceptance Criteria

- `cargo test --workspace --all-targets` passes, covering:
  - Plain dotted path registration (`contributors.type`, `contributors.conjecture`, `language`, `items.media`) hitting `AccessRoute::Exact` (`0` file scans) for `?=` queries and `AccessRoute::Candidates` / verification for universal `=` queries.
  - `:exists = true / false` (indexed 0-scan `AccessRoute::Exact`, `all_present` fast path, and unindexed scanner) distinguishing missing vs explicit `null`, `""`, `[]`, `{}`.
  - `:null = true / false` (indexed 0-scan via `ScalarKey::Null` and unindexed scanner) distinguishing missing vs explicit `null`.
  - `:length` on arrays (`= 0`, `> 0`, `!= 0` indexed 0-scan; `>= 3` scanner) and strings (all comparisons 0-scan via `FlatFieldStore` dictionary scan, plus unindexed scanner).
  - `:lower` with `=`, `!=`, `<`, `<=`, `>`, `>=`, `~`, `!~` using full Unicode case folding (`ß`/`ss`, `Ü`/`ü`, `Ä`/`ä`), verifying FTS pre-filter for `=` and `~`.
  - Persistence round-trip (`save()` / `open()` mmap & heap / `refresh()` / `compact()`) with `SEG_FORMAT_VERSION = 3`.
- **Benchmark regression coverage (`bench_musenalm_json`):**
  - Clean up manual `manifest_filter` translations so existing Musenalm cases (`Q063`, `Q067`, `Q072`, `Q077`, `Q080`, `Q084`–`Q099`, `Q103`–`Q108`, `Q110`, `Q112`–`Q118`, `Q121`–`Q123`, `Q140`, `Q147`, `Q149`, `Q150`) exercise `:exists`, `:null`, `:length` (array), `:lower` (`~`), and no-`[*]` field indexes natively.
  - Add dedicated verified regression cases to `bench_musenalm_json` (with independent oracle counts and scan-count assertions) for the new capabilities not already covered by the original 150 queries:
    - Indexed `:exists = true` and `:exists = false` (asserting 0 file scans)
    - Indexed `:null = true` and `:null = false` (asserting 0 file scans)
    - Indexed array `:length = 0` and `:length > 0` (asserting 0 file scans via `EmptyArray`/`NonEmptyArray`)
    - Indexed **string `:length`** comparisons (`= 0`, `> 0`, `>= N`, asserting 0 file scans via `FlatFieldStore` dictionary scan) + unindexed string `:length`
    - `:lower =`, `:lower !=`, and `:lower <` / `>=` (verifying FTS pre-filter pruning on `:lower =` and exact Unicode case-folding parity)
    - No-`[*]` multivalued field index queries (`Q096`, `Q097`, `Q098`, `Q084`, `Q086`, `Q087`, `Q089`–`Q094`, `Q103`, `Q104` asserting 0 file scans — projected >230 ms / >25% total pass speedup!).


## Implementation report

Completed 2026-12-01 on `integration/query-modifiers` at implementation commit `62e0a8d2f7`. The base was merged main `7b349ca642`, which includes the preceding regex work. All implementation and validation used the integration worktree at `/home/simon/source/obj-integration-query-modifiers`. It is retained for merge. There were no subordinate branches.

The parser, scanner, field index and folded text index support the four modifiers. Dotted key steps descend through nested arrays. Terminal arrays contribute shape and scalar memberships. Separate slot ranges within each scalar posting distinguish an array element from a directly selected value, including when a record contains both. Existential scalar comparisons use exact postings, while universal scalar equality verifies candidates. Empty-array literals and the array zero/nonzero length tests use exact index routes. Arbitrary array lengths still require source verification. String lengths count Unicode scalars.

Segment format 3 and manifest format 5 require rebuilding older caches. An all-present field has no persisted bitmap payload. Two additional bits in the field flags byte record whether the path can select multiple whole values and whether a whole value was a string. These let array-only length queries use shape postings directly, including after reopening the cache.

### Validation

- `cargo test --workspace --all-targets --all-features --locked --offline` passed 299 tests. `cargo test --workspace --doc --all-features --locked --offline` passed five doctests. Coverage includes mixed strings and arrays, null versus missing, Unicode folding, access routes, mmap and heap reopen, refresh, and compaction.
- `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings`, `cargo check -p obj-core --no-default-features --locked --offline`, formatting, and diff checks passed.
- Built `bench_musenalm_json` with `cargo build --release --locked --offline -p obj-loader-json --example bench_musenalm_json` for both revisions. Ran the two binaries alternately three times on Linux x86_64 with Rust 1.100.0 and the full 148,486-record Musenalm fixture. The median original 150-query pass fell from 918.3 ms to 656.8 ms (28.5%). Median summed collection build time was 328.0 ms before and 305.9 ms after. All original counts and page sizes passed in every run.
- Q096, Q097 and Q098 went from 70,390, 133,948 and 133,948 candidate scans respectively to zero. All 14 required dotted-path cases assert zero candidate scans and file opens. Fifteen additional modifier cases check independent counts from decoded entry JSON and assert scan bounds. Folded equality for the Frankfurter Taschenkalender title verified one of 4,928 entries and returned one match. All six existing regex/FTS cases also passed.
- Built and ran `bench_file_ingestion` in release mode for both revisions with `-p obj-core --features file-ingestion --example bench_file_ingestion`. Both completed the packed-file and separate-file cases with one and four workers.

The benchmark retains explicit translations for manifest-only syntax such as universal `:each`, which accepts empty arrays, and the repository-root predicate. The original task source and active copy are eligible for cleanup once this report is pushed.

### Review Polish

- Extracted helpers from `serialize_segment` (`encode_presence`, `write_fts_directory`), `Parser::atom` (`fts_leaf`, `parse_modifier`), and `Predicate::matches_rows` (`matches_presence`, `matches_length`) so every touched function stays within the 70-line TigerStyle limit.
- Added a doc comment on `enum Flatten` and invariant assertions in `storage/field.rs` (`modified`, `length_slots`, `selected_slots`).
- Added two extra verified regression cases to `modifier_bench` (`content_type:length >= 2` -> 4,903 matches / 4,928 scans; `preferred_title:lower ~ 'taschenkalender'` -> 253 matches / 352 FTS candidates), bringing `modifier_queries` to 17 passing cases.
- Re-validated `cargo fmt --check`, `cargo test --workspace`, `cargo test -p obj-core --no-default-features`, `cargo clippy --workspace --all-targets -- -D warnings`, and release `bench_musenalm_json`.
