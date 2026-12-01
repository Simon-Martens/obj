# Task: Matched-Field Evidence & Highlight Spans

- **Task ID:** `matched-field-evidence`
- **Target Integration Branch:** `integration/matched-field-evidence`
- **Target Integration Worktree:** `../obj-integration-matched-field-evidence`
- **Base Revision:** `9d67e53b3a` (`main`)
- **Recommended Order:** 3 of 6 (independent; zero new dependencies, zero on-disk format bump)
- **Status:** Design locked — pending user authorization to start

---

## 1. Problem & Motivation

Today, `obj-core` returns only a boolean match/no-match verdict per record (`Hit` / `FileResult`). Callers cannot tell **which field(s)** or **which exact UTF-8 byte spans** caused a record to match a query.

As a result, `obj-cli`'s TUI currently resorts to a fragile client-side workaround in `crates/cli/src/tui/record.rs:83-275, 316-398` and `view.rs:1667-1709`:
- It only inspects `app.search.text` as a plain substring — completely **broken for `/regex/` queries** (it searches for the literal regex syntax string!), **broken for filter predicates** (`title ~ "foo"`, `author = "Goethe"`, `title:lower = ...`), and **broken for boolean FTS clauses** (`"Goethe" || "Schiller"`).
- It highlights only the first occurrence per cell and re-walks entire decoded `Value` trees on every TUI render frame.
- CLI (`--format ndjson|table|compact`) has no way to emit match evidence for downstream scripts or search UIs.

This task adds **opt-in, zero-default-overhead matched-field evidence** in `obj-core` (collected strictly in Phase 2 on final emitted page hits — never during Phase-1 scanning) and replaces the TUI's broken heuristic with exact core-produced evidence.

---

## 2. Locked Scope, Non-Goals & Architectural Decisions

All major architectural decisions below are **final**. Do not deviate from them or invent alternative abstractions.

### Locked Decisions

1. **Zero new crate dependencies and zero on-disk format changes.**
2. **Zero overhead when disabled (Phase-2 only):**
   - **NEVER** collect `MatchEvidence` during Phase-1 candidate scanning (`FileCollection::scan_files` / `ScanQuery::evaluate` / `Collection::verify`).
   - Collect evidence **ONLY** for records that have already won pagination and are being emitted in Phase 2 (e.g., 25–100 hits on the page), OR via explicit on-demand `collect_evidence(...)` calls.
   - Default `Collection::execute` and `FileCollection::execute` do zero extra work.
3. **Public data model (`crates/core/src/query/evidence.rs`):**
   ```rust
   /// Which kind of query leaf produced a field match.
   #[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
   #[serde(rename_all = "snake_case")]
   pub enum MatchKind {
       Fts,
       Regex,
       Predicate,
       Modifier,
   }

   /// Half-open UTF-8 byte range `[start, end)` within a matched scalar's decoded text.
   #[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
   pub struct MatchSpan {
       pub start: usize,
       pub end: usize,
   }

   /// One concrete field (or metadata target) that satisfied a query leaf on a hit.
   #[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Eq, PartialEq)]
   pub struct FieldMatch {
       /// Concrete path to the matched scalar (array wildcards and implicit arrays
       /// are resolved to concrete `PathStep::Index(i)` steps).
       pub target: Target,
       /// Zero-based index of the matching leaf term in `Query` source order
       /// (same numbering as `ExplainedTerm.term_index`).
       pub term_index: usize,
       /// Leaf kind that produced this match.
       pub kind: MatchKind,
       /// Optional bounded snippet of the matched scalar text (when text/number).
       /// `spans` are ALWAYS byte offsets relative to the full decoded scalar text
       /// (NOT truncated preview offsets) unless `preview` is not truncated; see Decision 6.
       pub value: Option<String>,
       /// Sorted, non-overlapping UTF-8 byte spans inside `value` (empty for structural/numeric equality).
       pub spans: Vec<MatchSpan>,
   }

   /// All bounded match evidence collected for one hit.
   #[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, Eq, PartialEq)]
   pub struct MatchEvidence {
       pub matches: Vec<FieldMatch>,
       /// True if `max_matches` or `max_spans_per_match` capped the output.
       pub truncated: bool,
   }

   /// Bounds controlling evidence collection size per hit.
   #[derive(Clone, Copy, Debug, Eq, PartialEq)]
   pub struct EvidenceOptions {
       pub max_matches: usize,
       pub max_spans_per_match: usize,
       pub max_value_bytes: usize,
   }

   impl Default for EvidenceOptions {
       fn default() -> Self {
           Self {
               max_matches: 32,
               max_spans_per_match: 8,
               max_value_bytes: 512,
           }
       }
   }
   ```
