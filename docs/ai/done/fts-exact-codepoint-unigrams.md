# Task: Exact Unicode Code-Point Unigram Channel in FTS (`BigramIndex`)

- **Task ID:** `fts-exact-codepoint-unigrams`
- **Target Integration Branch:** `integration/fts-exact-codepoint-unigrams`
- **Target Integration Worktree:** `../obj-integration-fts-exact-codepoint-unigrams`
- **Base Revision:** `8c76c58cdd` (`main`)
- **Status:** Pending user authorization to start

---

## 1. Problem & Motivation

In the 150-query Musenalm benchmark (`docs/ai/generated/musenalm-150-queries-by-time.md`, revision `8c76c58cdd`), whole-record FTS currently relies solely on a two-channel **case-folded** UTF-8 byte-pair index (`adjacent` and `skip_one` in `crates/core/src/storage/bigram.rs`), which causes two major inefficiencies for `CaseSensitivity::Sensitive` FTS queries:

1. **Single-byte needles fall back to full collection scans (`ScanReason::ShortNeedle`):**
   - `TextIndex::prepare` rejects any needle with `needle.folded().len() < 2`.
   - `Q007` (`*`, `FTS "a"`, case-sensitive) scans all **148,486 files** (**110.264 ms** — the single slowest query in the entire 150-query suite).
2. **Case-folded bigrams cannot avoid file verification on single-character multi-byte needles or prune uppercase/case-sensitive mismatches:**
   - `Q006` (`*`, `FTS "ü"`, case-sensitive) scans **66,198 files** (**55.079 ms**) to return 65,548 matches — the 650 extra scans are uppercase `"Ü"` false positives from case folding, and every single matching file still has to be opened because `Prepared::Text::needs_verify()` is unconditionally `true`.
   - Multi-character case-sensitive FTS queries with uppercase letters suffer large false-positive scan rates from case folding: e.g., `Q026` (`contents`, `FTS "Der"`) scans **80,994 files** (**55.014 ms**) for only **18,825 matches**, and `Q021` (`entries`, `FTS "WIEN"`) scans **893 files** for **230 matches**.

### Solution

Add a third FTS channel per segment storing **exact (unfolded) Unicode code points (`char` as `u32`)** present in each record's text/number spans (including 1-character spans), with **no folded unigrams**:

1. **Single-`char`, `CaseSensitivity::Sensitive` FTS queries** (`needle.literal.chars().count() == 1`):
   - Rust's `span.contains(needle)` for a 1-scalar string is mathematically equivalent to exact `char` membership across the record's spans (no Unicode normalization is performed).
   - Looking up `codepoints[ch as u32]` has **zero false positives and zero false negatives**.
   - Plan as `AccessRoute::Exact` (`needs_verify() == false`) → **0 file scans** for `Q007` (`"a"`), `Q006` (`"ü"`), and any single Unicode character (ASCII, accented, Greek, Cyrillic, CJK, emoji, etc.).
2. **Multi-`char`, `CaseSensitivity::Sensitive` FTS queries** (`needle.literal.chars().count() >= 2`):
   - Intersect the existing folded bigram candidates (`adjacent` + `skip_one`) with the exact code-point postings for the needle's unique `char`s, keeping `needs_verify() == true` (`AccessRoute::Candidates`).
   - Eliminates case-folding false positives whenever a record lacks any required uppercase/exact character (e.g., `"der"` when searching `"Der"`, or `"Wien"` when searching `"WIEN"`).
3. **`CaseSensitivity::Insensitive` FTS queries:**
   - **Unchanged.** Do **not** build or store folded unigrams. 1-byte folded insensitive needles still return `Err(ScanReason::ShortNeedle)`; ≥2-byte folded insensitive needles still query `adjacent` + `skip_one` with `needs_verify() == true`.

---

## 2. Scope & Hard Constraints

Before starting, read and follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.

### In scope
- Generalizing `Packed` / `PackedBuilder` in `crates/core/src/storage/packed.rs` to support both `u16` (bigrams) and `u32` (Unicode code points) keys cleanly without duplicating column encoding/decoding logic.
- Adding an exact (unfolded) `codepoints` channel to `BigramBuilder` and `BigramIndex` (both `FtsBackend::Packed` and `FtsBackend::BTree`) in `crates/core/src/storage/bigram.rs`.
- Updating `TextIndex` (`crates/core/src/storage/text.rs`) and `Prepared::Text` (`crates/core/src/storage/backend.rs`) to support exact single-char sensitive lookups (`needs_verify() == false`) and multi-char sensitive code-point intersection (`needs_verify() == true`).
- Updating segment & manifest persistence (`crates/core/src/ingestion/files/persist.rs`) to persist and zero-copy `mmap`-load the 3rd FTS channel with clean format version bumps.
- Updating affected tests and adding thorough unit + integration + persistence tests in separate `.test.rs` files.
- Running the full validation suite and Musenalm before/after benchmarks.

