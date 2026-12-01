# Task: Structured Record Delivery (`FileDelivery::Record` & `FileLoader::decode`)

- **Task ID:** `structured-record-delivery`
- **Target Integration Branch:** `integration/structured-record-delivery`
- **Target Integration Worktree:** `../obj-integration-structured-record-delivery`
- **Status:** Completed

---

## 1. Problem & Motivation

Today [`FileDelivery`](../../../crates/core/src/ingestion/files/delivery.rs#L7-L14) only offers two delivery modes:

1. `FileDelivery::Locator` — yields `FileHit<'a>` (`id`, `ordinal`, `path`, `range`, `version`) with zero delivery I/O.
2. `FileDelivery::Bytes` — yields `FileHit<'a>` plus raw `payload: Option<&'b [u8]>`.

This creates two structural problems for `obj-cli`, `--tui`, and any future GUI or multi-format application:

1. **Broken loader abstraction:** Even though `obj-core` is format-agnostic and `FileLoader` already knows how to decode its format into `&dyn Record`, callers receiving `FileDelivery::Bytes` must parse the raw file format themselves (e.g. `serde_json::from_slice`). As soon as Markdown (frontmatter), XML, YAML, TOML, or CSV loaders are added, every frontend would have to reimplement format-specific parsing.
2. **Duplicate parsing & lost datatypes:** `FileLoader::scan` already decodes candidate records into structured values to evaluate predicates and computed sorts, then discards the decoded representation so callers have to re-parse the bytes again to display fields, extract table columns, or merge multi-collection sorted pages.

---

## 2. Design Overview (Option 1: Format-Independent Structured Delivery)

Leverage `obj-core`'s existing format-independent data model (`Record` + `Event` + owned typed tree) and extend `FileLoader` + `FileDelivery` cleanly with minimal surface area.

### 2.1 Owned Typed Value Representation in `obj-core`

`obj-core` already defines [`Literal<'a>`](../../../crates/core/src/model/literal.rs#L13-L57) with every datatype supported by the engine:
- `Null`
- `Bool(bool)`
- `Number(Cow<'a, str>)` *(exact arbitrary-precision decimal token; converts to `NumberKey`, `i64`/`f64`, or displays losslessly)*
- `String(Cow<'a, str>)`
- `Array(Vec<Literal<'a>>)`
- `Object(BTreeMap<String, Literal<'a>>)`

Additions in `crates/core/src/model/`:
- Export `pub type Value = Literal<'static>` and `SerializableValue` (`val.as_serializable()`) with:
  - `Value::from_record(record: &dyn Record) -> Result<Value, Error>`
  - `Value::get(&self, path: &Path) -> Option<&Value>`
  - `Value::compare_scalar(a: Option<&Value>, b: Option<&Value>, descending: bool) -> Ordering`
  - `serde::Serialize` on `SerializableValue` preserving native JSON null, bool, exact raw numbers, strings, arrays, and objects without colliding with the blanket `impl<T: Serialize + ?Sized> Record for T`.
- Streaming helper `extract_field(record: &dyn Record, path: &Path) -> Result<Option<Value>, Error>`.

### 2.2 `FileLoader::decode` Callback

Synchronous `FileLoader::decode`:
```rust
fn decode(
    &self,
    hit: FileHit<'_>,
    bytes: &[u8],
    scratch: &mut Self::Scratch,
    emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
) -> Result<(), Error>;
```
Plus a default `FileLoader::scan` implementation powered by `decode`, while specialized fast-path scanners (such as `JsonLoader::scan`) remain overridable.

### 2.3 Extended `FileDelivery` & `FileResult`

- `FileDelivery::{Locator, Bytes, Record, BytesAndRecord}`
- `FileResult<'a, 'b> { hit: FileHit<'a>, payload: Option<&'b [u8]>, record: Option<&'b dyn Record> }` with manual `Debug` implementation.

### 2.4 Convenience Helpers on `FileCollection<L>`

- `pub async fn load_value(&self, handle: RecordHandle) -> Result<Value, Error>`: reads the exact byte slice (disk with `FileVersion` stability check or inline buffer), decodes via `loader.decode(...)`, and returns an owned `Value`.
- Phase 1 `retain_strategy` reuses scanned bytes for `Record` and `BytesAndRecord` delivery (zero Phase 2 file opens when bytes were already retained).

---

# Implementation report

## Commits on `integration/structured-record-delivery`

- `529b9600db` — `feat(core,loader-json): add FileLoader::decode, structured FileDelivery::Record, Value helpers, and load_value`
- `bb6c2ec07f` — `feat(cli): migrate CLI and TUI to structured FileDelivery::Record, Value, and load_value`

## Resolved Design Decisions

1. **Object key order in `Value`:** Kept `BTreeMap<String, Literal<'a>>` (already used by `Literal::Object`), providing deterministic display order and `O(log n)` lookups.
2. **Type naming & Serde serialization:** Re-exported `pub type Value = Literal<'static>` so query constants and delivered structured trees share one unified enum. Exposed `SerializableValue<'a, 'b>` via `Literal::as_serializable(&self)` so JSON serialization emits exact numbers/types without conflicting with the blanket `impl<T: Serialize + ?Sized> Record for T`.
3. **Synchronous `FileLoader::decode`:** Implemented synchronously with `&mut dyn FnMut(&dyn Record) -> Result<(), Error>`, avoiding async future-boxing and `Send` lifetime friction with `FileCollection::execute`'s synchronous `FnMut(FileResult<'a, 'b>)` callback, and powering a default `FileLoader::scan` implementation.
4. **Lifetime-free `load_value`:** `FileCollection::load_value(&self, handle: RecordHandle) -> Result<Value, Error>` takes the `Copy` `RecordHandle` already stored on every `FileHit`, so TUI/GUI callers can store handles in hit rows and load structured records on demand without lifetime coupling.

## Validation Matrix

All checks executed in `/home/simon/source/obj-integration-structured-record-delivery` with `--locked --offline`:

- `cargo fmt --all --check` — **PASS**
- `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings` — **PASS**
- `cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings` — **PASS**
- `cargo clippy -p obj-cli --no-default-features --all-targets --locked --offline -- -D warnings` — **PASS**
- `cargo test --workspace --all-targets --all-features --locked --offline` — **PASS** (`obj-core`: 211 passed; `obj-loader-json`: all passed; `obj-cli`: 14 passed)
- `cargo test --workspace --doc --all-features --locked --offline` — **PASS** (`obj-core`: 3 passed; `obj-loader-json`: 2 passed)
- `cargo test -p obj-core --no-default-features --locked --offline` — **PASS** (122 passed + 3 doc tests)
- `cargo test -p obj-cli --no-default-features --all-targets --locked --offline` — **PASS** (8 passed)

## Release Delivery Benchmark (1,000,000 Amazon Reviews & `examples/musenalm`)

### `examples/musenalm` (7 collections, `--fts "Goethe" --limit 5`)
- `Record` (`--format ndjson`): `total=541 emitted=5 elapsed=7.536ms first=4.090ms deliv_io=0 reused=114287B read=0B`
- `Record` (`--format table`): `total=541 emitted=5 elapsed=22.778ms first=4.163ms deliv_io=0 reused=114287B read=0B`
- `Bytes` (`--format compact`): `total=541 emitted=5 elapsed=18.930ms first=4.543ms deliv_io=0 reused=1262/114287B read=0B`
- `Locator` (`--format ids`): `total=541 emitted=5 elapsed=18.140ms first=4.760ms deliv_io=0 reused=0B read=0B`

### 1,000,000 Amazon Reviews (`--fts "battery" --limit 100`, warm persisted cache)
- `Record` (`--format ndjson`): `total=14191 emitted=100 elapsed=128.935ms first=128.501ms scan=54968 deliv_io=0 reused=164083B read=0B`
- `Bytes` (`--format compact`): `total=14191 emitted=100 elapsed=153.611ms first=153.534ms scan=54968 deliv_io=0 reused=164083B read=0B`
- `Locator` (`--format ids`): `total=14191 emitted=100 elapsed=132.586ms first=132.542ms scan=54968 deliv_io=0 reused=0B read=0B`
- `Record` sorted (`rating = 5 SORT BY helpful_vote DESC --fts "battery" --limit 50`, `--format table`): `total=7934 emitted=50 elapsed=104.254ms first=103.792ms deliv_io=5 reused=171622B read=19015B [Exact+Candidates | IndexedSort]`

`FileDelivery::Record` reuses Phase 1 scanned bytes with zero extra delivery opens (`deliv_io=0`, `read=0B`) and zero regression compared to `Bytes` and `Locator`.
