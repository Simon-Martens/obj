# Task Specification: Schema Validation Temporal Range Bounds (`date`, `time`, `datetime`)

- **Task ID**: `schema-validation-temporal-bounds`
- **Status**: Ready for implementation (follow-up task sharing the same integration branch & worktree as `schema-validation-extensions`)
- **Branch / Worktree**: Per `docs/ai/README.md` §2, reuse the `integration/schema-validation-extensions` branch and `../obj-integration-schema-validation-extensions` worktree (building on top of `schema-validation-extensions` or directly on `main` `2a59d24a09` if started in either order; both tasks touch `crates/core/src/schema/` cleanly and compose without conflict).
- **Goal**: Add exact inclusive and exclusive range bounds (`min`, `max`, `exclusive_min`, `exclusive_max`) for `date`, `time`, and `datetime` schema fields — matching `NumberConstraint` ergonomically and running with zero record file opens on indexed fields (including an O(1) segment-endpoint fast path for typed temporal indexes).
- **Explicit Non-Goals (Out of Scope)**:
  - Relative/dynamic temporal macros (`@now`, `@todayStart`, etc.) in schema bounds (deferred; static ISO/RFC 3339 literals keep compiled schemas deterministic and clock-independent).
  - Changes to `Cargo.toml`, `Cargo.lock`, on-disk index format versions, or `docs/human/`.

---

## 1. Repository Rules & Hard Constraints

Before starting, read `docs/ai/README.md`, `docs/ai/goals/`, `docs/human/TIGER_STYLE.md`, `docs/human/coding_style.md`, and `docs/human/reimplement.md`.

1. **Zero new dependencies** (`Cargo.toml` / `Cargo.lock` untouched).
2. **Feature independence**: `cargo test -p obj-core --no-default-features` MUST pass with all temporal bound functionality and tests enabled.
3. **TigerStyle discipline**:
   - Hard maximum of **70 lines per function** across all newly added and modified production functions.
   - Zero `unsafe` code.
   - Standalone `*.test.rs` files only (no inline `mod tests`).
4. **Indexed vs. Scan Parity Invariant (STRICT)**:
   - For every valid schema, `SchemaOptions`, and dataset (both typed `Event::Date`/`Time`/`Datetime` and untyped `Event::Text` under `strict_scalar_tags: false`), indexed validation MUST produce the **exact same** `ValidationResult` (same `valid`, `violations`, `path`, `ViolationKind`, `actual_value`, `truncated`) and **exact same** `SchemaSummary` (`checked`, `valid`, `invalid`, per-rule `violating_records`) as unindexed scan validation.

---

## 2. Public API & Wire Format Specification (`crates/core/src/schema/mod.rs`)

### 2.1 New `TemporalConstraint` Struct

Add to `crates/core/src/schema/mod.rs` right after `NumberConstraint` (re-export from `crates/core/src/lib.rs`):

```rust
/// Optional inclusive and exclusive range bounds for `Date`, `Time`, and `Datetime` fields.
///
/// Bound strings are parsed on [`Schema::compile`] using [`crate::DateKey::parse`],
/// [`crate::TimeKey::parse`], or [`crate::DatetimeKey::parse`] matching the node's temporal type.
/// `Datetime` bounds with non-UTC offsets (e.g. `+02:00`) are normalized to exact UTC instants.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TemporalConstraint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusive_min: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusive_max: Option<String>,
}
```

### 2.2 Extend `FieldSchema` and `ViolationKind`

1. Add to `FieldSchema` (and `impl Default for FieldSchema`):
   ```rust
   /// Temporal range bounds (valid only when `kind` is `Date`, `Time`, or `Datetime`, or a
   /// `OneOf` containing exactly one of those temporal kinds).
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub temporal: Option<TemporalConstraint>,
   ```