### Out of scope (do NOT do these)
- **Do NOT** add folded unigrams or change `CaseSensitivity::Insensitive` behavior.
- **Do NOT** change `FailedFile` (`crates/core/src/ingestion/files/failure.rs`) or its `Gram` manifest encoding — keep `Gram` as `Adjacent(u16) | SkipOne(u16)`.
- **Do NOT** wire `TextIndex` as a pre-filter for field predicates (`=`, `~`, `?=`, `?~`) — that is a separate follow-up task.
- **Do NOT** add any new external crate dependencies.
- **Do NOT** introduce any new `unsafe` blocks (use `to_le_bytes` / `from_le_bytes`).
- **Do NOT** edit anything in `docs/human/`.
- **Do NOT** commit to `main`; use the integration branch and sibling worktree per `docs/ai/README.md`.

---

## 3. Detailed Step-by-Step Implementation Plan

Follow these steps in order. Keep functions focused and concise, add assertions for invariants (Tiger Style), comment every new or modified `struct` and non-obvious invariant (`docs/human/coding_style.md`), and place all tests in `.test.rs` files.

---

### Step 1: Generalize `Packed` and `PackedBuilder` for `u16` and `u32` keys

**File:** `crates/core/src/storage/packed.rs`

Currently `Packed` and `PackedBuilder` hardcode `KEY_BYTES = size_of::<u16>()` and `u16` keys. Both bigram channels (`u16`) and the new code-point channel (`u32`) use the exact same on-disk layout (`sorted little-endian keys | u32 end offsets | concatenated sparse LEB128 or dense bitset columns`) and the exact same `Column<'a>` intersection engine.

1. Define a crate-internal key trait in `crates/core/src/storage/packed.rs` (or a small helper module if preferred, though keeping it in `packed.rs` is cleanest):
   ```rust
   /// Fixed-width integer key stored in sorted little-endian order inside a `Packed` channel.
   pub(crate) trait PackedKey: Copy + Ord {
       const KEY_BYTES: usize;
       fn write_le(self, out: &mut Vec<u8>);
       fn read_le(bytes: &[u8]) -> Self;
   }
   ```
   Implement `PackedKey` for `u16` (`KEY_BYTES = 2`, `to_le_bytes` / `from_le_bytes`) and `u32` (`KEY_BYTES = 4`, `to_le_bytes` / `from_le_bytes`). Add compile-time `const` assertions checking `u16::KEY_BYTES == 2` and `u32::KEY_BYTES == 4`.
2. Generalize `GramBlock` (in `crates/core/src/storage/bigram.rs`) or define a generic `pub(super) struct SlotBlock<K> { pub(super) key: K, pub(super) first_slot: u32, pub(super) bits: u64 }` with `pub(super) type GramBlock = SlotBlock<u16>;` and `pub(super) type CodepointBlock = SlotBlock<u32>;`.
   - `SlotBlock<K>::slots(&self)` continues to call `set_slots(self.first_slot, self.bits)`.
3. Generalize `PackedBuilder<K: PackedKey = u16>` and `Packed<K: PackedKey = u16>`:
   - `PackedBuilder<K>`: `keys: Vec<K>`, `ends: Vec<u32>`, `data: Vec<u8>`, `dense_bytes: usize`.
   - `Packed<K>`: store `PhantomData<K>` alongside `bytes: FlatBytes`, `count: u32`, `ends_start: usize`, `data_start: usize`, `dense_bytes: usize`.
   - Replace `KEY_BYTES` with `K::KEY_BYTES` in `seal`, `from_bytes`, and `key_at`.
   - `PackedBuilder<K>::push(&mut self, blocks: &[SlotBlock<K>])` uses `blocks[0].key`.
   - `PackedBuilder<K>::push_slots(&mut self, key: K, slots: &Slots)` works identically for `u16` and `u32`.
   - `Packed<K>::posting(&self, key: K) -> Option<Column<'_>>` binary-searches `self.key_at(mid).cmp(&key)`.
   - `Packed<K>::visit(&self, mut emit: impl FnMut(K, Column<'_>))` visits every `(key, column)`.
   - `Column<'a>` stays completely non-generic — `Packed<u16>::posting` and `Packed<u32>::posting` both return `Option<Column<'_>>`, so `Column::intersect(&mut columns, input)` intersects bigrams and code points together with zero overhead.

**Check:** `Packed<u16>` has byte-for-byte identical layout to the previous `Packed`. `Packed<u32>` has `4 * count` key bytes followed by `4 * count` end-offset bytes followed by `data`.

---

### Step 2: Add `CodepointChannel` and `codepoints` to `BigramBuilder` & `BigramIndex`

**File:** `crates/core/src/storage/bigram.rs`

#### 2a. Keep `Gram` unchanged; add `unique_codepoints` helper
- Keep `pub(crate) enum Gram { Adjacent(u16), SkipOne(u16) }` untouched so `crates/core/src/ingestion/files/failure.rs` and `manifest.bin`'s failed-file gram encoding do not change.
- Add a helper to extract sorted, deduplicated raw Unicode scalar values for a needle:
  ```rust
  pub(crate) fn query_codepoints(literal: &str) -> Vec<u32> {
      let mut keys: Vec<u32> = literal.chars().map(u32::from).collect();
      keys.sort_unstable();
      keys.dedup();
      keys
  }
  ```
  Assert `!keys.is_empty()` when called on a non-empty `Needle`.

