# Task: Per-Segment Forward Field Columns (DocValues) & O(1) Field Lookup API

- **Task ID:** `forward-field-columns`
- **Target Integration Branch:** `integration/forward-field-columns`
- **Target Integration Worktree:** `../obj-integration-forward-field-columns`
- **Status:** Detailed implementation blueprint — pending explicit user authorization
- **Primary Crate:** `obj-core` (no changes required to `obj-loader-json` or `obj-cli`)
- **Format Change:** Bumps `SEG_FORMAT_VERSION` (`7 -> 8`) and `MANIFEST_FORMAT_VERSION` (`10 -> 11`) so existing v7/v10 persisted caches cleanly report `OpenError::IncompatibleVersion` and rebuild.

> **Instructions for the implementation agent:**
> - Follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.
> - Work only in `../obj-integration-forward-field-columns` on branch `integration/forward-field-columns`. Never commit or push to `main`. Never write to `docs/human/`.
> - Follow every step below **in exact order**. Do not invent alternative encodings or APIs, do not use `unsafe`, do not skip assertions, and place all tests in dedicated `.test.rs` files.
> - Keep every function `<= 70` lines and every line `<= 100` columns. Add doc comments to every new struct/enum and comments explaining invariants and gotchas.

---

## 1. Goal & Architecture Summary

Today `FlatFieldStore` supports fast inverted lookups (`value -> slots`) via a sorted dictionary and encoded postings, but going the reverse direction (`record -> indexed field value`) requires either scanning every dictionary key in the segment (`O(K)`) or reading and parsing the source file from disk.

Because `FlatFieldStore` **already** stores the deduplicated sorted dictionary (`key_ends` + `key_data`) per segment (`<= 4,096` records by default, capped at `SEGMENT_RECORDS_MAX = 65_536`), we do **not** duplicate key payloads. Instead, we append one compact **5th section (`forward`)** to `FlatFieldStore::bytes` mapping each record `slot ∈ 0..record_count` to its dictionary key index(es):

```
FlatFieldStore::bytes:
  [0 .. key_data_start)                key_ends:     [u32; count]
  [key_data_start .. posting_ends_start) key_data:   encoded ScalarKeys
  [posting_ends_start .. posting_data_start) posting_ends: [u32; count]
  [posting_data_start .. forward_start) posting_data: encoded Slots
  [forward_start .. bytes.len())        forward:     FWD_SINGLE_BITPACKED or FWD_MULTI_CSR
```

Key properties:
- **Zero-copy `mmap`:** Slices out of the existing per-field `FlatBytes` mapping in `seg_<id>.idx` with zero extra files, zero extra `Mmap`s, and zero page faults until a forward lookup touches that column.
- **O(1) lookups:** Single-valued fields resolve in 2 array reads (`~10 ns`), with zero heap allocations for missing/null/bool/date/time/datetime/ip values.
- **Compact size:** Power-of-2 bit widths (`1, 2, 4, 8, 16, 32` bits/row) for single-valued fields (0.5–8 KiB per 4,096-row segment), and a compact CSR (`offsets + u8/u16/u32 key_ids`) for multivalued / terminal-array fields.
- **All producers covered automatically:** `FlatFieldBuilder::finish`, `FlatFieldStore::from_memory_map`, and `repack_flat_field` all flow through `FlatFieldBuilder::pack_sections`.

---

## 2. Exact Wire & In-Memory Binary Format

### 2.1 Forward Section inside `FlatFieldStore::bytes`

When `count == 0` (empty `FlatFieldStore`): `bytes` is empty and `forward_start == 0`.

When `count > 0`, `forward = &bytes[forward_start..]` uses one of two encodings determined by `fwd[0]`:

#### Encoding 0: `FWD_SINGLE_BITPACKED = 0u8` (used when every `doc_slot` has `<= 1` distinct key)
| Offset | Size | Field | Invariant |
| --- | --- | --- | --- |
| `0` | 1 | `kind` | `0u8` (`FWD_SINGLE_BITPACKED`) |
| `1` | 1 | `bits_per_entry` | One of `1, 2, 4, 8, 16, 32` |
| `2` | 4 | `record_count` | Little-endian `u32`, must equal segment `record_count` (`> 0`) |
| `6` | `payload_len` | `packed` | `payload_len == (record_count as usize * bits as usize).div_ceil(8)` |

Symbol encoding for each `slot ∈ 0..record_count`:
- `0` = field missing on this record.
- `1..=key_count` = `key_idx + 1` (indexes `FlatFieldStore::key_slice((symbol - 1) as usize)`).
- `bits_per_entry` is the smallest power of 2 in `{1, 2, 4, 8, 16, 32}` such that `key_count < (1u64 << bits_per_entry)` (or `32` if `key_count >= 65_536`, with `key_count < u32::MAX`).
- Bit/byte packing (little-endian):
  - `bits == 1`: bit `(slot & 7)` of `packed[slot >> 3]`
  - `bits == 2`: bits `((slot & 3) * 2) .. +2` of `packed[slot >> 2]`
  - `bits == 4`: bits `((slot & 1) * 4) .. +4` of `packed[slot >> 1]`
  - `bits == 8`: `packed[slot] as u32`
  - `bits == 16`: `u16::from_le_bytes(packed[slot * 2 .. slot * 2 + 2]) as u32`
  - `bits == 32`: `u32::from_le_bytes(packed[slot * 4 .. slot * 4 + 4])`

#### Encoding 1: `FWD_MULTI_CSR = 1u8` (used when any `doc_slot` has `>= 2` distinct keys, including terminal arrays with `NonEmptyArray` + scalar elements)
| Offset | Size | Field | Invariant |
| --- | --- | --- | --- |
| `0` | 1 | `kind` | `1u8` (`FWD_MULTI_CSR`) |
| `1` | 1 | `val_width` | `1` (`key_count <= 256`), `2` (`key_count <= 65_536`), or `4` |
| `2` | 4 | `record_count` | Little-endian `u32`, must equal segment `record_count` (`> 0`) |
| `6` | 4 | `total_values` | Little-endian `u32` |
| `10` | `(record_count + 1) * 4` | `offsets` | Little-endian `u32`s; `offsets[0] == 0`, `offsets[record_count] == total_values`, non-decreasing |
| `10 + (record_count + 1) * 4` | `total_values * val_width` | `values` | Little-endian `u8`/`u16`/`u32` key indices (`0..key_count`), strictly ascending per slot |

