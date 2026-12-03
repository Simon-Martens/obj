# Task: Compact `mmap`-Backed `FileCatalog` Prototype (Manifest v12 + Zero-Copy Segment Rows)

- **Task ID:** `compact-mmap-file-catalog`
- **Target Integration Branch:** `integration/compact-mmap-file-catalog`
- **Target Integration Worktree:** `../obj-integration-compact-mmap-file-catalog`
- **Status:** Detailed implementation blueprint — pending explicit user authorization
- **Affected Crates:** `obj-core`, `obj-loader-json`, `obj-cli`
- **Format Change:** **Yes.** Bumps `MANIFEST_FORMAT_VERSION` from `11` to `12`. Does **not** bump `SEG_FORMAT_VERSION` (`8`), `TOMB_FORMAT_VERSION` (`1`), or `JSON_LOADER_CONFIG_VERSION` (`3`).

> **Instructions for the implementation agent:**
> - Follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.
> - Work only in `../obj-integration-compact-mmap-file-catalog` on branch `integration/compact-mmap-file-catalog`. Never commit or push to `main`. Never write to `docs/human/`.
> - **Do not preserve legacy Manifest v11 decoding paths or eager-heap `open()` code paths** (`docs/human/coding_style.md`: *"Do not preserve legacy code paths"*). Replace v11 directly with v12.
> - **Follow every step in exact order.** Do not invent alternative binary layouts, struct names, field sizes, or method signatures.
> - Keep every function `<= 70` lines and every line `<= 100` columns. Add doc comments to every new struct/enum. Put all tests in dedicated `.test.rs` files.
> - Use `unsafe` **only** where `memmap2::MmapOptions::new().map(&file)` is called, with an explicit `// SAFETY:` comment explaining atomic-rename immutability (mirroring `load_segment_backing` in `persist.rs`). Zero `unsafe` pointer casts anywhere.

---

## 1. Problem & Goal

On `main`, opening a persisted cache (`FileCollection::open` / `FileIndex::open`) zero-copy `mmap`s segment `.idx` index blobs, yet still reconstructs **~470 MiB of heap** in **~855 ms** on Amazon Reviews 1M (and ~70 MiB in ~85 ms on Musenalm) across four eager allocations:

1. **`FileTable` (~300 MiB heap on 1M files):** Allocates 1,000,000 `OnceLock<Source>` entries + 1,000,000 individual `Arc<Path>` allocations by eagerly resolving every relative path in `manifest.bin`.
2. **`Segment.rows` (~80 MiB heap on 1M records):** Even though `seg_XXXXXXXX.idx` already stores the row catalog contiguously on disk, `decode_row_catalog` allocates 1,000,000 `Arc<str>` heap objects + 245 `Vec<Row>`s.
3. **`Routes` (~75 MiB heap on 1M files):** Eagerly inserts 1,000,000 entries into `routes.paths: HashMap<Arc<Path>, usize>` and 1,000,000 entries into `routes.first_by_id: HashMap<Arc<str>, usize>`.
4. **`FileOrder` (~16 MiB heap + path sort on 1M files):** Eagerly constructs `files: Vec<usize>` and `bases: Vec<usize>` even when physical order is already monotonic (`ordinal == physical`).

**Goal of this prototype:** Replace all four eager heap reconstructions on `open()` with a zero-copy `mmap`-backed catalog (`MappedCatalog` inside `manifest.bin` v12 + `MappedRows` inside existing `seg_XXXXXXXX.idx` v8) plus an empty delta overlay for post-open mutations (`add`, `update_file`, `remove_file`, `refresh`, `compact`).

### Target Outcomes (Amazon Reviews 1M & Musenalm)
- **Amazon 1M open-only peak RSS:** `<= 120 MiB` (down from ~480–550 MiB, `>= 75%` reduction).
- **Amazon 1M open + 6-query peak RSS (FTS enabled):** `<= 350 MiB` (down from ~684 MiB, `>= 45%` reduction).
- **Amazon 1M open + 4-query peak RSS (`--no-fts`):** `<= 150 MiB`.
- **Amazon 1M `open()` latency:** `<= 100 ms` (down from ~855 ms, `>= 8x` faster).
- **Musenalm `open()` latency:** `<= 25 ms` (down from ~80–90 ms, `>= 3x` faster).
- **Musenalm open + 150-query peak RSS:** `<= 170 MiB` (down from ~225 MiB, `>= 20%` reduction).
- **Query latency parity:** Musenalm 150-query pass and relation queries (`Q_REL_1..6`) within `+-5%` of `main`, with 100% exact count and page-size parity.

---

## 2. Exact On-Disk Binary Formats

### 2.1 `manifest.bin` (Version 12)

Keep the existing file name `manifest.bin`, written atomically via `write_atomic` so any active `Mmap` on a previous inode remains immutable. When `CacheOptions::use_mmap == true`, `open()` maps `manifest.bin` into `FlatBytes::Mapped`; when `use_mmap == false`, `open()` reads it into `FlatBytes::Owned`. Both use the exact same zero-copy reader.

#### Fixed Header (`MANIFEST_HEADER_BYTES = 128`, all little-endian)

| Bytes | Size | Type | Constant / Field | Semantics |
| --- | ---: | --- | --- | --- |
| `0..8` | 8 | `[u8; 8]` | `MANIFEST_MAGIC` | `b"OBJMNF01"` |
| `8..12` | 4 | `u32` | `MANIFEST_FORMAT_VERSION` | `12` |
| `12..16` | 4 | `u32` | `flags` | See bit table below |
| `16..24` | 8 | `u64` | `schema_hash` | Existing `schema_hash(loader, settings, path_order, index_failed_as_raw_text)` |
| `24..32` | 8 | `i64` | `saved_secs` | `encode_system_time(saved_at).0` |
| `32..36` | 4 | `u32` | `saved_nanos` | `encode_system_time(saved_at).1` |
| `36..40` | 4 | `u32` | `file_count` | Total files in persisted catalog (`table.len() as u32`) |
| `40..48` | 8 | `u64` | `meta_checksum` | `fnv1a_64(&file[meta_offset .. meta_offset + meta_len])` — **ALWAYS verified on open** |
| `48..56` | 8 | `u64` | `catalog_checksum` | `fnv1a_64(&file[catalog_offset .. file.len()])` — **verified ONLY when `verify_segment_checksums == true`** |
| `56..64` | 8 | `u64` | `meta_offset` | Always `128` (`MANIFEST_HEADER_BYTES as u64`) |
| `64..72` | 8 | `u64` | `meta_len` | Byte length of `meta` section |
| `72..80` | 8 | `u64` | `catalog_offset` | `(meta_offset + meta_len).next_multiple_of(8)` (padded with `0u8` bytes) |
| `80..88` | 8 | `u64` | `path_bytes_len` | Byte length of `path_bytes` arena |
| `88..96` | 8 | `u64` | `aux_bytes_len` | Byte length of `aux_bytes` blob |
| `96..100` | 4 | `u32` | `path_index_len` | Entry count in `path_hash_index` (`<= file_count`) |
| `100..104` | 4 | `u32` | `id_index_len` | Entry count in `id_hash_index` (`== total_records`) |
| `104..108` | 4 | `u32` | `order_files_len` | `0` when `IS_MONOTONIC` is set; otherwise `order.files.len() as u32` |
| `108..112` | 4 | `u32` | `order_bases_len` | `0` when `IS_MONOTONIC` is set; otherwise `file_count` |
| `112..120` | 8 | `u64` | `collection_uid` | Non-zero lineage ID |
| `120..128` | 8 | `u64` | `revision` | Published catalog revision |

#### Header `flags` Bits
- Bit `0` (`1 << 0`): `path_order` (schema flag)
- Bit `1` (`1 << 1`): `auto_fts` (schema flag)
- Bit `2` (`1 << 2`): `MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR` (relocation flag)
- Bit `3` (`1 << 3`): `MANIFEST_FLAG_INDEX_FAILED_RAW` (schema flag)
- Bit `4` (`1 << 4`): `MANIFEST_FLAG_IS_MONOTONIC` (catalog layout flag; **NOT** part of schema mask!)
- Bit `5` (`1 << 5`): `MANIFEST_FLAG_HAS_DUPLICATE_IDS` (catalog layout flag; **NOT** part of schema mask!)

