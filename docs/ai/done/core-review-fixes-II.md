# Core Review Fixes II: Early-Stop Visitors, Bounded Range Probes, and Safety Hardenings

Address the remaining most-urgent items from `docs/ai/generated/remaining-review-I.md` against `main` (`78a6391b68`):

1. **Early termination (`ControlFlow<()>`) in `Record::read` / `Visitor`** — avoids walking the rest of containers once a consumer has its answer, before more loaders implement `Record`.
2. **`FieldIndex` range queries respecting `input` slot bounds** — eliminates full-segment posting unions when an earlier conjunction term already narrowed the segment.
3. **Targeted safety & correctness hardenings + invariant assertions** — clean `JoinSet` shutdown in `build::run`, `UnexpectedEof → StaleSource` detection on cached handles in `Reader::fill`, bounded buffer allocation & shrinking in `FailedFile::matches`, and compile-time / debug invariant assertions.

**Explicit exclusions (stay deferred in `docs/ai/generated/remaining-review-I.md`):**
- Do **not** feature-gate or relocate `quick-xml` or `htmlize`.
- Do **not** change public `usize` fields in `RecordHandle`, `FileEntry`, `BuildDiagnostics`, etc.
- Do **not** refactor `file_filter::Expr`, `Store<Key>`, or recursive walkers into manual stacks.

---

## Workflow and Branch Rules