### 2.2 Folding Direct & Element Planes

`FieldSegment` stores direct values at `slot ∈ 0..record_count` and terminal-array scalar/object elements at `ELEMENT_BASE + slot` (`ELEMENT_BASE = SEGMENT_RECORDS_MAX = 65_536`).
When building the forward column:
- Map every posting slot via:
  ```rust
  fn forward_doc_slot(raw_slot: u32) -> usize {
      let base = super::field::ELEMENT_BASE;
      if raw_slot >= base {
          (raw_slot - base) as usize
      } else {
          raw_slot as usize
      }
  }
  ```
- Deduplicate `(doc_slot, key_idx)` in `O(1)` using `last_seen_key: Vec<u32>` (initialized to `u32::MAX`) while iterating `key_idx` in ascending order `0..key_count`. This handles records that emit the same key in both direct and element planes (e.g., mixed implicit array + terminal array) and guarantees every slot's `FWD_MULTI_CSR` entries are strictly ascending and unique.

### 2.3 Segment File Format Changes (`crates/core/src/ingestion/files/persist.rs`)

- Bump `SEG_FORMAT_VERSION` from `7` to `8` (update compile-time `assert!(SEG_FORMAT_VERSION == 8)`).
- Bump `MANIFEST_FORMAT_VERSION` from `10` to `11` (update compile-time `assert!(MANIFEST_FORMAT_VERSION == 11)`).
  - **Why both:** `manifest.bin` version mismatch returns `OpenError::IncompatibleVersion` (clean rebuild trigger), whereas a segment-only version mismatch would fail later as `OpenError::CorruptCache`.
- Add `forward_rel: u32` to `FieldDirEntry` right after `posting_data_rel: u32`:
  - `serialize_segment`: update `field_dir_bytes` from `fields.len() * (2 + 4 * 4 + 8 * 2)` to `fields.len() * (2 + 5 * 4 + 8 * 2)` (adds 4 bytes per field directory entry).
  - Write `push_u32(&mut body, forward_rel as u32)` right after `push_u32(&mut body, posting_data_rel as u32)`.
  - `read_segment_directories`: read `forward_rel: cursor.read_u32()?` right after `posting_data_rel`.
  - `build_mapped_indexes`: pass `entry.forward_rel as usize` and `record_count` into `FlatFieldStore::from_bytes(...)`.
  - When `verify_keys` (`CacheOptions::verify_segment_checksums`) is true, `store.validate_typed_keys(&targets)?` also calls `store.validate_forward()?` so lazy `mmap` opens do not fault forward pages unless verification is requested.

---

## 3. Explicit Step-by-Step Implementation Plan

### Step 1: Add `IndexedFieldValue` and `scalar_key_to_value`

**File:** `crates/core/src/model/mod.rs` (or `crates/core/src/model/literal.rs`) and re-export in `crates/core/src/lib.rs`

1. Define `IndexedFieldValue` in `crates/core/src/model/literal.rs` and re-export it from `crates/core/src/model/mod.rs` and `crates/core/src/lib.rs`:
   ```rust
   /// Result of an `O(1)` forward lookup of an indexed field for one record.
   #[derive(Clone, Debug, Eq, PartialEq)]
   pub enum IndexedFieldValue {
       /// The field is absent on this record.
       Missing,
       /// Exact single scalar value (or exact empty container `[]` / `{}`).
       Scalar(Value),
       /// Distinct indexed scalar values for a multivalued or terminal-array field,
       /// in sorted dictionary key order.
       Multiple(Vec<Value>),
       /// The field holds a non-empty container whose contents are not stored in this scalar index.
       Container,
   }

   impl IndexedFieldValue {
       /// Borrow the value when this lookup resolved to a single scalar (or empty container).
       pub fn as_scalar(&self) -> Option<&Value> {
           match self {
               Self::Scalar(value) => Some(value),
               _ => None,
           }
       }

       /// True when the indexed field was absent on this record.
       pub fn is_missing(&self) -> bool {
           matches!(self, Self::Missing)
       }
   }
   ```

2. Add a crate-internal helper `pub(crate) fn classify_indexed_keys(keys: &[ScalarKey], targets: &crate::storage::relations::RelationTargets) -> IndexedFieldValue` (in `crates/core/src/storage/field.rs` so it can be shared by both `FlatFieldStore` and `BTree` fallback):
   ```rust
   /// Convert one record's deduplicated sorted `ScalarKey`s into an [`IndexedFieldValue`].
   pub(crate) fn classify_indexed_keys(
       keys: &[ScalarKey],
       targets: &super::relations::RelationTargets,
   ) -> crate::IndexedFieldValue {
       use crate::IndexedFieldValue;
       if keys.is_empty() {
           return IndexedFieldValue::Missing;
       }
       if keys.iter().any(|k| matches!(k, ScalarKey::NonEmptyObject)) {
           return IndexedFieldValue::Container;
       }
       if keys.iter().any(|k| matches!(k, ScalarKey::NonEmptyArray)) {
           let values: Vec<_> = keys
               .iter()
               .filter(|k| !matches!(k, ScalarKey::NonEmptyArray))
               .map(|k| scalar_key_to_value(k, targets))
               .collect();
           return if values.is_empty() {
               IndexedFieldValue::Container
           } else {
               IndexedFieldValue::Multiple(values)
           };
       }
       if keys.len() == 1 {
           return IndexedFieldValue::Scalar(scalar_key_to_value(&keys[0], targets));
       }
       IndexedFieldValue::Multiple(
           keys.iter()
               .map(|k| scalar_key_to_value(k, targets))
               .collect(),
       )
   }

   pub(crate) fn scalar_key_to_value(
       key: &ScalarKey,
       targets: &super::relations::RelationTargets,
   ) -> crate::Value {
       use crate::Value;
       match key {
           ScalarKey::Null => Value::Null,
           ScalarKey::Bool(v) => Value::Bool(*v),
           ScalarKey::Number(n) => Value::Number(n.to_decimal_string().into()),
           ScalarKey::String(s) => Value::String(s.clone().into()),
           ScalarKey::EmptyArray => Value::Array(Vec::new()),
           ScalarKey::EmptyObject => Value::Object(std::collections::BTreeMap::new()),
           ScalarKey::Date(v) => Value::Date(*v),
           ScalarKey::Time(v) => Value::Time(*v),
           ScalarKey::Datetime(v) => Value::Datetime(*v),
           ScalarKey::Ip(v) => Value::Ip(*v),
           ScalarKey::Id(s) => Value::Id(s.clone().into()),
           ScalarKey::Relation { target, id } => Value::Relation {
               collection: targets.name(*target).to_owned().into(),
               id: id.clone().into(),
           },
           ScalarKey::NonEmptyArray | ScalarKey::NonEmptyObject => {
               unreachable!("non-empty containers must be handled before scalar conversion")
           }
       }
   }
   ```
   **Exact semantics check:**
   - Missing → `Missing`
   - `null`, `bool`, `number`, `string`, `date`, `time`, `datetime`, `ip`, `id`, `relation`, `[]`, `{}` → `Scalar(Value)`
   - `{"a": 1}` → `Container`
   - `["ger"]` (terminal array, 1 element) → `NonEmptyArray` + `String("ger")` → `Multiple(vec![String("ger")])`
   - `["ger", "lat"]` → `Multiple(vec![String("ger"), String("lat")])`
   - `[1, {"a": 2}]` → contains `NonEmptyObject` → `Container` (never silently drops the object element!)
   - `[[]]` (nested empty array, no scalar elements) → only `NonEmptyArray` → `Container`
   - Multivalued implicit array `contributors.type` with 2 distinct values → `Multiple(...)`