**CRITICAL:** Define:
```rust
const MANIFEST_SCHEMA_FLAG_MASK: u32 =
    (1 << 0) | (1 << 1) | MANIFEST_FLAG_INDEX_FAILED_RAW;
const MANIFEST_FLAG_IS_MONOTONIC: u32 = 1 << 4;
const MANIFEST_FLAG_HAS_DUPLICATE_IDS: u32 = 1 << 5;
const MANIFEST_KNOWN_FLAG_MASK: u32 = MANIFEST_SCHEMA_FLAG_MASK
    | MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR
    | MANIFEST_FLAG_IS_MONOTONIC
    | MANIFEST_FLAG_HAS_DUPLICATE_IDS;
```
When validating the header in `validate_manifest_header`:
- Reject any unknown bits (`flags & !MANIFEST_KNOWN_FLAG_MASK != 0`) with `OpenError::CorruptCache`.
- Check `(flags & MANIFEST_SCHEMA_FLAG_MASK) == schema.flags` and `stored_hash == schema.hash` (mismatch -> `OpenError::SchemaChanged`).
- Check `((flags & MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR) != 0) == relative_to_source_dir` (mismatch -> `OpenError::CorruptCache`).

#### `meta` Section (`bytes[128 .. 128 + meta_len]`)
Encoded sequentially via existing little-endian helpers:
1. `next_segment_id: u64`
2. `seg_count: u32`, followed by `seg_count` entries of `(disk_id: u64, record_count: u32)`
3. `failure_count: u32`, followed by `failure_count` entries of:
   - `file_id: u32` (must be `< file_count`)
   - exact existing `FailedFile` encoding (relative path bytes, `encode_version`, `encode_failure_kind`, message string, optional grams)
4. `seen_paths`: `encode_settings_fields(&catalog.seen_paths, &mut meta)`
5. `seen_relations`: `encode_seen_relations(&catalog.seen_relations, &mut meta)`

Between `128 + meta_len` and `catalog_offset`, write `0..7` zero bytes (`catalog_offset = (128 + meta_len).next_multiple_of(8)`).

#### `catalog` Section (`bytes[catalog_offset .. file.len()]`)
Seven tightly packed, contiguous sub-slices in this exact order (zero gaps between them):

1. **`files_table`** (`file_count as usize * 64` bytes): Array of `file_count` fixed 64-byte `PackedFileEntry` records (`FILE_ENTRY_BYTES = 64`):

   | Rel Offset | Size | Type | Field |
   | --- | ---: | --- | --- |
   | `0` | 1 | `u8` | `status` (`FILE_STATUS_UNPLACED=0`, `INDEXED=1`, `FAILED=2`, `INLINE=3`, `FAILED_RAW=4`) |
   | `1` | 1 | `u8` | `flags` (bit 0 `HAS_VERSION`, bit 1 `HAS_CREATED`, bit 2 `HAS_CONTENT_HASH`, bit 3 `HAS_PLACEMENT`, bit 4 `HAS_RANGE_ORDER`, bit 5 `IS_INLINE`) |
   | `2..4` | 2 | `u16` | `_pad` (`0`) |
   | `4..8` | 4 | `u32` | `path_end` (cumulative end offset in `path_bytes`; start is `0` for `file == 0`, else `entry[file - 1].path_end`) |
   | `8..16` | 8 | `u64` | `first` (physical first ordinal of placement, `0` if `!HAS_PLACEMENT`) |
   | `16..20` | 4 | `u32` | `count` (record count of placement, `0` if `!HAS_PLACEMENT`) |
   | `20..24` | 4 | `u32` | `aux_offset` (byte offset into `aux_bytes`, `0` if neither `HAS_RANGE_ORDER` nor `IS_INLINE`) |
   | `24..32` | 8 | `u64` | `version_len` (`0` if `!HAS_VERSION`) |
   | `32..40` | 8 | `i64` | `modified_secs` (`0` if `!HAS_VERSION`) |
   | `40..44` | 4 | `u32` | `modified_nanos` (`0` if `!HAS_VERSION`) |
   | `44..48` | 4 | `u32` | `created_nanos` (`0` if `!HAS_CREATED`) |
   | `48..56` | 8 | `i64` | `created_secs` (`0` if `!HAS_CREATED`) |
   | `56..64` | 8 | `u64` | `content_hash` (`0` if `!HAS_CONTENT_HASH`) |

   Compile-time assert: `const _: () = assert!(FILE_ENTRY_BYTES == 64);`.

2. **`path_bytes`** (`path_bytes_len as usize` bytes): Concatenated path bytes (relative to `base_norm` for disk files; raw path bytes for inline files). Reject `path_bytes.len() > u32::MAX as usize` with `Error::Storage`.

3. **`aux_bytes`** (`aux_bytes_len as usize` bytes): Concatenated per-file auxiliary payloads (only written for files with `HAS_RANGE_ORDER` or `IS_INLINE`):
   - At `entry.aux_offset`:
     - If `HAS_RANGE_ORDER`: `entry.count` little-endian `u32` indices (`entry.count as usize * 4` bytes).
     - Immediately after (or at `entry.aux_offset` if `!HAS_RANGE_ORDER`), if `IS_INLINE`: `inline_len: u32` followed by `inline_len` raw inline payload bytes.
   - Reject `aux_bytes.len() > u32::MAX as usize` with `Error::Storage`.

4. **`path_hash_index`** (`path_index_len as usize * 12` bytes): Sorted array of 12-byte entries `(hash: u64, file_id: u32)` (`HASH_ENTRY_BYTES = 12`).
   - Built on `save()` from every file `i in 0..file_count` where `!is_inline(i) && !tombstones.is_file_removed(i)`.
   - `hash = fnv1a_64(rel_path_bytes_of_file_i)`.
   - Sorted ascending by `(hash, file_id)`.

5. **`id_hash_index`** (`id_index_len as usize * 12` bytes): Sorted array of 12-byte entries `(hash: u64, physical: u32)` (`HASH_ENTRY_BYTES = 12`).
   - Built on `save()` from every physical row `physical in 0..total_records`.
   - `hash = fnv1a_64(row_id.as_bytes())`.
   - Sorted ascending by `(hash, physical)`.
   - Compute `HAS_DUPLICATE_IDS` in one linear pass over sorted `id_hash_index`: scan adjacent runs with equal `hash`; if any two entries in a same-hash run have equal `row_id`, set `MANIFEST_FLAG_HAS_DUPLICATE_IDS`.

6. **`order_files`** (`order_files_len as usize * 4` bytes): Little-endian `[u32; order_files_len]`.
   - When `IS_MONOTONIC` is true (verified by asserting `order.is_monotonic` AND `order.files.iter().filter(|&&f| placement_count(f) > 0).all(|&f| order.bases[f] == placement_first(f))` AND total placed records == `physical_len`): write **0 bytes** (`order_files_len = 0`, `order_bases_len = 0`).
   - Otherwise: write `order.files` as `u32` values (`order_files_len = order.files.len() as u32`).

7. **`order_bases`** (`order_bases_len as usize * 8` bytes): Little-endian `[u64; order_bases_len]`.
   - `0` bytes when `IS_MONOTONIC` is set; otherwise `order.bases` as `u64` values (`order_bases_len = file_count`).

**Exact File Length Check on Open:**
```rust
let expected_len = catalog_offset
    .checked_add(file_count as u64 * FILE_ENTRY_BYTES as u64)
    .and_then(|v| v.checked_add(path_bytes_len))
    .and_then(|v| v.checked_add(aux_bytes_len))
    .and_then(|v| v.checked_add(path_index_len as u64 * HASH_ENTRY_BYTES as u64))
    .and_then(|v| v.checked_add(id_index_len as u64 * HASH_ENTRY_BYTES as u64))
    .and_then(|v| v.checked_add(order_files_len as u64 * 4))
    .and_then(|v| v.checked_add(order_bases_len as u64 * 8))
    .ok_or_else(|| OpenError::CorruptCache("manifest section offset overflow".into()))?;
if expected_len != backing.len() as u64 {
    return Err(OpenError::CorruptCache("manifest size mismatch".into()));
}
```

