# Core Review Fixes I: Correctness, Performance, and Simplification

Address Priorities 1–3 from the complete `crates/core` code review against `main` (`8e4effdfe8`), including retiring `Term::Compare` onto `Term::Predicate`.

**Explicit exclusions** (tracked separately in `docs/ai/generated/remaining-review-I.md`):
- Do **not** feature-gate or move `quick-xml` or `htmlize`.
- Do **not** replace `file_filter::Expr` with `plan::Instruction` (3-valued `(certain, possible)` bounds cannot be represented losslessly by 2-valued De Morgan complement).
- Do **not** change the `Record::read` / `Visitor` trait signature (early-termination `ControlFlow` is deferred).
- Do **not** do the broad Priority 4 TigerStyle pass across untouched files (however, **all new and modified code in this task MUST follow `docs/human/TIGER_STYLE.md` and `docs/human/coding_style.md`**: functions ≤ 70 lines, lines ≤ 100 columns, blank vertical lines between methods/sections, meaningful non-abbreviated names, doc comments on all structs, and assertions on preconditions/invariants).

---

## Workflow and Branch Rules

- Read and follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`. Never write to `docs/human/`.
- Create one integration branch and worktree from `main` (`8e4effdfe8`):
  - Branch: `integration/core-review-fixes-i`
  - Worktree: `/home/simon/source/obj-integration-core-review-fixes-i`
- Do all edits, tests, benchmarks, and commits inside that integration worktree (or subordinate subtask worktrees merged into it). Never commit or push to `main`.
- Push after every commit and verify each push succeeds before continuing.
- Suggested subtask split (or execute sequentially in this exact order on the integration branch so later steps build cleanly on earlier ones):
  1. **Part 1 — Correctness bugs** (items 1.1–1.7)
  2. **Part 2 — Performance fixes** (items 2.1–2.7)
  3. **Part 3 — Simplification & retiring `Term::Compare`** (items 3.1–3.3)

---

## Part 1: Correctness Bugs & Semantic Fixes

### 1.1 Fix `Literal::equals` empty-stream, container-header, and depth bugs

**File:** `crates/core/src/model/literal.rs` (lines 110–151)

**Current bugs:**
1. `let mut equal = true;` never records whether `record.read(...)` emitted any event at all. A custom `Record` that emits zero events makes `Literal::equals` return `Ok(true)` for every scalar variant and for empty `Array([])` / `Object({})`.
2. `Event::Element` and `Event::Field` are accepted even if `Event::Array` / `Event::Object` was never emitted first, and duplicate scalar events are not rejected cleanly.
3. `Literal::equals` recurses without checking `super::record::DEPTH_MAX` (unsafe if called on an unvalidated `Literal`).
4. For `Self::Number(a)` vs `Event::Number(b)`, it re-parses `a` and `b` even when `a == b`.

**Exact change:**
1. Keep `pub(crate) fn equals(&self, record: &dyn Record) -> Result<bool, Error>` as a thin wrapper calling `self.equals_at(record, 0)`.
2. Implement `fn equals_at(&self, record: &dyn Record, depth: usize) -> Result<bool, Error>`:
   - First line: `if depth > super::record::DEPTH_MAX { return Err(Error::DepthLimit); }`
   - Maintain `let mut header_seen = false;`, `let mut equal = true;`, `let mut children = 0usize;`, `let mut seen = BTreeSet::new();`.
   - Inside `record.read(&mut |event| { ... })`:
     - If `!equal`, return `Ok(())`.
     - Match `(self, event)`:
       - `(Self::Array(_), Event::Array) | (Self::Object(_), Event::Object)`:
         if `header_seen`, set `equal = false`; else set `header_seen = true`.
       - `(Self::Null, Event::Null)`:
         if `header_seen`, set `equal = false`; else set `header_seen = true`.
       - `(Self::Bool(left), Event::Bool(right))`:
         if `header_seen`, set `equal = false`; else `{ header_seen = true; equal = *left == right; }`.
       - `(Self::String(left), Event::Text(right))`:
         if `header_seen`, set `equal = false`; else `{ header_seen = true; equal = left == right; }`.
       - `(Self::Number(left), Event::Number(right))`:
         if `header_seen`, set `equal = false`; else:
         `header_seen = true;`
         `equal = if left.as_ref() == right { NumberKey::parse(right)?; true } else { NumberKey::parse(left)? == NumberKey::parse(right)? };`
         *(Note: always validate `right` even when `left == right` if `self` might be unvalidated, or rely on `Literal::validate` — parsing when `left == right` is still avoided ONLY if `self` is already validated; to be 100% safe for arbitrary callers, check `left == right` only after `Literal::validate` or just parse `right` if needed. Actually, if `self` was validated by `Literal::validate(0)` and `left.as_ref() == right`, then `right` is guaranteed identical to a valid decimal token! Add `debug_assert!(NumberKey::parse(left).is_ok())` in the `left == right` branch so debug/test builds verify that invariant.)*
       - `(Self::Array(items), Event::Element(child))`:
         if `!header_seen`, set `equal = false`; else:
         `children += 1;`
         `equal = match items.get(children - 1) { Some(item) => item.equals_at(child, depth + 1)?, None => false };`
       - `(Self::Object(fields), Event::Field(key, child))`:
         if `!header_seen`, set `equal = false`; else:
         `children += 1;`
         `equal = match fields.get_key_value(key) { Some((name, item)) => seen.insert(name) && item.equals_at(child, depth + 1)?, None => false };`
       - `_ => equal = false`.
   - Final return:
     ```rust
     Ok(header_seen
         && equal
         && match self {
             Self::Array(items) => items.len() == children,
             Self::Object(fields) => fields.len() == children,
             _ => true,
         })
     ```

**Tests to add** (in `crates/core/src/model/model.test.rs` or `record.test.rs`):
- Custom `Record` emitting 0 events returns `Ok(false)` against `Null`, `Bool(false)`, `String("")`, `Number("0")`, `Array([])`, `Object({})`.
- Custom `Record` emitting `Event::Element` without `Event::Array` returns `Ok(false)` against `Array([1])`.
- Custom `Record` emitting `Event::Null` twice returns `Ok(false)` against `Null`.
- Deeply nested `Literal` (> `DEPTH_MAX`) returns `Err(Error::DepthLimit)`.

---

### 1.2 Fix string escaping (`\\` + `%` in patterns, and `\%` outside patterns)

**Files:**
- `crates/core/src/query/parser.rs` (lines 115–124, 146–153, 162–230)
- `crates/core/src/query/predicate.rs` (lines 5–36)

**Current bugs:**
1. `Parser::string` decodes `\\` to `\` and `\%` to `\%`. Thus `title ~ "a\\%b"` (literal backslash + wildcard `%`) decodes to `"a\\%b"`, and `Pattern::new` misinterprets `\%` as literal `%`, matching `"a%b"` instead of `"a\\xb"`.
2. `Parser::string` is shared by `=`, `!=`, range operators, and FTS literals, so `title = "100\%"` and `"100\%"` silently turn into `"100\\%"` (keeping the backslash).

**Exact change:**
1. In `crates/core/src/query/parser.rs`:
   - Change `fn string(&mut self)` to `fn string(&mut self, pattern: bool) -> Result<String, Error>`.
   - Change `fn operand(&mut self)` to `fn operand(&mut self, pattern: bool) -> Result<Operand<'a>, Error>`.
   - At line 116 (standalone FTS literal): call `self.string(false)?`.
   - At line 151 (`Term::Predicate` RHS): call `self.operand(comparison.is_contains())?`.
   - At line 164 (inside `operand`): call `self.string(pattern)?`.
   - Inside `Parser::string(&mut self, pattern: bool)`:
     ```rust
     let decoded = match escaped {
         '\\' if pattern => {
             text.push('\\');
             '\\'
         }
         '\\' | '"' | '\'' => escaped,
         'n' => '\n',
         'r' => '\r',
         't' => '\t',
         '%' if pattern => {
             text.push('\\');
             '%'
         }
         _ => return Err(self.error("unknown string escape")),
     };
     ```
2. In `crates/core/src/query/predicate.rs`:
   - Update `Pattern::new(pattern: &str) -> Self`:
     - Handle both `\\` → literal `\` and `\%` → literal `%` (and any other `\x` → literal `\`, then `x`, preserving robustness for programmatic Rust callers).
     - Omit empty literal fragments (since `split_once("")` is always a no-op match).
     ```rust
     impl Pattern {
         pub(super) fn new(pattern: &str) -> Self {
             let mut parts = Vec::new();
             let mut current = String::new();
             let mut chars = pattern.chars().peekable();
             while let Some(ch) = chars.next() {
                 if ch == '%' {
                     if !current.is_empty() {
                         parts.push(std::mem::take(&mut current));
                     }
                 } else if ch == '\\' && matches!(chars.peek(), Some('%' | '\\')) {
                     current.push(chars.next().expect("peeked escaped character"));
                 } else {
                     current.push(ch);
                 }
             }
             if !current.is_empty() {
                 parts.push(current);
             }
             Self(parts)
         }

         pub(super) fn matches(&self, mut text: &str) -> bool {
             self.0.iter().all(|part| {
                 if let Some((_, rest)) = text.split_once(part.as_str()) {
                     text = rest;
                     true
                 } else {
                     false
                 }
             })
         }
     }
     ```
   - Verify trace:
     - `title ~ '\%'` → `Parser` emits `"\%"` → `parts = ["%"]` → matches `"a%b"`, rejects `"axb"`.
     - `title ~ 'a\\%b'` → `Parser` emits `"a\\%b"` (2 backslashes + `%`) → `parts = ["a\\", "b"]` → matches `"a\\xb"` and `"a\\b"`, rejects `"a%b"`.
     - `title ~ 'a\\\\%b'` → `Parser` emits `"a\\\\%b"` → `parts = ["a\\%b"]` → matches `"a\\%b"`, rejects `"a\\xb"`.
     - `title ~ 'a\\b'` → `Parser` emits `"a\\b"` → `parts = ["a\\b"]` → matches `"a\\b"`.
     - `title ~ ''` and `title ~ '%'` and `title ~ '%%'` → `parts = []` → matches every string (including `""`).
     - `title = '100\%'` → `Err(Error::FilterSyntax { message: "unknown string escape", .. })`.
     - `'100\%'` (FTS) → `Err(Error::FilterSyntax { message: "unknown string escape", .. })`.

**Tests to add** (in `crates/core/src/query/filter.test.rs`):
- Test all 6 pattern cases above (`\%`, `\\%`, `\\\\%`, `\\`, `%%`, `%a%`).
- Test that `title = "100\%"` and `"100\%"` return `Err(Error::FilterSyntax { .. })`.

---

### 1.3 Fix `FileTable::order` path-sorting fast-path

**File:** `crates/core/src/ingestion/files/catalog.rs` (lines 130–151)

**Current bug:**
`if files.iter().all(|&i| self[i].path.parent() == parent)` sorts by `self[a].path.as_os_str().cmp(self[b].path.as_os_str())`. Because `Path::parent()` normalizes redundant `/` and trailing `/`, paths like `/dir/a/` and `/dir/a-b` (or `/dir/a` and `/dir//b`) share `parent()` yet sort in **opposite order** under `OsStr::cmp` vs `Path::cmp`.

