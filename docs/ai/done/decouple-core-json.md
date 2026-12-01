# Task: Decouple `obj-core` from JSON / Format-Specific Decoder Crates

- **Task ID:** `decouple-core-json`
- **Target Integration Branch:** `integration/decouple-core-json`
- **Target Integration Worktree:** `../obj-integration-decouple-core-json`
- **Base Revision:** `main` (`b3324f8114`)
- **Format Versions:** Unchanged (`SEG_FORMAT_VERSION = 4`, `MANIFEST_FORMAT_VERSION = 7`)
- **Status:** Design locked — pending user authorization to start

---

## 1. Problem & Motivation

`obj-core`'s engine (`ingestion/`, `storage/`, `index/`, `query/`, `model/`) is already format-agnostic at the architecture level — everything runs on `Record` events and `FileLoader`. However, `crates/core/Cargo.toml` still pulls in `serde_json`, `quick-xml`, and `htmlize` unconditionally, and three small spots outside `helpers/` borrow utilities from `serde_json`:

1. **`crates/core/src/model/path.rs:41`** — `Display for Path` calls `serde_json::to_string(k)` only to quote/escape bracketed field keys like `["a.b"]`.
2. **`crates/core/src/query/parser.rs:608`** — `Parser::quoted_key` calls `crate::helpers::json_string(...)` (backed by `serde_json::from_slice`) only to unescape double-quoted bracket keys like `["foo\u0020bar"]`, even though `Parser::string` right above it already unescapes query strings in plain Rust.
3. **`crates/core/src/model/literal.rs:62`** — `SerializableValue::serialize` for `Literal::Number` calls `serde_json::Number::from_str(n)`. Because `serde_json` has `arbitrary_precision` enabled, that emits the `serde_json`-private magic struct `"$serde_json::private::Number"`, which is *less* format-agnostic (non-JSON Serde serializers like TOML/CBOR/bincode reject it).
4. **Unconditional format-decoder dependencies in `crates/core/Cargo.toml:13-16`:** `serde_json`, `quick-xml`, and `htmlize` are unconditional dependencies instead of optional ingestion-helper features.
5. **Minor JSON wording leaks** in core diagnostics/methods (`NumberKey::to_json_string`, `NumberError` messages, `Parser::path` error `"expected JSON record path"`, and doc comments).

Goal: **Zero JSON code and zero `serde_json` / `quick-xml` / `htmlize` dependencies anywhere in `obj-core` outside opt-in ingestion helpers under `helpers/`.**

---

## 2. Locked Scope, Non-Goals & Architectural Decisions

All decisions below are **final**. Do not deviate from them.

### Locked Decisions

1. **Keep `serde` as a core dependency (not removed).**
   - `serde` is format-agnostic and powers `Query`, `Term`, `Settings`, `FieldType`, `MatchEvidence`, domain keys, `SerializableValue`, and the blanket `impl<T: Serialize> Record for T` adapter in `crates/core/src/helpers/serde.rs` (note: line 293 of `helpers/serde.rs` checks the string literal `"$serde_json::private::Number"` with zero dependency on `serde_json` — keep that string check so callers passing `serde_json::Value` with `arbitrary_precision` still preserve exact decimals through `Record`!).
