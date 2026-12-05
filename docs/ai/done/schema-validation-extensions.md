# Task Specification: Schema Validation Extensions (`multiple_of`, `contains`, `content`, nested `unique`)

- **Task ID**: `schema-validation-extensions`
- **Status**: Ready for implementation
- **Prerequisite / Base**: Builds on `main` (`2a59d24a09`, which includes the merged schema validation implementation). Branch `integration/schema-validation-extensions` from `main`.
- **Goal**: Extend `obj`'s structured schema validation engine with the three remaining core JSON Schema Draft 2020-12 data-type constraints:
  1. **Exact decimal `number.multiple_of`** (arbitrary-precision decimal divisibility, zero floating-point error, index-accelerated via `IndexDictionary`).
  2. **Array `contains` + `array.min_contains` / `array.max_contains`** (full Draft 2020-12 semantics including `min_contains: 0` and orthogonality with `items` and `unique_items`).
  3. **String `content` (`encoding` / `media_type` / `schema`)** (`base64`, `base64url`, `hex` decoding; `application/json`, `text/plain`, `application/octet-stream` media-type validation; recursive embedded JSON schema validation; zero new crate dependencies; works under `--no-default-features`; index-accelerated via `IndexDictionary` with zero record file opens on indexed fields).
  4. **Nested `unique: true` inside `items` and `content.schema`** (lifts the current compile-time ban on `unique: true` inside array `items` and allows `unique: true` inside embedded `content.schema` sub-schemas, counting total non-null scalar occurrences across the `UniquenessScope`, reporting concrete element/nested paths, and accelerating `content.schema` uniqueness via `IndexUniqueness` on indexed non-array host fields).
- **Explicit Non-Goals (Out of Scope)**:
  - Control-flow combinators (`allOf`, `anyOf`, nested `oneOf`, `not`, `if`/`then`/`else`), `dependentRequired`/`dependentSchemas`, `patternProperties`, `propertyNames`, `prefixItems`, `unevaluatedProperties`/`unevaluatedItems`, and `minProperties`/`maxProperties`. Those are deferred to a separate future task.
  - Cross-record container (`object`/`array`) uniqueness and composite multi-field uniqueness (e.g. unique `(author, slug)` pairs) — deferred to a future task.
  - `unique: true` inside `contains` (remains rejected at compile time because `contains` is an existential match predicate, not an unconditional element assertion).
  - Adding new third-party dependencies to `Cargo.toml` or `Cargo.lock`. **Zero new dependencies are permitted.**
  - Any changes to on-disk segment format (`SEG_FORMAT_VERSION`) or loader config format (`JSON_LOADER_CONFIG_VERSION`).
  - Any edits to `docs/human/`.

---

## 1. Repository Rules & Hard Constraints

Before starting, read `docs/ai/README.md`, `docs/ai/goals/`, `docs/human/TIGER_STYLE.md`, `docs/human/coding_style.md`, and `docs/human/reimplement.md`.

1. **Zero new dependencies**: Do not modify any `Cargo.toml` or `Cargo.lock`. All decoders (`base64`, `base64url`, `hex`), strict RFC 8259 JSON parser, and big-decimal divisibility live cleanly inside `obj-core` with zero external crates.
2. **Feature independence**: `cargo test -p obj-core --no-default-features` MUST pass with all new functionality enabled and tested (do **not** gate `content_media_type: "application/json"` or `content.schema` behind `feature = "json-helpers"` / `serde_json`).
3. **TigerStyle discipline**:
   - Hard maximum of **70 lines per function** across all newly added and modified production functions.
   - Zero `unsafe` code.
   - Explicit upper bounds on every loop, recursion, and allocation (`SCHEMA_CONTENT_BYTES_MAX`, `SCHEMA_CONTENT_DEPTH_MAX`, `SCHEMA_DEPTH_MAX`, `SCHEMA_RULES_MAX`, `COEFFICIENT_DIGITS_MAX`).
   - Standalone `*.test.rs` files linked via `#[cfg(test)] #[path = "..."] mod tests;` — never inline `mod tests { ... }` in production files.
4. **Indexed vs. Scan Parity Invariant (STRICT)**:
   - For every valid schema, `SchemaOptions`, and dataset, validating against an indexed collection MUST produce the **exact same** `ValidationResult` (same `valid`, same violations, same `path`s, same `ViolationKind`s, same `actual_value`s, same `truncated` flag) and **exact same** `SchemaSummary` (`checked`, `valid`, `invalid`, per-rule `violating_records`) as validating against an unindexed collection.
5. **Zero-cost when unused**: Queries without an attached schema must have zero extra allocations, branches on hot loops, or measurable latency regression.

---

## 2. Public API & Wire Format Specification (`crates/core/src/schema/mod.rs`)

### 2.1 New Constants

Add to `crates/core/src/schema/mod.rs` (with compile-time `const _: () = { assert!(...); };` checks alongside existing schema constants):

```rust
/// Maximum UTF-8 / binary payload bytes decoded by a single `content` constraint (1 MiB).
pub const SCHEMA_CONTENT_BYTES_MAX: usize = 1024 * 1024;
/// Maximum nesting depth of recursive `content.schema` constraints inside one compiled [`Schema`].
pub const SCHEMA_CONTENT_DEPTH_MAX: usize = 4;
```

Compile-time assertions:
```rust
assert!(SCHEMA_CONTENT_BYTES_MAX > 0);
assert!(SCHEMA_CONTENT_DEPTH_MAX > 0 && SCHEMA_CONTENT_DEPTH_MAX <= SCHEMA_DEPTH_MAX);
```

### 2.2 New & Extended Schema Types

1. **Extend `NumberConstraint`** (`crates/core/src/schema/mod.rs`):
   ```rust
   #[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
   #[serde(default, deny_unknown_fields)]
   pub struct NumberConstraint {
       pub min: Option<String>,
       pub max: Option<String>,
       pub exclusive_min: Option<String>,
       pub exclusive_max: Option<String>,
       /// Exact positive decimal divisor (e.g. `"0.01"`, `"5"`, `"2.5"`).
       #[serde(default, skip_serializing_if = "Option::is_none")]
       pub multiple_of: Option<String>,
   }
   ```

2. **Extend `ArrayConstraint`** (`crates/core/src/schema/mod.rs`):
   ```rust
   #[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
   #[serde(default, deny_unknown_fields)]
   pub struct ArrayConstraint {
       pub min_items: Option<u64>,
       pub max_items: Option<u64>,
       /// Require all elements within a single array instance to be distinct.
       pub unique_items: bool,
       /// Minimum elements matching `FieldSchema::contains` (defaults to `1` when `contains` is set;
       /// `Some(0)` is valid).
       #[serde(default, skip_serializing_if = "Option::is_none")]
       pub min_contains: Option<u64>,
       /// Maximum elements matching `FieldSchema::contains` (`None` = unbounded).
       #[serde(default, skip_serializing_if = "Option::is_none")]
       pub max_contains: Option<u64>,
   }
   ```

3. **Add `ContentEncoding`, `ContentMediaType`, and `ContentConstraint`** (`crates/core/src/schema/mod.rs`, re-exported from `crates/core/src/lib.rs` alongside the other schema types):
   ```rust
   /// String-to-bytes transport encoding validated and decoded by [`ContentConstraint`].
   #[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
   #[serde(rename_all = "snake_case")]
   pub enum ContentEncoding {
       /// Strict RFC 4648 §4 standard base64 (`+`, `/`, canonical `=` padding).
       Base64,
       /// Strict RFC 4648 §5 URL-safe base64 (`-`, `_`, optional canonical `=` padding).
       Base64url,
       /// Even-length ASCII hexadecimal (`0-9`, `a-f`, `A-F`).
       Hex,
   }

   /// Media type validated against the decoded bytes of a string field.
   #[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
   pub enum ContentMediaType {
       /// Strict RFC 8259 UTF-8 JSON document (single root value, no trailing tokens).
       #[serde(rename = "application/json")]
       ApplicationJson,
       /// Valid UTF-8 byte sequence.
       #[serde(rename = "text/plain")]
       TextPlain,
       /// Arbitrary byte sequence (useful with `encoding` to validate binary payloads).
       #[serde(rename = "application/octet-stream")]
       ApplicationOctetStream,
   }

   /// Embedded content decoding, media-type validation, and recursive JSON schema validation.
   #[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
   #[serde(default, deny_unknown_fields)]
   pub struct ContentConstraint {
       #[serde(default, skip_serializing_if = "Option::is_none")]
       pub encoding: Option<ContentEncoding>,
       #[serde(default, skip_serializing_if = "Option::is_none")]
       pub media_type: Option<ContentMediaType>,
       /// Schema validated against the parsed JSON value (requires `media_type == Some(ApplicationJson)`).
       #[serde(default, skip_serializing_if = "Option::is_none")]
       pub schema: Option<Box<FieldSchema>>,
   }
   ```

