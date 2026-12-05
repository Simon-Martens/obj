# Task: Index-Accelerated Structured Schema Validation (Standalone & Query-Integrated)

- **Task ID:** `schema-validation`
- **Target Integration Branch:** `integration/schema-validation`
- **Target Integration Worktree:** `../obj-integration-schema-validation`
- **Base Revision:** `main` (`5f91f3d227`)
- **Format Version Changes:** **None** (`SEG_FORMAT_VERSION = 11`, `MANIFEST_FORMAT_VERSION = 13`, `JSON_LOADER_CONFIG_VERSION = 6` remain unchanged — zero cache invalidation).
- **New Crate Dependencies:** **None** (uses existing `regex`, `serde`, `unicode-casefold`, and `std`).
- **Status:** Specification complete — awaiting explicit user authorization to implement.

---

## 0. Rules & Constraints for the Implementing Agent

Before writing any code, read `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.
- **Worktrees:** Keep `/home/simon/source/obj` on `main`. Do all work in `../obj-integration-schema-validation` on branch `integration/schema-validation`. Never commit or push to `main`.
- **Code Style:**
  - Every function `<= 70` lines; every line `<= 100` columns.
  - Doc-comment every `struct`, `enum`, and subtle invariant.
  - Put all tests in separate `*.test.rs` files (never inline `mod tests { ... }` in production files).
  - Average at least 2 assertions (`assert!` / `debug_assert!`) per non-trivial function.
  - Zero `unsafe` code; zero new Cargo dependencies.
  - No recursion without explicit depth bounds (`SCHEMA_DEPTH_MAX`, `DEPTH_MAX`).
  - Push immediately after every commit on the integration branch.
- **Do NOT touch `docs/human/`.**
- **Do NOT deviate from any locked decision in this document.**

---

## 1. Problem, Motivation & Locked Architectural Decisions

Users want to validate structured records in `obj` against an expected schema — either:
1. **Attached to a search query** (returning `{ valid, violations }` on each delivered hit, or filtering hits to only valid or only invalid records), or
2. **As a standalone validation pass** (producing a collection-wide or query-scoped summary of valid/invalid counts and per-rule violation counts, plus optional failing hits).

`obj`'s existing flat field dictionaries (`FlatFieldStore`), presence bitmaps (`FieldSegment.present`), forward columns (`forward_value`), `SeenPathTrie`, and relation catalog (`FileCatalog::rows_for_id`) allow **most schema rules to be evaluated at index speed with zero disk reads**, falling back to record scanning only for unindexed paths or per-element nested structural constraints — and only when `allow_scan == true`.

### Locked Decisions (Do Not Deviate)

| # | Decision | Exact Rule |
| --- | --- | --- |
| 1 | **Zero cost when unused** | Normal queries without a schema attached take the exact existing code path with zero extra allocations, branches in hot loops, or I/O. |
| 2 | **Two-level checking model** | **Level 1 (Structure & Types):** field presence (`required`), nullability (`nullable`), container shape (`Object`/`Array`), strict extra-key check (`additional_fields`), and scalar type (`Bool`, `Number`, `Integer`, `String`, `Date`, `Time`, `Datetime`, `Ip`, `Id`, `Url`, `Email`, `File`, `Directory`, `Relation`, `Null`, `Any`, `OneOf`). **Level 2 (Values & Cross-Record):** syntax validation (`Url`, `Email`, `File`, `Directory`, plus `Date`/`Time`/`Datetime`/`Ip` when input is plain `Event::Text`), `enum_values`, `NumberConstraint`, `StringConstraint` (char length, regex, `non_empty`), `Array` length & `unique_items`, `unique` across records, `Relation` target existence, and **Level 2b** (opt-in `check_filesystem`): local filesystem existence & entry-kind (`is_file` vs `is_dir`) checks for `File`/`Directory`. |
| 3 | **Three search integration modes (`SchemaMode`)** | `Annotate` (default when a schema is provided with a query: returns all query hits with `ValidationResult` attached; zero scan overhead outside the delivered page), `ValidOnly` (filters hits to `valid == true` before pagination/sort; attaches `ValidationResult::valid()`), `InvalidOnly` (filters hits to `valid == false` before pagination/sort; attaches `ValidationResult` with exact violations to each delivered hit). |
| 4 | **Exact per-field structured output** | Every validated hit receives `ValidationResult { valid: bool, violations: Vec<FieldViolation>, truncated: bool }`. Each `FieldViolation` carries concrete `path: Path` (resolving array elements to `PathStep::Index(i)` when scanned), strongly typed `kind: ViolationKind` (tagged JSON `"code"`), and optional bounded `actual_value: Option<String>`. |
| 5 | **Strict vs. permissive scalar tags** | `SchemaOptions.strict_scalar_tags` defaults to `false`. When `false`: `SchemaType::{Url, Email, File, Directory, Id}` accept BOTH their native `Event` variant AND plain `Event::Text` (applying syntax/value checks to both); `SchemaType::{Date, Time, Datetime, Ip}` accept their native `Event` AND plain `Event::Text` if the corresponding `::parse()` succeeds; `SchemaType::String` accepts `Event::Text` and typed-string scalars (`Id`, `Url`, `Email`, `File`, `Directory`). When `true`: every typed scalar requires its exact native `Event` / `TAG_*` emitted by the loader (`Event::Text` fails as `WrongType`), and `SchemaType::String` accepts only `Event::Text`. `SchemaType::Relation` ALWAYS requires `Event::Relation`. |
| 6 | **Whole numbers vs. floats** | Add `NumberKey::is_integer(&self) -> bool { self.exponent >= 0 }` (plus raw encoded header check `i64::from_le_bytes(key[2..10]) >= 0`). `SchemaType::Number` accepts any `Event::Number` / `TAG_NUMBER`; `SchemaType::Integer` accepts `Event::Number` / `TAG_NUMBER` iff `is_integer()`. (`NumberKey` normalizes `1.0` to `1`, matching JSON Schema `integer` semantics; if distinct int/float tokens are added later, `SchemaType::Integer` already has the right surface.) |
| 7 | **Index-first evaluation with explicit scan gate** | `SchemaPlan::compile` classifies every flattened rule into an exact `ValidationRoute` (`IndexBitmap`, `IndexDictionary`, `IndexUniqueness`, `IndexRelation`, `SeenPaths`, or `RecordScan`). If any rule resolves to `RecordScan` and `options.allow_scan == false`, execution fails fast with `Error::SchemaRequiresScan { path, reason }` before scanning any files. |
| 8 | **Deduplicated, opt-in filesystem checks** | `check_filesystem` defaults to `false` (can be enabled globally via `SchemaOptions.check_filesystem` or per-field via `PathCheck::Exists`). Relative paths resolve against `options.fs_base_dir`, falling back to `FileLoader::metadata_root()`, falling back to `std::env::current_dir()`. All filesystem checks use a bounded per-execution cache (`FS_STAT_CACHE_MAX = 65_536` unique paths) so repeated directories/files are `stat()`-ed at most once across all segments and records. |
| 9 | **Uniqueness scope** | `unique: true` defaults to `UniquenessScope::Collection` (checks duplicates across all live non-tombstoned records in the collection, even when a query filter narrows the returned hits). `UniquenessScope::QueryScope` restricts duplicate detection to records matching the query filter. Missing and `null` values are NEVER treated as duplicates of each other (SQL `UNIQUE` semantics: only non-null scalar values participate in uniqueness). |
| 10 | **Index/Scan parity invariant** | For every rule and every dataset (excluding `actual_value` / concrete array index detail on flattened indexed arrays), `index_eval` MUST mark the exact same set of `(segment, slot)` records valid/invalid as `record_eval`! Enforced by a randomized differential parity test suite. |
| 11 | **Bounded resources** | Enforce explicit compile-time constants: `SCHEMA_DEPTH_MAX = 32`, `SCHEMA_RULES_MAX = 1024`, `SCHEMA_ENUM_VALUES_MAX = 4096`, `SCHEMA_VIOLATIONS_PER_RECORD_MAX = 1024` (default `32`), `SCHEMA_VALUE_BYTES_MAX = 4096` (default `256`), `FS_STAT_CACHE_MAX = 65_536`. Reject invalid schemas at `Schema::compile()` time with `Error::InvalidSchema(String)`. |
| 12 | **No `obj-loader-json` format changes** | `obj-loader-json` needs zero binary format changes. `JsonLoader` already exposes `metadata_root()` (returns `Some(&self.directory)`) which `FileCollection` automatically uses as the default `fs_base_dir` for relative `File`/`Directory` existence checks! |

### Explicit Non-Goals (Do NOT Implement in This Task)
- Do **not** implement full JSON Schema draft-2020-12 `$ref`, `$defs`, `allOf`, `anyOf`, `not`, `if`/`then`/`else`, or `dependentRequired`.
- Do **not** persist schemas inside `manifest.bin` or `index.bin` (schemas are supplied at runtime or loaded from `obj.json` / `--schema`).
- Do **not** enforce schemas during ingestion / reject files at build time (this feature validates indexed/queried records without modifying ingestion).
- Do **not** perform network requests (HTTP HEAD/GET) for `Url` validation or DNS/MX lookups for `Email` validation.
- Do **not** add any new Cargo dependencies.

---

## 2. Module Layout & Public Exports

Create a new top-level module `crates/core/src/schema/` in `obj-core`:

```
crates/core/src/schema/
├── mod.rs             # Public schema types, options, result/report types, constants, Schema::compile
├── syntax.rs          # Deterministic URL, Email, Path syntax, and cached filesystem stat checks
├── syntax.test.rs     # Unit tests for URL, Email, Path, and FS existence checks
├── plan.rs            # CompiledSchema, flattened CompiledRule table, ValidationRoute planner
├── index_eval.rs      # FieldIndex/FlatFieldStore/SeenPathTrie/Catalog index-only rule evaluation
├── index_eval.test.rs # Unit tests for every indexed route, tombstones, mixed types, uniqueness
├── record_eval.rs     # Streaming zero-DOM Record visitor validator (single-record & scan fallback)
├── record_eval.test.rs# Unit tests + index-vs-scan differential parity oracle
└── report.rs          # Per-hit ValidationResult assembly (forward columns + scan fallback) & SchemaSummary
```

Wire into `crates/core/src/lib.rs`:
- Declare `pub mod schema;` (or `mod schema;` and re-export all public types at crate root — **LOCKED DECISION:** `mod schema;` and `pub use schema::{ ... };` at crate root, matching `collection`, `model`, `query`, `index`!).
- Export at crate root in `crates/core/src/lib.rs`:
  ```rust
  pub use schema::{
      ActualType, ArrayConstraint, CompiledSchema, FieldSchema, FieldViolation,
      NumberConstraint, PathCheck, RuleSummary, SCHEMA_DEPTH_MAX, SCHEMA_ENUM_VALUES_MAX,
      SCHEMA_RULES_MAX, Schema, SchemaMode, SchemaOptions, SchemaSummary, SchemaType,
      StringConstraint, UniquenessScope, ValidationResult, ValidationRoute, ViolationKind,
  };
  ```
- Add two variants to `crate::Error` in `crates/core/src/query/error.rs`:
  ```rust
  /// Schema definition is malformed, exceeds limits, or combines incompatible constraints.
  InvalidSchema(String),
  /// Schema validation requires scanning records, but `SchemaOptions::allow_scan` is `false`.
  SchemaRequiresScan {
      path: Path,
      reason: &'static str,
  },
  ```
  Update `fmt::Display for Error`:
  - `Self::InvalidSchema(msg) => write!(formatter, "invalid schema: {msg}")`
  - `Self::SchemaRequiresScan { path, reason } => write!(formatter, "schema validation at {path} requires scanning: {reason}")`

Add one method to `NumberKey` in `crates/core/src/model/number.rs`:
```rust
/// True when this normalized decimal represents an exact whole number (`exponent >= 0`).
pub fn is_integer(&self) -> bool {
    assert!(
        self.coefficient.is_empty()
            || (!self.coefficient.starts_with('0') && !self.coefficient.ends_with('0'))
    );
    self.exponent >= 0
}
```
And add a zero-decoding helper in `crates/core/src/storage/flat.rs`:
```rust
/// True when an encoded `TAG_NUMBER` wire slice represents an exact whole number.
pub(crate) fn encoded_number_is_integer(encoded: &[u8]) -> bool {
    assert!(encoded.len() >= NUMBER_HEADER_BYTES);
    assert_eq!(encoded[0], TAG_NUMBER);
    let exp_bytes: [u8; 8] = encoded[2..NUMBER_HEADER_BYTES].try_into().unwrap();
    i64::from_le_bytes(exp_bytes) >= 0
}
```

---

## 3. Exact Data Structures & JSON Schema Representation

### 3.1 Compile-Time Constants (`crates/core/src/schema/mod.rs`)

```rust
/// Maximum nesting depth of a [`Schema`] tree.
pub const SCHEMA_DEPTH_MAX: usize = 32;
/// Maximum total field/element nodes inside one compiled [`Schema`].
pub const SCHEMA_RULES_MAX: usize = 1024;
/// Maximum allowed literal values inside a single `enum` constraint.
pub const SCHEMA_ENUM_VALUES_MAX: usize = 4096;
/// Default maximum violations retained per record before setting `truncated = true`.
pub const SCHEMA_VIOLATIONS_DEFAULT: usize = 32;
/// Hard ceiling on `SchemaOptions::max_violations_per_record`.
pub const SCHEMA_VIOLATIONS_MAX: usize = 1024;
/// Default maximum UTF-8 bytes retained for `FieldViolation::actual_value`.
pub const SCHEMA_VALUE_BYTES_DEFAULT: usize = 256;
/// Hard ceiling on `SchemaOptions::max_value_bytes`.
pub const SCHEMA_VALUE_BYTES_MAX: usize = 4096;
/// Maximum unique filesystem paths cached during one validation/query execution.
pub(crate) const FS_STAT_CACHE_MAX: usize = 65_536;
/// Maximum UTF-8 byte length of a URL, email, or filesystem path accepted by syntax validators.
pub(crate) const SYNTAX_VALUE_BYTES_MAX: usize = 4096;