2. **Eliminate all 3 `serde_json` call sites outside `helpers/`:**
   - **`crates/core/src/model/path.rs` (`Display for Path`):**
     - Replace `serde_json::to_string(k)` with a small plain-Rust `write_quoted_key(k: &str, out: &mut String)` helper that writes `"..."`, escaping `"`, `\`, `\b` (`\u{08}`), `\f` (`\u{0C}`), `\n`, `\r`, `\t`, and any remaining control characters `0x00..=0x1F` as `\u00xx` (lowercase hex, matching RFC 8259 / previous `serde_json::to_string` output byte-for-byte with zero extra `String` allocation!).
   - **`crates/core/src/query/parser.rs` (`Parser::quoted_key`):**
     - Replace `crate::helpers::json_string(token.as_bytes())` with a plain-Rust `unescape_double_quoted_key(inner: &str) -> Result<String, &'static str>` helper in `parser.rs`:
       - Supports `\"`, `\\`, `\/`, `\b`, `\f`, `\n`, `\r`, `\t`, and `\uXXXX` including UTF-16 surrogate pairs (`0xD800..=0xDBFF` followed immediately by `\u` + `0xDC00..=0xDFFF`).
       - Rejects unescaped ASCII control characters (`0x00..=0x1F`), unknown escape letters, truncated `\uXXXX`, invalid hex, and lone/unpaired surrogates.
       - Produces 100% identical decoded keys and error behavior to `helpers::json_string` with zero `serde_json` dependency.
   - **`crates/core/src/model/literal.rs` (`SerializableValue::serialize` for `Literal::Number`):**
     - Replace `serde_json::Number::from_str(n)` with format-agnostic Serde serialization:
       1. If `n.parse::<i64>()` succeeds -> `serializer.serialize_i64(v)`
       2. Else if `n.parse::<u64>()` succeeds -> `serializer.serialize_u64(v)`
       3. Else if `n.parse::<i128>()` succeeds -> `serializer.serialize_i128(v)`
       4. Else if `n.parse::<u128>()` succeeds -> `serializer.serialize_u128(v)`
       5. Else if `n.parse::<f64>().ok().filter(|v| v.is_finite())` succeeds -> `serializer.serialize_f64(v)`
       6. Else -> `serializer.serialize_str(n)` (for arbitrarily large decimals outside `f64` range).
     - Update the doc comment on `SerializableValue` to describe this format-agnostic numeric serialization instead of `serde_json::Number`.
3. **Feature-gate format-specific ingestion helpers in `crates/core/Cargo.toml`:**
   - Mark `serde_json`, `quick-xml`, and `htmlize` as `optional = true` in `[dependencies]`:
     ```toml
     serde_json = { version = "=1.0.154", features = ["arbitrary_precision"], optional = true }
     htmlize = { version = "=1.1.0", default-features = false, features = ["unescape"], optional = true }
     quick-xml = { version = "=0.42.0", default-features = false, optional = true }
     ```
   - Add opt-in helper feature flags in `[features]` (NOT enabled by default):
     ```toml
     json-helpers = ["dep:serde_json"]
     xml-helpers = ["dep:quick-xml"]
     html-helpers = ["dep:htmlize"]
     ```
   - Add `serde_json = { version = "=1.0.154", features = ["arbitrary_precision"] }` under `[dev-dependencies]` in `crates/core/Cargo.toml` so unit tests and doctests continue to build cleanly under `--no-default-features` and `--features file-ingestion` without pulling `serde_json` into normal library dependencies!
   - Gate items in `crates/core/src/helpers/decode.rs`, `crates/core/src/helpers/mod.rs`, and `crates/core/src/helpers/decode.test.rs`:
     - `#[cfg(feature = "json-helpers")]` on `json_from_slice`, `json_string`, `json_unescape`, and their tests.
     - `#[cfg(feature = "xml-helpers")]` on `xml_text` and its tests.
     - `#[cfg(feature = "html-helpers")]` on `html_text`, `html_attribute`, and their tests.
     - Keep `helpers/mod.rs` doctests compiling cleanly under both `--no-default-features` and `--all-features` (gate helper-specific doctest or split format-specific doctests onto each `#[cfg(feature = "...")]` function!).
   - Replace internal test calls to `crate::helpers::json_from_slice` in `crates/core/src/ingestion/files/*.test.rs` (`delta.test.rs`, `files.test.rs`, `index_store.test.rs`, `persist.test.rs`, `tombstones.test.rs`) and `crates/loader-json` (`src/loader.test.rs`, `examples/bench_musenalm_json/main.rs`) with `serde_json::from_slice` directly so `file-ingestion` and `obj-loader-json` do not need `json-helpers` at all!
4. **Clean up cosmetic JSON terminology in core:**
   - Rename `pub(crate) fn to_json_string` -> `pub(crate) fn to_decimal_string` in `crates/core/src/model/number.rs` and its callers (`facet.rs`, `file_filter.rs`, `number.test.rs`).
   - Update JSON-specific error messages and doc comments in core (`crates/core/src/model/number.rs`, `crates/core/src/query/parser.rs`, `crates/core/src/query/mod.rs`, `crates/core/src/ingestion/files/failure.rs`) to format-agnostic wording (`"invalid decimal number token"`, `"expected record path"`, etc.), updating any test assertions that match exact error strings.

