# Repair `core-review-fixes-i` ambiguity bypass and benchmark schema drift

Fix two issues found during review of `integration/core-review-fixes-i` (`5769de27fa`):

1. A special-case bypass (`nested_array_pair` / `single_pair`) in `Predicate::compare_paths` that pokes a hole in the multivalued-field ambiguity check.
2. Benchmark schema drift in `bench_musenalm_json/main.rs` (`add_empty_array_index`), which added two new whole-field indexes not present in `main` (`d78a0e21ef`) and made the Musenalm benchmark comparison apples-to-oranges.

## Workflow and branch rules

- Follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`. Never write to `docs/human/`.
- **Reuse the existing integration branch and worktree:** `integration/core-review-fixes-i` at `/home/simon/source/obj-integration-core-review-fixes-i` (currently at `5769de27fa`). Do **not** create a second `integration/` branch.
- Do not modify `docs/ai/done/core-review-fixes-I.md`. When complete, move this repair task document to `docs/ai/done/core-review-fixes-i-repair.md` with its own `## Implementation report`, commit, and push on `integration/core-review-fixes-i`.
- Never commit or push to `main`.

---

## 1. Remove `nested_array_pair` / `single_pair` bypass in `Predicate::compare_paths`

**Locations:**
- `crates/core/src/query/predicate.rs` (lines 186–242)
- `crates/core/src/query/filter.test.rs` (lines 529–549)

### The bug
`Predicate::compare_paths` currently allows `left_scope > 0 && right_scope > 0` when `nested_array_pair` is set on `(Event::Array, Event::Array)` and `left_selection.count == 1 && right_selection.count == 1`:

1. **Silently accepts unrelated implicit arrays:** For `{"a": [{"x": [[1]]}], "b": [{"y": [[1]]}]}` with `a.x = b.y`, `left_scope == 2`, `right_scope == 2`, `left_selection.count == 1`, and `right_selection.count == 1`, so `single_pair` evaluates to `true` and bypasses `Err(ambiguous())` across two unrelated arrays `a` and `b`.
2. **Inconsistent element-type behavior:** `{"a": [1], "b": [1]}` and `{"a": [{"x": 1}], "b": [{"x": 1}]}` both return `Err(ambiguous())` on `a = b`, whereas `{"a": [[1]], "b": [[1]]}` returns `Ok(true)` purely because the element happens to be an array.

### Required fix
1. In `crates/core/src/query/predicate.rs` (`Predicate::compare_paths`, lines 186–242):
   - Remove `nested_array_pair` and `single_pair`.
   - Restore the uniform ambiguity checks:
     ```rust
     if left_scope > 0 && right_scope > 0
         || paired && (left_scope > 0 || right_scope > 0)
     {
         return Err(ambiguous());
     }
     ```
     and after both selections complete:
     ```rust
     if left_selection.multi && right_selection.multi
         || paired && (left_selection.multi || right_selection.multi)
     {
         return Err(ambiguous());
     }
     ```