- Read and follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`. Never write to `docs/human/`.
- All new and modified code MUST follow `TIGER_STYLE.md` and `coding_style.md` (functions ≤ 70 lines, lines ≤ 100 columns, blank vertical lines between methods/sections, meaningful non-abbreviated names, doc comments on structs, assertions on preconditions/invariants).
- Create one integration branch and worktree from `main` (`78a6391b68`):
  - Branch: `integration/core-review-fixes-ii`
  - Worktree: `/home/simon/source/obj-integration-core-review-fixes-ii`
- Do all edits, tests, benchmarks, and commits inside that integration worktree (or subordinate subtask worktrees merged into it). Never commit or push to `main`.
- Push after every commit and confirm each push succeeds.

---

## Part 1: Early Termination (`ControlFlow<()>`) in `Record::read` / `Visitor`

### 1.1 Update the `Visitor` type alias (keep `Record::read` returning `Result<(), Error>`)

**File:** `crates/core/src/model/record.rs` (lines 1–35)

**Design:**
- Change `Visitor` to return `Result<std::ops::ControlFlow<()>, Error>`:
  ```rust
  use std::ops::ControlFlow;

  pub type Visitor<'a> = dyn FnMut(Event<'_>) -> Result<ControlFlow<()>, Error> + 'a;
  ```
- **Keep `Record::read(&self, emit: &mut Visitor<'_>) -> Result<(), Error>` unchanged!**
  - Why: the caller of `record.read(...)` already holds its own mutable result state (`found`, `equal`, `key`, etc.). Returning `Result<(), Error>` keeps `Records::with_reader` unchanged in signature and avoids `let _ = ...` boilerplate at every call site.
  - Document on `Record` that returning `Ok(ControlFlow::Break(()))` requests early stop for the current `read` call and that `read` must return `Ok(())` without emitting further events.

### 1.2 Update all `Record` implementations to honor `ControlFlow::Break(())`

1. **`crates/core/src/helpers/serde.rs`** (`impl<T: Serialize + ?Sized> Record for T`, `Variant<'_, T>`, `Reader`, `Compound`):
   - Add `Stop` variant to `enum AdapterError`:
     ```rust
     enum AdapterError {
         Message(String),
         Record(Error),
         Stop,
     }
     ```
     - In `Display` for `AdapterError`: `Self::Stop => formatter.write_str("visitor stopped")`.
     - In `From<AdapterError> for Error`: `AdapterError::Stop => unreachable!("stop is handled at the reader boundary")`.
   - Add a small helper function:
     ```rust
     fn send(emit: &mut Visitor<'_>, event: Event<'_>) -> AdapterResult {
         match emit(event) {
             Ok(ControlFlow::Continue(())) => Ok(()),
             Ok(ControlFlow::Break(())) => Err(AdapterError::Stop),
             Err(error) => Err(AdapterError::Record(error)),
         }
     }
     ```
   - In `<T as Record>::read` (line 50) and `<Variant<'_, T> as Record>::read` (line 64):
     ```rust
     match self.serialize(Reader {
         root: self,
         emit,
         variant_body: false, // or true for Variant
     }) {
         Ok(()) | Err(AdapterError::Stop) => Ok(()),
         Err(error) => Err(Error::from(error)),
     }
     ```
   - Replace every direct `(self.emit)(event)?` / `(self.emit)(event).map_err(AdapterError::Record)` across `Reader`, `Compound`, `sequence!`, `SerializeMap`, `SerializeStruct`, and `SerializeStructVariant` with `send(self.emit, event)`!
   - **CRITICAL — propagate `ControlFlow::Break(())` through `map_key` and `Mode::Decimal`:**
     - `map_key` (lines 285–296):
       ```rust
       fn map_key<T: Serialize + ?Sized>(
           key: &T,
           mut emit: impl FnMut(&str) -> Result<ControlFlow<()>, Error>,
       ) -> Result<ControlFlow<()>, Error> {
           let mut flow = ControlFlow::Continue(());
           key.read(&mut |value| match value {
               Event::Text(text) | Event::Number(text) => {
                   flow = emit(text)?;
                   Ok(ControlFlow::Break(()))
               }
               Event::Bool(boolean) => {
                   flow = emit(if boolean { "true" } else { "false" })?;
                   Ok(ControlFlow::Break(()))
               }
               _ => Err(Error::Reader(
                   "map key must be scalar text, boolean or number".into(),
               )),
           })?;
           Ok(flow)
       }
       ```
     - `SerializeMap::serialize_key` (line 300):
       ```rust
       map_key(k, |s| {
           self.pending = Some(s.to_owned());
           Ok(ControlFlow::Continue(()))
       })
       .map_err(AdapterError::Record)?;
       Ok(())
       ```
     - `SerializeMap::serialize_entry` (line 314):
       ```rust
       match map_key(k, |key| (self.emit)(Event::Field(key, &v))) {
           Ok(ControlFlow::Continue(())) => Ok(()),
           Ok(ControlFlow::Break(())) => Err(AdapterError::Stop),
           Err(error) => Err(AdapterError::Record(error)),
       }
       ```
     - `SerializeStruct::serialize_field` in `Mode::Decimal` (line 329):
       ```rust
       if self.mode == Mode::Decimal {
           let mut flow = ControlFlow::Continue(());
           v.read(&mut |event| match event {
               Event::Text(number) => {
                   flow = (self.emit)(Event::Number(number))?;
                   Ok(ControlFlow::Break(()))
               }
               _ => Err(Error::Reader("invalid decimal token".into())),
           })
           .map_err(AdapterError::Record)?;
           return match flow {
               ControlFlow::Continue(()) => Ok(()),
               ControlFlow::Break(()) => Err(AdapterError::Stop),
           };
       }
       ```
   - Verify: in `SerializeMap::end(self)`, when `serialize_entry` or `serialize_value` returns `Err(AdapterError::Stop)`, Serde aborts serialization immediately and does NOT call `end(self)`. (If `serialize_key` succeeded and then `serialize_value` returned `Stop`, `self.pending.take()` already consumed `pending` before calling `send`.)

2. **`crates/core/src/model/literal.rs`** (`impl Record for Literal<'_>`, lines 21–44):
   - Check `.is_break()` on `emit(Event::Array)?`, each `emit(Event::Element(item))?`, `emit(Event::Object)?`, and each `emit(Event::Field(key, value))?`, returning `Ok(())` immediately on `Break(())`.

3. **Test `Record` implementations** (update each to handle `ControlFlow::Break(())`):
   - `crates/core/src/model/model.test.rs:130` (`Events<'_>`)
   - `crates/core/src/model/record.test.rs:42, 46, 61, 112, 243` (`Line<'_>`, inline closures)
   - `crates/core/src/query/filter.test.rs:590, 600` (`Counted<'_>`, `Row<'_>`)
   - `crates/core/src/query/query.test.rs:483` (`reader` closure)
   - `crates/core/src/storage/build.test.rs:76` (`Once<'_>`)

### 1.3 Short-circuit every consumer in `crates/core` where early stop is sound

Update each consumer below and verify **exact preservation of error semantics**:

1. **`crates/core/src/model/record.rs` — `any_span` (lines 74–96):**
   - When `found` becomes `true`, return `Ok(ControlFlow::Break(()))`; otherwise `Ok(ControlFlow::Continue(()))`.
2. **`crates/core/src/model/record.rs` — `select` (lines 39–71):**
   - `(PathStep::Key(key), Event::Field(name, child)) if key == name`: call `select(child, rest, implicit_array, emit)?;` and return `Ok(ControlFlow::Break(()))` (object field names are unique per `Record` contract).
   - `(PathStep::Key(_), Event::Array)`: set `*implicit_array = true;` and return `Ok(ControlFlow::Break(()))`.
   - `(PathStep::Index(index), Event::Element(child))`: increment `position`; if `position == u64::from(*index) + 1`, call `select(child, rest, implicit_array, emit)?;` and return `Ok(ControlFlow::Break(()))`.
   - `(PathStep::Index(_) | PathStep::Each, Event::Object)`: return `Ok(ControlFlow::Break(()))` (an object has no array elements).
   - All other events: `Ok(ControlFlow::Continue(()))`.
3. **`crates/core/src/model/literal.rs` — `Literal::collect` (line 57) and `Literal::equals_at` (line 115):**
   - `Literal::collect`: always returns `Ok(ControlFlow::Continue(()))`.
   - `Literal::equals_at`: whenever `equal` is `false`, return `Ok(ControlFlow::Break(()))`!
   - **CRITICAL:** Do **NOT** break after the first scalar event when `equal == true` — keeping `Continue(())` ensures malformed readers that emit duplicate scalar events (e.g. `[Event::Null, Event::Null]`, tested in `model.test.rs`) are still caught and rejected!
4. **`crates/core/src/model/mod.rs` — `ScalarKey::from_value` (lines 34–51):**
   - On `Event::Array | Event::Object`: set `key = Some(Self::EmptyArray / Self::EmptyObject)` and return `Ok(ControlFlow::Continue(()))` (to see whether a first child exists).
   - On any scalar (`Null`, `Bool`, `Text`, `Number`) or first child (`Element`, `Field`): set `key = Some(...)` and return `Ok(ControlFlow::Break(()))`!
5. **`crates/core/src/query/sort.rs` — `rank` (line 85) and `text` (line 109):**
   - In `rank`: after setting `key = Some(...)`, return `Ok(ControlFlow::Break(()))`.
   - In `text`: after `emit(s)?`, return `Ok(ControlFlow::Break(()))`.
6. **`crates/core/src/query/predicate.rs` — `walk` (line 339) and `visit_leaf` (line 385):**
   - In `walk`:
     - `Event::Field(key, child)` matching `PathStep::Key(name) if name == key`: call `walk(child, rest, ...)?;` and return `Ok(ControlFlow::Break(()))`.
     - `Event::Element(child)` matching `PathStep::Index(i) if u64::from(*i) == count`: call `walk(child, rest, ...)?;`, increment `count`, and return `Ok(ControlFlow::Break(()))`.
     - `Event::Object` when `matches!(step, PathStep::Index(_) | PathStep::Each)`: return `Ok(ControlFlow::Break(()))`.
     - All other events: `Ok(ControlFlow::Continue(()))`.
   - In `visit_leaf`:
     - `Event::Object`: set `container = Some(Event::Object);` and return `Ok(ControlFlow::Break(()))`! (Stops immediately without visiting any object fields — e.g. `data != null` on a large object is now $O(1)$.)
     - `Event::Array` when `!flatten`: set `container = Some(Event::Array);` and return `Ok(ControlFlow::Break(()))`! (Stops immediately without visiting inner array elements.)
     - `scalar`: increment `state.count`, call `emit(row, Some(scalar), scope)?;`, and return `Ok(ControlFlow::Break(()))`.
     - `Event::Array` when `flatten`: set `container = Some(Event::Array); state.multi = true;` and return `Ok(ControlFlow::Continue(()))`.
     - `Event::Element(child)` when `flatten && matches!(container, Some(Event::Array))`: call `visit_leaf(child, scope + 1, false, state, emit)?;` and return `Ok(ControlFlow::Continue(()))`.
   - **CRITICAL:** Do **NOT** short-circuit across sibling elements of an array in `Predicate::matches` or `compare_paths` (so invalid numbers or ambiguity errors on later elements remain deterministic).
7. **`crates/core/src/storage/walk.rs` — `Walker::visit` (line 141):**
   - Before calling `row.read(...)`, compute whether any active prefix needs children when `self.text.is_none()`:
     ```rust
     let need_children = self.text.is_some()
         || active.clone().any(|i| {
             let prefix = &self.routes.nodes[self.routes.active[i]];
             !prefix.names.is_empty() || !prefix.slots.is_empty() || prefix.each.is_some()
         });
     ```
   - Inside `row.read`:
     - On `Event::Field(_, child) | Event::Element(child)`: after setting `container = Some(NonEmptyObject / NonEmptyArray)`, if `!need_children`, immediately return `Ok(ControlFlow::Break(()))`! (When indexing a whole-container field like `places` or `data` with `auto_fts: false`, stops at the very first child instead of walking all elements/fields.)
     - On `Event::Object` when `!need_children`: if no active node has `target.is_some()`, return `Ok(ControlFlow::Break(()))`; otherwise `Continue(())` (to see if there's a first field to distinguish `EmptyObject` vs `NonEmptyObject`).
     - On `Event::Array` when `!need_children`: after recording `through_key` implicit arrays, if no active node has `target.is_some()`, return `Ok(ControlFlow::Break(()))`; otherwise `Continue(())`.
     - On `scalar`: return `Ok(ControlFlow::Break(()))`.

### 1.4 Regression tests for Part 1

Add tests (in `crates/core/src/model/record.test.rs`, `crates/core/src/query/filter.test.rs`, and `crates/core/src/storage/build.test.rs`) using counting `Record` / `Serialize` wrappers proving:
1. `any_span` (FTS `Needle::matches`) stops immediately after the first matching span and does **not** visit later fields/elements.
2. `Path::visit` (`PathStep::Key` and `PathStep::Index(0)`) stops immediately after matching the target field / index 0 without visiting later fields or elements `1..N`.
3. `Literal::equals` stops immediately on the first mismatched element/field (and still rejects duplicate scalar events `[Event::Null, Event::Null]`).
4. `ScalarKey::from_value` stops after the first `Element` / `Field` of a large array/object.
5. `Predicate::matches` on `data != null` visits 0 fields of `data` (stops on `Event::Object`), and `items[0] = 1` visits only element 0.
6. `Serde` `SerializeMap` (`BTreeMap`) and `SerializeSeq` (`Vec`) stop iterating immediately when the visitor returns `ControlFlow::Break(())`.
7. `SegmentBuilder` with `fields: [places]` and `auto_fts: false` visits only element 0 of a 100-element `places` array.

---

## Part 2: `FieldIndex` Range Queries Respecting `input` Slot Bounds

**Files:**
- `crates/core/src/storage/field.rs` (lines 168–187, 239–255)
- `crates/core/src/query/file_filter.rs` (lines 185–226)
- `crates/core/src/query/postings.test.rs` (new parity & bounded-probe tests)

### The inefficiency
1. `FieldIndex::prepare` (`storage/field.rs:169`) ignores `_input`, so a range query such as `author = "Goethe" && year >= 1700` unions every matching `year` key's full posting across the entire 4,096-record segment into a dense bitmap even when `author = "Goethe"` already narrowed the segment to 3 slots.
2. `file_filter::segment_evidence` (`query/file_filter.rs:196`) only passes `conjunction_input(&terms[prefix..])` to `BoundTerm::Fts(_)`, not to range `BoundTerm::Predicate` terms.

### Required changes
1. In `crates/core/src/storage/field.rs`:
   - Pass `input` from `FieldIndex::prepare`'s lookup closure to `field_probe(store.as_ref(), comparison, key, input)`.
   - Implement input-aware `field_probe`:
     ```rust
     fn field_probe<'index>(
         store: &'index dyn Store<ScalarKey>,
         comparison: Comparison,
         key: &ScalarKey,
         input: Option<&Slots>,
     ) -> Result<Cow<'index, Slots>, Error> {
         if comparison == Comparison::Eq {
             return Ok(store
                 .get(key)?
                 .unwrap_or_else(|| Cow::Owned(Slots::default())));
         }
         if input.is_some_and(Slots::is_empty) {
             return Ok(Cow::Owned(Slots::default()));
         }
         let mut slots = Slots::default();
         match input {
             Some(Slots::One(target)) => {
                 for entry in store.range(range_bounds(key, comparison))? {
                     if entry?.slots.contains(*target) {
                         return Ok(Cow::Owned(Slots::One(*target)));
                     }
                 }
             }
             Some(input @ Slots::Sparse(_)) => {
                 let target_count = input.len();
                 for entry in store.range(range_bounds(key, comparison))? {
                     let matched = input.intersected_with(&entry?.slots);
                     if !matched.is_empty() {
                         slots.union(&matched);
                         // `slots` is a subset of `input`, so matching every input slot
                         // finishes the range scan even for multivalued `[*]` fields.
                         if slots.len() == target_count {
                             break;
                         }
                     }
                 }
             }
             Some(input @ Slots::Dense { .. }) => {
                 for entry in store.range(range_bounds(key, comparison))? {
                     slots.union(&entry?.slots);
                 }
                 slots.intersect(input);
             }
             None => {
                 for entry in store.range(range_bounds(key, comparison))? {
                     slots.union(&entry?.slots);
                 }
             }
         }
         Ok(Cow::Owned(slots))
     }
     ```
   - Verify `execute_with_diagnostics` unaffected: `execute.rs:167` already passes `input = None` when `work.is_some()`, so `TermWork::index_hits` continues to report the unrestricted per-segment posting count.
2. In `crates/core/src/query/file_filter.rs` (`segment_evidence`, lines 196–200):
   - Extend `input` forwarding to range predicates as well as FTS:
     ```rust
     let accepts_input = matches!(term.predicate, BoundTerm::Fts(_))
         || matches!(
             term.predicate,
             BoundTerm::Predicate(predicate) if predicate.comparison.is_range()
         );
     let input = if positive_conjunction && accepts_input {
         conjunction_input(&terms[prefix..])
     } else {
         None
     };
     ```
   - Double-check soundness:
     - When `positive_conjunction` is `true`, every prior indexed leaf (`Exact` or `Candidates`) is a necessary condition for the conjunction.
     - Restricting a range leaf `R` to `R ∩ C` keeps `All` bounds exact: `(L_0 ∩ (R ∩ C), H_0 ∩ (R ∩ C)) == (L_0 ∩ R, H_0 ∩ R)` because `L_0 ⊆ H_0 ⊆ C`.
     - If `input` is `Some(empty)`, line 201 breaks immediately without invoking `field_probe`.
     - Setting `prefix = terms.len()` when `input.is_some()` remains valid because the returned `slots` already incorporate `&terms[prefix..]`.

### Regression tests for Part 2
- In `crates/core/src/query/postings.test.rs` (and `crates/core/src/storage/field.test.rs`):
  - Parity test comparing indexed conjunctions (`eq && range`, `range && eq`, `fts && range`, `range && fts`, including multivalued `PathStep::Each` range + `eq`) against scans across `One`, `Sparse`, `Dense`, and `Empty` intermediate slot sets, in both `Collection` and `FileCollection`.
  - Unit test using a counting `Store<ScalarKey>` wrapper verifying that `field_probe` with `Some(Slots::One(s))` or `Some(Slots::Sparse(...))` stops advancing the range cursor immediately once every slot in `input` is matched (instead of draining all remaining keys in the range).

---

## Part 3: Targeted Safety Hardenings & Invariant Assertions

### 3.1 Abort and drain sibling tasks on error in `ingestion/files/build.rs`

**File:** `crates/core/src/ingestion/files/build.rs` (lines 26–30)

Currently `build::run` returns via `?` on the first worker/discovery error, dropping `tasks` (`JoinSet`) without awaiting aborted siblings (unlike `workers::run` in `ingestion/files/workers.rs:55-58`).

**Exact change:**
```rust
while let Some(result) = tasks.join_next().await {
    let outcome = result
        .map_err(|error| Error::Storage(error.to_string()))
        .and_then(|inner| inner);
    if let Err(error) = outcome {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        return Err(error);
    }
}
```

### 3.2 Report `Error::StaleSource` on `UnexpectedEof` in `Reader::fill`

**File:** `crates/core/src/ingestion/files/read.rs` (lines 342–354)

Currently `Reader::fill` calls `file.read_exact(&mut self.buffer[start..])?;` on a cached open handle. If the file was truncated in-place between two scan windows of the same query, it returns a raw `Error::Storage("failed to fill whole buffer")` and leaves `self.buffer` extended with zero bytes.

**Exact change:**
```rust
if let Err(error) = file.read_exact(&mut self.buffer[start..]) {
    self.buffer.truncate(start);
    if error.kind() == std::io::ErrorKind::UnexpectedEof {
        verify_version(file, &source.path, source.version.get())?;
    }
    return Err(error.into());
}
```
- Zero extra syscalls on the happy path.
- Add a regression test in `crates/core/src/ingestion/files/files.test.rs` that opens a multi-record file across two scan windows (using `scan_gate` or > `BATCH` records) and truncates it before the second window, asserting `Error::StaleSource`.

### 3.3 Bound allocations and shrink oversized buffers in `FailedFile::matches`

**File:** `crates/core/src/ingestion/files/failure.rs` (lines 66–109)

Currently `FailedFile::matches` calls `file.read_to_end(bytes)?` (unbounded growth, can panic on OOM, can read past the verified length if the file grew) and retains peak `bytes` / `scratch` capacity across the rest of `search`.

**Exact change:**
1. In `FailedFile::matches`:
   - Capture `let len = read::verify_version(&file, &self.path, self.version.as_ref())?;`.
   - Convert `let len = usize::try_from(len).map_err(|_| Error::Storage("file exceeds address space".into()))?;`.
   - Use `bytes.clear(); bytes.try_reserve(len).map_err(|e| Error::Storage(e.to_string()))?; bytes.resize(len, 0);`.
   - Call `file.read_exact(bytes)` with the same `UnexpectedEof → verify_version` staleness check as `Reader::fill`.
   - After scanning the file (both on match and non-match, e.g., before returning or in `failure::search` after each `file.matches(...)` call), release oversized retained buffers:
     ```rust
     if bytes.capacity() > read::WINDOW as usize {
         *bytes = Vec::new();
     }
     if scratch.capacity() > read::WINDOW as usize {
         *scratch = String::new();
     }
     ```
2. Add a regression test in `crates/core/src/ingestion/files/files.test.rs` verifying `search_failed` handles a failed file larger than `WINDOW` (e.g. `WINDOW + 1024` bytes) and detects truncation as `Error::StaleSource`.

### 3.4 High-value compile-time and invariant assertions

Add these concise, zero-cost safety checks:

1. **`crates/core/src/segmentation.rs`:**
   - Compile-time assert:
     ```rust
     const _: () = {
         assert!(RECORDS_PER_SEGMENT > 0);
         assert!(RECORDS_PER_SEGMENT % 64 == 0);
     };
     ```
   - In `segmentation::append`:
     - `assert!(count > 0);`
     - Verify `base.checked_add(count as usize).ok_or_else(|| Error::Storage("record count exceeds address space".into()))?;`.
2. **`crates/core/src/model/record.rs` & `crates/core/src/query/mod.rs`:**
   - `const _: () = { assert!(DEPTH_MAX > 0); };` and `const _: () = { assert!(FILTER_DEPTH_MAX > 0); };`.
3. **`crates/core/src/model/number.rs` (`NumberKey::cmp`, line 101):**
   - Add `debug_assert!(!(self.negative && self.coefficient.is_empty()));` and `debug_assert!(!(other.negative && other.coefficient.is_empty()));`.
4. **`crates/core/src/storage/packed.rs` (`Packed::push`, lines 22–36):**
   - Add `debug_assert!(!blocks.is_empty());`, `debug_assert!(blocks.iter().all(|b| b.first_slot.is_multiple_of(64)));`, and `debug_assert!(blocks.windows(2).all(|w| w[0].first_slot < w[1].first_slot));`.
5. **`crates/core/src/model/model.test.rs`:**
   - Add an explicit unit test asserting `ScalarKey` total variant ordering relied upon by `storage/field.rs::range_bounds` and `query/file_filter.rs:293`:
     `Null < Bool(false) < Bool(true) < Number(-1) < Number(0) < Number(1) < String("") < String("a") < EmptyArray < NonEmptyArray < EmptyObject < NonEmptyObject`.
     *(Note: `ScalarKey::cmp` is not `const fn`, so enforce this in a unit test rather than a `const` block.)*

---

## Validation and Benchmark Requirements

Per `docs/ai/README.md` section 7:

1. **Formatting & Lints:**
   - `cargo fmt --check`
   - `cargo clippy --workspace --all-targets -- -D warnings`
   - `cargo clippy --workspace --all-targets --all-features -- -D warnings`
   - `cargo clippy -p obj-core --all-targets -- -D warnings` (without `file-ingestion`)
2. **Full Test Suite:**
   - `cargo test --workspace`
   - `cargo test --workspace --all-features`
   - `cargo test -p obj-core --lib`
   - Verify all new regression tests for Parts 1, 2, and 3 pass.
3. **Benchmarks (compare against base `main` `78a6391b68` on identical schemas):**
   - Build release binaries:
     - `cargo build --locked --release --features file-ingestion --example bench_file_ingestion --example bench_slot_intersections`
     - `cargo build --locked --release -p obj-loader-json --example bench_musenalm_json`
   - Run 1 warm-up + 3 alternating measured invocations comparing `main` (`78a6391b68`) vs `integration/core-review-fixes-ii` on:
     - `bench_slot_intersections`
     - `bench_file_ingestion`
     - `bench_musenalm_json` (note any improvement on `Q150`, `places[0]`/`contributors[0]` queries, `data != null` (`Q107`/`Q147`), and FTS candidate verification; verify 150/150 identical match/emitted/candidate counts!)
4. **Completion:**
   - Move this task document to `docs/ai/done/core-review-fixes-II.md`, append `## Implementation report`, commit, and push on `integration/core-review-fixes-ii`.

## Implementation report

Completed 2026-11-30 on `integration/core-review-fixes-ii`, based on
`78a6391b68`. Integration implementation commit `d3ca8cf99a`.

### Implementation

- Custom record readers and `Records::with_reader` callbacks now receive a visitor returning
  `Result<ControlFlow<()>, Error>`. A break ends that shallow read successfully.
  `Record::read` still returns `Result<(), Error>`. The Serde adapter propagates stop signals
  through map entries, sequences, enum bodies and arbitrary-precision decimals. Genuine visitor
  and serializer errors propagate to the caller.
- Unique keys, fixed array slots, successful full-text matches, sort keys, shape-only indexes
  and literal mismatches stop as soon as the answer is known. A scalar equality match continues
  far enough to reject duplicate scalar events. Multivalued predicates continue across siblings
  so a match in an earlier element cannot hide a later numeric or ambiguity error.
- Range probes accept the previous conjunction's input slots. Singleton and sparse inputs
  finish when all requested slots match. Dense inputs intersect the accumulated postings.
  File-backed conjunctions forward bounds to range predicates. Diagnostic counts continue
  to measure the unrestricted posting.
- File builds abort and drain sibling tasks on an error. A short buffered read restores the
  previous buffer length and rechecks the open file's version on unexpected EOF.
  Failed-file search uses a fallible reservation bounded by the verified file length and
  releases oversized byte and text buffers after a search.
- Added segment-size, depth, decimal-zero, packed-block, and ordinal bounds checks, plus an
  explicit test for the total ordering of scalar and container keys.

| Subtask | Branch and commit | Integration |
| --- | --- | --- |
| Record and Serde visitors | `task/core-review-fixes-ii/visitor`, `16e64209a7` | `d3ca8cf99a`, including query and storage consumers |
| Range probes | `task/core-review-fixes-ii/ranges`, `df16ae5dc0` | `f6fe9aa14c` |
| Safety and invariants | `task/core-review-fixes-ii/safety`, `d255d879dd` | `87af1404e6` |

### Validation

- Passed `cargo fmt --check`.
- Passed `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo clippy --workspace --all-targets --all-features -- -D warnings` and
  `cargo clippy -p obj-core --all-targets -- -D warnings`.
- `cargo test --workspace` and `cargo test --workspace --all-features` each passed
  138 core tests, 6 loader tests and 5 doctests. `cargo test -p obj-core --lib` passed
  106 tests with file ingestion disabled.
- Counter tests verify event counts for field/slot selection, FTS, container equality,
  shape classification, Serde maps/sequences, and shape-only indexing of a 100-element array.
  Range tests count cursor advances and compare 40 conjunction cases across resident indexed
  execution, file execution and a sequential scan. File regressions cover truncation between
  two windows on a cached descriptor and searching a failed file larger than the read window.

### Release benchmark comparison

Compared the task base and integration implementation on the same workstation, using Rust
1.100.0, Fedora 44 and an Intel Core i9-13900K. Built both revisions in the integration
worktree with the same Cargo lockfile, using these commands:

```sh
cargo build --locked --release --features file-ingestion --example bench_file_ingestion --example bench_slot_intersections
cargo build --locked --release -p obj-loader-json --example bench_musenalm_json
```

Saved the executables for each revision and ran each benchmark without arguments. Each
revision received one warm-up, followed by three measured invocations in alternating order.
The Musenalm runs used the same seven schemas, indexes, and 148,486 records. Across all six
measured invocations, all 150 queries produced identical match, emitted and candidate counts.
Every page-size check passed. As on the base, 148/150 matched the historical count manifest.
Q020 returned 165 against 163 expected and Q027 returned 2,114 against 215 expected.

The tables give medians. Musenalm and its individual queries use milliseconds. Slot probes
and file-ingestion timings use microseconds. The slot benchmark uses 32,768 indexed rows.
The file benchmark uses 4,096 records of 64 bytes in packed and separate-file layouts, with
one and four workers.

| Benchmark or query | Base | Integration | Change |
| --- | ---: | ---: | ---: |
| query pass (ms) | 1979.382 | 1993.813 | +0.7% |
| total (ms) | 2341.638 | 2374.869 | +1.4% |
| Q005 | 3.812 | 4.353 | +14.2% |
| Q107 | 7.036 | 7.194 | +2.2% |
| Q114 | 5.470 | 5.303 | -3.1% |
| Q116 | 97.222 | 97.953 | +0.8% |
| Q147 | 0.680 | 0.657 | -3.5% |
| Q150 | 1.543 | 1.125 | -27.1% |
| slot sparse/sparse | 0.842 | 0.809 | -4.0% |
| slot sparse/dense | 0.761 | 0.721 | -5.2% |
| slot dense/sparse | 0.889 | 0.803 | -9.7% |
| slot dense/dense | 1.368 | 1.267 | -7.4% |
| slot sparse then dense text | 3.603 | 3.972 | +10.2% |
| slot sparse then selective text | 2.752 | 2.649 | -3.7% |
| slot dense text then sparse | 1636.753 | 2456.851 | +50.1% |
| slot dense then selective text | 98.017 | 131.203 | +33.9% |
| slot field OR and subtraction | 2.104 | 1.872 | -11.0% |
| packed 1w build | 2908.000 | 2180.000 | -25.0% |
| packed 1w scan Locator | 883.000 | 883.000 | +0.0% |
| packed 1w scan Bytes | 1148.000 | 1491.000 | +29.9% |
| packed 1w all Bytes | 310.000 | 363.000 | +17.1% |
| packed 4w build | 2273.000 | 1643.000 | -27.7% |
| packed 4w scan Locator | 343.000 | 382.000 | +11.4% |
| packed 4w scan Bytes | 553.000 | 567.000 | +2.5% |
| packed 4w all Bytes | 425.000 | 445.000 | +4.7% |
| separate 1w build | 11304.000 | 10468.000 | -7.4% |
| separate 1w scan Locator | 5571.000 | 5522.000 | -0.9% |
| separate 1w scan Bytes | 5788.000 | 5678.000 | -1.9% |
| separate 1w all Bytes | 5100.000 | 5010.000 | -1.8% |
| separate 4w build | 5161.000 | 4435.000 | -14.1% |
| separate 4w scan Locator | 2892.000 | 2306.000 | -20.3% |
| separate 4w scan Bytes | 2927.000 | 2507.000 | -14.3% |
| separate 4w all Bytes | 4885.000 | 4936.000 | +1.0% |

Q150 improved by 27.1%. The two fixed-index queries had mixed results (Q114 down
3.1% and Q116 up 0.8%), as did the non-null checks (Q107 up 2.2% and Q147 down 3.5%).
FTS verification in Q005 took 0.541 ms longer. The full query pass took 14.431 ms longer.

Repeated the slot and file probes with CPU affinity set to 0,2,4,6,8,10,12,14. Each
binary received one warm-up and five further measurements in alternating order.
The median dense-text-then-sparse probe rose from 1,649.73 to 2,552.66 µs (+54.7%),
and dense-then-selective-text rose from 101.29 to 135.84 µs (+34.1%). Both exercise
FTS candidate verification on Serde records. These two regressions reproduced with
fixed affinity, even though early stopping reduces event counts in the regression tests.
The timings do not isolate the cost of individual callbacks. The packed single-worker
byte scan also remained slower (925 to 1,049 µs, +13.4%). Separate-file query medians
were within 3% of base with fixed affinity.

Removed the three clean, merged subtask worktrees. The integration worktree is available
for review.