#### 2b. Add `CodepointChannel` for fast, low-overhead ingestion
Add a documented struct `CodepointChannel` inside `crates/core/src/storage/bigram.rs`:
- **Fields:**
  - `latin1: Box<[u64; 256]>` (or `[u64; 256]` — only **2 KB**, fits in L1 cache and covers all ASCII + Latin-1 `U+0000..=U+00FF`, including `ä`, `ö`, `ü`, `ß`, `Ä`, `Ö`, `Ü`).
  - `latin1_dirty: bool` (optional fast flag so `flush()` skips scanning 256 words if a 64-record window had no Latin-1 chars, or just scan the 256 words — 2 KB takes ~25 ns).
  - `other: HashMap<u32, u64>` (only populated for code points `>= 0x100` within the current 64-record word; uses `std::collections::HashMap`, no new crate needed).
  - `blocks: Vec<SlotBlock<u32>>`
  - `postings: Option<BTreeMap<u32, Slots>>`
- **Methods (mirroring `Channel`):**
  - `new()`: zeroed `[0u64; 256]`, empty `other`, empty `blocks`, `postings: None`.
  - `reset(&mut self)`: `self.latin1.fill(0); self.other.clear(); self.blocks.clear(); self.postings = None;`.
  - `#[inline] fn add_ascii(&mut self, byte: u8, bit: u64)`: `self.latin1[usize::from(byte)] |= bit;`.
  - `#[inline] fn add_char(&mut self, ch: char, bit: u64)`:
    ```rust
    let cp = u32::from(ch);
    if cp < 256 {
        self.latin1[cp as usize] |= bit;
    } else {
        *self.other.entry(cp).or_insert(0) |= bit;
    }
    ```
  - `flush(&mut self, first_slot: u32)`:
    - Count or check spill threshold: if `self.blocks.len() + 256 + self.other.len() > BLOCKS_MAX`, call `self.publish()`.
    - For `(cp, word)` in `self.latin1.iter_mut().enumerate()`: if `*word != 0`, push `SlotBlock { key: cp as u32, first_slot, bits: std::mem::take(word) }`.
    - For `(cp, bits)` in `self.other.drain()`: assert `bits != 0 && cp >= 256`, push `SlotBlock { key: cp, first_slot, bits }`.
  - `publish(&mut self)`: exact same sort-by-`(key, first_slot)` + `chunk_by` + union into `BTreeMap<u32, Slots>` as `Channel::publish`.
  - `finish(&mut self, count: u32) -> Packed<u32>`: assert `self.latin1.iter().all(|&w| w == 0)` and `self.other.is_empty()`, build `PackedBuilder::<u32>::new(count)` and `.seal()`.
  - `finish_btree(&mut self) -> BTreeMap<u32, Slots>`: exact same as `Channel::finish_btree`.

#### 2c. Single-pass `BigramBuilder::add_span`
Add `codepoints: CodepointChannel` to `BigramBuilder` and update `with_backend`, `reset`, `add_span`, `flush`, and `finish`.

In `BigramBuilder::add_span(&mut self, slot: u32, span: &str)`:
- **CRITICAL INVARIANT:** Record exact unfolded code points for **every** character in `span`, **including 1-character spans** (where `pair_walker` emits 0 bigrams!).
- **Single-pass implementation with ASCII fast path:**
  ```rust
  pub(crate) fn add_span(&mut self, slot: u32, span: &str) {
      assert_eq!(slot, self.count);
      let bit = 1 << (slot % WORD_BITS);
      let mut walk = pair_walker(|gram| match gram {
          Gram::Adjacent(pair) => self.adjacent.add(pair, bit),
          Gram::SkipOne(pair) => self.skip_one.add(pair, bit),
      });
      if span.is_ascii() {
          for &byte in span.as_bytes() {
              self.codepoints.add_ascii(byte, bit);
              walk(byte.to_ascii_lowercase());
          }
      } else {
          for ch in span.chars() {
              self.codepoints.add_char(ch, bit);
              if ch.is_ascii() {
                  walk((ch as u8).to_ascii_lowercase());
              } else {
                  let mut buf = [0u8; 4];
                  crate::query::text::for_each_folded_char(ch, |folded| {
                      if folded.is_ascii() {
                          walk(folded as u8);
                      } else {
                          folded.encode_utf8(&mut buf).bytes().for_each(&mut walk);
                      }
                  });
              }
          }
      }
  }
  ```
  *(Helper `for_each_folded_char(scalar: char, emit: impl FnMut(char))` in `crates/core/src/query/text.rs` calls `scalar.case_fold_with(Variant::Full, Locale::NonTurkic).for_each(emit)` so folding logic remains centralized in one place and produces bit-for-bit identical folded bytes to `folded_pairs`!)*