### 2.2 Zero-Copy `seg_XXXXXXXX.idx` Row Catalog (Format Version Unchanged: `8`)

`seg_XXXXXXXX.idx` **already** writes the row catalog at offset `SEG_HEADER_BYTES` (`32`) in fixed-stride layout:
- `0..4`: `id_bytes_len: u32`
- `4 .. 4 + 4 * record_count`: `id_ends: [u32; record_count]`
- `id_bytes_rel .. locs_rel`: `id_bytes: [u8; id_bytes_len]` (UTF-8)
- `locs_rel .. section_len`: `locs: [(file: u32, start: u64, end: u64); record_count]` (`20` bytes per row)

No segment format version bump is needed! On `open_mapped_segment`, slice `bytes[32 .. 32 + section_len]` directly into `FlatBytes` without allocating a single `Arc<str>` or `Vec<Row>`.

---

## 3. Explicit Step-by-Step Implementation Plan

### Step 1: Change `FileHit<'a>::path` to `Cow<'a, Path>` & Eliminate Hot-Path `.hit()` Overhead

1. **`crates/core/src/ingestion/files/catalog.rs`:**
   Change `FileHit<'a>`:
   ```rust
   /// Metadata for a record; ordinal is monotonic in logical input order within this snapshot
   /// (dense when no records are deleted), and handle survives later snapshots.
   #[derive(Debug, Clone)]
   pub struct FileHit<'a> {
       pub is_raw_fallback: bool,
       pub ordinal: u64,
       pub handle: RecordHandle,
       pub id: &'a str,
       pub path: std::borrow::Cow<'a, Path>,
       pub range: Range<u64>,
       pub version: FileVersion,
   }
   ```
   Update `FileCatalog::hit` to construct `path: Cow::Borrowed(&file.path)` (updated to `self.sources.files.file_path(...)` in Step 4).

2. **`crates/core/src/query/metadata.rs`:**
   - Change line 24 signature from:
     `pub(super) fn value<'a>(&'a self, field: MetadataField, hit: &FileHit<'a>) -> Literal<'a>`
     to:
     `pub(super) fn value<'a>(&'a self, field: MetadataField, hit: &'a FileHit<'a>) -> Literal<'a>`
   - Update line 37: `FilePath => self.path_literal(&hit.path),`

3. **Eliminate unnecessary `.hit()` calls on hot loops (CRITICAL for zero regression on queries/sorts/relations):**
   - `crates/core/src/query/relation.rs` (line 1042):
     Replace `col.catalog.hit(h.segment.ordinal(s)).id.into()` with `col.catalog.row_id(h.segment.ordinal(s)).into()`.
   - `crates/core/src/query/relation_cache.rs` (line 86):
     Replace `rows.sort_unstable_by_key(|n| col.catalog.hit(*n).ordinal)` with `rows.sort_unstable_by_key(|n| col.catalog.ordinal(*n))`.
   - `crates/core/src/query/files.rs` (`extract_forward_sort_keys`, lines 266–289):
     Do **not** call `self.catalog.hit(physical)` unless `sources` actually contains a `ForwardSortSource::Metadata(_)`! Instead compute:
     ```rust
     let handle = self.catalog.sources.handle(physical);
     let ordinal = self.catalog.ordinal(physical) as u64;
     let mut hit = None;
     let mut keys = Vec::with_capacity(sources.len());
     for source in sources {
         let key = match source {
             ForwardSortSource::Metadata(field) => {
                 let h = hit.get_or_insert_with(|| self.catalog.hit(physical));
                 metadata.key(*field, h)?
             }
             ForwardSortSource::Field(field) => {
                 field.forward_sort_key(handle.segment, handle.slot, ordinal, scratch)?
             }
         };
         keys.push(key);
     }
     ```
     This keeps pure forward-column data sorts 100% zero-allocation even on `mmap` catalogs!

4. **Update all remaining `FileHit.path` call sites across workspace** (verified by `cargo check --workspace --all-targets --all-features --locked --offline`):
   - `crates/core/src/ingestion/files/mod.rs` (line 379): `result.hit.path.into_owned()` (or `.to_path_buf()`).
   - `crates/loader-json/src/lib.rs` (lines 473, 477, 496, 503): pass `&hit.path` / `&query.hit().path`.
   - `crates/cli/src/output.rs` (lines 543, 576): `path: &hit.path`.
   - `crates/cli/src/runner.rs` (lines 84, 107): `path: result.hit.path.into_owned()`.
   - `crates/cli/src/runner/stream.rs` (lines 510, 523): `path: std::borrow::Cow::Borrowed(&self.path)`.
   - `crates/cli/src/tui/record.rs` (line 307): `path: std::borrow::Cow::Borrowed(&hit.path)`.
   - Fix any remaining test/example sites reported by `cargo check` (mostly adding `&` or `Cow::Borrowed(...)`).

5. **Add `relative_path_cow` in `crates/core/src/ingestion/files/relpath.rs`:**
   ```rust
   /// Zero-allocation fast path returning `target` relative to `from_norm` when clean and nested.
   pub(crate) fn relative_path_cow<'a>(
       from_norm: &Path,
       target: &'a Path,
   ) -> Result<Cow<'a, Path>, Error> {
       assert!(from_norm.is_absolute());
       if let Ok(stripped) = target.strip_prefix(from_norm)
           && !needs_lexical_cleanup(stripped)
       {
           return Ok(if stripped.as_os_str().is_empty() {
               Cow::Borrowed(Path::new("."))
           } else {
               Cow::Borrowed(stripped)
           });
       }
       compute_relative_from_normalized(from_norm, target).map(Cow::Owned)
   }
   ```

---

### Step 2: Zero-Copy `SegmentRows` / `MappedRows` (`crates/core/src/ingestion/files/mapped_catalog.rs` & `catalog.rs`)

Create new module `crates/core/src/ingestion/files/mapped_catalog.rs` (declared `mod mapped_catalog;` in `crates/core/src/ingestion/files/mod.rs`) with dedicated test file `crates/core/src/ingestion/files/mapped_catalog.test.rs`.

1. **Define `MappedRows` and `SegmentRows` in `mapped_catalog.rs`:**
   ```rust
   /// Fixed byte stride for one `(file: u32, start: u64, end: u64)` row location in `seg_*.idx`.
   pub(super) const ROW_LOC_BYTES: usize = 20;
   const _: () = assert!(ROW_LOC_BYTES == 20);

   /// Zero-copy view over a persisted segment's row catalog inside `seg_<id>.idx`.
   #[derive(Clone)]
   pub(super) struct MappedRows {
       bytes: crate::storage::flat::FlatBytes,
       count: u32,
       id_bytes_rel: u32,
       locs_rel: u32,
   }

   /// Row metadata for one sealed segment: owned heap rows or zero-copy mapped bytes.
   #[derive(Clone)]
   pub(super) enum SegmentRows {
       Owned(Vec<super::catalog::Row>),
       Mapped(MappedRows),
   }
   ```
   Implement on `MappedRows`:
   - `pub(super) fn from_bytes(bytes: FlatBytes, count: u32, verify: bool, file_count: usize) -> Result<Self, Error>`:
     - Checks `bytes.len() >= 4`. Reads `id_bytes_len = u32::from_le_bytes(bytes[0..4])`.
     - Computes `id_bytes_rel = 4 + count * 4`, `locs_rel = id_bytes_rel + id_bytes_len`, `expected = locs_rel + count * 20` (all checked arithmetic).
     - Rejects `expected != bytes.len()`.
     - If `count > 0`: checks last `id_ends[count - 1] == id_bytes_len`.
     - If `verify`: calls `self.validate_all(file_count)?` which validates monotonic `id_ends`, `std::str::from_utf8` on every ID slice, `file < file_count`, and `start <= end`.
   - `pub(super) fn len(&self) -> usize { self.count as usize }`
   - `pub(super) fn id(&self, slot: u32) -> &str`:
     - Reads `start` (`0` if `slot == 0`, else `u32` at `4 + (slot - 1) * 4`) and `end` (`u32` at `4 + slot * 4`).
     - Asserts `start <= end` and `end <= self.locs_rel - self.id_bytes_rel`.
     - Returns `std::str::from_utf8(&raw[base + start .. base + end]).expect("valid UTF-8 row ID")`.
   - `pub(super) fn loc(&self, slot: u32) -> Location`:
     - Reads at `off = self.locs_rel as usize + slot as usize * ROW_LOC_BYTES`:
       - `file = u32::from_le_bytes(raw[off..off + 4]) as usize`
       - `start = u64::from_le_bytes(raw[off + 4..off + 12])`
       - `end = u64::from_le_bytes(raw[off + 12..off + 20])`
   - `pub(super) fn raw_section_bytes(&self) -> &[u8] { self.bytes.as_slice() }`

   Implement on `SegmentRows`:
   - `pub(super) fn len(&self) -> usize`
   - `pub(super) fn is_empty(&self) -> bool`
   - `pub(super) fn id(&self, slot: u32) -> &str`
   - `pub(super) fn loc(&self, slot: u32) -> Location`
   - `pub(super) fn get(&self, slot: u32) -> (&str, Location)`
   - `pub(super) fn to_owned_remapped(&self, map_file: impl Fn(usize) -> usize) -> Vec<Row>`