4. **Extend `FieldSchema`** (`crates/core/src/schema/mod.rs`, and update `impl Default for FieldSchema`):
   ```rust
   /// Optional embedded content encoding / media type / JSON sub-schema for string-like scalars.
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub content: Option<ContentConstraint>,
   /// Optional element sub-schema for array `contains` matching (when `kind == SchemaType::Array`).
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub contains: Option<Box<FieldSchema>>,
   ```

5. **Extend `ViolationKind`** (`crates/core/src/schema/mod.rs`):
   ```rust
   NumberNotMultipleOf {
       divisor: String,
   },
   ArrayContainsOutOfRange {
       matched_items: u64,
       min: u64,
       max: Option<u64>,
   },
   InvalidContentEncoding {
       encoding: ContentEncoding,
       reason: String,
   },
   InvalidContentMediaType {
       media_type: ContentMediaType,
       reason: String,
   },
   ```
   - `divisor` in `NumberNotMultipleOf` MUST use `divisor_key.to_decimal_string()` so it is canonical and deterministic (e.g. `"0.01"` or `"5"`).
   - Add a small `ContentMediaType::as_str(self) -> &'static str` helper if useful for formatting/diagnostics.

6. **Re-exports (`crates/core/src/lib.rs`)**:
   - Export `ContentConstraint`, `ContentEncoding`, `ContentMediaType`, `SCHEMA_CONTENT_BYTES_MAX`, `SCHEMA_CONTENT_DEPTH_MAX` alongside the existing schema exports.

### 2.3 Example Schema JSON (Must Compile and Round-Trip)

```json
{
  "type": "object",
  "fields": {
    "price": {
      "type": "number",
      "number": { "min": "0", "multiple_of": "0.01" }
    },
    "tags": {
      "type": "array",
      "items": { "type": "string", "string": { "non_empty": true } },
      "array": { "min_contains": 1, "max_contains": 2 },
      "contains": { "type": "string", "enum": ["featured", "pinned"] }
    },
    "token_payload": {
      "type": "string",
      "content": {
        "encoding": "base64url",
        "media_type": "application/json",
        "schema": {
          "type": "object",
          "additional_fields": false,
          "fields": {
            "sub": { "type": "string", "required": true },
            "exp": { "type": "integer", "required": true, "number": { "min": "0" } }
          }
        }
      }
    }
  }
}
```

---

## 3. Feature 1: Exact Decimal `multiple_of`

### 3.1 Exact Mathematical Specification (`crates/core/src/model/number.rs`)

Add `pub fn is_multiple_of(&self, divisor: &Self) -> bool` on `NumberKey`:

- **Precondition**: `assert!(!divisor.negative && !divisor.coefficient.is_empty(), "multiple_of divisor must be strictly positive");` (the schema compiler enforces `divisor > 0` before this is ever called).
- Recall `NumberKey` invariants:
  - Every non-zero `NumberKey` is represented as `(-1)^neg * C * 10^e`, where `C` is a non-empty ASCII decimal digit string of length `1..=COEFFICIENT_DIGITS_MAX` (4096) with **no leading `'0'`** and **no trailing `'0'`**.
  - Zero is represented as `negative == false`, `coefficient == ""`, `exponent == 0`.
- **Exact algorithm**:
  1. If `self.coefficient.is_empty()` (`self == 0`): return `true` (zero is a multiple of every positive divisor).
  2. Ignore `self.negative` (`-a` is a multiple of `d` iff `a` is a multiple of `d`).
  3. Let `delta: i128 = i128::from(self.exponent) - i128::from(divisor.exponent)`.
  4. **If `delta < 0`: return `false` immediately in O(1).**
     - *Proof*: We need `A / (D * 10^(-delta))` to be an integer, where `-delta >= 1`. That requires `10 | A`, which is impossible because `A` is normalized and does not end in `'0'`.
  5. **If `delta >= 0`**:
     - We need `D | (A * 10^delta)`, where `10^delta = 2^delta * 5^delta`.
     - Write `D = 2^v2 * 5^v5 * M` with `gcd(M, 10) = 1`. (Note: since `D` does not end in `'0'`, at least one of `v2` or `v5` is `0`.)
     - Canceling common factors of `2` and `5` with `10^delta` gives:
       - `D' = D / (2^min(v2, delta) * 5^min(v5, delta))`
       - Because `gcd(M, 10) = 1`, **`D | (A * 10^delta)` if and only if `D' | A`!**
     - **Fast path (`divisor.coefficient.len() <= 19` and `divisor.coefficient.parse::<u64>()` succeeds)**:
       - Let `mut d: u64 = divisor.coefficient.parse().unwrap()`.
       - Strip factors of `2`: `let strip2 = u128::from(d.trailing_zeros()).min(delta as u128) as u32; d >>= strip2;`.
       - Strip factors of `5`: `let mut rem_delta = delta as u128; while rem_delta > 0 && d.is_multiple_of(5) { d /= 5; rem_delta -= 1; }` (at most 27 iterations for `u64`).
       - If `d == 1`: return `true`.
       - Compute `A mod d` using `u128` accumulation:
         ```rust
         let d = u128::from(d);
         let mut rem = 0u128;
         for b in self.coefficient.bytes() {
             rem = (rem * 10 + u128::from(b - b'0')) % d;
         }
         rem == 0
         ```
       - Overflow proof: `rem < d <= u64::MAX`, so `rem * 10 + 9 <= u64::MAX * 10 + 9 < 2^68 << u128::MAX`. Never overflows!
     - **General big-decimal path (`divisor.coefficient` does not fit in `u64`, length `20..=4096`)**:
       - Parse `D` into a big unsigned integer in base `10^9` (`const BASE: u64 = 1_000_000_000;`, `Vec<u32>` limbs, most-significant limb first or least-significant limb first — lock: **most-significant limb first** or **little-endian limbs**; little-endian limbs `limbs[0]` = least significant makes stripping `2` and `5` O(1) to test via `limbs[0] & 1 == 0` / `limbs[0] % 5 == 0`!).
       - Lock representation: **little-endian base-`10^9` limbs (`Vec<u32>`, trimmed so top limb != 0)**, at most `4096 / 9 + 1 = 456` limbs.
       - Implement three tiny, well-tested helpers (each < 30 lines) in a dedicated private module or inside `crates/core/src/model/number.rs` (or `crates/core/src/model/decimal_div.rs` to keep `number.rs` clean and concise):
         1. `big_from_digits(digits: &str) -> Vec<u32>`: chunks from right in groups of 9 digits.
         2. `big_strip_factors_of_2_and_5(limbs: &mut Vec<u32>, max_steps: u128)`:
            - While `steps < max_steps && !limbs.is_empty() && limbs[0] % 2 == 0`: divide `limbs` in place by `2` (`carry * BASE + limb`), pop trailing zero limb.
            - While `steps < max_steps && !limbs.is_empty() && limbs[0] % 5 == 0`: divide `limbs` in place by `5`, pop trailing zero limb.
            - Note: bounded to at most `log2(10^4096) < 13_610` iterations total; in fact, divide by `2^k` (up to `1 << 29`) or `5^k` (up to `5^9 = 1_953_125`) per pass for instant O(n) stripping!
         3. `big_is_divisible(dividend: &[u32], divisor: &[u32]) -> bool`:
            - If `divisor == [1]`: return `true`.
            - If `dividend.len() < divisor.len()` or (equal len and `dividend < divisor` lexicographically from MSB): return `false`.
            - If `divisor.len() == 1`: single-limb remainder (`rem = (rem * BASE + limb) % d`).
            - Otherwise (`divisor.len() >= 2`): exact long division remainder in base `10^9` using binary-search or Knuth normalized quotient-digit estimation (`q_hat` in `0..BASE`, refined by at most 2 subtractions — or simple 30-step binary search per quotient limb, which is 15 lines, bug-proof, and takes `< 0.5 ms` even at max 456 limbs!).
              - **LOCK**: Use Knuth-normalized or 30-step binary search on `q in 0..BASE` per quotient limb (MSB to LSB) with `rem` updated as `rem = rem * BASE + next_limb; find largest q where q * divisor <= rem; rem -= q * divisor;`. At the end return `rem.is_empty()`. Zero edge cases, ~35 lines, 100% exact!