#### 2d. Add `codepoints` to `BigramIndex`
Update `BigramIndex` in `crates/core/src/storage/bigram.rs`:
```rust
/// Physical storage backing for one segment's bigram and exact code-point channels.
pub(crate) enum BigramIndex {
    /// Packed sparse LEB128 / dense bitset columns (default, mmap-ready).
    Packed {
        adjacent: Packed<u16>,
        skip_one: Packed<u16>,
        codepoints: Packed<u32>,
    },
    /// Legacy `BTreeMap` channels retained for perf comparisons.
    BTree {
        adjacent: BTreeMap<u16, Slots>,
        skip_one: BTreeMap<u16, Slots>,
        codepoints: BTreeMap<u32, Slots>,
    },
}
```
Update its methods:
- `#[cfg(feature = "file-ingestion")]`:
  - `from_packed(adjacent: Packed<u16>, skip_one: Packed<u16>, codepoints: Packed<u32>) -> Self` — assert all three `dense_bytes()` match.
  - Define a small struct `pub(crate) struct PackedFtsChannels<'a> { pub(crate) adjacent: Cow<'a, Packed<u16>>, pub(crate) skip_one: Cow<'a, Packed<u16>>, pub(crate) codepoints: Cow<'a, Packed<u32>> }` returned by `as_packed_channels(&self, record_count: u32)`.
  - `is_mapped(&self) -> bool` — check `adjacent.is_mapped() && skip_one.is_mapped() && codepoints.is_mapped()`.
- `candidates(&self, grams: &[Gram], codepoints: &[u32], input: Option<&Slots>) -> Cow<'_, Slots>`:
  - Assert `!grams.is_empty() || !codepoints.is_empty()`.
  - In `packed_candidates`:
    - Reserve `Vec::with_capacity(grams.len() + codepoints.len())`.
    - Push each `Gram` posting column (`adjacent.posting(pair)` / `skip_one.posting(pair)`), returning empty `Slots` immediately on `None`.
    - Push each `cp` posting column (`codepoints_packed.posting(cp)`), returning empty `Slots` immediately on `None`.
    - Call `Column::intersect(&mut columns, input)`.
  - In `btree_candidates`:
    - Handle `input.is_some_and(Slots::is_empty)` → empty.
    - Handle fast single-key borrow when `grams.len() + codepoints.len() == 1 && input.is_none()` (works for both a single `Gram` and a single `codepoint`!).
    - Otherwise collect `&Slots` from `input`, all `grams`, and all `codepoints` (returning empty on any `None`), then call `intersect_slots(&mut sets)`.
- **Inspection / diagnostics visiting:**
  - Keep `visit(&self, emit: impl FnMut(Gram, GramColumn<'_>))` for existing bigram tests, **and** add `visit_codepoints(&self, emit: impl FnMut(u32, GramColumn<'_>))` (or a single `TextKey` enum `{ Adjacent(u16), SkipOne(u16), Codepoint(u32) }`). Having `visit_codepoints` alongside `visit` is minimal and keeps existing test helpers clean.

---

### Step 3: Wire `TextIndex` and `Prepared::Text`

**Files:** `crates/core/src/storage/text.rs`, `crates/core/src/storage/backend.rs`

1. Define a cached probe struct in `crates/core/src/storage/text.rs` (or `backend.rs`):
   ```rust
   /// Cached bigram and exact code-point keys derived once per query needle.
   pub(crate) struct TextProbe {
       pub(crate) grams: Vec<bigram::Gram>,
       pub(crate) codepoints: Vec<u32>,
   }
   ```
2. Update `Prepared::Text` in `crates/core/src/storage/backend.rs`:
   ```rust
   Text {
       index: &'a TextIndex,
       needle: &'a Needle<'a>,
       probe: OnceLock<TextProbe>,
       verify: bool,
   },
   ```
   And update `Prepared::needs_verify(&self) -> bool`:
   ```rust
   Self::Text { verify, .. } => *verify,
   ```
3. Update `TextIndex::prepare` in `crates/core/src/storage/text.rs` to follow this exact decision table:

   | `needle.case` | `needle.literal.chars().count()` | `needle.folded().len()` | Result | `verify` | `probe` keys built on first lookup |
   | --- | --- | --- | --- | --- | --- |
   | `Sensitive` | `== 1` | any (`>= 1`) | `Ok(Prepared::Text { ..., verify: false })` | `false` (`AccessRoute::Exact`) | `grams = []`, `codepoints = [ch as u32]` |
   | `Sensitive` | `>= 2` | `>= 2` (always true) | `Ok(Prepared::Text { ..., verify: true })` | `true` (`AccessRoute::Candidates`) | `grams = query_keys(needle.folded())`, `codepoints = query_codepoints(needle.literal)` |
   | `Insensitive` | any | `< 2` | `Err(ScanReason::ShortNeedle)` | n/a | n/a |
   | `Insensitive` | any | `>= 2` | `Ok(Prepared::Text { ..., verify: true })` | `true` (`AccessRoute::Candidates`) | `grams = query_keys(needle.folded())`, `codepoints = []` |

   *Double-check:* Can a single `char` ever have `chars().count() == 1` with `CaseSensitivity::Sensitive` and be a false positive or false negative?
   - **No:** `Needle::matches` (`crates/core/src/query/text.rs:36-37`) and `JsonLoader::scan` (`crates/loader-json/src/scan.rs:14-15`) both check `span.contains(needle.literal)` over the exact same scalar string/number spans passed to `BigramBuilder::add_span`. For a 1-`char` string `s`, `span.contains(s)` holds if and only if `span.chars().any(|c| c == ch)`. Because `codepoints` records every raw `char` in every span (including 1-char spans), `codepoints[ch as u32]` is 100% exact.
   - *Double-check test counter:* Note that `bigram::query_keys` increments `tests::PREPARATIONS` under `#[cfg(test)]`. Verify `crates/core/src/storage/bigram.test.rs` to ensure any preparation-count tests still pass (they test multi-char needles or direct `query_keys` calls).