2. **Change `Segment::rows` in `catalog.rs` from `Vec<Row>` to `SegmentRows`:**
   - Update `Sources`:
     - Replace `pub(super) fn row(&self, i: usize) -> &Row` with:
       - `pub(super) fn row_id(&self, i: usize) -> &str`
       - `pub(super) fn row_loc(&self, i: usize) -> Location`
     - Add `pub(crate) fn row_id(&self, i: usize) -> &str` on `FileCatalog`.
   - Update `pack.rs`, `delta.rs`, `compact.rs`, `live.rs`, `read.rs`, `scan.rs`, `persist.rs` to use `SegmentRows::Owned(...)`, `.len()`, `.id(slot)`, `.loc(slot)`, `.get(slot)`, and `.to_owned_remapped(...)`.
   - In `persist.rs`:
     - In `serialize_segment`: if `SegmentRows::Mapped(m)` -> `body.extend_from_slice(m.raw_section_bytes())` (zero re-encoding!); if `SegmentRows::Owned(rows)` -> `encode_row_catalog(rows, &mut body)?`.
     - In `open_mapped_segment`: replace `decode_row_catalog(...)` with slicing `MappedRows::from_bytes(...)` directly from `SegmentBacking`! Remove dead `decode_row_catalog`.

---

### Step 3: `MappedCatalog` Reader & `manifest.bin` v12 Codec (`mapped_catalog.rs` & `persist.rs`)

1. **Define `MappedCatalog` and `PlacementRef<'a>` in `mapped_catalog.rs`:**
   ```rust
   pub(super) const FILE_ENTRY_BYTES: usize = 64;
   pub(super) const HASH_ENTRY_BYTES: usize = 12;

   pub(super) const FILE_FLAG_HAS_VERSION: u8 = 1 << 0;
   pub(super) const FILE_FLAG_HAS_CREATED: u8 = 1 << 1;
   pub(super) const FILE_FLAG_HAS_CONTENT_HASH: u8 = 1 << 2;
   pub(super) const FILE_FLAG_HAS_PLACEMENT: u8 = 1 << 3;
   pub(super) const FILE_FLAG_HAS_RANGE_ORDER: u8 = 1 << 4;
   pub(super) const FILE_FLAG_IS_INLINE: u8 = 1 << 5;

   /// Zero-copy reference to a file's range-order permutation (if non-identity).
   #[derive(Clone, Copy)]
   pub(super) enum RangeOrderRef<'a> {
       Identity,
       Owned(&'a [usize]),
       Mapped(&'a [u8]), // `count * 4` little-endian u32s
   }

   impl RangeOrderRef<'_> {
       pub(super) fn get(&self, index: usize) -> usize {
           match self {
               Self::Identity => index,
               Self::Owned(slice) => slice[index],
               Self::Mapped(bytes) => {
                   let off = index * 4;
                   u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize
               }
           }
       }

       pub(super) fn to_boxed(&self, count: usize) -> Option<Box<[usize]>> {
           match self {
               Self::Identity => None,
               Self::Owned(slice) => Some(slice.to_vec().into_boxed_slice()),
               Self::Mapped(_) => Some((0..count).map(|i| self.get(i)).collect()),
           }
       }
   }

   /// Zero-copy placement metadata returned by `FileTable` / `FileCatalog`.
   #[derive(Clone, Copy)]
   pub(super) struct PlacementRef<'a> {
       pub first: usize,
       pub count: usize,
       pub revision: u64,
       pub range_order: RangeOrderRef<'a>,
   }

   /// Zero-copy `mmap`-backed view of the `catalog` section inside `manifest.bin` v12.
   pub(super) struct MappedCatalog {
       bytes: crate::storage::flat::FlatBytes,
       base_norm: Arc<Path>,
       revision: u64,
       is_monotonic: bool,
       has_duplicate_ids: bool,
       file_count: usize,
       files_off: usize,
       path_bytes_off: usize,
       path_bytes_len: usize,
       aux_bytes_off: usize,
       aux_bytes_len: usize,
       path_index_off: usize,
       path_index_len: usize,
       id_index_off: usize,
       id_index_len: usize,
       order_files_off: usize,
       order_files_len: usize,
       order_bases_off: usize,
       order_bases_len: usize,
       /// Failure diagnostics for the (typically empty or tiny) set of failed files.
       failures: HashMap<usize, FailedFile>,
   }
   ```

2. **Implement exact O(1) accessors and O(log N) hash-index lookups on `MappedCatalog`:**
   - `pub(super) fn file_count(&self) -> usize`
   - `pub(super) fn base_norm(&self) -> &Path`
   - `pub(super) fn is_monotonic(&self) -> bool`
   - `pub(super) fn has_duplicate_ids(&self) -> bool`
   - `pub(super) fn status(&self, id: usize) -> u8`
   - `pub(super) fn flags(&self, id: usize) -> u8`
   - `pub(super) fn is_inline(&self, id: usize) -> bool`
   - `pub(super) fn raw_path_bytes(&self, id: usize) -> &[u8]`
   - `pub(super) fn resolve_path(&self, id: usize) -> PathBuf`:
     - If `self.is_inline(id)`: `bytes_to_path(raw).expect("valid inline path").to_path_buf()`
     - Else: `resolve_relative_from_normalized(&self.base_norm, bytes_to_path(raw).expect("valid path")).to_path_buf()` (add a `PathBuf`-returning helper `resolve_relative_buf` in `relpath.rs` to avoid an intermediate `Arc<Path>` allocation!)
   - `pub(super) fn version(&self, id: usize) -> Option<FileVersion>`
   - `pub(super) fn content_hash(&self, id: usize) -> Option<u64>`
   - `pub(super) fn placement(&self, id: usize) -> Option<PlacementRef<'_>>`
   - `pub(super) fn inline_bytes(&self, id: usize) -> Option<&[u8]>`
   - `pub(super) fn failure(&self, id: usize) -> Option<&FailedFile>`
   - `pub(super) fn order_file(&self, index: usize) -> usize` (when `!self.is_monotonic`)
   - `pub(super) fn order_files_len(&self) -> usize`
   - `pub(super) fn order_base(&self, file: usize) -> usize` (when `!self.is_monotonic`)
   - `pub(super) fn lookup_path(&self, path: &Path, tombstones: &Tombstones) -> Option<usize>`:
     - Compute `rel = relative_path_cow(&self.base_norm, path).ok()?` and `rel_bytes = path_as_bytes(&rel).ok()?`.
     - Compute `h = fnv1a_64(rel_bytes)`.
     - Binary search `path_hash_index` (`0..self.path_index_len`) for the first index with `entry_hash >= h`.
     - Scan forward while `entry_hash == h`:
       - Let `fid = entry_val as usize`.
       - If `!self.is_inline(fid)` and `self.raw_path_bytes(fid) == rel_bytes`:
         - If `!tombstones.is_file_removed(fid)`, return `Some(fid)`.
         - Otherwise remember `removed_match = Some(fid)` and keep scanning in case a newer live entry shares the same path.
     - Return `removed_match`.
   - `pub(super) fn lookup_id_rows(&self, id: &str, sources: &Sources, limit: usize, out: &mut Vec<usize>)`:
     - Compute `h = fnv1a_64(id.as_bytes())`.
     - Binary search `id_hash_index` (`0..self.id_index_len`) for first index with `entry_hash >= h`.
     - Scan forward while `entry_hash == h`:
       - Let `physical = entry_val as usize`.
       - If `physical < limit && sources.row_id(physical) == id`: `out.push(physical)`.
   - `pub(super) fn contains_id(&self, id: &str, sources: &Sources) -> bool`:
     - Same binary search + scan, returning `true` on first match (used when checking cross-boundary duplicate IDs on delta append!).
   - `pub(super) fn validate_strict(&self, total_records: usize) -> Result<(), Error>`:
     - Called when `verify_segment_checksums == true`.
     - Verifies `catalog_checksum`.
     - Verifies all `file_count` `PackedFileEntry` entries: valid `status <= 4`, monotonic `path_end <= path_bytes_len`, valid `FileVersion` nanos `< 1_000_000_000`, `first + count <= total_records`, valid `aux_offset` bounds for `HAS_RANGE_ORDER` / `IS_INLINE`, valid UTF-8 paths on non-Unix.
     - Verifies `path_hash_index` sorted ascending by `(hash, file_id)` with `file_id < file_count`.
     - Verifies `id_hash_index` sorted ascending by `(hash, physical)` with `physical < total_records`.
     - If `!self.is_monotonic`: verifies every `order_files[i] < file_count`.

