# Task: Custom Named FTS Bigram Indexes, `JsonLoader::custom_fts`, & Loader Version

- **Task ID:** `custom-fts-indexes`
- **Target Integration Branch:** `integration/custom-fts-indexes`
- **Target Integration Worktree:** `../obj-integration-custom-fts-indexes`
- **Base Revision:** `6f6b837c17` (`main`)
- **Status:** Specification locked — pending explicit user authorization to implement

---

## 1. Objective & Locked Design Decisions

Allow users, custom `FileLoader`s, and `JsonLoader` to declare additional named FTS bigram indexes alongside (or instead of) the default whole-record `auto_fts` index, feed custom-selected and custom-formatted text spans into each named index during ingestion, query them by name (via query strings and the Rust `Query`/`Term` API), receive the queried FTS index name (`None` for default, `Some(name)` for custom) during candidate scanning, and invalidate persisted caches cleanly via a general `Settings::loader_version` string.

### Locked Decisions (Do Not Deviate)

1. **Zero double file reads, zero double parsing, zero unnecessary string copies:**
   - Ingestion reads each file once into worker `input.bytes`, parses once into `&dyn Record`, and feeds fields, `auto_fts`, and all declared `fts_indexes` from that single borrowed record.
   - Candidate scanning reads each candidate byte range once in `scan.rs`, parses once in `FileLoader::scan`, and evaluates all residual field predicates, default/custom FTS terms, and sort keys against that same decoded record.
   - Borrowed field slices pass `&str` directly into `BigramBuilder::add_span` without copying. Formatted/derived spans write into a single reusable worker-local `String` buffer (`FtsSink::buffer()`) — zero per-record heap allocations.
   - Query-time `BoundTerm` borrows `index: Option<&str>` directly from `Query` — **never** clone the index name into `TextFinder`, per segment, per worker, or per candidate.
2. **Per-index `Record::read_fts(index, sink)`:**
   - Use one per-index method on `Record` (no separate multi-index ingestion hook). This avoids per-span index name lookups during ingestion and supports fast single-index short-circuit verification during scanning.
3. **Caller formats the query needle:**
   - No query-time normalizer hooks in `obj`. Callers pre-format search terms as needed; `obj` applies standard literal, Unicode case-folding, and regex matching against the custom FTS index.
4. **Fail fast on unknown custom FTS index names:**
   - Querying `typo:"foo"` or `typo:/foo/` (or `Term::Fts` / `Term::FtsRegex` with `index: Some("typo")`) against a collection that did not declare `"typo"` in `Settings::fts_indexes` **must** return `Err(Error::UnknownFtsIndex("typo".into()))` during planning (`plan_indexes`), even on an empty collection.
5. **Both literal FTS and regex FTS support custom indexes:**
   - Query syntax: `index_name:"Term"`, `index_name:"Term":i`, `index_name:"Term":insensitive`, `index_name:'Term'`, and `index_name:/pattern/[ims]`.
   - Programmatic API: `Term::Fts { needle, case, index: Option<String> }`, `Term::FtsRegex { pattern, flags, index: Option<String> }`, `Query::with_fts(needle, case, index: Option<&str>)`, and `Query::with_fts_regex(pattern, flags, index: Option<&str>)`.
6. **Strict ASCII identifier names + `helpers::scan_fts`:**
   - Custom FTS index names must match `[A-Za-z_][A-Za-z0-9_-]*` (`1..=64` bytes, max `32` custom indexes per collection).
   - Expose `obj_core::helpers::scan_fts` so custom `FileLoader::scan` (and `JsonLoader::scan`) can verify `Some(name)` via `Record::read_fts` with zero per-record allocation and zero duplicated formatting code.
7. **`MatchEvidence` behavior:**
   - Custom FTS terms return accurate boolean match truth via `Record::read_fts`, and do **not** emit fabricated canonical `FieldMatch` spans (derived formatted text has no 1-to-1 source field path).
8. **`JsonLoader::custom_fts` & `FileIndex::open_with`:**
   - Support custom FTS extractor callbacks directly on `JsonLoader`: `loader.custom_fts(name, |record: &dyn Record, sink: &mut FtsSink<'_>| ...)`, auto-adding `name` to `self.settings.fts_indexes`.
   - Add `FileIndex::open_with(dir, options, cache_options, |collection_name, loader, settings| ...)` so callers can re-attach runtime closures (and assert `settings.loader_version`) when reopening a persisted `JsonIndex` / `FileIndex`. Plain `FileIndex::open` delegates to `open_with` and fails fast with `OpenError::SchemaChanged` if any persisted custom FTS index lacks a registered extractor on `JsonLoader`.
   - Keep `Arc<L>` on `FileIndexCacheBuilder` staged entries so `finish()` preserves closures instead of losing them through `decode_config`.
9. **General `Settings::loader_version: String` for all loaders:**
   - `Settings` carries `pub loader_version: String` (default `""`, arbitrary UTF-8 string length).
   - Stored explicitly in `manifest.bin` and `index.bin` and hashed into `schema_hash`. Opening an index whose stored `loader_version` does not match `settings.loader_version` returns `OpenError::SchemaChanged`, signaling callers (such as `open_or_build`) to regenerate the index.
10. **No backwards compatibility required; follow `docs/human/coding_style.md` and `docs/human/TIGER_STYLE.md`:**
    - Bump format versions cleanly (`SEG_FORMAT_VERSION = 9`, `MANIFEST_FORMAT_VERSION = 13`, `INDEX_FORMAT_VERSION = 2`).
    - Comment all new structs and non-obvious invariants; keep functions `<= 70` lines, lines `<= 100` columns, average `>= 2` assertions per function, split compound assertions; all tests in separate `*.test.rs` files; never touch `docs/human/`.

---

## 2. Exact API & Implementation Specification

Implement the changes in the exact order below. Do not invent alternative names, signatures, or formats.

---

### Step 1: Error Variants (`crates/core/src/query/error.rs`)

Add three variants to `pub enum Error`:

```rust
    InvalidFtsIndex(String),
    DuplicateFtsIndex(String),
    UnknownFtsIndex(String),
```

Add matching `fmt::Display` arms:

```rust
    Self::InvalidFtsIndex(name) => write!(formatter, "invalid FTS index name {name:?}"),
    Self::DuplicateFtsIndex(name) => write!(formatter, "duplicate FTS index {name:?}"),
    Self::UnknownFtsIndex(name) => write!(formatter, "unknown FTS index {name:?}"),
```

---

### Step 2: Settings, Constants & Validation (`crates/core/src/collection.rs`, `crates/core/src/lib.rs`)

1. In `crates/core/src/collection.rs`, add public constants with compile-time assertions:

```rust
/// Maximum number of custom named FTS bigram indexes per collection.
pub const FTS_INDEXES_MAX: usize = 32;
/// Maximum UTF-8 byte length of a custom FTS index name.
pub const FTS_NAME_BYTES_MAX: usize = 64;

const _: () = {
    assert!(FTS_INDEXES_MAX > 0);
    assert!(FTS_NAME_BYTES_MAX > 0);
};
```

2. Extend `Settings`:

```rust
/// The fields to index, whole-record FTS toggle, named custom FTS indexes, and loader version.
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub fields: Vec<Path>,
    pub auto_fts: bool,
    pub fts_indexes: Vec<String>,
    pub loader_version: String,
}
```

Update `Default for Settings` to set `fts_indexes: Vec::new()` and `loader_version: String::new()`.

Add builder methods on `Settings`:

```rust
    /// Declare an additional named bigram FTS index (deduplicated, preserving insertion order).
    pub fn fts_index(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        if !self.fts_indexes.contains(&name) {
            self.fts_indexes.push(name);
        }
        self
    }

    /// Set an arbitrary-length loader version string stored in the manifest.
    /// Reopening a persisted cache with a different version returns `OpenError::SchemaChanged`.
    pub fn loader_version(mut self, version: impl Into<String>) -> Self {
        self.loader_version = version.into();
        self
    }
```

