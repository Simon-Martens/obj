# Task: Loader-Owned Domain Type Emission (Move `field_types` from `obj-core::Settings` to `JsonLoader`)

- **Task ID:** `loader-owned-domain-types`
- **Target Integration Branch:** `integration/loader-owned-domain-types`
- **Target Integration Worktree:** `../obj-integration-loader-owned-domain-types`
- **Base Revision:** `main` (bump `SEG_FORMAT_VERSION` and `MANIFEST_FORMAT_VERSION` by `+1` from whatever `main` has at task start, and bump `JSON_LOADER_CONFIG_VERSION` `1 -> 2`)
- **Status:** Design locked — pending user authorization to start

---

## 1. Problem & Motivation

Right now `obj-core` supports native `Event::{Date, Time, Datetime, Ip}` **and** also carries a second string-coercion code path driven by `Settings.field_types`:
- `Settings.field_types` leaks schema-based string parsing into `obj-core` (`walk.rs`, `flat.rs::push_typed_event`, `field.rs::FieldIndex.field_type`, `sort.rs::rank_key`, `file_filter.rs`, `predicate.rs`, `persist.rs`, `index_store.rs`, and `crates/cli/src/runner.rs::sort_value`).
- `JsonLoader` emits `Event::Text` for date/time/datetime/IP strings and relies on `obj-core` to re-parse them at index time, scan time, sort time, and CLI merge time.

A much cleaner architecture puts **data typing strictly in the loader**:
- **Loaders own how raw input turns into typed `Event`s.** Typed loaders (Rust structs, SQLite, Parquet, TOML) emit `Event::{Date, Time, Datetime, Ip}` natively; `JsonLoader` owns `field_types` and emits `Event::{Date, Time, Datetime, Ip}` directly during `records()`, `scan()`, and `decode()` (falling back to `Event::Text` for malformed values).
- **Strict single-pass, zero-coercion, zero-copy core path:** Once the loader emits an `Event`, `obj-core` NEVER re-parses, coerces, or copies `Event::Text` into domain types — an `Event::Text` is strictly text, and an `Event::{Date, Time, Datetime, Ip}` is strictly that domain scalar (passed inline on the stack straight into `FlatFieldBuilder` / `FieldSegment` / `event_matches` with zero intermediate `Value`/`Literal` allocation or `field_types` cloning). `Settings.field_types` is removed completely.
- **Unconditional `AccessRoute::Exact` on domain indexes:** Because `Event::Text` never coerces to a domain scalar, `FieldIndex` no longer needs `raw_dates`, `can_index_domain`, or string-key probing — domain range/CIDR/period lookups are unconditionally exact even when a field mixes domain keys with malformed strings!
- **PocketBase quoted query literals (`created >= "2026-01-01 00:00:00"`, `ip = "10.0.0.0/8"`) still work** seamlessly against native `Event::{Date, Time, Datetime, Ip}` values and domain-typed `FieldIndex` dictionaries without `Settings.field_types`.

---

## 2. Locked Scope, Non-Goals & Architectural Decisions

All decisions below are **final**. Do not deviate from them.

### Locked Decisions

1. **Keep `FieldType` as a lightweight shared enum in `obj-core`, but remove `Settings.field_types` completely:**
   - Keep `pub enum FieldType { Auto, Date, Time, Datetime, Ip }` in `obj-core` (with a public `pub fn parse_event(self, text: &str) -> Option<Event<'static>>` helper method) so `JsonLoader`, future loaders (CSV/XML/YAML), and `obj-cli` share the exact same domain parser and config enum.
   - Remove `field_types`, `field_type()`, `with_field_type()`, and `deserialize_field_types` from `Settings` (`crates/core/src/collection.rs`), and remove `Collection.field_types`.
   - Remove `FieldType::sort_value` and `FieldType::coerce` (no longer needed once loaders emit native `Event`s).