4. Update `TextIndex::lookup` in `crates/core/src/storage/text.rs`:
   - Initialize `probe` via `OnceLock::get_or_init`:
     ```rust
     let probe = probe.get_or_init(|| match needle.case {
         CaseSensitivity::Sensitive => {
             let mut chars = needle.literal.chars();
             let first = chars.next().expect("non-empty needle");
             if chars.next().is_none() {
                 TextProbe {
                     grams: Vec::new(),
                     codepoints: vec![u32::from(first)],
                 }
             } else {
                 TextProbe {
                     grams: bigram::query_keys(needle.folded()),
                     codepoints: bigram::query_codepoints(needle.literal),
                 }
             }
         }
         CaseSensitivity::Insensitive => TextProbe {
             grams: bigram::query_keys(needle.folded()),
             codepoints: Vec::new(),
         },
     });
     ```
   - Call `store.candidates(&probe.grams, &probe.codepoints, input)`.

5. Update `TextIndex::tally` in `crates/core/src/storage/text.rs`:
   - Count both bigram keys (`size_of::<u16>()`) and code-point keys (`size_of::<u32>()`):
     - Maintain `gram_keys: BTreeSet<Gram>` and `cp_keys: BTreeSet<u32>`.
     - For each segment:
       - `segment.visit(|key, column| { gram_keys.insert(key); inventory.posting_memberships += column.members(); inventory.payload_bytes += size_of::<u16>() as u64 + column.payload_bytes(); });`
       - `segment.visit_codepoints(|cp, column| { cp_keys.insert(cp); inventory.posting_memberships += column.members(); inventory.payload_bytes += size_of::<u32>() as u64 + column.payload_bytes(); });`
     - `inventory.distinct_keys = (gram_keys.len() + cp_keys.len()) as u64;`
     - Update the post-condition assertion accordingly (`inventory.payload_bytes >= gram_keys.len() as u64 * size_of::<u16>() as u64 + cp_keys.len() as u64 * size_of::<u32>() as u64`).
   - Update the doc comment on `IndexInventory` in `crates/core/src/diagnostics.rs` to mention code-point keys alongside bigrams.

---

### Step 4: Update Segment & Manifest Persistence

**File:** `crates/core/src/ingestion/files/persist.rs`

1. **Version constants:**
   - Split segment version from tombstone version so tombstones don't unnecessarily churn, and bump both segment and manifest format versions so stale caches cleanly trigger `OpenError::IncompatibleVersion` (causing `open_or_build` to rebuild automatically):
     - `const SEG_FORMAT_VERSION: u32 = 2;` (was `FORMAT_VERSION = 1`)
     - `const TOMB_FORMAT_VERSION: u32 = 1;` (was `FORMAT_VERSION = 1`)
     - `const MANIFEST_FORMAT_VERSION: u32 = 4;` (was `3` — update doc comment to note v4 adds the FTS exact code-point segment channel)
   - Update the `const _: () = { ... };` assertions accordingly.
   - Use `SEG_FORMAT_VERSION` in `serialize_segment` and `open_mapped_segment`, and `TOMB_FORMAT_VERSION` in `serialize_tombstones` and `read_tombstones`.

2. **Segment directory & payload (`serialize_segment`, `read_segment_directories`, `build_mapped_indexes`):**
   - Change `fts_dir_bytes` from `2 * (4 * 2 + 8 * 2)` to `3 * (4 * 2 + 8 * 2)`.
   - Change `Option<[FtsDirEntry; 2]>` to `Option<[FtsDirEntry; 3]>`.
   - In `serialize_segment`:
     - Write 3 `FtsDirEntry` records in order: `[adjacent, skip_one, codepoints]`.
     - Append the 3 raw byte slices in the exact same order: `adjacent.as_raw_bytes()`, `skip_one.as_raw_bytes()`, `codepoints.as_raw_bytes()`.
     - Keep the `assert_eq!(SEG_HEADER_BYTES as u64 + body.len() as u64, blob_offset);` invariant check.
   - In `read_segment_directories`:
     - Read 3 `FtsDirEntry` entries when `has_fts` is `true`.
   - In `build_mapped_indexes`:
     - Destructure `Some([adj, skip, cp])`.
     - Check `adj.dense_bytes`, `skip.dense_bytes`, and `cp.dense_bytes` all equal `expected_dense`.
     - Decode `adjacent = Packed::<u16>::from_bytes(...)`, `skip_one = Packed::<u16>::from_bytes(...)`, and `codepoints = Packed::<u32>::from_bytes(...)`.
     - Construct `Some(Arc::new(BigramIndex::from_packed(adjacent, skip_one, codepoints)))`.