const _: () = {
    assert!(SCHEMA_DEPTH_MAX > 0 && SCHEMA_DEPTH_MAX <= 64);
    assert!(SCHEMA_RULES_MAX > 0);
    assert!(SCHEMA_ENUM_VALUES_MAX > 0);
    assert!(SCHEMA_VIOLATIONS_DEFAULT > 0 && SCHEMA_VIOLATIONS_DEFAULT <= SCHEMA_VIOLATIONS_MAX);
    assert!(SCHEMA_VALUE_BYTES_DEFAULT > 0 && SCHEMA_VALUE_BYTES_DEFAULT <= SCHEMA_VALUE_BYTES_MAX);
    assert!(FS_STAT_CACHE_MAX > 0);
    assert!(SYNTAX_VALUE_BYTES_MAX > 0);
};
```

### 3.2 Schema Definition Types (`crates/core/src/schema/mod.rs`)

```rust
/// Declarative schema describing expected structure, data types, and value constraints for records.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schema {
    /// Root node specification (typically `SchemaType::Object`).
    #[serde(flatten)]
    pub root: FieldSchema,
}

/// Expected scalar, domain, or container type of a schema node.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaType {
    /// Accepts any non-null value (or null when `nullable` is true).
    #[default]
    Any,
    /// Must be `null`.
    Null,
    /// Must be a boolean.
    Bool,
    /// Must be any decimal number.
    Number,
    /// Must be a whole decimal number (`NumberKey::is_integer()`).
    Integer,
    /// Must be a string (see `SchemaOptions::strict_scalar_tags`).
    String,
    /// Must be a calendar date (`YYYY-MM-DD`).
    Date,
    /// Must be a civil time (`HH:MM[:SS[.fff]]`).
    Time,
    /// Must be a UTC/offset datetime.
    Datetime,
    /// Must be an IPv4 or IPv6 address.
    Ip,
    /// Must be an identifier scalar (`Event::Id`, or `Event::Text` when non-strict).
    Id,
    /// Must be a valid URL string.
    Url,
    /// Must be a valid email address string.
    Email,
    /// Must be a valid file path (and optionally exist as a file on disk).
    File,
    /// Must be a valid directory path (and optionally exist as a directory on disk).
    Directory,
    /// Must be a relation scalar (`Event::Relation`), optionally constrained to one target collection.
    Relation {
        /// When `Some(name)`, every relation value must target collection `name`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
    },
    /// Must be a JSON/record array, optionally validating each element and array length.
    Array,
    /// Must be a JSON/record object, optionally validating named child fields.
    Object,
    /// Must match at least one of the listed scalar/container types (flat union; nested `OneOf` rejected).
    OneOf(Vec<SchemaType>),
}

/// Optional numeric range bounds encoded as exact decimal tokens (parsed to `NumberKey` on compile).
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NumberConstraint {
    pub min: Option<String>,
    pub max: Option<String>,
    pub exclusive_min: Option<String>,
    pub exclusive_max: Option<String>,
}

/// Optional string length and regex constraints (char count = `str::chars().count()`).
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StringConstraint {
    pub non_empty: bool,
    pub min_chars: Option<u64>,
    pub max_chars: Option<u64>,
    pub pattern: Option<String>,
}

/// Optional array cardinality and element-uniqueness constraints.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ArrayConstraint {
    pub min_items: Option<u64>,
    pub max_items: Option<u64>,
    /// Require all elements within a single array instance to be distinct.
    pub unique_items: bool,
}

/// Per-field override for `File` and `Directory` validation depth.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathCheck {
    /// Validate path string syntax only (never touch the filesystem).
    SyntaxOnly,
    /// Validate path syntax AND verify the path exists on disk with matching kind (file vs directory).
    Exists,
}

/// Complete specification for one field, array element, or root node.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FieldSchema {
    /// Expected type for this node.
    #[serde(rename = "type")]
    pub kind: SchemaType,
    /// When `true` on an object property, absence of the key is a `MissingRequired` violation.
    pub required: bool,
    /// When `true`, `null` is accepted without error (bypassing type/value constraints).
    pub nullable: bool,
    /// When `true`, every non-null scalar occurrence at this path must be unique across records.
    pub unique: bool,
    /// Optional allow-list of exact scalar values (non-empty when `Some`).
    #[serde(rename = "enum", default, skip_serializing_if = "Option::is_none")]
    pub enum_values: Option<Vec<crate::Value>>,
    /// Numeric bounds (valid only when `kind` allows numbers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<NumberConstraint>,
    /// String length/regex constraints (valid only when `kind` allows string-like scalars).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub string: Option<StringConstraint>,
    /// Array length / uniqueness constraints (valid only when `kind == SchemaType::Array`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub array: Option<ArrayConstraint>,
    /// Element schema when `kind == SchemaType::Array`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Box<FieldSchema>>,
    /// Property schemas when `kind == SchemaType::Object`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub fields: std::collections::BTreeMap<String, FieldSchema>,
    /// When `false` on an `Object` node, any key absent from `fields` is an `UnexpectedField` violation.
    #[serde(default = "default_true")]
    pub additional_fields: bool,
    /// Per-field filesystem existence policy for `File` / `Directory` (overrides `SchemaOptions::check_filesystem`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_check: Option<PathCheck>,
}
```

#### Exact JSON Example (Must Deserialize Cleanly via `serde_json::from_str::<Schema>`)

```json
{
  "type": "object",
  "additional_fields": false,
  "fields": {
    "id": { "type": "id", "required": true, "unique": true },
    "title": {
      "type": "string",
      "required": true,
      "string": { "non_empty": true, "max_chars": 200 }
    },
    "year": {
      "type": "integer",
      "required": true,
      "number": { "min": "1400", "max": "2100" }
    },
    "status": {
      "type": "string",
      "required": true,
      "enum": ["draft", "published", "archived"]
    },
    "homepage": { "type": "url", "nullable": true },
    "contact": { "type": "email" },
    "source_file": { "type": "file", "path_check": "exists" },
    "asset_dir": { "type": "directory" },
    "author": { "type": { "relation": { "target": "people" } }, "required": true },
    "tags": {
      "type": "array",
      "array": { "min_items": 1, "unique_items": true },
      "items": { "type": "string", "string": { "non_empty": true } }
    },
    "contributors": {
      "type": "array",
      "items": {
        "type": "object",
        "fields": {
          "name": { "type": "string", "required": true },
          "email": { "type": "email" }
        }
      }
    }
  }
}
```

**Important Serde Note on `SchemaType::Relation` and `SchemaType::OneOf`:**
Because `SchemaType` has unit variants (`"string"`, `"url"`, ...) AND data variants (`Relation { target }`, `OneOf(Vec<SchemaType>)`), standard serde externally-tagged enum representation serializes/deserializes:
- Unit variants as strings: `"string"`, `"integer"`, `"url"`, `"email"`, `"file"`, `"directory"`, `"object"`, `"array"`, `"bool"`, `"number"`, `"date"`, `"time"`, `"datetime"`, `"ip"`, `"id"`, `"null"`, `"any"`.
- `Relation` as `{ "relation": { "target": "people" } }` or `{ "relation": {} }`.
- `OneOf` as `{ "one_of": ["string", "integer"] }`.
- **Ergonomic bonus rule (LOCKED):** Implement a small custom `Deserialize` helper on `SchemaType` so `"relation"` as a bare string ALSO deserializes to `SchemaType::Relation { target: None }`! (That way users can write `"type": "relation"` for untargeted relations and `"type": { "relation": { "target": "people" } }` when restricting the target.)

### 3.3 `Schema::compile()` Validation Rules (Fail-Fast at Compile Time)

`Schema::compile(&self) -> Result<CompiledSchema, Error>` MUST validate and pre-compile everything upfront so execution never encounters invalid schema definitions:
1. Depth check: nesting depth of `fields` / `items` must not exceed `SCHEMA_DEPTH_MAX` (32).
2. Total node count must not exceed `SCHEMA_RULES_MAX` (1024).
3. `SchemaType::OneOf(types)`:
   - Must contain at least 2 types.
   - Must NOT contain nested `OneOf` or `Any`.
   - Must NOT contain duplicate types.
   - Must NOT contain `Object` or `Array` alongside `fields`/`items` (container schemas cannot be combined inside `OneOf` — keep `OneOf` for scalar/null/untyped-container unions).
4. `SchemaType::Relation { target: Some(t) }`: reject empty `t`.
5. `enum_values`:
   - If `Some(vals)`: must be non-empty and `vals.len() <= SCHEMA_ENUM_VALUES_MAX`.
   - Every element MUST be a scalar (reject `Value::Array` / `Value::Object` / `Value::DatePeriod` / `Value::Cidr` / `Value::TemporalMacro`).
   - Pre-convert every enum value to a deduplicated `BTreeSet<ScalarKey>` (plus separate string set for non-strict `Text` vs typed-string matching).
6. `number`:
   - Only allowed if `kind` is `Number`, `Integer`, `Any`, or `OneOf` containing `Number`/`Integer`.
   - Parse `min`, `max`, `exclusive_min`, `exclusive_max` via `NumberKey::parse`.
   - Reject contradictory bounds (`min > max`, `exclusive_min >= max`, `min >= exclusive_max`, `exclusive_min >= exclusive_max`).
7. `string`:
   - Only allowed if `kind` is `String`, `Id`, `Url`, `Email`, `File`, `Directory`, `Any`, or `OneOf` containing one of those.
   - Reject `min_chars > max_chars`.
   - Pre-compile `pattern` via `regex::RegexBuilder::new(pat).size_limit(1 << 20).build()` (bounded NFA/DFA size limit, matching `query/regex.rs`!).
8. `array` / `items`:
   - Only allowed when `kind == SchemaType::Array`.
   - Reject `min_items > max_items`.
   - Reject `unique: true` on a child inside `items` when `items` is an `Object`? **LOCKED DECISION:** Allow `unique: true` only on top-level/nested object paths with **no** `Array` ancestor (reject `unique: true` inside `items` with `Error::InvalidSchema("unique constraint is not supported inside array items; use array.unique_items instead")`) — eliminates ambiguity between cross-record uniqueness and intra-array uniqueness!
9. `fields` / `additional_fields == false`:
   - Only allowed when `kind == SchemaType::Object`.
10. `path_check`:
    - Only allowed when `kind` is `File`, `Directory`, or `OneOf` containing `File`/`Directory`.
11. `required: true` on root node:
    - Ignored/harmless (a record always exists at root) — do not error.

### 3.4 Options, Results, Violations & Summary Types (`crates/core/src/schema/mod.rs`)

```rust
/// How schema validation interacts with query hit selection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaMode {
    /// Emit all query hits and attach a [`ValidationResult`] to each delivered hit.
    #[default]
    Annotate,
    /// Keep only query hits that satisfy the schema (`valid == true`).
    ValidOnly,
    /// Keep only query hits that fail the schema (`valid == false`), attaching their violations.
    InvalidOnly,
}