### 3.2 Compiler, Planner & Evaluator Wiring for `multiple_of`

1. **`crates/core/src/schema/plan.rs`**:
   - Add `pub multiple_of: Option<NumberKey>` to `plan::Node`.
   - In `CompiledSchema::add`: parse `field.number.as_ref().and_then(|n| n.multiple_of.as_deref())`:
     - Parse with `NumberKey::parse(token)` -> `Error::InvalidSchema(e.to_string())`.
     - Reject `key.parts().0 || key.parts().2.is_empty()` (`<= 0`) with `invalid("multiple_of must be positive")`.
2. **`crates/core/src/schema/routes.rs`**:
   - In `value_route`: include `n.multiple_of.is_some()` in the `IndexDictionary` condition (alongside `!n.bounds.is_empty()`).
   - Result: indexed numeric fields with `multiple_of` run on **`ValidationRoute::IndexDictionary`** with **zero record file opens**!
3. **`crates/core/src/schema/index_eval.rs`**:
   - In `homogeneous_passes`: return `false` when `node.multiple_of.is_some()` (when `options.check_values` is `true`).
4. **`crates/core/src/schema/scalar.rs`**:
   - In `value_constraints`, right after checking `n.bounds` on `Event::Number(token)`:
     ```rust
     if let Some(divisor) = &n.multiple_of
         && !number.is_multiple_of(divisor)
     {
         return Ok(Some(ViolationKind::NumberNotMultipleOf {
             divisor: divisor.to_decimal_string(),
         }));
     }
     ```
   - Notice: reuse the parsed `NumberKey` when both `bounds` and `multiple_of` are present so we only call `NumberKey::parse(token)` once!
   - When `options.check_values == false`, `multiple_of` is skipped (consistent with `min`/`max`).

---

## 4. Feature 2: Array `contains` + `min_contains` / `max_contains`

### 4.1 Compile-Time Rules (`crates/core/src/schema/plan.rs`)

1. Add `pub contains: Option<usize>` to `plan::Node`.
2. In `check_node(field, in_contains, content_depth)`:
   - Extend the array-only check:
     ```rust
     if (field.array.is_some() || field.items.is_some() || field.contains.is_some())
         && kind != &Array
     {
         return Err(invalid("array constraints require an array"));
     }
     ```
   - Validate `min_contains` / `max_contains`:
     ```rust
     if let Some(a) = &field.array {
         if exceeds(a.min_items, a.max_items) {
             return Err(invalid("inverted array length bounds"));
         }
         if (a.min_contains.is_some() || a.max_contains.is_some()) && field.contains.is_none() {
             return Err(invalid("min_contains and max_contains require contains"));
         }
         if exceeds(a.min_contains, a.max_contains) {
             return Err(invalid("inverted contains bounds"));
         }
     }
     ```
3. In `CompiledSchema::add`:
   - Compile `field.contains` immediately after `field.items`:
     ```rust
     if let Some(contains) = &field.contains {
         let mut steps = extract_steps.to_vec();
         steps.push(ExtractStep::Each);
         let child = self.add(contains, path.clone().each(), &steps, false, true, content_depth)?;
         self.nodes[index].contains = Some(child);
     }
     ```
   - Notice `direct = false, in_contains = true`:
     - `unique: true` inside `contains` is rejected with `Error::InvalidSchema("unique constraint is not supported inside contains")`.
     - `contains` nodes count toward `SCHEMA_DEPTH_MAX` and `SCHEMA_RULES_MAX`.
     - Because `direct == false`, `routes.rs::plan` will NOT create top-level structural/value rules for nodes inside `contains`.

### 4.2 Effective Bounds Helper (Shared by Planner, `record_eval`, and `scan_rule`)

Define one helper method on `plan::Node`:
```rust
impl Node {
    /// Returns `Some((min, max))` when `contains` requires runtime evaluation, or `None` when
    /// `contains` is absent or vacuously satisfied (`min_contains == Some(0)` with no `max_contains`).
    pub(super) fn contains_bounds(&self) -> Option<(u64, Option<u64>)> {
        self.contains?;
        let min = self
            .field
            .array
            .as_ref()
            .and_then(|a| a.min_contains)
            .unwrap_or(1);
        let max = self.field.array.as_ref().and_then(|a| a.max_contains);
        if min == 0 && max.is_none() {
            return None;
        }
        Some((min, max))
    }
}
```

### 4.3 Routing (`crates/core/src/schema/routes.rs`)

- Add `Check::Contains` to `routes::Check`.
- **Why `Check::Contains` MUST route to `ValidationRoute::RecordScan` (DO NOT attempt element-plane indexing)**:
  1. `crates/core/src/storage/walk.rs:295` flattens nested arrays onto the element plane (`[["a"]]` puts `"a"` on the element plane identically to `["a"]`), so element-plane postings cannot distinguish direct elements from nested array elements.
  2. The element plane deduplicates equal elements within a record (`["a", "a"]` vs `["a"]`), so it cannot count matching elements for `min_contains > 1` or `max_contains`.
- In `Coverage::plan_node`:
  ```rust
  if options.check_values && node.contains_bounds().is_some() {
      add(Check::Contains, ValidationRoute::RecordScan);
  }
  ```
- Notice:
  - When `min_contains: Some(0)` and `max_contains: None`, `contains_bounds()` returns `None` -> no `Check::Contains` rule is emitted, so `allow_scan: false` is NOT needlessly rejected!
  - When `options.check_values == false`, `Check::Contains` is not emitted (consistent with `Check::Array`).
  - When `options.allow_scan == false` and `contains_bounds().is_some()`, `require_coverage` returns `Error::SchemaRequiresScan` at the array's path.

### 4.4 Runtime Evaluation (`record_eval.rs` & `scan_rule.rs`)

1. **In `crates/core/src/schema/record_eval.rs`**:
   - Add `contains_matches: u64` to `Frame`.
   - In `Validator::element`:
     - Independently of `items` and `unique_items` (so `items` and `contains` work together orthogonally!):
     - If `self.options.check_values` and `let Some(contains_id) = node.contains` and `node.contains_bounds().is_some()`:
       - Construct a short-circuit local collector: `let mut probe = Collector::new(self.options, true)?;`
       - Call `self.visit(child, contains_id, path, &mut probe)?;`
       - If `probe.result.valid`: `frame.contains_matches += 1;`
       - **CRITICAL**: Do NOT push `probe`'s violations into `out`! Non-matching elements are expected and normal for `contains`.
       - **CRITICAL**: Evaluate `contains` even if an earlier element violated `items` (as long as `!out.done()`), and do NOT skip `contains` when `items` fails on the current element (remember `contains` only cares whether `child` satisfies `contains`, not `items`).
   - In `Validator::finish`:
     - If `self.options.check_values && frame.array && !out.done()` and `let Some((min, max)) = node.contains_bounds()`:
       - If `frame.contains_matches < min || max.is_some_and(|m| frame.contains_matches > m)`:
         ```rust
         out.push(
             path,
             ViolationKind::ArrayContainsOutOfRange {
                 matched_items: frame.contains_matches,
                 min,
                 max,
             },
             None,
         );
         ```