3. Add name validation and unified `validate_settings`:

```rust
/// Custom FTS index names must be non-empty ASCII identifiers up to `FTS_NAME_BYTES_MAX` bytes,
/// starting with an ASCII letter or `_` and containing only ASCII alphanumerics, `_`, or `-`.
/// This matches the `index_name:"Term"` query syntax 1-to-1 with zero ambiguity.
pub fn is_valid_fts_index_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > FTS_NAME_BYTES_MAX {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn validate_settings(settings: &Settings) -> Result<(), Error> {
    validate_fields(&settings.fields)?;
    if settings.fts_indexes.len() > FTS_INDEXES_MAX {
        return Err(Error::InvalidFtsIndex(format!(
            "cannot declare more than {FTS_INDEXES_MAX} custom FTS indexes"
        )));
    }
    for (index, name) in settings.fts_indexes.iter().enumerate() {
        if !is_valid_fts_index_name(name) {
            return Err(Error::InvalidFtsIndex(name.clone()));
        }
        if settings.fts_indexes[..index].contains(name) {
            return Err(Error::DuplicateFtsIndex(name.clone()));
        }
    }
    if u32::try_from(settings.loader_version.len()).is_err() {
        return Err(Error::Storage("loader_version exceeds u32 bytes".into()));
    }
    Ok(())
}
```

4. Replace **all** calls to `validate_fields(&settings.fields)` with `validate_settings(&settings)` (or `validate_settings(settings)`):
   - `crates/core/src/ingestion/build.rs` (line 170)
   - `crates/core/src/ingestion/files/live.rs` (line 449)
   - `crates/core/src/ingestion/files/persist.rs` (lines 2012 and 2143)
5. Re-export `FTS_INDEXES_MAX`, `FTS_NAME_BYTES_MAX`, and `is_valid_fts_index_name` from `crates/core/src/lib.rs` alongside `Settings` (so `obj-loader-json` shares the exact same name validator).

---

### Step 3: `FtsSink` and `Record::read_fts` (`crates/core/src/model/record.rs`, `crates/core/src/model/mod.rs`, `crates/core/src/lib.rs`)

1. In `crates/core/src/model/record.rs`, add `FtsSink`:

```rust
/// Reusable zero-allocation sink passed to [`Record::read_fts`].
///
/// Use [`Self::emit`] to pass borrowed slices with zero copies.
/// Use [`Self::buffer`] followed by [`Self::emit_buffer`] to format derived text without
/// per-record heap allocations.
pub struct FtsSink<'a> {
    format: &'a mut String,
    emit: &'a mut dyn FnMut(&str) -> Result<ControlFlow<()>, Error>,
}

impl<'a> FtsSink<'a> {
    pub fn new(
        format: &'a mut String,
        emit: &'a mut dyn FnMut(&str) -> Result<ControlFlow<()>, Error>,
    ) -> Self {
        Self { format, emit }
    }

    /// Emit a borrowed text slice directly with zero copies.
    pub fn emit(&mut self, span: &str) -> Result<ControlFlow<()>, Error> {
        (self.emit)(span)
    }

    /// Clear and return the reusable formatting scratch buffer. Call [`Self::emit_buffer`] next.
    pub fn buffer(&mut self) -> &mut String {
        self.format.clear();
        assert!(self.format.is_empty());
        self.format
    }

    /// Emit the text currently stored in [`Self::buffer`] with zero copies.
    pub fn emit_buffer(&mut self) -> Result<ControlFlow<()>, Error> {
        (self.emit)(self.format.as_str())
    }
}
```

2. Add `read_fts` with a default no-op implementation to `pub trait Record`:

```rust
    /// Emit custom-selected or custom-formatted text spans for one declared custom FTS index.
    ///
    /// Called during indexing only for index names declared in [`crate::Settings::fts_indexes`],
    /// and during default candidate verification only for the queried custom FTS index.
    /// Stop emitting and return `Ok(())` when `sink.emit` or `sink.emit_buffer` returns
    /// `Ok(ControlFlow::Break(()))`.
    fn read_fts(&self, index: &str, sink: &mut FtsSink<'_>) -> Result<(), Error> {
        let _ = (index, sink);
        Ok(())
    }
```

3. Re-export `FtsSink` from `crates/core/src/model/mod.rs` and `crates/core/src/lib.rs`.

---

### Step 4: `IndexTarget::Fts(String)` & `TextIndex` (`crates/core/src/index/mod.rs`, `crates/core/src/collection.rs`, `crates/core/src/ingestion/files/mod.rs`, `crates/core/src/storage/text.rs`)

1. In `crates/core/src/index/mod.rs`:

```rust
/// The selection indexed by one logical index instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IndexTarget {
    Field(Path),
    WholeRecord,
    Fts(String),
}
```

2. Update exhaustive matches on `IndexTarget` in:
   - `crates/core/src/collection.rs` (`relations()`: `crate::IndexTarget::WholeRecord | crate::IndexTarget::Fts(_) => None`)
   - `crates/core/src/ingestion/files/mod.rs` (`relations()`: `crate::IndexTarget::WholeRecord | crate::IndexTarget::Fts(_) => None`)
   - `crates/cli/src/tui/app.rs` (`format_index_target`: `IndexTarget::Fts(name) => format!("custom FTS: {name} (bigrams)")`)

3. In `crates/core/src/storage/text.rs`, generalize `TextIndex::seal`:

```rust
    pub(super) fn seal(self, covered_slots: u64) -> Index {
        self.seal_target(IndexTarget::WholeRecord, covered_slots)
    }

    pub(super) fn seal_target(self, target: IndexTarget, covered_slots: u64) -> Index {
        assert!(matches!(target, IndexTarget::WholeRecord | IndexTarget::Fts(_)));
        let info = IndexInfo {
            target,
            equality: false,
            range: false,
            literal_text: true,
            scalar_order: false,
            covered_segments: self.0.len() as u32,
            covered_slots,
        };
        Index::new(info, Backend::Text(self))
    }
```

Also update `TextIndex::prepare` match arm from `BoundTerm::Regex(regex)` to `BoundTerm::Regex { regex, .. }` (matching Step 8 below).

---

### Step 5: Segment Building, Checkpoints, Repacking & Worker Memory (`crates/core/src/storage/build.rs`, `repack.rs`, `crates/core/src/ingestion/files/build.rs`)

#### 5A. `crates/core/src/storage/build.rs`

1. Add `custom_text: Vec<std::sync::Arc<BigramIndex>>` to `SegmentIndexes`:
   - In `#[cfg(feature = "file-ingestion")] impl SegmentIndexes`:
     - Add `pub(crate) fn custom_text_slice(&self) -> &[std::sync::Arc<BigramIndex>] { &self.custom_text }`.
     - Update `from_persisted` signature to:
       ```rust
       pub(crate) fn from_persisted(
           count: u32,
           fields: Vec<FieldSegment>,
           text: Option<std::sync::Arc<BigramIndex>>,
           custom_text: Vec<std::sync::Arc<BigramIndex>>,
       ) -> Self
       ```
2. Update `SegmentBuilder<'a>`:
   ```rust
   /// Temporary buffers shared by successive segments on one worker.
   pub(crate) struct SegmentBuilder<'a> {
       routes: super::walk::Routes<'a>,
       field_builders: Vec<FlatFieldBuilder>,
       text: Option<BigramBuilder>,
       fts_names: &'a [String],
       custom_text: Vec<BigramBuilder>,
       fts_scratch: String,
   }
   ```
   - In `SegmentBuilder::new(settings: &'a Settings)`:
     - `fts_names: &settings.fts_indexes`
     - `custom_text: (0..settings.fts_indexes.len()).map(|_| BigramBuilder::new()).collect()`
     - `fts_scratch: String::new()`
   - In `SegmentBuilder::start()`:
     - Reset every builder in `&mut self.custom_text`.
   - In `SegmentBuilder::empty_indexes()`:
     - Set `custom_text: Vec::new()`.
   - In `SegmentCheckpoint`:
     - Add `custom_bigrams: Vec<super::bigram::BigramCheckpoint>`.
     - Populate in `checkpoint()` via `self.custom_text.iter().map(BigramBuilder::checkpoint).collect()`.
     - Restore in `rollback()`: assert `self.custom_text.len() == cp.custom_bigrams.len()`, then zip and call `builder.rollback(bcp)`.