**Exact change:**
Replace lines 134–143 of `crates/core/src/ingestion/files/catalog.rs` with:
```rust
if path_order && files.len() > 1 {
    let parent = self[files[0]].path.parent();
    let shared_parent = files.iter().all(|&i| {
        self[i].path.parent() == parent && self[i].path.file_name().is_some()
    });
    if shared_parent {
        files.sort_unstable_by(|&a, &b| {
            self[a].path.file_name().cmp(&self[b].path.file_name())
        });
    } else {
        files.sort_unstable_by(|&a, &b| self[a].path.cmp(&self[b].path));
    }
}
```
Why this is mathematically exact: when all paths have identical `parent()` and `file_name().is_some()`, every path's `Path::components()` is `[parent.components()..., Component::Normal(file_name)]`, so comparing `file_name()` is identical to `Path::cmp` while avoiding component iteration.

**Tests to add** (in `crates/core/src/ingestion/files/files.test.rs` or unit test in `catalog.rs` / `files.test.rs`):
- Verify `FileTable::order(..., true)` produces identical order to `Path::cmp` on `["/dir/a/", "/dir/a-b", "/dir//b", "/dir/./c"]` and on paths ending in `..`.

---

### 1.4 Fix field-to-field container comparisons (`a = b`, `a != b`)

**File:** `crates/core/src/query/predicate.rs` (lines 224–252)

**Current bug:**
`compare_fields(a, b, op)` ignores `Event::Object` and `Event::Array` unless `op == Comparison::Ne` against `Event::Null`. Thus `{"a": {"x": 1}, "b": {"x": 1}}` fails `a = b`, and `{"a": {"x": 1}, "b": {"x": 2}}` fails `a != b`.

**Exact change:**
In `compare_fields(a: &dyn Record, b: &dyn Record, op: Comparison) -> Result<bool, Error>`:
- First inspect `b`'s top-level event (note: for containers, we must not build `Literal::from_record(b)` inside `b.read` while `b` is already being read if `b` is non-reentrant—wait: `Record::read` takes `&self`, so calling `Literal::from_record(b)` **after** `b.read` finishes is cleanest and avoids nested `b.read` calls!).
- Concrete implementation (also fixes the double `a.read` in 2.2 at the same time — see 2.2):
  1. Keep an enum `enum RightKind { None, Scalar, Array, Object }` (or store scalar match directly and record `container: Option<bool>` where `true = Array`, `false = Object`).
  2. During `b.read(&mut |event| ...)`:
     - If `b` emits `Event::Null | Event::Bool(_) | Event::Number(_) | Event::Text(_)`: evaluate scalar comparison against `a` (see item 2.2 for single-pass `a.read`).
     - If `b` emits `Event::Array`: record `b_container = Some(true)` (only on the first event).
     - If `b` emits `Event::Object`: record `b_container = Some(false)` (only on the first event).
     - Ignore child events `Event::Element` / `Event::Field` during this tag check.
  3. After `b.read(...)` returns, if `let Some(b_is_array) = b_container`:
     - If `op != Comparison::Eq && op != Comparison::Ne`, return `Ok(false)` (ranges and contains on containers are false).
     - Check `a`'s top-level kind with a single `a.read`:
       - If `a` is `Event::Null`: return `Ok(op == Comparison::Ne)` (symmetric with `null != obj`).
       - If `(a is Event::Array) != b_is_array`: return `Ok(false)` (cross-type mismatch, symmetric with `[] != {}` and `5 != {}` in `Predicate` semantics).
     - Otherwise both `a` and `b` are the same container kind (`Array` or `Object`):
       ```rust
       let right_literal = Literal::from_record(b)?;
       let equal = right_literal.equals(a)?;
       return Ok(equal == (op == Comparison::Eq));
       ```
- Verify symmetry for EVERY pair of types `(Null, Bool, Number, String, Array, Object)` under `=` and `!=`:
  - `{"a": {"x": 1}, "b": {"x": 1}}`: `a = b` → `true`, `a != b` → `false`.
  - `{"a": {"x": 1}, "b": {"x": 2}}`: `a = b` → `false`, `a != b` → `true`.
  - `{"a": {}, "b": {}}`: `a = b` → `true`, `a != b` → `false`.
  - `{"a": {"x": 1}, "b": null}` and `{"a": null, "b": {"x": 1}}`: `a != b` → `true`, `a = b` → `false`.
  - `{"a": {"x": 1}, "b": 5}` and `{"a": 5, "b": {"x": 1}}`: `a = b` → `false`, `a != b` → `false`.
  - `{"a": [[1, 2]], "b": [[1.0, 2e0]]}`: `a = b` → `true` (after 1-level flatten, inner `[1, 2]` vs `[1.0, 2e0]` compares arrays via `Literal::equals`!).

**Tests to add** (in `crates/core/src/query/filter.test.rs`):
- All six cases above, plus `a != b` symmetry checks in both field orders (`a != b` and `b != a`).

---

### 1.5 Align `Collection` and `FileCollection` `ContainerSortKey` behavior on empty pages

**Files:**
- `crates/core/src/query/execute.rs` (lines 62–92)
- `crates/core/src/query/sort.rs` (lines 56–86, 154–197)
- `crates/core/src/query/query.test.rs` (lines 431–453)

**Current inconsistency:**
`FileCollection::execute` (`crates/core/src/query/files.rs:27-36, 139-141`) skips computed sorting and `ContainerSortKey` validation whenever `page.is_empty()` (`limit == Some(0)` or `offset >= total`) so count-only / past-end queries perform zero file I/O. `Collection::execute` (`execute.rs:80-89` + `sort.rs:165-169`) still scans every matching record on `limit == Some(0)` or `offset >= total` just to raise `ContainerSortKey`.

**Exact change:**
1. In `crates/core/src/query/execute.rs` (`Collection::execute_plan`):
   - Right after computing `let page = start..start + count;` (line 66), add:
     ```rust
     if page.is_empty() {
         return Ok(QuerySummary { total, emitted: 0 });
     }
     ```
   - Now `SortRoute::Computed` is only entered when `!page.is_empty()`, so `end` (`page.end as usize`) is guaranteed `> 0`. Assert `assert!(end > 0);` before calling `sort::computed_order` (and assert `end > 0` inside `sort::computed_order`).
   - Whenever `!page.is_empty()` (e.g. `offset = 0, limit = Some(1)`), `sort::computed_order` STILL validates **every** matching record's sort key before delivering hit 0 (because finding the global minimum/maximum requires reading all matches).
2. Update `crates/core/src/query/query.test.rs` lines 431–453 (`limited_sort_validates_late_keys_before_delivering_any_hit`):
   - Assert `(offset = 0, limit = 1)` returns `Err(ExecuteError::Query(Error::ContainerSortKey { ordinal: 1 }))` with 0 emitted hits.
   - Assert `(offset = 0, limit = 0)` and `(offset = 100, limit = 1)` return `Ok(QuerySummary { total: 2, emitted: 0 })` with 0 emitted hits — matching `FileCollection::execute`.
3. Add a parity test in `crates/core/src/ingestion/files/files.test.rs` verifying `Collection` and `FileCollection` return identical results on `[json!({"v": 1}), json!({"v": []})]` sorted by `v` for `(0, 0)`, `(0, 1)`, and `(100, 1)`.

---

### 1.6 Reset `BigramBuilder` cleanly in `SegmentBuilder::start()`

**Files:**
- `crates/core/src/storage/bigram.rs` (lines 90–100, 183–226)
- `crates/core/src/storage/build.rs` (lines 57–68)

**Current bug:**
If `SegmentBuilder::add` / `build` returns `Err(...)` mid-segment after `BigramBuilder::add_span` has written bits into `adjacent`/`skip_one`, `BigramBuilder` retains dirty `count`, `words`, `touched`, `blocks`, and `postings`. Reusing that `SegmentBuilder` panics at `assert_eq!(slot, self.count)` or corrupts the next segment.

**Exact change:**
1. Add `Channel::reset(&mut self)` in `crates/core/src/storage/bigram.rs`:
   ```rust
   fn reset(&mut self) {
       for pair in self.touched.drain(..) {
           self.words[usize::from(pair)] = 0;
       }
       self.blocks.clear();
       self.postings = None;
   }
   ```
2. Add `pub(crate) fn reset(&mut self)` on `BigramBuilder`:
   ```rust
   pub(crate) fn reset(&mut self) {
       self.adjacent.reset();
       self.skip_one.reset();
       self.count = 0;
   }
   ```
3. Change `SegmentBuilder::start(&self)` to `SegmentBuilder::start(&mut self)` (check all callers: `storage/build.rs:50`, `storage/build.test.rs:110`, `ingestion/files/build.rs:42, 55` — in `Batch::new`, make `let mut builder = ...; let index = builder.start();`) and call:
   ```rust
   if let Some(text) = &mut self.text {
       text.reset();
   }
   ```
   (Note: in `Batch::seal()` at `ingestion/files/build.rs:55-58`, `self.builder.finish(index, false)` MUST run **before** `self.builder.start()` so `finish` seals the old segment's `BigramBuilder` BEFORE `start()` resets it! Look closely at current lines 55–59 of `ingestion/files/build.rs`:
   ```rust
   // CURRENT ORDER (would break if start() resets text before finish()!):
   // let index = std::mem::replace(&mut self.index, self.builder.start());
   // self.builder.finish(index, false)
   //
   // REQUIRED ORDER:
   let mut index = self.builder.start_empty_indexes(); // or call finish first!
   ```
   **CRITICAL IMPLEMENTATION DETAIL for `ingestion/files/build.rs:51-60`:**
   In `Batch::seal()`, `self.index` is the segment currently accumulated in `self.builder.text`! If `start()` resets `self.builder.text`, you MUST call `finish()` BEFORE resetting `self.builder.text`, like this:
   ```rust
   fn seal(&mut self) {
       if self.rows.is_empty() {
           return;
       }
       let rows = std::mem::take(&mut self.rows);
       let finished = self.builder.finish(std::mem::replace(&mut self.index, self.builder.empty_indexes()), false);
       self.segments.push(Arc::new(Segment {
           rows,
           indexes: finished,
       }));
   }
   ```
   Where `SegmentBuilder::empty_indexes(&self) -> SegmentIndexes` constructs the fresh `SegmentIndexes` without touching `self.text`, and `SegmentBuilder::start(&mut self) -> SegmentIndexes` resets `self.text` and calls `self.empty_indexes()`. That guarantees `Batch::seal()` seals the finished segment first, and `SegmentBuilder::build` always starts with a clean `BigramBuilder`!)