4. **Clean `Hit` & `FileResult` integration without breaking existing callers:**
   - Add `pub evidence: Option<MatchEvidence>` to `FileResult<'a, 'b>` (`crates/core/src/ingestion/files/delivery.rs:47-51`) — always `None` on `FileCollection::execute`, populated on `FileCollection::execute_with_evidence`!
   - Keep `Hit<'a, R>` (`crates/core/src/query/mod.rs:269-272`) unchanged (`Copy`/`Clone`-friendly borrowed hit) OR add `pub evidence: Option<MatchEvidence>`?
     - **Lock:** Add `pub evidence: Option<MatchEvidence>` to `Hit<'a, R>` (it is not `Copy` today, only `{ pub ordinal: u64, pub record: &'a R }`), always `None` in `Collection::execute` and `Some(...)` in `Collection::execute_with_evidence`!
   - Also expose standalone on-demand methods for single-record detail inspection:
     - `Collection::collect_evidence(&self, query: &Query, ordinal: u64, options: &EvidenceOptions) -> Result<MatchEvidence, Error>`
     - `FileCollection::collect_evidence(&self, query: &Query, handle: RecordHandle, options: &EvidenceOptions) -> Result<MatchEvidence, Error>` (async — loads the record's bytes once and evaluates evidence!)
     - `FileCollection::execute_with_evidence<'a, E>(&'a self, query: impl Into<Arc<Query<'static>>>, delivery: FileDelivery, options: EvidenceOptions, emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>) -> Result<FileQuerySummary, ExecuteError<E>>`
       - **Important delivery rule:** Even if caller passes `FileDelivery::Locator` to `execute_with_evidence`, if the query contains any non-metadata term (FTS, Regex, or data Predicate), `execute_with_evidence` internally decodes the final page hits (using the same `deliver_bytes` + `loader.decode` pipeline as `FileDelivery::Record`) to extract `MatchEvidence`, while still setting `result.payload = None` and `result.record = None` per `FileDelivery::Locator`! For metadata-only queries with `FileDelivery::Locator`, **0 files are opened**!
5. **Exact Boolean Tree Evidence Rules:**
   - Top-level `query.terms` is an implicit `AND`.
   - `Term::And(children)`: save `mark = out.matches.len()`. Evaluate every child; if any child returns `false`, call `out.matches.truncate(mark)` and return `false`.
   - `Term::Or(children)`: evaluate **every** child branch (do NOT short-circuit on the first `true` unless `out.matches.len() >= opts.max_matches`, in which case still mark `out.truncated = true` if another branch also matches? Simpler and exact: evaluate all children while `!at_limit`, keeping evidence from every branch returning `true`, and return `any_matched`).
   - `Term::Not(inner)`: evaluate `inner` with evidence collection disabled (`collect = false`) and return `!inner_matched`. Never emit positive field evidence for a negated term.
6. **Exact `value` & `spans` Invariant (No Broken Offsets!):**
   - If `max_value_bytes == 0`: `FieldMatch.value = None`, and `spans` remain raw byte offsets into the full scalar text (useful when caller already has `Value` / `Record` in memory, e.g., TUI `View::Detail`!).
   - If `max_value_bytes > 0`:
     - If `scalar_text.len() <= opts.max_value_bytes`: `value = Some(scalar_text.to_owned())` and `spans` are exact UTF-8 byte offsets into `value` (`0 <= span.start < span.end <= value.len()`).
     - If `scalar_text.len() > opts.max_value_bytes`: slice a valid UTF-8 window centered around the first span (or `0..max_value_bytes` if no spans) using `floor_char_boundary` / `ceil_char_boundary`, and **adjust every kept `MatchSpan` by `-window_start`** (dropping spans outside the window and setting `truncated = true`) so that **INVARIANT: whenever `value` is `Some(v)`, every `span` in `spans` satisfies `span.start <= span.end && span.end <= v.len() && v.is_char_boundary(span.start) && v.is_char_boundary(span.end)`!**
7. **Exact Unicode Case-Folding Span Mapping (`folded_match_spans`):**
   - Must handle multi-byte expansions accurately (`"ß"` 2B -> `"ss"` 2B, `"İ"` 2B -> `"i\u{307}"` 3B, `"ﬃ"` 3B -> `"ffi"` 3B).
   - Never slice mid-codepoint! Always map folded byte `[f_start..f_end)` to `[byte_map[f_start].0 .. byte_map[f_end - 1].1]` where each original char `(orig_start, orig_end)` populates its folded byte positions in `byte_map`.
   - Fast path when `text.is_ascii() && folded_needle.is_ascii()`: skip `byte_map` allocation; folded byte indices equal original byte indices 1:1.
8. **Concrete Path Resolution:**
   - Every `FieldMatch` for a data field records the **concrete** `Path` taken from the root:
     - `Event::Field(name, _)` pushes `PathStep::Key(name.to_owned())`.
     - `Event::Element(_)` pushes `PathStep::Index(elem_idx)` (even when traversing via `PathStep::Each` or implicit array descent!).
   - A root scalar record (`Event::Text` at depth 0) has `Path(Vec::new())` (`@root`).
   - A metadata predicate (`@file.name ~ "foo"`, `@file.size > 1KB`) records `Target::Metadata(field)`.
9. **Path Formatting Helper (`Path::format_canonical` / `Display for Path`):**
   - Implement `std::fmt::Display for Path` and `Target` (if not already present — check `model/path.rs`!) so `FieldMatch.target` serializes cleanly in NDJSON and matches TUI `RecordRow.path` keys identically!

### Explicit Non-Goals

- Do **not** add BM25/TF-IDF relevance scoring or ranking by match count.
- Do **not** change `FileLoader::scan` or `ScanQuery` to collect evidence during Phase 1.
- Do **not** record byte offsets inside the raw JSON source file (offsets are within the decoded scalar text).

---

## 3. Detailed Architecture & Step-by-Step Implementation Specification

Follow `docs/human/coding_style.md` and `docs/human/TIGER_STYLE.md` throughout:
- Doc-comment every `struct` and `enum`, plus every subtle invariant.
- Put all tests in separate `*.test.rs` files.
- Keep every function `<= 70` lines and every line `<= 100` columns.
- Average at least 2 assertions per function.
- Zero `unsafe` code.

---

### Step 1: Span Extraction Helpers (`crates/core/src/query/evidence_spans.rs`)

Create `crates/core/src/query/evidence_spans.rs` (kept small and pure so every helper stays well under 70 lines) and unit tests in `crates/core/src/query/evidence.test.rs`:

1. **`literal_match_spans(text: &str, needle: &str, case: CaseSensitivity, max_spans: usize) -> (Vec<MatchSpan>, bool)`**:
   - `assert!(!needle.is_empty());`
   - `CaseSensitivity::Sensitive`: loop `text[pos..].find(needle)`, emit `MatchSpan { start: pos + idx, end: pos + idx + needle.len() }`, advance `pos = end` (non-overlapping). Stop at `max_spans` and set `truncated = true` if another match exists.
   - `CaseSensitivity::Insensitive`:
     - Fold `needle` once (`fold_into(needle, &mut folded_needle)`).
     - If `text.is_ascii() && folded_needle.is_ascii()`: lowercase copy of `text` into scratch, run `find` loop directly (1:1 byte indices!).
     - Else: build `folded: String` and `map: Vec<(usize, usize)>` (mapping each folded byte index to `(orig_char_start, orig_char_end)`). Run `find` loop on `folded`, map `f_start..f_end` -> `MatchSpan { start: map[f_start].0, end: map[f_end - 1].1 }`. Deduplicate/merge if two consecutive folded matches touch the same original multi-char ligature (`if let Some(last) = spans.last_mut() && span.start < last.end { last.end = last.end.max(span.end); }`).
   - Assert every returned span has `start < end && end <= text.len() && text.is_char_boundary(start) && text.is_char_boundary(end)`.

2. **`regex_match_spans(text: &str, matcher: &regex::Regex, max_spans: usize) -> (Vec<MatchSpan>, bool)`**:
   - Iterate `matcher.find_iter(text)`.
   - Skip empty matches (`m.start() == m.end()`)? Wait: `/^$/` matching `""` IS a match — include `MatchSpan { start: m.start(), end: m.end() }` (allowing `start <= end`, noting zero-width regex matches like `/^/` emit `start == end`).
   - Cap at `max_spans` and set `truncated = true` if `find_iter` has another item.

3. **`pattern_match_spans(text: &str, pattern: &Pattern, max_spans: usize) -> (Vec<MatchSpan>, bool)`**:
   - For `field ~ "a%b"` or `field ~i "a%b"` (or `field:lower ~ "a%b"`):
   - Locate each ordered literal fragment in `pattern.parts()` sequentially across `text` (using sensitive search or the `folded` + `byte_map` mapping above), returning one `MatchSpan` per matched fragment (up to `max_spans`). If `pattern.parts().is_empty()` (e.g. `"%"`), return `(Vec::new(), false)` (whole value matched).

4. **`window_value_and_spans(text: &str, spans: Vec<MatchSpan>, max_bytes: usize) -> (Option<String>, Vec<MatchSpan>, bool)`**:
   - Implements Decision 6 cleanly with `floor_char_boundary` / `ceil_char_boundary` assertions.

---

### Step 2: Tree & Path-Tracking Evidence Collector (`crates/core/src/query/evidence.rs`)

Create `crates/core/src/query/evidence.rs` and `crates/core/src/query/evidence.test.rs`.
Declare `mod evidence;` and `mod evidence_spans;` in `crates/core/src/query/mod.rs`, and re-export `EvidenceOptions`, `FieldMatch`, `MatchEvidence`, `MatchKind`, `MatchSpan` from `crates/core/src/query/mod.rs` and `crates/core/src/lib.rs`.

#### Core Evaluator Structure

```rust
/// Reusable scratch state for collecting bounded `MatchEvidence` on one record.
pub(crate) struct EvidenceCollector<'a> {
    options: EvidenceOptions,
    path_buf: Vec<PathStep>,
    folded_buf: String,
    out: MatchEvidence,
    #[cfg(feature = "file-ingestion")]
    metadata: Option<(&'a super::metadata::Metadata, &'a crate::ingestion::FileHit<'a>)>,
    #[cfg(not(feature = "file-ingestion"))]
    _marker: std::marker::PhantomData<&'a ()>,
}
```

Implement cohesive `<= 70`-line methods:
1. **`collect_query(query: &Query, record: &dyn Record, options: EvidenceOptions, ...) -> Result<MatchEvidence, Error>`**:
   - Walks `query.terms` assigning sequential `term_index: usize` in exact `Bindings::compile` pre-order (matching `ExplainedTerm.term_index`! Verify by using the exact same recursion order as `crates/core/src/query/plan.rs:76-122`).
   - Evaluates each root term with `eval_term(term, record, &mut next_leaf_idx, collect = true)`.
2. **`eval_term(&mut self, term: &Term, record: &dyn Record, next_leaf: &mut usize, collect: bool) -> Result<bool, Error>`**:
   - `Term::And(nodes)`: save `mark = self.out.matches.len()`; evaluate all children; if any false, truncate to `mark` and return `Ok(false)`. (Note: ALWAYS advance `next_leaf` deterministically even if an earlier branch returned false? Actually, if an `And` fails on a hit, we shouldn't even be in `collect_evidence` unless called on a non-matching record — still, traversing or counting leaves ensures `term_index` stays 100% consistent!)
   - `Term::Or(nodes)`: evaluate every child; for each child save `child_mark`, if child returns `false` truncate to `child_mark`, else keep and set `any = true`. Return `Ok(any)`.
   - `Term::Not(inner)`: call `eval_term(inner, record, next_leaf, false)` and return `Ok(!matched)`.
   - Leaf (`Fts`, `FtsRegex`, `Predicate`, `ModifiedPredicate`):
     - `let term_index = *next_leaf; *next_leaf += 1;`
     - Bind `BoundTerm::bind(term)?` (or pre-bind `Vec<BoundTerm>` once per query in `execute_with_evidence` so regexes and patterns are compiled **once per query**, NOT per hit!! **LOCKED: pre-bind `PreparedEvidence<'query>` once per query!**).
     - Dispatch to `eval_fts`, `eval_regex`, `eval_predicate`.
3. **`eval_fts` & `eval_regex` (path-tracking whole-record walk):**
   - Implement `walk_all_spans(record, depth, &mut path_buf, &mut visit)` (mirroring `model/record.rs:any_span`, pushing `PathStep::Key(k)` on `Event::Field` and `PathStep::Index(i)` on `Event::Element`, popping after recursion!).
   - For each `(path, span)` where the needle/regex matches:
     - Set `any_matched = true`.
     - If `collect`: extract spans (`literal_match_spans` / `regex_match_spans`), push `FieldMatch` (if `self.out.matches.len() < self.options.max_matches`, else set `self.out.truncated = true`).
   - Notice: unlike `any_span`, when `collect == true` do NOT stop at the first matching field — continue visiting so multi-field matches on the same record are all captured (stopping early only once `self.out.matches.len() >= self.options.max_matches` AND `any_matched == true`!).
4. **`eval_predicate` (path-tracking field & metadata predicates):**
   - **Metadata predicate (`p.left_meta.is_some()`):**
     - Evaluate using `metadata.matches(p, hit, &mut self.folded_buf)`!
     - If matched and `collect`: extract display text (if string metadata like `@record.id`, `@file.path`, `@file.name`, extract pattern/equality spans!), push `FieldMatch { target: Target::Metadata(meta_field), term_index, kind, value, spans }`.
   - **Data predicate:**
     - Implement a concise path-tracking selector `select_concrete(row, &p.path.0, flatten, &mut path_buf, &mut emit)` mirroring `predicate.rs:walk`/`visit_leaf` (pushing `Key` and `Index(i)` on every container descent).
     - For `Modifier::Exists` / `Modifier::Null`: emit matching concrete path(s) with `MatchKind::Modifier`, `spans: Vec::new()` (when `= false` / `!= true` matches because the path is absent, emit `Target::Data(p.path.clone())` with `value: None, spans: Vec::new()`).
     - For `Modifier::Length`: emit matching concrete path(s) with `MatchKind::Modifier`.
     - For `Modifier::Lower` or plain scalar predicates:
       - Evaluate `event_matches` on each visited leaf; track `Quantifier::{All, Any}` result.
       - For each matching leaf, capture spans:
         - `BoundValue::Pattern(pat)` (`~` / `~i` / `:lower ~`): `pattern_match_spans(text, pat, max_spans)`.
         - `Comparison::Eq` with `BoundValue::Text(s)` or `BoundValue::Folded(_)`: whole scalar span `MatchSpan { start: 0, end: text.len() }`.
         - Ranges / `!=` / numbers / bools / null / containers: `spans: Vec::new()`.
       - If the predicate's final quantified verdict (`state.present && result && state.count != 0`) is `false`, discard tentative matches from this leaf!

---

### Step 3: Wire Into `Collection` & `FileCollection`

1. **`crates/core/src/query/execute.rs` (`Collection`):**
   - Add `pub fn collect_evidence(&self, query: &Query, ordinal: u64, options: &EvidenceOptions) -> Result<MatchEvidence, Error>` (bounds-check `ordinal < self.records.len() as u64`).
   - Add `pub fn execute_with_evidence<E>(&self, query: &Query, options: EvidenceOptions, emit: impl FnMut(Hit<'a, R>) -> Result<(), E>) -> Result<QuerySummary, ExecuteError<E>>`:
     - Pre-binds `PreparedEvidence` once.
     - Runs normal `execute_plan` (Phase 1 identical!), and inside `emit_page` computes `evidence = Some(prepared.collect(&self.records.view(ordinal))?)` for each emitted hit on the page!
2. **`crates/core/src/query/files.rs` & `ingestion/files/delivery.rs` (`FileCollection`):**
   - Add `pub evidence: Option<MatchEvidence>` to `FileResult<'a, 'b>` (`delivery.rs:47-51`).
   - Add `pub async fn collect_evidence(&self, query: &Query<'_>, handle: RecordHandle, options: &EvidenceOptions) -> Result<MatchEvidence, Error>`:
     - Loads record bytes (or skips file read if query is metadata-only!), decodes via `self.loader.decode`, evaluates `PreparedEvidence::collect_file(...)`, returns `MatchEvidence`.
   - Add `pub async fn execute_with_evidence<'a, E>(&'a self, query: impl Into<Arc<Query<'static>>>, delivery: FileDelivery, options: EvidenceOptions, emit: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>) -> Result<FileQuerySummary, ExecuteError<E>>`:
     - Runs identical Phase 1 (`plan_file_query` + `scan_files` + `select_page`).
     - In `deliver_page`:
       - If `evidence_opts.is_some()`:
         - If query is metadata-only AND `delivery == FileDelivery::Locator`: compute metadata evidence without opening any files!
         - Otherwise route through `deliver_decoded_page` (passing `include_payload = matches!(delivery, Bytes | BytesAndRecord)` and `include_record = matches!(delivery, Record | BytesAndRecord)`), computing `evidence = Some(prepared.collect_file(row, &hit)?)` inside the decode callback on the final page hits ONLY!

---

### Step 4: Wire Into CLI & TUI (`crates/cli/`)

1. **CLI Flag & Output (`crates/cli/src/args.rs`, `runner.rs`, `output.rs`, `lib.rs`):**
   - Add `--evidence` flag to `Arguments` (default `false`).
   - Add `pub evidence: Option<MatchEvidence>` to `OwnedHit` (`runner.rs:43-53`).
   - When `--evidence` is enabled, `execute_on_collections` calls `col.execute_with_evidence(...)`.
   - In `NdjsonHit` (`output.rs:74-93`): add `#[serde(skip_serializing_if = "Option::is_none")] pub matches: Option<&'a [FieldMatch]>`.
   - In `Table` / `Compact` output: when `--evidence` is set, display the first matched field path and snippet.
2. **TUI Highlighting Replacement (`crates/cli/src/tui/app.rs`, `record.rs`, `view.rs`):**
   - Always pass `EvidenceOptions::default()` in TUI `launch_query` (`app.rs:1037-1071`) when any search/filter term is active (only runs on `PAGE_SIZE = 100` hits!).
   - Update `hit_snippet` (`tui/record.rs:316-354`):
     - Prefer `hit.evidence` first! Pick the first `FieldMatch` with `value.is_some()` and render ALL its `MatchSpan`s (not just the first substring!) with highlight styling!
     - This immediately fixes highlighting for `/regex/`, `"a" || "b"`, `"a":i`, `title ~ "foo"`, `title:lower = ...`, and `author = "Goethe"`!
   - Update `RecordDetailState::build_rows` (`tui/record.rs:83-218`):
     - Accept `evidence: Option<&MatchEvidence>` (obtained from `hit.evidence` or refreshed via `collect_evidence`).
     - Build a `HashMap<Path, Vec<MatchSpan>>` from `evidence.matches` so each `RecordRow` knows:
       1. `matched: bool` (whether its concrete path matched ANY term in the query), AND
       2. `highlight_spans: Vec<MatchSpan>` (exact multi-span byte offsets to highlight in `view.rs`!).
     - Update `highlighted_cell_spans` (`view.rs:1667-1709`) to render all `MatchSpan` ranges in `highlight_spans` (falling back gracefully to unhighlighted text when empty).
     - Remove the broken `find_matching_string_field` / `text_matches` regex-hostile hack once replaced!

---

## 4. Incremental Commit Plan

1. **Commit 1 (`span helpers + core evidence engine`):** Add `evidence_spans.rs`, `evidence.rs`, `evidence.test.rs`, `Display for Path`/`Target`, and `Collection::{collect_evidence, execute_with_evidence}` + unit tests.
2. **Commit 2 (`FileCollection evidence`):** Add `FileResult.evidence`, `FileCollection::{collect_evidence, execute_with_evidence}` (including zero-file-open metadata-only Locator path), and unit tests in `crates/core/src/query/files.test.rs` / `evidence.test.rs`.
3. **Commit 3 (`cli + tui + bench`):** Add `--evidence` CLI flag & NDJSON/table output, replace TUI client-side highlighting in `tui/record.rs` & `tui/view.rs` with `MatchEvidence`, add headless TUI highlight tests (regex + filter + FTS), and add evidence benchmark verification in `bench_musenalm_json`.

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

### Required Unit Tests (`crates/core/src/query/evidence.test.rs`)
1. **FTS sensitive & insensitive Unicode span mapping:**
   - `"Straße"` matched by `"strasse":i` -> exact span `0..7` (valid UTF-8 boundaries, `"Straße"`).
   - `"aßb"` matched by `"ss":i` -> exact span `1..3` (`"ß"`).
   - `"İstanbul"` matched by `"i":i` -> exact span `0..2` (`"İ"`).
   - Multiple occurrences in one string (`"foo bar foo"`) -> `[(0..3), (8..11)]`; capped cleanly at `max_spans_per_match = 1` with `truncated == true`.
2. **Regex spans:** `/Goethe|Schiller/i` on `"Briefe von goethe an SCHILLER"` -> two exact byte spans `(11..17)` and `(21..29)`.
3. **Boolean semantics:**
   - `"Goethe" || "Schiller"` on a record matching both -> evidence from BOTH terms (`term_index` 0 and 1).
   - `"Goethe" && !("Schiller")` -> evidence ONLY for `"Goethe"`, zero evidence from negated branch.
   - `("Goethe" && "missing") || "Schiller"` -> discarded `"Goethe"` evidence from failed `And` branch; keeps ONLY `"Schiller"`.
4. **Concrete array path resolution:** `{"items": [{"name": "skip"}, {"name": "Goethe"}]}` matched by `items.name = "Goethe"` OR `"Goethe"` -> concrete path `items[1].name` (`[Key("items"), Index(1), Key("name")]`).
5. **Predicate & modifier evidence:** `~` / `~i` (fragment spans), `:lower =`, `:length > 0`, `:exists = true`, `:exists = false`, `:null = true`, and `@file.name ~ "entry"` (0 files opened when `FileDelivery::Locator`).
6. **Windowing invariant:** Long 2,000-byte string with match at byte 1,500 and `max_value_bytes = 64`: returned `value` is valid UTF-8 `<= 64` bytes and every adjusted `MatchSpan` slices the exact matched substring inside `value`!
7. **TUI headless test (`crates/cli`):** Verify `/Goethe|Schiller/i` and `title ~ "Almanach"` produce non-empty `highlight_spans` in `RecordDetailState` and `hit_snippet`.

### Required Benchmark Regression Cases (`crates/loader-json/examples/bench_musenalm_json/main.rs`)
1. Verify default 150-query pass (`execute` without evidence) has **0% overhead** vs base revision.
2. Add an `evidence_bench(collections)` check running `execute_with_evidence` (`limit = 25`) on:
   - `entries`: `/Goethe|Schiller/i` (verify every hit has non-empty `MatchEvidence`, valid UTF-8 `MatchSpan`s slicing case-insensitively equal to `"goethe"` or `"schiller"`).
   - `entries`: `preferred_title ~i "taschenkalender" && year >= 1780` (verify every hit reports concrete `preferred_title` + `year` matches).
   - `entries`: `@file.size > 0` with `FileDelivery::Locator` (verify `delivery_files_opened == 0` and metadata evidence present).


## Implementation report

Completed `matched-field-evidence` on 2026-12-01 on `integration/matched-field-evidence`.
The integration base was merged main `380626a543`, which includes the cancellation and facet APIs.

### Implementation

- `fa6b0efb06` introduced resident evidence collection, canonical concrete targets, Boolean branch attribution, UTF-8 ranges, and bounded snippet windows.
- `2a53746e67` added file-backed and cancellable execution, on-demand evidence, and file delivery tests. Scan and pagination select winners before evidence collection. Metadata-only locator evidence uses the catalog and opens zero source files.
- `5fbb4411f0` added CLI `--evidence`, final-page evidence for merged collections, TUI snippet and detail highlighting, and Musenalm checks. NDJSON and compact output expose matches and truncation. Table output displays the first matched field and its snippet.
- One integration worktree and branch covered all three steps. No dependencies, protocol version, or on-disk formats changed.

### Verification

- `cargo fmt --check` and `cargo clippy --workspace --all-targets --all-features -- -D warnings` passed.
- `cargo test --workspace --all-targets --all-features` passed all 318 tests. Coverage includes Unicode expansions, repeated and zero-width matches, snippet rebasing, Boolean rollback, concrete array paths, modifiers, sorted multi-collection pagination, and headless regex and filter highlighting.
- `cargo test -p obj-core --no-default-features` passed 148 unit tests and three doctests.
- `cargo run --release --example bench_musenalm_json -p obj-loader-json` passed all 150 ordinary query count and page-size checks. Each of the three evidence queries returned 25 verified hits. The metadata locator case opened zero files. The regex and compound predicate cases also needed zero additional delivery opens on this fixture.
- Alternating release runs on the same Musenalm fixture measured the median 150-query pass with evidence disabled. Across 12 pairs, merged main took 697.85 ms and this implementation took 679.56 ms. Against the specification revision `9d67e53b3a`, eight pairs measured 698.89 ms and 685.55 ms respectively. Neither comparison showed a median slowdown. Wall-clock measurements include run-to-run variation.

### Interface details and limitations

- A clipped field snippet carries an additional `value_start` byte offset, omitted from serialized evidence when zero. This lets the detail view apply snippet-relative spans to the correct occurrence in a complete scalar, including repeated identical text.
- An evidence-enabled globally sorted query across collections can read a winning record again after merge to collect its data evidence. Only final winners incur that work. Match and snippet limits are per hit.
- The integration worktree at `/home/simon/source/obj-integration-matched-field-evidence` is retained pending merge. There are no subordinate worktrees or outstanding issues for this task.

### Review Polish

- Wrapped the 104-column doc comment in `crates/core/src/query/evidence.rs`, added vertical spacing and UTF-8 char-boundary assertions in `crates/core/src/query/evidence_spans.rs`.
- Added `concrete_prefix_len` in `crates/core/src/query/predicate.rs` to align shared wildcard prefixes with concrete path indices defensively, with nested sibling-scope test coverage (`a[*].b[*].x ?= a[*].b[*].y`) in `evidence.test.rs`.
- Re-validated `cargo fmt --check`, workspace tests, `--no-default-features`, and strict clippy.