2. **In `crates/core/src/schema/scan_rule.rs`**:
   - Handle `Check::Contains` in `scan(...)`:
     - Match `(Check::Array | Check::Items | Check::Contains, Event::Array) => array = true`
     - On `(Check::Contains, Event::Element(child)) if array`:
       - Probe `child` against `n.contains.unwrap()` using `let mut probe = Collector::new(v.options, true)?;` and `v.visit(child, n.contains.unwrap(), &mut path.clone().index(len), &mut probe)?;`.
       - If `probe.result.valid`: `contains_matches += 1;`.
       - **Optimization**: If `max.is_none() && contains_matches >= min`, we have ALREADY proven `contains` holds -> `return Ok(Break(()))` immediately without scanning remaining array elements! Similarly, if `max.is_some_and(|m| contains_matches > m)`, we have ALREADY proven `contains` failed -> we still know it failed (`matched_items` will be exact if we finish counting, or lock: **finish counting all elements** so `matched_items` is always the exact total count of matching elements, matching `record_eval.rs` 100%! Do NOT break early on `max` overflow!).
         - **LOCKED PARITY RULE**: Only break early if we would NOT change `matched_items` (i.e. when `max.is_none() && contains_matches >= min`, no violation will be emitted at all, so breaking early has zero observable difference!). When a violation IS emitted, `matched_items` MUST be the exact count across the whole array in BOTH `record_eval.rs` and `scan_rule.rs`.
     - After `value.read(...)`: if `r.check == Check::Contains && array && !out.done()`, check `contains_matches < min || max.is_some_and(|m| contains_matches > m)` and push `ViolationKind::ArrayContainsOutOfRange { matched_items: contains_matches, min, max }`.
   - Keep `scan_rule::scan` under 70 lines by extracting a small helper (e.g. `scan_array_rule`).

---

## 5. Feature 3: `content` (`encoding` / `media_type` / `schema`)

### 5.1 New Module: `crates/core/src/schema/content.rs` (+ `content.test.rs`)

Create a self-contained, zero-dependency module `crates/core/src/schema/content.rs` containing:
1. **Bounded Decoders**:
   - `pub(super) fn decode_content(input: &str, encoding: ContentEncoding) -> Result<Vec<u8>, &'static str>`
   - **Pre-check byte ceiling before allocating**:
     - `Base64` / `Base64url`: if `input.len() > (SCHEMA_CONTENT_BYTES_MAX / 3 + 2) * 4`, immediately return `Err("decoded content exceeds maximum size")`. Also check final `out.len() <= SCHEMA_CONTENT_BYTES_MAX`.
     - `Hex`: if `input.len() > SCHEMA_CONTENT_BYTES_MAX * 2`, immediately return `Err("decoded content exceeds maximum size")`.
   - **Exact decoding rules (LOCKED)**:
     - **`ContentEncoding::Base64`** (strict RFC 4648 §4):
       - Empty string `""` -> `Ok(Vec::new())`.
       - `input.len() % 4 != 0` -> `Err("base64 length must be a multiple of 4")`.
       - Alphabet: `A-Z` (`0..=25`), `a-z` (`26..=51`), `0-9` (`52..=61`), `+` (`62`), `/` (`63`). Any whitespace or other byte -> `Err("invalid base64 character")`.
       - Padding `=` may appear ONLY at the last 1 or 2 bytes (`==` at indices `len-2, len-1` or `=` at `len-1`; `=` in any earlier quad or `===` / `====` -> `Err("invalid base64 padding")`).
       - Canonical trailing bits (RFC 4648 §3.5):
         - For `XX==` (1 output byte): low 4 bits of 2nd sextet (`v1 & 0x0F`) MUST be `0`, else `Err("non-zero base64 trailing bits")`.
         - For `XXX=` (2 output bytes): low 2 bits of 3rd sextet (`v2 & 0x03`) MUST be `0`, else `Err("non-zero base64 trailing bits")`.
     - **`ContentEncoding::Base64url`** (strict RFC 4648 §5):
       - Empty string `""` -> `Ok(Vec::new())`.
       - Alphabet: `A-Z`, `a-z`, `0-9`, `-` (`62`), `_` (`63`). Any `+`, `/`, whitespace, or other byte -> `Err("invalid base64url character")`.
       - Padding `=` is **optional**:
         - If `input` contains `=`, total length MUST be a multiple of 4 and `=` may appear only in the final 1 or 2 positions (same rules as `Base64`).
         - If `input` contains no `=`, `input.len() % 4 == 1` -> `Err("invalid base64url length")`.
       - Canonical trailing bits (RFC 4648 §3.5): same `v1 & 0x0F == 0` (for 2-char tail) and `v2 & 0x03 == 0` (for 3-char tail) checks!
     - **`ContentEncoding::Hex`**:
       - Empty string `""` -> `Ok(Vec::new())`.
       - `input.len() % 2 != 0` -> `Err("hex length must be even")`.
       - Every byte must be `0-9`, `a-f`, or `A-F` (uppercase and lowercase both accepted; whitespace rejected) -> `Err("invalid hex character")`.
2. **Strict Zero-Dependency RFC 8259 JSON -> `crate::Value` Parser**:
   - `pub(super) fn parse_json_value(bytes: &[u8]) -> Result<crate::Value, &'static str>`
   - **Why zero-dependency**: `serde_json` is optional behind `feature = "json-helpers"` in `crates/core/Cargo.toml`. A ~160-line recursive-descent RFC 8259 parser in `content.rs` (split into <70-line helpers: `parse_value`, `parse_string`, `parse_number`, `parse_array`, `parse_object`) has zero dependencies, works under `--no-default-features`, preserves arbitrary-precision decimal tokens as `crate::Value::Number(token.into())`, and enforces `SCHEMA_DEPTH_MAX` cleanly!
   - **Strict RFC 8259 rules (LOCKED)**:
     - Input must be valid UTF-8 (`std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8")?`).
     - Whitespace is ONLY JSON whitespace (`b' ' | b'\t' | b'\r' | b'\n'`).
     - Exactly one JSON value followed only by optional JSON whitespace (trailing tokens -> `Err("trailing characters after JSON value")`).
     - Nesting depth capped at `SCHEMA_DEPTH_MAX` (if exceeded -> `Err("JSON nesting depth exceeded")`).
     - Strings:
       - Unescaped control characters `0x00..=0x1F` rejected (`Err("unescaped control character in JSON string")`).
       - Escapes: `\"`, `\\`, `\/`, `\b`, `\f`, `\n`, `\r`, `\t`, and `\uXXXX` (4 ASCII hex digits).
       - UTF-16 surrogate pairs: high surrogate `0xD800..=0xDBFF` MUST be immediately followed by `\u` + low surrogate `0xDC00..=0xDFFF` and combined into the Unicode scalar value; lone high or low surrogates MUST be rejected (`Err("invalid UTF-16 surrogate in JSON string")`).
     - Numbers:
       - Strict RFC 8259 grammar: optional `-`, integer (`0` or `[1-9][0-9]*` — no leading zero like `01`, no leading `+`), optional `.` + `[0-9]+`, optional `[eE][+-]?[0-9]+`.
       - Validate via `NumberKey::parse(slice)` so `Value::Number(slice.into())` is guaranteed to be a valid `NumberKey` (rejects `> COEFFICIENT_DIGITS_MAX` or out-of-range exponents cleanly with `Err("invalid JSON number")`).
     - Literals: `true`, `false`, `null`.
     - Arrays & Objects: no trailing commas, `:` between object key and value, keys must be JSON strings. Duplicate object keys follow standard `BTreeMap::insert` (last-key-wins, identical to `serde_json::Value`).