2. In `crates/core/src/query/filter.test.rs` (`field_equality_and_inequality_compare_containers_symmetrically`, lines 529–549):
   - Keep rows `0..5` (object-to-object, object-to-null, object-to-scalar) tested with `a = b`, `b = a`, `a != b`, `b != a`.
   - Test nested array structural comparison using unambiguous explicit single-element selection (`a[0] = b[0]`, `b[0] = a[0]`, `a[0] != b[0]`, `b[0] != a[0]`) on `{"a": [[1, 2]], "b": [[1.0, 2e0]]}` and `{"a": [[1, 2]], "b": [[2, 1]]}` (and/or `{"a": {"v": [1, 2]}}` vs fixed index `a[0]` — note `a[0]` selects `[1, 2]` with `scope == 0`, then `visit_leaf` flattens `[1, 2]` unless it is nested inside `[...]`! Verify: for `{"a": [[1, 2]], "b": [[1.0, 2e0]]}`, `a[0]` yields `[1, 2]` which `visit_leaf` flattens to `1, 2` — wait: check `a[0][0]` vs `a[0]`!).
   - **Check carefully before writing the test!**
     Trace `{"a": [[1, 2]], "b": [[1.0, 2e0]]}` with `a[0] = b[0]`:
     - `a[0]` selects `[1, 2]`, and because `compare_paths` calls `select(row, left, true, ...)` (`flatten = true`), `visit_leaf` flattens `[1, 2]` into `1` and `2` (`scope = 1, multi = true`) — so `a[0] = b[0]` on `[[1, 2]]` is ALSO `multi && multi`!
     - Trace `{"a": [[[1, 2]]], "b": [[[1.0, 2e0]]]}`? Still flattens the outer `[...]`.
     - Trace `{"a": [[1, 2]], "b": [1, 2]}`? Still `multi && multi`.
     - Trace `{"a": {"x": [1, 2]}, "b": {"x": [1.0, 2e0]}}` with `a = b`: `a` and `b` are `Object`s (NOT flattened!), so `Literal::from_record(b)?.equals(a)?` compares the inner `[1, 2]` and `[1.0, 2e0]` arrays structurally!
     - Trace `{"a": [[1, 2]], "b": [[1.0, 2e0]]}` with `a = b` and `{"a": [{"x": [[1]]}], "b": [{"y": [[1]]}]}` with `a.x = b.y`: BOTH must return `Err(ExecuteError::Query(Error::InvalidPredicate(_)))` (ambiguous)!
     - Trace `{"a": [[1, 2]], "b": {"x": 1}}` with `a = b` (one side multivalued `[array]`, other side single-valued `object`!): `left_scope == 1`, `right_scope == 0` → unambiguous, compares `[1, 2]` against `{"x": 1}` → `false` for both `=` and `!=`!
     - Trace `{"a": [[1, 2]], "b": null}` with `a != b` and `b != a`: `left_scope == 1`, `right_scope == 0` → unambiguous, compares `[1, 2]` against `null` → `true` for both `a != b` and `b != a`!
     - Trace `{"items": [{"a": [1, 2], "b": [1.0, 2e0]}]}`? With `paired = true`, both `a` and `b` are arrays (`multi = true`), so `items[*].a = items[*].b` is ambiguous (`paired && (left.multi || right.multi)`).
     - Therefore in `filter.test.rs`:
       - Test structural object-with-nested-arrays equality/inequality (`{"a": {"n": [1, 2]}, "b": {"n": [1.0, 2e0]}}`, `{"a": {"n": [1, 2]}, "b": {"n": [2, 1]}}`),
       - Test array-element-vs-null (`{"a": [[1, 2]], "b": null}` with `a != b` and `b != a`) and array-element-vs-object (`{"a": [[1, 2]], "b": {"x": 1}}` with `a = b` and `a != b`),
       - Assert that `{"a": [[1, 2]], "b": [[1.0, 2e0]]}` on `a = b` AND `{"a": [{"x": [[1]]}], "b": [{"y": [[1]]}]}` on `a.x = b.y` both return `Err(ExecuteError::Query(Error::InvalidPredicate(_)))`!

---

## 2. Revert `add_empty_array_index` from `bench_musenalm_json` and re-benchmark apples-to-apples

**Location:** `crates/loader-json/examples/bench_musenalm_json/main.rs`

### The issue
`bench_musenalm_json/main.rs` added `add_empty_array_index()` (lines 401–413, called at lines 423–426) and `assert_eq!(sample["scan_candidates"].as_u64(), Some(0), ...)` for `Q113`/`Q117` (lines 483–486). Those two whole-field indexes (`entries.places`, `contents.contributors`) are not in `fixture::schemas()` on `main` (`d78a0e21ef`), so the benchmark compared two different index configurations.

*(Exact empty-array `FieldIndex` lookup on array-valued fields is already covered by unit tests in `crates/core/src/query/postings.test.rs`.)*