2. **`JsonLoader` owns `field_types` and emits native `Event::{Date, Time, Datetime, Ip}` (`crates/loader-json/`):**
   - Add `field_types: BTreeMap<Path, FieldType>` and an internal compiled `types: Option<Arc<TypeTrie>>` (`None` when empty -> **zero overhead on untyped JSON!**) to `JsonLoader` (`crates/loader-json/src/lib.rs`).
   - Builder methods on `JsonLoader`:
     - `pub fn with_field_type(mut self, path: Path, ty: FieldType) -> Self`
     - `pub fn field_types(mut self, types: BTreeMap<Path, FieldType>) -> Self`
     - `pub fn configured_field_types(&self) -> &BTreeMap<Path, FieldType>`
   - **`TypeTrie` (`crates/loader-json/src/record.rs` or `crates/loader-json/src/types.rs`):**
     - Compact prefix tree over `PathStep::{Key, Index, Each}` supporting direct keys, nested paths (`meta.created`), fixed array indices (`events[0].at`), and wildcard arrays (`events[*].at`).
     - `SonicRecord` and `Node` borrow `types: Option<(&'a TypeTrie, usize)>` (zero cloning per file/record/node; `None` when no configured paths match the current subtree).
     - In `Node::read`: when encountering a JSON string `b'"'` at a node with `leaf_type == Some(ty)` (`ty != FieldType::Auto`), decode `text = decoded(...)` (borrowing input bytes directly when unescaped!) and emit `ty.parse_event(&text).unwrap_or(Event::Text(&text))` inline on the stack — zero heap copy of the constructed domain value!
     - Works identically across **all three** `JsonLoader` entry points (`records()`, `scan()`, and `decode()`), so `Value::from_record`, `extract_field`, `collect_evidence`, `load_value`, sorting, and facets all see native `Event::{Date, Time, Datetime, Ip}`!
   - **CRITICAL: `JsonLoader::scan` whole-record FTS/regex parity (`crates/loader-json/src/scan.rs`):**
     - Because `walk.rs` indexes `Event::{Date, Time, Datetime, Ip}` into `BigramBuilder` using their canonical formatted spellings (e.g. `"2026-03-01 00:00:00"` -> `Event::Datetime` -> `"2026-03-01T00:00:00Z"`):
       - In `scan.rs::matches`: disable raw-byte rejection (`allows_raw_rejection`) when `row.types.is_some()` so queries matching canonical spellings (like `"2026-03-01T00:00:00Z"`) are not falsely rejected against raw JSON `"2026-03-01 00:00:00"`.
       - In `scan.rs::contains`: when a JSON string `b'"'` has `leaf_type == Some(ty)` and `ty.parse_event(&text)` succeeds, scan the canonical formatted string (`event.domain_text` / `DateKey::format` etc.) instead of the raw unparsed string!
   - **`JsonLoader` config persistence & cache invalidation (`crates/loader-json/src/index.rs` + `crates/core/src/ingestion/files/`):**
     - Bump `JSON_LOADER_CONFIG_VERSION` `1 -> 2` in `crates/loader-json/src/index.rs` and encode/decode `field_types` (sorted `BTreeMap<Path, FieldType>`) inside `encode_config` / `decode_config`.
     - Add an optional defaulted method to `FileLoader`:
       ```rust
       /// Append loader-specific schema bytes (e.g. configured field types) that affect
       /// indexed `Event` types, so persistent caches invalidate if loader typing changes.
       fn schema_fingerprint(&self, _out: &mut Vec<u8>) {}
       ```
       Hash `loader.schema_fingerprint(&mut buf)` inside `schema_hash` (`persist_codec.rs`) and implement `schema_fingerprint` on `JsonLoader` to write its `field_types`!