---

### Step 2: Add Forward Column Encoding, Validation, and O(1) Lookup to `FlatFieldStore`

**File:** `crates/core/src/storage/flat.rs`

1. Add constants near the top of `flat.rs`:
   ```rust
   const FWD_SINGLE_BITPACKED: u8 = 0;
   const FWD_MULTI_CSR: u8 = 1;
   const FWD_SINGLE_HEADER_BYTES: usize = 6;
   const FWD_MULTI_HEADER_BYTES: usize = 10;
   ```
   Add compile-time assertions in the existing `const _: () = { ... };` block verifying `FWD_SINGLE_HEADER_BYTES == 6` and `FWD_MULTI_HEADER_BYTES == 10`.

2. Add `forward_start: usize` to `FlatFieldStore`:
   ```rust
   pub(crate) struct FlatFieldStore {
       bytes: FlatBytes,
       count: u32,
       key_ends_start: usize,
       key_data_start: usize,
       posting_ends_start: usize,
       posting_data_start: usize,
       forward_start: usize,
   }
   ```
   Update `FlatFieldStore::empty()` to set `forward_start: 0`.

3. Update `FlatFieldStore::layout(&self)` (gated `#[cfg(feature = "file-ingestion")]`) to return a 5-tuple `(u32, usize, usize, usize, usize)`:
   `(self.count, self.key_data_start, self.posting_ends_start, self.posting_data_start, self.forward_start)`.
   Assert `self.posting_data_start <= self.forward_start` and `self.forward_start <= self.bytes.len()`.

4. Add forward section builder helpers (keep every function `<= 65` lines!):
   ```rust
   fn forward_doc_slot(raw_slot: u32) -> usize {
       let base = super::field::ELEMENT_BASE;
       if raw_slot >= base {
           (raw_slot - base) as usize
       } else {
           raw_slot as usize
       }
   }

   fn posting_slice_in<'a>(posting_ends: &[u32], posting_data: &'a [u8], index: usize) -> &'a [u8] {
       assert!(index < posting_ends.len());
       let start = if index == 0 {
           0
       } else {
           posting_ends[index - 1] as usize
       };
       let end = posting_ends[index] as usize;
       assert!(start < end && end <= posting_data.len());
       &posting_data[start..end]
   }

   fn single_forward_bits(key_count: u32) -> u8 {
       assert!(key_count > 0);
       if key_count < (1 << 1) {
           1
       } else if key_count < (1 << 2) {
           2
       } else if key_count < (1 << 4) {
           4
       } else if key_count < (1 << 8) {
           8
       } else if key_count < (1 << 16) {
           16
       } else {
           32
       }
   }

   fn multi_forward_width(key_count: u32) -> u8 {
       assert!(key_count > 0);
       if key_count <= (1 << 8) {
           1
       } else if key_count <= (1 << 16) {
           2
       } else {
           4
       }
   }

   fn write_packed(packed: &mut [u8], slot: usize, bits: u8, symbol: u32) {
       match bits {
           1 => {
               assert!(symbol <= 1);
               let shift = slot & 7;
               packed[slot >> 3] = (packed[slot >> 3] & !(1u8 << shift)) | ((symbol as u8) << shift);
           }
           2 => {
               assert!(symbol <= 3);
               let shift = (slot & 3) * 2;
               packed[slot >> 2] =
                   (packed[slot >> 2] & !(0b11u8 << shift)) | ((symbol as u8) << shift);
           }
           4 => {
               assert!(symbol <= 15);
               let shift = (slot & 1) * 4;
               packed[slot >> 1] =
                   (packed[slot >> 1] & !(0x0Fu8 << shift)) | ((symbol as u8) << shift);
           }
           8 => {
               assert!(symbol <= u8::MAX as u32);
               packed[slot] = symbol as u8;
           }
           16 => {
               assert!(symbol <= u16::MAX as u32);
               let off = slot * 2;
               packed[off..off + 2].copy_from_slice(&(symbol as u16).to_le_bytes());
           }
           32 => {
               let off = slot * 4;
               packed[off..off + 4].copy_from_slice(&symbol.to_le_bytes());
           }
           _ => unreachable!("invalid forward bit width"),
       }
   }

   fn read_packed(packed: &[u8], slot: usize, bits: u8) -> u32 {
       match bits {
           1 => u32::from((packed[slot >> 3] >> (slot & 7)) & 1),
           2 => u32::from((packed[slot >> 2] >> ((slot & 3) * 2)) & 0b11),
           4 => u32::from((packed[slot >> 1] >> ((slot & 1) * 4)) & 0x0F),
           8 => u32::from(packed[slot]),
           16 => {
               let off = slot * 2;
               u32::from(u16::from_le_bytes(packed[off..off + 2].try_into().unwrap()))
           }
           32 => {
               let off = slot * 4;
               u32::from_le_bytes(packed[off..off + 4].try_into().unwrap())
           }
           _ => unreachable!("invalid forward bit width"),
       }
   }

   fn write_csr_value(values: &mut [u8], pos: usize, width: u8, key_idx: u32) {
       match width {
           1 => values[pos] = u8::try_from(key_idx).expect("u8 key index"),
           2 => {
               let off = pos * 2;
               let v = u16::try_from(key_idx).expect("u16 key index");
               values[off..off + 2].copy_from_slice(&v.to_le_bytes());
           }
           4 => {
               let off = pos * 4;
               values[off..off + 4].copy_from_slice(&key_idx.to_le_bytes());
           }
           _ => unreachable!("invalid CSR value width"),
       }
   }

   fn read_csr_value(values: &[u8], pos: usize, width: u8) -> u32 {
       match width {
           1 => u32::from(values[pos]),
           2 => {
               let off = pos * 2;
               u32::from(u16::from_le_bytes(values[off..off + 2].try_into().unwrap()))
           }
           4 => {
               let off = pos * 4;
               u32::from_le_bytes(values[off..off + 4].try_into().unwrap())
           }
           _ => unreachable!("invalid CSR value width"),
       }
   }
   ```