**Test to add** (in `crates/core/src/storage/build.test.rs`):
- Call `builder.build(...)` on a slice containing an invalid record (`1e999999999999999999999`) after a valid text record, assert it returns `Err`, then reuse the **same** `SegmentBuilder` to build a valid segment and verify the resulting `BigramIndex` contains zero leaked postings from the failed segment.

---

### 1.7 Minor Parser, Validation, and Safety Fixes

Apply these four targeted fixes:

1. **`@root` boundary check** (`crates/core/src/query/parser.rs:271-275`):
   - After `if self.rest().starts_with('@')`, require `self.eat("@root")` **and** verify the next byte (if any) is NOT an identifier character (i.e., `self.rest().is_empty() || self.rest().starts_with(['.', '[', ' ', '\t', '\n', '\r', ')', '&', '|', '!', '=', '<', '>', '~', '?', '/'])`, or simply `self.word().is_empty()` since `word()` stops at all delimiters — wait: `word()` does NOT stop at `.`, so check `self.rest().starts_with('.') || self.word().is_empty()`!).
   - Trace: `@root.a` (`starts_with('.')` → OK), `@root[0]` (`word()` is `""` → OK), `@root = 1` (`word()` is `""` → OK), `@rootfoo = 1` (`word()` is `"foo"`, does not start with `.` → returns `Err(self.error("expected JSON record path"))`!).
2. **Dangling map key check** (`crates/core/src/helpers/serde.rs:321-323`):
   - In `impl SerializeMap for Compound<'_, '_>::end(self)`:
     ```rust
     fn end(self) -> AdapterResult {
         if self.pending.is_some() {
             return Err(AdapterError::Message("map key without value".into()));
         }
         Ok(())
     }
     ```
3. **Diagnostic timing underflow protection** (`crates/core/src/storage/walk.rs:115-117`):
   - Change `start.elapsed().as_nanos() - (batch.fts_ns - before)` to `start.elapsed().as_nanos().saturating_sub(batch.fts_ns.saturating_sub(before))`.
4. **`size_literal.rs` bounds and consistency** (`crates/core/src/query/size_literal.rs`):
   - Replace `input.trim_start_matches(['+', '-'])` (line 7) with `input.strip_prefix(['+', '-']).unwrap_or(input)`.
   - Enforce `whole.len().saturating_add(fraction.len()) <= crate::model::number::COEFFICIENT_DIGITS_MAX` (expose `pub(crate) const COEFFICIENT_DIGITS_MAX: usize = 4096;` in `model/number.rs`).
   - Reject leading zeroes on multi-digit whole parts: `(whole.len() > 1 && whole.starts_with('0'))`.
   - Reject leading `+` (`if coefficient.starts_with('+') { return Err("invalid decimal byte-size coefficient".into()); }`) OR verify whether existing tests in `filter.test.rs` test `+10KB`! **Check `crates/core/src/query/filter.test.rs` first** with `rg "\+[0-9]" crates/core/src/query/filter.test.rs`: if a test explicitly tests `+10KB` as valid, keep `+` allowed and document why; if not, reject `+` for consistency with `NumberKey::parse`.
5. **Align parser and planner nesting depth checks** (`crates/core/src/query/parser.rs:97`, `crates/core/src/query/plan.rs:71`):
   - In `Parser::or` and `Parser::and`, count nesting consistently or set `FILTER_DEPTH_MAX` check so any expression accepted by `parse_filter` cannot exceed `Bindings::compile`'s depth limit:
   - Specifically, in `Parser`: `or(depth)` → `and(depth)` → `atom(depth)` only increments `depth` at `(` and `!(`, so `a || b && c` creates `Or -> And -> Leaf` (depth 2 inside one `(`). With 63 nested `(` containing `||` and `&&`, AST depth can reach `63 * 2 + 2 = 128`!
   - Fix: in `Parser::or` pass `depth + 1` when creating `Term::Or`, in `Parser::and` pass `depth + 1` when creating `Term::And`, and in `Parser::atom` check `if depth > super::FILTER_DEPTH_MAX` (matching `plan.rs:71`!), incrementing `depth + 1` for `Term::Not` and `(`. Wait: check `filter.test.rs` for any exact depth-64 test before changing how `(` counts depth! If `filter.test.rs` tests exactly 64 nested parens `((((...))))` passing and 65 failing, then instead keep `parser.rs`'s parens limit AND in `plan.rs` only increment `depth` on `Term::Not` / `Term::And` / `Term::Or` with `FILTER_DEPTH_MAX` (or check what `filter.test.rs` tests and ensure `parse_filter` and `bind` agree on the exact boundary!).

---

## Part 2: Performance & Inefficiency Fixes

### 2.1 Eliminate $O(N^2 / 4096)$ multi-window rescanning in `sort::computed_order`

**Files:**
- `crates/core/src/query/sort.rs`
- `crates/core/src/query/execute.rs` (lines 80–90)

**Current inefficiency:**
For any query with `page.end > WINDOW_MAX` (4,096), `computed_order` runs `fill_window` once per 4,096 rows, rescanning **all** $N$ matching records from the beginning on every window ($O(N^2 / 4096)$ record visits).

**Exact change:**
1. Change `computed_order` signature in `crates/core/src/query/sort.rs`:
   ```rust
   pub(super) fn computed_order<'a, R>(
       records: Records<'a, R>,
       matches: impl Iterator<Item = usize>,
       sort: &Sort,
       end: usize,
   ) -> Result<impl Iterator<Item = Result<usize, Error>> + 'a, Error>
   ```
   (Notice: no closure `impl Fn() -> I`, no `remaining` loop, no `after: Option<Rank>`, no `ranks.reverse()`!)
   - Assert `assert!(end > 0);`.
   - Split into two clean, single-pass helpers:
     - **Path A (`end <= WINDOW_MAX`):** `top_k_ranks(records, matches, sort, end) -> Result<Vec<Rank>, Error>`
       - Allocates `Vec::with_capacity(end)`.
       - Single pass over `matches`: builds a bounded max-heap of size `<= end` (identical to existing lines 175–189, using `sift_down(ranks, 0, &cmp)?`).
       - Calls `heapsort(&mut ranks, &cmp)?` (puts `ranks` in ascending order, smallest first).
     - **Path B (`end > WINDOW_MAX`):** `all_ranks_sorted(records, matches, sort) -> Result<Vec<Rank>, Error>`
       - Single pass over `matches`: collects `rank(ordinal, &records.view(ordinal), sort)?` into `let mut ranks: Vec<Rank>`.
       - Floyd bottom-up heapify in $O(N)$:
         ```rust
         for root in (0..ranks.len() / 2).rev() {
             sift_down(&mut ranks, root, &cmp)?;
         }
         ```
       - Calls `heapsort(&mut ranks, &cmp)?` in $O(N \log N)$ (zero extra memory, fallible `Result<(), Error>`).
       - `ranks.truncate(end);`
   - Shared helpers:
     ```rust
     fn heapsort(
         ranks: &mut [Rank],
         cmp: &impl Fn(&Rank, &Rank) -> Result<Ordering, Error>,
     ) -> Result<(), Error> {
         for end in (1..ranks.len()).rev() {
             ranks.swap(0, end);
             sift_down(&mut ranks[..end], 0, cmp)?;
         }
         Ok(())
     }

     fn sift_down(
         heap: &mut [Rank],
         mut parent: usize,
         cmp: &impl Fn(&Rank, &Rank) -> Result<Ordering, Error>,
     ) -> Result<(), Error> {
         while parent * 2 + 1 < heap.len() {
             let mut child = parent * 2 + 1;
             if child + 1 < heap.len() && cmp(&heap[child + 1], &heap[child])?.is_gt() {
                 child += 1;
             }
             if !cmp(&heap[child], &heap[parent])?.is_gt() {
                 break;
             }
             heap.swap(parent, child);
             parent = child;
         }
         Ok(())
     }
     ```
   - `computed_order` returns `Ok(ranks.into_iter().map(|rank| Ok(rank.ordinal)))` (note: all sort errors are already caught eagerly before returning the iterator, preserving "validate all keys before emitting hit 0"!).
2. In `crates/core/src/query/execute.rs` (lines 80–90):
   - Pass `input_order(&matches)` directly instead of `|| input_order(&matches)`.

**Tests to add** (in `crates/core/src/query/query.test.rs`):
- A counting `Record` wrapper test over `> WINDOW_MAX` (e.g. 5,000) records with `limit: None` and a computed sort verifying each record is visited **once** (not twice) for key extraction! (Existing `computed_pages_cross_sort_windows_with_stable_ties_and_missing_keys` already tests 9,301 records across both regimes.)

---

### 2.2 Eliminate double (and triple) leaf reads in `predicate::walk` and `compare_fields`

**Files:**
- `crates/core/src/query/predicate.rs` (lines 122–142, 224–348)
- `crates/core/src/query/term.rs` (lines 134–163)

**Current inefficiency:**
1. In `predicate::walk` (`predicate.rs:288-312`), when `path` is empty and `flatten == true`, it calls `row.read(...)` solely to detect `Event::Array`, throws away any scalar event, and then calls `emit(row, scope)` → `selected_matches(row, ...)` which calls `row.read(...)` a **second time** for every single scalar or object!
2. In `compare_fields` (`predicate.rs:241-248`), for `Comparison::Ne`, it calls `selected_matches(a, ...)` (1st `a.read`) and then calls `a.read(...)` again (2nd `a.read`) just to check `Event::Null`.