3. **Simplify `obj-core` ingestion, storage, sorting, planning, and persistence (pure native `Event`s only!):**
   - **`walk.rs` & `flat.rs`:** Remove `Routes.field_types`, the `ty: FieldType` parameter on `VisitSink::scalar`, and `FlatFieldBuilder::push_typed_event`. `IndexSink` / `ProjectSink` pass `scalar` straight to `push_event` / `FieldSegment::scalar`.
   - **`sort.rs` & `file_filter.rs`:** Remove `FieldTypes` parameter from `computed_order` / `rank_key` and remove `FileFilter.types` string re-parsing in `ScanQuery` sorting — records already emit `Event::{Date, Time, Datetime, Ip}` directly!
   - **`plan.rs`, `execute.rs`, `files.rs`, `evidence.rs`, `facet.rs`:** Remove `types: &FieldTypes` plumbing from `bind`, `bind_file`, `bind_terms`, `BoundTerm::bind_with`, `Predicate::bind`, and `PreparedEvidence::new`.
   - **`persist.rs`, `persist_codec.rs`, `index_store.rs`:**
     - Remove `encode_field_types` / `decode_field_types` from `manifest.bin` and `INDEX_FLAG_FIELD_TYPES` from `index.bin`.
     - Bump `SEG_FORMAT_VERSION` by `+1` and `MANIFEST_FORMAT_VERSION` by `+1` from `main`.
4. **Strict no-coercion on record events, plus full query ergonomics (including PocketBase quoted query strings):**
   - **Scanner (`crates/core/src/query/term.rs` & `predicate.rs`):**
     - **Strict record-side rule (ZERO coercion of `Event::Text`!):** In `BoundValue::domain_match`, remove the `if let Event::Text(s) = event { ty.parse_event(s) ... }` block completely! An `Event::Text` emitted by a loader is strictly a string and NEVER matches a domain operand (`BoundValue::{Date, DatePeriod, Datetime, Time, Ip, Cidr}`); only native `Event::{Date, Time, Datetime, Ip}` match domain operands.
     - `bind_literal` still handles `@file.modified` / `@file.created` timestamps (Unix seconds, quoted PocketBase datetimes, dates, periods, macros), unquoted domain literals (`2026-01-01`, `2026-03`, `2026-01-01T00:00:00Z`, `09:00`, `10.0.0.0/8`), and all 22 `@macro`s with zero `Settings.field_types`.
     - **Query-side quoted PocketBase literals (`created >= "2026-01-01 00:00:00"`, `ip = "10.0.0.0/8"`):** When the record emitted a native `Event::{Date, Time, Datetime, Ip}` and the **query** operand is `BoundValue::Text(s)` on a non-contains comparison (`=`, `!=`, `<`, `<=`, `>`, `>=`), parse the query literal `s` into the event's domain family:
       - `Event::Date(a)`: parse `DateKey` or `DatePeriod` (`"2026-03"`).
       - `Event::Datetime(a)`: parse `DatetimeKey` (RFC 3339 or PocketBase `"2026-01-01 00:00:00"`), `DateKey`, or `DatePeriod`.
       - `Event::Time(a)`: parse `TimeKey`.
       - `Event::Ip(a)`: parse `CidrRange` (only for `=` / `!=`) or `IpKey`.
       - If `s` does not parse as that domain type, return `Ok(false)` (consistent with cross-type comparison rules).
   - **`FieldIndex` (`crates/core/src/storage/field.rs`):**
     - Track a 4-bit `domain_flags: u8` on each `FieldSegment` (`DOMAIN_DATE = 1`, `DOMAIN_TIME = 2`, `DOMAIN_DATETIME = 4`, `DOMAIN_IP = 8`), OR'd onto `FieldIndex.domain_flags` in `FieldIndex::push` and persisted in `seg_<id>.idx` field directory entries (`1` byte per indexed field).
     - **Domain operand (`BoundValue::{Date, DatePeriod, Datetime, Time, Ip, Cidr}`):**
       - **Unconditionally `AccessRoute::Exact` (0 scans!)** — delete `can_index_domain`, `raw_dates`, and `string_keys` completely! Because `Event::Text` never coerces to a domain type, `domain_ranges` over `ScalarKey::{Date, Time, Datetime, Ip}` is ALWAYS exact even when the field also contains malformed `ScalarKey::String` entries or terminal arrays!
     - **Quoted query literal (`BoundValue::Text(s)`, non-contains):**
       - If `self.domain_flags == 0`: normal string `Prepared::Field` lookup (unchanged!).
       - If `self.domain_flags != 0`:
         - If `!self.has_terminal_array && self.stores.iter().all(|seg| !seg.direct_strings)` (pure domain dictionary, no text keys): parse query literal `s` against the observed domain family(ies) into `domain_ranges` and execute via `Prepared::Domain` (`AccessRoute::Exact`, 0 scans!)!
         - If mixed with string keys (`direct_strings == true` or `has_terminal_array`): return `Err(ScanReason::UnsupportedComparison)` to fall back safely to scanner (which matches BOTH plain text strings AND native domain events!).
