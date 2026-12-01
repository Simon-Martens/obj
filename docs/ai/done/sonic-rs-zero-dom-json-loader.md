# Task: Zero-DOM SIMD JSON Scanning & Ingestion in `obj-loader-json` via `sonic-rs`

- **Task ID:** `sonic-rs-zero-dom-json-loader`
- **Target Integration Branch:** `integration/sonic-rs-zero-dom-json-loader`
- **Target Integration Worktree:** `../obj-integration-sonic-rs-zero-dom-json-loader`
- **Dependency Authorization:** **Explicitly authorized by the user** to add `sonic-rs` to `crates/loader-json/Cargo.toml` (and reuse `memchr`, already in `Cargo.lock`). Do **not** block on dependency approval.
- **Status:** Pending user authorization to start

---

## 1. Problem & Motivation

Currently, `JsonLoader` ([crates/loader-json/src/lib.rs](file:///home/simon/source/obj/crates/loader-json/src/lib.rs#L186-L284)) parses **every** JSON file into a full heap-allocated `serde_json::Value` DOM (`BTreeMap` + heap `String` keys + heap `String` values + `Vec`s) on every callback:
- `JsonLoader::scan()` builds a full `serde_json::Value` DOM (~55–70 heap allocations per ~600-byte Musenalm `contents` file — ~8 million `malloc`/`free` calls per 134k-file scan!), only for `Predicate` or `scan::matches` to read 1 field or scan scalars and immediately drop the entire DOM.
  - On Musenalm, `scan_worker_ms` burns **~775 ms of worker CPU** per full `contents` scan (`Q116`–`Q120`), **~414 ms** on `Q025` (`FTS "Lied"`), and **~320 ms** on `Q026` (`FTS "Der"`).
- `JsonLoader::records()` / `inline_records()` likewise builds a full `serde_json::Value` DOM before `obj-core`'s streaming walker (`walk.rs`) traverses it via `Record::read`, burning **~900 ms of worker decode CPU** during Musenalm builds.

Meanwhile, `obj_core::Record` ([crates/core/src/model/record.rs](file:///home/simon/source/obj/crates/core/src/model/record.rs#L19-L37)) is **already a shallow, zero-copy streaming visitor trait** (`fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error>`).

### Solution

Replace `serde_json::Value` inside `crates/loader-json` with a zero-DOM SIMD JSON adapter built on **`sonic-rs`** (AVX2/SSE4.2 on x86_64, NEON on ARM64):

1. **`SonicRecord<'a>` implementing `obj_core::Record` over `sonic_rs::LazyValue<'a>`:**
   - Parses/validates input bytes once into a borrowed `LazyValue<'a>` without building a `BTreeMap`/`Vec`/`String` DOM.
   - Emits `Event::Text(&str)` zero-copy directly from `bytes` whenever unescaped (falling back to `sonic_rs::from_str::<String>` only on strings containing `\`).
   - Emits `Event::Number(&str)` directly from `LazyValue::as_raw_str().trim()` — preserving **exact arbitrary-precision decimal spellings** (e.g. `123456789012345678901234567890`, `1.808e3`, `1808.0`) with zero heap allocation!
   - Iterates objects and arrays lazily via `sonic_rs::to_object_iter` / `sonic_rs::to_array_iter`, stopping immediately on `ControlFlow::Break(())` — so a query reading `"incipit_statement"` (`Q120`) or `"contributors"` (`Q116`–`Q118`, `Q096`) SIMD-skips all other 27 keys with **zero heap allocations**!
2. **SIMD raw-byte fast-reject + zero-DOM streaming FTS scan (`crates/loader-json/src/scan.rs`):**
   - For FTS verification (`matches_lazy`):
     - **Fast-reject:** If `memchr::memchr(b'\\', raw_bytes).is_none()` AND `scan_bytes(finder, raw_bytes, scratch)? == false`, return `Ok(false)` **immediately without walking JSON at all**! (Eliminates JSON traversal on false positives like `Q026` `FTS "Der"`, where 33k of 52k candidates don't match!)
     - **Zero-DOM scalar walk:** Otherwise walk `LazyValue` scalars (`String` and `Number` only — never object keys, booleans, or `null`) via `to_object_iter` / `to_array_iter`, returning `Ok(true)` on the first matching span!
3. **Reuse `SonicRecord` across `scan()`, `records()`, `inline_records()`, and `decode()`:**
   - Speeds up **both** query scanning AND cold index builds / refreshes / structured `FileDelivery::Record` delivery, with **zero changes to `obj-core` APIs, index format, or persistence**!

---

## 2. Scope & Hard Constraints

Before starting, read and follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.

### In scope
- Adding `sonic-rs` (exact pinned version, matching workspace convention) and `memchr = "=2.8.3"` to `crates/loader-json/Cargo.toml` and updating `Cargo.lock`.
- Adding `crates/loader-json/src/record.rs` (with `record.test.rs`) implementing `SonicRecord<'a>` (`obj_core::Record`) over `sonic_rs::LazyValue<'a>`, with strict JSON validation, escaped string handling, arbitrary-precision raw numbers, and depth limit (`<= 128`).
- Updating `crates/loader-json/src/scan.rs` with the raw-byte `\`-free fast-reject + zero-DOM `LazyValue` scalar walker.
- Updating `crates/loader-json/src/lib.rs` so `scan()`, `records()`, `inline_records()`, and `decode()` use `SonicRecord` + `scan::matches_lazy` instead of `serde_json::Value`.
- Moving `serde_json` to `[dev-dependencies]` in `crates/loader-json/Cargo.toml` if no longer used in `crates/loader-json/src/` (keep it in `[dev-dependencies]` for tests and examples).
- Comprehensive unit & integration tests (in `.test.rs` files) + full workspace validation and Musenalm before/after benchmarks (both build time AND 150-query pass!).

### Out of scope (do NOT do these)
- **Do NOT** change `obj-core` public APIs, index structures, or on-disk persistence formats (`persist.rs`).
- **Do NOT** add `sonic-rs` to `crates/core/Cargo.toml` — keep `obj-core` format-agnostic; `sonic-rs` belongs strictly in `crates/loader-json`.
- **Do NOT** introduce `unsafe` code (use safe `sonic-rs` APIs: `from_slice`, `to_object_iter`, `to_array_iter`, NOT `_unchecked` APIs on untrusted input!).
- **Do NOT** edit `docs/human/` or commit directly to `main`.

---

## 3. Detailed Step-by-Step Implementation Plan

---

### Step 1: Add `sonic-rs` and `memchr` to `crates/loader-json/Cargo.toml`

**File:** `crates/loader-json/Cargo.toml`

1. Add `sonic-rs` (pin the latest stable release available on crates.io, e.g., `sonic-rs = "=0.5.x"` — check the resolved version after `cargo update -p sonic-rs` and pin it with `=` to match the workspace's exact-version convention) and `memchr = "=2.8.3"` (already in `Cargo.lock` via `obj-core`) under `[dependencies]`.
2. Note on `--offline`: You will need one online `cargo check -p obj-loader-json` / `cargo fetch` to download `sonic-rs` and update `Cargo.lock`. Once `Cargo.lock` is updated, all subsequent validation commands must pass with `--locked --offline`.
3. Verify `sonic-rs`'s exact `LazyValue` / `JsonType` / `to_object_iter` / `to_array_iter` API on the pinned version before writing Step 2:
   - Check `sonic_rs::from_slice::<sonic_rs::LazyValue<'_>>(bytes)`:
     - Verify whether `from_slice::<LazyValue>(bytes)` strictly validates malformed JSON (e.g., `"{"`, `"[1,]"`, `"{} trailing"`, `"{\"a\": [1, 2}"`, invalid UTF-8, invalid escape `"\"\\z\""`, invalid number `"01"` / `"1."` / `"NaN"`).
     - **IMPORTANT:** If `from_slice::<LazyValue>(bytes)` does NOT validate nested tokens eagerly on its own, verify what `sonic-rs` function validates strictly on ingestion (`records()` / `inline_records()`): e.g., `to_object_iter` / `to_array_iter` validates every element it walks (and during `records()`, `walk.rs` walks EVERY field and element of the document anyway when `auto_fts = true`! When `auto_fts = false` and no field matches a subtree, unvisited subtrees would NOT be walked by `walk.rs`, so for `records()` / `inline_records()` ensure the entire JSON document is validated — e.g., verify with a test like `{"ok": 1, "bad": [1, ]}` with `auto_fts = false`!).
     - Test `sonic_rs::LazyValue::get_type()`, `as_bool()`, `as_raw_str()`, `as_str()` on BOTH unescaped strings (`"hello"`) AND escaped strings (`"Fa\u0075st"`, `"a\"b"`, `"a\\b"`, `"\\uD83C\\uDF89"`).

---

### Step 2: Implement `SonicRecord<'a>` in `crates/loader-json/src/record.rs`

**New files:** `crates/loader-json/src/record.rs`, `crates/loader-json/src/record.test.rs`

1. Define `SonicRecord<'a>` (comment all structs per `docs/human/coding_style.md`):
   ```rust
   /// Zero-DOM borrowed JSON record backed by a `sonic_rs::LazyValue`.
   ///
   /// Streams only the values visited by the caller, borrowing unescaped strings
   /// and exact arbitrary-precision number tokens directly from the input buffer.
   pub(crate) struct SonicRecord<'a> {
       value: sonic_rs::LazyValue<'a>,
       path: &'a Path,
       depth: usize,
   }
   ```
   *(Keeping `path: &'a Path` lets any parse/format error include `format!("{}: {e}", self.path.display())`, matching `loader.test.rs:182` `error.failed_files()[0].message.contains("bad.json")`!)*
2. Provide constructors:
   - `pub(crate) fn parse<'a>(path: &'a Path, bytes: &'a [u8]) -> Result<Self, Error>`:
     - Reject invalid UTF-8 or malformed JSON via `sonic_rs::from_slice::<sonic_rs::LazyValue<'a>>(bytes)` (mapping errors to `Error::Reader(format!("{}: {e}", path.display()))`).
     - Validate complete JSON syntax if `from_slice::<LazyValue>` is lazy on nested errors (test with `{"a": [1, ]}` and `{"a": invalid}`!). If `from_slice::<LazyValue>` already rejects all malformed nested JSON and trailing tokens, assert that in `record.test.rs`!
     - Return `Ok(Self { value, path, depth: 0 })`.
   - `pub(crate) fn lazy(&self) -> &sonic_rs::LazyValue<'a> { &self.value }`
3. Implement `decode_json_string(raw: &str, path: &Path) -> Result<Cow<'_, str>, Error>`:
   - Assert `raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"')`.
   - Let `inner = &raw[1..raw.len() - 1];`
   - **Zero-copy fast path:** If `memchr::memchr(b'\\', inner.as_bytes()).is_none()`:
     - Return `Ok(Cow::Borrowed(inner))`! (**Zero allocation!**)
   - **Escaped slow path:**
     - Decode with `sonic_rs::from_str::<String>(raw)` (handles `\uXXXX`, UTF-16 surrogate pairs like `\uD83C\uDF89` → `🎉`, `\"`, `\\`, `\n`, `\t`, etc.), returning `Ok(Cow::Owned(decoded))`.
4. Implement `obj_core::Record for SonicRecord<'_>`:
   ```rust
   const DEPTH_MAX: usize = 128;
   ```
   - Check `if self.depth > DEPTH_MAX { return Err(Error::DepthLimit); }`.
   - Match `self.value.get_type()`:
     - `JsonType::Null` => `let _ = emit(Event::Null)?;`
     - `JsonType::Boolean` =>
       - `let b = self.value.as_bool().ok_or_else(|| self.err("invalid boolean"))?;`
       - `let _ = emit(Event::Bool(b))?;`
     - `JsonType::Number` =>
       - `let raw = self.value.as_raw_str().trim();`
       - `assert!(!raw.is_empty());`
       - `let _ = emit(Event::Number(raw))?;`
       - *(Preserves arbitrary precision like `123456789012345678901234567890` and exact spellings like `1.808e3` with zero allocation!)*
     - `JsonType::String` =>
       - `let text = decode_json_string(self.value.as_raw_str(), self.path)?;`
       - `let _ = emit(Event::Text(text.as_ref()))?;`
     - `JsonType::Array` =>
       - `if emit(Event::Array)?.is_break() { return Ok(()); }`
       - Iterate `sonic_rs::to_array_iter(self.value.as_raw_str())`:
         - For each `entry`:
           - `let item = entry.map_err(|e| self.err(e))?;`
           - `let child = SonicRecord { value: item, path: self.path, depth: self.depth + 1 };`
           - `if emit(Event::Element(&child))?.is_break() { break; }`
     - `JsonType::Object` =>
       - `if emit(Event::Object)?.is_break() { return Ok(()); }`
       - Iterate `sonic_rs::to_object_iter(self.value.as_raw_str())`:
         - For each `entry`:
           - `let (key, val) = entry.map_err(|e| self.err(e))?;`
           - `let child = SonicRecord { value: val, path: self.path, depth: self.depth + 1 };`
           - `if emit(Event::Field(key.as_ref(), &child))?.is_break() { break; }`
   - **Check escaped object keys:** Verify in `record.test.rs` that `to_object_iter` yields the **unescaped** key string for `{"a\u0062": 1}` → `"ab"` and `{"a\"b": 1}` → `a"b`! If `to_object_iter` returns raw keys (check docs/tests!), decode keys with the same `decode_json_string` helper.
   - **Check duplicate JSON keys:** Verify whether any existing test in the workspace uses duplicate JSON keys in one object. If `obj-core` requires unique keys per `Record` contract (`record.rs:6`) and you want to be defensive against malformed/duplicate-key inputs, check `loader.test.rs` & `core` tests — standard JSON documents have unique keys, and `to_object_iter` avoids the `O(K log K)` `BTreeMap` overhead. (Do NOT build a `BTreeMap` or `HashMap` per object in the hot path — that would defeat the zero-DOM speedup!)

---

### Step 3: Zero-DOM SIMD FTS Scanner in `crates/loader-json/src/scan.rs`

**File:** `crates/loader-json/src/scan.rs`

Replace the `serde_json::Value` traversal in `scan.rs` with a zero-DOM `LazyValue` scalar scanner + raw-byte fast-reject:

```rust
/// Match the same decoded string and number spans indexed by whole-record FTS,
/// without allocating a JSON DOM.
pub(super) fn matches(
    term: &TextFinder,
    root: &sonic_rs::LazyValue<'_>,
    path: &Path,
    scratch: &mut String,
) -> Result<bool, Error> {
    let raw = root.as_raw_str().as_bytes();
    // Fast-reject: if the JSON slice contains no backslash escapes at all, every decoded
    // string or number value is a literal substring of `raw`. If `raw` itself does not
    // match `term`, no decoded value inside it can match either.
    if memchr::memchr(b'\\', raw).is_none() && !scan_bytes(term, raw, scratch)? {
        return Ok(false);
    }
    matches_node(term, root, path, 0, scratch)
}
```

Implement `matches_node(term, node, path, depth, scratch) -> Result<bool, Error>`:
- Check `if depth > DEPTH_MAX { return Err(Error::DepthLimit); }`.
- Match `node.get_type()`:
  - `JsonType::String` =>
    - `let text = decode_json_string(node.as_raw_str(), path)?;`
    - `scan_bytes(term, text.as_bytes(), scratch)`
  - `JsonType::Number` =>
    - `scan_bytes(term, node.as_raw_str().trim().as_bytes(), scratch)`
  - `JsonType::Array` =>
    - Iterate `sonic_rs::to_array_iter(node.as_raw_str())`:
      - Return `Ok(true)` immediately on the first matching element!
  - `JsonType::Object` =>
    - Iterate `sonic_rs::to_object_iter(node.as_raw_str())`:
      - Ignore the key (FTS NEVER searches JSON object keys — verified by `loader.test.rs:146`!), call `matches_node` on the value, and return `Ok(true)` immediately on the first match!
  - `JsonType::Boolean | JsonType::Null` => `Ok(false)` (FTS NEVER searches booleans or `null` — verified by `loader.test.rs:150`!).

**Double-check soundness of the raw-byte fast-reject:**
- Case-sensitive (`CaseSensitivity::Sensitive`): without `\`, every decoded JSON string value and every JSON number token appears verbatim as a byte slice inside `raw`. If `raw` does not contain `needle`, no substring of `raw` can contain `needle`. **100% sound.**
- Case-insensitive (`CaseSensitivity::Insensitive`): `obj-core`'s Unicode case folding (`fold_into`) is strictly per-scalar (`char -> 1..3 chars`, independent of surrounding context). Therefore, for any substring `sub` of `raw`, `fold(sub)` is a substring of `fold(raw)`. If `fold(raw)` does not contain `fold(needle)`, `fold(sub)` cannot contain `fold(needle)`. **100% sound.**
- When `raw` DOES match `term` (including if `term` only matched an object key like `"only_key"` or a boolean `"true"`): the fast-reject does NOT fire, and `matches_node` walks actual string/number values to confirm — so `"only_key"` and `"true"` still return `Ok(false)`!
- When `raw` contains ANY `\` (like `"Fa\u0075st"`): `memchr(b'\\', raw).is_some()`, so the fast-reject is bypassed and `matches_node` decodes escaped strings properly!

---

### Step 4: Wire `SonicRecord` into `JsonLoader` in `crates/loader-json/src/lib.rs`

**File:** `crates/loader-json/src/lib.rs`

1. Add `mod record;` and remove the `serde_json::Value` `parse()` function.
2. Update the four `FileLoader` methods on `JsonLoader`:
   - `records`:
     ```rust
     let row = record::SonicRecord::parse(input.path, input.bytes)?;
     let id = self.id(input.path)?;
     emit(0..input.version.len, id.as_ref(), &row)
     ```
   - `inline_records`:
     ```rust
     let row = record::SonicRecord::parse(input.path, input.bytes)?;
     emit(0..input.version.len, id, &row)
     ```
   - `decode`:
     ```rust
     let row = record::SonicRecord::parse(hit.path, bytes)?;
     emit(&row)
     ```
   - `scan`:
     ```rust
     let row = record::SonicRecord::parse(query.hit().path, bytes)?;
     query.evaluate_with_text(&row, scratch, |finder, buf| {
         scan::matches(finder, row.lazy(), query.hit().path, buf)
     })
     ```
3. **Important check on `records()` validation when `auto_fts == false`:**
   - Remember: when `Settings { fields: vec![], auto_fts: false }`, `obj-core`'s `walk.rs` may NOT call `row.read(...)` on unindexed subtrees.
   - Verify whether `sonic_rs::from_slice::<LazyValue>(bytes)` rejects malformed nested JSON even if you never iterate into it (e.g. `{"ok": 1, "bad": [1, ]}` or `{"a": "\uZZZZ"}` or `{"a": 1} garbage`).
   - If `from_slice::<LazyValue>` skips validating some nested tokens (like escapes inside unvisited strings), add a lightweight `validate_json(bytes)` check in `records()` / `inline_records()` (or `sonic_rs::from_slice::<serde::de::IgnoredAny>(bytes)` ONLY on ingestion if needed — benchmark first! `from_slice::<LazyValue>` in `sonic-rs` uses the SIMD structural parser and may already validate everything; verify empirically with unit tests!).
4. Check if `serde_json` can be moved from `[dependencies]` to `[dev-dependencies]` in `crates/loader-json/Cargo.toml` (cleanly keeping it available for `loader.test.rs`, `index.test.rs`, `bench_musenalm_json`, `bench_amazon_reviews`).

---

### Step 5: Comprehensive Tests (`crates/loader-json/src/record.test.rs` & `loader.test.rs`)

Add thorough unit tests in `crates/loader-json/src/record.test.rs`:
1. **All 6 JSON root types:** `null`, `true`, `false`, numbers (`0`, `-42`, `1.808e3`, `123456789012345678901234567890`), strings (plain + Unicode `"Frühling"`, `"🎉"`), arrays, objects — verify `Value::from_record(&SonicRecord::parse(...))` matches `serde_json::Value` identically!
2. **Escaped strings & escaped object keys:**
   - `"Fa\u0075st"` → `"Faust"`
   - `"a\"b\\c\nd\te"` → exact unescaped text
   - UTF-16 surrogate pair `"\uD83C\uDF89"` → `"🎉"`
   - Escaped object key `{"ke\u0079": "val"}` → field name `"key"`
3. **Raw-byte fast-reject soundness & edge cases (`scan::matches`):**
   - Plain string match (`"Almanach"`), plain string miss (fast-rejected).
   - Escaped string match (`"Fa\u0075st"` matching `"Faust"` — proves `\` bypasses fast-reject!).
   - Object-key non-match (`{"only_key": "other"}` searching `"only_key"` → `false`, proves raw match still verifies values!).
   - Boolean & null non-match (`{"flag": true, "empty": null}` searching `"true"` / `"null"` → `false`).
   - Number substring match (`{"n": 123456789012345678901234567890}` searching `"4567890"` → `true`).
   - Case-insensitive Unicode folding (`{"s": "Straße"}` searching `"STRASSE"` → `true`; `{"s": "Frühling"}` searching `"FRÜHLING"` → `true`).
4. **Malformed JSON & depth limit:**
   - Reject `"{"`, `""`, `"[1,]"`, `"{} trailing"`, `"{\"a\": [1, 2}"`, invalid UTF-8 bytes `&[0xFF, 0xFE]`, and invalid escape `"\"\\z\""` — verify error message includes the filename, even when `Settings { fields: vec![], auto_fts: false }`!
   - Deeply nested JSON (> 128 levels of `[[[...]]]`) returns `Error::DepthLimit` (no stack overflow!).
5. **Early `ControlFlow::Break(())`:**
   - Verify a `Visitor` that returns `Break(())` on `Event::Array` or `Event::Object` or on the first matching `Event::Field` returns `Ok(())` cleanly.

---

## 4. Validation & Benchmark Plan

### Mandatory test & lint checks (run in integration worktree)

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings
cargo clippy -p obj-cli --no-default-features --all-targets --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test --workspace --doc --all-features --locked --offline
cargo test -p obj-core --no-default-features --locked --offline
cargo test -p obj-cli --no-default-features --all-targets --locked --offline
```

### Benchmarks (paired alternating passes vs base `main` in release mode)

```bash
cargo build --release --locked --offline -p obj-loader-json --example bench_musenalm_json
./target/release/examples/bench_musenalm_json > /tmp/warmup.json
./target/release/examples/bench_musenalm_json > /tmp/run1.json
./target/release/examples/bench_musenalm_json > /tmp/run2.json
./target/release/examples/bench_musenalm_json > /tmp/run3.json
```

Record and compare **both**:
1. **7-collection build wall time & `worker_decode_ms`** (expected large drop in `worker_decode_ms` and build time!).
2. **Full 150-query pass** and per-query `ms` + `scan_worker_ms` across all scanned queries, especially:
   - `Q116`–`Q120`, `Q097`, `Q098` (133,948 `contents` scans)
   - `Q096`, `Q099`, `Q025`, `Q026`, `Q078`, `Q145`, `Q076`, `Q023`
   - `Q014`, `Q015`, `Q105`–`Q108`, `Q128`–`Q130` (`agents` — larger 4–20 KB JSON files where zero-DOM shines brightest!)

### Acceptance criteria

1. **Correctness:**
   - All workspace tests, doc tests, and clippy checks pass with `-D warnings` (all-features and no-default-features, `--locked --offline`).
   - In `bench_musenalm_json`, 150/150 `page_size_ok == true`, and **150/150 exact match on every query total and `scan_files_opened`** vs base `main` (zero behavioral change!).
   - All `loader.test.rs`, `index.test.rs`, and new `record.test.rs` tests pass.
2. **Performance:**
   - Significant reduction in `scan_worker_ms` (target: ≥3× lower worker CPU in `JsonLoader::scan`) and meaningful wall-time speedup on scanned queries (`Q116`–`Q120`, `Q097`, `Q098`, `Q025`, `Q026`, `Q096`, `Q099`, `agents` queries).
   - No regression in build wall time (expected improvement in `worker_decode_ms` and total build time).
   - Zero change in persisted cache size/format.

---

## 5. Common Pitfalls Checklist (Read Before Coding)

- [ ] **Pin exact version in `Cargo.toml`:** Match workspace style (`sonic-rs = "=0.5.x"`, `memchr = "=2.8.3"`) and commit `Cargo.lock` so `--locked --offline` passes.
- [ ] **Do NOT use `sonic_rs::*_unchecked` on untrusted file bytes:** Always use safe, validating `from_slice` / `to_object_iter` / `to_array_iter`.
- [ ] **Test escaped strings & keys explicitly:** `"Fa\u0075st"`, `"\"\\n"`, surrogate pairs `"\uD83C\uDF89"`, and escaped object keys `{"ke\u0079": 1}`.
- [ ] **Preserve arbitrary-precision numbers:** Emit `Event::Number(node.as_raw_str().trim())` — NEVER round-trip numbers through `f64` or `i64`!
- [ ] **FTS must NOT match object keys, booleans, or `null`:** Only `JsonType::String` and `JsonType::Number` values are passed to `scan_bytes` inside `matches_node`.
- [ ] **Bypass raw-byte fast-reject whenever `\` is present:** Otherwise `"Fa\u0075st"` would falsely reject `"Faust"`.
- [ ] **Enforce `DEPTH_MAX = 128`:** Prevent stack overflow on adversarial deeply nested JSON.
- [ ] **Validate malformed JSON even with `auto_fts = false`:** Test `{"ok": 1, "bad": [1, ]}` and `"{"` with `Settings { fields: vec![], auto_fts: false }`.
- [ ] **Style rules:** Comment all structs (`docs/human/coding_style.md`), keep tests in `.test.rs` files, add assertions for invariants (`docs/human/TIGER_STYLE.md`).

## Blocked pending performance acceptance

On 2026-12-01 the implementation and full validation were pushed to `integration/sonic-rs-zero-dom-json-loader` in `/home/simon/source/obj-integration-sonic-rs-zero-dom-json-loader`. Implementation commit `8f81c0d72f` and benchmark commit `af660f9d85` are available on the configured remote. All eight required checks and 150/150 query totals, page sizes, and scan-open counts pass. The 84 fixed-layout segment files are byte-identical and both caches occupy 61,654,532 bytes.

The remaining decision is whether to accept the aggregate 2.48× improvement in summed scan-worker elapsed time against the 3× target. Across eight alternating measured pairs the suite fell from 1,170.556 to 1,028.242 ms, scan workers from 10,298.668 to 4,158.653 ms, and build-only wall time from 345.134 to 322.431 ms. Q014 increased from 8.13 to 8.46 ms. Per-query and per-collection measurements are in `docs/ai/generated/sonic-rs-zero-dom-json-loader.json` on the integration branch.

Accepting these measurements permits the completion report and merge review. Keeping 3× as a release requirement leaves the integration branch open for another profiling and optimization pass, particularly on nested agents records. The recommendation is to accept the measured improvement and retain the benchmark for subsequent tuning. Resume on this branch when the user gives their decision.

## Implementation report

- **Task identifier:** `sonic-rs-zero-dom-json-loader`
- **Completion date:** 2026-12-01
- **Base commit:** `821f702262` (`main`)
- **Integration branch:** `integration/sonic-rs-zero-dom-json-loader`
- **Implementation commits:**
  - `8f81c0d72f` — `Stream validated JSON records and reuse root field layouts`
  - `af660f9d85` — `Record same-fixture paired benchmarks for the lazy JSON loader`
- **Subtasks / contributing branches:** None (implemented directly on the integration branch).

### Summary of implemented changes

- Replaced eager `serde_json::Value` DOM parsing in `crates/loader-json` with a zero-DOM SIMD-backed `SonicRecord` (`crates/loader-json/src/record.rs`) using pinned `sonic-rs = "=0.5.12"` and `memchr = "=2.8.3"`, moving `serde_json` to `[dev-dependencies]`.
- Added per-worker root-object punctuation/field layout reuse (`crates/loader-json/src/layout.rs`, stored inside `JsonScratch`) so consecutive records sharing the same root shape validate and slice fields without re-allocating field names or rebuilding DOM maps, falling back cleanly to `sonic_rs::to_object_iter` on any shape or syntax mismatch.
- Added strict validation parity covering Unicode escape hex digits and surrogate pairs (`validate_unicode_escapes`), unescaped control characters, arbitrary-precision raw number spelling, last-key-wins duplicate-key handling, and `DEPTH_MAX = 128` enforcement.
- Replaced DOM-backed FTS scanning with direct borrowed scalar value scanning (`crates/loader-json/src/scan.rs`) with an escape-aware raw-byte fast reject and duplicate-key shadowing checks for nested objects.
- Added comprehensive unit, mutation-fuzz, and integration tests in `crates/loader-json/src/record.test.rs` and `crates/loader-json/src/loader.test.rs`.

### Validation outcomes

All eight required workspace formatting, clippy, and test commands passed on `8f81c0d72f`:
- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings`
- `cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings`
- `cargo clippy -p obj-cli --no-default-features --all-targets --locked --offline -- -D warnings`
- `cargo test --workspace --all-targets --all-features --locked --offline`
- `cargo test --workspace --doc --all-features --locked --offline`
- `cargo test -p obj-core --no-default-features --locked --offline`
- `cargo test -p obj-cli --no-default-features --all-targets --locked --offline`

### Benchmark comparison (paired alternating release runs vs `821f702262`)

Detailed per-query and per-collection results are recorded in `docs/ai/generated/sonic-rs-zero-dom-json-loader.json` (1 excluded warmup + 8 alternating measured pairs on the Musenalm 148,486-file / 150-query benchmark):

- **150-query pass median (wall):** `1,170.556 ms → 1,028.242 ms` (**−142.314 ms / −12.2%**)
- **Summed `scan_worker_ms` median:** `10,298.668 ms → 4,158.653 ms` (**2.48× faster / −59.6%**; `contents` `2.97×`, `entries` `2.47×`, `items` `2.65×`, `agents` `1.47×`)
- **Build-only median (wall):** `345.134 ms → 322.431 ms` (**−22.703 ms / −6.6%**)
- **Build `worker_decode_ms` median:** `952.673 ms → 383.108 ms` (**2.49× faster / −59.8%**)
- **Parity & cache invariance:** 150/150 exact match on totals, page sizes, and `scan_files_opened`; all 84 fixed-layout persisted segment files are byte-identical (`61,654,532` bytes).

### Approved deviations and remaining limitations

- **Approved performance acceptance:** On 2026-12-01, the user explicitly accepted the aggregate `2.48×` scan-worker speedup (against the initial `3×` aspiration) and authorized completing and merging the branch.
- **Known remaining optimization opportunities (out of scope for this task):**
  - Nested objects in `record.rs::object()` collect and sort `Vec<(FastStr, LazyValue)>` per visit, shifting nested parsing work into `worker_insert_ms` on deeply nested `agents` files (`agents` build `22.268 → 23.998 ms`, `Q014` `8.13 → 8.46 ms`).
  - `layout.rs::simple_value_len` handles integer digits fast but falls back to `layout.prepare()` on decimals/exponents.

### Worktree and cleanup status

- **Integration worktree:** `/home/simon/source/obj-integration-sonic-rs-zero-dom-json-loader` (scheduled for removal immediately after merge into `main`).
- **Obsolete untracked task copies:** `docs/ai/blocked/sonic-rs-zero-dom-json-loader.md` and `docs/ai/current/sonic-rs-zero-dom-json-loader.md` in `/home/simon/source/obj` are removed after pushing this completed report.