/// Which live records participate in `unique: true` duplicate detection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UniquenessScope {
    /// Check uniqueness across all live records in the collection.
    #[default]
    Collection,
    /// Check uniqueness only among live records matching the active query filter.
    QueryScope,
}

/// Execution options for standalone and query-integrated schema validation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaOptions {
    pub mode: SchemaMode,
    /// Enable Level 2 value/syntax/enum/range/uniqueness/relation checks (default: `true`).
    pub check_values: bool,
    /// Enable Level 2b local filesystem existence & kind checks for `File`/`Directory` (default: `false`).
    pub check_filesystem: bool,
    /// Base directory for resolving relative `File`/`Directory` paths when checking filesystem existence.
    pub fs_base_dir: Option<std::path::PathBuf>,
    /// Verify `Relation` values resolve to at least one live target record on `FileIndex` (default: `true`).
    pub check_relations: bool,
    /// Require exact loader-emitted scalar tags instead of accepting plain `Event::Text` (default: `false`).
    pub strict_scalar_tags: bool,
    /// Permit scanning records for unindexed fields or deep structural rules (default: `true`).
    pub allow_scan: bool,
    /// Scope for `unique: true` constraints (default: `UniquenessScope::Collection`).
    pub uniqueness_scope: UniquenessScope,
    /// Maximum violations reported per record (`1..=SCHEMA_VIOLATIONS_MAX`, default: `32`).
    pub max_violations_per_record: usize,
    /// Maximum UTF-8 bytes retained for `FieldViolation::actual_value` (`0..=SCHEMA_VALUE_BYTES_MAX`, default: `256`).
    pub max_value_bytes: usize,
}

impl Default for SchemaOptions {
    fn default() -> Self {
        Self {
            mode: SchemaMode::Annotate,
            check_values: true,
            check_filesystem: false,
            fs_base_dir: None,
            check_relations: true,
            strict_scalar_tags: false,
            allow_scan: true,
            uniqueness_scope: UniquenessScope::Collection,
            max_violations_per_record: SCHEMA_VIOLATIONS_DEFAULT,
            max_value_bytes: SCHEMA_VALUE_BYTES_DEFAULT,
        }
    }
}

/// Runtime scalar or container kind observed on a record value.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActualType {
    Null,
    Bool,
    Number,
    String,
    Date,
    Time,
    Datetime,
    Ip,
    Id,
    Url,
    Email,
    File,
    Directory,
    Relation,
    Array,
    Object,
}

/// Specific reason a field or element failed schema validation.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum ViolationKind {
    MissingRequired,
    NullNotAllowed,
    WrongType { expected: String, actual: ActualType },
    InvalidFormat { expected: String, reason: String },
    NotInEnum,
    NumberOutOfRange { constraint: String },
    StringLengthOutOfRange {
        actual_chars: u64,
        min: Option<u64>,
        max: Option<u64>,
    },
    PatternMismatch { pattern: String },
    ArrayLengthOutOfRange {
        actual_len: u64,
        min: Option<u64>,
        max: Option<u64>,
    },
    DuplicateArrayItem { index: u32 },
    DuplicateValue { occurrences: u64 },
    UnexpectedField,
    PathNotFound,
    PathWrongKind { expected: String, actual: String },
    PathIoError { message: String },
    DanglingRelation { collection: String, id: String },
    WrongRelationTarget { expected: String, actual: String },
}

/// One concrete schema violation on a record.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FieldViolation {
    /// Concrete path (resolved to `PathStep::Index(i)` for array elements when scanned;
    /// field path for index-only reports).
    #[serde(with = "path_string")]
    pub path: crate::Path,
    pub kind: ViolationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_value: Option<String>,
}

/// Structured validation result for one record.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ValidationResult {
    pub valid: bool,
    pub violations: Vec<FieldViolation>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

/// Execution strategy chosen for one schema rule.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationRoute {
    /// Proven via `FieldSegment.present` or tag-range binary search without iterating distinct values.
    IndexBitmap,
    /// Proven by checking distinct keys in `FlatFieldStore` (enum, syntax, range, integer, FS stat).
    IndexDictionary,
    /// Proven by checking posting cardinalities and merging dictionaries across segments.
    IndexUniqueness,
    /// Proven by resolving relation postings against target collection `FileCatalog`.
    IndexRelation,
    /// Proven via `SeenPathTrie` (no unexpected keys observed in collection).
    SeenPaths,
    /// Evaluated by streaming record traversal (`record_eval`).
    RecordScan,
}

/// Aggregate violation count for one compiled schema rule.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RuleSummary {
    #[serde(with = "path_string")]
    pub path: crate::Path,
    pub route: ValidationRoute,
    pub violating_records: u64,
}

/// Collection-wide or query-scoped aggregate validation report.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SchemaSummary {
    pub checked: u64,
    pub valid: u64,
    pub invalid: u64,
    pub by_rule: Vec<RuleSummary>,
    pub candidates_scanned: u64,
    pub files_opened: u64,
    pub fs_stats_performed: u64,
    pub elapsed_ns: u128,
}
```

**Invariants on `ValidationResult`:**
- `assert_eq!(result.valid, result.violations.is_empty());`
- `assert!(result.violations.len() <= options.max_violations_per_record);`
- `if result.truncated { assert!(!result.valid); }`
- `FieldViolation.actual_value` is always truncated on a valid UTF-8 char boundary (`<= options.max_value_bytes`) with `"..."` suffix when clipped (if `max_value_bytes == 0`, `actual_value` is always `None`).

---

## 4. Exact Level 2 Syntax & Filesystem Validation Rules (`crates/core/src/schema/syntax.rs`)

Zero ambiguity — implement these exact, deterministic, zero-dependency checks:

### 4.1 URL Validation (`validate_url(s: &str) -> Result<(), &'static str>`)
1. Must be non-empty and `s.len() <= SYNTAX_VALUE_BYTES_MAX`.
2. Must not contain ASCII control characters (`b <= 0x1F || b == 0x7F`) or ASCII whitespace (`' '`, `'\t'`, `'\r'`, `'\n'`).
3. Must contain `':'` separating `scheme` and `rest`:
   - `scheme` must be non-empty, start with ASCII alphabetic (`is_ascii_alphabetic()`), and every remaining byte must satisfy `b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')` (RFC 3986 §3.1).
4. If `rest` starts with `"//"`:
   - Extract `authority` up to the first `'/'`, `'?'`, or `'#'` (or end of `rest`).
   - Strip optional `userinfo@` (if `'@'` present, `userinfo` must not be empty if empty-check? Actually empty userinfo before `@` is rare; require host after `@` to be non-empty).
   - Extract `host` and optional `:port`:
     - If host starts with `'['`: must contain closing `']'`, inner text must parse via `std::net::Ipv6Addr::from_str`; optional `:port` after `']'` must parse as `u16`.
     - Else split on last `':'`: if right side is non-empty, it must parse as `u16`; host on left must be non-empty and contain only RFC 3986 reg-name chars (`b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'%')`), not start or end with `'.'` (Wait: trailing dot for FQDN is valid in DNS, so reject `".."` empty labels instead, and reject leading `'.'` or `'-'`).
   - For `"http"` / `"https"` / `"ws"` / `"wss"` / `"ftp"` (case-insensitive): `rest` MUST start with `"//"` and `host` MUST be non-empty!
5. For non-authority schemes (`mailto:`, `urn:`, `file:`, `data:`, etc.): `rest` must be non-empty.
6. Percent-encoding check: every `'%'` must be followed by two ASCII hex digits (`is_ascii_hexdigit()`).