5. **CLI (`crates/cli/`):**
   - `crates/cli/src/config.rs`: keep `field_types` in `obj.json` `CollectionConfigFile`, and pass it to `JsonLoader::with_field_type` / `.field_types(...)` instead of `Settings`!
   - `crates/cli/src/runner.rs`: remove `.sort_value(v)` on line 764 (values from `JsonLoader::decode` are already `Value::{Date, Time, Datetime, Ip}`!).

### Explicit Non-Goals

- Do **not** remove `Event::{Date, Time, Datetime, Ip}`, `DateKey`, `TimeKey`, `DatetimeKey`, `IpKey`, `CidrRange`, `DatePeriod`, or any of the 22 PocketBase temporal macros.
- Do **not** change `obj.json`'s user-facing `"field_types"` config syntax (it simply configures `JsonLoader` now).
- Do **not** introduce any new crate dependencies.

---

## 3. Step-by-Step Implementation Specification

Follow `docs/human/coding_style.md` and `docs/human/TIGER_STYLE.md`:
- Keep every function `<= 70` lines and every line `<= 100` columns.
- Doc-comment every `struct`, `enum`, and subtle invariant.
- Put all tests in separate `*.test.rs` files.
- Average at least 2 assertions per function; zero `unsafe` code.

### Step 1: Loader-Owned `field_types` in `obj-loader-json`
1. Add `TypeTrie` (in `crates/loader-json/src/record.rs` or `types.rs`) mapping `Path` (`Key`, `Index`, `Each`) to `FieldType`.
2. Add `field_types` / `with_field_type` builders to `JsonLoader` (`crates/loader-json/src/lib.rs`), wire `types` into `SonicRecord` / `Node` (`records`, `scan`, `decode`), and update `scan.rs` to scan canonical `domain_text` and bypass raw rejection when `types.is_some()`.
3. Bump `JSON_LOADER_CONFIG_VERSION` `1 -> 2` in `crates/loader-json/src/index.rs` to persist `field_types`, and implement `FileLoader::schema_fingerprint` on `JsonLoader`.

### Step 2: Strip `Settings.field_types` from `obj-core` & Add Observed Domain Flags
1. Remove `Settings.field_types` and `Collection.field_types` (`collection.rs`), simplify `walk.rs`, `flat.rs`, `sort.rs`, `file_filter.rs`, `plan.rs`, `execute.rs`, `files.rs`, `evidence.rs`, `facet.rs`, `persist.rs`, `persist_codec.rs`, and `index_store.rs`.
2. Add `FileLoader::schema_fingerprint(&self, _out: &mut Vec<u8>) {}` and hash it in `schema_hash`.
3. Add `domain_flags: u8` to `FieldSegment` (persisted in `seg_<id>.idx`, bumping `SEG_FORMAT_VERSION` and `MANIFEST_FORMAT_VERSION` by `+1`), and delete `can_index_domain`, `raw_dates`, and `string_keys` from `FieldIndex` (domain operands are unconditionally `AccessRoute::Exact`!).
4. Remove `Event::Text` coercion from `BoundValue::domain_match` (`term.rs`), and support quoted query literals (`BoundValue::Text`) against native `Event::{Date, Time, Datetime, Ip}` in `event_matches` (`predicate.rs`) and `FieldIndex::prepare` (`field.rs`).