---

### Step 5: Update Existing Tests & Add Comprehensive New Tests

#### 5a. Existing tests that will need updating
1. **`crates/core/src/query/diagnostics.test.rs`:**
   - Lines ~174–183 (`explain_reports_...` / short needle check):
     - `fts("a", CaseSensitivity::Sensitive)` now produces `AccessRoute::Exact { index: 0 }` (assert this explicitly!).
     - Add an assertion that `fts("a", CaseSensitivity::Insensitive)` still produces `AccessRoute::Scan(ScanReason::ShortNeedle)`.
   - Lines ~187–214 (`build_inventory_reports_keys_and_posting_memberships`):
     - For `[{"v":"aa"}, {"v":"aa"}, {"v":"ab"}, {}]`, the `WholeRecord` index now has:
       - Bigram keys: `Adjacent("aa")` (slots 0, 1 → 2 memberships, 2 sparse bytes), `Adjacent("ab")` (slot 2 → 1 membership, 1 sparse byte) → 2 keys, 3 memberships, `2*(2) + 3 = 7` bytes.
       - Code-point keys: `'a'` (slots 0, 1, 2 → 3 memberships, 3 sparse bytes), `'b'` (slot 2 → 1 membership, 1 sparse byte) → 2 keys, 4 memberships, `2*(4) + 4 = 12` bytes.
       - Combined `WholeRecord` inventory: `distinct_keys = 4`, `posting_memberships = 7`, `payload_bytes = 19`.
       - Separate the `Field` vs `WholeRecord` assertions cleanly in the loop.
   - Lines ~217–223 (`text_inventory_counts_adjacent_and_skip_one_memberships_independently`):
     - For `["aaa", "aa"]`: bigrams = `Adjacent("aa")` (2 slots) + `SkipOne("aa")` (1 slot) = 2 keys / 3 memberships; codepoints = `'a'` (2 slots) = 1 key / 2 memberships → total `distinct_keys = 3`, `posting_memberships = 5`.
   - Lines ~226–251 (`inventory_counts_shared_field_keys_and_grams_once_across_segments`):
     - For `["ab", "bc", "ab", "cd"]`: field index still has 3 distinct keys / 4 memberships; `WholeRecord` now has 3 bigram keys (`ab`, `bc`, `cd`, 4 memberships) + 4 codepoint keys (`a`, `b`, `c`, `d`: `a`→2, `b`→3, `c`→2, `d`→1 = 8 memberships) → `distinct_keys = 7`, `posting_memberships = 12`. `payload_bytes == first.payload_bytes + second.payload_bytes` still holds!
2. **`crates/core/src/ingestion/files/persist.test.rs`:**
   - Line ~758: update `let BigramIndex::Packed { adjacent, skip_one } = text` to include `codepoints` and assert `codepoints.is_mapped()`.
   - Check any test around line 1085 that hardcodes manifest/segment version numbers (ensure incompatible version tests write a version != `MANIFEST_FORMAT_VERSION` / `SEG_FORMAT_VERSION`).

#### 5b. New tests to add (in `.test.rs` files)
1. **`crates/core/src/storage/bigram.test.rs`:**
   - **Packed vs BTree parity for code points:** Verify both `FtsBackend::Packed` and `FtsBackend::BTree` produce identical candidate sets for single-char ASCII (`"a"`, `"A"`), Latin-1 (`"ü"`, `"Ü"`, `"ß"`), BMP non-Latin-1 (`"Ω"`, `"中"`), and supplementary plane (`"🎉"`, `U+1F389`) code points, including across >64 records (testing word boundaries, sparse-to-dense crossover, and `BLOCKS_MAX` spill + `reset()` reuse).
   - **1-character spans:** Verify a record containing only `"a"` (1 byte) or `"ü"` (1 char) or `"🎉"` (1 char) produces the exact code-point posting and matches `candidates(&[], &[ch as u32], None)` even though `adjacent` and `skip_one` are empty for that record.
   - **No case folding in code points:** Verify `"A"` does NOT appear in `codepoints['a']`, `"a"` does NOT appear in `codepoints['A']`, `"Ü"` does NOT appear in `codepoints['ü']`, and `"ß"` does NOT appear in `codepoints['s']`.
   - **Combined bigram + codepoint intersection:** Verify `candidates(&grams, &codepoints, input)` prunes records containing `"der"` (no `'D'`) when querying `"Der"`, while keeping `"Der"` and `"Die der"` (which is then filtered by verification).
   - **Empty / missing code point short-circuit:** Verify querying a code point absent from the segment returns empty `Slots` immediately.