5. Add `build_forward_section`, `encode_single_forward`, and `encode_multi_forward` (each `<= 55` lines):
   ```rust
   fn build_forward_section(
       posting_ends: &[u32],
       posting_data: &[u8],
       record_count: u32,
   ) -> Vec<u8> {
       assert!(!posting_ends.is_empty());
       assert!(record_count > 0);
       let key_count = u32::try_from(posting_ends.len()).expect("key count exceeds u32");
       let n = record_count as usize;
       let mut counts = vec![0u32; n];
       let mut last_seen = vec![u32::MAX; n];
       for key_idx in 0..key_count {
           let posting = posting_slice_in(posting_ends, posting_data, key_idx as usize);
           visit_posting_slots(posting, |raw_slot| {
               let doc = forward_doc_slot(raw_slot);
               assert!(doc < n);
               if last_seen[doc] != key_idx {
                   last_seen[doc] = key_idx;
                   counts[doc] += 1;
               }
           });
       }
       let max_per_slot = counts.iter().copied().max().unwrap_or(0);
       assert!(max_per_slot > 0);
       if max_per_slot == 1 {
           encode_single_forward(posting_ends, posting_data, record_count, key_count)
       } else {
           encode_multi_forward(posting_ends, posting_data, &counts, record_count, key_count)
       }
   }

   fn encode_single_forward(
       posting_ends: &[u32],
       posting_data: &[u8],
       record_count: u32,
       key_count: u32,
   ) -> Vec<u8> {
       assert!(record_count > 0);
       assert!(key_count > 0);
       let bits = single_forward_bits(key_count);
       let payload_len = (record_count as usize)
           .checked_mul(bits as usize)
           .expect("forward bit length overflow")
           .div_ceil(8);
       let mut out = vec![0u8; FWD_SINGLE_HEADER_BYTES + payload_len];
       out[0] = FWD_SINGLE_BITPACKED;
       out[1] = bits;
       out[2..6].copy_from_slice(&record_count.to_le_bytes());
       let packed = &mut out[FWD_SINGLE_HEADER_BYTES..];
       for key_idx in 0..key_count {
           let symbol = key_idx.checked_add(1).expect("forward symbol overflow");
           let posting = posting_slice_in(posting_ends, posting_data, key_idx as usize);
           visit_posting_slots(posting, |raw_slot| {
               let doc = forward_doc_slot(raw_slot);
               assert!(doc < record_count as usize);
               write_packed(packed, doc, bits, symbol);
           });
       }
       assert_eq!(out.len(), FWD_SINGLE_HEADER_BYTES + payload_len);
       out
   }

   fn encode_multi_forward(
       posting_ends: &[u32],
       posting_data: &[u8],
       counts: &[u32],
       record_count: u32,
       key_count: u32,
   ) -> Vec<u8> {
       let n = record_count as usize;
       assert_eq!(counts.len(), n);
       let mut offsets = Vec::with_capacity(n + 1);
       let mut total = 0u32;
       offsets.push(0);
       for &c in counts {
           total = total.checked_add(c).expect("forward CSR values exceed u32");
           offsets.push(total);
       }
       let width = multi_forward_width(key_count);
       let offsets_bytes = (n + 1) * size_of::<u32>();
       let values_bytes = (total as usize)
           .checked_mul(width as usize)
           .expect("forward CSR byte length overflow");
       let mut out = vec![0u8; FWD_MULTI_HEADER_BYTES + offsets_bytes + values_bytes];
       out[0] = FWD_MULTI_CSR;
       out[1] = width;
       out[2..6].copy_from_slice(&record_count.to_le_bytes());
       out[6..10].copy_from_slice(&total.to_le_bytes());
       for (i, &off) in offsets.iter().enumerate() {
           let pos = FWD_MULTI_HEADER_BYTES + i * 4;
           out[pos..pos + 4].copy_from_slice(&off.to_le_bytes());
       }
       let values = &mut out[FWD_MULTI_HEADER_BYTES + offsets_bytes..];
       let mut cursor = offsets[..n].to_vec();
       let mut last_seen = vec![u32::MAX; n];
       for key_idx in 0..key_count {
           let posting = posting_slice_in(posting_ends, posting_data, key_idx as usize);
           visit_posting_slots(posting, |raw_slot| {
               let doc = forward_doc_slot(raw_slot);
               if last_seen[doc] == key_idx {
                   return;
               }
               last_seen[doc] = key_idx;
               let pos = cursor[doc] as usize;
               cursor[doc] += 1;
               write_csr_value(values, pos, width, key_idx);
           });
       }
       for s in 0..n {
           assert_eq!(cursor[s], offsets[s + 1]);
       }
       out
   }
   ```

