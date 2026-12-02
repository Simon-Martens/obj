# Task: Loader-Declared `Id` & Polymorphic `Relation` Scalar Keys and Auto-Indexed Postings

- **Task ID:** `id-and-relation-scalar-keys`
- **Target Integration Branch:** `integration/id-and-relation-scalar-keys`
- **Target Integration Worktree:** `../obj-integration-id-and-relation-scalar-keys`
- **Base Revision:** `main` (current versions: `SEG_FORMAT_VERSION = 6`, `MANIFEST_FORMAT_VERSION = 9`, `JSON_LOADER_CONFIG_VERSION = 2` -> bump to `7`, `10`, `3`)
- **Status:** Specification locked via `/grill-me` (awaiting explicit user authorization to implement)

---

## 0. Rules & Constraints for the Implementing Agent

Before writing any code, read `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.
- **Worktrees:** Keep the main checkout on `main`. Do all work in `../obj-integration-id-and-relation-scalar-keys` on branch `integration/id-and-relation-scalar-keys`. Never commit or push to `main`.
- **Code Style:**
  - Every function `<= 70` lines; every line `<= 100` columns.
  - Doc-comment every `struct`, `enum`, and subtle invariant.
  - Put all tests in separate `*.test.rs` files (never inline `mod tests { ... }` in production files).
  - Average at least 2 assertions (`assert!` / `debug_assert!`) per non-trivial function.
  - Zero `unsafe` code; zero new crate dependencies.
  - No backwards compatibility for old cache versions is needed (bump format versions cleanly).
- **Do NOT touch `docs/human/`.**

---

## 1. Problem, Motivation & Locked Architectural Decisions

`obj-core` uses loader-owned typing (`loader-owned-domain-types`): loaders emit native `Event::{Date, Time, Datetime, Ip}` values, and `obj-core` stores and queries them as `ScalarKey` postings with zero string coercion.

We are adding two new loader-emitted scalar keys — **`Id`** and **`Relation`** — that **always** receive exact posting indexes (reusing the exact same `FieldSegment` / `FlatFieldStore` posting structure) while tagging their `IndexTarget` as `Id` or `Relation`. This also establishes the exact storage and metadata primitives for the next task (**querying through relation keys across collections**).

### Locked Decisions (Do Not Deviate)

| # | Decision | Exact Rule |
| --- | --- | --- |
| 1 | **`Event` variants** | Add `Event::Id(&'a str)` and `Event::Relation { collection: &'a str, id: &'a str }`, plus helper `Event::relation(collection: Option<&'a str>, id: &'a str) -> Event<'a>` which falls back to `Event::Text(id)` when `collection` is `None` or `""`. |
| 2 | **Borrowed FTS spans** | `Event::Id(id)` and `Event::Relation { id, .. }` contribute `id` directly as a borrowed `&str` span to FTS/regex indexing and verification. Never copy IDs through the 64-byte stack `DomainText` buffer. |
| 3 | **Per-segment `RelationTargets` table** | Each segment owns an immutable `RelationTargets` table (`Vec<Box<str>>`, wrapped in `Arc<RelationTargets>`) mapping target collection names to dense segment-local `u32` IDs (`0, 1, 2, ...`). Unknown/unloaded collection names intern cleanly on demand (the collection may be added later). `repack.rs` / `compact.rs` remaps local `u32` IDs when merging segments. |
| 4 | **Compact polymorphic `ScalarKey`** | `ScalarKey::Id(String)` (`TAG_ID = 13`) and `ScalarKey::Relation { target: u32, id: String }` (`TAG_RELATION = 14`). In `FlatFieldStore`, encode `target` as **big-endian `u32` (`target.to_be_bytes()`)** followed by `id` UTF-8 bytes so `cmp_encoded` stays a single zero-decoding `a[1..].cmp(&b[1..])` ordered by `(target, id)`! |
| 5 | **`IndexTarget` kinds** | Extend `IndexTarget` with `Id(Path)` and `Relation { path: Path, targets: Vec<String> }` (`targets` sorted and deduplicated). Backed by the exact same `FieldIndex` / `FieldSegment` / `FlatFieldStore` engine. Deduplicate against `Settings.fields` so one path never has two postings. |
| 6 | **Mixed types allowed on one path** | `Event::Id`, `Event::Relation`, `Event::Text`, `Event::Number`, and `Event::Null` may coexist on the same field path inside one `FlatFieldStore` posting. `FieldSegment.domain_flags` tracks `DOMAIN_ID` (`16`) and `DOMAIN_RELATION` (`32`). If a path has both `Id` and `Relation`, `IndexTarget` is `Relation { path, targets }`, while `collection.id_fields()` checks both `IndexTarget::Id` and `DOMAIN_ID`. |
| 7 | **Pre-declared + loader-gated dynamic auto-indexing** | Add defaulted `FileLoader::declared_indexes(&self) -> Vec<IndexTarget>` and `FileLoader::has_dynamic_indexes(&self) -> bool` (default `false`). Pre-declared paths get complete presence/null tracking from slot 0 even when `auto_fts == false`. Dynamic auto-creation runs for direct `Collection::build`, `FileLoader`s with `has_dynamic_indexes() == true`, and whenever `auto_fts == true`, setting `FLAG_PARTIAL_PRESENCE = 1 << 6` on dynamically discovered segments. |
| 8 | **Query & comparison semantics** | Query syntax stays unchanged. Plain string literals (`ref = "123"`, `ref != "123"`, `ref ~ "12%"`, `ref >= "a"`, `id = "42"`) match `Event::Id` and `Event::Relation` by their ID string across all target collections in the field (0 scans via ID + K-target union when `direct_strings == false` and no element text strings). Field-to-field: `Relation` vs `Relation` requires matching **both** `collection` AND `id` (`!=` true when collections differ; `<`/`<=`/`>`/`>=`/`~` false when collections differ); `Relation`/`Id` vs `Id`/`Text`/`@record.id` compares the `id` string (so `parent = @record.id` works). |
| 9 | **`Value` (`Literal<'a>`) serialization & display** | Add `Literal::Id(Cow<'a, str>)` and `Literal::Relation { collection: Cow<'a, str>, id: Cow<'a, str> }`. `Literal::Id` serializes as a JSON string `"..."` and displays as `id`. `Literal::Relation` serializes via `SerializableValue` (and `--facets` JSON) as `{"collection": "...", "id": "..."}` and displays in CLI tables/TUI as `collection:id`. |
| 10 | **`JsonLoader` & `obj.json` config** | Add `FieldType::Id` (keeping `FieldType` `Copy`). Add `JsonLoader::with_id_field`, `with_relation(path, Option<impl Into<String>>)` (`None`/`""` stays `Auto`/string), and `relations(...)`. In `obj.json`, `"id"` goes in `"field_types"`, and relations go in a separate `"relations": { "path": "target_collection" }` map. Reject any path configured in both non-`Auto` `field_types` and `relations`. |
| 11 | **Join target convention (for next task)** | Relations join against `@record.id` by default (`FileCatalog` already has O(1) bidirectional `slot <-> row.id`). Expose `relations()`, `id_fields()`, `relation_slots()`, `relation_target_slots()`, and `FileIndex::relations()` as join-prep primitives. |

### Explicit Non-Goals (Do NOT Implement in This Task)
- Do **not** implement cross-collection query execution (`entry.year >= 1800`, `@backlinks`, `SORT BY entry.title`).
- Do **not** add new query syntax for collection-qualified relation literals.
- Do **not** add a forward `slot -> (target, id)` sidecar array.
- Do **not** add any new Cargo dependencies.

---

## 2. Exact Data Structures, Wire Formats & Invariants

### 2.1 `RelationTargets` (`crates/core/src/storage/relations.rs` or inside `storage/field.rs`)

Create a small, dedicated type (recommended: `crates/core/src/storage/relations.rs`, re-exported inside `storage`):

```rust
/// Per-segment intern table mapping target collection names to dense local `u32` IDs.
///
/// Immutable once wrapped in `Arc` at segment seal. An empty table allocates zero bytes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct RelationTargets {
    names: Vec<Box<str>>,
}