### 4.2 Email Validation (`validate_email(s: &str) -> Result<(), &'static str>`)
1. Must be non-empty and `s.len() <= 254` (RFC 5321 maximum path length).
2. Must not contain ASCII whitespace or control chars (`b <= 0x20 || b == 0x7F`).
3. Must contain **exactly one** `'@'` separating `(local, domain)`:
   - `local`: length `1..=64`; must not start or end with `'.'`; must not contain `".."`; every byte must be ASCII alphanumeric or one of `!#$%&'*+-/=?^_`{|}~.` (RFC 5322 `atext` + dot).
   - `domain`: length `1..=253`; must contain at least one `'.'` (reject bare `@localhost` so typos like `user@gmail` are caught!); split on `'.'` into labels:
     - Every label must have length `1..=63`.
     - Must not start or end with `'-'`.
     - Every byte must be ASCII alphanumeric or `'-'`.
     - Final TLD label must be at least 2 bytes and not all ASCII digits.

### 4.3 Path Syntax Validation (`validate_path_syntax(s: &str) -> Result<(), &'static str>`)
Applies to both `File` and `Directory`:
1. Must be non-empty and `s.len() <= SYNTAX_VALUE_BYTES_MAX`.
2. Must not contain NUL (`'\0'`) or ASCII control characters (`'\r'`, `'\n'`, `0x01..=0x1F`, `0x7F`).
3. Must not be purely whitespace (`s.trim().is_empty()` -> error).
4. For `File` specifically: must NOT end with a trailing directory separator (`'/'` or `'\\'`), and must not be `"."` or `".."`.

### 4.4 Filesystem Existence Check (`FsStatCache` in `crates/core/src/schema/syntax.rs`)
```rust
/// Cached result of one local filesystem `metadata` probe.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum FsStatus {
    File,
    Directory,
    Other,
    NotFound,
    IoError(String),
}
```
- `FsStatCache` holds:
  - `base_dir: Option<PathBuf>` (resolved once before evaluation: `options.fs_base_dir.clone().or_else(|| loader_root.map(Path::to_path_buf))`)
  - `entries: HashMap<Box<str>, FsStatus>` (capped at `FS_STAT_CACHE_MAX = 65_536`; once full, probes directly without inserting so memory stays strictly bounded!)
  - `stats_performed: u64` (returned in `SchemaSummary.fs_stats_performed`)
- Resolution rule:
  - `let candidate = std::path::Path::new(raw);`
  - `let resolved = if candidate.is_absolute() { Cow::Borrowed(candidate) } else if let Some(base) = &self.base_dir { Cow::Owned(base.join(candidate)) } else { Cow::Borrowed(candidate) };`
  - Call `std::fs::metadata(&resolved)` (follows symlinks, so a symlink to an existing file passes `File` and a symlink to an existing directory passes `Directory`!).
  - Map:
    - `Ok(meta) if meta.is_file()` -> `FsStatus::File`
    - `Ok(meta) if meta.is_dir()` -> `FsStatus::Directory`
    - `Ok(_)` -> `FsStatus::Other`
    - `Err(e) if e.kind() == io::ErrorKind::NotFound` -> `FsStatus::NotFound`
    - `Err(e)` -> `FsStatus::IoError(e.to_string())`
- Violation mapping:
  - Expected `File`: `FsStatus::File` -> ok; `NotFound` -> `ViolationKind::PathNotFound`; `Directory` -> `PathWrongKind { expected: "file", actual: "directory" }`; `Other` -> `PathWrongKind { expected: "file", actual: "other" }`; `IoError(msg)` -> `PathIoError { message: msg }`.
  - Expected `Directory`: `FsStatus::Directory` -> ok; `NotFound` -> `ViolationKind::PathNotFound`; `File` -> `PathWrongKind { expected: "directory", actual: "file" }`; `Other` -> `PathWrongKind { expected: "directory", actual: "other" }`; `IoError(msg)` -> `PathIoError { message: msg }`.

### 4.5 Temporal / IP Fallback Syntax (when `strict_scalar_tags == false`)
When a plain `Event::Text(s)` (or `TAG_STRING`) is checked against:
- `SchemaType::Date` -> `crate::DateKey::parse(s).is_some()`
- `SchemaType::Time` -> `crate::TimeKey::parse(s).is_some()`
- `SchemaType::Datetime` -> `crate::DatetimeKey::parse(s).is_some()`
- `SchemaType::Ip` -> `crate::IpKey::parse(s).is_some()`

If `parse` returns `None`, emit `ViolationKind::InvalidFormat { expected: "date"|"time"|"datetime"|"ip", reason: "invalid syntax" }`.
(Note: when `strict_scalar_tags == true`, `Event::Text` fails as `ViolationKind::WrongType { expected, actual: ActualType::String }`!)

---

## 5. Index-vs-Scan Planning Matrix (`crates/core/src/schema/plan.rs`)

A `CompiledSchema` flattens the root `FieldSchema` tree into an ordered `Vec<CompiledRule>` (each rule has a deterministic `rule_id: usize`, a `path: Path`, and a `RuleCheck`).

### 5.1 Flattening Rules

Walk the `Schema` tree from root (`Path::default()`):
1. At an `Object { fields, additional_fields }` node at path `P`:
   - If `P` is non-empty: emit a **Type/Shape check** on `P` (`required`, `nullable`, must be `Object` when present).
   - If `!additional_fields`: emit a **StrictObjectKeys check** on `P` with `allowed_keys: BTreeSet<Box<str>>`.
   - For each `(key, child)` in `fields` (BTreeMap order = deterministic!):
     - Recurse at `P.push(PathStep::Key(key))`.
2. At an `Array { items, array }` node at path `P`:
   - Emit a **Type/Shape check** on `P` (`required`, `nullable`, must be `Array` when present).
   - If `array.is_some()` (`min_items`, `max_items`, `unique_items`): emit an **ArrayConstraint check** on `P`.
   - If `items` is `Some(item_schema)`:
     - Emit an **ArrayItems check** on `P` (always `ValidationRoute::RecordScan` — see §5.3!).
3. At any scalar / `OneOf` / `Any` / `Relation` node at path `P`:
   - If `required`: emit a **Presence check** on `P`.
   - Emit a **ScalarTypeAndValue check** on `P` (type, nullability, format, enum, number bounds, string bounds, filesystem check, relation target check).
   - If `unique`: emit a **Uniqueness check** on `P`.

### 5.2 Exact Route Classification Matrix (Zero Ambiguity)

For a collection with `segment_count = segments.len()` and covering field index lookup `covering_field(&path) -> Option<&FieldIndex>` (requires `index.info.covered_segments as usize == segment_count` AND `index.info.target == IndexTarget::Field(path)`):

| Rule Kind | Condition for Index Route | Chosen Route | When `RecordScan` Is Required |
| --- | --- | --- | --- |
| **Presence (`required`)** | `covering_field(P)` exists AND `!field.is_multivalued()` (Wait: if `P` has no array ancestor, `!repeated_targets` guarantees `FieldSegment.present` tracks exact key presence even if `P` itself is a terminal array! Check `!field.repeated_targets()` — expose `pub(crate) fn has_repeated_targets(&self) -> bool` on `FieldIndex`!) | `IndexBitmap` | `P` is not indexed, OR `P` has an implicit array ancestor (`repeated_targets == true`) |
| **Object shape (`P` must be Object)** | `covering_field(P)` exists AND `!field.has_repeated_targets()` AND `!field.has_terminal_array` | `IndexBitmap` (allowed tags: `TAG_EMPTY_OBJECT`, `TAG_NON_EMPTY_OBJECT`, plus `TAG_NULL` if `nullable`) | `P` is not indexed, OR `P` is root (root has no `FieldIndex`), OR `repeated_targets` |
| **Array shape (`P` must be Array)** | `covering_field(P)` exists AND `!field.has_repeated_targets()` | `IndexBitmap` (direct plane slots `slot < ELEMENT_BASE` must only have `TAG_EMPTY_ARRAY`, `TAG_NON_EMPTY_ARRAY`, plus `TAG_NULL` if `nullable`) | `P` is not indexed or `repeated_targets` |
| **Array length (0/1 shape only)** | `min_items <= 1 && max_items.is_none()` AND `!unique_items` AND `covering_field(P)` exists AND `!field.has_repeated_targets()` | `IndexBitmap` (`min_items == 1` rejects `TAG_EMPTY_ARRAY`) | Any `min_items >= 2`, any `max_items`, `unique_items == true`, or unindexed `P` -> `RecordScan` |
| **Array items (`items: Some(...)`)** | Never index-only (see §5.3) | `RecordScan` | Always `RecordScan` (note: the parent `Array` shape rule and `min_items <= 1` rule still run via `IndexBitmap` first!) |
| **Scalar type check only (`!check_values` or pure type without format/bounds/enum)** | `covering_field(P)` exists AND `!field.has_repeated_targets()` | `IndexBitmap` (disallowed tag ranges; check direct plane only!) | `P` not indexed or `repeated_targets` |
| **Scalar value checks (enum, integer, number bounds, string length/regex, URL/Email/File/Dir syntax, FS stat, non-strict temporal/IP parse)** | `covering_field(P)` exists AND `!field.has_repeated_targets()` | `IndexDictionary` (validate each distinct key `K` in `FlatFieldStore` once; union postings of failing keys!) | `P` not indexed or `repeated_targets` |
| **Uniqueness (`unique: true`)** | `covering_field(P)` exists AND `!field.has_repeated_targets()` AND `!field.has_terminal_array` | `IndexUniqueness` (check `posting` live count > 1 within segment + k-way cross-segment merge) | `P` not indexed, `has_terminal_array`, or `repeated_targets` |
| **Relation target existence (`check_relations == true`)** | `covering_field(P)` exists AND `!field.has_repeated_targets()` AND executing on `FileIndex` | `IndexRelation` (check each distinct `(target, id)` in `TAG_RELATION` against `index.collection_by_id(target_col).catalog.rows_for_id(id)` with live structured check!) | `P` not indexed or not on `FileIndex` |
| **Strict object keys (`additional_fields: false`)** | Collection's `SeenPathTrie` is **complete** (`auto_fts == true` AND `!seen_paths.has_overflow()` — verify `dynamic_count == 0 && nodes.len() <= SEEN_PATHS_MAX`) AND every seen child key under `P` is in `allowed_keys`! | `SeenPaths` (0 violations proven!) | `auto_fts == false`, OR `SeenPathTrie` overflowed, OR at least one unexpected child key WAS seen in `SeenPathTrie` (then `RecordScan` is needed to find *which* records contain that unexpected key!) |
| **Nested `Array<Object>` / `Array<Array>`** | Never index-only | `RecordScan` | Always `RecordScan` |

### 5.3 LOCKED RULE — Why `Array` `items` Always Uses `ValidationRoute::RecordScan`