6. Update `FlatFieldBuilder::pack_sections` to take `record_count: u32`:
   - Build `let forward = build_forward_section(posting_ends, posting_data, record_count);`
   - `let forward_start = posting_data_start + posting_data.len();`
   - `let total_bytes = forward_start + forward.len();`
   - Append `buf.extend_from_slice(&forward);`
   - Construct `FlatFieldStore { ..., forward_start }`.

7. Update `FlatFieldBuilder::finish(&mut self, record_count: u32) -> FlatFieldStore` and `FlatFieldStore::from_memory_map(map, record_count: u32) -> Self` to pass `record_count` into `pack_sections`.

8. Update `FlatFieldStore::from_bytes` (gated `#[cfg(feature = "file-ingestion")]`) to take `forward_start: usize` and `record_count: u32`:
   - Empty case (`count == 0`): also verify `forward_start == 0`.
   - Non-empty case:
     - Verify `posting_data_start < forward_start` and `forward_start < slice.len()`.
     - Verify `last_posting_end == forward_start - posting_data_start` (NOT `slice.len() - posting_data_start`!).
     - Call `validate_forward_header(&slice[forward_start..], record_count, count)?`:
       - Checks `FWD_SINGLE_BITPACKED`: `fwd.len() >= 6`, `bits` in `{1, 2, 4, 8, 16, 32}`, `u32_at(fwd, 2) == record_count as usize`, `record_count > 0`, `(count as u64) < (1u64 << bits)` (or `bits == 32 && count < u32::MAX`), exact `fwd.len() == 6 + (record_count as usize * bits as usize).div_ceil(8)`.
       - Checks `FWD_MULTI_CSR`: `fwd.len() >= 10`, `width` in `{1, 2, 4}`, `u32_at(fwd, 2) == record_count as usize`, `record_count > 0`, `total = u32_at(fwd, 6)`, `width == 4 || (count as u64) <= (1u64 << (width * 8))`, exact `fwd.len() == 10 + (record_count as usize + 1) * 4 + total * width as usize`, `u32_at(fwd, 10) == 0`, `u32_at(fwd, 10 + record_count as usize * 4) == total`.
       - Rejects any other `fwd[0]` with `Err(Error::Storage(...))`.

9. Add `validate_forward(&self) -> Result<(), Error>` (gated `#[cfg(feature = "file-ingestion")]`) and call it at the end of `FlatFieldStore::validate_typed_keys`:
   - When `self.count == 0`: return `Ok(())`.
   - When `FWD_SINGLE_BITPACKED`: scan `slot in 0..record_count`, check `read_packed(...) <= self.count`.
   - When `FWD_MULTI_CSR`: check `offsets` are non-decreasing (`prev <= curr && curr <= total`) and every `read_csr_value(...) < self.count`.

10. Add `O(1)` lookup methods on `FlatFieldStore`:
    ```rust
    /// Read the single or multiple indexed dictionary keys for `slot` in `O(1)` time.
    pub(crate) fn forward_value(
        &self,
        slot: u32,
        targets: &super::relations::RelationTargets,
    ) -> crate::IndexedFieldValue {
        if self.count == 0 {
            return crate::IndexedFieldValue::Missing;
        }
        let fwd = &self.bytes.as_slice()[self.forward_start..];
        match fwd[0] {
            FWD_SINGLE_BITPACKED => {
                let bits = fwd[1];
                let record_count = Self::u32_at(fwd, 2);
                assert!((slot as usize) < record_count);
                let sym = read_packed(&fwd[FWD_SINGLE_HEADER_BYTES..], slot as usize, bits);
                if sym == 0 {
                    return crate::IndexedFieldValue::Missing;
                }
                let key = decode_key(self.key_slice((sym - 1) as usize));
                if matches!(key, ScalarKey::NonEmptyArray | ScalarKey::NonEmptyObject) {
                    crate::IndexedFieldValue::Container
                } else {
                    crate::IndexedFieldValue::Scalar(super::field::scalar_key_to_value(&key, targets))
                }
            }
            FWD_MULTI_CSR => {
                let width = fwd[1];
                let record_count = Self::u32_at(fwd, 2);
                let total = Self::u32_at(fwd, 6);
                assert!((slot as usize) < record_count);
                let off_base = FWD_MULTI_HEADER_BYTES;
                let start = Self::u32_at(fwd, off_base + slot as usize * 4);
                let end = Self::u32_at(fwd, off_base + (slot as usize + 1) * 4);
                assert!(start <= end && end <= total);
                if start == end {
                    return crate::IndexedFieldValue::Missing;
                }
                let val_base = off_base + (record_count + 1) * 4;
                let values = &fwd[val_base..];
                let mut keys = Vec::with_capacity(end - start);
                for pos in start..end {
                    let key_idx = read_csr_value(values, pos, width);
                    assert!(key_idx < self.count);
                    keys.push(decode_key(self.key_slice(key_idx as usize)));
                }
                super::field::classify_indexed_keys(&keys, targets)
            }
            _ => unreachable!("validated forward column encoding"),
        }
    }

    /// Append all decoded `ScalarKey`s indexed for `slot` (in ascending key order) into `out`.
    pub(crate) fn forward_keys(&self, slot: u32, out: &mut Vec<ScalarKey>) {
        if self.count == 0 {
            return;
        }
        let fwd = &self.bytes.as_slice()[self.forward_start..];
        match fwd[0] {
            FWD_SINGLE_BITPACKED => {
                let bits = fwd[1];
                let record_count = Self::u32_at(fwd, 2);
                assert!((slot as usize) < record_count);
                let sym = read_packed(&fwd[FWD_SINGLE_HEADER_BYTES..], slot as usize, bits);
                if sym > 0 {
                    out.push(decode_key(self.key_slice((sym - 1) as usize)));
                }
            }
            FWD_MULTI_CSR => {
                let width = fwd[1];
                let record_count = Self::u32_at(fwd, 2);
                let total = Self::u32_at(fwd, 6);
                assert!((slot as usize) < record_count);
                let off_base = FWD_MULTI_HEADER_BYTES;
                let start = Self::u32_at(fwd, off_base + slot as usize * 4);
                let end = Self::u32_at(fwd, off_base + (slot as usize + 1) * 4);
                assert!(start <= end && end <= total);
                let values = &fwd[off_base + (record_count + 1) * 4..];
                for pos in start..end {
                    let key_idx = read_csr_value(values, pos, width);
                    assert!(key_idx < self.count);
                    out.push(decode_key(self.key_slice(key_idx as usize)));
                }
            }
            _ => unreachable!("validated forward column encoding"),
        }
    }
    ```