### Explicit Non-Goals

- Do **not** remove `serde` from `obj-core` or break `impl<T: Serialize> Record for T`.
- Do **not** remove `helpers::json_*`, `helpers::xml_text`, or `helpers::html_*` — keep them intact as opt-in ingestion helpers behind `json-helpers`, `xml-helpers`, and `html-helpers`.
- Do **not** touch `SEG_FORMAT_VERSION`, `MANIFEST_FORMAT_VERSION`, or any storage/index binary format.
- Do **not** alter `obj-loader-json`'s runtime ingestion (`sonic-rs`).

---

## 3. Step-by-Step Implementation Specification

Follow `docs/human/coding_style.md` and `docs/human/TIGER_STYLE.md` throughout:
- Keep every function `<= 70` lines and every line `<= 100` columns.
- Doc-comment every `struct`, `enum`, and non-obvious helper invariant.
- Put tests in separate `*.test.rs` files.
- Average at least 2 assertions per function; zero `unsafe` code.

### Step 1: Replace the 3 `serde_json` Call Sites in Core

1. **`crates/core/src/model/path.rs`:**
   - Implement `write_quoted_key(key: &str, out: &mut String)` escaping `"`, `\`, `\b`, `\f`, `\n`, `\r`, `\t`, and other control bytes `b < 0x20` as `\u00xx`.
   - Call `write_quoted_key(k, &mut out)` in `Display for Path`.
   - Add unit tests in `model/model.test.rs` verifying round-trip `Display` <-> `FromStr` for keys with quotes, backslashes, control chars (`\x00`, `\x08`, `\x0c`, `\n`, `\r`, `\t`, `\x1f`), dots, spaces, and Unicode (including non-BMP emoji).
2. **`crates/core/src/query/parser.rs`:**
   - Add `unescape_double_quoted_key(inner: &str) -> Result<String, &'static str>` (plus small `parse_hex4` helper to keep functions well under 70 lines).
   - Call it in `Parser::quoted_key` when `quote == '"'`.
   - Add unit tests in `query/filter.test.rs` covering `\"`, `\\`, `\/`, `\b`, `\f`, `\n`, `\r`, `\t`, `\u0020`, surrogate pairs (`\uD834\uDD1E` -> `𝄞`), lone high/low surrogates rejected, control chars rejected, and invalid escapes rejected.
3. **`crates/core/src/model/literal.rs`:**
   - Replace `serde_json::Number::from_str(n)` in `SerializableValue::serialize` with `i64` -> `u64` -> `i128` -> `u128` -> finite `f64` -> `str`.
   - Add/expand unit tests in `model/model.test.rs` verifying signed negative integers, `u64::MAX`, `u128`, finite floats, and out-of-range decimals (`"1e500"` -> string fallback).

### Step 2: Feature-Gate Format Helpers & Clean Up Terminology

1. **`crates/core/Cargo.toml`:**
   - Make `serde_json`, `htmlize`, `quick-xml` optional; add `json-helpers`, `xml-helpers`, `html-helpers` features; add `serde_json` to `[dev-dependencies]`.
2. **`crates/core/src/helpers/decode.rs`, `helpers/mod.rs`, `helpers/decode.test.rs`:**
   - Gate JSON, XML, and HTML helper functions, re-exports, doctests, and unit tests behind `json-helpers`, `xml-helpers`, and `html-helpers` respectively (avoid dead-code warnings when all three features are disabled!).
3. **Test & Example Cleanup:**
   - Update `crates/core/src/ingestion/files/{delta,files,index_store,persist,tombstones}.test.rs` and `crates/loader-json/{src/loader.test.rs,examples/bench_musenalm_json/main.rs}` to call `serde_json::from_slice` directly instead of `obj_core::helpers::json_from_slice`.
4. **Terminology Cleanup:**
   - Rename `NumberKey::to_json_string` -> `NumberKey::to_decimal_string` across `model/number.rs`, `model/number.test.rs`, `query/facet.rs`, `query/file_filter.rs`.
   - Replace stray `"JSON"` wording in core error messages and doc comments (`model/number.rs`, `query/parser.rs`, `query/mod.rs`, `ingestion/files/failure.rs`).

---

## 4. Incremental Commit Plan