2. Add to `ViolationKind`:
   ```rust
   TemporalOutOfRange {
       constraint: String,
   },
   ```
   - `constraint` MUST be formatted identically to `NumberOutOfRange`: `format!("{bound:?} {value}")`, where `value` uses `Display` on `DateKey` (`YYYY-MM-DD`), `TimeKey` (`HH:MM:SS[.fff]`), or `DatetimeKey` (`YYYY-MM-DDTHH:MM:SS[.fff]Z`), e.g. `"Min 2024-01-01"`, `"ExclusiveMax 2025-01-01T00:00:00Z"`, `"Max 17:30:00"`.

### 2.3 Example Schema JSON (Must Compile and Round-Trip)

```json
{
  "type": "object",
  "fields": {
    "published_on": {
      "type": "date",
      "required": true,
      "temporal": { "min": "1800-01-01", "max": "2026-12-31" }
    },
    "opens_at": {
      "type": "time",
      "temporal": { "min": "08:00:00", "exclusive_max": "18:00:00" }
    },
    "updated_at": {
      "type": "datetime",
      "nullable": true,
      "temporal": { "exclusive_min": "2020-01-01T00:00:00Z" }
    }
  }
}
```

---

## 3. Compiler Specification (`crates/core/src/schema/plan.rs`)

### 3.1 Internal Types & Shared `Bound::accepts`

1. Generalize `Bound::accepts` so both `NumberKey` and `TemporalKey` share the exact same logic:
   ```rust
   impl Bound {
       pub(super) fn accepts<T: Ord>(self, actual: &T, bound: &T) -> bool {
           match self {
               Self::Min => actual >= bound,
               Self::ExclusiveMin => actual > bound,
               Self::Max => actual <= bound,
               Self::ExclusiveMax => actual < bound,
           }
       }
   }
   ```
2. Add `TemporalKey` in `crates/core/src/schema/plan.rs`:
   ```rust
   #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
   pub(super) enum TemporalKey {
       Date(crate::DateKey),
       Time(crate::TimeKey),
       Datetime(crate::DatetimeKey),
   }
   ```
   Implement `std::fmt::Display` for `TemporalKey` delegating directly to `DateKey`, `TimeKey`, and `DatetimeKey`'s existing `Display` implementations.
3. Add `pub temporal_bounds: Vec<(Bound, TemporalKey)>` to `plan::Node`.
4. Do NOT retain duplicate `temporal` strings on `Node.field` if unnecessary, or keep `temporal: None` on `Node.field` (consistent with `number` / `enum_values` which are compiled into `Node.bounds` / `Node.enumeration`).

### 3.2 Compile-Time Validation Rules (LOCKED)

1. **Type compatibility**:
   - Collect the temporal alternatives from `types`: `let temporal_types: Vec<_> = types.iter().filter(|t| matches!(t, Date | Time | Datetime)).collect();`.
   - If `field.temporal.is_some()` and `temporal_types.len() != 1`:
     - Return `Err(Error::InvalidSchema("temporal constraints require exactly one temporal type (date, time, or datetime)".into()))`.
     - This explicitly:
       - **Accepts**: `Date`, `Time`, `Datetime`, and `OneOf` containing exactly one of them (e.g. `OneOf(["date", "string"])` or `OneOf(["datetime", "null"])`).
       - **Rejects**: `String`, `Number`, `Integer`, `Any`, `Object`, `Array`, `OneOf(["date", "datetime"])`, `OneOf(["date", "time"])`.
2. **Bound parsing**:
   - Parse every `Some(token)` in `[min, max, exclusive_min, exclusive_max]` strictly according to the single matching temporal type:
     - `Date` → `DateKey::parse(token)` → `TemporalKey::Date(k)`
     - `Time` → `TimeKey::parse(token)` → `TemporalKey::Time(k)`
     - `Datetime` → `DatetimeKey::parse(token)` → `TemporalKey::Datetime(k)`
   - Any parse failure returns `Err(Error::InvalidSchema(format!("invalid temporal bound {token:?}")))`.
   - Note: `temporal: {}` (all four `None`) compiles cleanly with an empty `temporal_bounds` vector (consistent with `number: {}`).