---

### Step 3: Wire `record_count` into All `FlatFieldStore` Producers & Persistence

1. **`crates/core/src/storage/build.rs` (line 238):**
   - Change `field.seal_flat(builder.finish());` to `field.seal_flat(builder.finish(count));`.
2. **`crates/core/src/storage/mod.rs` (line 392):**
   - Change `pub(crate) fn as_flat_store(&self, record_count: u32) -> Cow<'_, flat::FlatFieldStore>` and pass `record_count` to `FlatFieldStore::from_memory_map(&inner.0, record_count)`.
3. **`crates/core/src/storage/repack.rs` (lines 449 & 540):**
   - Line 449: `FlatFieldBuilder::pack_sections(&key_ends, &key_data, &posting_ends, &posting_data, count)`.
   - Line 540: `FieldBackend::Flat => Store::Flat(FlatFieldStore::from_memory_map(&map, count))`.
4. **`crates/core/src/ingestion/files/persist.rs`:**
   - Bump `SEG_FORMAT_VERSION` from `7` to `8` (and update `const _: ()` assertion).
   - Bump `MANIFEST_FORMAT_VERSION` from `10` to `11` (and update `const _: ()` assertion).
   - Line 246: `.map(|f| f.store_ref().as_flat_store(record_count))`.
   - Line 254: `field_dir_bytes = fields.len() * (2 + 5 * 4 + 8 * 2) + presence.iter().map(Vec::len).sum::<usize>();`.
   - Line 259: destructure 5-tuple `(key_count, key_data_rel, posting_ends_rel, posting_data_rel, forward_rel) = store.layout();` and write `push_u32(&mut body, forward_rel as u32);`.
   - Add `forward_rel: u32` to `FieldDirEntry`, read it in `read_segment_directories`, and pass `entry.forward_rel as usize, record_count` to `FlatFieldStore::from_bytes(...)` in `build_mapped_indexes`.
5. **Update existing test call sites of `FlatFieldBuilder::finish()`:**
   - `crates/core/src/storage/storage.test.rs:72`: compute `let count = pairs.iter().map(|(_, s)| *s + 1).max().unwrap_or(0);` and call `builder.finish(count)`.
   - `crates/core/src/storage/flat.test.rs`: pass appropriate `record_count` to the 5 `finish(...)` calls (`0`, `6`, `128`, `51`, etc.).

---

### Step 4: Expose Forward Lookup on `FieldSegment`, `FieldIndex`, `FileCollection`, and `Collection`

1. **`crates/core/src/storage/field.rs`:**
   - Add `FieldSegment::forward_value(&self, slot: u32) -> Result<crate::IndexedFieldValue, Error>`:
     ```rust
     /// Resolve all indexed values for `slot` in this segment (`O(1)` on `Flat`, scan fallback on `BTree`).
     pub(crate) fn forward_value(&self, slot: u32) -> Result<crate::IndexedFieldValue, Error> {
         assert!(slot < self.count);
         if let Store::Flat(store) = self.store.as_ref() {
             return Ok(store.forward_value(slot, &self.relation_targets));
         }
         // Legacy BTree/Counting test backend fallback: scan dictionary keys for `slot`.
         let element_slot = ELEMENT_BASE + slot;
         let mut keys = Vec::new();
         for entry in self.store.range((Unbounded, Unbounded))? {
             let entry = entry?;
             if entry.slots.contains(slot)
                 || (self.has_terminal_array && entry.slots.contains(element_slot))
             {
                 keys.push(entry.key.into_owned());
             }
         }
         Ok(classify_indexed_keys(&keys, &self.relation_targets))
     }
     ```
   - Add `FieldIndex::forward_value(&self, segment: usize, slot: u32) -> Result<Option<crate::IndexedFieldValue>, Error>`:
     ```rust
     /// Read the indexed field value(s) for `(segment, slot)`, or `Ok(None)` if `segment` is uncovered.
     pub(crate) fn forward_value(
         &self,
         segment: usize,
         slot: u32,
     ) -> Result<Option<crate::IndexedFieldValue>, Error> {
         let Some(seg) = self.stores.get(segment) else {
             return Ok(None);
         };
         Ok(Some(seg.forward_value(slot)?))
     }
     ```

2. **`crates/core/src/query/files.rs` (and re-export `FieldColumn` from `crates/core/src/query/mod.rs` and `crates/core/src/lib.rs` under `#[cfg(feature = "file-ingestion")]`):**
   - Define `FieldColumn<'a>`:
     ```rust
     /// Pre-resolved handle to one indexed field column for repeated `O(1)` forward lookups.
     #[derive(Clone, Copy)]
     pub struct FieldColumn<'a> {
         field: &'a crate::storage::field::FieldIndex,
         catalog: &'a crate::FileCatalog,
     }

     impl<'a> FieldColumn<'a> {
         /// Read the indexed field value(s) for a live record handle in `O(1)` time without disk I/O.
         ///
         /// Returns `Err` when `handle` is out of bounds or tombstoned.
         pub fn get(&self, handle: RecordHandle) -> Result<crate::IndexedFieldValue, Error> {
             let _ = self.catalog.live_ordinal(handle)?;
             self.field
                 .forward_value(handle.segment, handle.slot)?
                 .ok_or_else(|| Error::Storage("field column does not cover segment".into()))
         }
     }
     ```
   - Add two public methods on `impl<L: FileLoader> FileCollection<L>`:
     ```rust
     /// Resolve an indexed field path once for repeated `O(1)` forward lookups across live handles.
     ///
     /// Returns `None` if `path` has no covering field index on this collection.
     pub fn field_column(&self, path: &crate::Path) -> Option<FieldColumn<'_>> {
         let index = self.indexes.iter().find(|idx| {
             idx.info.covered_segments as usize == self.segments.len()
                 && matches!(&idx.info.target, crate::IndexTarget::Field(p) if p == path)
         })?;
         let field = index.field_index()?;
         Some(FieldColumn {
             field,
             catalog: &self.catalog,
         })
     }

     /// Read an indexed field's value(s) for a live record directly from the segment forward column.
     ///
     /// Returns `Ok(None)` when `path` is not indexed on `handle.segment`.
     /// Returns `Err` when `handle` is out of bounds or tombstoned.
     pub fn indexed_field_value(
         &self,
         handle: RecordHandle,
         path: &crate::Path,
     ) -> Result<Option<crate::IndexedFieldValue>, Error> {
         let _ = self.catalog.live_ordinal(handle)?;
         let Some(index) = self
             .indexes
             .iter()
             .find(|idx| matches!(&idx.info.target, crate::IndexTarget::Field(p) if p == path))
         else {
             return Ok(None);
         };
         let Some(field) = index.field_index() else {
             return Ok(None);
         };
         field.forward_value(handle.segment, handle.slot)
     }
     ```