2. **`crates/core/src/query/query.test.rs` & `crates/core/src/query/diagnostics.test.rs`:**
   - **Exact single-char sensitive FTS (`AccessRoute::Exact`):**
     - `FTS "a"` (sensitive) on records containing `"a"`, `"A"`, `"bar"`, `"BAR"`, `""`, `123` → exact match set (`"a"`, `"bar"`), `route == AccessRoute::Exact`, `records_scanned == 0`, `candidates_checked == 0`.
     - `FTS "ü"` (sensitive) on records containing `"ü"`, `"Ü"`, `"Frühling"`, `"Übung"` → matches only `"ü"` and `"Frühling"`, `route == AccessRoute::Exact`, `candidates_checked == 0`.
     - `FTS "中"` and `FTS "🎉"` (sensitive) → `AccessRoute::Exact`, `candidates_checked == 0`.
   - **Negated & compound single-char sensitive FTS:**
     - `Not(Fts("a", Sensitive))` and `And(Fts("a", Sensitive), field = ...)` return exact results with 0 scans for the FTS term.
   - **Case-insensitive 1-byte FTS stays unchanged:**
     - `FTS "a"` (insensitive) still routes to `Scan(ShortNeedle)` and matches both `"a"` and `"A"` (plus Unicode expansion `"ẚ"` if tested).
     - `FTS "ü"` (insensitive) still routes to `Candidates` (folded bigram) and matches both `"ü"` and `"Ü"`.
   - **Multi-char sensitive FTS pruning:**
     - `FTS "Der"` (sensitive) on `["Der Tag", "der Tag", "Die der", "abc"]`: `candidates_checked == 2` (`"Der Tag"` and `"Die der"`, NOT `"der Tag"`), `output_slots == 1` (`"Der Tag"`).
3. **`crates/core/src/ingestion/files/files.test.rs` & `crates/core/src/ingestion/files/persist.test.rs`:**
   - **File-backed zero-scan check:** Build a `FileCollection` with `auto_fts = true`, run `FTS "a"` and `FTS "ü"` (`CaseSensitivity::Sensitive`), and assert `summary.scan_files_opened == 0` and `summary.candidates_scanned == 0` while returning exact results (including for a file whose only matching field is a 1-char string `"a"`).
   - **Persistence round-trip & `mmap`:** Save the collection, reopen via `FileCollection::open` with both `use_mmap: true` and `use_mmap: false`, verify `BigramIndex::is_mapped()` is `true` for `use_mmap: true`, and verify `FTS "a"`, `FTS "ü"`, `FTS "🎉"`, and `FTS "Der"` all return identical counts with `scan_files_opened == 0` for the single-char queries.
   - **Delta + refresh + compact:** Add/update/remove a file containing a unique code point, refresh, verify queries before and after `compact()`.
   - **Stale segment version check:** Corrupt/downgrade segment header version byte (`SEG_FORMAT_VERSION` → `1`) and verify `open()` rejects the cache cleanly.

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

### Benchmarks (compare against base `8c76c58cdd`)

Run 1 warm-up pass + 3 measured passes in release mode:

```bash
cargo build --release --locked --offline -p obj-loader-json --example bench_musenalm_json
./target/release/examples/bench_musenalm_json > /tmp/warmup.json
./target/release/examples/bench_musenalm_json > /tmp/run1.json
./target/release/examples/bench_musenalm_json > /tmp/run2.json
./target/release/examples/bench_musenalm_json > /tmp/run3.json
```

Also verify persistence cache save/open + BTree FTS backend parity:

```bash
./target/release/examples/bench_musenalm_json --save-cache /tmp/obj_cp_cache
./target/release/examples/bench_musenalm_json --open-cache /tmp/obj_cp_cache
./target/release/examples/bench_musenalm_json --fts-backend btree > /tmp/btree.json
rm -rf /tmp/obj_cp_cache /tmp/warmup.json /tmp/run1.json /tmp/run2.json /tmp/run3.json /tmp/btree.json
```

### Acceptance criteria

1. **Correctness:**
   - All workspace tests and clippy checks pass with `-D warnings`.
   - In `bench_musenalm_json`, 150/150 `page_size_ok == true`, and **exact match** on all 150 query totals vs baseline `8c76c58cdd` (148/150 `count_ok == true`; `Q020` = 165, `Q027` = 2,114).
   - Both `FtsBackend::Packed` and `FtsBackend::BTree` return identical totals on all 150 queries.
   - `--save-cache` followed by `--open-cache` succeeds and matches all 150 query totals.
2. **Expected query improvements (Musenalm 150-query suite):**
   - `Q007` (`FTS "a"`): `scan_files_opened == 0`, `total == 147,798`, median time drops from **~110.3 ms** to **< 5 ms**.
   - `Q006` (`FTS "ü"`): `scan_files_opened == 0`, `total == 65,548`, median time drops from **~55.1 ms** to **< 5 ms**.
   - `Q026` (`FTS "Der"`): `scan_files_opened` drops noticeably below baseline **80,994** (`total == 18,825`).
   - `Q021` (`FTS "WIEN"`): `scan_files_opened` drops noticeably below baseline **893** (`total == 230`).