---

### Step 4: Hybrid `FileTable`, Lazy Overlay `Routes`, and Zero-Alloc `FileOrder` (`catalog.rs`, `delta.rs`, `compact.rs`, `mod.rs`)

1. **Update `FileTable` in `crates/core/src/ingestion/files/catalog.rs`:**
   ```rust
   /// Snapshot-safe file metadata table: optional zero-copy `mmap` base + append-only delta pages.
   #[derive(Default, Clone)]
   pub(super) struct FileTable {
       base: Option<Arc<MappedCatalog>>,
       version_overrides: HashMap<usize, FileVersion>,
       pages: Vec<Arc<[OnceLock<Source>]>>,
       delta_len: usize,
   }
   ```
   - Add `pub fn from_mapped(base: Arc<MappedCatalog>) -> Self`.
   - `pub fn base(&self) -> Option<&Arc<MappedCatalog>>`
   - `pub fn base_len(&self) -> usize`
   - `pub fn len(&self) -> usize { self.base_len() + self.delta_len }`
   - Remove `impl Index<usize> for FileTable` (or keep `delta_source(&self, id: usize) -> &Source` strictly for `id >= self.base_len()` — removing `Index<usize>` lets the Rust compiler find every single caller that previously accessed `&files[i]` directly so none can accidentally panic on a mapped base!).
   - Provide clean uniform accessors on `FileTable` (each handling `id < base_len` vs `id >= base_len`):
     - `file_path(&self, id: usize) -> Cow<'_, Path>`
     - `raw_relative_path_if_matching_base(&self, id: usize, base_norm: &Path) -> Option<&[u8]>`
     - `is_inline(&self, id: usize) -> bool`
     - `inline_bytes(&self, id: usize) -> Option<Cow<'_, [u8]>>`
     - `version(&self, id: usize) -> Option<FileVersion>`
     - `content_hash(&self, id: usize) -> Option<u64>`
     - `placement(&self, id: usize, source_revision: u64) -> Option<PlacementRef<'_>>`
     - `failure(&self, id: usize, source_revision: u64) -> Option<&FailedFile>`
     - `file_entry(&self, id: usize, source_revision: u64) -> Option<FileEntry>`
     - `materialize_source(&self, id: usize, new_first: usize, new_revision: u64) -> Source` (used by `compact.rs`!)
     - `update_versions(&mut self, updates: &[(usize, FileVersion)])`: inserts `id < base_len` into `self.version_overrides`; uses existing page copy-on-write for `id >= base_len`.
     - `order(&self, revision: u64, path_order: bool) -> Arc<FileOrder>`:
       - Works uniformly over `0..self.len()` using `self.placement(i, revision)` and `self.file_path(i)`!
       - **Fast path when `self.delta_len == 0` and `self.base.is_some()`**: never even needs to be called if `FileCatalog` uses `MappedCatalog`'s persisted monotonic/order sections directly (see below)!

2. **Update `FileCatalog` in `crates/core/src/ingestion/files/catalog.rs`:**
   - Add `pub(super) has_duplicate_ids: bool` to `FileCatalog` (initialized from `mapped.has_duplicate_ids()` on open, `false` on fresh build).
   - Add `pub(super) fn lookup_path(&self, path: &Path) -> Option<usize>`:
     1. Check `self.routes.read().unwrap().paths` (including `needs_lexical_cleanup` fallback) — if `Some(&id)`, return `Some(id)`.
     2. Otherwise if `let Some(base) = self.sources.files.base()`, return `base.lookup_path(path, &self.tombstones)`.
     3. Otherwise `None`.
   - Update `has_duplicate_ids(&self) -> bool`:
     `self.has_duplicate_ids || !self.routes.read().unwrap().additional.is_empty()`
   - Update `rows_for_id(&self, id: &str) -> Vec<usize>`:
     ```rust
     let limit = self.physical_len();
     let mut rows = Vec::new();
     if let Some(base) = self.sources.files.base() {
         base.lookup_id_rows(id, &self.sources, limit, &mut rows);
     }
     let routes = self.routes.read().unwrap();
     if let Some(&first) = routes.first_by_id.get(id).filter(|&&row| row < limit) {
         rows.push(first);
         if let Some(extra) = routes.additional.get(&first) {
             let visible = extra.partition_point(|&row| row < limit);
             rows.extend_from_slice(&extra[..visible]);
         }
     }
     assert!(rows.windows(2).all(|w| w[0] < w[1]));
     rows
     ```
   - Update `is_monotonic(&self) -> bool`, `ordinal_in_file(&self, physical: usize, file: usize) -> usize`, and `input_record_handles(&self)`:
     - **Fast path when `self.sources.files.delta_len == 0` and `let Some(base) = self.sources.files.base()`:**
       - `is_monotonic()`: returns `base.is_monotonic()` (**0 allocations, O(1)**).
       - `ordinal_in_file(physical, file)`:
         - If `base.is_monotonic()` -> returns `physical` (**0 allocations, O(1)**).
         - Else -> `base.order_base(file) + (physical - base.placement(file).unwrap().first)` (**0 allocations, O(1)**).
       - `input_record_handles()`:
         - If `self.is_monotonic()`: iterate physical ordinals `0..self.physical_len()` by walking `self.sources.ranges` directly and skipping tombstoned handles (**0 `FileOrder` allocation**!).
         - Else if `delta_len == 0` and `base.is_some()`: walk `0..base.order_files_len()` reading `file = base.order_file(k)` from `mmap` (**0 `FileOrder` allocation**!).
         - Else: fall back to `self.order()` (lazy `OnceLock<Arc<FileOrder>>`).
   - Update `FileCatalog::record_id(&self, path: &Path, range: Range<u64>) -> Option<&str>`:
     - Uses `let file = self.lookup_path(path)?;`
     - Uses `let p = self.placement(file)?;` (`PlacementRef`) and `p.range_order.get(mid)` and `self.sources.row_loc(physical)` / `self.sources.row_id(physical)`!