3. **`crates/core/src/collection.rs` (resident `Collection<'a, R>` — works with `--no-default-features`!):**
   - Add public method on `impl<'a, R> Collection<'a, R>`:
     ```rust
     /// Read an indexed field's value(s) for `ordinal` directly from the segment forward column.
     ///
     /// Returns `Ok(None)` when `path` is not covered by a field index on `ordinal`'s segment.
     /// Returns `Err(Error::InvalidRecordRange)` when `ordinal` is out of bounds.
     pub fn indexed_field_value(
         &self,
         ordinal: u64,
         path: &Path,
     ) -> Result<Option<crate::IndexedFieldValue>, Error> {
         if ordinal >= self.records.rows.len() as u64 {
             return Err(Error::InvalidRecordRange);
         }
         let Some(index) = self
             .indexes
             .iter()
             .find(|idx| matches!(&idx.info.target, IndexTarget::Field(p) if p == path))
         else {
             return Ok(None);
         };
         let Some(field) = index.field_index() else {
             return Ok(None);
         };
         let ord = ordinal as usize;
         let seg_idx = self.segments.partition_point(|s| s.ordinals().end <= ord);
         let seg = self.segments[seg_idx];
         let slot = u32::try_from(ord - seg.ordinals().start).expect("slot fits u32");
         field.forward_value(seg_idx, slot)
     }
     ```

---

## 4. Explicit Test Matrix (All in `.test.rs` Files)

1. **`crates/core/src/storage/flat.test.rs`:**
   - `forward_single_bitpacked_all_widths`:
     - Build `FlatFieldStore` with distinct key counts hitting every width boundary: `1` (1-bit), `2` & `3` (2-bit), `4` & `15` (4-bit), `16` & `255` (8-bit), `256` & `300` (16-bit), with sparse missing slots and every scalar type (`Null`, `Bool`, `Number`, `String`, `Date`, `Time`, `Datetime`, `Ip`, `Id`, `Relation`).
     - Assert `forward_value` and `forward_keys` return exact expected values for every present and missing slot.
   - `forward_multi_csr_and_element_plane_dedup`:
     - Test multivalued slots (`2..5` distinct keys per slot), terminal arrays (`NonEmptyArray` + scalar elements at `ELEMENT_BASE + slot`), mixed `[1, {"a": 2}]` (`Container`), `[[]]` (`Container`), `["only"]` (`Multiple(vec!["only"])`), `[]` (`Scalar(Array([]))`), `{}` (`Scalar(Object({}))`), `{"a": 1}` (`Container`), and duplicate key appearing on both direct `slot` and `ELEMENT_BASE + slot` (must deduplicate cleanly!).
     - Test `FWD_MULTI_CSR` at both `u8` (`<= 256` keys) and `u16` (`> 256` keys) widths.
   - `forward_from_bytes_rejects_corrupt_headers_and_entries`:
     - Verify `FlatFieldStore::from_bytes` rejects invalid encoding tag, wrong `record_count`, invalid `bits_per_entry` / `val_width`, truncated forward payload, non-zero `offsets[0]`, and mismatched `offsets[record_count]`.
     - Verify `validate_forward` rejects out-of-range symbol (`> count`), non-monotonic CSR offsets, and out-of-range CSR key index (`>= count`).

2. **`crates/core/src/query/query.test.rs`:**
   - `collection_indexed_field_value_parity_flat_and_btree`:
     - Build resident `Collection` with both `FieldBackend::Flat` and `FieldBackend::BTree`, multiple segments (`segment_records: Some(16)`), covering single scalars, missing fields, nulls, empty/non-empty arrays & objects, multivalued implicit arrays, and typed domain values (`Date`, `Time`, `Datetime`, `Ip`, `Id`, `Relation`).
     - Assert `Flat` and `BTree` return identical `IndexedFieldValue` for every ordinal and every indexed path, `Ok(None)` for unindexed paths, and `Err(Error::InvalidRecordRange)` for out-of-bounds ordinals.

3. **`crates/core/src/ingestion/files/persist.test.rs` & `files.test.rs`:**
   - `forward_field_column_round_trips_through_save_mmap_delta_and_compact`:
     - Build a multi-segment `FileCollection` with single-valued fields (low & high cardinality), multivalued/array fields, container fields, and typed `Id`/`Relation` fields (with different segment-local target intern orders across segments!).
     - Verify `indexed_field_value` and `field_column().get(handle)` across:
       1. Fresh `build()`
       2. `save()` + `open()` with `use_mmap: true` (assert `store.is_mapped()`) and `use_mmap: false`, both with `verify_segment_checksums: false` and `true`
       3. After `remove_file()` (tombstoned handle returns `Err`, live handles unaffected)
       4. After `apply_changes()` (updated/added file in new delta segment returns updated values)
       5. After `compact()` (repacked segments preserve exact forward values, including remapped relation targets!)
       6. Unindexed path returns `Ok(None)` from `indexed_field_value` and `None` from `field_column`.
   - `corrupt_forward_section_detected_with_checksum_verification`:
     - Flip a byte in the forward section of `seg_00000001.idx` and verify `open()` with `verify_segment_checksums: true` returns `Err(OpenError::CorruptCache(_))`.

---

## 5. Mandatory Validation & Benchmark Commands