3. **Contradictory bound rejection**:
   - Enforce the exact same lower/upper consistency rule as `number_bounds`:
     ```rust
     for (lower, l) in &bounds {
         if !matches!(lower, Bound::Min | Bound::ExclusiveMin) {
             continue;
         }
         for (upper, u) in &bounds {
             if matches!(upper, Bound::Max | Bound::ExclusiveMax)
                 && (l > u || (l == u && (*lower != Bound::Min || *upper != Bound::Max)))
             {
                 return Err(invalid("contradictory temporal bounds"));
             }
         }
     }
     ```
   - Examples that MUST be rejected at compile time:
     - `min: "2024-05-01", max: "2024-04-30"`
     - `min: "2024-05-01", exclusive_max: "2024-05-01"`
     - `exclusive_min: "12:00:00", max: "12:00:00"`
     - `min: "2024-01-01T02:00:00+02:00", exclusive_max: "2024-01-01T00:00:00Z"` (equal UTC instants!)
   - Example that MUST succeed:
     - `min: "2024-05-01", max: "2024-05-01"` (exact single day).

---

## 4. Runtime Evaluation & Index Acceleration

### 4.1 Evaluator (`crates/core/src/schema/scalar.rs`)

1. Runs only when `options.check_values == true` (Level 2 constraint, matching `number` bounds). When `options.check_values == false`, temporal bounds are skipped while type checks remain active.
2. In `value_constraints` (or `check_event_into` if refactored by `schema-validation-extensions`), right after numeric constraints:
   - If `!node.temporal_bounds.is_empty()`:
     - Extract `observed: Option<TemporalKey>` matching the kind of `node.temporal_bounds[0].1`:
       - `(Event::Date(d), TemporalKey::Date(_))` → `Some(TemporalKey::Date(d))`
       - `(Event::Time(t), TemporalKey::Time(_))` → `Some(TemporalKey::Time(t))`
       - `(Event::Datetime(dt), TemporalKey::Datetime(_))` → `Some(TemporalKey::Datetime(dt))`
       - `(Event::Text(s), TemporalKey::Date(_))` → `DateKey::parse(s).map(TemporalKey::Date)`
       - `(Event::Text(s), TemporalKey::Time(_))` → `TimeKey::parse(s).map(TemporalKey::Time)`
       - `(Event::Text(s), TemporalKey::Datetime(_))` → `DatetimeKey::parse(s).map(TemporalKey::Datetime)`
       - Any other `(event, _)` (e.g. an integer matched by `OneOf(["date", "integer"])`) → `None` (passes without error).
     - Check each `(bound, limit)` in `&node.temporal_bounds`:
       - If `!bound.accepts(&actual, limit)`:
         - Emit `ViolationKind::TemporalOutOfRange { constraint: format!("{bound:?} {limit}") }`.
         - **LOCKED `actual_value` rule (for 100% indexed-vs-scan & typed-vs-untyped parity)**:
           Pass `Some(actual.to_string().as_str())` as `actual_value` (e.g. `"2020-01-01"`, `"07:59:59"`, `"2019-12-31T23:59:59Z"`), so both typed `Event::Date`/`Time`/`Datetime` and untyped `Event::Text` report identical, canonical `actual_value`s (subject to `max_value_bytes` truncation as usual).

### 4.2 Routing (`crates/core/src/schema/routes.rs`)

- In `Coverage::value_route`:
  - Include `!n.temporal_bounds.is_empty()` in the `IndexDictionary` branch (right next to `!n.bounds.is_empty()`).
  - Result:
    - Indexed `date` / `time` / `datetime` fields with `temporal` bounds run on **`ValidationRoute::IndexDictionary`** with **zero record file opens** (`allow_scan: false` succeeds!).
    - Unindexed fields fall back to `ValidationRoute::RecordScan` (or `Error::SchemaRequiresScan` when `allow_scan: false`).

### 4.3 O(1) Segment-Endpoint Fast Path (`crates/core/src/schema/index_eval.rs`)