3. Add a focused helper on `SegmentBuilder` to feed custom FTS indexes for one record without allocations:
   ```rust
   fn feed_custom_fts(
       &mut self,
       batch: &mut SegmentIndexes,
       slot: u32,
       record: &dyn crate::Record,
       measure: bool,
   ) -> Result<(), Error> {
       assert_eq!(self.fts_names.len(), self.custom_text.len());
       if self.custom_text.is_empty() {
           return Ok(());
       }
       let start = measure.then(Instant::now);
       for (name, builder) in self.fts_names.iter().zip(self.custom_text.iter_mut()) {
           let mut emit = |span: &str| {
               builder.add_span(slot, span);
               Ok(std::ops::ControlFlow::Continue(()))
           };
           let mut sink = crate::FtsSink::new(&mut self.fts_scratch, &mut emit);
           record.read_fts(name, &mut sink)?;
           builder.finish_record(slot);
       }
       if let Some(start) = start {
           batch.fts_ns += start.elapsed().as_nanos();
       }
       Ok(())
   }
   ```
   - In `SegmentBuilder::add(...)`:
     - Assert `batch.custom_text.is_empty()`.
     - Capture `let slot = batch.count;`.
     - After `self.routes.add(...)` succeeds, call `self.feed_custom_fts(batch, slot, record, measure)?;`.
     - Then increment `batch.count += 1;`.
   - In `SegmentBuilder::add_file_record(...)`:
     - Assert `batch.custom_text.is_empty()`.
     - Inside `if record.is_raw_fallback()`: **do not** call `record.read_fts(...)`, only call `builder.finish_record(slot)` on each `builder` in `&mut self.custom_text` so slot alignment matches `batch.count`.
     - For normal records: after `self.routes.add(...)`, call `self.feed_custom_fts(batch, slot, record, false)?;`, then `batch.count += 1;`.
4. In `SegmentBuilder::seal_fields_and_text(...)` and `finish_with_workers(...)`:
   - Seal all `self.custom_text` builders into `Vec<Arc<BigramIndex>>` (calling `builder.finish(count)` for each) alongside `self.field_builders` and `self.text`.
   - Assert `batch.custom_text.len() == self.custom_text.len()` at the end of `finish_with_workers`.
5. In `SegmentIndexes::assemble(settings, segments, report)`:
   - Prepare `custom_texts: Vec<(String, TextIndex)>` from `settings.fts_indexes`, each preallocated with `Vec::with_capacity(segments.len())`.
   - For each `segment` in `segments`:
     - Assert `segment.custom_text.len() == custom_texts.len()`.
     - Push each `Arc<BigramIndex>` into its corresponding `TextIndex`.
   - After pushing optional `text.seal(count)` (for `auto_fts`), push `backend.seal_target(IndexTarget::Fts(name), count)` for each `(name, backend)` in `custom_texts`.
   - Note: Even when `segments` is empty (0 records), `assemble` still produces an `Index` entry with `IndexTarget::Fts(name)` and `covered_segments: 0, covered_slots: 0` so fail-fast planning distinguishes declared vs. undeclared indexes on empty collections.

#### 5B. `crates/core/src/storage/repack.rs`

1. In `repack(parts, count, workers)`:
   - Assert `part.index.custom_text_slice().len() == parts[0].index.custom_text_slice().len()` for every `part` in `&parts`.
   - Extract `repack_bigram(parts, count, workers, get: impl Fn(&SegmentIndexes) -> &BigramIndex + Sync) -> BigramIndex` from existing `repack_text`.
   - Repack `text` (if `parts[0].index.text_ref().is_some()`) using `repack_bigram(parts, count, workers, |idx| idx.text_ref().unwrap())`.
   - Repack each custom FTS index `i` in `0..custom_count` using `repack_bigram(parts, count, workers, |idx| idx.custom_text_slice()[i].as_ref())` into `custom_text: Vec<Arc<BigramIndex>>`.
   - Construct `SegmentIndexes::from_persisted(count, fields, text, custom_text)`.

#### 5C. `crates/core/src/ingestion/files/build.rs`

1. Update `spill_worker_limit`:
   - Replace `auto_fts: bool` parameter with `fts_count: usize`.
   - In `default_spill_workers`: pass `usize::from(settings.auto_fts) + settings.fts_indexes.len()`.
   - Compute:
     ```rust
     let fts_bytes = fts_count.saturating_mul(
         (4 * MIB).saturating_add((4 * MIB).saturating_mul(record_scale)),
     );
     let budget_per_cpu = if fts_count > 0 { 3 * MIB } else { MIB };
     ```
   - Update existing unit tests in `crates/core/src/ingestion/files/persist.test.rs` (lines 2870–2905) to pass `0` / `1` (and add a test for `fts_count > 1`).

---

### Step 6: Persistence & `FileIndex::open_with` (`persist_codec.rs`, `persist.rs`, `index_store.rs`, `ingestion/files/mod.rs`, `live.rs`)

#### 6A. `FileLoader::validate_custom_fts` (`crates/core/src/ingestion/files/mod.rs`, `live.rs`, `persist.rs`)

1. Add a default-`Ok(())` validation hook to `pub trait FileLoader`:
   ```rust
   /// Verify that this loader can populate and scan all declared custom FTS indexes
   /// (for example, that closure-based loaders such as `JsonLoader` have extractors attached).
   fn validate_custom_fts(&self, _fts_indexes: &[String]) -> Result<(), Error> {
       Ok(())
   }
   ```
2. Call `loader.validate_custom_fts(&settings.fts_indexes)` at all build/open entry points:
   - `LiveBuild::start` (`crates/core/src/ingestion/files/live.rs`, right after `validate_settings(&settings)?`).
   - `FileCollection::build_to_cache` / `stage_collection_to_cache` (`crates/core/src/ingestion/files/persist.rs`, right after `validate_settings(&settings)?`).
   - `open_collection_with_base` (`crates/core/src/ingestion/files/persist.rs`, right after `validate_settings(settings)`: map error to `OpenError::SchemaChanged`).

#### 6B. `crates/core/src/ingestion/files/persist_codec.rs`

1. Update `schema_hash(...)`:
   - Right after encoding `settings.fields` and before `loader.schema_fingerprint(&mut buf)`, append:
     ```rust
     push_u32(&mut buf, settings.fts_indexes.len() as u32);
     for name in &settings.fts_indexes {
         push_u32(&mut buf, name.len() as u32);
         buf.extend_from_slice(name.as_bytes());
     }
     push_u32(&mut buf, settings.loader_version.len() as u32);
     buf.extend_from_slice(settings.loader_version.as_bytes());
     ```