3. **Unified Content Evaluator**:
   - `pub(super) fn check_content(...)` called from `scalar::check_event_into`:
     1. Check input byte limit when `encoding.is_none()`: if `s.len() > SCHEMA_CONTENT_BYTES_MAX`, push `ViolationKind::InvalidContentMediaType { media_type: c.media_type.unwrap(), reason: "decoded content exceeds maximum size".into() }` (with `actual_value: Some(s)`) and return.
     2. If `let Some(encoding) = c.encoding`:
        - Call `decode_content(s, encoding)`.
        - On `Err(reason)`: push `ViolationKind::InvalidContentEncoding { encoding, reason: reason.into() }` (at `path`, `actual_value: Some(s)`) and return (do NOT run `media_type` or `schema` if decoding failed).
     3. Else: borrow `s.as_bytes()`.
     4. If `let Some(media_type) = c.media_type`:
        - `ContentMediaType::ApplicationOctetStream`: pass.
        - `ContentMediaType::TextPlain`: if `std::str::from_utf8(bytes).is_err()`, push `ViolationKind::InvalidContentMediaType { media_type, reason: "invalid UTF-8".into() }` (at `path`, `actual_value: Some(s)`) and return.
        - `ContentMediaType::ApplicationJson`:
          - Call `parse_json_value(bytes)`.
          - On `Err(reason)`: push `ViolationKind::InvalidContentMediaType { media_type, reason: reason.into() }` (at `path`, `actual_value: Some(s)`) and return.
          - On `Ok(parsed)` and `let Some(content_node_id) = node.content_schema`:
            - Validate `parsed` recursively using `Validator { schema, options, fs, relations }.visit(&parsed, content_node_id, path, out)?`!
            - **Path convention (LOCKED)**: `path` starts at the outer field's concrete path (e.g. `payload` or `items[0].payload`). Inner violations naturally appear at `payload` (if root of embedded JSON fails) or `payload.sub`, `payload.tags[1]`, etc.!
            - **Recursion depth guard**: `Validator::visit` already checks `path.0.len() > SCHEMA_DEPTH_MAX`; in addition, `Schema::compile()` enforces `content_depth <= SCHEMA_CONTENT_DEPTH_MAX` (4), guaranteeing bounded recursion.

### 5.2 Compile-Time Rules for `content` (`crates/core/src/schema/plan.rs`)

1. Add `pub content_schema: Option<usize>`, `pub direct: bool`, and `pub extract_steps: Vec<ExtractStep>` to `plan::Node` (see §5.4 for `ExtractStep`).
2. Update `CompiledSchema::add` signature to track `extract_steps`, `direct`, `in_contains`, and `content_depth`:
   `fn add(&mut self, field: &FieldSchema, path: Path, extract_steps: &[ExtractStep], direct: bool, in_contains: bool, content_depth: usize) -> Result<usize, Error>`
   - Root call: `compiled.add(&self.root, Path::root(), &[], true, false, 0)`.
   - Object child `fields`: pushes `ExtractStep::Key(key.clone())`, preserves `direct`, `in_contains`, `content_depth`.
   - Array `items`: pushes `ExtractStep::Each`, passes `direct = false`, preserves `in_contains`, `content_depth`.
   - Array `contains`: pushes `ExtractStep::Each`, passes `direct = false`, `in_contains = true`, preserves `content_depth`.
   - String `content.schema`: pushes `ExtractStep::Content { encoding, media_type }`, passes `path.clone()` (do **not** append `PathStep::Each` so `RuleSummary.path` for `token` → `jti` is cleanly `token.jti`!), `direct = false`, preserves `in_contains`, `content_depth + 1`.
3. In `check_node(field, in_contains, content_depth)`:
   - Replace the old `if inside_items && field.unique` error with:
     `if in_contains && field.unique { return Err(invalid("unique constraint is not supported inside contains")); }`
   - If `let Some(content) = &field.content`:
     - Must allow a string-like scalar: `types.iter().any(|t| matches!(t, String | Id | Url | Email | File | Directory | Any))`, else `Error::InvalidSchema("content constraint requires a string-like type")`.
     - Must specify at least one of `encoding`, `media_type`, or `schema`: if all three are `None` -> `Error::InvalidSchema("empty content constraint")`.
     - If `content.schema.is_some()` and `content.media_type != Some(ContentMediaType::ApplicationJson)` -> `Error::InvalidSchema("content.schema requires media_type application/json")`.
     - If `content.schema.is_some()` and `content_depth >= SCHEMA_CONTENT_DEPTH_MAX` -> `Error::InvalidSchema("content.schema exceeds maximum nesting depth")`.
4. When building `Node` in `CompiledSchema::add`:
   - Copy `content` metadata without retaining the duplicate `Box<FieldSchema>` (set `content: field.content.as_ref().map(|c| ContentConstraint { encoding: c.encoding, media_type: c.media_type, schema: None })`), just like `fields` and `items` are stripped on `Node.field`.
   - If `let Some(inner) = field.content.as_ref().and_then(|c| c.schema.as_deref())`:
     - Push `ExtractStep::Content { encoding: content.encoding, media_type: content.media_type.unwrap() }` onto a cloned step vector and compile `let child = self.add(inner, path.clone(), &steps, false, in_contains, content_depth + 1)?;`
     - Set `self.nodes[index].content_schema = Some(child);`
     - Total node count (`SCHEMA_RULES_MAX`) and tree depth (`SCHEMA_DEPTH_MAX`) are enforced across embedded schemas too.

### 5.3 Index Acceleration & Multi-Violation Plumbing (`scalar.rs`, `routes.rs`, `index_eval.rs`, `report.rs`, `record_eval.rs`, `scan_rule.rs`)

This is a clean, minimal refactor that makes indexed `content` fields run on **`ValidationRoute::IndexDictionary` with ZERO record file opens** AND guarantees 100% indexed-vs-scan parity even when `content.schema` produces multiple inner violations:

1. **`crates/core/src/schema/routes.rs`**:
   - In `value_route`: include `n.field.content.is_some()` in the `IndexDictionary` condition (alongside `n.field.string.is_some()` and `n.multiple_of.is_some()`).
2. **`crates/core/src/schema/index_eval.rs`**:
   - In `homogeneous_passes`: return `false` when `node.field.content.is_some()` (when `options.check_values` is `true`).
   - Thread `schema: &CompiledSchema` into `dictionary(...)`, `type_bitmap(...)`, and `check_key_into(...)`.
   - Replace `key_failure(...) -> Result<Option<ViolationKind>, Error>` with:
     ```rust
     pub(super) fn check_key_into(
         key: &[u8],
         segment: &FieldSegment,
         schema: &CompiledSchema,
         node_id: usize,
         options: &SchemaOptions,
         fs: &mut FsStatCache,
         relations: Option<&dyn RelationLookup>,
         path: &mut Path,
         out: &mut Collector,
     ) -> Result<(), Error>
     ```
   - In `dictionary(...)` and `type_bitmap(...)`: create a short-circuit `let mut probe = Collector::new(options, true)?;`, call `check_key_into(..., &mut probe)?`, and check `!probe.result.valid`.
3. **`crates/core/src/schema/scalar.rs`**:
   - Replace/wrap `check_event` with:
     ```rust
     #[allow(clippy::too_many_arguments)]
     pub(super) fn check_event_into(
         event: Event<'_>,
         schema: &CompiledSchema,
         node_id: usize,
         options: &SchemaOptions,
         fs: &mut FsStatCache,
         relations: Option<&dyn RelationLookup>,
         path: &mut Path,
         out: &mut Collector,
     ) -> Result<(), Error>
     ```
   - Execution flow inside `check_event_into`:
     1. Handle `Event::Null` + `nullable` -> return `Ok(())`.
     2. Run `check_type` across `OneOf` alternatives (or single type). If no alternative matches, push the selected failure at `path` with `event.text_span()` and return `Ok(())`.
     3. If `!options.check_values`: return `Ok(())`.
     4. Run `value_constraints` (`enum`, `number` bounds + `multiple_of`, `string` length + `pattern`). If any fails, push that violation at `path` with `event.text_span()` and return `Ok(())`.
     5. If `let Some(content) = &node.field.content` and `let Some(s) = event.string_text()` (skipping `Event::Relation`, consistent with `string` constraints): call `content::check_content(s, content, node.content_schema, schema, options, fs, relations, path, out)?`.