In `crates/core/src/storage/walk.rs:295-301`, `emit_container_shape` intentionally flattens nested arrays onto the element plane (`ELEMENT_BASE + slot`) without emitting `TAG_EMPTY_ARRAY` or `TAG_NON_EMPTY_ARRAY` on the element plane (`if object || mode == Mode::Direct`). Consequently:
- `tags: [["a"]]` produces the exact same `FlatFieldStore` entries as `tags: ["a"]`.
- `tags: [[]]` produces direct-plane `TAG_NON_EMPTY_ARRAY` with zero element-plane entries.
- Per-element object constraints (e.g. `contributors[*]` each requiring both `name` and `email`) cannot be verified from flattened postings.

Therefore, **do NOT modify `walk.rs`**. Instead:
1. The `Array` node's own **presence** (`required`), **shape** (`TAG_EMPTY_ARRAY | TAG_NON_EMPTY_ARRAY` on the direct plane), and **`min_items == 1`** (`!TAG_EMPTY_ARRAY`) rules ARE index-accelerated (`IndexBitmap`), immediately filtering out non-arrays and empty arrays at index speed!
2. Any **`items: Some(...)`** check, **`min_items >= 2`**, **`max_items`**, or **`unique_items`** check MUST route to **`ValidationRoute::RecordScan`**!
3. This guarantees 100% soundness (nested arrays like `[["a"]]` and `[[]]` are caught reliably) and 100% exact parity with `record_eval`, with zero changes to existing index storage semantics.

---

## 6. Exact Index Evaluation Algorithms (`crates/core/src/schema/index_eval.rs`)

All index evaluations operate per-segment (`seg_idx in 0..segment_count`) and respect:
- Live mask (tombstones subtracted: `live_slots = all(count) \ tombstones[seg_idx]`, or intersected with `query_mask[seg_idx]` when scoped!).
- Cooperative cancellation (`cancel.check_stride(i)?`).

### 6.1 Segment Fast-Skip Optimization (Zero Dictionary Scan!)
Before iterating keys in `FlatFieldStore` for a segment `seg`:
1. If `seg.count == 0` or `scope_mask.is_empty()`: skip segment (0 violations).
2. For a **pure type check** (no Level 2 value/syntax/enum/range/FS checks, or when `strict_scalar_tags == true` and expected type is a single pre-validated native tag `T` like `TAG_BOOL`, `TAG_DATE`, `TAG_TIME`, `TAG_DATETIME`, `TAG_IP_V4|TAG_IP_V6`, `TAG_NULL`):
   - Check `store.len() == 0` -> 0 type violations.
   - Check `first_tag = store.first_key_tag()`, `last_tag = store.last_key_tag()` (add two 3-line O(1) helpers on `FlatFieldStore`!).
   - If `first_tag >= min_allowed_tag && last_tag <= max_allowed_tag` and no disallowed tag lies in `first_tag..=last_tag` (and `!seg.has_terminal_array`):
     - **Entire segment passes in O(1) (~2 ns) without scanning a single key!**

### 6.2 Presence Check (`required: true`)
For each segment `seg`:
- If `seg.present.is_none()`: 0 violations (all slots in segment are present!).
- Else `present = seg.present.as_deref().unwrap()`:
  - `let mut missing = scope_mask.clone();`
  - `missing.subtract(present);`
  - `violators[seg_idx] = missing;`


### Approved nested required-field rule

For a required path of length at least two, intersect the candidate slots with the
immediate parent's direct-plane TAG_EMPTY_OBJECT and TAG_NON_EMPTY_OBJECT postings
before subtracting the child's presence bitmap. Both field indexes must cover the
collection. The parent must have neither repeated targets nor terminal arrays.
If the parent shape cannot be proven this way, route the nested required check to
RecordScan and return Error::SchemaRequiresScan when allow_scan is false.

### 6.3 Type + Value Check (`IndexBitmap` / `IndexDictionary`)
For each segment `seg`:
- Iterate `(key_bytes, posting_bytes)` in `seg.store.as_flat().raw_range((Unbounded, Unbounded))` (or only disallowed/relevant tag slices via `raw_range` when `check_values == false`!):
  - Check `check_encoded_key(key_bytes, &rule, &options, &mut fs_cache, &seg.relation_targets)` -> `Option<ViolationKind>`:
    1. Extract `tag = key_bytes[0]`.
    2. If `tag == TAG_NULL`:
       - If `rule.nullable || rule.accepts_null()`: `None` (valid).
       - Else: `Some(ViolationKind::NullNotAllowed)`.
    3. Check if `tag` is an allowed wire tag for `rule.kind` (respecting `options.strict_scalar_tags`):
       - If NOT allowed: return `Some(ViolationKind::WrongType { expected, actual: actual_type_from_tag(tag) })`.
    4. If `!options.check_values`: return `None` (Level 1 passed!).
    5. Run Level 2 checks on `key_bytes`:
       - `Integer`: if `tag == TAG_NUMBER && !flat::encoded_number_is_integer(key_bytes)` -> `Some(ViolationKind::WrongType { expected: "integer", actual: ActualType::Number })`.
       - `NumberConstraint`: decode `NumberKey` and check `min`/`max`/`exclusive_min`/`exclusive_max` -> `Some(ViolationKind::NumberOutOfRange { .. })`.
       - `Date`/`Time`/`Datetime`/`Ip` with `tag == TAG_STRING` (only reachable when `!strict_scalar_tags`): decode `&str`, call `DateKey::parse`/`TimeKey::parse`/`DatetimeKey::parse`/`IpKey::parse` -> `Some(ViolationKind::InvalidFormat { .. })`.
       - `Url`/`Email`/`File`/`Directory`: decode `&str` (`&key_bytes[1..]`), call `syntax::validate_url` / `validate_email` / `validate_path_syntax` -> `Some(ViolationKind::InvalidFormat { .. })`.
       - Filesystem check (if `File`/`Directory` and effective `PathCheck::Exists`): call `fs_cache.check(s, is_dir)` -> `PathNotFound` / `PathWrongKind` / `PathIoError`.
       - `StringConstraint`: decode `&str` (`&key_bytes[1..]`), check `non_empty`, `min_chars`, `max_chars` (using `s.chars().count() as u64`), and compiled `Regex::is_match(s)` -> `StringLengthOutOfRange` / `PatternMismatch`.
       - `enum_values`: check membership in `compiled_rule.enum_keys` (when `!strict_scalar_tags`, compare typed-string keys `TAG_ID..=TAG_DIRECTORY` by text against string enum entries too!) -> `Some(ViolationKind::NotInEnum)`.
       - `Relation { target: Some(expected) }`: resolve `actual = seg.relation_targets.name(target_id)` -> if `actual != expected`, `Some(ViolationKind::WrongRelationTarget { .. })`.
  - If `check_encoded_key` returns `Some(_)`:
    - Decode direct-plane slots from `posting_bytes` (ignore `slot >= ELEMENT_BASE` for non-array scalar rules!), intersect with `scope_mask`, and union into `violators[seg_idx]`.

**Subtlety — Single-Value Multivalued Handling:**
If a field has `direct_strings` / `is_multivalued` due to a terminal array (`tags: ["a"]`), direct-plane slots have `TAG_NON_EMPTY_ARRAY` (`slot < ELEMENT_BASE`), NOT `TAG_STRING` (`slot >= ELEMENT_BASE`). By ignoring `slot >= ELEMENT_BASE` when evaluating a scalar rule on `P`, `tags: ["a"]` cleanly sees `TAG_NON_EMPTY_ARRAY` on the direct plane and reports `WrongType { expected: "string", actual: ActualType::Array }`!

### 6.4 Uniqueness Check (`IndexUniqueness`)
Find all live records whose non-null scalar value at `P` appears in `>= 2` live records across the `uniqueness_scope` (`Collection` or `QueryScope`):
1. Build per-segment live masks `scope_masks: Vec<Slots>` (tombstones subtracted; intersected with query filter hits if `QueryScope`).
2. **Single-segment fast path (`segments.len() == 1`):**
   - Scan `store.raw_range((Unbounded, Unbounded))`:
   - Skip `TAG_NULL`, `TAG_EMPTY_ARRAY`, `TAG_NON_EMPTY_ARRAY`, `TAG_EMPTY_OBJECT`, `TAG_NON_EMPTY_OBJECT`.
   - Fast skip: if `posting[0] == POSTING_ONE` (1 byte check!), cardinality is at most 1 -> **skip immediately!**
   - Otherwise decode `slots`, mask to direct plane, intersect with `scope_masks[0]`.
   - If `slots.len() >= 2`: union `slots` into `violators[0]`!
3. **Multi-segment path (`segments.len() > 1`):**
   - Run a min-heap k-way merge across all segments' flat stores (ordered by canonical comparison key: normalize `TAG_ID..=TAG_DIRECTORY` to `TAG_STRING` when `!strict_scalar_tags` so `"abc"` as `Text` and `"abc"` as `Id` are compared consistently with `strict_scalar_tags`! Wait — **LOCKED DECISION:** for `TAG_RELATION`, compare by `(collection_name, id)` across segments using each segment's `relation_targets.name(target)`!).
   - For each equal-key group across segments:
     - Collect `(seg_idx, live_slots)` where `live_slots = direct_slots ∩ scope_masks[seg_idx]` is non-empty.
     - Sum `total = sum(live_slots.len())`.
     - If `total >= 2`: for each `(seg_idx, live_slots)` in the group, union `live_slots` into `violators[seg_idx]`!
   - **Zero record reads, O(total distinct keys × log(segments))!**
4. **Per-hit occurrence count during Stage 4 report generation:**
   - When building `ViolationKind::DuplicateValue { occurrences }` for a delivered violating `(seg_idx, slot)`:
   - Read the key via `seg.forward_keys(slot)` and probe `get_raw` across all segments, summing live direct-plane counts -> exact `occurrences` in O(segments × log K) without storing a giant per-slot count map!

### 6.5 Relation Integrity Check (`IndexRelation`, `FileIndex` only)
When `options.check_relations == true` and a field has `SchemaType::Relation { .. }`:
- For each segment `seg` with `seg.domain_flags & DOMAIN_RELATION != 0`:
  - Cache resolved target `Option<&FileCollection<L>>` per local `target_id in 0..seg.relation_targets.len()`.
  - Iterate `TAG_RELATION` entries in `seg.store`:
    - Decode `(target_id, id)`.
    - If target collection is missing in `FileIndex` -> dangling!
    - Else call `target_col.catalog.rows_for_id(id)` and check if ANY returned ordinal is live and `!is_raw_fallback` (`!tombstones.is_deleted(handle) && !raw_fallback.contains(slot)`).
    - If none live -> union direct-plane slots (intersected with `scope_mask`) into `violators[seg_idx]`!