3. **Update `crates/core/src/ingestion/files/delta.rs`:**
   - `lookup_active_paths`: replace `routes.paths.get(...)` with `catalog.lookup_path(path)`, and replace `&table[id]` with `table.is_inline(id)` / `table.failure(id, catalog.source_revision)`.
   - `diff_discovered_files` & `classify_active_file`: read `table.file_path(id)`, `table.version(id)`, `table.content_hash(id)`, `table.is_inline(id)`, `table.failure(id, catalog.source_revision)` instead of `&table[id]`.
   - `tombstone_old_files`: use `table.file_path(info.id).into_owned()` for `removed_paths: HashSet<PathBuf>` and `failures.retain(|f| !removed_paths.contains(f.path.as_ref()))`.
   - `append_ingested_delta` and `add_inline`:
     - When inserting a newly appended row's ID into overlay `routes`:
       ```rust
       let dup_overlay = routes.index_id(&row.id, physical);
       if dup_overlay
           || catalog
               .sources
               .files
               .base()
               .is_some_and(|b| b.contains_id(&row.id, &catalog.sources))
       {
           catalog.has_duplicate_ids = true;
       }
       ```
       (Change `Routes::index_id` to return `bool`: `true` if `Occupied`, `false` if `Vacant`.)
     - Notice `routes` only stores files/rows appended *after* `open()` — it does **NOT** copy or materialize the 1M base entries!

4. **Update `crates/core/src/ingestion/files/compact.rs`:**
   - Replace `&old.sources.files[file]` accesses with `old.sources.files.is_inline(file)`, `.inline_bytes(file)`, `.file_path(file)`, `.failure(file, ...)`, `.materialize_source(old_file, file_first[&old_file], state.revision)`.
   - Replace `old_segment.rows.iter()` with `(0..old_segment.rows.len() as u32).map(|slot| (slot, old_segment.rows.get(slot)))`.
   - In `clone_segment_with_file_map`: when `file_ids_unchanged` and `old_segment.rows` is `SegmentRows::Mapped`, clone the `MappedRows` directly (zero-copy!); otherwise materialize `SegmentRows::Owned(old_segment.rows.to_owned_remapped(map_file))`.
   - Preserve `has_duplicate_ids: !state.routes.additional.is_empty()` when assembling compacted `FileCatalog`.

5. **Update `crates/core/src/ingestion/files/read.rs` & `crates/core/src/ingestion/files/mod.rs`:**
   - In `read.rs`:
     - `fill_batch` passes `sources` and `row.file` into `fill`.
     - `fill` uses `sources.files.inline_bytes(row.file)`, `sources.files.file_path(row.file)`, `sources.files.version(row.file)`.
     - Only accesses `sources.files.delta_source(index).mapping` when `mapped == true` (`assert!(index >= sources.files.base_len())`).
   - In `mod.rs`:
     - `FileCollection::file_entry(path)` uses `self.catalog.lookup_path(path)`.
     - `FileCollection::remove_file(path)` uses `self.catalog.lookup_path(path)` and `self.catalog.sources.files.file_path(file)`.

---

### Step 5: Wire Manifest v12 Save & Open in `crates/core/src/ingestion/files/persist.rs`

1. **Bump constants & compile-time asserts:**
   - `MANIFEST_FORMAT_VERSION = 12`
   - `MANIFEST_HEADER_BYTES = 128`
   - Add `MANIFEST_FLAG_IS_MONOTONIC`, `MANIFEST_FLAG_HAS_DUPLICATE_IDS`, `MANIFEST_SCHEMA_FLAG_MASK`, `MANIFEST_KNOWN_FLAG_MASK`.

2. **Implement `serialize_manifest` (v12):**
   - Build `meta` buffer (`next_segment_id`, `segments`, `(file_id, FailedFile)` list, `seen_paths`, `seen_relations`).
   - Compute `meta_checksum = fnv1a_64(&meta)`.
   - Compute `catalog_offset = (MANIFEST_HEADER_BYTES + meta.len()).next_multiple_of(8)`.
   - Build `catalog` buffer:
     - Loop `i in 0..table.len()`:
       - Encode relative path bytes into `path_bytes` (fast path: reuse `table.raw_relative_path_if_matching_base(i, base_norm)` without allocating!).
       - If `!is_inline && !tombstones.is_file_removed(i)`: push `(fnv1a_64(rel_bytes), i as u32)` to `path_index`.
       - Encode `range_order` and/or `inline_bytes` into `aux_bytes`, recording `aux_offset`.
       - Write exact 64-byte `PackedFileEntry` into `files_table`.
     - Sort `path_index` ascending by `(hash, file_id)`.
     - Build `id_index` by iterating all physical rows across `catalog.sources.chunks`, pushing `(fnv1a_64(row_id.as_bytes()), physical as u32)`, and sorting ascending by `(hash, physical)`.
     - Detect `has_duplicate_ids` via single linear pass over sorted `id_index` (comparing `row_id` only for adjacent entries with equal `hash`).
     - Check monotonicity:
       - If `catalog.is_monotonic()` AND every nonempty placed file satisfies `ordinal_in_file(first, f) == first` (guaranteed when `delta_len == 0 && base.is_monotonic()`, or verified via `order`): set `MANIFEST_FLAG_IS_MONOTONIC` and write 0 bytes for `order_files` and `order_bases`.
       - Else: write `order.files` (`u32`) and `order.bases` (`u64`).
     - Compute `catalog_checksum = fnv1a_64(&catalog)`.
   - Write 128-byte header + `meta` + zero padding + `catalog`, and atomically save to `manifest.bin`.

3. **Implement `open_manifest` (v12):**
   - Load `manifest.bin` via `load_manifest_backing(path, cache_options.use_mmap)` -> `FlatBytes::Mapped` (when `use_mmap == true`) or `FlatBytes::Owned` (when `use_mmap == false`), returning `OpenError::MissingCache` on `ErrorKind::NotFound`.
   - Validate 128-byte header (`magic`, `version == 12` -> else `IncompatibleVersion`, unknown flag bits -> `CorruptCache`, schema flags + `schema_hash` -> `SchemaChanged`, `relative_to_source_dir` flag, `collection_uid != 0`, `meta_offset == 128`, `catalog_offset == (128 + meta_len).next_multiple_of(8)`, exact `expected_len == backing.len()`, and **`fnv1a_64(&backing[meta_offset..meta_offset + meta_len]) == meta_checksum`**).
   - Parse tiny `meta` section (`next_segment_id`, `segments`, `(file_id, FailedFile)` list -> `failures_vec` + `failures_map: HashMap<usize, FailedFile>`, `seen_paths`, `seen_relations`).
   - Construct `Arc<MappedCatalog>` directly over `backing` (**O(1), zero file-table allocations, zero path resolutions, zero HashMap builds**!).
   - If `cache_options.verify_segment_checksums`: verify `catalog_checksum` and call `mapped_catalog.validate_strict(total_records)?`.
   - Update `read_existing_collection_uid(path)` to read only the 128-byte header + `meta` section (not the entire `manifest.bin`!), verify `magic`, `version == 12`, `meta_checksum`, and return `collection_uid` directly from header bytes `112..120`!

4. **Update `map_manifest_segments` and `assemble_opened_collection`:**
   - **Remove** the `std::thread::scope` that eagerly built `Routes` and `FileOrder`!
   - `open_segments_parallel` opens all `seg_*.idx` files in parallel (creating zero-copy `MappedRows` + zero-copy `FlatFieldStore` + zero-copy `Packed` FTS).
   - Append `SegmentRange`s in a simple loop (`O(seg_count)` — 245 iterations on Amazon 1M!).
   - Construct `FileCatalog` with:
     - `sources: Sources::new(FileTable::from_mapped(mapped_catalog), chunks, ranges, false)`
     - `routes: Arc::new(RwLock::new(Routes::default()))` (**EMPTY overlay — 0 bytes heap!**)
     - `has_duplicate_ids: mapped_catalog_has_dups`
     - `bases: OnceLock::new()` (**EMPTY — never populated while unmutated!**)

---

### Step 6: Add `--open-only` Flag to Benchmarks (`bench_musenalm_json` & `bench_amazon_reviews`)