2. Add helpers for `manifest.bin` and `index.bin`:
   ```rust
   pub(super) fn encode_str(text: &str, out: &mut Vec<u8>) -> Result<(), Error> {
       push_u32(
           out,
           u32::try_from(text.len())
               .map_err(|_| Error::Storage("persisted string exceeds u32".into()))?,
       );
       out.extend_from_slice(text.as_bytes());
       Ok(())
   }

   pub(super) fn encode_fts_indexes(names: &[String], out: &mut Vec<u8>) -> Result<(), Error> {
       assert!(names.len() <= crate::FTS_INDEXES_MAX);
       push_u32(
           out,
           u32::try_from(names.len())
               .map_err(|_| Error::Storage("too many custom FTS indexes".into()))?,
       );
       for name in names {
           assert!(crate::is_valid_fts_index_name(name));
           encode_str(name, out)?;
       }
       Ok(())
   }

   pub(super) fn decode_fts_indexes(cursor: &mut Cursor<'_>) -> Result<Vec<String>, Error> {
       let count = cursor.read_u32()? as usize;
       if count > crate::FTS_INDEXES_MAX {
           return Err(Error::Storage("persisted custom FTS count exceeds limit".into()));
       }
       let mut names = Vec::with_capacity(count);
       for _ in 0..count {
           let name = cursor.read_str()?;
           if !crate::is_valid_fts_index_name(&name) || names.contains(&name) {
               return Err(Error::Storage("invalid or duplicate persisted FTS index name".into()));
           }
           names.push(name);
       }
       assert_eq!(names.len(), count);
       Ok(names)
   }
   ```

#### 6C. `crates/core/src/ingestion/files/persist.rs`

1. Bump format versions and update their `const _` assertions:
   - `const SEG_FORMAT_VERSION: u32 = 9;` (was `8`)
   - `const MANIFEST_FORMAT_VERSION: u32 = 13;` (was `12`)
2. **Segment format (`seg_<id>.idx` v9):**
   - In `serialize_segment(segment: &Segment)`:
     - Let `custom_text = segment.indexes.custom_text_slice();`.
     - Let `custom_fts_count = u32::try_from(custom_text.len()).map_err(|_| Error::Storage("too many custom FTS indexes".into()))?;`.
     - After `encode_segment_flags(segment, has_fts, &mut body)?`, write `push_u32(&mut body, custom_fts_count);`.
     - Compute `fts_dir_bytes`:
       ```rust
       let fts_tables = usize::from(has_fts) + custom_text.len();
       let fts_dir_bytes = fts_tables * 3 * (4 * 2 + 8 * 2);
       ```
     - After writing the optional `auto_fts` directory, loop over `custom_text` and call `write_fts_directory(channels, &mut blob_offset, &mut body);`.
     - After writing the optional `auto_fts` channel blobs, loop over `custom_text` and append `channels.adjacent().as_raw_bytes()`, `channels.skip_one().as_raw_bytes()`, `channels.codepoints().as_raw_bytes()`.
   - In `open_mapped_segment`, `read_segment_directories`, and `build_mapped_indexes`:
     - Right after `let targets = read_segment_targets(&mut cursor, flags)?;`, read:
       ```rust
       let custom_fts_count = cursor.read_u32()? as usize;
       if custom_fts_count != settings.fts_indexes.len() {
           return Err(Error::Storage("segment custom FTS count mismatch".into()));
       }
       ```
     - Update `read_segment_directories` to accept `custom_fts_count: usize` and return `(Vec<FieldDirEntry>, Option<[FtsDirEntry; 3]>, Vec<[FtsDirEntry; 3]>)` by reading `custom_fts_count` triplets of `FtsDirEntry` after the optional `auto_fts` triplet.
     - Extract a helper `load_bigram_index(backing: &SegmentBacking, dirs: [FtsDirEntry; 3], record_count: u32) -> Result<Arc<BigramIndex>, Error>` and use it for both `text` and each entry in `custom_fts_dirs`.
     - Pass `custom_text` to `SegmentIndexes::from_persisted(record_count, fields, text, custom_text)`.
3. **Manifest format (`manifest.bin` v13) — persist & verify `loader_version`:**
   - **Both** manifest writers MUST write `loader_version` right after `encode_seen_relations(..., &mut meta)?`:
     1. Heap writer `serialize_manifest` (line ~1165): pass `loader_version: &str` (from `&self.settings.loader_version`) and call `super::persist_codec::encode_str(loader_version, &mut meta)?;`.
     2. Streaming writer in `persist.rs` (line ~1753): call `super::persist_codec::encode_str(&settings.loader_version, &mut meta)?;`.
   - In `parse_manifest` (line ~1415):
     - Accept `expected_loader_version: &str` (from `settings.loader_version.as_str()`).
     - Right after decoding `seen_relations`, read `let loader_version = cursor.read_str().map_err(corrupt)?;`.
     - Explicitly verify `if loader_version != expected_loader_version { return Err(OpenError::SchemaChanged); }` (in addition to `schema_hash` verification in the header, providing pair-checked validation against hash collisions and explicit on-disk inspection).

#### 6D. `crates/core/src/ingestion/files/index_store.rs`

1. Bump `const INDEX_FORMAT_VERSION: u32 = 2;` (was `1`) and update the `const _` assertion.
2. In `encode_index_entry`: right after `encode_settings_fields(&entry.settings.fields, out)?;`, call:
   - `encode_fts_indexes(&entry.settings.fts_indexes, out)?;`
   - `encode_str(&entry.settings.loader_version, out)?;`
3. In `decode_index_entry`: right after `let fields = decode_settings_fields(cursor)?;`, call:
   - `let fts_indexes = decode_fts_indexes(cursor)?;`
   - `let loader_version = cursor.read_str()?;`
   - Construct `let settings = Settings { fields, auto_fts, fts_indexes, loader_version };` and call `crate::collection::validate_settings(&settings)?;`.
4. **Preserve loaders across `FileIndexCacheBuilder::finish()`:**
   - Add `loader: Arc<L>` to `StagedIndexEntry<L>` (parameterize `StagedIndexEntry` by `L`), keeping the `Arc<L>` already created in `add_collection` (line 477) instead of dropping it.
   - In `FileIndexCacheBuilder::finish()`, open each promoted collection directly via `open_collection_with_base(entry.loader, &entry.settings, self.options, &self.collections_dir.join(&entry.subdir), &entry.source_dir, true, self.cache_options)` and assemble the `FileIndex<L>` — preserving runtime closures attached to `JsonLoader`!
5. **Add `FileIndex::open_with` and delegate `FileIndex::open` to it:**
   ```rust
   /// Synchronously open a persisted multi-collection index, invoking `configure` for each
   /// collection before mapping its segments. Callers use `configure` to re-attach runtime
   /// callbacks (such as `JsonLoader::custom_fts`) and/or set expected `settings.loader_version`.
   pub fn open_with(
       index_dir: impl AsRef<Path>,
       options: BuildOptions,
       cache_options: CacheOptions,
       mut configure: impl FnMut(&str, L, &mut Settings) -> Result<L, Error>,
   ) -> Result<Self, OpenError>
   ```
   - Inside the entry loop (lines 662–683):
     - Decode `loader` via `L::decode_config(source_dir.clone(), &entry.loader_meta)`.
     - Make `let mut settings = entry.settings;`.
     - Call `let loader = configure(&entry.name, loader, &mut settings).map_err(|_| OpenError::SchemaChanged)?;`.
     - Check `if loader.path_order() != entry.path_order { return Err(OpenError::SchemaChanged); }`.
     - Call `open_collection_with_base(Arc::new(loader), &settings, options, &col_dir, &source_dir, true, cache_options)?` (which validates `settings`, checks `loader.validate_custom_fts(&settings.fts_indexes)`, and verifies `manifest.bin` `schema_hash` + `loader_version`).
   - Implement `FileIndex::open` as:
     ```rust
     pub fn open(
         index_dir: impl AsRef<Path>,
         options: BuildOptions,
         cache_options: CacheOptions,
     ) -> Result<Self, OpenError> {
         Self::open_with(index_dir, options, cache_options, |_, loader, _| Ok(loader))
     }
     ```

---

### Step 7: Query AST & Parser (`crates/core/src/query/mod.rs`, `crates/core/src/query/parser.rs`)

#### 7A. `crates/core/src/query/mod.rs`

1. Update `Term::Fts` and `Term::FtsRegex`:

```rust
    FtsRegex {
        pattern: String,
        #[serde(default)]
        flags: RegexFlags,
        #[serde(default)]
        index: Option<String>,
    },
    Fts {
        needle: String,
        case: CaseSensitivity,
        #[serde(default)]
        index: Option<String>,
    },
```

2. Update `Term::owned_filter_term` to preserve `index: index.clone()` on both `Fts` and `FtsRegex`.
3. Update `Query::with_fts` and add `Query::with_fts_regex`:

```rust
    /// Append an FTS term to the conjunction. Pass `None` for the default whole-record index
    /// or `Some(name)` for a declared custom FTS index.
    pub fn with_fts(
        mut self,
        needle: impl Into<String>,
        case: CaseSensitivity,
        index: Option<&str>,
    ) -> Self {
        self.terms.push(Term::Fts {
            needle: needle.into(),
            case,
            index: index.map(str::to_owned),
        });
        self
    }

    /// Append an FTS regex term to the conjunction. Pass `None` for the default whole-record
    /// index or `Some(name)` for a declared custom FTS index.
    pub fn with_fts_regex(
        mut self,
        pattern: impl Into<String>,
        flags: RegexFlags,
        index: Option<&str>,
    ) -> Self {
        self.terms.push(Term::FtsRegex {
            pattern: pattern.into(),
            flags,
            index: index.map(str::to_owned),
        });
        self
    }
```

4. Re-export `TextScratch` from `crates/core/src/query/mod.rs` and `crates/core/src/lib.rs`.

#### 7B. `crates/core/src/query/parser.rs`

1. Update `Parser::fts_leaf(&mut self, index: Option<String>) -> Result<Term<'a>, Error>` and `Parser::regex(&mut self, index: Option<String>) -> Result<Term<'a>, Error>` to populate `index` on `Term::Fts` and `Term::FtsRegex`.
2. In `Parser::atom(&mut self, depth: usize)`:
   - Keep `if self.eat("/") { return self.regex(None); }` and `if self.rest().starts_with(['"', '\'']) { return self.fts_leaf(None); }`.
   - **Before** calling `self.target()`, check for `index_name:"Term"[:i|:insensitive]` or `index_name:/pattern/[ims]`:
     ```rust
     if let Some(term) = self.try_named_fts()? {
         return Ok(term);
     }
     ```
   - Implement `try_named_fts`:
     ```rust
     fn try_named_fts(&mut self) -> Result<Option<Term<'a>>, Error> {
         let name = self.word();
         let Some(after) = self.rest().get(name.len()..).and_then(|s| s.strip_prefix(':')) else {
             return Ok(None);
         };
         let is_quote = after.starts_with(['"', '\'']);
         let is_regex = after.starts_with('/');
         if !is_quote && !is_regex {
             return Ok(None);
         }
         if !crate::is_valid_fts_index_name(name) {
             return Err(self.error("invalid FTS index name"));
         }
         let index = Some(name.to_owned());
         self.pos += name.len() + 1; // Consume `<name>:`.
         if is_quote {
             return self.fts_leaf(index).map(Some);
         }
         assert!(self.eat("/"));
         self.regex(index).map(Some)
     }
     ```

---

### Step 8: Binding, `TextScratch`, Planning, Execution, Evidence & `helpers::scan_fts`

#### 8A. `crates/core/src/query/text.rs`

1. Define `TextScratch`:
   ```rust
   /// Reusable per-worker buffers for Unicode case folding and custom FTS formatting.
   #[derive(Default, Debug)]
   pub struct TextScratch {
       pub(crate) fold: String,
       pub(crate) format: String,
   }
   ```
2. Add `pub(crate) index: Option<&'query str>` to `Needle<'query>`:
   - `Needle::new(literal: &'query str, case: CaseSensitivity, index: Option<&'query str>) -> Result<Self, Error>`
   - Update `Needle::matches(&self, record: &dyn Record, scratch: &mut TextScratch) -> Result<bool, Error>`:
     ```rust
     pub(crate) fn matches(
         &self,
         record: &dyn Record,
         scratch: &mut TextScratch,
     ) -> Result<bool, Error> {
         let fold = &mut scratch.fold;
         let mut check = |span: &str| match self.case {
             CaseSensitivity::Sensitive => span.contains(self.literal),
             CaseSensitivity::Insensitive => {
                 fold_into(span, fold);
                 fold.contains(self.folded())
             }
         };
         match self.index {
             None => any_span(record, 0, &mut check),
             Some(index) => {
                 let mut found = false;
                 let mut emit = |span: &str| {
                     if check(span) {
                         found = true;
                         return Ok(std::ops::ControlFlow::Break(()));
                     }
                     Ok(std::ops::ControlFlow::Continue(()))
                 };
                 let mut sink = crate::FtsSink::new(&mut scratch.format, &mut emit);
                 record.read_fts(index, &mut sink)?;
                 Ok(found)
             }
         }
     }
     ```

#### 8B. `crates/core/src/query/term.rs`

1. Update `BoundTerm<'query>`:
   ```rust
   pub(crate) enum BoundTerm<'query> {
       Regex {
           regex: std::sync::Arc<super::regex::CompiledRegex>,
           index: Option<&'query str>,
       },
       Predicate(super::predicate::Predicate<'query>),
       Fts(Needle<'query>),
   }
   ```
2. Add `pub(crate) fn fts_index(&self) -> Option<&'query str>` on `BoundTerm<'query>`.
3. Update `BoundTerm::bind_with`:
   - `Term::FtsRegex { pattern, flags, index }` → `Self::Regex { regex: Arc::new(CompiledRegex::new(pattern, *flags)?), index: index.as_deref() }`
   - `Term::Fts { needle, case, index }` → `Self::Fts(Needle::new(needle, *case, index.as_deref())?)`
4. Update `BoundTerm::matches(&self, record: &dyn Record, scratch: &mut super::TextScratch) -> Result<bool, Error>`:
   - `Self::Predicate(p)` → `p.matches(record, &mut scratch.fold)`
   - `Self::Fts(needle)` → `needle.matches(record, scratch)`
   - `Self::Regex { regex, index: None }` → `crate::model::record::any_span(record, 0, &mut |s| regex.matcher.is_match(s))`
   - `Self::Regex { regex, index: Some(index) }` →
     ```rust
     let mut found = false;
     let mut emit = |span: &str| {
         if regex.matcher.is_match(span) {
             found = true;
             return Ok(std::ops::ControlFlow::Break(()));
         }
         Ok(std::ops::ControlFlow::Continue(()))
     };
     let mut sink = crate::FtsSink::new(&mut scratch.format, &mut emit);
     record.read_fts(index, &mut sink)?;
     Ok(found)
     ```

#### 8C. `crates/core/src/query/plan.rs`

1. In `plan_indexes(...)`, fail fast before planning if any term references an undeclared custom FTS index:
   ```rust
   for predicate in &bindings.terms {
       if let Some(name) = predicate.fts_index() {
           let exists = indexes
               .iter()
               .any(|idx| matches!(&idx.info.target, IndexTarget::Fts(target) if target == name));
           if !exists {
               return Err(Error::UnknownFtsIndex(name.to_owned()));
           }
       }
   }
   ```
2. In `choose_access(indexes, term)`:
   - `(IndexTarget::Field(field), BoundTerm::Predicate(p)) => field == p.path`
   - `(IndexTarget::WholeRecord, BoundTerm::Regex { index: None, .. } | BoundTerm::Fts(crate::query::text::Needle { index: None, .. })) => true`
   - `(IndexTarget::Fts(target), BoundTerm::Regex { index: Some(name), .. } | BoundTerm::Fts(crate::query::text::Needle { index: Some(name), .. })) => target == name`
   - Keep the field-predicate fallback (`lines 460–469`) strictly restricted to `index.info.target == IndexTarget::WholeRecord` — **never** fall back field predicates onto `IndexTarget::Fts(_)`.

#### 8D. `crates/core/src/query/execute.rs` & `crates/core/src/query/evidence.rs`