- In `homogeneous_passes(store, node, options)`:
  - Do NOT treat a store as trivially passing when `options.check_values && !node.temporal_bounds.is_empty()` UNLESS the segment's min and max encoded keys both pass `node.temporal_bounds`!
  - Implement a small helper `temporal_endpoints_pass(store: &flat::FlatFieldStore, node: &Node) -> bool`:
    1. Only applies when `node.temporal_bounds` is non-empty AND `node.enumeration.is_empty()` AND `node.field.string.is_none()` AND `node.field.content.is_none()` (if `content` exists).
    2. Check that every key in `store` has the single expected typed temporal wire tag:
       - `TemporalKey::Date(_)` → `low == TAG_DATE && high == TAG_DATE`
       - `TemporalKey::Time(_)` → `low == TAG_TIME && high == TAG_TIME`
       - `TemporalKey::Datetime(_)` → `low == TAG_DATETIME && high == TAG_DATETIME`
    3. Decode ONLY `first = flat::decode_key(store.key_slice(0))` and `last = flat::decode_key(store.key_slice(store.len() as usize - 1))` into `TemporalKey`s.
    4. Return `true` iff BOTH `first` and `last` satisfy every `(bound, limit)` in `&node.temporal_bounds`.
  - **Soundness**: `FlatFieldStore` orders `TAG_DATE`, `TAG_TIME`, and `TAG_DATETIME` keys strictly in ascending `Ord` order, and `index_eval::dictionary` only invokes `homogeneous_passes` when `!segment.has_terminal_array`. Therefore, if both segment endpoints lie inside the convex interval defined by `temporal_bounds`, every direct-plane key in the segment is guaranteed valid in O(1) without scanning the dictionary.
  - Note: Untyped `TAG_STRING` temporal columns (where `low == TAG_STRING`) do NOT trigger the endpoint fast path (because lexicographic string order does not match UTC instant order for mixed timezone offsets like `+02:00` vs `Z` or varying fractional second lengths) — they fall cleanly through to `index_eval::dictionary`, which parses and compares each distinct key once with zero file opens!

---

## 5. Mandatory Test Matrix

1. **Compile-time tests (`crates/core/src/schema/schema.test.rs`)**:
   - Round-trip serde JSON serialization/deserialization of `TemporalConstraint` on `date`, `time`, and `datetime`.
   - Reject `temporal` on `string`, `integer`, `number`, `any`, `object`, `array`, `one_of: ["date", "datetime"]`, `one_of: ["date", "time"]`.
   - Accept `temporal` on `date`, `time`, `datetime`, `one_of: ["date", "integer"]`, `one_of: ["datetime", "null"]`.
   - Reject malformed bound strings (`"2024-02-30"`, `"25:00:00"`, `"not-a-datetime"`, `date` bound given a datetime string, `time` bound given a date string).
   - Reject contradictory bounds (`min > max`, `min == exclusive_max`, `exclusive_min == max`, and UTC-equal offset datetime `min: "2024-01-01T02:00:00+02:00", exclusive_max: "2024-01-01T00:00:00Z"`).
   - Accept `min == max` (single exact date/time/datetime) and empty `temporal: {}`.
2. **Evaluator & differential parity tests (`crates/core/src/schema/schema.test.rs` & `record_eval.test.rs`)**:
   - Exact inclusive vs. exclusive boundary tests for all 3 types (`Date`, `Time` with sub-second nanoseconds `12:00:00.000000001`, `Datetime` with mixed UTC `Z` and `+05:30` / `-07:00` offsets!).
   - Both **typed** `Value::Date`/`Time`/`Datetime` (exercising the O(1) `temporal_endpoints_pass` fast path AND the out-of-range dictionary fallback!) and **untyped** `Value::String` (with `strict_scalar_tags: false` AND `strict_scalar_tags: true`).
   - Verify **indexed vs. scan exact parity** across multi-segment collections (including `ValidationResult` equality — `path`, `ViolationKind::TemporalOutOfRange`, and canonical `actual_value` — and `candidates_scanned == 0` with `allow_scan: false`).
   - Verify `OneOf(["date", "integer"])` with `temporal` bounds: integers pass without triggering temporal bounds; out-of-range dates fail with `TemporalOutOfRange`.
   - Verify `check_values: false` skips `temporal` bounds while still enforcing type/required checks.
   - Verify `randomized_multisegment_schema_parity` includes temporal-bounded `date`, `time`, and `datetime` cases.