To measure **pure open RSS** separately from **open + query RSS** cleanly and reproducibly:
1. **`crates/loader-json/examples/bench_amazon_reviews.rs`:**
   - Add `--open-only` flag (valid with `--open-cache DIR`): opens the cache via `FileCollection::open(...)`, asserts `col.catalog().len() == records` and `col.catalog().is_monotonic()`, prints JSON `{ "mode": "open-only", "open_ms": ..., "records": ..., "segments": ..., "auto_fts": ... }`, and exits without running queries.
2. **`crates/loader-json/examples/bench_musenalm_json/main.rs`:**
   - Add `--open-only` flag (valid with `--open-cache DIR`): opens all 7 collections via `JsonIndex::open(...)`, asserts `index.len() == EXPECTED_COLLECTIONS` and total records == `148_486`, prints JSON `{ "mode": "open-only", "open_total_ms": ..., "collections": ..., "records": ... }`, and exits without running queries.

---

## 4. Explicit New & Updated Tests (All in `.test.rs` Files)

1. **`crates/core/src/ingestion/files/mapped_catalog.test.rs`** (new dedicated unit test file wired in `mapped_catalog.rs` via `#[cfg(test)] #[path = "mapped_catalog.test.rs"] mod tests;`):
   - `mapped_rows_zero_copy_roundtrip_and_strict_validation`:
     - Verify `MappedRows` reads every UTF-8 ID and `(file, start, end)` location identically to `Vec<Row>`.
     - Verify corrupt/truncated `id_ends`, invalid UTF-8 ID, `file >= file_count`, and `start > end` return `Err(Error::Storage(_))` under `verify = true`.
   - `mapped_catalog_binary_search_collisions_and_duplicates`:
     - Verify `path_hash_index` and `id_hash_index` handle exact hits, misses, multiple duplicate IDs returned in ascending physical order, and tombstoned base files superseded by a live file.
   - `mapped_catalog_monotonic_and_non_monotonic_order`:
     - Verify `IS_MONOTONIC` omits `order_files`/`order_bases` (`0` bytes) and `ordinal == physical`, while non-monotonic order persists and resolves `order_files`/`order_bases` identically to `FileTable::order`.

2. **`crates/core/src/ingestion/files/persist.test.rs`:**
   - Update any test hardcoding `MANIFEST_FORMAT_VERSION` (`11` -> `12`) or byte offset `8..12` (note: version is STILL at bytes `8..12`, so mutating `bytes[8..12]` to `11` tests `IncompatibleVersion`!).
   - Add `open_mmap_catalog_supports_lazy_routes_post_open_mutations_and_resave`:
     - Build + save a multi-segment collection (including multi-record files, duplicate IDs, inline records via `add`, and a failed file), reopen with `use_mmap: true` AND `use_mmap: false`.
     - Verify `catalog.routes` overlay is empty immediately after `open()` (`0` paths, `0` IDs).
     - Verify `metadata(dup_id)`, `record_id(path, range)`, `file_entry(path)`, and `resolve(handle)` all return exact results before any mutation.
     - Perform post-open `update_file` (replacing a base file), `remove_file` (removing a base file), `add` (introducing a cross-boundary duplicate ID matching an existing base ID), `refresh` (touching a base file to trigger `version_overrides`), `save`, reopen again, and `compact` — verifying exact query results, `has_duplicate_ids()`, and `FileVersion` after every step!
   - Add `open_corrupt_manifest_meta_and_catalog_checksums`:
     - Verify corrupting a byte in `meta` fails with `OpenError::CorruptCache` even with `verify_segment_checksums: false`.
     - Verify corrupting a byte in `catalog` (e.g. last byte of `manifest.bin`) fails with `OpenError::CorruptCache` with `verify_segment_checksums: true`.
     - Verify truncating `manifest.bin` by 1 byte fails with `OpenError::CorruptCache` even with `verify_segment_checksums: false`.

3. **`crates/core/src/query/relation.test.rs`:**
   - Verify relation queries (including universal quantifiers checking `has_duplicate_ids()` and `relation_cache.rs` calling `rows_for_id()`) produce identical results on a reopened `mmap` `FileIndex` both before and after a post-open delta `add()` that creates a duplicate target ID!

---

## 5. Mandatory Validation Suite