**Exact change:**
1. Extract a pure single-event evaluator in `term.rs` (or `predicate.rs` once `Term::Compare` is retired in Part 3):
   ```rust
   pub(super) fn event_matches(
       event: Event<'_>,
       comparison: Comparison,
       value: &BoundValue<'_>,
       symmetric_null_ne: bool,
   ) -> Result<bool, Error> {
       if comparison == Comparison::Ne {
           if matches!(value, BoundValue::Null) {
               return Ok(!matches!(event, Event::Null));
           }
           if symmetric_null_ne && matches!(event, Event::Null) {
               return Ok(true);
           }
       }
       let order = match (event, value) {
           (Event::Text(text), BoundValue::Pattern(pattern)) => {
               return Ok(pattern.matches(text) == (comparison == Comparison::Contains));
           }
           (Event::Number(left), BoundValue::Number(right)) => NumberKey::parse(left)?.cmp(right),
           (Event::Text(left), BoundValue::Text(right)) => left.cmp(right),
           (Event::Null, BoundValue::Null) if !comparison.is_range() => Ordering::Equal,
           (Event::Bool(left), BoundValue::Bool(right)) => left.cmp(right),
           _ => return Ok(false),
       };
       Ok(comparison.matches_order(order))
   }
   ```
   Verify all cases of `event_matches` against `filter.test.rs`:
   - `a != null` (`value == Null`): returns `true` for `Number`, `Text`, `Bool`, `Array`, `Object`; returns `false` for `Null`. (Exact match!)
   - `a != 5` literal (`symmetric_null_ne == false`): returns `true` iff `a` is `Number != 5`; returns `false` for `Null`, `Text`, `Bool`, `Array`, `Object`. (Exact match!)
   - `a != b` where `b = 5` (`symmetric_null_ne == true`): returns `true` if `a` is `Null` OR `Number != 5`; returns `false` for `Text`, `Bool`, `Array`, `Object`. (Exact match, in ONE `a.read()` call instead of two!)
   - `a !~ "x"` (`comparison == NotContains`): for `Text(s)` returns `!pattern.matches(s)`; for non-`Text` returns `false`. (Exact match!)