### 6.6 Strict Object Keys (`additional_fields: false`, `SeenPaths`)
1. Expose on `SeenPathTrie` (`crates/core/src/storage/paths.rs`):
   ```rust
   /// True when every observed path fit within trie caps (no dynamic overflow or node cap hit).
   pub(crate) fn is_complete(&self) -> bool {
       self.dynamic_count == 0 && !self.capped
   }
   ```
   (Add `capped: bool` field to `SeenPathTrie`, set to `true` whenever `self.nodes.len() > SEEN_PATHS_MAX` drops a node; preserve across `SeenCheckpoint` / `rollback` / `merge`! Persist or note: for persisted collections, `manifest.bin` stores `seen_paths: Vec<Path>` — only set `seen_paths_complete = true` when `auto_fts == true && seen.len() < SEEN_PATHS_MAX` AND no dynamic node existed. **EVEN SIMPLER & 100% SOUND (LOCKED):** On `Collection` / `FileCollection`, check `seen_paths` completeness ONLY when `settings.auto_fts && !seen_paths_overflowed` — for persisted manifests without a persisted overflow flag, treat `seen_paths.len() < SEEN_PATHS_MAX`? NO! If a collection had 129 children on one object, `seen_paths.len()` could be 128 (`< 4096`) even though it overflowed! Therefore:
   - In-memory `Collection` tracks `seen_paths_complete: bool` directly from `SeenPathTrie`.
   - For `FileCollection`: when `auto_fts == true` and opened from disk without a persisted `seen_paths_complete` bit, `additional_fields: false` conservatively uses `ValidationRoute::RecordScan` unless we know it's complete in memory. **Wait — no manifest version bump needed, 100% sound, zero false negatives!**)
2. When `seen_paths_complete == true`:
   - Inspect all paths in `seen_paths` whose prefix is `P` with one more `PathStep::Key(child)`.
   - If EVERY such `child` is in `allowed_keys`: route = `ValidationRoute::SeenPaths` (0 violations, 0 scans!).
   - If ANY `child` is NOT in `allowed_keys`: route = `ValidationRoute::RecordScan` (so we find the exact records containing that unexpected key!).

---

## 7. Exact Streaming Record Validator (`crates/core/src/schema/record_eval.rs`)

Walks `&dyn Record` directly with zero DOM allocation (bounded by `crate::model::record::DEPTH_MAX` and `SCHEMA_DEPTH_MAX`), producing `Vec<FieldViolation>` bounded by `options.max_violations_per_record`:

1. **Function signature:**
   ```rust
   pub(crate) fn validate_record(
       record: &dyn Record,
       schema: &CompiledSchema,
       options: &SchemaOptions,
       fs_cache: &mut FsStatCache,
       relations: Option<&dyn RelationLookup>,
       only_scan_rules: Option<&[bool]>,
       out: &mut ValidationCollector,
   ) -> Result<(), Error>
   ```
   - `RelationLookup` is a tiny internal trait (`fn target_exists(&self, collection: &str, id: &str) -> bool`) implemented for `&FileIndex<L>` (and `None` for standalone `Collection`/`FileCollection`).
   - `ValidationCollector` holds `violations: Vec<FieldViolation>`, `truncated: bool`, `max_violations: usize`, `max_value_bytes: usize`, and helper `push(path, kind, actual_value)` which stops recording and sets `truncated = true` once `violations.len() == max_violations`.
   - When `only_scan_rules` is `Some(mask)`, skip rules already proven by `index_eval` (avoiding duplicate work and duplicate violations!).
2. **Object validation:**
   - Maintain a local `seen_required: Vec<bool>` (length = number of required properties on this `Object` node).
   - On each `Event::Field(key, child)`:
     - Look up `key` in `node.fields`.
     - If found: mark `seen_required[req_idx] = true`, push `PathStep::Key(key)` onto `path_buf`, recurse into `child`, pop.
     - If not found and `!node.additional_fields`: push `FieldViolation { path: path_buf + Key(key), kind: ViolationKind::UnexpectedField, actual_value: None }`.
     - If not found and `node.additional_fields`: skip `child` without reading it!
   - After `record.read` completes: for every unmarked required property, push `FieldViolation { path: path_buf + Key(req_key), kind: ViolationKind::MissingRequired, actual_value: None }`.
3. **Array validation:**
   - Track `len: u64 = 0`.
   - If `array.unique_items`: maintain `seen_items: HashSet<ScalarKey>` (for scalar elements) or `Vec<Value>` (for container elements, capped at 1024 items). On duplicate at `index`, push `ViolationKind::DuplicateArrayItem { index }`.
   - On each `Event::Element(child)`:
     - If `node.items` is `Some(item_schema)`: push `PathStep::Index(len as u32)`, recurse into `child`, pop.
     - `len += 1`.
   - After `record.read` completes: check `min_items` and `max_items` -> push `ViolationKind::ArrayLengthOutOfRange`.
4. **Scalar validation:**
   - Reuses the exact same `check_event(event, node, options, fs_cache, relations)` logic as `index_eval`'s `check_encoded_key`!
   - Formats bounded `actual_value` preview (truncated at UTF-8 char boundary to `options.max_value_bytes`) when emitting any violation!
5. **Short-circuit mode for `ValidOnly` / `InvalidOnly` filtering during Stage 2 scan:**
   - Provide `record_has_violation(...) -> Result<bool, Error>` which stops reading as soon as the **first** violation is found (`ControlFlow::Break(())`), avoiding walking remaining fields of an already-invalid record!

---

## 8. Integration with Query Pipelines & Result Delivery

### 8.1 Resident `Collection` (`crates/core/src/query/execute.rs` & `mod.rs`)
- Add `pub validation: Option<crate::ValidationResult>` to `Hit<'a, R>`.
  - Update every existing `Hit { ... }` literal in `crates/core` (add `validation: None`).
- Add to `CollectionQuery`:
  ```rust
  pub fn schema(
      mut self,
      schema: &'q crate::CompiledSchema,
      options: crate::SchemaOptions,
  ) -> Self
  ```
- Execution in `Collection::execute_inner`:
  - When `schema` is `None`: unchanged!
  - When `schema` is `Some((compiled, options))`:
    1. Compile `SchemaPlan` against `&self.indexes` and `self.seen_paths_complete`. Enforce `options.allow_scan`.
    2. Compute index-backed violation bitmaps (`index_eval`) across all segments (for `Annotate` mode, compute `IndexUniqueness` if any `unique: true` rule exists; for all other rules in `Annotate` mode, evaluate directly on the delivered page hits!).
    3. For `ValidOnly`:
       - Subtract index-proven `invalid_slots` from query `SegmentHits` BEFORE sorting/paginating.
       - If any `RecordScan` rule exists, filter surviving ordinals via `record_has_violation == false`.
       - Attach `Some(ValidationResult::valid())` to each emitted `Hit`.
    4. For `InvalidOnly`:
       - Any query hit in index-proven `invalid_slots` is immediately kept.
       - Any remaining query hit (only if `RecordScan` rules exist) is kept iff `record_has_violation == true`.
       - Sort & paginate kept hits; attach full `ValidationResult` to each emitted `Hit`!
    5. For `Annotate`:
       - Run normal query, sort, and paginate.
       - For each emitted `Hit`, build `ValidationResult` (combining any `IndexUniqueness` hit with `validate_record` on that single resident record).
- Add standalone summary method on `Collection`:
  ```rust
  pub fn validate(
      &self,
      schema: &crate::CompiledSchema,
      options: &crate::SchemaOptions,
      query: Option<&Query<'_>>,
  ) -> Result<crate::SchemaSummary, Error>
  ```

### 8.2 File-Backed `FileCollection` & `FileIndex` (`crates/core/src/query/request.rs`, `pipeline.rs`, `files.rs`, `relation.rs`, `multi.rs`)

- Add `pub validation: Option<crate::ValidationResult>` to:
  - `FileResult<'a, 'b>` (`crates/core/src/ingestion/files/delivery.rs`)
  - `OwnedFileResult` (`crates/core/src/ingestion/files/delivery.rs`) — copied in `OwnedFileResult::from_borrowed`!
- Add `SchemaRequest` to `FileQueryConfig` (`crates/core/src/query/request.rs`):
  ```rust
  #[derive(Clone)]
  pub(crate) struct SchemaRequest {
      pub(crate) schema: Arc<crate::CompiledSchema>,
      pub(crate) options: crate::SchemaOptions,
  }
  ```
  Plus `pub(crate) schema: Option<SchemaRequest>` on `FileQueryConfig` (default `None`; preserved in `into_count_only` when `mode != Annotate` because `ValidOnly`/`InvalidOnly` changes `count()`! Cleared in `into_count_only` when `mode == Annotate` because `Annotate` never changes `total`!).
  **CRITICAL INVARIANT:** `FileQuery::count()` with `SchemaMode::ValidOnly` or `InvalidOnly` MUST return the exact count of valid/invalid matches!
- Add builder methods to `FileQuery`, `IndexQuery`, and `MultiIndexQuery`:
  ```rust
  pub fn schema(mut self, schema: Arc<crate::CompiledSchema>, options: crate::SchemaOptions) -> Self
  pub fn schema_opt(mut self, schema: Option<(Arc<crate::CompiledSchema>, crate::SchemaOptions)>) -> Self
  ```
  And on `MultiIndexQuery`, ALSO support per-collection schemas:
  ```rust
  pub fn schemas(
      mut self,
      schemas: std::collections::BTreeMap<String, Arc<crate::CompiledSchema>>,
      options: crate::SchemaOptions,
  ) -> Self
  ```
  (Collections without an entry in `schemas` pass through unmodified with `validation: None`!)

- **Exact 4-Stage Pipeline Integration (`pipeline.rs` + `files.rs`):**
  1. **Stage 1 (Prepare & Plan):**
     - If `config.schema` is `Some(req)`:
       - Resolve `effective_fs_base_dir = req.options.fs_base_dir.clone().or_else(|| col.loader.metadata_root().map(Path::to_path_buf))`.
       - Compile `SchemaPlan` against `col.indexes`, `col.catalog`, and (in `execute_indexed`) `Some(index)` for relation checks.
       - Enforce `req.options.allow_scan` immediately (fail fast with `Error::SchemaRequiresScan`).
       - Determine if delivery needs decoded records (`needs_record_for_validation`):
         - `false` if `req.options.mode == SchemaMode::ValidOnly` (every delivered hit is guaranteed `valid: true, violations: []`!).
         - `false` if ALL rules in `SchemaPlan` are index-backed (Stage 4 uses O(1) `FieldIndex::forward_value(segment, slot)` with **zero disk reads** even for `FileDelivery::Locator`!).
         - `true` if `mode` is `Annotate` or `InvalidOnly` AND at least one rule is `RecordScan`!
       - Upgrade `internal` delivery to `Record` / `BytesAndRecord` when `needs_record_for_validation` is `true` (identical to `evidence_delivery()`!).
  2. **Stage 2 (Filter & Partition):**
     - If `mode` is `ValidOnly` or `InvalidOnly`:
       - Run `index_eval` over query candidate `SegmentHits` -> produces per-rule `rule_violators: Vec<Vec<Slots>>` and combined `index_invalid: Vec<Slots>`.
       - **For `ValidOnly`:**
         - Subtract `index_invalid[seg]` from `hits[seg].slots` BEFORE scanning!
         - If `plan.has_scan_rules()`: pass `schema_scan` into `scan_stage` so `scan_stage` checks surviving candidates via `record_has_violation == false`!
       - **For `InvalidOnly`:**
         - Partition `hits[seg].slots` into:
           - `proven_invalid = hits[seg].slots ∩ index_invalid[seg]` (already confirmed invalid — **skip Stage 2 scan!**)
           - `uncertain = hits[seg].slots \ index_invalid[seg]`
         - If `plan.has_scan_rules()` and `uncertain` is non-empty: scan ONLY `uncertain` via `record_has_violation == true`, then union confirmed scan-invalid slots back with `proven_invalid`!
         - If `!plan.has_scan_rules()`: final `hits = proven_invalid` (0 records scanned!).
     - If `mode == Annotate`:
       - Do NOT run full-collection `index_eval` during Stage 2 except:
         - If any rule is `IndexUniqueness`: compute `IndexUniqueness` once (O(K) dictionary pass) so each delivered hit gets accurate duplicate detection!
         - For all other rules: evaluate on the delivered page hits only in Stage 4!
  3. **Stage 3 (Rank & Paginate):**
     - Completely unchanged! Operates on the already-filtered `hits`!
  4. **Stage 4 (Deliver):**
     - For each delivered `(ordinal, handle, optional_record)`:
       - If `mode == ValidOnly`: `validation = Some(ValidationResult::valid())`.
       - Else: call `report::build_hit_validation(handle, optional_record, &plan, &index_eval_state, &mut fs_cache, relations)` -> produces exact `ValidationResult` using O(1) `forward_value` for index-backed rules + `validate_record` for `RecordScan` rules!
     - Attach `validation` to `FileResult`.

- **Standalone `validate()` APIs:**
  - `FileCollection::validate(&self, schema: Arc<CompiledSchema>, options: SchemaOptions, query: Option<Arc<Query<'static>>>, cancel: &CancelToken) -> impl Future<Output = Result<SchemaSummary, Error>>`
  - `FileIndex::validate(&self, collection: &str, schema: Arc<CompiledSchema>, options: SchemaOptions, query: Option<Arc<Query<'static>>>, cancel: &CancelToken) -> impl Future<Output = Result<SchemaSummary, Error>>`
  - Computes exact `SchemaSummary`:
    - Runs query (if `Some`) or uses all live non-raw structured slots.
    - Runs `index_eval` for all index-backed rules -> records each rule's `violating_records = sum(slots.len())` directly from bitmaps!
    - Runs `record_eval` ONLY if `plan.has_scan_rules()` (streaming through `FileCatalog` read windows, zero full-collection RAM buffering!), tallying per-rule violation counts and combining with `index_invalid` bitmaps for exact `valid` / `invalid` totals!

### 8.3 JSON Export Envelope (`crates/core/src/export/envelope.rs`)
In `Object::finish` / `file_result_at`:
- If `result.validation` is `Some(val)`:
  - Emit `"validation"` field with serialized `ValidationResult` (`{"valid": true|false, "violations": [...], "truncated": ...}`) right after `"matches"` / `"matches_truncated"`.
- Zero change when `result.validation` is `None`!

---

## 9. CLI & `obj.json` Specification (`crates/cli/`)

### 9.1 `obj.json` Collection Config (`crates/cli/src/config.rs`)
Add two mutually exclusive optional fields to `CollectionConfigFile`:
```rust
/// Inline record validation schema for this collection.
#[serde(default)]
schema: Option<obj_core::Schema>,
/// Path to a JSON schema file (resolved relative to `obj.json` directory).
#[serde(default)]
schema_file: Option<PathBuf>,
```
- Validation in `WorkspaceConfig::resolve`:
  - Reject if both `schema` and `schema_file` are set on the same collection.
  - If `schema_file` is set, read and parse JSON into `obj_core::Schema`.
  - Compile via `schema.compile()` immediately at config load time so schema errors report cleanly before building/opening indexes!
  - Store `pub schema: Option<Arc<obj_core::CompiledSchema>>` on `CollectionSpec`.

### 9.2 CLI Flags (`crates/cli/src/args.rs`)
Add to `Arguments`:
```rust
/// Load a JSON validation schema file for this query or `--validate` run (overrides `obj.json`).
#[arg(long = "schema", value_name = "FILE")]
pub schema: Option<PathBuf>,

/// How schema validation interacts with query hits (`annotate`, `valid-only`, `invalid-only`).
#[arg(long = "schema-mode", value_enum)]
pub schema_mode: Option<CliSchemaMode>,

/// Verify `file` and `directory` schema values exist on the local filesystem.
#[arg(long = "check-fs")]
pub check_fs: bool,

/// Require exact loader-emitted scalar tags during schema validation.
#[arg(long = "strict-schema-tags")]
pub strict_schema_tags: bool,

/// Fail instead of scanning records when a schema rule is not covered by an index.
#[arg(long = "no-schema-scan")]
pub no_schema_scan: bool,

/// Validate selected collection(s) against their schema and print a structured summary.
#[arg(long = "validate")]
pub validate: bool,
```
Flag validation rules in `Arguments::validate()`:
- `--validate` conflicts with `--tui`, `--facets`, `--fields`, `--query-file`, `--output`.
- `--schema-mode`, `--check-fs`, `--strict-schema-tags`, `--no-schema-scan` are allowed whenever `--schema`, `--validate`, or an `obj.json` schema is present (if `--validate` is passed and no selected collection has a schema nor `--schema` is given, return a clear CLI error `"no schema configured; pass --schema <FILE> or configure schema in obj.json"`).
- Default `SchemaMode` when `--schema` is supplied on a search without `--schema-mode`: `SchemaMode::Annotate`. When `obj.json` has a collection schema and user runs a normal search WITHOUT `--schema` and WITHOUT `--schema-mode` and WITHOUT `--validate`: **do NOT auto-enable schema validation on normal searches** (preserves Decision #1: zero cost on normal searches unless user passes `--schema`, `--schema-mode`, or `--validate`!).

### 9.3 CLI Output & Exit Codes (`crates/cli/src/output.rs`, `runner.rs`, `main.rs`)
1. **Query hits with schema active:**
   - `ndjson`: add `"validation": hit.validation` to `"hit"` JSON event when `Some`.
   - `json`: when `--schema` or `--schema-mode` is active (like `--evidence`), emit envelopes containing `"validation": { ... }`.
   - `compact`: emit `"validation"` key alongside `"data"` when `Some` (same pattern as `"matches"` with `--evidence`).
   - `table`: add a `VALID` column (`ok` or `N err`) and beneath each invalid row print compact indented violation lines: `  ! <path>  <summary>` (bounded by `max_violations_per_record`, mirroring `--evidence` snippet rows!).
   - `ids`: unchanged (tab-separated locators; filtering via `--schema-mode valid-only|invalid-only` still applies!).
2. **`--validate` mode:**
   - Runs `FileIndex::validate` across each selected collection (optionally scoped by positional `[QUERY]` / `--tag` / `--fts` / `--regex`!).
   - `ndjson` / `json`: emit structured JSON summary per collection (`checked`, `valid`, `invalid`, `by_rule`, `candidates_scanned`, `files_opened`, `fs_stats_performed`, `elapsed_ns`).
   - `table`: print aligned per-rule table (`PATH | ROUTE | VIOLATIONS`) + footer (`<valid>/<checked> valid, <invalid> invalid`).
   - Exit code: `0` when all selected collections have `invalid == 0`; `2` when any collection has `invalid > 0` (runtime/config errors still exit `1`).

---

## 10. File-by-File Implementation Plan (Ordered Phases)

### Phase 1: Core Primitives & Syntax Validators (`obj-core`)
1. `crates/core/src/model/number.rs` (+ `number.test.rs`):
   - Add `NumberKey::is_integer(&self) -> bool`.
2. `crates/core/src/storage/flat.rs` (+ `flat.test.rs`):
   - Add `encoded_number_is_integer(&[u8]) -> bool`.
   - Add `FlatFieldStore::first_key_tag(&self) -> Option<u8>` and `last_key_tag(&self) -> Option<u8>`.
3. `crates/core/src/storage/field.rs`:
   - Expose `pub(crate) fn has_repeated_targets(&self) -> bool` on `FieldIndex` (OR of `seg.repeated_targets` across segments).
   - Expose `pub(crate) fn has_direct_strings(&self) -> bool` / `has_element_strings(&self) -> bool` as needed by `index_eval`.
4. `crates/core/src/storage/paths.rs`:
   - Add `capped: bool` to `SeenPathTrie` (preserved in `SeenCheckpoint`/`rollback`/`merge`) and `pub(crate) fn is_complete(&self) -> bool`.
5. `crates/core/src/query/error.rs`:
   - Add `Error::InvalidSchema(String)` and `Error::SchemaRequiresScan { path, reason }`.
6. `crates/core/src/schema/mod.rs` & `crates/core/src/schema/syntax.rs` (+ `syntax.test.rs`):
   - Implement all public schema types, Serde definitions (including bare `"relation"` support), compile-time limits, `Schema::compile()`, and `syntax.rs` (`validate_url`, `validate_email`, `validate_path_syntax`, `FsStatCache`).

### Phase 2: Planner, Record Evaluator & Index Evaluator (`obj-core`)
7. `crates/core/src/schema/plan.rs`:
   - Implement `CompiledSchema`, `CompiledRule`, `SchemaPlan`, route classification, and `allow_scan` enforcement.
8. `crates/core/src/schema/record_eval.rs` (+ `record_eval.test.rs`):
   - Implement streaming zero-DOM `validate_record` and short-circuit `record_has_violation`.
9. `crates/core/src/schema/index_eval.rs` (+ `index_eval.test.rs`):
   - Implement `IndexBitmap`, `IndexDictionary`, `IndexUniqueness` (single-segment + k-way multi-segment merge with tombstones), `IndexRelation`, and `SeenPaths` evaluators.
10. `crates/core/src/schema/report.rs`:
    - Implement O(1) forward-column per-hit `ValidationResult` assembly + `RecordScan` fallback + `SchemaSummary` aggregation.
11. `crates/core/src/schema/schema.test.rs`:
    - Write the **randomized differential parity oracle**: generate random schemas (all types, nullable, required, enum, number/integer bounds, string length/regex, unique, arrays, nested objects, strict keys, strict vs non-strict tags) and random multi-segment datasets (with deletions/tombstones, mixed types, nulls, missing fields) and assert 100% agreement between `index_eval` and `record_eval`!

### Phase 3: Query Engine & Export Integration (`obj-core`)
12. `crates/core/src/query/mod.rs` & `crates/core/src/query/execute.rs`:
    - Add `validation: Option<ValidationResult>` to `Hit<'a, R>`.
    - Wire `CollectionQuery::schema` (`Annotate`, `ValidOnly`, `InvalidOnly`) and `Collection::validate`.
13. `crates/core/src/ingestion/files/delivery.rs`, `crates/core/src/query/request.rs`, `pipeline.rs`, `files.rs`, `relation.rs`, `multi.rs`:
    - Add `validation: Option<ValidationResult>` to `FileResult` and `OwnedFileResult`.
    - Wire `FileQueryConfig.schema`, 4-stage pipeline integration, `FileQuery::schema`, `IndexQuery::schema`, `MultiIndexQuery::schema` / `schemas`, `FileCollection::validate`, and `FileIndex::validate`.
    - Ensure `FileQuery::count()` respects `ValidOnly` / `InvalidOnly` and skips validation work in `Annotate` mode.
14. `crates/core/src/export/envelope.rs` (+ `export/json.test.rs`):
    - Serialize `"validation"` in hit JSON envelopes when `Some`.

### Phase 4: CLI & `obj.json` Integration (`obj-cli`)
15. `crates/cli/src/config.rs` (+ `config.test.rs`):
    - Add `schema` / `schema_file` to `CollectionConfigFile` and `CollectionSpec`.
16. `crates/cli/src/args.rs` (+ `args.test.rs`):
    - Add `--schema`, `--schema-mode`, `--check-fs`, `--strict-schema-tags`, `--no-schema-scan`, `--validate` flags and conflict validation.
17. `crates/cli/src/runner.rs`, `crates/cli/src/output.rs`, `crates/cli/src/main.rs` (+ `runner.test.rs`, `output.test.rs`):
    - Wire schema options into query execution and `--validate` command, render `validation` in NDJSON/JSON/Compact/Table outputs, and return exit code `2` on validation failure in `--validate` mode.

---

## 11. Exhaustive Validation, Testing & Benchmark Checklist

### Required Unit & Integration Tests (All in `*.test.rs`)
1. **Syntax & FS tests (`syntax.test.rs`):**
   - Valid & invalid URLs (http/https with/without port/path/query/fragment/IPv6, mailto/urn, missing host on http, spaces/control chars, bad percent-encoding, >4096 bytes).
   - Valid & invalid emails (standard, plus-tagging, subdomains, missing `@`, double `@`, leading/trailing/double dots, missing TLD dot, numeric TLD, >64 local, >254 total).
   - Valid & invalid file/directory paths (NUL, newlines, trailing slash rejected for `File` and allowed for `Directory`, `"."`/`".."` rejected for `File`).
   - `FsStatCache`: existing file passes `File` and fails `Directory` (`PathWrongKind`); existing dir passes `Directory` and fails `File`; missing path -> `PathNotFound`; relative path resolved against `base_dir`; cache deduplicates repeated lookups (`stats_performed == 1` for 100 checks of same path).
2. **Schema compilation tests (`schema.test.rs`):**
   - JSON roundtrip of every `SchemaType` (including bare `"relation"` and `{ "relation": { "target": "people" } }` and `{ "one_of": [...] }`).
   - Rejection of invalid schemas: depth > 32, > 1024 rules, empty enum, container in enum, invalid regex, `min > max`, `min_chars > max_chars`, `min_items > max_items`, `unique: true` inside array `items`, nested `OneOf`, `number` constraint on `Bool`, `path_check` on `String`, unknown JSON fields (`deny_unknown_fields`).
3. **Index evaluation & parity tests (`index_eval.test.rs`, `record_eval.test.rs`):**
   - Every `ViolationKind` produced with accurate `path`, `kind`, and bounded `actual_value`.
   - Strict vs. non-strict scalar tags (`Event::Text` vs `Event::Url`/`Email`/`File`/`Directory`/`Date`/`Time`/`Datetime`/`Ip`/`Id`).
   - `Integer` vs `Number` (`0`, `1`, `1.0`, `100`, `-5` pass `Integer`; `0.5`, `-1.25` fail `Integer` and pass `Number`).
   - `unique: true`: within single segment, across multiple segments, with tombstoned duplicates (deleted duplicate must NOT trigger `DuplicateValue`!), `null`/missing values never collide, `Collection` vs `QueryScope`.
   - `Relation`: `WrongRelationTarget` and `DanglingRelation` (including deleted/tombstoned target record!).
   - `additional_fields: false`: `SeenPaths` 0-scan proof when complete & clean vs `RecordScan` fallback when unexpected field exists or `auto_fts == false`.
   - `allow_scan: false`: succeeds when all rules are indexed, returns `Error::SchemaRequiresScan` with exact path & reason when any rule requires scanning.
   - `SchemaMode::{Annotate, ValidOnly, InvalidOnly}` on `Collection`, `FileCollection`, `FileIndex`, and `MultiIndexQuery` (including `count()`, `offset`, `limit`, `SORT BY`, `FileDelivery::Locator` with 0 files opened when all rules are indexed!).
   - **Differential parity test**: randomized multi-segment collections comparing `index_eval` vs `record_eval` across all rule combinations -> 0 mismatches!
4. **Export & CLI tests (`export/json.test.rs`, `cli/src/*.test.rs`):**
   - `write_file_result_json` includes `"validation"` only when `Some`.
   - `obj.json` inline `schema` and external `schema_file` loading + conflict rejection.
   - CLI `--schema`, `--schema-mode`, `--check-fs`, `--no-schema-scan`, `--validate` across `ndjson`, `json`, `compact`, `table`, `ids`, verifying exit code `0` vs `2`.

### Required Performance Verification
1. Verify **zero regression** on existing benchmarks (normal queries without a schema):
   - Run `crates/loader-json/examples/bench_musenalm_json` (or existing workspace benchmark) before and after, confirming comparable query latency.
2. Add a small, repeatable schema-validation benchmark check (or measure on the existing Musenalm dataset):
   - Compare **indexed schema validation** (required + types + enum + integer + URL/email + unique + relations, 0 files opened) vs. **unindexed record-scan validation** (`allow_scan: true` with unindexed fields) and record wall-clock ms, `candidates_scanned`, `files_opened`, and `fs_stats_performed` in the completion report.
3. Run full workspace validation before completion:
   - `cargo fmt --all -- --check`
   - `cargo clippy --workspace --all-targets -- -D warnings`
   - `cargo test --workspace`
   - `cargo test -p obj-core --no-default-features`

## Planner decision history

Task `schema-validation`, branch `integration/schema-validation`, worktree
`/home/simon/source/obj-integration-schema-validation`. Pushed commits
`65f74539ad`, `74d2d08326`, and `2d8981ddeb` implement numeric primitives, the schema
compiler, syntax checks, a streaming record evaluator, scoped dictionary evaluation, and
schema loading from collection configuration.

Section 6.2 subtracts a child presence bitmap from the entire candidate set. Section 7
requires a child only within an existing object. With optional contact and required
contact.email, both {} and {"contact":{}} have no email posting. Only the second record
violates the schema. The test nested_required_field_needs_parent_shape demonstrates that
the child index returns Missing for both.

Decision requested: authorize scoping required-property checks to records where the parent
is an object, using parent shape indexes or a record scan when that cannot be proven.
Recommendation: adopt this change for agreement with the streaming validator, and honor
allow_scan=false whenever ancestor shape needs scanning. Keeping the global subtraction
would change validation semantics and fail the parity requirement.

Resume the existing branch when the route change is approved. Query and standalone execution,
cross-record checks, CLI output, full differential testing, and benchmarks remain open.
Formatting, workspace tests, and obj-core tests without default features passed at 2d8981ddeb.

The user approved the nested required rule above and authorized resumption.

## Implementation report

Completed `schema-validation` on 2026-12-05 against base `5f91f3d227` on `integration/schema-validation`. All work was integrated directly on that branch. The integration worktree is retained at `/home/simon/source/obj-integration-schema-validation` for merge review. There were no subordinate worktrees.

### Implementation

| Commit | Scope |
| --- | --- |
| `65f74539ad` | Exact integer classification for normalized decimal values and index keys |
| `74d2d08326` | Bounded schema compilation, public schema types and domain syntax validation |
| `2d8981ddeb` | Streaming record checks, direct-plane index evaluation and configured schema loading |
| `dc48a2d349` | Coverage planning, approved nested presence semantics, uniqueness, live relation checks, query and standalone execution, CLI output, regression tests and benchmark fixture |

Section 6.2 records the approved decision. A nested required rule checks a child only on records whose immediate parent is an object. Both field indexes must cover the collection and have no repeated targets. The parent must also have no terminal array. Without that proof the rule reads records, or returns `Error::SchemaRequiresScan` at the child path when scanning is disabled.

Resident and file-backed queries support annotations and validity filters. Filtering precedes counting, sorting and pagination. File indexes resolve relations against live structured targets. Array-item validation reads record events. Unindexed uniqueness uses one pass to count and a second to validate. Reopened file collections conservatively scan strict object keys because the persisted catalog does not establish that its seen-path list is complete.

### Verification

- `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` passed.
- `cargo test --workspace` passed 70 CLI, 422 core and 62 loader tests plus four documentation tests.
- `cargo test -p obj-core --no-default-features` passed 215 tests and two documentation tests. This configuration emits dead-code warnings for the query pager and an unused test import in storage.
- The nested required regression found one invalid record in four through both routes, with zero candidates scanned on the indexed route. Separate tests check the unavailable and ambiguous parent cases, including scan refusal.
- A deterministic 80-schema differential test compared invalid record sets and per-rule counts across a three-segment dataset. File-backed integration tests exercised duplicate counts, tombstoned relations, query-scoped uniqueness and sorted pagination.

### Performance

Measured on Linux x86_64, AMD Ryzen 7 5700G, 16 available logical CPUs, Rust 1.100.1, release profile.

The Musenalm comparison ran `bench_musenalm_json --legacy-only` on the base and integration implementations in six alternating-order pairs. All 150 queries met their expected counts and page sizes in every run. Median query-pass time was 1,118.94 ms on base and 1,098.55 ms on integration. Median total runtime was 1,893.91 ms and 1,888.26 ms respectively. Individual query-pass times ranged from 1,109–1,204 ms on base and 1,068–1,257 ms on integration.

Reproduce the schema comparison with `cargo build --release -p obj-cli` and `python3 crates/loader-json/examples/bench_schema_validation/measure.py target/release/obj`. Each configuration ran six times. The table shows the median validation time of the five runs after cache creation. Both routes checked 2,048 documents and found 190 invalid. The same 128 documents failed uniqueness and 67 failed email syntax, with five documents in both sets.

| Validation route | Median validation time | Candidate scans | Record files opened | Filesystem stats |
| --- | ---: | ---: | ---: | ---: |
| Covered indexes, scans disabled | 0.793 ms | 0 | 0 | 1 |
| Record scan, including uniqueness counting | 25.957 ms | 4,096 | 4,096 | 1 |