Run all commands in `../obj-integration-forward-field-columns` with `--locked --offline`:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test -p obj-core --no-default-features --locked --offline
cargo test --workspace --doc --all-features --locked --offline
```

### Benchmarks (Base vs. Integration on the Same Host & Fixture)
1. **Musenalm build, cache size, `open()`, and 150-query pass** (`bench_musenalm_json --legacy-only`, `--save-cache`, `--open-cache`):
   - Record build time delta, on-disk cache size delta (bytes & %), `open()` time delta, RSS delta, and query pass parity (150/150).
2. **Amazon Reviews 1M build, cache size, `open()`, and queries** (`bench_amazon_reviews --save-cache`, `--open-cache`):
   - Record build time delta, cache size delta (expected ~+1.5–2 MiB out of ~390 MiB, `< 0.6%`), `open()` time delta, and query parity.
3. **Forward lookup throughput microcheck** (temporary driver on 1M Amazon Reviews + Musenalm `contents`, `mmap`-opened):
   - Measure `FieldColumn::get(handle)` throughput (1 client and 16 clients) on `rating`, `helpful_vote`, `contents.year`, `contents.entry`, and `contents.contributors.type`, verifying zero file opens and `O(1)` nanosecond-scale lookups.

---

## 6. Non-Goals (Out of Scope for This Task)

- Do **not** rewire `FieldExtractor`, `TargetValueCache`, compound sorts, relation `SORT BY`, scoped facets, or CLI/TUI columns in this task (those will be clean follow-up tasks built on top of `FieldColumn` / `FlatFieldStore::forward_value`).
- Do **not** add "stored-only / unindexed" columns (all indexed `FieldIndex`es get a forward column automatically).
- Do **not** modify `docs/human/` or add external dependencies.

## Implementation report

Completed 2026-12-02 on `integration/forward-field-columns`, base `2a144ab47c`.
Implementation commit `100d98b75f` includes the storage format, API and regression tests.
The integration worktree is `/home/simon/source/obj-integration-forward-field-columns`.
It remains available for merge. No subordinate branches were used.

Each sealed dictionary holds either packed scalar symbols or CSR memberships. Repacking rebuilds
the column after remapping relation targets. Manifest version 11 and segment version 8 carry the
new field directory. Lazy opens check headers. Verified opens check every forward entry.
File handles are checked against tombstones and bounds before lookup. Looking up one record
takes constant time to locate its values, plus time to decode the returned values. BTree-backed
fields scan their dictionary. Query execution still uses the existing routes at this revision.

The six validation commands in section 5 passed. Workspace all-target tests passed 451 tests.
Core without default features passed 184 unit tests and two doctests. Workspace doctests passed
six tests. Cases exercise the 32-bit symbol boundary, both posting planes, missing and nested
values, domain types, checked and unchecked mmap and owned opens, corruption, deltas, tombstones,
and relation remapping across compacted segments. Multi-segment tests use the repository's
minimum supported segment size of 64.

### Measurements

Release builds used rustc 1.100.0 on Linux, Intel Core i9-13900K, 32 logical CPUs.
Both binaries ran bench_musenalm_json with --legacy-only, --save-cache and --open-cache on
the checked-in seven-collection fixture. bench_amazon_reviews used --save-cache and
--open-cache with the same original 1M-file reviews directory for both binaries and FTS enabled.
The table reports per-metric medians of three paired build/save/open runs. RSS is GNU time's
peak for the entire indicated process. Run-to-run variation includes parallel ingestion.
All 150 Musenalm totals and page sizes matched the fixture. The six Amazon counts and
page sizes matched between revisions.

| Fixture | Metric | Base | Forward columns | Change |
|---|---|---:|---:|---:|
| Musenalm | Build (ms) | 310.70 | 313.60 | +2.90 (+0.93%) |
| Musenalm | Cache (bytes) | 60,043,933.00 | 63,683,263.00 | +3,639,330.00 (+6.06%) |
| Musenalm | Open (ms) | 76.09 | 91.98 | +15.88 (+20.87%) |
| Musenalm | Queries after open (ms) | 667.21 | 650.81 | -16.40 (-2.46%) |
| Musenalm | Build/save peak RSS (KiB) | 368,140.00 | 388,304.00 | +20,164.00 (+5.48%) |
| Musenalm | Open/query peak RSS (KiB) | 228,252.00 | 230,624.00 | +2,372.00 (+1.04%) |
| Amazon 1M | Build (ms) | 1,512.45 | 1,387.01 | -125.44 (-8.29%) |
| Amazon 1M | Cache (bytes) | 405,748,119.00 | 407,256,880.00 | +1,508,761.00 (+0.37%) |
| Amazon 1M | Open (ms) | 828.46 | 855.35 | +26.89 (+3.25%) |
| Amazon 1M | Queries after open (ms) | 36.69 | 34.67 | -2.02 (-5.51%) |
| Amazon 1M | Build/save peak RSS (KiB) | 1,218,944.00 | 1,227,312.00 | +8,368.00 (+0.69%) |
| Amazon 1M | Open/query peak RSS (KiB) | 698,188.00 | 699,988.00 | +1,800.00 (+0.26%) |

Eight alternating warm Musenalm reopens of the same cache per binary had medians of 75.57 ms at base and 80.54 ms with forward columns.

The separate warm-open check narrowed the observed Musenalm difference to 4.97 ms.
Opening the new format also reads the forward headers and CSR boundary offsets. The results
do not isolate how much time those reads account for. Musenalm used an identical revision
of its fixture in each worktree, so its persisted root path lengths differ.

The temporary release probe enumerated live handles from the mmap-opened caches, resolved each
field column once and read all handles once per client configuration. Figures are elapsed ns
per lookup across all clients (16 workers split the handle range). The timed loop includes
thread creation and destruction of the returned values. strace followed all threads and observed
zero open/openat/openat2 calls between the lookup-phase markers.

| Field | Handles | 1 client | 16 clients |
|---|---:|---:|---:|
| rating | 1,000,000 | 51.05 | 14.12 |
| helpful_vote | 1,000,000 | 45.14 | 4.58 |
| contents.year | 133,948 | 74.07 | 8.52 |
| contents.entry | 133,948 | 56.82 | 5.12 |
| contents.contributors.type | 133,948 | 32.93 | 4.70 |

[Benchmark samples](../generated/forward-field-columns.json)