2. In `selected_matches_with_null(selected, comparison, value, symmetric_null_ne)`:
   - For `BoundValue::Container(literal)`: `Ok(literal.equals(selected)? == (comparison == Comparison::Eq))`.
   - For non-container: read ONLY the first event (`let mut seen = false; let mut result = false; selected.read(&mut |event| { if !seen { seen = true; result = event_matches(event, comparison, value, symmetric_null_ne)?; } Ok(()) })?; Ok(result)`).
     *(Note: checking `if !seen` also ensures `Event::Object` / `Event::Array` isn't re-evaluated on its child `Field`/`Element` events!)*
3. In `Predicate::matches` (`predicate.rs:122-142`) for `Right::Literal(value)`:
   - When `flatten == true` (i.e., `value` is NOT `BoundValue::Container`), avoid the double `row.read()` at the leaf!
   - How: in `walk()`, instead of passing only `&dyn Record` to `emit`, either:
     - Pass a helper `walk_literal(row, path, value, comparison, quantifier, depth, state, result)` or have `walk` pass `enum Leaf<'a> { Event(Event<'a>), Record(&'a dyn Record) }` to `emit`!
     - Trace `Leaf<'a>` in `walk` when `path.is_empty()` and `flatten == true`:
       ```rust
       let Some((step, rest)) = path.split_first() else {
           state.present = true;
           if flatten {
               let mut array = false;
               let mut scalar_emitted = false;
               row.read(&mut |event| {
                   match event {
                       Event::Array => {
                           array = true;
                           state.multi = true;
                       }
                       Event::Element(child) => {
                           state.count += 1;
                           emit(Leaf::Record(child), scope + 1)?;
                       }
                       other if !array && !scalar_emitted => {
                           scalar_emitted = true;
                           state.count += 1;
                           emit(Leaf::Event(other), scope)?;
                       }
                       _ => {}
                   }
                   Ok(())
               })?;
               return Ok(());
           }
           state.count += 1;
           return emit(Leaf::Record(row), scope);
       };
       ```
     - Look at what happens for every case when `flatten == true`:
       - `row` is scalar (`Number("1808")`, `Text("Faust")`, `Bool`, `Null`): `row.read` emits 1 event → `emit(Leaf::Event(other), scope)` evaluates `event_matches` immediately! **1 `read()` instead of 2!**
       - `row` is `Object`: `row.read` emits `Event::Object` → `emit(Leaf::Event(Event::Object), scope)` evaluates `event_matches` (e.g. `!= null` → `true`, `= 5` → `false`)! **1 `read()` instead of 2!**
       - `row` is `Array`: emits `Event::Array` (`array = true`), then for each `Event::Element(child)` emits `Leaf::Record(child)` (which calls `selected_matches` once on `child`, NOT twice!).
       - Note for `compare_paths` (field-to-field, where `emit` needs `&dyn Record` to pass to `compare_fields`): `compare_paths` can keep `select_records` (or handle `Leaf::Event` / `Leaf::Record` — for `compare_paths`, `Leaf::Event(Event::Object)` still needs `&dyn Record` for `Literal::from_record`, so passing `(Leaf::Event(other), Some(row))` or `emit(row, Some(event), scope)` gives the best of both worlds with ZERO duplication!).
     - Even cleaner: `type Visit<'a> = dyn FnMut(&dyn Record, Option<Event<'_>>, usize) -> Result<(), Error> + 'a;`!
       - When `walk` already read the top-level non-array event `other`, it calls `emit(row, Some(other), scope)`.
       - When `walk` did NOT read `child` yet (`Event::Element(child)` or `flatten == false`), it calls `emit(child, None, scope)`.
       - In `Predicate::matches`: if `Some(event)` is provided (and `value` is not `Container`), call `event_matches(event, self.comparison, value, false)?` directly with **ZERO extra `read()` calls**!
       - In `compare_fields`: accept `(a, a_event: Option<Event<'_>>, b, b_event: Option<Event<'_>>, op)` so neither `a` nor `b` is re-read when scalar!

**Test to add** (in `crates/core/src/query/filter.test.rs`):
- A counting `Record` test asserting that evaluating `year >= 1800` and `title ~ "Fa%st"` on a scalar field calls `read()` on the leaf value **exactly once** (not twice), and `a != b` on two scalar fields calls `read()` on each leaf **exactly once**.

---

### 2.3 Eliminate redundant `partition_point` binary searches in `FileCatalog` and `query/files.rs`

**Files:**
- `crates/core/src/ingestion/files/catalog.rs` (lines 277–305)
- `crates/core/src/query/files.rs` (lines 144–153, 186–209)

**Current inefficiencies:**
1. `FileCatalog::hit(i)` (`catalog.rs:292-304`) calls `self.sources.handle(i)` (binary search #1), gets `row`, and then calls `self.ordinal(i)` which calls `self.sources.row(i)` → `self.sources.handle(i)` (binary search #2!) even though `row.loc.file` is already in a local variable.
2. `FileCollection::select_page` (`files.rs:144-153`, dense `SortRoute::InputOrder`) iterates `self.catalog.input_records()` (which iterates each file's contiguous physical range `p.first..p.first + p.count`) and calls `self.catalog.sources.handle(ordinal)` (binary search) on **every single record** instead of tracking `(segment, slot)` across the contiguous range.
3. `FileCollection::computed_page` (`files.rs:199-202`) calls `self.catalog.ordinal(*i)` inside `sort_unstable_by` on every key tie ($O(N \log N)$ binary searches).

**Exact changes:**
1. In `crates/core/src/ingestion/files/catalog.rs`:
   - Add private helper:
     ```rust
     fn ordinal_in_file(&self, physical: usize, file: usize) -> usize {
         let first = self.sources.files[file].placed.get().expect("published file").first;
         assert!(physical >= first);
         self.order().bases[file] + (physical - first)
     }
     ```
   - Update `FileCatalog::ordinal(&self, i: usize)` to call `self.ordinal_in_file(i, self.sources.row(i).loc.file)`.
   - Update `FileCatalog::hit(&self, i: usize)` to compute `ordinal: self.ordinal_in_file(i, row.loc.file) as u64` using the `row` already fetched on line 294! (Eliminates 1 binary search per hit across ALL scans and deliveries.)
   - Add a helper on `FileCatalog` for dense input-order iteration with handles:
     ```rust
     /// Yield `(physical_ordinal, RecordHandle)` in logical input order with one binary search per file.
     pub(crate) fn input_record_handles(&self) -> impl Iterator<Item = (usize, RecordHandle)> + '_ {
         self.order().files.iter().flat_map(|&file| {
             let placement = self.sources.files[file].placed.get().expect("published file");
             let mut next_physical = placement.first;
             let end_physical = placement.first + placement.count;
             let mut handle = if placement.count > 0 {
                 self.sources.handle(next_physical)
             } else {
                 RecordHandle { segment: 0, slot: 0 }
             };
             std::iter::from_fn(move || {
                 if next_physical >= end_physical {
                     return None;
                 }
                 let current_physical = next_physical;
                 let current_handle = handle;
                 next_physical += 1;
                 if next_physical < end_physical {
                     handle.slot += 1;
                     if handle.slot == self.sources.ranges[handle.segment].count() {
                         handle.segment += 1;
                         handle.slot = 0;
                     }
                 }
                 Some((current_physical, current_handle))
             })
         })
     }
     ```
     (Check: if `input_records()` has no remaining callers after replacing `files.rs:146`, delete `input_records()` to avoid dead code.)
2. In `crates/core/src/query/files.rs`:
   - Line 144–153 (`SortRoute::InputOrder` dense branch):
     ```rust
     SortRoute::InputOrder if total as usize >= self.catalog.len().div_ceil(8) => self
         .catalog
         .input_record_handles()
         .filter(|&(_, handle)| hits[handle.segment].slots.contains(handle.slot))
         .map(|(ordinal, _)| ordinal)
         .skip(start)
         .take(count)
         .collect(),
     ```
   - Lines 195–208 (`computed_page`):
     Precompute the logical ordinal once per entry before sorting:
     ```rust
     let mut ranks = verified
         .into_iter()
         .map(|(physical, key)| Ok((key?, self.catalog.ordinal(physical), physical)))
         .collect::<Result<Vec<_>, Error>>()?;
     ranks.sort_unstable_by(|(a_key, a_ord, _), (b_key, b_ord, _)| {
         scan::compare_keys(a_key.as_ref(), b_key.as_ref(), descending)
             .then_with(|| a_ord.cmp(b_ord))
     });
     Ok(ranks
         .into_iter()
         .skip(start)
         .take(count)
         .map(|(_, _, physical)| physical)
         .collect())
     ```

---

### 2.4 Avoid unconditional posting clones in `Merge::push_group`

**File:** `crates/core/src/query/merge.rs` (lines 59–85)

**Current inefficiency:**
Line 68 calls `let mut slots = entry.slots.into_owned(); slots.intersect(&segment.hits.slots);` for **every** dictionary key in the segment, even when `entry.slots` is completely disjoint from `segment.hits.slots`. When a selective filter leaves 1–10 slots, this clones thousands of postings (including dense bitmaps) only to throw them away.

**Exact change:**
1. Add a helper on `Slots` in `crates/core/src/storage/slots.rs`:
   ```rust
   /// Return the intersection of `self` and `other` without cloning `other` when `self` is smaller.
   pub(crate) fn intersected_with(&self, other: &Self) -> Self {
       if self.is_empty() || other.is_empty() {
           return Self::default();
       }
       if let Self::One(slot) = *self {
           return if other.contains(slot) {
               Self::One(slot)
           } else {
               Self::default()
           };
       }
       if let Self::One(slot) = *other {
           return if self.contains(slot) {
               Self::One(slot)
           } else {
               Self::default()
           };
       }
       let mut result = if self.len() <= other.len() {
           self.clone()
       } else {
           other.clone()
       };
       let larger = if self.len() <= other.len() { other } else { self };
       result.intersect(larger);
       result
   }
   ```
   Wait: for `self` = `Sparse` (say 3 elements) and `other` = `Dense` (4,000 elements), `self.len() <= other.len()` clones the 3-element `Sparse` `Vec` (12 bytes) and probes 3 bits in `other`, instead of cloning a 512-byte dense bitmap! Even better: for `Sparse` `self` with `Dense` `other`, you can even check `self.iter().any(|s| other.contains(s))` before allocating at all!
   Specifically, before cloning in `intersected_with`, if `matches!(self, Self::Sparse(_))`:
   ```rust
   if let Self::Sparse(ids) = self {
       let mut out = Vec::new();
       for &slot in ids {
           if other.contains(slot) {
               out.push(slot);
           }
       }
       return Self::from_ids(out);
   }
   ```
   Look how clean and zero-allocation that is when disjoint (`out` never allocates if 0 slots match!!).
2. In `crates/core/src/query/merge.rs` line 68–72:
   Replace:
   ```rust
   let mut slots = entry.slots.into_owned();
   slots.intersect(&segment.hits.slots);
   ```
   with:
   ```rust
   let slots = segment.hits.slots.intersected_with(entry.slots.as_ref());
   ```
   (When `entry.slots` is `Cow::Owned` AND `segment.hits.slots` is larger than `entry.slots`, we could reuse `entry.slots` in place, or just let `intersected_with` handle it — wait: for `Memory` backend, `entry.slots` is always `Cow::Borrowed`, so `intersected_with` avoids ALL wasted clones on disjoint keys!)

**Test to add** (in `crates/core/src/storage/slots.test.rs`):
- Exhaustive oracle test for `Slots::intersected_with` across all `(Empty, One, Sparse, Dense) × (Empty, One, Sparse, Dense)` combinations (disjoint, partial overlap, subset, identical).

---

### 2.5 Short-circuit empty conjunctions in `FileFilter::new` & fix `Slots::intersect` / `Column::intersect`

**Files:**
- `crates/core/src/query/file_filter.rs` (lines 155–188)
- `crates/core/src/storage/slots.rs` (lines 155–167)
- `crates/core/src/storage/packed.rs` (lines 129–157)

**Exact changes:**
1. **`FileFilter::new` empty-prefix short-circuit** (`crates/core/src/query/file_filter.rs:156-188`):
   - Track `let mut empty_segment = false;` inside `for s in 0..segments`.
   - When `positive_conjunction && empty_segment`: push `Evidence::Exact(Slots::default())` and `continue` without calling `(prepared.lookup)(...)`!
   - When a term returns `slots` and `positive_conjunction && slots.is_empty()`: set `empty_segment = true;` (Wait: also check `input.as_deref().is_some_and(Slots::is_empty)` — if `conjunction_input(&terms[prefix..])` is empty, `empty_segment` is also `true` so we skip `(prepared.lookup)` and push `Evidence::Exact(Slots::default())`!).
   - Verify correctness: in a positive conjunction (`A && B && C`), if any term produces empty `Exact` or `Candidates` in segment `s`, the whole conjunction is guaranteed empty (`certain = ∅, possible = ∅`) in segment `s` regardless of remaining terms! Pushing `Evidence::Exact(Slots::default())` produces `(∅, ∅)` in `Expr::bounds`.
2. **`Slots::intersect` singleton fast-path** (`crates/core/src/storage/slots.rs:155-167`):
   - Before `match other`, add:
     ```rust
     if let Self::One(slot) = *self {
         if !other.contains(slot) {
             *self = Self::default();
         }
         return;
     }
     ```
   - Now `One(4000).intersect(Sparse(vec))` executes `vec.binary_search(&4000)` in $O(\log N)$ instead of linearly scanning `vec`.
3. **`Column::intersect` member-count vs byte-length fix** (`crates/core/src/storage/packed.rs:129-143`):
   - Currently line 135 checks `Some(input) if input.len() <= first.length() as u64`, comparing **member count** against **encoded byte length** (wrong for `Dense` columns where 512 bytes can hold 4,000 members!).
   - Fix: Add `fn max_members(self) -> u64` on `Column`:
     - `Self::Sparse(bytes)` → `bytes.len() as u64` (upper bound: each LEB128 varint is ≥ 1 byte, so `members <= bytes.len()`).
     - `Self::Dense(bytes)` → `bytes.len() as u64 * 8` (or better: if `matches!(first, Self::Dense(_))` and `input` is `Some(input)` and `input.len() <= first.length() as u64 * 4`, OR simply: when `first` is `Column::Dense(b)`, if `input` is `Some(input)` and `!matches!(input, Slots::Dense { .. })` — i.e., `input` is `One` or `Sparse` — ALWAYS start from `input.clone()` so we probe bits in `Dense` instead of materializing a full dense `Slots` from `b`!).
     - Even cleaner:
       ```rust
       let start_from_input = match (input, first) {
           (Some(input), _) if input.is_empty() => true,
           (Some(input), Self::Sparse(bytes)) => input.len() <= bytes.len() as u64,
           (Some(input), Self::Dense(_)) => !matches!(input, Slots::Dense { .. }),
           (None, _) => false,
       };
       ```
       Trace:
       - `input = One` / `Sparse` and `first = Dense` (512 bytes, 4,000 members): starts from `input.clone()` and probes `Dense` words directly! Never allocates a 512-byte dense `Slots`!
       - `input = Dense` and `first = Dense`: decodes `first` (or clones `input`) and does word-wise `&` — same cost either way; actually cloning `input` avoids decoding `first` into a new `Vec<u64>` AND runs `intersect_words` directly against `first`'s `&[u8]` slice! Wait: if `input` is `Some(input)` and `first` is `Self::Dense(_)`, starting from `input.clone()` is **ALWAYS** at least as fast as decoding `first.slots()` and then intersecting with `input`! Check that:
         - Decode `first.slots()` + `set.intersect(input)`: allocates `Vec<u64>`, decodes all words of `first` + counts popcnt + compacts, THEN loops over `input` words doing `&` + popcnt + compacts again!
         - Start from `input.clone()` + `result.intersect_words(first)`: copies `input` words once, loops over `first` words doing `&` + popcnt + compacts ONCE!
         - That's strictly better for **ALL** `input` variants whenever `first` is `Self::Dense(_)`!
         - So:
           ```rust
           let start_from_input = match (input, first) {
               (Some(input), Self::Sparse(bytes)) => input.len() <= bytes.len() as u64,
               (Some(_), Self::Dense(_)) => true,
               (None, _) => false,
           };
           ```
         - Double-check edge case: if `input` is `Some(empty)` and `first` is `Self::Sparse(bytes)`, `0 <= bytes.len()` is `true` → clones empty `input` → loop breaks immediately on `result.is_empty()`!

---

### 2.6 Don't serialize `mapped == true` reads under the exclusive `budget.write()` lock & deduplicate `Reader::maps`

**Files:**
- `crates/core/src/ingestion/files/input.rs` (lines 25–27, 49–125)
- `crates/core/src/ingestion/files/build.rs` (lines 249–281)
- `crates/core/src/ingestion/files/read.rs` (lines 230–258, 337–339)

**Current inefficiencies:**
1. Even when `mapped == true` (zero bytes allocated in `self.bytes` / `self.buffer`), files or scan windows `> WINDOW` (256 KiB) still acquire the exclusive `budget.write().await` lock, serializing all worker tasks.
2. In `Reader::fill` (`read.rs:337-338`), every non-coalesced span in the same mapped file pushes another clone of the exact same `Arc<Mmap>` into `self.maps` (up to 64 clones per batch).

**Exact changes:**
1. In `crates/core/src/ingestion/files/build.rs` (line 250):
   - Change `let large = input.oversized();` to `let large = !p.mapped && input.oversized();`.
   - In `crates/core/src/ingestion/files/input.rs` (line 85):
     - Change `if !large && version.len > WINDOW - total` to `if !p.mapped && !large && version.len > WINDOW - total`.
     - Add a batch-count cap when `p.mapped` (e.g. `self.files.len() >= read::BATCH` — wait: `batch` already has `<= read::BATCH` = 64 paths, so a mapped worker drains at most 64 files per `read()` call!).
     - Also when `p.mapped`, `total` doesn't need to bound mmap'd sizes; only count buffered bytes in `total` (or keep `total += version.len` unused when `p.mapped`).
2. In `crates/core/src/ingestion/files/read.rs`:
   - Line 230: `let large = !sources.mapped && budget > WINDOW;`
   - Also check lines 217–228: when `sources.mapped == true`, we still want bounded `BATCH` (64) records per window (so callbacks borrow bounded spans and workers yield), and `budget` doesn't need to abort at `WINDOW` or wait for `jobs.budget.write().await`! Actually, keep `window_budget` unchanged if `delivery.test.rs` / `delivery.rs` expects `window.count == missing.len()`!
   - **CHECK `delivery.rs:168-171`!** `plan_delivery_window` ALSO calls `read::window_budget(...)` and asserts `assert_eq!(window.count, missing.len());`!
   - Therefore: **DO NOT** change the `window_budget` loop in `Reader::window` (keep `count` identical between `plan_delivery_window` and `Reader::window`!), ONLY change line 230 to `let large = !sources.mapped && budget > WINDOW;` so mapped windows NEVER acquire `jobs.budget.write().await` (they take `shared` or no lock at all)!
   - In `Reader::fill` (lines 337–338), deduplicate `self.maps`:
     ```rust
     if let Some(map) = map {
         if !self.maps.last().is_some_and(|last| Arc::ptr_eq(last, map)) {
             self.maps.push(map.clone());
         }
     }
     ```
     Verify line 300 of `read.rs`: `map: mapped.then(|| self.maps.len() - 1)` — since `self.maps.last()` IS `map`, `self.maps.len() - 1` still points to the exact right `Arc<Mmap>`!

---

### 2.7 Hot-path micro-inefficiencies

Apply these seven small, self-contained wins:

1. **Remove `&v` (`&&T`) double-indirection in `helpers/serde.rs`**:
   - At lines 211, 270, 312, 319, 337, 348 of `crates/core/src/helpers/serde.rs`, change `&v` to `v` (since `v: &T` and `T: Serialize + ?Sized` already implements `Record`, `v` coerces directly to `&dyn Record` without wrapping in `&&T`).
2. **Fix `FieldSegment::scalar` buffer-reuse oscillation & support `Bool` ranges** (`crates/core/src/storage/field.rs`):
   - In `FieldSegment::scalar` (lines 63–85): keep the fast path for unique-string fields, OR simplify by checking `insert_existing` whenever `buffer.capacity() > 0`, AND when a new key is inserted after a hit had previously populated `buffer`, keep `buffer` allocated (`buffer.reserve(len)`) only when needed — wait: why did `buffer` reset to 0 on a new key? Because line 67 did `std::mem::take(buffer)` unconditionally!
   - Instead:
     ```rust
     crate::Event::Text(s) => {
         if buffer.capacity() != 0 {
             buffer.clear();
             buffer.push_str(s);
             let key = ScalarKey::String(std::mem::take(buffer));
             if self.writable().insert_existing(&key, slot)? {
                 if let ScalarKey::String(reused) = key {
                     *buffer = reused;
                 }
                 return Ok(());
             }
             // New key on a field that previously had repeats: keep `buffer` warm for the next repeat.
             let ScalarKey::String(mut text) = key else {
                 unreachable!()
             };
             let len = text.len();
             text.shrink_to_fit();
             self.writable().insert(ScalarKey::String(text), slot)?;
             buffer.reserve(len.max(16));
             return Ok(());
         }
         let text = s.to_owned();
         let len = text.len();
         if self.writable().insert(ScalarKey::String(text), slot)? {
             buffer.reserve(len.max(16));
         }
         return Ok(());
     }
     ```
     Verify existing test `storage/field.test.rs:67` (`a_short_new_key_does_not_keep_the_previous_long_probe_buffer`):
     - `long` (8192) inserted (cap 0 → inserted, returns `false`, cap stays 0).
     - `long` repeated → returns `true` → `buffer.reserve(8192)`.
     - `long` repeated → `insert_existing` hits!
     - `"b"` inserted → `insert_existing` misses → `text.shrink_to_fit()` shrinks `"b"` before inserting → test passes `assert!(key.capacity() < long.len())`! AND `buffer` stays warm (`reserve(16)`) for subsequent repeats!
   - Also in `storage/field.rs` (`range_bounds`, lines 244–262): add `ScalarKey::Bool(_)` arm:
     ```rust
     ScalarKey::Bool(_) => (Included(&ScalarKey::Bool(false)), Included(&ScalarKey::Bool(true))),
     ```
     And remove `|| (p.comparison.is_range() && matches!(value, BoundValue::Bool(_)))` from `FieldIndex::prepare`! Now `flag > false` / `flag < true` uses `FieldIndex` directly instead of scanning!
3. **Avoid 1 MiB `BigramBuilder` allocation on empty `Collection::build`** (`crates/core/src/ingestion/dispatch.rs:12-22`):
   - At the very top of `dispatch`, add:
     ```rust
     if segments.is_empty() {
         return Ok((Vec::new(), 0));
     }
     ```
   - Also in `crates/core/src/ingestion/build.rs:133` (`Collection::serial`), skip `SegmentBuilder::new(...)` when `segments.is_empty()`.
4. **Avoid realloc in `NumberKey::parse`** (`crates/core/src/model/number.rs:78-83`):
   - Preallocate exact capacity:
     ```rust
     let significant_len = length - leading_zeroes - trailing_zeroes;
     let mut coefficient = String::with_capacity(significant_len);
     for byte in digits.skip(leading_zeroes).take(significant_len) {
         coefficient.push(char::from(byte));
     }
     let coefficient = coefficient.into_boxed_str();
     ```
5. **Replace `BTreeSet<Gram>` with `Vec<Gram>` + sort/dedup in `FailedFile::new`** (`crates/core/src/ingestion/files/failure.rs:38-46`):
   - Collect into `let mut grams = Vec::new();`, run `folded_pairs(chunk.valid(), |gram| grams.push(gram));`, then `grams.sort_unstable(); grams.dedup(); Arc::from(grams)`. (Or even better, deduplicate per chunk if a failed file is huge, e.g., when `grams.len() > 262_144`, `grams.sort_unstable(); grams.dedup();` so peak memory stays bounded!)
6. **Pre-size `String` in `xml_text`** (`crates/core/src/helpers/decode.rs:45`):
   - Change `let mut out = String::from(prefix);` to `let mut out = String::with_capacity(text.len()); out.push_str(prefix);`.
7. **Shrink `Packed::ends` from `Vec<usize>` to `Vec<u32>`** (`crates/core/src/storage/packed.rs:9, 51, 61-62`):
   - Store `ends: Vec<u32>`, push `u32::try_from(self.data.len()).expect("segment bigram arena exceeds u32")` on line 51, and cast `as usize` when slicing `self.data`. Halves the bigram directory memory on 64-bit.

---

## Part 3: Simplification & Code Reduction

### 3.1 Remove the `roaring` dependency

**Files:**
- `crates/core/Cargo.toml` (delete `roaring = "=0.11.5"`)
- `crates/core/src/storage/slots.rs` (lines 107–112)
- `crates/core/src/storage/packed.rs` (lines 74–79)
- `crates/core/src/storage/field.rs` (lines 185–198)
- `crates/core/src/storage/text.rs` (lines 52–63)
- `crates/core/src/diagnostics.rs` (lines 21–26)
- `crates/core/src/query/diagnostics.test.rs` (lines 203–210, 221–247)

**Current waste:**
`roaring` (plus `byteorder` and `bytemuck`) is used on **one single line** (`storage/slots.rs:109`) solely to build a temporary `RoaringBitmap` for every posting during `Index::inventory()` to report a synthetic serialized byte count.

**Exact change:**
1. Remove `roaring = "=0.11.5"` from `crates/core/Cargo.toml` (and run `cargo check --workspace` to update `Cargo.lock` if appropriate — note: verify `--locked` vs updating `Cargo.lock` cleanly!).
2. In `crates/core/src/storage/slots.rs`, replace `serialized_bytes(&self) -> u64` with `payload_bytes(&self) -> u64`:
   ```rust
   /// Logical storage bytes for this posting set in its current representation.
   pub(crate) fn payload_bytes(&self) -> u64 {
       match self {
           Self::One(_) => size_of::<u32>() as u64,
           Self::Sparse(ids) => (ids.len() * size_of::<u32>()) as u64,
           Self::Dense { words, .. } => (words.len() * size_of::<u64>()) as u64,
       }
   }
   ```
3. In `crates/core/src/storage/field.rs:192`: call `entry.slots.payload_bytes()`.
4. In `crates/core/src/storage/packed.rs`: add `pub(super) fn tally(&self, mut emit: impl FnMut(u16, u64, u64))` (emitting `(key, member_count, raw_column_bytes)`) OR keep `visit` and report actual packed column byte length `bytes.len() as u64` in `TextIndex::tally`!
   - Actually reporting actual packed bytes (`size_of::<u16>() as u64 + column.length() as u64`) avoids even decoding every column into `Slots` during `TextIndex::tally`!
   - Let's verify `diagnostics.test.rs`!
     - `diagnostics.test.rs:208`: previously asserted `assert!(inventory.payload_bytes > 16);` because Roaring headers were ≥ 16 bytes.
     - With real payload bytes on `[json!({"v":"aa"}), json!({"v":"aa"}), json!({"v":"ab"}), json!({})]`:
       - Field `v`: `"aa"` (`1+2+8 = 11`) + `"ab"` (`1+2+4 = 7`) = `18` bytes.
       - Text FTS (packed columns): `"aa"` (`2+2 = 4` bytes) + `"ab"` (`2+1 = 3` bytes) = `7` bytes.
     - Update `diagnostics.test.rs:208` to `assert!(inventory.payload_bytes > 0);` (or assert exact expected bytes for field and text separately).
     - `diagnostics.test.rs:243` (`inventory.payload_bytes == first.payload_bytes + second.payload_bytes`): remains **100% true** because per-segment packed bytes and per-segment `Slots::payload_bytes()` are strictly additive across segments!
5. Update doc comments in `crates/core/src/diagnostics.rs:24-25` and `crates/core/src/storage/packed.rs:74` to state that `payload_bytes` reports logical key bytes plus stored posting bytes (no longer mentioning portable Roaring bytes).

---

### 3.2 Remove `GramDictionary` trait object and spill-and-re-expand in `Channel::finish`

**Files:**
- `crates/core/src/storage/mod.rs` (lines 83–136)
- `crates/core/src/storage/bigram.rs` (lines 6, 78–190)
- `crates/core/src/storage/packed.rs` (add `push_slots`)
- `crates/core/src/storage/storage.test.rs` (remove `impl GramDictionary for Sorted<u16>`)
- `crates/core/src/storage/bigram.test.rs` (update `BigramBuilder::new` / `Channel::new` signatures)
- `crates/core/src/storage/build.rs` (line 41: `BigramBuilder::new()`)
- `crates/core/src/storage/field.rs` (line 27: `Arc<dyn Store<ScalarKey>>`)

**Current waste:**
1. `GramDictionary` is an internal spill buffer inside `BigramBuilder` that is immediately converted to `Packed` on `finish()`. Making it a `Box<dyn GramDictionary>` trait object adds unnecessary abstraction, and `Channel::finish` re-expands every `Slots` back into `Vec<GramBlock>` one slot at a time just to call `Packed::push`.
2. `DictionaryBackend::create` returns `Box<dyn Store<Key>>`, which `FieldSegment::new` immediately converts via `Arc::from(...)` (allocating a second heap object).

**Exact changes:**
1. Delete `pub(crate) trait GramDictionary`, `impl GramDictionary for BTreeMap<u16, Slots>`, `DictionaryBackend::gram_dictionary`, and `impl GramDictionary for Sorted<u16>` (in `storage.test.rs`).
2. In `crates/core/src/storage/mod.rs`: change `DictionaryBackend::create` to return `std::sync::Arc<dyn Store<Key>>` directly (`Arc::new(Memory(BTreeMap::new()))` / `Arc::new(tests::Sorted(Vec::new()))`), and in `FieldSegment::new` (`field.rs:27`) use `store: backend.create()`.
3. In `crates/core/src/storage/packed.rs`: add `pub(super) fn push_slots(&mut self, key: u16, slots: &Slots)`:
   - Encodes `slots` directly into `self.data` (using LEB128 gaps if `slots.len() < self.dense_bytes as u64` and encoded length `< self.dense_bytes`, else writing the dense bitmap directly from `slots`'s words/bits!).
   - Share the LEB128 gap-encoding loop between `push` and `push_slots` via a small helper `fn push_sparse(&mut self, start: usize, slots: impl Iterator<Item = u32>) -> bool` (returning `true` if it fit under `self.dense_bytes`, `false` if it overflowed and needs dense fallback).
4. In `crates/core/src/storage/bigram.rs`:
   - Change `Channel::postings` from `Option<Box<dyn GramDictionary>>` to `Option<BTreeMap<u16, Slots>>`, and remove the `backend: DictionaryBackend` field from `Channel`, `Channel::new()`, and `BigramBuilder::new()`.
   - In `Channel::finish`:
     ```rust
     if let Some(postings) = self.postings.take() {
         // Publish any remaining blocks into postings first!
     ```
     Specifically:
     ```rust
     if self.postings.is_some() {
         self.publish();
         for (pair, slots) in self.postings.take().expect("spilled postings") {
             packed.push_slots(pair, &slots);
         }
     } else {
         self.blocks.sort_unstable_by_key(|b| (b.pair, b.first_slot));
         for group in self.blocks.chunk_by(|a, b| a.pair == b.pair) {
             packed.push(group);
         }
         self.blocks.clear();
     }
     ```
   - In `Channel::publish`: merge directly into `BTreeMap<u16, Slots>`.
   - Update `bigram.test.rs` (`BigramBuilder::new()`, `Channel::new()`, removing the unnecessary `for backend in [Memory, Sorted]` loop in `bigram.test.rs` since `BigramBuilder` no longer depends on `DictionaryBackend`!).

---

### 3.3 Retire `Term::Compare` and unify onto `Term::Predicate`

**Why `Term::Predicate` can replace `Term::Compare` (and the one index fix required first):**
All real production/benchmark usages of `Term::Compare` are `places = []` and `contributors = []` in `crates/loader-json/examples/bench_musenalm_json/main.rs` (Q113 & Q117). All other occurrences are internal unit tests written before `Term::Predicate` existed.

**CRITICAL PREREQUISITE (prevents index regression on Q113 / Q117):**
Currently `FieldSegment` (`crates/core/src/storage/field.rs`) has a single boolean `explicit_values_complete` that becomes `false` on BOTH:
1. An intermediate implicit array (`through_key` → `implicit_array()`), AND
2. A terminal array (`container(_, EmptyArray | NonEmptyArray)`).

Because `places` and `contributors` contain arrays, `explicit_values_complete` is `false` on those indexes! When Q113/Q117 move from `Term::Compare` to `Term::Predicate { path: "places", Eq, Any, Literal(Array([])) }`, `FieldIndex::prepare` would fall back to a full scan unless we split those two booleans!

**Exact changes:**
1. **Split `explicit_values_complete` in `crates/core/src/storage/field.rs`**:
   - Replace `explicit_values_complete: bool` on both `FieldSegment` and `FieldIndex` with:
     - `has_implicit_array: bool` (starts `false`, set `true` in `implicit_array()`, combined via `|=`)
     - `has_terminal_array: bool` (starts `false`, set `true` in `container()` when `matches!(key, ScalarKey::EmptyArray | ScalarKey::NonEmptyArray)`, combined via `|=`)
   - In `FieldIndex::prepare`:
     ```rust
     let BoundTerm::Predicate(predicate) = term else {
         return Err(ScanReason::UnsupportedComparison);
     };
     let value = predicate.literal().ok_or(ScanReason::UnsupportedComparison)?;
     if self.has_implicit_array {
         return Err(ScanReason::UnsupportedComparison);
     }
     let is_container = matches!(value, BoundValue::Container(_));
     if !is_container && self.has_terminal_array {
         return Err(ScanReason::UnsupportedComparison);
     }
     // Postings only prove existence. An empty wildcard selection can
     // satisfy All even when this dictionary has no posting for the row.
     if predicate.quantifier == crate::Quantifier::All
         && predicate.path.0.contains(&PathStep::Each)
     {
         return Err(ScanReason::UnsupportedComparison);
     }
     let comparison = predicate.comparison;
     ```
   - Verify why this is 100% sound:
     - When `value` is `BoundValue::Container(_)` (e.g. `places = []`, `places = ["ger"]`, `meta = {}`), `Predicate::matches` sets `flatten = false`, so terminal arrays are NOT flattened; only `has_implicit_array` (an ancestor `PathStep::Key` crossing an array) can make `Predicate` see values that `FieldIndex` did not index!
     - When `value` is a scalar, `Predicate::matches` sets `flatten = true`, so BOTH `has_implicit_array` and `has_terminal_array` must be `false` to use `FieldIndex`.
     - For `All` + `PathStep::Each`, an empty array at `[*]` vacuously satisfies `All` without a posting, so it still scans.
     - For `Any` + `PathStep::Each` (`tags[*] ?= "ger"`), an empty array is `false`, so it uses `FieldIndex` (exact)!
2. **Remove `Term::Compare` and `BoundTerm::Compare`**:
   - `crates/core/src/query/mod.rs`: delete the `Compare { path, comparison, literal }` variant from `pub enum Term<'a>` and update the doc comment on `Term`.
   - `crates/core/src/query/term.rs`:
     - Delete `BoundTerm::Compare` variant and its arms in `bind` and `matches`.
     - Remove the `prototype: bool` parameter from `selected_matches` (it is now always `Predicate` semantics).
   - `crates/core/src/query/plan.rs`: delete `BoundTerm::Compare` arms in `choose_access`.
   - `crates/core/src/query/error.rs`: update `Error::InvalidRangeLiteral` display message from `"ranges compare numbers or strings"` to `"ranges compare booleans, numbers or strings"` (matching `Predicate::new`!).
3. **Update `crates/loader-json/examples/bench_musenalm_json/main.rs` (lines 147–158)**:
   - Replace `Term::Compare { path: path.parse()?, comparison: Comparison::Eq, literal: Literal::Array(Vec::new()) }` with:
     ```rust
     Term::Predicate {
         path: path.parse()?,
         comparison: obj_core::Comparison::Eq,
         quantifier: obj_core::Quantifier::Any,
         operand: obj_core::Operand::Literal(obj_core::Literal::Array(Vec::new())),
     }
     ```
   - Verify Q113 and Q117 still plan as `AccessRoute::Exact { index }` on the `places` / `contributors` field index!
4. **Update internal tests (every single file referencing `Term::Compare` or `compare(...)`)**:
   - `crates/core/src/query/query.test.rs`:
     - Change `pub(super) fn compare(path: Path, comparison: Comparison, literal: Value) -> Term<'static>` to construct `Term::Predicate { path, comparison, quantifier: Quantifier::Any, operand: Operand::Literal(Literal::from_record(&literal).unwrap()) }`.
       *(Using `Quantifier::Any` matches `Term::Compare`'s any-occurrence semantics on `PathStep::Each` and avoids vacuous matches on empty arrays `[]`!)*
     - Update `comparisons_distinguish_missing_empty_and_present_values` (lines 81–121):
       - For `Comparison::Eq`: unchanged (`vec![ordinal]`).
       - For `Comparison::Ne`: under `Term::Predicate` semantics, `a != null` matches every present non-null value, container `a != []` / `a != {}` / `a != [null]` / `a != {"key": null}` matches every present non-equal value (including other types via `Literal::equals`), while scalar `a != ""` / `a != " "` / `a != 0` / `a != false` matches only present values of the **same type** that differ (e.g. `a != ""` matches `" "` only; `a != 0` matches none; `a != false` matches none). Update the expected set in this test accordingly!
       - Also note: for `value = json!(null)` on `json!([null])` (ordinal 6), with `flatten = true` (`null` is scalar!), `a = null` flattens `[null]` and matches BOTH ordinal 1 (`null`) and ordinal 6 (`[null]`)! Update that expectation explicitly to document flattening (or test `a = [null]` separately from `a = null`).
     - Update `validates_every_term_and_sort_before_delivering_a_page` (lines 293–299):
       - Line 294 previously tested `Comparison::Ge` with `json!(true)` expecting `Error::InvalidRangeLiteral`. Under `Term::Predicate`, `Bool` ranges are valid; change the invalid range literal to `json!(null)` or `json!([])` so `Error::InvalidRangeLiteral` is still tested!
     - Update `out_of_range_resident_number_can_be_compared_to_other_types` (lines 355–375):
       - Under `Term::Predicate`, `ne` against `json!(null)`, `json!([])`, `json!({})` matches `[0]`; `ne` against `json!(false)` and `json!("1")` returns `[]` (cross-type `!=` is `false`, still without parsing the out-of-range number!).
   - `crates/core/src/query/postings.test.rs`:
     - Line 29 (`compare(each.clone(), Comparison::Ne, json!("eng"))`): still matches `[0]` (`["ger", "ger"]`).
     - Line 62–110 (`ranges_are_bounded_to_the_literal_type_and_keep_exact_decimals`): `records` includes `[]` at `@root`, so `has_terminal_array` is `true` for `@root` (scan route) — verify parity still holds AND add a second sub-case without `[]` (or with `{}`) verifying `AccessRoute::Exact` is used on `@root`!
     - Line 175 (`a_container_in_an_excluded_record_allows_computed_order`): switch `Term::Compare` to `Term::Predicate` with `Quantifier::Any` (`v ?>= 1`).
   - `crates/core/src/storage/field.test.rs`:
     - Update `FieldSegment` literal (`has_implicit_array: false, has_terminal_array: false`) and line 48 (`Term::Predicate` with `Quantifier::Any`).
   - `crates/core/src/index/index.test.rs`:
     - Lines 40 and 104: switch `Term::Compare` to `Term::Predicate` with `Quantifier::Any`.
   - `crates/core/src/model/record.test.rs`:
     - Lines 22, 82, 87, 218: switch `Term::Compare` to `Term::Predicate` with `Quantifier::Any`.
   - `crates/core/src/query/fts.test.rs` & `crates/core/src/query/diagnostics.test.rs`:
     - Uses `tests::compare(...)` helper from `query.test.rs`; verify every assertion (especially `diagnostics.test.rs:142` `year != 1808`, `diagnostics.test.rs:161` `tag = null`, and `fts.test.rs:142-146`). Notice in `diagnostics.test.rs:161`: if `tag` has `[]` in `worked_records()`, `has_terminal_array` is `true` so `tag = null` scans instead of `Exact`! Check `diagnostics.test.rs:161` and either test `Exact` on a non-array field (like `year = 1808` or `tag = []`!) or verify the expected route.

---

## Validation and Benchmark Requirements

Per `docs/ai/README.md` section 7, this is a large multi-component task. Before declaring complete:

1. **Formatting & Lints:**
   - `cargo fmt --check`
   - `cargo clippy --workspace --all-targets -- -D warnings`
   - `cargo clippy --workspace --all-targets --all-features -- -D warnings`
2. **Full Test Suite (both feature configurations):**
   - `cargo test --workspace`
   - `cargo test --workspace --all-features`
   - Verify all new regression tests for Parts 1, 2, and 3 pass.
3. **Verify `roaring` removal:**
   - Confirm `roaring` no longer appears in `crates/core/Cargo.toml` or `cargo tree -p obj-core --all-features`.
4. **Benchmarks (compare against base `main` `8e4effdfe8`):**
   - Build release binaries:
     `cargo build --release --features file-ingestion --example bench_file_ingestion --example bench_slot_intersections`
     `cargo build --release -p obj-loader-json --example bench_musenalm_json`
   - Run and record comparable timings before/after (at least 1 warmup + 3 rounds):
     - `bench_slot_intersections` (verifies `Slots::intersect` and `Column::intersect` changes)
     - `bench_file_ingestion` (verifies `FileCatalog::hit`, `FileTable::order`, `mapped` concurrency, `select_page`)
     - `bench_musenalm_json` (verifies Q113/Q117 stay indexed after retiring `Term::Compare`, and verifies zero regression across the 150-query suite)
5. **Completion:**
   - Move this task file to `docs/ai/done/core-review-fixes-I.md`, append `## Implementation report`, commit, and push on `integration/core-review-fixes-i`.

## Implementation report

Completed 2026-11-30 on `integration/core-review-fixes-i`, starting at the specified
`8e4effdfe8`. The final implementation is `4c347d2855`, which also integrates the
native-delivery benchmark update from current main (`d78a0e21ef`).

### Changes

- Literal equality requires a single matching header and checks depth, object keys and child
  counts. Identical numeric spellings undergo one validation because a reader-supplied literal
  can contain an invalid token.
- The parser distinguishes pattern escapes from ordinary string escapes, checks the complete
  expression tree against the planner depth bound, enforces the root token boundary, and bounds
  byte-size coefficients. The Serde map adapter reports dangling keys. Diagnostic timing
  uses saturating subtraction.
- Field comparisons reuse scalar events and support structural equality and inequality.
  Tests cover both operand orders, six value kinds, one-level terminal flattening and read counts.
  The existing ambiguity rule for independent scalar arrays is preserved. A single selected
  inner array on each side can be compared structurally, as required by item 1.4.
- Empty result pages skip sort-key extraction. Computed ordering visits each candidate once
  for key extraction and uses a bounded heap for small pages or a full sort for larger pages.
  Long text keys with identical prefixes can still require reads during comparison.
- File ordering follows path components. Dense pages advance segment handles through file
  extents, while computed pages cache logical tie-break ordinals. Mapped reads avoid the
  exclusive buffer budget and consecutive spans share one mapping reference.
- Segment builders recover cleanly after failed reads. Positive file conjunctions skip further
  lookups after a decisive empty posting. Posting intersections handle singleton, sparse and
  dense representations and avoid unnecessary dictionary clones.
- Field indexing supports boolean ranges, retains a reusable string probe after misses and
  distinguishes implicit from terminal arrays. Empty builds skip builder allocation.
  Decimal and XML decoding reserve output capacity. Failed-file bigram collection periodically
  deduplicates within a bounded vector. Packed directories use checked 32-bit offsets.
- Removed the Roaring dependency, its synthetic serialization metric, and the gram spill
  dictionary trait. Spilled postings encode directly to packed columns. Inventory now reports
  stored posting payload plus logical key bytes. Field stores use shared ownership directly.
- Retired `Term::Compare` and migrated repository callers to `Term::Predicate`. Tests cover
  exact empty-array probes, fallback for implicit arrays and vacuous wildcard selection.

### Specification details resolved during implementation

Removing the six borrows in the Serde adapter produced Rust error E0277. Serde requires
support for `T: Serialize + ?Sized`, and converting a reference to such a value directly
to `&dyn Record` requires a sized pointee. The existing reference adapter was retained.

The prose trace for four source backslashes before a percent disagreed with the specified
escape algorithm. The implementation follows the algorithm. Three backslashes followed by
percent encode a literal backslash and literal percent. Four encode two literal backslashes
followed by a wildcard. The parser tests cover both combinations.

The baseline benchmark had no whole-field indexes for entries.places or contents.contributors.
It scanned 4,928 and 133,948 candidates on Q113 and Q117 respectively. The benchmark now
requests those two indexes locally and asserts zero scan candidates. The fixture schemas and
settings for other consumers retain their original configuration.

### Implementation commits

| Branch | Commit | Work |
| --- | --- | --- |
| task/core-review-fixes-i/correctness | `6881833702` | Part 1 except field-to-field comparisons |
| task/core-review-fixes-i/performance | `a19734cc8f` | Items 1.4 and 2.1–2.6 |
| task/core-review-fixes-i/simplification | `385a083eba` | Part 3, index routes and benchmark migration |
| integration/core-review-fixes-i | `a2be19807b` | Item 2.7 |
| integration/core-review-fixes-i | `d94dc321ef`, `3b056d21c0`, `5fdff94eaf` | Reviewed and merged the three parts |
| integration/core-review-fixes-i | `cbc15738d2`, `4c347d2855` | Bounded reader function length and reconciled the current benchmark driver |

### Validation

The following checks passed on the integrated implementation.

- `cargo fmt --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo clippy --workspace --all-targets --all-features -- -D warnings`
- `cargo test --workspace` and `cargo test --workspace --all-features` each passed 122 core
  tests, 6 loader tests and 5 doctests. The loader enables core file ingestion in the workspace.
- `cargo test -p obj-core --lib` separately passed 93 tests with file ingestion disabled.
- `cargo tree -p obj-core --all-features` and the core manifest contain no roaring dependency.
  The Cargo lockfile also dropped byteorder and bytemuck.
- `git diff main..HEAD --check` passed. Source checks found no remaining retired term variant
  or spill dictionary trait.

### Release measurements

Fedora Linux 7.3.3-200.fc44.x86_64, Intel Core i9-13900K, 32 logical CPUs, Rust 1.100.0.
Built with `cargo build --release --features file-ingestion --example bench_file_ingestion
--example bench_slot_intersections` and `cargo build --release -p obj-loader-json
--example bench_musenalm_json`. Ran the three executables without arguments. Compared
`8e4effdfe8` to `cbc15738d2` using the same benchmark driver generation and integration
worktree fixture. Each binary received a warm-up followed by three measured invocations.
The core implementation at the final merge is identical. The final native-delivery benchmark
driver also received a warm-up and three measured runs.

Slot intersection medians, in microseconds per query, on the example's generated 32,768 rows:

| Case | Base | Integrated |
| --- | ---: | ---: |
| Sparse/sparse | 0.874 | 0.829 |
| Sparse/dense | 0.777 | 0.740 |
| Dense/sparse | 0.910 | 0.862 |
| Dense/dense | 1.359 | 1.356 |
| Sparse then dense text | 3.566 | 3.552 |
| Sparse then selective text | 2.737 | 2.643 |
| Dense text then sparse | 1687.424 | 1629.828 |
| Dense then selective text | 95.458 | 93.988 |
| Field OR and subtraction | 2.061 | 2.010 |

File ingestion uses 4,096 records of 64 bytes. In the initial unrestricted run, packed
one-worker build medians were 1,535 and 3,017 microseconds. To investigate variation on this
hybrid CPU, both binaries were warmed up and repeated in alternating order for seven rounds
with `taskset -c 0,2,4,6,8,10,12,14`. Each round contains three measured samples per case.
The packed-build slowdown did not reproduce. The fixed-core medians below are microseconds,
shown as base / integrated. The benchmark's count, payload and file-open assertions passed.

| Layout / workers | Build | Scan locators | Scan bytes | All bytes |
| --- | ---: | ---: | ---: | ---: |
| Packed / 1 | 2061 / 1898 | 624 / 626 | 843 / 786 | 302 / 306 |
| Packed / 4 | 1518 / 1408 | 293 / 296 | 459 / 462 | 324 / 323 |
| Separate / 1 | 8706 / 8283 | 4319 / 4401 | 4624 / 4687 | 4010 / 4096 |
| Separate / 4 | 4250 / 4245 | 1936 / 1925 | 2102 / 2095 | 4005 / 4022 |

The bundled Musenalm fixture contains 148,486 records across seven collections. The median
150-query pass went from 2,895.1 to 2,781.2 ms using the comparable drivers. End-to-end time
went from 3,269.2 to 3,134.4 ms. Q113 went from 4.845 to 0.050 ms (951 matches) and Q117
from 95.822 to 0.074 ms (63,520 matches), both with zero source scans after adding the
benchmark-local indexes. Per-query times varied. The largest median increases were Q070
(87.4 to 92.9 ms) and Q067 (89.3 to 92.1 ms), both client-side filtering cases.

All 150 totals and emitted page sizes matched the base across measured rounds. Both revisions
matched the count manifest on 148/150 cases. The pre-existing numeric FTS discrepancies were
Q020 (165 versus 163 expected) and Q027 (2,114 versus 215 expected). The final driver from
current main also passed 150/150 page-size checks with those same two count differences and a
median query pass of 1,835.3 ms.

The integration worktree remains at `/home/simon/source/obj-integration-core-review-fixes-i`
for merge review. All three subordinate worktrees were removed after verifying integration
and clean local state.