### Step 3: Wire `obj-cli` & Benchmarks
1. Update `crates/cli/src/config.rs` & `runner.rs` so `obj.json` `field_types` configures `JsonLoader` (removing `Settings.field_types` and `sort_value`).
2. Update `crates/loader-json/examples/bench_musenalm_json/main.rs` (`domain_bench`) and tests (`filter.test.rs`, `index.test.rs`, `persist.test.rs`, `runner.test.rs`) to configure `field_types` on `JsonLoader` (or emit native `Event`s in in-memory `Collection` tests).

---

## 4. Incremental Commit Plan

1. **Commit 1 (`core pure native domain model`):** Remove `Settings.field_types`, add `FileLoader::schema_fingerprint`, add `FieldSegment.domain_flags` + quoted-string matching against native domain events/dictionaries, and bump segment/manifest versions + tests.
2. **Commit 2 (`loader-json field_types + config v2`):** Add `TypeTrie`, `JsonLoader::with_field_type` / `.field_types`, canonical `scan.rs` parity, `JSON_LOADER_CONFIG_VERSION = 2` persistence, and `schema_fingerprint` + tests.
3. **Commit 3 (`cli + benchmarks`):** Wire `obj.json` `field_types` directly to `JsonLoader`, remove `sort_value` workaround in `runner.rs`, and verify `bench_musenalm_json` zero regression.

---

## 5. Verification Plan

### Required Commands
```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets --all-features
cargo test -p obj-core --no-default-features
cargo run --release --example bench_musenalm_json -p obj-loader-json
```

### Required Unit Tests
1. **`crates/loader-json/src/record.test.rs` & `loader.test.rs`:**
   - `JsonLoader::with_field_type` emits native `Event::{Date, Time, Datetime, Ip}` for top-level, nested (`meta.ts`), fixed index (`events[0].at`), and wildcard (`events[*].at`) paths, and falls back to `Event::Text` for malformed strings without failing build.
   - `JsonLoader::decode` + `Value::from_record` returns `Value::{Date, Time, Datetime, Ip}` directly.
   - Whole-record FTS/regex matches canonical formatted values (e.g. `"2026-03-01T00:00:00Z"` matches JSON `"2026-03-01 00:00:00"` during both indexed FTS and scanner verification!).
2. **`crates/loader-json/src/index.test.rs`:**
   - `JsonIndex` save -> reopen (mmap & heap) preserves `JsonLoader.field_types` via `JSON_LOADER_CONFIG_VERSION = 2`.
   - Reopening a standalone `FileCollection` cache after changing `JsonLoader.field_types` cleanly returns `OpenError::SchemaMismatch` via `schema_fingerprint`.
3. **`crates/core/src/query/filter.test.rs`:**
   - Native `Record` emitting `Event::{Date, Time, Datetime, Ip}` supports BOTH unquoted literals (`created >= 2026-01-01`, `ip = 10.0.0.0/8`) AND PocketBase quoted query literals (`created >= "2026-01-01 00:00:00"`, `created = "2026-03"`, `ip = "10.0.0.0/8"`) with `AccessRoute::Exact` (0 scans!) on pure domain dictionaries.
   - Strict no-coercion parity: `Event::Text("2026-01-01")` does NOT match `created = 2026-01-01` (both scanner and index agree: 0 matches), and dirty strings (`"not-a-date"`) mixed with native `Event::Date` still get unconditional 0-scan `AccessRoute::Exact` for domain operands.