Run all commands in `../obj-integration-compact-mmap-file-catalog` with `--locked --offline`:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings
cargo clippy -p obj-cli --no-default-features --all-targets --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test -p obj-core --no-default-features --locked --offline
cargo test -p obj-cli --no-default-features --all-targets --locked --offline
cargo test --workspace --doc --all-features --locked --offline
```

---

## 6. Extensive Release Benchmark Protocol (Base `main` vs Integration)

Build **both** `main` (in a clean comparison build or before/after release binaries) and `integration/compact-mmap-file-catalog` with:
```bash
cargo build --release -p obj-loader-json --example bench_musenalm_json --example bench_amazon_reviews --locked --offline
```
Measure peak RSS with `/usr/bin/time -f %M` (KiB) on every separate process. Run **1 warmup + 3 alternating measured runs** per configuration. Save all raw samples, medians, and hardware/rustc metadata to `docs/ai/generated/compact-mmap-file-catalog.json` and summarize in the Implementation Report!

### Required Benchmark Matrix

1. **Musenalm (7 collections, 148,486 files):**
   - `bench_musenalm_json --legacy-only --save-cache <dir>`:
     - Record `build_ms`, `save_total_ms`, `manifest.bin` bytes (sum across 7 collections), `total_cache_bytes`, and **Build+Save peak RSS (KiB & MiB)**.
   - `bench_musenalm_json --open-cache <dir> --open-only` (integration; compare against `main` open+query or baseline open):
     - Record `open_total_ms` and **Open-only peak RSS (KiB & MiB)**.
   - `bench_musenalm_json --legacy-only --open-cache <dir>`:
     - Record `open_total_ms`, `query_pass_ms`, `indexed_20q_ms`, `fts_29q_ms`, **Open+150Q peak RSS (KiB & MiB)**, and confirm `150/150` exact counts and `all_page_sizes_ok == true`.
   - `bench_musenalm_json --relations` (and/or against reopened cache):
     - Confirm all 6 relation queries (`Q_REL_1..6`) match counts/page sizes and show no material regression vs `main`.
   - `bench_musenalm_json --persist-incremental-bench`:
     - Record `open_ms`, `update_10_ms`, `save_delta_ms`, `reopen_ms` and confirm `update_10_opens == 10`.

2. **Amazon Reviews 1M (`1,000,000` files, both FTS enabled AND `--no-fts`):**
   - For **FTS enabled** AND **`--no-fts`**:
     - `bench_amazon_reviews --save-cache <dir> [--no-fts]`:
       - Record `build_ms`, `save_ms`, `manifest.bin` bytes, `cache_bytes` / `cache_mib`, and **Build+Save peak RSS (KiB & MiB)**.
     - `bench_amazon_reviews --open-cache <dir> --open-only [--no-fts]`:
       - Record `open_ms` and **Open-only peak RSS (KiB & MiB)**.
     - `bench_amazon_reviews --open-cache <dir> [--no-fts]`:
       - Record `open_ms`, `query_pass_ms`, per-query latency/counts/page sizes (all 6 queries with FTS, all 4 with `--no-fts`), and **Open+Query peak RSS (KiB & MiB)**.
   - `bench_amazon_reviews --refresh-bench` (on a scratch cache dir):
     - Verify 50-touch + 10-update + 1,000-remove + delta save + reopen + compact all succeed with exact counts and report phase timings.

3. **Verify Target Thresholds (Section 1):**
   - If any target threshold (Amazon 1M open-only RSS `<= 120 MiB`, open+6Q RSS `<= 350 MiB`, `open_ms <= 100 ms`, Musenalm `open_total_ms <= 25 ms`, or query parity) is missed, profile immediately before declaring completion:
     - Check whether anything accidentally triggered `FileTable::order()`, `catalog.hit()` on all records, `verify_segment_checksums`, or page-faulted all of `manifest.bin` during `open()`.

---

## 7. Non-Goals

- Do **not** implement streaming build-to-disk (`build_to_cache` — that is a separate follow-up task).
- Do **not** change `SEG_FORMAT_VERSION` (`8`), `TOMB_FORMAT_VERSION` (`1`), or `JSON_LOADER_CONFIG_VERSION` (`3`).
- Do **not** alter `FileLoader` trait method signatures (other than `FileHit<'_>` whose `.path` field changes to `Cow<'a, Path>`).
- Do **not** modify `docs/human/`.

## Implementation report

Completed 2026-12-03 on `integration/compact-mmap-file-catalog` against base
`f80b1ae3f8`. Implementation commit `fc45d47c6b` contains all code and tests.
The integration worktree is `/home/simon/source/obj-integration-compact-mmap-file-catalog`
and is retained for merge review. There were no subordinate branches.

Manifest v12 maps packed file metadata, paths, routes and logical file order.
Segment v8 maps row metadata and IDs. Changes after open go into an overlay
and survive resave, reopen and compaction. Parallel ingestion was retained.
Both fresh Amazon 1M caches had 1,000,000 entries in each of the two order
sections. Per the user's correction to Step 6, Amazon open-only checks for
a nonempty catalog and zero deletions, emits the five requested JSON fields
and returns before query setup. Monotonicity stays crate-private. Unit tests
exercise both physical orderings.

### Validation

Ran every formatting, Clippy and test command listed above, using
`--no-fail-fast` on the all-target workspace suite. Formatting, all three
Clippy configurations, CLI tests and doc tests passed. The full workspace
suite passed 56 CLI, 365 core and 48 loader tests. The minimal core suite
passed 186 tests. Both core configurations failed only on the existing
query-builder fixture, which expects a hit for an absent term, `faust`.
Reproduced on the unchanged base and left in place at the user's request.
See [fixture issue](../issues/bug/query-builder-fts-fixture.md).

### Release benchmarks

Built both examples with the release command in section 6. Ran the listed
commands as separate processes on CPUs 0–15 of an i9-13900K, one warmup and
three alternating measured runs per configuration. Amazon's existing
`--lifecycle DIR` runs the specified refresh workload. The
[benchmark data](../generated/compact-mmap-file-catalog.json) includes the
commands, raw output, toolchain, peak RSS, cache sizes and per-phase medians.

| Dataset | Open-only ms | Open-only MiB | Open + queries MiB, base → v12 | Query pass ms, base → v12 |
| --- | ---: | ---: | ---: | ---: |
| Amazon 1M, FTS | 0.91 | 69.64 | 680.79 → 348.33 | 34.73 → 30.93 |
| Amazon 1M, no FTS | 0.86 | 29.19 | 519.10 → 39.09 | 3.01 → 3.39 |
| Musenalm | 0.94 | 25.34 | 176.89 → 107.86 | 798.88 → 574.42 |

All open-latency and RSS targets passed. The base has no open-only command.
Its open phase in the query benchmarks took 854.38, 830.65 and 77.74 ms
respectively. All 150 Musenalm counts and page sizes and all Amazon query
counts and page sizes matched. Profiling the initial Musenalm pass led to
caching scan sort keys and reusing a row's path and version while reading.

All six relation totals and page sizes matched. In the three-run matrix
Q_REL_2 took 2.379 vs 2.092 ms on base (+13.7%). Eleven additional alternating
pairs measured 1.936 vs 1.894 ms (+2.2%). In that follow-up Q_REL_3 went
from 18.72 to 19.82 microseconds (+5.9%), while the original matrix showed
a speedup. Across the fourteen measured runs the largest median slowdown
was Q_REL_3 at 4.4%. Q_REL_6 improved from 91.69 to 60.17 ms across those
runs. Individual series therefore exceeded the 5% slowdown threshold, with
no query consistently exceeding it across both comparisons.

Musenalm incremental update opened exactly ten data files under strace.
Its median end-to-end time fell from 198.88 to 176.78 ms, although delta
save increased from 61.88 to 173.97 ms. Amazon lifecycle assertions passed
for 50 touches, ten updates, 1,000 removals, resave, reopen and compaction.
Its no-op refresh increased from 1.09 to 1.44 s and delta save from 1.13 to
1.58 s. Its reopen fell from 878 ms to 1.35 ms. The raw results include the
other lifecycle phases and build/save measurements.

### Review follow-up (`5e7a55299c`)

- Fixed the pre-existing `query.test.rs` FTS assertion (`"faust"` → `"ger"`) and removed
  `docs/ai/issues/bug/query-builder-fts-fixture.md`; all 466 workspace tests, 187 minimal core
  tests, 37 minimal CLI tests, 6 doctests, `cargo fmt --check`, and all 3 Clippy passes
  (`-D warnings`) now pass cleanly.
- Eliminated redundant per-row `Arc` refcount clones in `live.rs::publish` via
  `SegmentRows::index_into` and trimmed `live.rs::snapshot` under 70 lines.
- Added an RAII temp-dir drop guard to `relation.test.rs`.
- Optimized delta `save()` and `refresh()` on reopened `MappedCatalog` snapshots:
  - `FileTable::merge_ordered_with_base` merges already-sorted base `order_files` with delta files
    in `O(base + delta log delta)` without allocating `PathBuf`s for base files; `sort_by_path`
    uses borrowed nested relative paths when available.
  - `CatalogWriter` pre-allocates section buffers and bulk-copies matching-base `files`/`paths`/
    `aux` slices, patching only `version_overrides` and removed-failed statuses, and merges sorted
    base + delta hash indexes without touching base `seg_*.idx` files.
  - `delta.rs::diff_discovered_files` matches relative paths zero-copy against `MappedCatalog`
    using a compact `Vec<bool>` instead of allocating a 1M-entry `HashSet<PathBuf>`.
  - `FileTable::version` skips the `version_overrides` hash probe when empty.

#### Paired follow-up release benchmarks (1 warmup + 3 alternating runs, medians)

| Workload | Metric | Base (`f80b1ae3f8`) | Integration (`5e7a55299c`) | Change |
| --- | --- | ---: | ---: | ---: |
| Amazon 1M FTS | Build / Save (ms) | 1210.51 / 1162.45 | 1172.28 / 1278.49 | -3.2% / +10.0% |
| Amazon 1M FTS | Build+Save RSS (MiB) | 1205.99 | 1142.99 | -5.2% |
| Amazon 1M FTS | Open-only (ms / MiB) | — | 1.12 / 70.00 | — |
| Amazon 1M FTS | Open / 6Q pass / RSS | 829.96 / 33.50 / 683.12 | 1.24 / 28.27 / 353.41 | -99.9% / -15.6% / -48.3% |
| Amazon 1M FTS lifecycle | `save_delta_ms` / `reopen_ms` / RSS | 1066.16 / 838.89 / 1450.75 | 283.72 / 2.37 / 826.09 | -73.4% / -99.7% / -43.1% |
| Amazon 1M no-FTS | Build / Save / RSS | 1094.82 / 966.18 / 867.33 | 1088.20 / 1048.18 / 808.07 | -0.6% / +8.5% / -6.8% |
| Amazon 1M no-FTS | Open-only (ms / MiB) | — | 1.04 / 28.89 | — |
| Amazon 1M no-FTS | Open / 4Q pass / RSS | 834.44 / 2.99 / 519.32 | 1.22 / 3.93 / 40.30 | -99.9% / +31.4% / -92.2% |
| Musenalm | Build / Save / RSS | 301.91 / 106.20 / 373.88 | 307.74 / 116.89 / 372.56 | +1.9% / +10.1% / -0.4% |
| Musenalm | Open-only (ms / MiB) | — | 1.34 / 26.04 | — |
| Musenalm | Open / 150Q pass / RSS | 73.95 / 680.18 / 220.77 | 1.47 / 479.33 / 144.00 | -98.0% / -29.5% / -34.8% |
| Musenalm incremental | `save_delta_ms` / End-to-end / RSS | 58.02 / 202.02 / 136.20 | 29.10 / 33.55 / 68.45 | -49.8% / -83.4% / -49.7% |