### Required fix
1. In `crates/loader-json/examples/bench_musenalm_json/main.rs`:
   - Delete `add_empty_array_index` and its call loop in `main()`.
   - Remove the `if matches!(case.id.as_str(), "Q113" | "Q117") { assert_eq!(sample["scan_candidates"]...); }` check from `validate_sample`.
   - Keep the migration of Q113/Q117 from retired `Term::Compare` to `Term::Predicate` (`empty_array_predicate`), and keep the helper cleanups (`benchmark_options`, `benchmark_cases`, `validate_sample`).
2. Re-run the apples-to-apples Musenalm benchmark comparing `main` (`d78a0e21ef`) vs the repaired `integration/core-review-fixes-i` using identical schemas (1 warm-up + 3 measured invocations in release mode, alternating revisions if noisy) and record the clean comparison in the implementation report.

---

## Validation and Completion

1. `cargo fmt --check`
2. `cargo clippy --workspace --all-targets -- -D warnings`
3. `cargo clippy --workspace --all-targets --all-features -- -D warnings`
4. `cargo test --workspace`
5. `cargo test --workspace --all-features`
6. `cargo test -p obj-core --lib`
7. Apples-to-apples release benchmark of `bench_musenalm_json` against `main` (`d78a0e21ef`) with identical schemas.
8. Move this task document to `docs/ai/done/core-review-fixes-i-repair.md`, append `## Implementation report`, commit, and push on `integration/core-review-fixes-i`.

## Implementation report

Completed 2026-11-30 on `integration/core-review-fixes-i`, starting at `5769de27fa`.
Implementation commit `c5a72684df` contains both repairs. The integration worktree remains
at `/home/simon/source/obj-integration-core-review-fixes-i` for review.

### Field comparisons

Removed the nested-array exception from both scope checks. Independent multivalued fields now
produce `Error::InvalidPredicate` even when each emits a single inner array or no values.
The regression test reproduced the original failure before the fix, returning one emitted hit.
It now checks equality and inequality in both operand orders for terminal arrays, unrelated
implicit array paths and empty arrays. Separate cases exercise structural comparison of
objects containing arrays, decimal normalization, array order, and array-to-null/object
comparisons where only one side is multivalued.

### Benchmark repair and measurements

Restored direct use of `fixture::schemas()` and removed the special zero-scan assertion.
Q113 and Q117 still use the migrated predicate. The existing exact-postings test exercises
explicitly configured whole-field indexes.

Compared main `d78a0e21ef` with repaired `c5a72684df` on Fedora 44, Linux
7.3.3-200.fc44.x86_64, Intel Core i9-13900K and Rust 1.100.0. Built each executable with
`cargo build --locked --release -p obj-loader-json --example bench_musenalm_json` from the
same source directory so both embedded the same fixture path. Both used the same seven schema
files and 148,486 fixture records. Each executable received one warm-up, then three timed
runs with no arguments. The first revision in each measured pair alternated.

| Measurement | Main | Repaired |
| --- | ---: | ---: |
| Query pass, runs 1–3 (ms) | 1963.97, 1983.80, 1977.81 | 1972.87, 1993.59, 2013.97 |
| Median query pass (ms) | 1977.81 | 1993.59 |
| Median end-to-end (ms) | 2311.60 | 2337.66 |
| Q113 median (ms) | 5.25 | 5.23 |
| Q117 median (ms) | 97.14 | 94.97 |

The median query pass was 0.8% slower on the repaired branch in this sample. All 150 queries
had identical total matches, emitted counts and candidate counts across all six measured runs.
Q113 scanned 4,928 candidates for 951 matches. Q117 scanned 133,948 for 63,520 matches.
The earlier zero-scan measurements used two additional indexes and do not describe the shipped
fixture configuration. All page-size checks passed. Both revisions reproduced the existing
count-manifest differences for Q020 (165 versus 163) and Q027 (2,114 versus 215).

### Validation

- `cargo fmt --check` passed.
- `cargo clippy --workspace --all-targets -- -D warnings` passed.
- `cargo clippy --workspace --all-targets --all-features -- -D warnings` passed.
- `cargo test --workspace` and `cargo test --workspace --all-features` each passed 123 core
  tests, 6 loader tests and 5 doctests.
- `cargo test -p obj-core --lib` passed 94 tests with file ingestion disabled.