- In `execute.rs`: replace the scan-loop `String` buffer with `TextScratch::default()` and pass `&mut scratch` to `verify` / `predicate.matches(...)`.
- In `evidence.rs`:
  - Change `scratch: String` to `scratch: super::TextScratch`.
  - In the FTS/regex leaf handler (`lines 286–334`): if `leaf.fts_index().is_some()`, return `leaf.matches(row.data, &mut self.scratch)` directly without calling `walk(row.data, ...)` (accurate match truth, no fabricated canonical field spans).
  - For default FTS (`leaf.fts_index().is_none()`), keep existing `walk` behavior (updating `BoundTerm::Regex { regex: r, .. }`).
  - Pass `&mut self.scratch.fold` in `predicate(...)`.

#### 8E. `helpers::scan_fts` (`crates/core/src/helpers/scan.rs`, `crates/core/src/helpers/mod.rs`)

Add and re-export `scan_fts`:

```rust
/// Verify a custom FTS index on `record` via [`crate::Record::read_fts`] using reusable
/// `fold` and `format` scratch buffers (zero per-record heap allocations, short-circuits on
/// first match).
pub fn scan_fts(
    record: &dyn crate::Record,
    index: &str,
    finder: &TextFinder,
    fold: &mut String,
    format: &mut String,
) -> Result<bool, Error> {
    assert!(!index.is_empty());
    let mut found = false;
    let mut emit = |span: &str| {
        if scan_str(finder, span, fold) {
            found = true;
            return Ok(std::ops::ControlFlow::Break(()));
        }
        Ok(std::ops::ControlFlow::Continue(()))
    };
    let mut sink = crate::FtsSink::new(format, &mut emit);
    record.read_fts(index, &mut sink)?;
    Ok(found)
}
```

---

### Step 9: Candidate Scanning (`file_filter.rs`, `scan.rs`, `ingestion/files/mod.rs`, `relation_cache.rs`, `raw_text_loader.rs`)

1. **`crates/core/src/query/file_filter.rs`:**
   - In `FileFilter::bindings`:
     ```rust
     Term::FtsRegex { index, .. } => {
         let regex = finders[out.len()]
             .as_ref()
             .and_then(TextFinder::compiled)
             .expect("planned regex");
         out.push(BoundTerm::Regex {
             regex: regex.clone(),
             index: index.as_deref(),
         });
     }
     ```
   - In `build_finders`: `BoundTerm::Regex { regex, .. } => Ok(Some(TextFinder::regex(regex.clone())))`.
   - On `ScanQuery<'_>` (keep `&self`, **not** `&mut self`, so loaders can borrow `&query.hit().path` into their decoded `Record` without cloning!):
     ```rust
     /// Evaluate all remaining conditions on this decoded record and extract a key if it matches.
     /// Verifies default FTS via `Record::read` and custom FTS via `Record::read_fts`.
     pub fn evaluate(
         &self,
         row: &dyn Record,
         scratch: &mut super::TextScratch,
     ) -> Result<ScanResult, Error> {
         self.evaluate_terms(row, |i| self.matches(i, row, scratch))
     }

     /// Use a loader-specific text scanner over the same decoded record.
     ///
     /// `index` is `None` for the default whole-record FTS index or `Some(name)` for a custom
     /// FTS index (borrowed from the query without copying). `fold` is a reusable scratch buffer
     /// for `scan_str`/`scan_bytes`, leaving the loader's own `Self::Scratch` unborrowed for any
     /// custom formatting buffer.
     pub fn evaluate_with_text(
         &self,
         row: &dyn Record,
         fold: &mut String,
         mut text: impl FnMut(Option<&str>, &TextFinder, &mut String) -> Result<bool, Error>,
     ) -> Result<ScanResult, Error> {
         self.evaluate_terms(row, |i| match &self.filter.finders[i] {
             Some(f) => text(self.bindings[i].fts_index(), f, fold),
             None => self.matches_non_text(i, row, fold),
         })
     }
     ```
   - Split `matches` into `matches_non_text(&self, i, row, fold: &mut String)` (asserts `self.filter.finders[i].is_none()`) and `matches(&self, i, row, scratch: &mut TextScratch)`.
   - Update `matches_non_columns` and `matches_with_columns` to take `scratch: &mut super::TextScratch`.
2. **`crates/core/src/ingestion/files/mod.rs`:** default `FileLoader::scan` uses `let mut text = crate::TextScratch::default();`.
3. **`crates/core/src/ingestion/files/scan.rs`:** replace `raw_fold: String` with `raw_scratch: TextScratch`.
4. **`crates/core/src/query/relation_cache.rs`:** replace `scratch: String` at the two `ScanQuery` call sites with `TextScratch::default()`.
5. **`crates/core/src/helpers/raw_text_loader.rs`:** change `type Scratch = crate::TextScratch;`.

---

### Step 10: `JsonLoader::custom_fts` & `JsonLoader::loader_version` (`crates/loader-json/src/lib.rs`)

1. Define extractor alias and add optional map to `JsonLoader`:
   ```rust
   type CustomFtsExtractor =
       dyn Fn(&dyn Record, &mut obj_core::FtsSink<'_>) -> Result<(), Error> + Send + Sync;
   ```
   - Add field `custom_fts: Option<Arc<BTreeMap<String, Arc<CustomFtsExtractor>>>>` on `JsonLoader` (initialized to `None` in `JsonLoader::new` — zero allocation when unused!).
   - Add `format: String` field on `JsonScratch` (`#[derive(Default)]`).
2. Add builder methods on `JsonLoader`:
   ```rust
   /// Set the loader version string persisted in the index manifest for cache invalidation.
   pub fn loader_version(mut self, version: impl Into<String>) -> Self {
       self.settings = self.settings.loader_version(version);
       self
   }

   /// Register a custom FTS extractor under `name` AND add `name` to `self.settings.fts_indexes`.
   ///
   /// The callback receives the already-parsed `&dyn Record` (zero re-parsing) and a reusable
   /// `FtsSink` (zero per-record heap allocations).
   pub fn custom_fts(
       mut self,
       name: impl Into<String>,
       extractor: impl Fn(&dyn Record, &mut obj_core::FtsSink<'_>) -> Result<(), Error>
           + Send
           + Sync
           + 'static,
   ) -> Result<Self, Error> {
       let name = name.into();
       if !obj_core::is_valid_fts_index_name(&name) {
           return Err(Error::InvalidFtsIndex(name));
       }
       let map = Arc::make_mut(self.custom_fts.get_or_insert_with(Default::default));
       if map.contains_key(&name) {
           return Err(Error::DuplicateFtsIndex(name));
       }
       if map.len() >= obj_core::FTS_INDEXES_MAX {
           return Err(Error::InvalidFtsIndex(format!(
               "cannot declare more than {} custom FTS indexes",
               obj_core::FTS_INDEXES_MAX
           )));
       }
       map.insert(name.clone(), Arc::new(extractor));
       self.settings = self.settings.fts_index(name);
       Ok(self)
   }
   ```
3. Add a zero-cost borrowed wrapper `JsonRecord<'a, R>`:
   ```rust
   /// Zero-cost borrowed wrapper pairing a parsed JSON record with optional custom FTS extractors.
   struct JsonRecord<'a, R> {
       inner: &'a R,
       custom_fts: Option<&'a BTreeMap<String, Arc<CustomFtsExtractor>>>,
   }

   impl<R: Record> Record for JsonRecord<'_, R> {
       fn read(&self, emit: &mut obj_core::Visitor<'_>) -> Result<(), Error> {
           self.inner.read(emit)
       }

       fn read_fts(&self, index: &str, sink: &mut obj_core::FtsSink<'_>) -> Result<(), Error> {
           if let Some(extractors) = self.custom_fts
               && let Some(extractor) = extractors.get(index)
           {
               return extractor(self.inner, sink);
           }
           Ok(())
       }
   }
   ```