3. **File-backed & CLI integration tests (`crates/loader-json/src/loader.test.rs` & `crates/cli/src/runner.test.rs`)**:
   - `JsonLoader::index_typed_field("published", FieldType::Date)` + `FieldType::Time` + `FieldType::Datetime` validated with `allow_scan: false` (`files_opened == 0`, `ValidationRoute::IndexDictionary`).
   - Untyped indexed date/datetime string field validated with `allow_scan: false` (`files_opened == 0`).
   - CLI `obj --validate --no-schema-scan` and `obj --schema-mode invalid-only --format json` reporting `temporal_out_of_range` cleanly.

---

## 6. Verification Acceptance Criteria

Before archiving to `docs/ai/done/schema-validation-temporal-bounds.md` and appending the implementation report:

1. `cargo fmt --all -- --check` passes.
2. `cargo clippy --workspace --all-targets -- -D warnings` passes.
3. `cargo test --workspace` and `cargo test --workspace --doc` pass.
4. `cargo test -p obj-core --no-default-features` passes.
5. Every newly added or modified production function is at most 70 lines (`docs/human/TIGER_STYLE.md`).
6. Confirm zero changes to `Cargo.toml`, `Cargo.lock`, or `docs/human/`.

## Implementation report

Completed `schema-validation-temporal-bounds` on 2026-12-05 in commit `526fccebb5`,
on `integration/schema-validation-extensions` from base `1ef359ce6d`. Implementation
and validation took place in `/home/simon/source/obj-integration-schema-validation-extensions`.
The integration worktree is retained for merge review. There were no subordinate worktrees,
approved deviations, or outstanding issues.

Schema compilation parses bounds into exact date, time, or UTC instant keys and rejects
ambiguous types, malformed endpoints, and contradictory intervals. Record and index validation
use the same comparisons and canonical violation previews. A homogeneous typed segment can
pass by inspecting its two endpoints. Text, mixed tags, and failed endpoint proofs use the
dictionary to identify individual violations. Unindexed values use the existing scan route.

### Verification

- `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` passed.
- `cargo test --workspace` passed 595 tests including doc tests. The separate
  `cargo test --workspace --doc` run passed four doc tests.
- `cargo test -p obj-core --no-default-features` passed 243 tests including doc tests.
- Tests cover schema round trips, union types, nanosecond and UTC-offset boundaries, strict
  tags, required fields, disabled value checks, endpoint eligibility, randomized multisegment
  index/scan parity, zero file opens, and CLI diagnostics.
- The longest changed production function is 65 lines. The change touches no Cargo manifests,
  lockfile, or human-maintained documentation.

### Performance

Measurements used Linux x86_64, rustc 1.100.1, release builds, and all 16 available workers.
Times below are median validation times over five runs after a warm-up.

The existing control used
`python crates/loader-json/examples/bench_schema_validation/measure.py <binary> --workers 16`
on 2,048 documents. In consecutive base and implementation runs, indexed validation took
0.462 and 0.453 ms, respectively. Scans took 26.05 and 26.39 ms. Both revisions identified
190 invalid records and opened zero files on the indexed route.

A temporary fixture exercised all three new bounds together on 2,048 documents in
256-record segments. Dates advanced by one day, times by one nanosecond, and datetimes
used a +05:30 offset. The CLI ran with `--validate --format json` and added
`--no-schema-scan` for the indexed cases. Each run checked record counts, per-rule failures,
and file opens. The base revision does not support these bounds.

| Valid records | Typed index | Text index | Record scan |
| ---: | ---: | ---: | ---: |
| 2,048 | 0.023 ms | 0.813 ms | 12.39 ms |
| 1,024 | 1.799 ms | 2.147 ms | 13.96 ms |

Both index routes opened zero record files in every run. Each scan opened 2,048.