1. **Commit 1 (`replace core serde_json call sites`):** Plain-Rust `write_quoted_key` in `model/path.rs`, `unescape_double_quoted_key` in `query/parser.rs`, format-agnostic numeric serialization in `model/literal.rs`, and unit tests.
2. **Commit 2 (`feature-gate format helpers + terminology cleanup`):** Feature-gate `json-helpers`, `xml-helpers`, `html-helpers` in `crates/core/Cargo.toml` and `helpers/`, update test callers, rename `to_decimal_string` and clean up core error/doc wording.

---

## 5. Verification Plan

### Required Commands
```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo clippy -p obj-core --no-default-features -- -D warnings
cargo clippy -p obj-core --features file-ingestion -- -D warnings
cargo test --workspace --all-targets --all-features
cargo test -p obj-core --no-default-features
cargo test -p obj-core --features file-ingestion
cargo test -p obj-core --features json-helpers
cargo test -p obj-core --features xml-helpers
cargo test -p obj-core --features html-helpers
```

### Required Dependency & Leak Audit
```bash
# Must print ZERO matches for serde_json, quick-xml, or htmlize:
cargo tree -p obj-core --no-default-features --edges normal | grep -E "serde_json|quick-xml|htmlize" || echo "CLEAN"
cargo tree -p obj-core --features file-ingestion,locale-sort --edges normal | grep -E "serde_json|quick-xml|htmlize" || echo "CLEAN"

# Must print ZERO non-test matches outside crates/core/src/helpers/:
rg "serde_json|quick_xml|htmlize" crates/core/src --glob '!*.test.rs' --glob '!helpers/**' || echo "CLEAN"
```

## Implementation report

Completed 2026-12-02 on `integration/decouple-core-json` from the merged `main` revision `4eb74885fc`. The untracked specification predates two format changes on main. This implementation preserves the actual base versions, SEG 6 and MANIFEST 9, and makes no on-disk changes. The integration worktree is `/home/simon/source/obj-integration-decouple-core-json` and is retained for merge review. There were no subordinate worktrees.

### Implementation

- `053807c558` implements bracket-key formatting and parsing in Rust, including all ASCII controls, escaped punctuation and UTF-16 surrogate pairs. Round-trip tests compare displayed keys byte-for-byte against the previous encoder and exercise invalid escape sequences. Numeric serialization now uses native Serde integer methods through 128 bits, then finite floating point, then the original string if the number is outside that range. The record adapter still accepts exact decimal tokens from arbitrary-precision Serde inputs.
- `e2a9293dfc` introduces independent opt-in `json-helpers`, `xml-helpers`, and `html-helpers` features and gates their exports, tests and documentation examples. Core tests and JSON loader fixtures decode through their own development dependency. Core diagnostics, decimal formatting and public examples use format-neutral terminology. Runtime ingestion in the JSON loader is unaffected.

### Validation

- `cargo fmt --check` passed. Strict Clippy passed for the full workspace with `--all-targets --all-features`, for core with `--no-default-features`, and for core with `--features file-ingestion`.
- `cargo test --workspace --all-targets --all-features` passed all 362 tests (32 CLI, 295 core, 35 JSON loader). All four core doctests also passed with all features enabled.
- Standalone `cargo test -p obj-core` runs passed for every requested feature combination.

| Core feature selection | Unit tests | Doctests |
| --- | ---: | ---: |
| No default features | 159 | 2 |
| file-ingestion | 289 | 2 |
| json-helpers | 161 | 3 |
| xml-helpers | 160 | 2 |
| html-helpers | 161 | 3 |

- The normal dependency trees for minimal core and for `file-ingestion,locale-sort` contain zero references to `serde_json`, `quick-xml`, or `htmlize`. Each helper feature in isolation brings in only its own decoder from that set. A source audit under `crates/core/src`, excluding helper code and test files, found zero decoder references.
- The release Musenalm benchmark returned all 150 expected counts and page sizes over 148,486 records. Both binaries read the same physical fixture using the example's compile-time manifest path. After a warm-up, eight alternating runs per revision measured median query-pass times of 693.35 ms on the base and 694.88 ms on integration (+0.22%). Environment: Linux x86-64, Intel Core i9-13900K, rustc 1.100.0.