3. **Ingestion & footprint guardrails:**
   - Total index build wall time across all 7 Musenalm collections stays within ~5% of baseline (~333 ms on Linux i9-13900K).
   - Persisted cache size (`--save-cache` `total_cache_bytes`) increases by at most ~5% (~2–3 MB on Musenalm's ~60 MB cache).

---

## 5. Common Pitfalls Checklist (Read Before Coding)

- [ ] **1-char spans:** Do NOT rely on `pair_walker` to trigger code-point recording. A 1-char span like `"a"` or `"ü"` never calls `pair_walker`'s emit closure; code points MUST be recorded directly from the input `span` loop.
- [ ] **No case folding on code points:** `self.codepoints.add_ascii(byte, bit)` / `self.codepoints.add_char(ch, bit)` must receive the **raw unfolded** byte/char, BEFORE `to_ascii_lowercase()` or `case_fold_with(...)`.
- [ ] **Do not break `BigramBuilder::reset()`:** Workers reuse `BigramBuilder` across segments. `CodepointChannel::reset()` must clear `latin1`, `other`, `blocks`, and `postings`.
- [ ] **Do not break `FailedFile`:** Leave `Gram` as a 2-variant `u16` enum (`Adjacent`, `SkipOne`) so `failure.rs` and `manifest.bin` failed-file gram serialization stay untouched.
- [ ] **Feature flags:** `Packed::from_bytes`, `as_raw_bytes`, `len`, `dense_bytes`, `is_mapped`, `BigramIndex::from_packed`, and `as_packed_channels` are gated behind `#[cfg(feature = "file-ingestion")]` — make sure `--no-default-features` compiles with zero dead-code warnings under `-D warnings`.
- [ ] **Style rules:** Comment all structs (`docs/human/coding_style.md`), keep tests in `.test.rs` files, add assertions for invariants (`docs/human/TIGER_STYLE.md`).

## Implementation report

Completed 2026-12-01 on `integration/fts-exact-codepoint-unigrams` from `8c76c58cdd`. Implementation commit `0413f0c882`. The integration worktree is `/home/simon/source/obj-integration-fts-exact-codepoint-unigrams` and is retained for merge review. There were no subordinate branches.

Both packed and BTree FTS indexes now store exact Unicode scalar memberships alongside folded adjacent and skip-one byte pairs. The builder records scalars across individual text and number spans, including single-character spans. Case-sensitive single-scalar queries use exact postings. Longer sensitive needles intersect scalar and bigram postings before verification. Insensitive lookups retain their existing folded-bigram behavior. The segment format is v2 and the manifest is v4. Existing caches require rebuilding. Tombstones retain their v1 format.

### Validation

The mandatory formatting, three Clippy, and four test commands listed in section 4 all passed, including warnings-as-errors and both minimum-feature configurations. The all-feature workspace suite ran 249 tests and five additional doc tests. Minimum-feature checks ran 125 core tests, three core doc tests, and nine CLI tests. Coverage includes scalar-only spans, case differences, supplementary characters, spill and builder reuse, mixed probes, negation, file scan counters, mmap and owned cache reads, refresh, compaction, and rejection of an old segment header.

### Musenalm benchmark

Linux 7.3.3, Intel Core i9-13900K, Rust 1.100.0. Used the release build and benchmark commands in section 4 on the seven-collection Musenalm fixture (148,486 records). The initial sequential three-run comparison had variable build times (348 ms baseline and 392 ms candidate medians). A second comparison warmed both binaries and measured six paired passes, alternating which binary ran first. The table gives medians from this paired comparison. [Per-query results and build samples](../generated/fts-exact-codepoint-unigrams.json)

| Measurement | Baseline | Task 1 |
| --- | ---: | ---: |
| Sum of seven collection build times | 361.71 ms | 359.88 ms |
| Complete 150-query pass | 1,926.55 ms | 1,714.81 ms |
| Saved cache size | 63,272,119 bytes | 65,070,435 bytes (+2.84%) |
| Q007, sensitive `a` | 148,486 file scans, 114.74 ms | 0 scans, 0.094 ms |
| Q006, sensitive `ü` | 66,198 file scans, 57.06 ms | 0 scans, 0.128 ms |
| Q026, sensitive `Der` | 80,994 file scans, 58.14 ms | 52,067 scans, 38.87 ms |
| Q021, sensitive `WIEN` | 893 file scans, 1.11 ms | 513 scans, 0.84 ms |

All 150 totals agreed with the base revision in every measured pass and with the BTree run. All page sizes matched. The reopened cache produced the same 150 totals, checked using a temporary benchmark output field exposing the existing per-query totals vector. The prototype expectation file matched 148 queries. The two existing differences were Q020 (165) and Q027 (2,114). The user limited the work to Task 1 and reserved the merge decision.