impl RelationTargets {
    pub(crate) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.names.len()
    }

    pub(crate) fn names(&self) -> &[Box<str>] {
        &self.names
    }

    /// Return the local `u32` ID for `collection`, interning it if absent.
    /// Rejects empty collection names via assertion.
    pub(crate) fn intern(&mut self, collection: &str) -> Result<u32, Error> {
        assert!(!collection.is_empty());
        if let Some(pos) = self.names.iter().position(|n| n.as_ref() == collection) {
            return Ok(pos as u32);
        }
        let id = u32::try_from(self.names.len())
            .map_err(|_| Error::Storage("segment relation target count exceeds u32".into()))?;
        self.names.push(collection.into());
        assert_eq!(self.names[id as usize].as_ref(), collection);
        Ok(id)
    }

    /// Look up the local `u32` ID for `collection` without allocating.
    pub(crate) fn lookup(&self, collection: &str) -> Option<u32> {
        self.names
            .iter()
            .position(|n| n.as_ref() == collection)
            .map(|pos| pos as u32)
    }

    /// Resolve a stored `u32` target ID back to its collection name.
    pub(crate) fn name(&self, target: u32) -> &str {
        &self.names[target as usize]
    }
}
```

**Why linear scan in `intern` / `lookup`?** A single segment typically references 1–10 target collections; linear scan over a tiny `Vec<Box<str>>` has zero hash overhead and zero extra memory. (If desired, cap `names.len() <= u16::MAX as usize` or `65_536`.)

### 2.2 `FlatFieldStore` Wire Tags & Encoding (`crates/core/src/storage/flat.rs`)

Add right after `TAG_IP_V6 = 12`:
```rust
const TAG_ID: u8 = 13;
const TAG_RELATION: u8 = 14;
const RELATION_HEADER_BYTES: usize = 1 + size_of::<u32>(); // 5 bytes
```

Update compile-time assertions:
```rust
assert!(TAG_IP_V6 < TAG_ID && TAG_ID < TAG_RELATION);
assert!(RELATION_HEADER_BYTES == 5);
```

Exact wire encodings (MUST match `ScalarKey::Ord` byte-for-byte!):
- `ScalarKey::Id(text)`:
  - Bytes: `[TAG_ID, text.as_bytes()...]`
  - Length: `1 + text.len()`
- `ScalarKey::Relation { target, id }`:
  - Bytes: `[TAG_RELATION, target.to_be_bytes()..., id.as_bytes()...]` (**BIG-ENDIAN `target`!**)
  - Length: `5 + id.len()`

**CRITICAL INVARIANT:** Because `target` is encoded in **big-endian (`to_be_bytes()`)**, `a[1..].cmp(&b[1..])` compares `target` numerically FIRST (4 bytes) and `id` lexicographically SECOND (remaining bytes), which is 100% identical to `ScalarKey::Relation { target, id }`'s derived `Ord` (provided `target` is declared BEFORE `id` in the enum variant)!

Verify ALL places in `crates/core/src/storage/flat.rs` that touch tags:
1. `domain_flag(tag: u8) -> u8`:
   - `TAG_ID => DOMAIN_ID`
   - `TAG_RELATION => DOMAIN_RELATION`
2. `key_tag(key: &ScalarKey) -> u8`:
   - `ScalarKey::Id(_) => TAG_ID`
   - `ScalarKey::Relation { .. } => TAG_RELATION`
   - Update `assert!(tag <= TAG_RELATION);`
3. `encoded_key_len(key: &ScalarKey) -> usize`:
   - `ScalarKey::Id(text) => 1 + text.len()`
   - `ScalarKey::Relation { id, .. } => RELATION_HEADER_BYTES + id.len()`
4. `encode_key(key: &ScalarKey, out: &mut Vec<u8>)`:
   - `ScalarKey::Id(text)` -> `out.push(TAG_ID); out.extend_from_slice(text.as_bytes());`
   - `ScalarKey::Relation { target, id }` -> `out.push(TAG_RELATION); out.extend_from_slice(&target.to_be_bytes()); out.extend_from_slice(id.as_bytes());`
5. `encode_event`:
   - Change signature to accept `targets: &mut RelationTargets` (or provide `encode_event_with_targets(event, targets, out)`):
     - `Event::Id(text)` -> `out.push(TAG_ID); out.extend_from_slice(text.as_bytes());`
     - `Event::Relation { collection, id }` -> `let t = targets.intern(collection)?; out.push(TAG_RELATION); out.extend_from_slice(&t.to_be_bytes()); out.extend_from_slice(id.as_bytes());`
   - Update `assert!(out[start] <= TAG_STRING || (TAG_DATE..=TAG_RELATION).contains(&out[start]));`
6. `cmp_encoded(a: &[u8], b: &[u8]) -> Ordering`:
   - Extend arm: `TAG_STRING | TAG_DATE..=TAG_RELATION => a[1..].cmp(&b[1..]),`
7. `cmp_encoded_to_key(encoded: &[u8], target: &ScalarKey) -> Ordering`:
   - Update `assert!(encoded[0] <= TAG_RELATION);`
   - `ScalarKey::Id(text) => encoded[1..].cmp(text.as_bytes())`
   - `ScalarKey::Relation { target, id } => { assert!(encoded.len() >= RELATION_HEADER_BYTES); let enc_target = u32::from_be_bytes(encoded[1..RELATION_HEADER_BYTES].try_into().unwrap()); enc_target.cmp(target).then_with(|| encoded[RELATION_HEADER_BYTES..].cmp(id.as_bytes())) }`
8. `decode_key(encoded: &[u8]) -> ScalarKey`:
   - `TAG_ID => ScalarKey::Id(std::str::from_utf8(&encoded[1..]).expect("valid UTF-8 id").to_owned())`
   - `TAG_RELATION => { assert!(encoded.len() >= RELATION_HEADER_BYTES); let target = u32::from_be_bytes(encoded[1..RELATION_HEADER_BYTES].try_into().unwrap()); let id = std::str::from_utf8(&encoded[RELATION_HEADER_BYTES..]).expect("valid UTF-8 relation id").to_owned(); ScalarKey::Relation { target, id } }`
9. `validate_encoded_key` (if present in `flat.rs` for `from_persisted` validation — check `flat.rs`!):
   - Validate `TAG_ID`: `&encoded[1..]` is valid UTF-8.
   - Validate `TAG_RELATION`: `encoded.len() >= 5`, `&encoded[5..]` is valid UTF-8, and `target < relation_targets.len() as u32` (validate against segment's `RelationTargets` when loading `seg_<id>.idx`!).

### 2.3 `FieldSegment` Flags & Domain Flags (`crates/core/src/storage/field.rs`)

Add domain flag constants:
```rust
pub(crate) const DOMAIN_DATE: u8 = 1;
pub(crate) const DOMAIN_TIME: u8 = 2;
pub(crate) const DOMAIN_DATETIME: u8 = 4;
pub(crate) const DOMAIN_IP: u8 = 8;
pub(crate) const DOMAIN_ID: u8 = 16;
pub(crate) const DOMAIN_RELATION: u8 = 32;
pub(crate) const DOMAIN_FLAGS_MAX: u8 = 0b0011_1111; // 63
```

Add `FieldSegment` fields & flags:
- Add `pub(crate) partial_presence: bool` (bit 6 in `flags_byte()`: `u8::from(self.partial_presence) << 6`).
  - Update `flags_byte()` assertion: `assert!(flags <= 0b0111_1111);` (127).
  - Update `from_store()` assertion & decode: `partial_presence: flags & 64 != 0`.
- Add `pub(crate) has_text: bool` (or check `element_strings`! **WAIT — IMPORTANT!**):
  - Look at how `direct_strings` works today:
    - `direct_strings` is `true` iff a non-element (`!element`) `Event::Text` was emitted (used by `:length` on strings at `field.rs:537` and quoted-domain check at `field.rs:298`).
    - What about an array of relations `contributors: [Relation("agents", "a1"), Text("bad")]` vs pure array of relations `contributors: [Relation("agents", "a1"), Relation("agents", "a2")]`?
    - Add bit 7 (`FLAG_ELEMENT_STRINGS = 1 << 7`, `pub(crate) element_strings: bool`), set when `element && matches!(scalar, Event::Text(_))`!
    - Then `has_any_strings = seg.direct_strings || seg.element_strings`!
    - Now `flags_byte()` uses all 8 bits (`0..=255`) cleanly:
      - bit 0: `scalar_order`
      - bit 1: `is_multivalued`
      - bit 2: `has_terminal_array`
      - bit 3: `present.is_none()` (all present)
      - bit 4: `repeated_targets`
      - bit 5: `direct_strings`
      - bit 6: `partial_presence`
      - bit 7: `element_strings`
    - **Result:** A pure array of relations (`tags: [Relation("agents", "a1"), Relation("agents", "a2")]`) has `has_terminal_array = true`, `direct_strings = false`, `element_strings = false` -> gets **0-scan `AccessRoute::Exact`** on `tags ?= "a1"` AND `tags = "a1"`!
- Add `pub(crate) relation_targets: Arc<RelationTargets>` on `FieldSegment` (shared `Arc` from `SegmentIndexes` — 8 bytes per `FieldSegment`, zero copying!).
  - When a `FieldSegment` is sealed in `SegmentBuilder::finish`, attach the segment's shared `Arc<RelationTargets>` to every `FieldSegment` in that segment (or only those with `DOMAIN_RELATION`, sharing a single empty `Arc` otherwise).
- **Helper `FieldSegment::empty(count: u32, backend: DictionaryBackend, partial_presence: bool) -> Self`**:
  - Used when padding older/other segments that did not emit a dynamically discovered `Id` or `Relation` field!
  - `count`, `present: Some(Arc::new(Slots::default()))`, `partial_presence`, `scalar_order: true`, `domain_flags: 0`, empty store, empty `Arc<RelationTargets>`.
- **`scalar_order` rule for `Id` / `Relation`:**
  - When `FieldSegment` seals (or in `FieldIndex::push` / `seal`):
    - If a segment has `DOMAIN_RELATION` and has `> 1` distinct target `u32`s in this field (polymorphic), OR mixes `DOMAIN_ID` and `DOMAIN_RELATION`, set `scalar_order = false` (because `FlatFieldStore` groups by `(target: u32, id)` or separates `TAG_ID` from `TAG_RELATION`, which is not pure `id` string order).
    - Also if `FieldIndex` merges multiple segments and `self.domain_flags` mixes `DOMAIN_ID` and `DOMAIN_RELATION` (or `direct_strings` / `Date` / etc. with `Id`/`Relation`), or if any segment has `scalar_order == false`, `FieldIndex.scalar_order = false`.
    - Pure single-target `Relation` fields and pure `Id` fields keep `scalar_order = true` -> **zero-scan indexed sorting (`SORT BY entry`, `SORT BY id`)!**

### 2.4 Binary Persistence Format Bumps

#### A. Segment file `seg_<id>.idx` (`crates/core/src/ingestion/files/persist.rs`)
- Bump `SEG_FORMAT_VERSION`: `6 -> 7`.
- Add flag bit: `const SEG_FLAG_HAS_RELATION_TARGETS: u32 = 1 << 2;` (bit 0 = `has_fts`, bit 1 = `SEG_FLAG_HAS_RAW_FALLBACK`).
- **Exact layout in `body` right after `encode_segment_flags(...)` (before `field_dir`):**
  - If `SEG_FLAG_HAS_RELATION_TARGETS` is set (`!segment.indexes.relation_targets.is_empty()`):
    - `count: u32 LE` (number of target collection names)
    - Repeated `count` times:
      - `name_len: u32 LE`
      - `name_bytes: [u8; name_len]` (valid non-empty UTF-8)
  - When `relation_targets.is_empty()`, write **0 bytes** and leave bit 2 unset!
- In `read_segment_directories`:
  - `flags` now uses all 8 bits (`u8`, no `> 63` check needed).
  - `domain_flags` validation: `if domain_flags > 63 { return Err(Error::Storage("invalid field domain flags".into())); }`
  - When `SEG_FLAG_HAS_RELATION_TARGETS` is set, decode `RelationTargets` into `Arc<RelationTargets>` before decoding `field_dirs`, validate non-empty UTF-8 and no duplicates, and attach `Arc::clone(&relation_targets)` to every `FieldSegment` and to `SegmentIndexes`!
  - In `FlatFieldStore::from_persisted` (or right after reading `seg_<id>.idx`), validate any `TAG_RELATION` key has `target < relation_targets.len() as u32` if `verify_segment_checksums` / validation runs.

#### B. Manifest file `manifest.bin` (`crates/core/src/ingestion/files/persist.rs` & `persist_codec.rs`)
- Bump `MANIFEST_FORMAT_VERSION`: `9 -> 10`.
- Currently `manifest.bin` stores `settings.fields` (`Vec<Path>`) via `encode_settings_fields` / `decode_settings_fields` and hashes `Settings` + `loader.schema_fingerprint()` in `schema_hash`.
- In `MANIFEST_FORMAT_VERSION = 10`:
  - Keep `settings.fields` in `schema_hash` (for cache invalidation if user's `Settings` changes) AND include `loader.declared_indexes()` in `schema_hash` (via `encode_index_targets`!).
  - Persist the collection's **resolved `targets: Vec<IndexTarget>`** (which includes `Field(Path)`, `Id(Path)`, and `Relation { path, targets: Vec<String> }` — both pre-declared AND dynamically discovered!) in `manifest.bin`!
  - Exact binary encoding for one `IndexTarget` (excluding `WholeRecord`, which is governed by `auto_fts`):
    - `kind: u8`: `0 = Field`, `1 = Id`, `2 = Relation`
    - `path`: encoded identically to `encode_path` (`step_count: u32`, steps `0=Key, 1=Each, 2=Index`)
    - If `kind == 2` (`Relation`):
      - `target_count: u32 LE`
      - Repeated `target_count` times: `len: u32 LE`, UTF-8 bytes (must be non-empty, sorted, deduplicated)
  - On `FileCollection::open`:
    - Reconstruct `collection.targets: Vec<IndexTarget>` directly from `manifest.bin` (verifying `seg.indexes.fields.len() <= targets.len()`, padding any older segment if needed, and verifying every segment's `RelationTargets` names appear in the corresponding `Relation` target list).
    - Reconstruct `FieldIndex` entries using `FieldIndex::seal_target(target, covered_slots)` instead of hardcoding `IndexTarget::Field(path)`!

#### C. `JsonLoader` config in `index.bin` (`crates/loader-json/src/index.rs`)
- Bump `JSON_LOADER_CONFIG_VERSION`: `2 -> 3`.
- Extend `FieldType` tag encoding in `append_types` / `decode_types` to include `FieldType::Id` (tag `5`).
- After `append_types(&self.field_types, out)`, append `append_relations(&self.relations, out)`:
  - `count: u64 LE`
  - Repeated `count` times: `encode_path(path)` + `target_len: u64 LE` + `target.as_bytes()`
- Call BOTH `append_types(&self.field_types, out)` and `append_relations(&self.relations, out)` inside `JsonLoader::schema_fingerprint()` so changing ANY relation target invalidates standalone `FileCollection` caches (`OpenError::SchemaChanged`)!

---

## 3. Exhaustive File-by-File Implementation Guide

### Step 1: Core Model & Index Targets (`crates/core/src/`)

1. **`crates/core/src/collection.rs`**:
   - Add `Id` to `pub enum FieldType`:
     ```rust
     #[derive(serde::Deserialize, serde::Serialize, Clone, Copy, Debug, Default, Eq, PartialEq)]
     #[serde(rename_all = "lowercase")]
     #[repr(u8)]
     pub enum FieldType {
         #[default]
         Auto,
         Date,
         Time,
         Datetime,
         Ip,
         Id,
     }
     ```
   - Update `FieldType::parse_event`: `Self::Id => return None` (Wait: `parse_event` returns `Option<Event<'static>>`, whereas `Event::Id(&'a str)` borrows `text`! Add a borrowed helper `pub fn parse_borrowed<'a>(self, text: &'a str) -> Option<crate::Event<'a>>` that returns `Some(Event::Id(text))` for `FieldType::Id` and delegates to `self.parse_event(text)` for `Date`/`Time`/`Datetime`/`Ip`, OR change `parse_event<'a>(self, text: &'a str) -> Option<crate::Event<'a>>` — changing the lifetime on `parse_event` is strictly more general and backwards-compatible for all callers passing `&str`! Check all call sites of `parse_event` with `grep`).
   - Add `pub(crate) targets: Vec<IndexTarget>` (or derive from `self.indexes`) on `Collection<'a, R>`, plus public read methods:
     - `pub fn relations(&self) -> impl Iterator<Item = (&Path, &[String])>`
     - `pub fn id_fields(&self) -> impl Iterator<Item = &Path>`

2. **`crates/core/src/model/record.rs`**:
   - Add `Id(&'a str)` and `Relation { collection: &'a str, id: &'a str }` to `pub enum Event<'a>`.
   - Add `pub fn relation(collection: Option<&'a str>, id: &'a str) -> Self`.
   - Add helper on `Event<'a>`:
     ```rust
     /// Borrow the text span for string/number/ID/relation events without allocating.
     pub fn text_span(self) -> Option<&'a str> {
         match self {
             Self::Text(s) | Self::Number(s) | Self::Id(s) | Self::Relation { id: s, .. } => Some(s),
             _ => None,
         }
     }
     ```
   - Update `any_span` (line 157): match `e if let Some(span) = e.text_span() => found = visit(span),` (handles `Text`, `Number`, `Id`, `Relation` with zero copy, arbitrary length!).
   - Keep `domain_text(self)` for `Date`, `Time`, `Datetime`, `Ip` only.
   - Keep `domain_key(self)` for `Date`, `Time`, `Datetime`, `Ip` (and `Event::Id(s) => ScalarKey::Id(s.to_owned())`; `Event::Relation` needs `RelationTargets` to intern `collection -> u32`, so handle `Event::Relation` explicitly wherever keys are constructed!).

3. **`crates/core/src/model/mod.rs`**:
   - Extend `pub enum ScalarKey`:
     ```rust
     pub enum ScalarKey {
         Null,
         Bool(bool),
         Number(NumberKey),
         String(String),
         EmptyArray,
         NonEmptyArray,
         EmptyObject,
         NonEmptyObject,
         Date(DateKey),
         Time(TimeKey),
         Datetime(DatetimeKey),
         Ip(IpKey),
         Id(String),
         Relation { target: u32, id: String },
     }
     ```
     **CRITICAL:** Keep `target: u32` BEFORE `id: String` in `ScalarKey::Relation` so derived `Ord` matches big-endian `[TAG_RELATION, target_be, id_utf8]`!
   - Update `ScalarKey::from_value`: handle `Event::Id(s) => Self::Id(s.to_owned())` (and if `from_value` is ever called on `Event::Relation`, handle or document that `from_value` is for direct literal/test conversion; check all callers of `ScalarKey::from_value`!).

4. **`crates/core/src/model/literal.rs`**:
   - Extend `pub enum Literal<'a>`:
     - `Id(Cow<'a, str>)`
     - `Relation { collection: Cow<'a, str>, id: Cow<'a, str> }`
   - `SerializableValue::serialize`:
     - `Literal::Id(s) => serializer.serialize_str(s)`
     - `Literal::Relation { collection, id } => { let mut map = serializer.serialize_map(Some(2))?; map.serialize_entry("collection", collection.as_ref())?; map.serialize_entry("id", id.as_ref())?; map.end() }`
   - `impl Record for Literal<'_>`:
     - `Self::Id(s) => emit(Event::Id(s)).map(|_| ())`
     - `Self::Relation { collection, id } => emit(Event::relation(Some(collection.as_ref()), id.as_ref())).map(|_| ())`
   - `Literal::collect` (`from_record`):
     - `Event::Id(s) => result = Some(Self::Id(Cow::Owned(s.to_owned())))`
     - `Event::Relation { collection, id } => result = Some(Self::Relation { collection: Cow::Owned(collection.to_owned()), id: Cow::Owned(id.to_owned()) })`
   - `Literal::compare_scalar`:
     - Give `Self::Id(_)` and `Self::Relation { .. }` rank `2` (same rank as `Self::String(_)`) so they sort seamlessly alongside strings by their ID text!
     - Extract string helper `scalar_text(&self) -> Option<&str>` returning `Some(s)` for `String(s)`, `Id(s)`, `Relation { id: s, .. }`, and compare via `a.cmp(b)` in rank 2.
   - `Literal::equals` (check line 250-415 of `literal.rs`!):
     - `Literal::Id(a)` equals `Event::Id(b)` when `a == b` (and `Event::Text(b)` / `Event::Relation { id: b, .. }`? Check how `Literal::equals` is used — it's used for deep structural array/object equality `[a, b] = [c, d]`: compare `Id(a)` with `Event::Id(b)` -> `a == b`, and `Relation { collection: ca, id: ia }` with `Event::Relation { collection: cb, id: ib }` -> `ca == cb && ia == ib`!).
   - `Term::owned_filter_term` (`crates/core/src/query/mod.rs`):
     - `Literal::Id` and `Literal::Relation` go through `Value::from_record(v)?`, which produces owned `Literal<'static>` automatically!

5. **`crates/core/src/index/mod.rs`**:
   - Extend `IndexTarget`:
     ```rust
     #[derive(Clone, Debug, Eq, PartialEq)]
     pub enum IndexTarget {
         Field(Path),
         Id(Path),
         Relation { path: Path, targets: Vec<String> },
         WholeRecord,
     }

     impl IndexTarget {
         /// Return the field path for `Field`, `Id`, or `Relation` targets (`None` for `WholeRecord`).
         pub fn field_path(&self) -> Option<&Path> {
             match self {
                 Self::Field(p) | Self::Id(p) | Self::Relation { path: p, .. } => Some(p),
                 Self::WholeRecord => None,
             }
         }

         /// Return the sorted target collection names if this is a `Relation` index.
         pub fn relation_targets(&self) -> Option<&[String]> {
             match self {
                 Self::Relation { targets, .. } => Some(targets),
                 _ => None,
             }
         }
     }
     ```
   - Update `Index::can_order` (line 56):
     - Replace `matches!(&self.info.target, IndexTarget::Field(indexed) if indexed == path)` with `self.info.target.field_path() == Some(path)`.
   - Add helper `pub(crate) fn merge_index_targets(settings_fields: &[Path], declared: &[IndexTarget]) -> Result<Vec<IndexTarget>, Error>`:
     - Reject `IndexTarget::WholeRecord` inside `declared`.
     - Reject empty target collection names inside `IndexTarget::Relation.targets`.
     - Deduplicate by `Path`:
       - Start with `settings_fields` as `IndexTarget::Field(path)`.
       - For each item in `declared`:
         - If `path` already exists:
           - `Field` + `Id` -> `Id`
           - `Field` + `Relation { targets }` -> `Relation { targets }`
           - `Id` + `Id` -> `Id`
           - `Id` + `Relation { targets }` or `Relation` + `Id` -> `Relation { targets }`
           - `Relation { targets: a }` + `Relation { targets: b }` -> `Relation { targets: union_sorted(a, b) }`
         - Otherwise append (normalizing `targets` to sorted & deduplicated).

---

### Step 2: Storage, Walk, Projection, Dynamic Discovery & Repack (`crates/core/src/storage/`)

6. **`crates/core/src/storage/relations.rs`** (new module, declare `pub(crate) mod relations;` in `storage/mod.rs`):
   - Implement `RelationTargets` as specified in Section 2.1, plus unit tests in `relations.test.rs`.

7. **`crates/core/src/storage/flat.rs`**:
   - Implement all 9 touch points from Section 2.2.
   - Update `FlatFieldBuilder::push_event(&mut self, slot: u32, event: Event<'_>, targets: &mut RelationTargets) -> Result<(), Error>`.
   - Add `FlatFieldStore::visit_raw_range` / ensure `raw_range` works cleanly for `TAG_ID` and `TAG_RELATION`.

8. **`crates/core/src/storage/field.rs`**:
   - Add `DOMAIN_ID = 16`, `DOMAIN_RELATION = 32`, `DOMAIN_FLAGS_MAX = 63`.
   - Update `FieldSegment`:
     - Add `pub(crate) partial_presence: bool`, `pub(crate) element_strings: bool`, `pub(crate) relation_targets: Arc<RelationTargets>`.
     - Track `seen_relation_targets: u64` (or compute at seal/push whether `> 1` distinct relation `target` exists in this field so polymorphic fields set `scalar_order = false`!).
     - Update `observe_event`:
       - `Event::Id(_) => DOMAIN_ID`
       - `Event::Relation { .. } => DOMAIN_RELATION`
     - Update `scalar(&mut self, slot: u32, event: Event<'_>, buffer: &mut String, targets: &mut RelationTargets)`:
       - `Event::Id(s)` -> insert `ScalarKey::Id(s.to_owned())`.
       - `Event::Relation { collection, id }` -> `let t = targets.intern(collection)?;` insert `ScalarKey::Relation { target: t, id: id.to_owned() }`.
     - Add `FieldSegment::empty(count: u32, backend: DictionaryBackend, partial_presence: bool) -> Self`.
     - Add `FieldSegment::has_any_strings(&self) -> bool { self.direct_strings || self.element_strings }`.
   - Update `FieldIndex`:
     - Add `pub(crate) partial_presence: bool` (OR'd in `push()`).
     - Add `pub(crate) fn seal_target(self, target: IndexTarget, covered_slots: u64) -> Index` (keep `seal(path, ...)` delegating to `seal_target(IndexTarget::Field(path), ...)`).
     - In `FieldIndex::prepare`:
       - **Modifiers (`:exists`, `:null`, `:length`):**
         - If `self.partial_presence && matches!(kind, Exists | Null | Length)`: return `Err(ScanReason::UnsupportedComparison)`! (Forces safe scanner fallback on dynamically discovered indexes whose earlier slots may have had `null` or missing values.)
       - **String operands (`BoundValue::Text(s)`):**
         - Define `const DOMAIN_ID_OR_REL: u8 = DOMAIN_ID | DOMAIN_RELATION;`.
         - If `!comparison.is_contains()` and `self.domain_flags != 0`:
           - Case 1: Pure `Id` / `Relation` field (`self.domain_flags & !DOMAIN_ID_OR_REL == 0`):
             - If `self.stores.iter().any(|seg| seg.has_any_strings())`: return `Err(ScanReason::UnsupportedComparison)` (mixed with plain `Event::Text` -> scanner!).
             - Otherwise return `Ok(Prepared::TextDomain { index: self, comparison, value, universal })`! (**0 scans even when `has_terminal_array == true` or polymorphic!**)
           - Case 2: Existing temporal/IP domain field (`self.domain_flags & DOMAIN_ID_OR_REL == 0`):
             - Keep existing `quoted_ranges` logic unchanged!
           - Case 3: Mixed temporal/IP + `Id`/`Relation`:
             - Return `Err(ScanReason::UnsupportedComparison)` (scanner handles any exotic mix safely!).
     - Add `FieldIndex::lookup_text_domain`:
       - Given `segment`, `comparison`, `value` (`BoundValue::Text(s)`), `universal`, `input`:
       - Fetch `seg = self.stores.get(segment)?`.
       - Build per-segment `ranges: Vec<(Bound<ScalarKey>, Bound<ScalarKey>)>`:
         - If `seg.domain_flags & DOMAIN_ID != 0`: push `id_ranges(s, comparison)` over `ScalarKey::Id`.
           - Note for `!=`: `[(Included(Id("")), Excluded(Id(s))), (Excluded(Id(s)), Excluded(Relation { target: 0, id: "" }))]` — wait: **BE CAREFUL!** What if `seg` ALSO has `Null`, `Number`, `Bool` keys? On `!=`, a `Null` or `Number` does NOT match `field != "foo"` (Wait: check `event_matches` in `predicate.rs:658-659`! For `Event::Number` vs `BoundValue::Text`, `event_matches` returns `Ok(false)` even for `!=`! Only `Event::Text`/`Id`/`Relation` match `!= "foo"` when their string != `"foo"`!).
           - Double-check `id_ranges(s, comparison)` for all 6 comparisons:
             - `Eq`: `Included(Id(s))..=Included(Id(s))`
             - `Ne`: `[Included(Id(""))..Excluded(Id(s)), Excluded(Id(s))..Excluded(Relation { target: 0, id: "" })]` (Wait: `Id("")` is the minimum possible `Id` key, and `Relation { target: 0, id: "" }` is the smallest key strictly greater than all `Id` keys because `TAG_ID < TAG_RELATION`!)
             - `Lt`: `Included(Id(""))..Excluded(Id(s))`
             - `Le`: `Included(Id(""))..=Included(Id(s))`
             - `Gt`: `Excluded(Id(s))..Excluded(Relation { target: 0, id: "" })`
             - `Ge`: `Included(Id(s))..Excluded(Relation { target: 0, id: "" })`
         - If `seg.domain_flags & DOMAIN_RELATION != 0`:
           - For each `target in 0..seg.relation_targets.len() as u32`:
             - Let `lo_all = Included(ScalarKey::Relation { target, id: String::new() })`.
             - Let `hi_all = if target < u32::MAX { Excluded(ScalarKey::Relation { target: target + 1, id: String::new() }) } else { Unbounded }`.
             - Let `exact = ScalarKey::Relation { target, id: s.to_owned() }`.
             - `Eq`: `Included(exact.clone())..=Included(exact)`
             - `Ne`: `[lo_all..Excluded(exact.clone()), Excluded(exact)..hi_all]`
             - `Lt`: `lo_all..Excluded(exact)`
             - `Le`: `lo_all..=Included(exact)`
             - `Gt`: `Excluded(exact)..hi_all`
             - `Ge`: `Included(exact)..hi_all`
       - Execute the exact same `lookup_domain` body over `ranges` (including `selected_slots` when `seg.has_terminal_array`, `universal && seg.is_multivalued` exclusion check, and `input` intersection)!
     - Add join-prep read helpers on `FieldIndex`:
       - `pub(crate) fn relation_slots(&self, target_collection: &str, target_ids: &[&str], tombstones: Option<&Tombstones>) -> Result<Vec<Slots>, Error>`:
         - For each `(seg_idx, seg)` in `self.stores.iter().enumerate()`:
           - `let Some(target) = seg.relation_targets.lookup(target_collection) else { out.push(Slots::default()); continue; };` (O(1) segment skip!)
           - `let mut rows = Slots::default();`
           - For each `&id` in `target_ids`:
             - Probe `seg.store.get(&ScalarKey::Relation { target, id: id.to_owned() })?` -> union into `rows`.
           - If `seg.has_terminal_array`: `rows = selected_slots(seg, &rows, true);`
           - If `let Some(tomb) = tombstones`: subtract deleted slots for `seg_idx`.
           - Push `rows`.
       - `pub(crate) fn relation_target_slots(&self, target_collection: &str, tombstones: Option<&Tombstones>) -> Result<Vec<Slots>, Error>`:
         - For each `(seg_idx, seg)` in `self.stores.iter().enumerate()`:
           - `let Some(target) = seg.relation_targets.lookup(target_collection) else { out.push(Slots::default()); continue; };`
           - Range scan `Included(Relation { target, id: "" }) .. Excluded(Relation { target: target + 1, id: "" })` (or `Unbounded` if `target == u32::MAX`) -> union all slots -> collapse `has_terminal_array` -> mask tombstones -> push `rows`.

9. **`crates/core/src/storage/backend.rs`**:
   - Add `Prepared::TextDomain { index: &'a FieldIndex, comparison: Comparison, value: &'a BoundValue<'a>, universal: bool }` variant.
   - Wire `Prepared::TextDomain` in `needs_verify()` (`false`) and `lookup()` (`index.lookup_text_domain(segment, *comparison, value, *universal, input)`).

10. **`crates/core/src/storage/build.rs`, `walk.rs`, and `projection.rs`** (THE HEART OF DYNAMIC AUTO-INDEXING):
    - **How `SegmentIndexes` represents both static and dynamic fields:**
      ```rust
      pub(crate) struct SegmentIndexes {
          #[cfg(feature = "file-ingestion")]
          pub(crate) raw_fallback: Option<std::sync::Arc<super::Slots>>,
          pub(crate) seen: super::paths::SeenPathTrie,
          pub(crate) relation_targets: std::sync::Arc<super::relations::RelationTargets>,
          pub(super) fields: Vec<FieldSegment>,
          /// Dynamically auto-created `Id` / `Relation` indexes discovered on paths not in `Settings.fields` / `declared_indexes`.
          pub(crate) dynamic_fields: Vec<(crate::IndexTarget, FieldSegment)>,
          /// Additional relation target names observed on static fields (`field_idx -> sorted target names`).
          pub(crate) observed_targets: Vec<Vec<String>>,
          text: Option<std::sync::Arc<BigramIndex>>,
          pub(crate) count: u32,
          pub(super) field_ns: u128,
          pub(super) fts_ns: u128,
          finalization_ns: u128,
      }
      ```
    - **How `SegmentBuilder` works:**
      - Constructor takes `targets: &'a [IndexTarget]` (already merged `Settings.fields` + `loader.declared_indexes()`), `auto_fts: bool`, `discover_dynamic: bool` (`true` for direct `Collection::build`, or `auto_fts || loader.has_dynamic_indexes()` for file ingestion), `backend`, `fts_backend`.
      - Holds `relation_targets: RelationTargets` (reset on `start()`, moved into `Arc<RelationTargets>` on `finish()` and attached to every `FieldSegment` in `batch.fields` AND `batch.dynamic_fields`!).
      - Holds `dynamic_builders: Vec<FlatFieldBuilder>` (for `DictionaryBackend::Flat`) and `dynamic_buffers: Vec<String>` (for `BTree`) that grow on demand whenever a new undeclared path emits `Event::Id` or `Event::Relation`.
    - **How `walk.rs` handles dynamic discovery with ZERO overhead on untyped JSON:**
      - Track `current_path: Vec<PathStep>` ONLY when `discover_dynamic` is `true`! (When `discover_dynamic == false` — i.e., `JsonLoader` with `auto_fts == false` — `walk.rs` does ZERO path stack pushes and keeps the exact existing fast early-break!)
      - Even when `auto_fts == true` and `discover_dynamic == false` (`JsonLoader` with `auto_fts == true`): `JsonLoader` already pre-declared ALL its `Id` and `Relation` paths in `Routes`, so `walk_text_and_paths` doesn't even need dynamic discovery unless `discover_dynamic == true`!
        - **Wait:** What if someone uses `JsonLoader` with `auto_fts == true` vs custom `FileLoader` with `auto_fts == true` and default `has_dynamic_indexes() == false`?
        - To honor the user's expectation (*"As soon as a field inputs a relation, we create a posting for that field if it not exists"*):
          - In `walk_text_and_paths` (which ALREADY runs whenever `auto_fts == true`), check if `scalar` is `Event::Id` or `Event::Relation`! Because `walk_text_and_paths` already tracks `node: Option<usize>` in `SeenPathTrie`, if it hits `Event::Id` or `Event::Relation` (a branch that is NEVER taken for plain `Event::Text`/`Number`/`Bool`/`Null` — predicted not-taken at ~0 cycles!), it reconstructs the `Path` and routes it to `sink.dynamic_scalar(path, scalar, in_array)`!
          - And when `discover_dynamic == true` (direct `Collection::build` or `FileLoader::has_dynamic_indexes() == true`), `need_children` is `true` even when `auto_fts == false`, so undeclared `Event::Id` / `Event::Relation` are ALWAYS discovered!
      - **Canonical path normalization for dynamic fields:**
        - Inside `walk.rs`, collapse array traversals onto the parent key path (identical to `SeenPathTrie` and `Settings.fields` without `[*]`: e.g. `contributors[0].agent` -> `Path([Key("contributors"), Key("agent")])`, and `tags[0]` -> `Path([Key("tags")])` with `element = true`!).
        - Mark `implicit_array()` on the dynamic `FieldSegment` whenever an array was crossed along the path, and `has_terminal_array = true` / `is_multivalued = true` when `element == true`.
      - **Observed relation target tracking:**
        - Whenever ANY field (static OR dynamic) receives `Event::Relation { collection, .. }`:
          - Intern `collection` into `segment.relation_targets`.
          - Record `collection` in `observed_targets[field]` (or `dynamic_fields[idx].0`'s `targets` vec) if not already present.
          - Track whether this field observed `> 1` distinct target in this segment -> if so, set `field.scalar_order = false`!
    - **How `Projection` (`projection.rs`) handles `Event::Id` / `Event::Relation` for file ingestion:**
      - Add `DynamicScalar(Path, ProjectedScalar, bool)` to `FieldOp`, and add `ProjectedScalar::Relation { collection: Box<str>, id: Box<str> }` (or carry `relation_targets` on `Projection` / store `Event::Relation` as `FieldOp::Relation(usize, Box<str>, Box<str>, bool)` so `Projection::apply` interns `collection` into the destination segment's `RelationTargets`!).
      - Storing `FieldOp::Relation(field_idx, Box<str>, Box<str>, bool)` and `FieldOp::DynamicId(Path, Box<str>, bool)` / `FieldOp::DynamicRelation(Path, Box<str>, Box<str>, bool)` keeps `Projection` completely self-contained before the destination segment is even chosen!
      - Update `Projection::flat_bytes()` to account for `RELATION_HEADER_BYTES + id.len() + ENTRY_BYTES` and `1 + id.len() + ENTRY_BYTES`!
    - **Segment Unification (`storage/build.rs`):**
      - Add `pub(crate) fn unify_segments(base: Vec<IndexTarget>, segments: &mut [SegmentIndexes], backend: DictionaryBackend) -> Vec<IndexTarget>`:
        1. Start with `targets = base`.
        2. Merge `seg.observed_targets` into `targets` (upgrading `IndexTarget::Field(p)` to `IndexTarget::Relation { path: p, targets }` if a static field emitted relations, and unioning sorted target names).
        3. Collect all `(Path, kind)` from `seg.dynamic_fields` across all segments in deterministic sorted `Path` order, appending new `IndexTarget`s to `targets` (merging target lists if multiple segments discovered the same path!).
        4. For each segment:
           - Extend `seg.fields` to `targets.len()` with `FieldSegment::empty(seg.count, backend, true)`.
           - Move each entry from `seg.dynamic_fields` into its unified index slot in `seg.fields`!
           - Clear `seg.dynamic_fields` and `seg.observed_targets`.
        5. Post-condition assertions: every segment has `seg.fields.len() == targets.len()` and `seg.dynamic_fields.is_empty()`!

11. **`crates/core/src/storage/repack.rs`**:
    - Before repacking slices (`repack(parts, count, options, workers)`):
      - All input `parts` must already be padded to the same `field_count` (caller pads any older segment with `FieldSegment::empty(seg.count, ...)` before calling `repack`).
      - Build a unified `new_targets = RelationTargets::default()` for the repacked segment, plus a per-part remap table `remap[part_idx][old_u32] -> new_u32` (only when any part has `!part.index.relation_targets.is_empty()`).
      - When copying `FlatFieldStore` / `BTree` keys from `part`:
        - If `key[0] == TAG_RELATION`: decode `old_t = u32::from_be_bytes(key[1..5])`, look up `new_t = remap[part_idx][old_t as usize]`, and write `[TAG_RELATION, new_t.to_be_bytes(), key[5..]]` into the repacked `FlatFieldBuilder` (or `ScalarKey::Relation { target: new_t, id }` for `BTree`)!
        - Preserve `domain_flags`, `partial_presence`, `element_strings`, `direct_strings`, `scalar_order` (recomputing polymorphic `scalar_order = false` if the repacked field now has `> 1` distinct relation targets!).
      - Attach `Arc::new(new_targets)` to the repacked `SegmentIndexes` and to every repacked `FieldSegment`!

---

### Step 3: Query Execution, Sorting, Facets, Evidence & Ingestion (`crates/core/src/query/` & `crates/core/src/ingestion/`)

12. **`crates/core/src/query/plan.rs`**:
    - Line 277: replace `(IndexTarget::Field(field), BoundTerm::Predicate(p)) => field == p.path` with:
      `(target, BoundTerm::Predicate(p)) if target.field_path() == Some(p.path) => true`!
    - Check every other match on `IndexTarget` in `plan.rs`.

13. **`crates/core/src/query/term.rs` & `crates/core/src/query/predicate.rs`**:
    - In `term.rs::BoundValue`:
      - Add `Relation { collection: &'a str, id: &'a str }` (needed ONLY for field-to-field comparisons in `compare_fields`!) and `Id(&'a str)` (or map `Event::Id(s)` in `compare_fields` to `BoundValue::Text(s)` — wait: check if `Event::Id` vs `Event::Relation` behaves identically to `Event::Text` vs `Event::Relation`! YES! Look at Locked Decision #8:
        - `Relation` vs `Relation` -> requires matching BOTH `collection` AND `id`.
        - `Relation` vs `Id`/`Text` -> compares `id` string.
        - `Id` vs `Id`/`Text`/`Relation` -> compares `id` string!
        So adding ONLY `BoundValue::Relation { collection: &'a str, id: &'a str }` (and mapping `Event::Id(s)` -> `BoundValue::Text(s)` in `compare_fields`, plus handling `Literal::Id(s)` -> `BoundValue::Text(s)` and `Literal::Relation { collection, id }` -> `BoundValue::Relation { collection, id }` in `bind_literal`!) implements the ENTIRE comparison matrix in ~15 lines!)
    - In `predicate.rs::event_matches`:
      - Add arms:
        - `(Event::Id(text) | Event::Relation { id: text, .. }, BoundValue::Pattern(pattern))` -> match `pattern.matches(text, folded)` identically to `Event::Text`!
        - `(Event::Id(text) | Event::Relation { id: text, .. }, BoundValue::Folded(right))` -> fold `text` and compare to `right` identically to `Event::Text`!
        - `(Event::Id(text) | Event::Relation { id: text, .. }, BoundValue::Text(right))` -> `text.cmp(right)`!
        - `(Event::Relation { collection: ca, id: ia }, BoundValue::Relation { collection: cb, id: ib })` ->
          - If `ca != cb`: return `Ok(comparison == Comparison::Ne)`! (Not equal, and cross-collection ordering/contains is `false`.)
          - If `ca == cb`: if `comparison.is_contains()` -> `Pattern::new(ib, comparison.contains_case()).matches(ia, folded) == matches!(comparison, Contains | ContainsInsensitive)`, else `ia.cmp(ib)`!
        - `(Event::Text(text) | Event::Id(text), BoundValue::Relation { id, .. })` ->
          - If `comparison.is_contains()` -> match pattern `id` against `text`, else `text.cmp(id)`!
    - In `predicate.rs::compare_fields`:
      - Add arms:
        - `Event::Id(s) if comparison.is_contains() => BoundValue::Pattern(Pattern::new(s, comparison.contains_case()))`
        - `Event::Id(s) => BoundValue::Text(s)`
        - `Event::Relation { collection, id } => BoundValue::Relation { collection, id }`
    - In `predicate.rs::length_matches` (line 459):
      - `Event::Text(s) | Event::Id(s) | Event::Relation { id: s, .. } => len = Some(s.chars().count() as u64)` (so `:length` works consistently on ID/relation strings too!).
    - In `crates/core/src/query/file_filter.rs` (check `BoundValue` -> `Literal` conversion around line 285):
      - Handle `BoundValue::Relation { collection, id } => Literal::Relation { collection: (*collection).into(), id: (*id).into() }`.

14. **`crates/core/src/query/sort.rs`**:
    - Check how `rank_key` handles `Event::Id(s)` and `Event::Relation { id: s, .. }`:
      - Treat them identically to `Event::Text(s)` (producing `Key::Text(Prefix::new(s))` or `Key::CollatedText(s.into())` when collation is active!).
    - Check how indexed sort (`Cursor<'_, ScalarKey>`) compares `ScalarKey::Id(s)` and `ScalarKey::Relation { id: s, .. }`:
      - Extract text key `s` for ICU collation / cross-segment merge! (Remember polymorphic segments already have `scalar_order = false`, so indexed sort only runs on single-target `Relation` or pure `Id` segments where `FlatFieldStore` order IS `id` string order!)

15. **`crates/core/src/query/facet.rs`**:
    - Update `known()` (line 114) and `resolve()` (line 136):
      - Replace `IndexTarget::Field(path)` with `index.info.target.field_path()`!
      - Consider adding `pub index_target: Option<IndexTarget>` or keeping `KnownField` clean (do not break existing `KnownField` fields; `relations()` and `id_fields()` live on `FileCollection`/`Collection`).
    - **CRITICAL FIX — Cross-segment `FacetKey` instead of raw `ScalarKey`:**
      - Define a private `enum FacetKey` (implementing `Eq, PartialEq, Ord, PartialOrd`):
        ```rust
        #[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
        enum FacetKey {
            Scalar(ScalarKey), // never ScalarKey::Relation!
            Relation { collection: String, id: String },
        }
        ```
      - When inserting from `seg` into `totals: BTreeMap<FacetKey, u64>`:
        - `ScalarKey::Relation { target, id }` -> `FacetKey::Relation { collection: seg.relation_targets.name(target).to_owned(), id }`!
        - Everything else -> `FacetKey::Scalar(key)`.
      - This prevents Segment 0's `target=0 ("agents")` from colliding with Segment 1's `target=0 ("places")`!
    - **Prefix filtering on `Id` and `Relation` facets (`req.prefix`):**
      - In `segment_counts`: when `req.prefix.is_some()`:
        - Scan `TAG_STRING` range as before, AND if `seg.domain_flags & DOMAIN_ID != 0` scan `Included(Id(sensitive_prefix))..Excluded(Relation { target: 0, id: "" })` (filtering `s` against `sensitive` / `folded`), AND if `seg.domain_flags & DOMAIN_RELATION != 0` scan `Included(Relation { target: 0, id: "" })..Unbounded` (checking prefix against `id` OR `collection:id` — match `id` first, or `format!("{col}:{id}")` if prefix contains `:`!).
    - In `page()` (line 342):
      - `FacetKey::Scalar(ScalarKey::Id(s)) => Value::Id(s.into())`
      - `FacetKey::Relation { collection, id } => Value::Relation { collection: collection.into(), id: id.into() }`
    - In `FacetPage::merge()` (check `facet.rs` lines 365-428!):
      - Make sure `FacetPage::merge` handles `Value::Id` and `Value::Relation` in its bucket key comparison!

16. **`crates/core/src/query/evidence.rs`**:
    - Check where `Event::Text` / `Event::Number` / `domain_text` are matched in `evidence.rs`:
      - Include `Event::Id(s)` and `Event::Relation { id: s, .. }` alongside `Event::Text(s)` so FTS, regex, and predicate evidence highlight spans inside `Id` and `Relation` values!

17. **`crates/core/src/ingestion/files/` (`mod.rs`, `build.rs`, `live.rs`, `delta.rs`, `compact.rs`, `persist.rs`, `persist_codec.rs`, `index_store.rs`)**:
    - **`mod.rs`**:
      - Add defaulted `fn declared_indexes(&self) -> Vec<IndexTarget> { Vec::new() }` and `fn has_dynamic_indexes(&self) -> bool { false }` to `pub trait FileLoader`.
      - Add public methods on `FileCollection<L>`:
        - `pub fn relations(&self) -> impl Iterator<Item = (&Path, &[String])>`
        - `pub fn id_fields(&self) -> impl Iterator<Item = &Path>`
        - `pub(crate) fn relation_slots(&self, path: &Path, target_collection: &str, target_ids: &[&str]) -> Result<Vec<Slots>, Error>`
        - `pub(crate) fn relation_target_slots(&self, path: &Path, target_collection: &str) -> Result<Vec<Slots>, Error>`
    - **`live.rs` & `build.rs` & `delta.rs` & `compact.rs`**:
      - Compute `initial_targets = merge_index_targets(&settings.fields, &loader.declared_indexes())?`.
      - Store `targets: Vec<IndexTarget>` in `Publisher` / `FileCollection` (updated whenever a published segment brings newly discovered dynamic `Id`/`Relation` fields or new polymorphic target collection names).
      - When assembling `Vec<Index>` in `FileCollection` (`build_indexes`): pad any segment whose `seg.indexes.fields.len() < targets.len()` with `FieldSegment::empty(seg.indexes.count, backend, true)`, and call `field_index.seal_target(target.clone(), covered_slots)`.
      - Before calling `repack()` in `build.rs` / `compact.rs`, pad input `IndexSlice`s to the unified `targets.len()`.
    - **`persist.rs` & `persist_codec.rs`**:
      - Implement Section 2.4 (`SEG_FORMAT_VERSION = 7`, `MANIFEST_FORMAT_VERSION = 10`, `SEG_FLAG_HAS_RELATION_TARGETS`, `encode_index_targets` / `decode_index_targets`, `schema_hash` includes `loader.declared_indexes()`).
    - **`index_store.rs` (`FileIndex<L>`)**:
      - Add:
        ```rust
        /// One declared or observed relation edge between collections in a `FileIndex`.
        #[derive(Clone, Debug, Eq, PartialEq)]
        pub struct RelationEdge {
            pub source: String,
            pub path: Path,
            pub target: String,
            pub target_loaded: bool,
        }
        ```
      - Export `RelationEdge` from `obj-core::ingestion` and `obj-core` (`lib.rs`).
      - Implement `pub fn relations(&self) -> Vec<RelationEdge>` on `FileIndex<L>` iterating all collections in deterministic order and emitting one `RelationEdge` per `(source_name, path, target_name)` with `target_loaded: self.collections.contains_key(target_name)`.

---

### Step 4: `obj-loader-json` & `obj-cli`

18. **`crates/loader-json/src/types.rs`**:
    - Replace `leaf: Option<FieldType>` inside `TypeTrie`'s `Node` with an internal `Copy` enum:
      ```rust
      #[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
      pub(super) enum LeafType {
          Field(FieldType),
          Relation(u32), // index into TypeTrie.collections
      }
      ```
    - Add `collections: Vec<Box<str>>` to `TypeTrie` and `has_reformatted: bool` (`true` iff any leaf is `Date`/`Time`/`Datetime`/`Ip`, `false` if only `Id`/`Relation` -> keeps `scan.rs` fast raw-byte rejection active when only `Id`/`Relation` are configured!).
    - Update `TypeTrie::compile(types: &BTreeMap<Path, FieldType>, relations: &BTreeMap<Path, String>) -> Option<Self>`:
      - Intern each unique target collection name from `relations` into `trie.collections`.
      - Update `NodeCache` signature to use `LeafType` instead of `u8` (e.g. `(u8, u32)`).
    - Update `Cursor<'a>`:
      - `pub fn leaf(self) -> Option<LeafType>`
      - `pub fn collection_name(self, idx: u32) -> &'a str { &self.0.collections[idx as usize] }`

19. **`crates/loader-json/src/lib.rs`**:
    - Add `relations: BTreeMap<FieldPath, String>` to `JsonLoader`.
    - Add builder methods:
      - `pub fn with_id_field(self, path: FieldPath) -> Result<Self, Error>` (or validate overlap with `self.relations`: return `Error::Reader` if `self.relations.contains_key(&path)`).
      - `pub fn with_relation(mut self, path: FieldPath, target: Option<impl Into<String>>) -> Result<Self, Error>`:
        - If `let Some(col) = target.map(Into::into).filter(|s| !s.is_empty())`:
          - If `self.field_types.get(&path).is_some_and(|ty| *ty != FieldType::Auto)`: return `Err(Error::Reader(format!("path {path} cannot have both field_type and relation")))`.
          - Insert `(path, col)` into `self.relations`.
        - Else (`None` or `""`): remove any existing relation on `path` (falls back to plain string `Auto`).
        - Recompile `self.types`.
      - `pub fn relations(mut self, relations: BTreeMap<FieldPath, String>) -> Result<Self, Error>` (validates no overlap with non-`Auto` `field_types`, skips empty values, recompiles `self.types`).
      - `pub fn configured_relations(&self) -> &BTreeMap<FieldPath, String>`
    - Also validate in `with_field_type` / `field_types` (or when `ty != FieldType::Auto` and `self.relations.contains_key(&path)`): remove/reject overlap clearly (since `with_field_type` currently returns `Self`, validate or assert, and in `obj.json` config validate before calling builders!).
    - Implement on `impl FileLoader for JsonLoader`:
      - `fn schema_fingerprint(&self, out: &mut Vec<u8>)`: call `index::append_types(&self.field_types, out)` AND `index::append_relations(&self.relations, out)`.
      - `fn declared_indexes(&self) -> Vec<IndexTarget>`:
        - Push `IndexTarget::Id(path.clone())` for every `(path, &FieldType::Id)` in `&self.field_types`.
        - Push `IndexTarget::Relation { path: path.clone(), targets: vec![target.clone()] }` for every `(path, target)` in `&self.relations`.
      - `fn has_dynamic_indexes(&self) -> bool { false }` (explicit!).

20. **`crates/loader-json/src/record.rs` & `scan.rs`**:
    - Update `Node::string_event<'a>(&self, text: &'a str) -> Event<'a>`:
      - `Some(LeafType::Field(FieldType::Id)) => Event::Id(text)`
      - `Some(LeafType::Field(ty)) => ty.parse_event(text).unwrap_or(Event::Text(text))`
      - `Some(LeafType::Relation(idx)) => Event::Relation { collection: cursor.collection_name(idx), id: text }`
      - `None => Event::Text(text)`
    - In `SonicRecord::unescaped_raw`: `(!self.escaped && !self.types.is_some_and(TypeTrie::has_reformatted)).then_some(self.raw.as_bytes())` (keeps fast raw rejection when only `Id`/`Relation` are configured!).

21. **`crates/loader-json/src/index.rs`**:
    - Bump `JSON_LOADER_CONFIG_VERSION` `2 -> 3`.
    - Update `append_types` / `decode_types` to handle `FieldType::Id` (byte `5`).
    - Add `append_relations` / `decode_relations` and call them in `encode_config` / `decode_config`.

22. **`crates/cli/src/` (`config.rs`, `output.rs`, `tui/app.rs`, `tui/autocomplete.rs`, `tui/record.rs`)**:
    - **`config.rs`**:
      - Add `#[serde(default)] relations: BTreeMap<String, Option<String>>` to `CollectionConfigFile` and `pub relations: BTreeMap<FieldPath, String>` to `CollectionSpec`.
      - Parse each key via `FieldPath::from_str`; ignore `None` / `""` values (treated as string); return a clear config error if a path appears in both non-`Auto` `field_types` and non-empty `relations`.
      - In `CollectionSpec::make_loader`: pass `.relations(self.relations.clone())` to `JsonLoader`.
    - **`output.rs`**:
      - Format `Value::Id(s) => s.to_string()`, `Value::Relation { collection, id } => format!("{collection}:{id}")` in table/text value formatting (around line 701).
      - Format `IndexTarget::Id(p)` and `IndexTarget::Relation { path, targets }` in `--fields` output (both NDJSON and Table).
    - **`tui/app.rs` & `tui/autocomplete.rs` & `tui/record.rs`**:
      - `tui/app.rs:1847`: handle `IndexTarget::Id(path) => format!("id: {}", format_field_path(path))` and `IndexTarget::Relation { path, targets } => format!("relation: {} -> [{}]", format_field_path(path), targets.join(", "))`.
      - `tui/autocomplete.rs:209`: replace `matches!(&i.target, obj_core::IndexTarget::Field(p) if p == &path)` with `i.target.field_path() == Some(&path)` so value autocomplete works on `Id` and `Relation` fields too!
      - `tui/record.rs:163`: handle `Value::Id(_)` and `Value::Relation { .. }` in `ValueKind` / cell formatting (`collection:id`).

---

## 4. Common Gotchas Checklist (Read Before Coding!)

1. **BIG-ENDIAN `target` in `FlatFieldStore`:** Encode `ScalarKey::Relation.target` with `target.to_be_bytes()`, NOT `to_le_bytes()`, and put `target: u32` BEFORE `id: String` in `ScalarKey::Relation`. Otherwise `FlatFieldStore` binary search breaks!
2. **Per-segment `u32` collision in `facet.rs`:** Never accumulate `ScalarKey::Relation { target, id }` directly into a cross-segment `BTreeMap<ScalarKey, u64>`. Always resolve `target -> seg.relation_targets.name(target)` per segment into `FacetKey::Relation { collection, id }`!
3. **Per-segment `u32` in `Prepared`:** Never precompute a single `ScalarKey::Relation { target: 0, .. }` range across all segments in `FieldIndex::prepare`. Use `Prepared::TextDomain` so `lookup_text_domain` resolves `0..seg.relation_targets.len()` per segment!
4. **Cross-collection `Relation` vs `Relation` comparison:** `("agents", "123") = ("places", "123")` MUST be `false`, `!=` MUST be `true`, and `<`/`<=`/`>`/`>=` MUST be `false`. Meanwhile `Relation("agents", "123") = Event::Text("123")` and `parent = @record.id` MUST be `true`!
5. **`Id` / `Relation` arrays (`has_terminal_array == true`):** Use `element_strings` (bit 7 of `flags_byte`) instead of blocking all `has_terminal_array` fields from `Prepared::TextDomain`, so `tags: [Relation("agents", "a1")]` gets 0-scan `AccessRoute::Exact`!
6. **Dynamic discovery `partial_presence`:** Dynamically auto-created indexes MUST set `partial_presence = true` so `:exists` / `:null` fall back to scanner when earlier records in the segment lacked the field, while pre-declared indexes keep `partial_presence = false` (0 scans).
7. **Remapping on `compact` / `repack`:** Two segments being compacted may have different `RelationTargets` orderings (`["agents", "places"]` vs `["places", "agents"]`). `repack.rs` MUST remap every `TAG_RELATION` key's `target: u32` to the new segment's `RelationTargets`!
8. **Empty `RelationTargets` zero overhead:** Segments with no relations must NOT set `SEG_FLAG_HAS_RELATION_TARGETS` and must write 0 extra bytes in `seg_<id>.idx`.
9. **Never duplicate postings:** If a path is in BOTH `Settings.fields` and `loader.declared_indexes()` (or dynamically discovered), deduplicate into ONE posting slot!
10. **Check all `IndexTarget::Field` matches:** Update `index/mod.rs`, `query/plan.rs`, `query/facet.rs`, `cli/tui/autocomplete.rs`, `cli/tui/app.rs`, and `cli/output.rs` to use `IndexTarget::field_path()`!

---

## 5. Incremental Commit Plan

1. **Commit 1 — Core model, `RelationTargets`, `FlatFieldStore`, and `IndexTarget`:**
   - `Event::{Id, Relation}`, `Event::relation`, `Event::text_span`, `ScalarKey::{Id, Relation}`, `Literal::{Id, Relation}`, `SerializableValue`, `FieldType::Id`, `IndexTarget::{Id, Relation}`, `RelationTargets`, `flat.rs` `TAG_ID`/`TAG_RELATION`, `field.rs` flags + `Prepared::TextDomain` + `relation_slots` / `relation_target_slots`.
2. **Commit 2 — Pre-declared & dynamic auto-indexing, query/sort/facet/evidence, and repack:**
   - `FileLoader::{declared_indexes, has_dynamic_indexes}`, `walk.rs` / `build.rs` / `projection.rs` dynamic auto-creation + `unify_segments`, `predicate.rs` / `term.rs` / `sort.rs` / `facet.rs` / `evidence.rs` / `plan.rs`, `repack.rs` `target: u32` remapping, `Collection::{relations, id_fields}` + `FileCollection::{relations, id_fields, relation_slots, relation_target_slots}` + `FileIndex::relations()` + unit tests.
3. **Commit 3 — Persistence (`SEG 7`, `MANIFEST 10`) & `obj-loader-json` (`CONFIG 3`):**
   - `persist.rs` / `persist_codec.rs` segment `RelationTargets` & manifest `IndexTarget` persistence, `JsonLoader::{with_id_field, with_relation, relations}`, `TypeTrie` `LeafType`, `JSON_LOADER_CONFIG_VERSION = 3`, `schema_fingerprint`, `declared_indexes`, persistence & compaction tests.
4. **Commit 4 — `obj-cli` (`obj.json`, `--fields`, `--facets`, TUI) & benchmark validation:**
   - `config.rs` `"relations"` + `"id"`, `output.rs`, `tui/{app,autocomplete,record}.rs`, CLI/TUI tests, and `bench_musenalm_json` zero-regression verification.

---

## 6. Verification Plan

### Required Commands
```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets --all-features
cargo test -p obj-core --no-default-features
cargo run --release --example bench_musenalm_json -p obj-loader-json
```

### Required Tests
1. **`crates/core/src/storage/relations.test.rs` & `flat.test.rs`:**
   - `RelationTargets` intern/lookup/name round-trips.
   - `FlatFieldStore` encodes `ScalarKey::Id` (`TAG_ID = 13`) and `ScalarKey::Relation` (`TAG_RELATION = 14`, big-endian `target`), with `cmp_encoded` matching `ScalarKey::cmp` across `target = 0, 1, 255, 256, u32::MAX` and arbitrary UTF-8 IDs.
2. **`crates/core/src/query/filter.test.rs` & `facet.test.rs`:**
   - Direct `Collection::build` with `Settings { fields: vec![], auto_fts: false }` auto-creates exact `Id` and `Relation` postings for undeclared `Event::Id` / `Event::Relation`.
   - `Event::relation(None, "abc")` and `Event::relation(Some(""), "abc")` emit `Event::Text("abc")` and create NO relation index.
   - **Polymorphic relation field:** `target` emitting `("agents", "123")` on record 0 and `("places", "123")` on record 1 assigns distinct `u32` IDs, stores both without collision, reports `targets == ["agents", "places"]`, answers `target = "123"` with `AccessRoute::Exact` (0 scans, returning both records), answers `relation_slots("target", "agents", &["123"])` with `[0]`, and `relation_target_slots("target", "places")` with `[1]`.
   - **Mixed types on the same path:** mixing `Event::Id`, `Event::Relation`, `Event::Text`, `Event::Number`, and `Event::Null` on one field succeeds, exposes the path in both `id_fields()` and `relations()`, keeps `relation_slots` 0-scan exact over `TAG_RELATION`, and returns exact query results.
   - **Field-to-field comparisons:** `Relation("agents", "123") = Relation("places", "123")` is `false` (`!=` is `true`, `<` is `false`); `Relation("agents", "123") = Relation("agents", "123")` is `true`; `parent = @record.id`, `author = id`, and `author = label` compare the `id` string.
   - **Array of relations:** `tags: [Relation("agents", "a1"), Relation("agents", "a2")]` answers `tags ?= "a1"` and `tags = "a1"` with `AccessRoute::Exact` (0 scans).
   - **Sorting:** single-target `Relation` and pure `Id` use `SortRoute::Indexed`; polymorphic `Relation` falls back to `SortRoute::Computed` sorted by `id`.
   - **Facets across segments with different `RelationTargets` orderings:** Segment 0 (`agents=0, places=1`) + Segment 1 (`places=0, agents=1`) aggregate cleanly into `Value::Relation { collection: "agents", id: "123" }` and `Value::Relation { collection: "places", id: "123" }` with zero cross-segment collision, and `SerializableValue` serializes as `{"collection": "...", "id": "..."}`.
   - **Dynamic `partial_presence`:** dynamically auto-created indexes fall back safely on `:exists` / `:null` when earlier records lacked the field; pre-declared indexes execute `:exists` / `:null` with `AccessRoute::Exact` (0 scans).
   - **Long IDs (> 64 bytes):** whole-record FTS and regex match 128-byte `Event::Id` and `Event::Relation` IDs cleanly.
3. **`crates/core/src/ingestion/files/persist.test.rs`, `tombstones.test.rs` & `storage/repack.test.rs`:**
   - Save -> reopen (`mmap` and heap) preserves per-segment `RelationTargets`, pre-declared and dynamically discovered `Id`/`Relation` indexes, and `relations()` / `id_fields()` metadata.
   - Compaction (`compact` / `repack`) across segments with inverted local `u32` target orderings remaps `target: u32` cleanly and preserves exact `relation_slots`, `relation_target_slots`, queries, and `facets`.
   - Incremental `add_file` / `update_file` / `remove_file` mask deleted slots in `relation_slots` and `relation_target_slots`.
   - Changing a declared relation target invalidates cached manifests (`OpenError::SchemaChanged`).
4. **`crates/loader-json/src/` (`record.test.rs`, `loader.test.rs`, `index.test.rs`):**
   - `with_id_field` and `with_relation(path, Some("agents"))` emit native `Event::Id` / `Event::Relation` for top-level, nested, and `[*]` array paths; `with_relation(path, None)` stays `Event::Text`; overlapping non-`Auto` `field_types` and `relations` returns an error.
   - Deduplication when a path is in both `Settings.fields` and `JsonLoader::with_relation`.
   - `JsonIndex` save -> reopen preserves `JSON_LOADER_CONFIG_VERSION = 3` config, and `FileIndex::relations()` reports `target_loaded: false` before the target collection is added and `target_loaded: true` once it is added (with zero re-indexing of the source collection).
5. **`crates/cli/src/` (`config.test.rs`, `runner.test.rs`, `output.test.rs`):**
   - `obj.json` `"field_types": { "id": "id" }` and `"relations": { "entry": "entries" }` parse, reject overlap with non-`Auto` `field_types`, execute exact queries, display `Id` / `Relation -> [entries]` in `--fields`, and render `collection:id` in tables and `{"collection", "id"}` in JSON facets.
6. **Benchmark:** `bench_musenalm_json` shows zero regression on untyped JSON builds and queries.

---

## 7. Handoff Prep for Next Task: Querying Through Relations

Once this task is merged, the follow-up task (**Cross-Collection Relation Queries on `FileIndex`**) builds directly on top of these primitives:

1. **Forward traversal (`entry.year >= 1800` on `contents`, including polymorphic fields):**
   - `FileIndex` inspects `source.relations()` for `path` -> gets target collection list `targets`.
   - For each loaded `target_col` in `targets`:
     - Run residual predicate (`year >= 1800`) on `target_col` -> read matching `@record.id`s directly from `target_col`'s `FileCatalog` (`Segment.rows[slot].id`, **0 file reads**).
     - Call `source.relation_slots(path, target_col, &target_ids)` -> probes ONLY `(u32_for(target_col), id)` in `source`'s `FlatFieldStore` (**0 file reads**).
   - Union across `targets` and compose with local predicates (`&&`, `||`, `!()`). Multi-hop chains (`content.entry.series.title = "..."`) recurse innermost-first.
   - Collections referenced before they were added to `FileIndex` work immediately once added, with **zero re-indexing**.
2. **Polymorphic target filtering:** `source.relation_target_slots(path, "places")` answers "links to *any* record in collection `places`" in one O(log N) range scan (**0 file reads**).
3. **Backlinks (`@backlinks.<source>.<field>...`):** run filter on `source` -> extract linked `(collection, id)` pairs matching target -> resolve target slots in O(1) via `FileCatalog::metadata(id)`.
4. **Relation sorting (`SORT BY entry.title`):** iterate `"entries"` in its `title` index order and pull matching `"contents"` slots via `relation_slots` (zero forward table needed for single-hop indexed sorts; optional compact `slot -> key_idx` sidecar can be added later only if computed multi-hop relation sorts need it).

## Implementation report

Implemented and verified on branch `integration/id-and-relation-scalar-keys` in worktree `/home/simon/source/obj-integration-id-and-relation-scalar-keys` (base `15481ae19d`).

### Commits (preceding this report)

- `e6ca4b85b4` — Represent identifiers and collection-qualified relations in scalar postings
- `dab0cb930e` — Discover typed posting paths and remap relation targets across segments
- `5a1ea4383c` — Persist resolved posting schemas and compile JSON relation declarations
- `ec4587c0fb` — Configure and display identifier and relation fields in the CLI and TUI
- `d16444bdc4` — `fix(core): restore partial_presence soundness, facet prefixes, and walk discovery`
  - Enforced `partial_presence` fallback on `FieldIndex::prepare`, `FieldIndex::seal_target`, and `FileCollection::facets_cancellable` (source-scan fallback via `FacetScanner` while keeping `relation_slots` / `relation_target_slots` zero-scan exact).
  - Parallelized resident dynamic field completion (`complete_resident_fields_parallel`) and cleared `partial_presence` once resident completion finishes.
  - Fixed relation facet prefix matching for colon-containing relation IDs (matching either bare `id` or `collection:id`), restored O(log N + K) `break` on sensitive `Store::Memory` prefixes, and added zero-copy `count_flat_typed_prefix` over `Store::Flat::raw_range`.
  - Fixed fixed-index `Settings.fields` vs dynamic discovery in `walk.rs` via `Prefix::key_only_target`.
  - Passed explicit `DictionaryBackend` and `relation_targets` in `align_dynamic`, and tracked `dynamic_bytes` in O(1) in `SegmentBuilder::apply`.
- `a4dd48404f` — `perf(core): optimize flat repack, typed pattern scans, projection interning, and mmap open`
  - Added zero-allocation inline relation target remapping (`RemappedKey`) in `repack_flat_field` and recomputed `direct_strings`, `element_strings`, and `has_terminal_array` from surviving `(first_slot, last_slot)`.
  - Gated `FlatFieldStore::validate_typed_keys` on `CacheOptions::verify_segment_checksums` so lazy `mmap` opens do not fault key pages, while validating all keys regardless of `domain_flags` when verification is enabled.
  - Interned relation collection names as `Arc<str>` on `Projector`, optimized `contains_target` and `lookup_pattern` on `Store::Flat` via `raw_range`, and guarded `selected_slots` with `seg.has_terminal_array`.
- `3ca12a40a2` — `fix(persist,loader-json): prevent ghost dynamic field resurrection and return Result on type/relation conflicts`
  - Fixed `save_targets` so compacted-away dynamic fields are never resurrected in `manifest.bin` and surviving reused segments are rewritten cleanly if any prior dynamic path is dropped.
  - Eliminated redundant detach+realign `BTreeMap` round-trips on reopen via `pad_dynamic_fields`.
  - Changed `JsonLoader::with_field_type` and `JsonLoader::field_types` to return `Result<Self, Error>` on path conflicts with configured relations.
- `5a6cc9dfcf` — `style: enforce Tiger Style function limits, line wraps, and assertions`
  - Split `finish_with_workers`, `visit_record`, `serialize_segment`, and `open_collection_with_base` to stay `<= 70` lines, wrapped lines `<= 100` columns, and strengthened pre/postcondition assertions.
- `26964fb033` — `test: add regression tests for dynamic soundness, prefixes, repack flags, persistence GC, and loader conflicts`

### Verification

- `cargo fmt --check` — passed
- `cargo clippy --workspace --all-targets --all-features -- -D warnings` — passed (0 warnings)
- `cargo test --workspace --all-targets --all-features` — passed (`obj-core`: 309, `obj-loader-json`: 38, `obj-cli`: 34; 0 failed)
- `cargo test -p obj-core --no-default-features` — passed (166 unit + 2 doctests; 0 failed)
- `cargo test --workspace --doc --all-features` — passed (6 doctests; 0 failed)
- Release Musenalm JSON benchmark (`bench_musenalm_json`, 5 alternating rounds on the same host and fixture; all query counts and page sizes matched):
  - Base (`15481ae19d`): median total `1128.6 ms`, query pass `687.2 ms`, summed builds `293.8 ms`
  - Integration (`26964fb033`): median total `1117.4 ms` (`-1.0%`), query pass `670.3 ms` (`-2.5%`), summed builds `306.0 ms`

### Follow-up Simplification (`e9f6d3283f`)

Per user decision, removed dynamic auto-index discovery and collapsed `IndexTarget::Id`/`IndexTarget::Relation` back into normal `IndexTarget::Field(Path)` postings (`+269 / -1487`, net `-1218` lines across 30 files):

- `Settings.fields` is now the sole source of field posting indexes (no dynamic auto-creation, no `FileLoader::declared_indexes()`, no `FileLoader::has_dynamic_indexes()`, no `partial_presence`, no `FacetScanner`, and no `manifest.bin` target-table format change).
- `FieldIndex` caches its observed sorted `relation_targets: Vec<String>` directly from its segments' postings at seal time; `Collection`/`FileCollection::relations()`, `id_fields()`, `relation_slots()`, `relation_target_slots()`, `FileIndex::relations()`, and CLI `--fields` `KIND` column all continue to work over normal `IndexTarget::Field(Path)` postings.
- Verified with `cargo fmt --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo test --workspace --all-targets --all-features` (`obj-core`: 307, `obj-loader-json`: 38, `obj-cli`: 34), `cargo test -p obj-core --no-default-features` (166 + 2 doctests), `cargo test --workspace --doc --all-features` (6 doctests), and 5 alternating same-fixture release runs of `bench_musenalm_json` (`after_discovery`: `140.7 ms` vs `142.8 ms` on `ff7d41fae7`).

### Observed Unindexed Relation Tracking (`3903f13cd9`)

- Extended `SeenPathTrie` (`crates/core/src/storage/paths.rs`) and `walk.rs` to record observed target collection names per visited path node (bounded per path, deduplicated, merged across workers/deltas, and rolled back atomically on failed files) without creating any dynamic field postings.
- Persisted `seen_relations` alongside `seen_paths` in `manifest.bin` (format v10) and exposed them through `Collection::relations()`, `FileCollection::relations()`, `FileIndex::relations()`, and CLI `--fields` for unindexed paths (keeping indexed `FieldIndex` targets authoritative for indexed paths).
- Verified with `cargo fmt --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo test --workspace --all-targets --all-features` (`obj-core`: 308, `obj-loader-json`: 39, `obj-cli`: 34), `cargo test -p obj-core --no-default-features` (167 + 2 doctests), and `cargo test --workspace --doc --all-features` (6 doctests).

### Internal Collection IDs & Hot-Path Isolation (`b823f2e87c`)

- Tightened `ScalarKey` visibility to `pub(crate)` in `crates/core/src/model/mod.rs` and audited all public APIs in `obj-core` and `obj-loader-json` to verify collections are addressed strictly by name externally with zero internal IDs leaked.
- Replaced hot-path collection strings with dense `u32` IDs across ingestion and facet execution:
  - `SeenPathTrie` (`crates/core/src/storage/paths.rs`) stores a single `RelationTargets` intern table per trie and `Vec<(u32, usize)>` per node (with `SeenCheckpoint` truncating targets cleanly on rollback and O(1) `u32` remapping on merge).
  - `Projector` / `Projection` (`crates/core/src/storage/{walk.rs, projection.rs, relations.rs, build.rs}`) replaced `Arc<str>` in `FieldOp::Relation` with `SharedRelationTargets` + worker-local cache + `ScalarKey::Relation { target: u32, id }` and O(1) `SegmentBuilder.target_remap` during segment apply.
  - `query/facet.rs` removed `FacetKey::Relation { collection: String, id: String }`, counting directly into `BTreeMap<ScalarKey, u64>` via per-segment `u32` target remapping and materializing collection names only for final returned page buckets.
- Keyed `FileIndex` (`crates/core/src/ingestion/files/index_store.rs`) internally by crate-private `CollectionId(u32)` with `by_name` (`name -> id`) and dense `entries` (`id -> CollectionEntry`) lookups while keeping the public `FileIndex` API strictly name-based.
- Verified with `cargo fmt --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo test --workspace --all-targets --all-features` (`obj-core`: 309, `obj-loader-json`: 39, `obj-cli`: 34), `cargo test -p obj-core --no-default-features` (167 + 2 doctests), and `cargo test --workspace --doc --all-features` (6 doctests).