4. **Update callers**:
   - `crates/core/src/schema/record_eval.rs::Validator::visit`: call `check_event_into` with `self.schema, id, self.options, self.fs, self.relations, path, out`; if `!out.result.valid` (wait: check `let before = out.result.violations.len(); let before_trunc = out.result.truncated;` — if a new violation or truncation was added by `check_event_into`, `return Ok(Break(()))` so we don't also descend into a failed container! Exact same semantics as before!).
   - `crates/core/src/schema/scan_rule.rs::scan` (`Check::Value` arm): call `check_event_into` with `&mut path.clone()`.
   - `crates/core/src/schema/report.rs::report_indexed_value`: call `index_eval::check_key_into` with `self.schema, r.node, ...` and `&mut n.path.clone()`!
     - Notice: for `ScalarKey::Number(n)` / container keys, `index_eval::check_key_into` converts `ScalarKey` to `Event` via `scalar_key_to_value` (which emits `Event::Number(decimal_string)` whose `text_span()` returns the decimal string, and `Event::Object`/`Event::Array` whose `text_span()` returns `None`!) — automatically preserving `actual_value` parity with `record_eval`!
     - **Double-check `actual_value` for `ScalarKey::Bool` / `Date` / `Time` / `Datetime` / `Ip`**: `Event::text_span()` returns `None` for those in BOTH `record_eval.rs` and `check_key_into`, matching the existing behavior 100%!
     - **Double-check `ScalarKey::Relation`**: `Event::Relation { id, .. }.text_span()` returns `Some(id)`, matching `Value::scalar_text()` 100%!

---

## 5.4 Feature 4: Nested `unique: true` Inside `items` and `content.schema`

### Extraction Path Model (`crates/core/src/schema/plan.rs`)

Add `ExtractStep` to `plan.rs` and store `pub extract_steps: Vec<ExtractStep>` and `pub direct: bool` on `plan::Node`:

```rust
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ExtractStep {
    Key(String),
    Each,
    Content {
        encoding: Option<ContentEncoding>,
        media_type: ContentMediaType,
    },
}
```

### Semantics (LOCKED)

1. **Where `unique: true` is allowed**:
   - Top-level and nested object fields (existing behavior).
   - Anywhere inside array `items` — scalar arrays (`tags[]`), arrays of objects (`contributors[].email`), and nested arrays (`groups[].members[].id`).
   - Anywhere inside `content.schema` — including nested objects, arrays (`items`), and nested `content.schema` inside embedded JSON.
   - **Still rejected** inside `contains` (`Error::InvalidSchema("unique constraint is not supported inside contains")`).
   - **Update existing test**: In `crates/core/src/schema/schema.test.rs` (`invalid_schemas_fail_before_execution`), remove `r#"{"type":"array","items":{"type":"number","unique":true}}"#` from the invalid-schema list and replace it with `r#"{"type":"array","contains":{"type":"number","unique":true}}"#`.
2. **Occurrence counting**:
   - Count **total non-null scalar occurrences** across all live records in `UniquenessScope` (`Collection` or `QueryScope`), using the exact same `EnumKey` canonicalization (`strict_scalar_tags`, normalized `NumberKey`, skipping `null` and containers).
   - **Intra-record duplicates**: If a single record has `{"contributors": [{"email": "a@x.de"}, {"email": "a@x.de"}]}`, `"a@x.de"` has `occurrences = 2` and fails with `ViolationKind::DuplicateValue { occurrences: 2 }` at both `contributors[0].email` and `contributors[1].email` (with `actual_value: Some("a@x.de")`).
   - **Cross-record duplicates**: If Record 0 has `contributors[1].email = "b@x.de"` and Record 1 has `contributors[0].email = "b@x.de"`, both fail with `ViolationKind::DuplicateValue { occurrences: 2 }` at their respective concrete paths (`contributors[1].email` and `contributors[0].email`).
   - **Summary count**: `SchemaSummary.by_rule[i].violating_records` counts **distinct violating records** (a record with 2 colliding array elements increments `violating_records` by `1`, matching existing `report.rs` semantics).
   - **Unparseable content strings**: If a string fails `decode_content` or `parse_json_value` while extracting unique keys from `content.schema`, yield 0 keys and return `Ok(())` (the `Check::Value` rule reports `InvalidContentEncoding` / `InvalidContentMediaType` cleanly).

### Routing (`crates/core/src/schema/routes.rs`)

1. In `Coverage::plan`:
   - If `node.direct`: run `self.plan_node(...)` (emitting all applicable rules as today).
   - If `!node.direct`: ONLY emit `Check::Unique` when `node.field.unique && options.check_values`!
2. Route selection for `!node.direct` `Check::Unique`:
   - Inspect `node.extract_steps` up to the first `ExtractStep::Each` or `ExtractStep::Content`:
     - **Case 1 — Host is an indexed non-array `content` field** (the prefix before the first `ExtractStep::Content` consists solely of `ExtractStep::Key(_)` steps — zero `ExtractStep::Each` before the `Content` step — AND `self.field(&host_key_steps)` returns `Some(host_field)` with `!host_field.has_terminal_array`):
       - Emit `Rule { node: id, check: Check::Unique, route: ValidationRoute::IndexUniqueness, field: Some(host_field), parent: None, content_host_len: Some(host_prefix_len) }`!
       - **Zero record file opens** and works with `allow_scan: false` — even if there are arrays (`ExtractStep::Each`) *inside* the embedded JSON string!
     - **Case 2 — Record-level array (`ExtractStep::Each` before any `Content`) OR unindexed `content` host**:
       - Emit `Rule { node: id, check: Check::Unique, route: ValidationRoute::RecordScan, field: None, parent: None, content_host_len: None }`!
       - (Note: record-level arrays MUST use `RecordScan` because `FieldIndex` deduplicates repeated elements within one record and cannot detect intra-record duplicates.)

### Extraction & Evaluation (`scan_rule.rs`, `unique.rs`, `report.rs`)

1. **Unified recursive extractor (`scan_rule::visit_unique_keys`)**:
   ```rust
   pub(super) fn visit_unique_keys(
       record: &dyn Record,
       steps: &[ExtractStep],
       strict: bool,
       path: &mut Path,
       emit: &mut dyn FnMut(&Path, EnumKey) -> Result<(), Error>,
   ) -> Result<(), Error>
   ```
   - `steps.is_empty()`: read one event from `record`; if non-null scalar, canonicalize to `EnumKey` (via `scalar_key` + `into_sort_key()` when `!strict`) and call `emit(path, key)?`.
   - `ExtractStep::Key(name)`: walk `Event::Object` → matching `Event::Field(k, child)` pushing `PathStep::Key(name)`, recurse, pop.
   - `ExtractStep::Each`: walk `Event::Array` → every `Event::Element(child)` with counter `idx: u32`, pushing `PathStep::Index(idx)`, recurse, pop.
   - `ExtractStep::Content { encoding, media_type }`: read one event from `record`; if `event.string_text()` (excluding `Event::Relation`), decode with `content::decode_content` (if `encoding.is_some()`), parse with `content::parse_json_value` (since `content.schema` guarantees `ApplicationJson`); on decode/parse failure return `Ok(())`; on `Ok(parsed)` recurse on `&parsed` with the same `path`!
2. **In `Execution::count_record` (`report.rs`)**:
   - Call `scan_rule::visit_unique_keys(record, &n.extract_steps, strict, &mut Path::root(), &mut |_, key| { *counts.entry(key).or_default() += 1; Ok(()) })`!
3. **In `unique::content_duplicates` & `report.rs::duplicate_slots` (for `content_host_len: Some(prefix_len)`)**:
   - Iterate each segment's `FlatFieldStore` for `r.field.unwrap()`:
     - For each `(key_bytes, posting_bytes)` where `key_bytes[0]` is a string-like scalar tag (not `TAG_RELATION`), decode direct-plane slots intersected with `unique_scope[seg]` to get `weight = direct.len()`. If `weight == 0`, skip!
     - Extract string text, construct a `Value::String` (or pass `&Value::String(s.into())`), run `visit_unique_keys` starting at `&n.extract_steps[prefix_len..]`, and for every emitted `EnumKey`, add `weight` to `counts[key]`!
   - Then retain only entries with `count > 1` in `Counts`.
   - For `bulk` `failed` bitmap construction (`duplicate_slots`): for each direct-plane string entry intersecting `scope[seg]`, check whether `visit_unique_keys` emits any key present in `counts`; if so, union its `direct` slots into `bad`.
   - For per-hit `report_duplicate`: look up the direct-plane string key via `forward_keys(slot)` on `r.field.unwrap()`, initialize `path = Path` from the host key prefix, and run `visit_unique_keys` emitting `DuplicateValue { occurrences }` at every colliding concrete path!
4. **In `Execution::report_duplicate` (for `RecordScan`)**:
   - Call `scan_rule::visit_unique_keys(record, &n.extract_steps, strict, &mut Path::root(), &mut |concrete_path, key| { ... })`, stopping early if `local.done()`!

---

## 6. CLI & Config Integration Check

No new CLI flags are needed! All three constraints work automatically wherever schemas are accepted (`--schema`, `obj.json` inline `schema` / `schema_file`, `--validate`, `--schema-mode`, `--no-schema-scan`, `--check-fs`, `--strict-schema-tags`, `json`/`ndjson`/`compact`/`table`/`ids`).

Verify explicitly in CLI tests:
- `obj --validate --no-schema-scan` succeeds with 0 files opened for indexed `multiple_of` AND indexed `content` (including `content.schema`)!
- `obj --validate --no-schema-scan` returns `ExitCode::Operation` for `contains` (unless vacuously `min_contains: 0` with no `max_contains`), and `obj --validate` (scanning enabled) succeeds and reports `ArrayContainsOutOfRange` cleanly in `json`, `ndjson`, and `table` formats.
- `obj --schema-mode invalid-only --format table` renders the new `ViolationKind` variants (`number_not_multiple_of`, `array_contains_out_of_range`, `invalid_content_encoding`, `invalid_content_media_type`, plus inner `content.schema` violations with prefixed paths like `payload.sub`).

---

## 7. Implementation Phases

### Phase 1: Exact Decimal Divisibility (`obj-core`)
1. Implement `NumberKey::is_multiple_of(&self, divisor: &Self) -> bool` in `crates/core/src/model/number.rs` (plus `crates/core/src/model/decimal_div.rs` for the big-decimal limb path if needed to keep functions under 70 lines).
2. Add thorough unit tests in `crates/core/src/model/number.test.rs` (or `crates/core/src/model/mod.rs` test file — check where `NumberKey` tests currently live!).

### Phase 2: Bounded Content Decoders & RFC 8259 JSON Parser (`obj-core`)
3. Add `crates/core/src/schema/content.rs` and `crates/core/src/schema/content.test.rs`:
   - `decode_content` (`Base64`, `Base64url`, `Hex`) with strict canonical bit/padding validation and `SCHEMA_CONTENT_BYTES_MAX`.
   - `parse_json_value` strict RFC 8259 parser producing `crate::Value` (preserving exact decimals, surrogate pairs, control-char rejection, trailing-token rejection, `SCHEMA_DEPTH_MAX` bound).
   - `check_content` bridging decoded bytes -> media type -> `Validator::visit`.

### Phase 3: Schema Types, Compiler, Planner & Evaluators (`obj-core`)
4. Update `crates/core/src/schema/mod.rs` and `crates/core/src/lib.rs` with all new types, constants, and `ViolationKind` variants.
5. Update `crates/core/src/schema/plan.rs` with compile-time validation and compilation of `multiple_of`, `contains` / `min_contains` / `max_contains`, `content` / `content_depth`, `direct`, and `extract_steps` (allowing `unique: true` inside `items` and `content.schema`, rejecting it inside `contains`).
6. Refactor `crates/core/src/schema/scalar.rs`, `index_eval.rs`, `unique.rs`, `report.rs`, `routes.rs`, `record_eval.rs`, and `scan_rule.rs` to wire `check_event_into`, `multiple_of`, `Check::Contains`, `content`, and nested `unique: true` (`visit_unique_keys` + indexed `content` host uniqueness) across `IndexDictionary`, `IndexUniqueness`, and `RecordScan`.

### Phase 4: Extensive Tests & Verification (`obj-core`, `obj-loader-json`, `obj-cli`)
7. Write comprehensive tests across all crates (see §8).
8. Run all checks and benchmarks (see §9).

---

## 8. Mandatory Test Matrix

Every item below MUST have dedicated automated tests:

1. **`NumberKey::is_multiple_of` unit tests**:
   - Zero divided by any positive divisor (`0`, `-0.0`, `0e5` -> `true`).
   - Negative dividends (`-0.30` of `0.05` -> `true`; `-0.31` of `0.05` -> `false`).
   - Classic binary-float traps: `0.3` multiple of `0.1` (`true`), `0.15` multiple of `0.05` (`true`), `1.2` multiple of `0.4` (`true`), `0.0075` multiple of `0.0025` (`true`).
   - Scale / exponent mismatches: `0.125` of `0.25` (`false`), `0.5` of `0.25` (`true`), `10` of `2.5` (`true`), `10` of `12.5` (`false`), `1e1000` of `2` (`true`), `1e1000` of `3` (`false`), `3e1000` of `12` (`true`), `1e-1000` of `1e-999` (`false`), `1e-999` of `1e-1000` (`true`).
   - Huge `> u64` divisors (30-digit, 100-digit, and 1000-digit divisors, with and without factors of 2 and 5, exact multiples and off-by-1 non-multiples).
2. **`content.rs` unit tests (`content.test.rs`)**:
   - `Base64`: empty, 0/1/2 pad bytes, non-zero trailing pad bits rejected (`"AB=="`, `"AAB="`), bad length, bad chars, whitespace rejected, mid-string `=` rejected, `SCHEMA_CONTENT_BYTES_MAX` ceiling enforced.
   - `Base64url`: empty, unpadded and padded forms, `-` and `_` accepted, `+` and `/` rejected, length mod 4 == 1 rejected, non-zero trailing bits rejected, mixed partial padding rejected.
   - `Hex`: empty, lowercase/uppercase/mixed accepted, odd length rejected, non-hex/whitespace rejected.
   - `parse_json_value`: all JSON types, nested arrays/objects, escapes (`\"`, `\\`, `\/`, `\b`, `\f`, `\n`, `\r`, `\t`), `\u0041`, valid UTF-16 surrogate pair (`\uD83D\uDE00` -> `"😀"`), lone high/low surrogate rejected, unescaped control chars rejected, trailing commas rejected, trailing tokens rejected, leading zeros (`01`) rejected, exact huge decimal preserved (`12345678901234567890.1234567890123456789`), nesting depth `> SCHEMA_DEPTH_MAX` rejected.
3. **Schema compiler tests (`schema.test.rs`)**:
   - Reject `multiple_of: "0"`, `multiple_of: "-5"`, `multiple_of: "abc"`.
   - Reject `contains` on non-array; `min_contains`/`max_contains` without `contains`; `min_contains > max_contains`; `unique: true` inside `contains`.
   - Accept `unique: true` inside `items` (both scalar arrays and arrays of objects) and inside `content.schema` (updating the existing `invalid_schemas_fail_before_execution` case).
   - Reject empty `content: {}`; `content` on `integer`/`object`/`array`; `content.schema` without `media_type: "application/json"`; `content.schema` with `media_type: "text/plain"`; recursive `content.schema` nesting `> SCHEMA_CONTENT_DEPTH_MAX`.
   - Serde JSON round-trip for schemas containing `multiple_of`, `contains`/`min_contains`/`max_contains`, `content` (`base64`/`base64url`/`hex`, all 3 media types, embedded `schema`), and nested `unique: true`.
4. **Indexed vs. Scan differential parity tests (`schema.test.rs`)**:
   - Extend `randomized_multisegment_schema_parity` (and add dedicated multi-segment parity tests) to cover:
     - `multiple_of` (indexed `IndexDictionary` with 0 scans vs. unindexed `RecordScan`).
     - `contains` with default `min_contains` (1), `min_contains: 0` + `max_contains: 0`, `min_contains: 0` + `max_contains: 2`, `min_contains: 2` + `max_contains: 3`, vacuous `min_contains: 0` + `max_contains: None` (proving `allow_scan: false` passes!), `contains` combined with `items` and `unique_items`, nested arrays `[["a"]]` NOT falsely matching `contains: {"type": "string"}`, and objects inside arrays.
     - `content`: raw JSON string (`encoding: None`), base64/base64url/hex + `application/json` + `schema` (with multiple inner violations, `max_violations_per_record` truncation, `max_value_bytes`, `additional_fields: false`, `required`, nested `content.schema` 2 levels deep, and `file` `path_check: "exists"` inside embedded JSON!), `text/plain` invalid UTF-8 in base64/hex, `application/octet-stream` binary bytes, `OneOf(["string", "integer"])` with `content`, and `check_values: false` skipping all constraints.
     - Nested `unique: true`:
       - Inside `items` (scalar array `tags[]`, object array `contributors[].email`, nested array `groups[].members[].id`): cross-record duplicates, intra-record duplicates, `null`/missing skipped, normalized decimals (`1` vs `1.0`), `UniquenessScope::Collection` vs. `QueryScope`, concrete paths (`contributors[1].email`), `actual_value`, and `by_rule.violating_records` counting records (not duplicate occurrences).
       - Inside `content.schema` (both top-level embedded field `token.jti` and array inside embedded JSON `token.items[].id`): verify **indexed host field uses `ValidationRoute::IndexUniqueness` with `candidates_scanned == 0` and `allow_scan: false`**, exact parity with unindexed `RecordScan`, and unparseable base64/JSON strings skipped cleanly without aborting.
     - Verify `IndexDictionary` route and `candidates_scanned == 0` for indexed `multiple_of` and indexed `content` (including `content.schema`).
5. **File-backed & CLI integration tests (`crates/loader-json/src/loader.test.rs` & `crates/cli/src/runner.test.rs`)**:
   - `FileCollection` / `FileIndex` validating indexed `multiple_of` and indexed `content` (`base64url` + `application/json` + `schema`) with `allow_scan: false` -> `files_opened == 0`!
   - `FileCollection` validating `contains` (`RecordScan`) with `ValidOnly`, `InvalidOnly`, `Annotate`, and `allow_scan: false` returning `Error::SchemaRequiresScan`.
   - CLI `--validate` (table/json/ndjson) and `--schema-mode invalid-only` exercising all three new constraints end-to-end.

---

## 9. Verification & Benchmark Acceptance Criteria

Before moving this document to `docs/ai/done/schema-validation-extensions.md` and appending the implementation report:

1. `cargo fmt --all -- --check` passes.
2. `cargo clippy --workspace --all-targets -- -D warnings` passes.
3. `cargo test --workspace` and `cargo test --workspace --doc` pass with zero failures.
4. `cargo test -p obj-core --no-default-features` passes with zero failures (proving zero dependency on `serde_json` / `json-helpers`).
5. Verify no newly added or modified production function exceeds 70 lines (`docs/human/TIGER_STYLE.md`).
6. Run `crates/loader-json/examples/bench_schema_validation/measure.py` (or extend/run an additional measurement with `multiple_of` + `content` on indexed vs. unindexed 2,048 records) and verify indexed `multiple_of` + `content` validation opens **0 record files** and remains orders of magnitude faster than scan validation.
7. Confirm no changes to `Cargo.toml`, `Cargo.lock`, or `docs/human/`.


## Implementation report

Completed December 5, 2026 on `integration/schema-validation-extensions`, based on `2a59d24a09`. Implementation commit `c2149d6dea` includes the revised nested uniqueness requirements. Task ID `schema-validation-extensions`.

- Decimal divisibility uses normalized coefficients and bounded integer arithmetic. Indexed numeric checks can borrow the encoded coefficient directly. Numeric violation previews use the canonical decimal spelling on both routes because the dictionary retains only that spelling.
- Array containment counts matching direct elements, including repeats. A failing maximum reports the exact count. The planner omits a vacuous containment check and uses record access when membership or multiplicity must be established.
- The core decodes base64, base64url and hex, checks the requested media type, and parses embedded JSON with bounded depth and a 1 MiB payload limit. Validation shares the same collector, concrete path and filesystem cache across embedded documents and indexed or scanned values.
- Each nested uniqueness rule extracts non-null scalar occurrences. Record arrays use concrete indices during scanning. An indexed scalar content host supplies both the distinct encoded strings and their scoped posting counts. Multiple collisions within one record produce individual diagnostics and increment the rule summary once.
- Implemented in one integration worktree. The surrounding query, persistence and dependency interfaces required no format or dependency changes.

### Verification

| Command | Result |
| --- | --- |
| `cargo fmt --all -- --check` | Passed |
| `cargo clippy --workspace --all-targets -- -D warnings` | Passed |
| `cargo test --workspace` | 585 unit tests and four doctests passed |
| `cargo test --workspace --doc` | Four doctests passed |
| `cargo test -p obj-core --no-default-features` | 237 unit tests and two doctests passed |

The differential tests compare full annotations, truncation and per-rule failure counts across segments. File-backed and CLI tests cover scan policy, filtering, rendering, and zero record-file opens. A diff-based audit of 58 added or modified production functions found a maximum of 68 lines. The patch passes `git diff --check` and contains no changes to Cargo manifests, the lockfile or human-maintained rules.

### Release benchmarks

Linux, AMD Ryzen 7 5700G, 16 logical CPUs, Rust 1.100.1. Built each revision using `cargo build --release -p obj-cli`. Ran `python crates/loader-json/examples/bench_schema_validation/measure.py <release-binary> --workers 16` with the options below. Each measurement used 2,048 file-backed records, 256 records per segment, one warm-up, and the median of five warm validation times. The harness asserts the expected checked, valid and invalid counts.

| Workload | Indexed ms | Scan ms | Indexed / scan file opens |
| --- | ---: | ---: | ---: |
| Existing schema on base | 0.769 | 25.086 | 0 / 4,096 |
| Existing schema on implementation | 0.498 | 25.862 | 0 / 4,096 |
| `--extensions` with 2,048 distinct numeric values | 0.121 | 13.550 | 0 / 2,048 |
| `--extensions --repeated` with 16 numeric values | 0.069 | 13.448 | 0 / 2,048 |
| `--nested-unique` with embedded scalar uniqueness | 0.156 | 26.280 | 0 / 4,096 |

The indexed extension workload was 112× faster with distinct numbers and 195× faster with repeated numbers. Adding embedded uniqueness gave a 169× speedup over the two-pass scan. The existing schema's scan median increased by 0.776 ms in this run. An earlier matched run measured 25.357 ms on the implementation versus 25.517 ms on base.

The schema-free control queried `year >= 1024` with limit one over the same cached fixture and checked 1,024 total matches. On logical CPU 3, alternating release binaries, fresh-process median query times were 0.184 ms on base and 0.178 ms on the final implementation (150 samples each). Repeated queries in a warm process measured 0.096 ms and 0.086 ms respectively (760 samples each). These are query execution times reported by the CLI.

Integration worktree retained at `/home/simon/source/obj-integration-schema-validation-extensions` for the user's merge. There were no subordinate worktrees or outstanding issues.