4. Wire `JsonRecord` and `validate_custom_fts` into `impl FileLoader for JsonLoader`:
   - `validate_custom_fts(&self, fts_indexes: &[String]) -> Result<(), Error>`:
     ```rust
     fn validate_custom_fts(&self, fts_indexes: &[String]) -> Result<(), Error> {
         for name in fts_indexes {
             let registered = self
                 .custom_fts
                 .as_ref()
                 .is_some_and(|map| map.contains_key(name));
             if !registered {
                 return Err(Error::UnknownFtsIndex(name.clone()));
             }
         }
         Ok(())
     }
     ```
   - `records` and `inline_records`: wrap `&row` in `JsonRecord { inner: &row, custom_fts: self.custom_fts.as_deref() }` and pass `&wrapped` to `emit`.
   - `decode`: wrap `&row` (both `Spans` and `SonicRecord` branches) in `JsonRecord` and pass `&wrapped` to `emit` (so `MatchEvidence` and `relation_cache` also see custom FTS!).
   - `scan`:
     - Parse ONCE into `Spans` or `SonicRecord`, wrap in `JsonRecord`, and pass `&wrapped` to `query.evaluate_with_text(&wrapped, &mut scratch.fold, |index, finder, fold| ...)`:
       ```rust
       match index {
           None => row.matches(finder, fold), // or scan::matches(finder, &row, fold)
           Some(name) => obj_core::helpers::scan_fts(
               &wrapped,
               name,
               finder,
               fold,
               &mut scratch.format,
           ),
       }
       ```
     - Note: `scratch.spans`/`scratch.layout`, `scratch.fold`, and `scratch.format` are disjoint fields of `JsonScratch`, so Rust allows borrowing all three simultaneously with zero clones, zero copies, zero double parsing, and zero per-record allocations!

---

### Step 11: Downstream Workspace Updates (Mechanical)

1. **`crates/cli/src/runner.rs`:**
   - Update `regex_term` (line 261) and `build_query` (line 300) to set `index: None`.
   - In `build_query` (line 291), restrict standalone CLI case-sensitivity override to `Term::Fts { case, index: None, .. }`.
2. **`crates/cli/src/config.rs`:**
   - Add `fts_indexes: Vec::new()` and `loader_version: String::new()` (or `..Settings::default()`) to both `Settings { ... }` literals (lines 197 and 232).
3. **`crates/cli/src/tui/app.rs`:**
   - Handle `IndexTarget::Fts(name)` in `format_index_target` (line 1998).
4. **`crates/core/examples/bench_file_ingestion.rs`:**
   - Update `evaluate_with_text` closure (line 96) to `|index, finder, buf| match index { None => scan_bytes(finder, bytes, buf), Some(_) => Ok(false) }`.
5. **Existing test files, doctests, & examples:**
   - Update struct literals of `Settings { fields, auto_fts }` → add `..Settings::default()`.
   - Update `Term::Fts { needle, case }` / `Term::FtsRegex { pattern, flags }` literals → add `index: None`.
   - Update `Query::with_fts` calls → add `None` as third argument.
   - Update test loaders calling `query.evaluate(&row, scratch)` → use `type Scratch = TextScratch` (or `TextScratch::default()`).
   - Update `crates/core/src/query/diagnostics.test.rs` (`IndexTarget::Fts(_)` arm) and `crates/core/src/lib.rs` doctest.

---

## 3. Required Tests (in Separate `*.test.rs` Files)

Add focused, exhaustive tests covering both positive and negative cases:

1. **Settings, Name Validation & `loader_version` (`crates/core/src/model/model.test.rs` / `crates/core/src/query/fts.test.rs`):**
   - Valid names (`"a"`, `"title_norm"`, `"meta-2"`, `"_internal"`), builder deduplication preserving order, Serde default (`fts_indexes: []`, `loader_version: ""`).
   - Invalid names rejected by `Collection::build`, `FileCollection::build`, `FileCollection::build_to_cache`, `FileCollection::open`: `""`, length `> 64`, `"1abc"`, `"-abc"`, `"a.b"`, `"a:b"`, `"a/b"`, `"a b"`, non-ASCII.
   - Count `> 32` rejected (`Error::InvalidFtsIndex`); duplicate names in manually constructed `Settings` rejected (`Error::DuplicateFtsIndex`).
   - `Settings::loader_version` accepts empty, short, and long arbitrary UTF-8 strings (e.g. > 500 bytes with Unicode/JSON/semver content).

2. **Query Parser (`crates/core/src/query/filter.test.rs` & `crates/core/src/query/regex.test.rs`):**
   - `title:"Faust"`, `title:"Faust":i`, `title:"Faust":insensitive`, `title:'Faust'`, `title:/Goethe|Schiller/ims`.
   - Composed queries: `year >= 1800 && !(title:"Faust":i || authors:"Goethe") SORT BY year DESC`.
   - Non-ambiguity with `title:lower = "faust"`, `title:exists = true`, `title:null = false`, `title:length > 3`, `@file.name:null`.
   - Invalid syntax rejected: `bad.name:"Faust"`, `title:""` (`Error::EmptyNeedle`), `title:"Faust":bad`.

3. **In-Memory `Collection` & `helpers::scan_fts` (`crates/core/src/query/fts.test.rs`):**
   - Custom `Record` implementing `read_fts` with two custom indexes:
     - `"titles"` emitting only borrowed `self.title` via `sink.emit(...)`.
     - `"ascii_folded"` formatting diacritics/punctuation into `sink.buffer()` + `sink.emit_buffer()`.
   - Verify with both `auto_fts: true` and `auto_fts: false`, and across multiple segments (`Collection::build_segmented`).
   - Verify strict isolation: default FTS does not match custom-only formatted text; custom FTS does not match excluded fields; field predicates (`body ~ "muller"`) never route to `IndexTarget::Fts(_)` (verified via `explain()`).
   - Verify single-codepoint case-sensitive exact lookup (`AccessRoute::Exact`), multi-char sensitive/insensitive (`AccessRoute::Candidates`), regex lookup (`ascii_folded:/.../i`), and `Query::with_fts` / `Query::with_fts_regex`.
   - Verify fail-fast `Error::UnknownFtsIndex("missing")` on `query()` and `explain()` for both `Term::Fts` and `Term::FtsRegex`, on both non-empty and empty (`0`-record) collections.
   - Verify `MatchEvidence` returns accurate matches for queries combining field predicates + custom FTS without emitting bogus canonical `FieldMatch` spans.
   - Unit-test `helpers::scan_fts` for sensitive literal, insensitive literal, regex, empty custom FTS, and short-circuiting on first matching span.

4. **`FileCollection`, Custom `FileLoader`, Persistence, Repack & `loader_version` (`crates/core/src/ingestion/files/persist.test.rs` & `crates/core/src/ingestion/files/files.test.rs`):**
   - Default `FileLoader::scan` path (only `Record::read_fts` + `decode`).
   - Custom `FileLoader::scan` path using `ScanQuery::evaluate_with_text`:
     - Verify callback receives `None` for default FTS and `Some("my_index")` for custom FTS.
     - Add atomic counters for `file_reads` and `parses`; run `year >= 1800 && "body_word" && custom_norm:"normalized_word":i SORT BY year` and assert **at most 1 file read and 1 parse per scanned candidate**.
   - Persistence round-trip: `build_to_cache` and `save` + `open` (`use_mmap: true` and `false`, `verify_segment_checksums: true`), verifying `IndexTarget::Fts(name)` in `indexes()`.
   - Schema invalidation (`OpenError::SchemaChanged`):
     - Changing `fts_indexes` (added, removed, renamed, reordered).
     - Changing `loader_version` (including empty → non-empty, non-empty → different long string, non-empty → empty) on both `FileCollection::open` and `FileIndex::open_with`.
   - Compaction & delta refresh: `delete_by_id` / `remove_file` + `refresh()` + `compact()` (exercising `repack::repack` on custom FTS indexes).
   - Raw fallback coexistence: malformed file (`is_raw_fallback() == true`) in the same segment preserves custom FTS slot alignment and does not match custom FTS queries.