4. **`crates/cli/src/runner.test.rs`:**
   - `obj.json` `"field_types"` configures `JsonLoader`, filters with both unquoted and PocketBase quoted literals, and sorts chronologically/numerically across collections without `sort_value` re-parsing.
5. **Benchmark:** `bench_musenalm_json` 150-query pass has 0% regression on untyped JSON (`types == None`) and all 3 synthetic `domain_bench` queries execute with `AccessRoute::Exact` and 0 scans / 0 file opens.

## Implementation report

Completed 2026-12-02 on `integration/loader-owned-domain-types`, starting from `main` at `da64e224df`. The untracked specification originated in the main checkout. Integration worktree: `/home/simon/source/obj-integration-loader-owned-domain-types`. The three subordinate worktrees have been removed. The integration worktree remains available for merge review.

### Loader and query behavior

- Configure JSON typing through `JsonLoader::field_types` or `with_field_type`. The existing `obj.json` syntax configures these loader methods. Other loaders can emit native events directly or opt into the shared `FieldType::parse_event` helper. `Settings` now contains indexed paths and the whole-record FTS switch.
- JSON record emission, decoding and scan verification use one compiled schema. Each traversal borrows the trie and a node index. Fixed array declarations override a wildcard at the same leaf and inherit its other descendants. Malformed strings stay text. FTS and regex use canonical spellings for native values. Untyped JSON has no compiled trie.
- The core consumes the emitted scalar type for ingestion, filtering, sorting, facets and evidence. Quoted query strings can match native domain values. A date-looking string in a record remains a string. Exact field postings support native operands including universal comparisons over flattened arrays. Pure domain dictionaries also answer quoted comparisons exactly. Mixed dictionaries use scanner verification for quoted operands.
- The manifest now includes the loader's schema fingerprint, and each persisted indexed field stores its observed domain families in one byte. Repacking tracks the families and direct strings that survive. Core SEG 6, MANIFEST 9 and JSON config 2 require rebuilding earlier caches. A change to the loader's type configuration invalidates the workspace cache. No crate dependencies were added.

### Implementation history

- Integration commits `ef8f472b5b`, `1d4ddd8f1b` and `9df8b658ae` migrated core settings and bindings, CLI configuration and sorting, benchmark fixtures, object-element postings and the manifest schema identity.
- `task/loader-owned-domain-types/domain` contributed `7efaeac419` and `aac456a634`. Merges `dff7065491` and `a91fe1019b` integrated the field planner, native comparison semantics and regression coverage for whole-record text candidate pruning.
- `task/loader-owned-domain-types/persistence` contributed `a540c4cdf0`, `102e9d281a` and `9f419af478`. Merges `0d5510d822` and `1e8cad723b` integrated the cache format, repacking and reopen tests.
- `task/loader-owned-domain-types/loader` contributed `9f157e412d` and `65d1bc1061`. Merges `d7a4332aa9` and `7f5091d136` integrated native JSON emission, config persistence, trie compilation and scan parity.

### Verification

- `cargo fmt --check` and `cargo clippy --workspace --all-targets --all-features -- -D warnings` passed.
- `cargo test --workspace --all-targets --all-features` passed 358 tests (32 CLI, 291 core and 35 JSON loader).
- `cargo test -p obj-core --no-default-features` passed 160 unit tests and three doctests.
- `cargo run --release --example bench_musenalm_json -p obj-loader-json` passed. All 150 untyped query counts and page sizes matched over 148,486 records. The synthetic datetime range, month and CIDR probes returned 800, 200 and 500 hits, respectively. All three used exact routes with zero candidate scans and zero scan or delivery file opens.

The release comparison ran on Linux x86-64, Intel Core i9-13900K, rustc 1.100.0. Both binaries read the same physical Musenalm fixture in the main checkout. The comparison build set the example’s compile-time fixture path to that checkout. After a warm-up, 20 runs per revision alternated execution order. The median 150-query pass was 692.574 ms on the base and 691.018 ms on integration (0.22% faster). The measured median met the zero-regression target.