5. **`JsonLoader::custom_fts` & `JsonIndex::open_with` (`crates/loader-json/src/loader.test.rs` & `crates/loader-json/src/index.test.rs`):**
   - `JsonLoader::custom_fts` extracting a subset of fields and combining/formatting multiple JSON fields (using `Path::visit` + `sink.buffer()` / `sink.emit_buffer()`), queried via `index_name:"..."`, `index_name:"...":i`, `index_name:/.../i`, and `Query::with_fts`.
   - Reject invalid/duplicate custom FTS names on `JsonLoader::custom_fts`, and reject `JsonLoader` built/opened with undeclared extractors (`Error::UnknownFtsIndex` on build, `OpenError::SchemaChanged` on open).
   - `JsonLoader::loader_version`: `build_to_cache` + `open` succeeds with same version, returns `OpenError::SchemaChanged` when version changes.
   - `JsonIndex` (`FileIndex<JsonLoader>`):
     - `FileIndexCacheBuilder::add_collection` + `finish()` preserves `JsonLoader::custom_fts` closures and queries succeed immediately.
     - `JsonIndex::save` + `JsonIndex::open_with` re-attaching closures works (and changing `settings.loader_version` in the `open_with` callback returns `OpenError::SchemaChanged`).
     - Plain `JsonIndex::open` on a saved `JsonIndex` containing custom FTS indexes fails fast with `OpenError::SchemaChanged`.

---

## 4. Verification & Benchmark Checklist

Before declaring completion (in the integration worktree):

1. `cargo fmt --check`
2. `cargo clippy --workspace --all-targets --all-features -- -D warnings`
3. `cargo test --workspace --all-features`
4. `cargo test --workspace` (default features, without `file-ingestion`)
5. Run existing benchmark (`cargo run --release --features file-ingestion --example bench_file_ingestion`) on both base revision `6f6b837c17` and the integration branch to confirm zero performance or allocation regression when `fts_indexes` is empty.


## Implementation report

Completed 2026-12-04 on `integration/custom-fts-indexes` from `6f6b837c17`. The implementation head is `74eff02096`.

Named literal and regex searches accept a borrowed index selector at verification time. Each segment stores one ordered set of bigram channels per declared name. Rollback, raw fallback, refresh and repack preserve slot alignment. The JSON loader runs registered extractors on its decoded record and reuses formatting scratch. Default file scans also share folding and formatting buffers across candidates. Deferred related-column comparisons retain the truth of named terms evaluated on the original record.

Cache formats are segment v9, manifest v13 and multi-collection index v2. Both manifest writers record the loader version. Cache reopening validates the schema, and `FileIndex::open_with` can reattach extractors. Staged builds retain their original loader. Existing caches require rebuilding.

Implementation commits and branches

- Integration commits `546fb8c503`, `daaafed655`, `7c4b3e7140` and `2bd051c16d` implemented the public APIs, record forwarding, JSON adapters, scan scratch, downstream changes and tests.
- `task/custom-fts-indexes/storage` contributed `7e46e306da` and `bd4a3046fe` for storage, repack, spill limits and scan instrumentation.
- `task/custom-fts-indexes/persistence` contributed `7b10af9210` for on-disk formats, staged builds and cache reopening.
- `task/custom-fts-indexes/query` contributed `bd8d895272` and `74eff02096` for parsing, planning, verification, evidence and deferred relation comparisons.

Validation

- `cargo fmt --check` passed.
- `cargo clippy --workspace --all-targets --all-features -- -D warnings` passed.
- `cargo test --workspace --all-features` passed 504 tests and doctests.
- `cargo test --workspace` passed 497 tests and doctests.
- `cargo test -p obj-core --no-default-features` passed 193 tests and doctests.

The standalone core run also exercises the build without file ingestion. The workspace enables that feature through its downstream crates. The standalone run retains the base revision’s unused `Slots` test import warning.

Benchmark

Ran `cargo run --release --features file-ingestion --example bench_file_ingestion` on both revisions with empty custom index lists, on Linux x86_64, AMD Ryzen 7 5700G, rustc 1.100.1. The fixture contains 4,096 records of 64 bytes, packed into one file or distributed across individual files. Separate base and integration release binaries ran in six alternating pairs. Each configuration supplied three measured samples per run after warmup. The benchmark verified hit totals, bytes read, file-open behavior and payload reuse.

Medians below show base → integration. Durations are microseconds. Allocation counts are calls measured by the benchmark allocator.

| Input | Workers | Operation | Time (µs) | Allocations |
| --- | ---: | --- | ---: | ---: |
| Packed | 1 | Build | 3124 → 2612.5 | 4303 → 4303 |
| Packed | 1 | Scan locators | 1577 → 1550.5 | 133 → 133 |
| Packed | 1 | Scan with bytes | 1804.5 → 1748.5 | 161 → 161 |
| Packed | 1 | Deliver all bytes | 892 → 898 | 89 → 89 |
| Packed | 4 | Build | 2587.5 → 2661 | 4317 → 4317 |
| Packed | 4 | Scan locators | 675.5 → 652 | 192 → 189 |
| Packed | 4 | Scan with bytes | 900 → 934.5 | 277.5 → 277.5 |
| Packed | 4 | Deliver all bytes | 888 → 891 | 89 → 89 |
| Individual | 1 | Build | 26987.5 → 26043 | 20925 → 20925 |
| Individual | 1 | Scan locators | 22607.5 → 22599.5 | 133 → 133 |
| Individual | 1 | Scan with bytes | 22966.5 → 22799.5 | 161 → 161 |
| Individual | 1 | Deliver all bytes | 21949.5 → 21374.5 | 89 → 89 |
| Individual | 4 | Build | 8323 → 8510.5 | 21477 → 21478 |
| Individual | 4 | Scan locators | 6007 → 6157 | 193 → 192.5 |
| Individual | 4 | Scan with bytes | 6421 → 6294 | 280 → 280 |
| Individual | 4 | Deliver all bytes | 21819 → 21758.5 | 89 → 89 |

Timings are wall-clock observations on a shared host. Four-worker allocation counts vary across runs with scheduling.

The integration worktree is `/home/simon/source/obj-integration-custom-fts-indexes` and is retained for merge review. All three subordinate worktrees were removed after their commits were integrated and pushed.

### Post-review fixes (`48bfd0fa55`)

- Reconciled `JsonLoader::loader_version(...)` and exact-set `validate_custom_fts(...)` in `FileIndex::open_with`, preserved registered custom FTS names across `JsonLoader::settings(...)`, and added `OpenError::InvalidSettings(String)` so invalid settings and `configure` errors are not swallowed as `OpenError::SchemaChanged`.
- Parallelized custom FTS sealing in `SegmentBuilder::seal_fields_and_text_parallel` and multi-index custom FTS repacking in `repack.rs`.
- Hoisted `FileFilter::bindings` / `local_bindings` and `truth` reuse once per worker in `eval_column_ordinals_parallel` (`scan.rs` / `relation_cache.rs`).
- Unified scan scratch APIs (`TextScratch::{fold_mut, format_mut, split_mut}`, `ScanQuery::take_scratch`, `ScanQuery::evaluate_with_text` and `helpers::scan_fts` taking `&mut TextScratch`), added `Records::with_fts_reader`, and tightened TigerStyle assertions, checked `u32` casts, and `serialize_segment` splitting.
- Re-validated with `cargo fmt --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo test --workspace --all-features`, `cargo test -p obj-core --no-default-features`, and `bench_file_ingestion` (identical allocation counts: 4,303 packed 1w build, 133/161/89 query).
