# Task: Multi-Tagged Records, Per-Segment Tag Meta-Index, Unrestricted Byte Ranges, `JsonLoader` Sub-Records, Musenalm Example, & TUI Tag Selection

- **Task ID:** `record-tags`
- **Target Integration Branch:** `integration/record-tags`
- **Target Integration Worktree:** `../obj-integration-record-tags`
- **Base Revision:** `04e60b2d8b` (`main`)
- **Status:** Specification locked — pending explicit user authorization to implement

---

## 0. Mandatory Workflow & Style Guardrails

Read and follow these rules before writing any code:

1. **Workflow ([`docs/ai/README.md`](../README.md)):**
   - Do **not** touch [`docs/human/`](../../human/) under any circumstance.
   - Keep the original checkout `/home/simon/source/obj` on `main`. Perform all implementation, testing, benchmarking, and commits inside `/home/simon/source/obj-integration-record-tags` on branch `integration/record-tags` (or subordinate `task/record-tags/<subtask>` worktrees merged into `integration/record-tags`).
   - Copy this specification to `docs/ai/current/record-tags.md` in the original checkout on start, maintain `# MEMORY` there, and never commit `docs/ai/current/`.
   - Push immediately after every commit on every branch and confirm push success before continuing.
   - Never commit to, merge into, or push to `main` or `master`.
2. **Coding style ([`docs/human/coding_style.md`](../../human/coding_style.md) & [`docs/human/TIGER_STYLE.md`](../../human/TIGER_STYLE.md)):**
   - **No backwards compatibility required.** Do not preserve legacy wire formats or deprecated wrapper APIs. Bump `SEG_FORMAT_VERSION` (`9 -> 10`) and `JSON_LOADER_CONFIG_VERSION` (`3 -> 4`) cleanly.
   - Comment **every** new struct and **every** non-obvious invariant or gotcha.
   - Keep functions `<= 70` lines; split cleanly into small helpers.
   - Average `>= 2` assertions per function. Split compound assertions (`assert!(a); assert!(b);`, never `assert!(a && b)`).
   - Pair assertions across encode/decode, build/repack, and ingest/query boundaries.
   - Put all unit and integration tests in separate `*.test.rs` files — **never** write inline `#[cfg(test)] mod tests { ... }` blocks inside production `.rs` files.
3. **Do not improvise:** Every public type name, method signature, error variant, wire layout, CLI flag, JSON config key, and TUI keybinding is locked below. Implement them verbatim.

---

## 1. Objective & Locked Architectural Decisions

### Problem Solved
Structured data files frequently contain both a top-level record and embedded substructures that users want to search, sort, paginate, and facet independently (e.g., Musenalm `entries` containing embedded `items[]` and `agents[]`), or multiple overlapping/identical-range projections of the same source file. Previously, `obj` could emit multiple records per file into one `FileCollection`, but:
- records had no lightweight classification/tag metadata or tag index (forcing callers to pollute document schemas or pay full scans),
- identical `(start, end)` byte ranges within a file were rejected (`Error::InvalidRecordRange`),
- `JsonLoader` always emitted exactly one untagged record per file, and
- the TUI `Ctrl+O` picker could only scope by collection, not by tag.

### Locked Decisions (Do Not Deviate)

1. **Keep `FileIndex<L>` intact alongside tagged records:**
   - Multi-collection `FileIndex<L>` stays unchanged for independent source directories, per-collection `Settings`, and cross-collection relations.
   - Record tags live inside each `FileCollection` (segment directory + segment `TagIndex` + trailing row tags in `MappedRows`), solving sub-collections (`#entry`, `#entry_item`, `#entry_agent`), meta-collections (`#item && #rare`), and overlapping/duplicate-range projections inside any collection.
2. **Direct `tags: &[&str]` on `emit` and `add_record`:**
   - `FileLoader::records` and `FileLoader::inline_records` use:
     `emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send`
   - `FileCollection::add_record` takes `tags: &[&str]` directly.
   - Untagged records pass `&[]`.
   - Duplicate tags in a single emit call are deduplicated in first-seen order (not an error).
   - Empty tags (`""`), tags containing ASCII control bytes (`< 0x20`), or tags `> TAG_BYTES_MAX` bytes return `Err(Error::InvalidTag(...))`. Passing `> TAGS_PER_RECORD_MAX` tags in one call returns `Err(Error::TooManyTags)`. Exceeding `TAGS_PER_SEGMENT_MAX` distinct tags in one segment returns `Err(Error::TooManyTags)`.
3. **Unfiltered queries match ALL records (tagged and untagged):**
   - A query without a tag predicate matches every live record regardless of tags.
   - Records emitted with `&[]` have an empty tag list `[]`: `@record.tags = []` matches untagged records; `@record.tags != []` matches any record with at least one tag.
4. **Lift restrictions on overlapping AND identical byte ranges:**
   - Remove the duplicate `(start, end)` rejection in `validate_record_ranges` (`crates/core/src/ingestion/files/delta.rs`). Retain only bounds validation `range.start <= range.end && range.end <= file_len`.
   - `Reader::fill_batch` (`crates/core/src/ingestion/files/read.rs`) already coalesces overlapping and identical ranges; add explicit tests confirming buffered, mapped, and retained identical-range reads.
   - Replace `FileCatalog::record_id(&self, path: &Path, range: Range<u64>) -> Option<&str>` with `pub fn record_ids(&self, path: &Path, range: Range<u64>) -> Vec<&str>`.
   - Fix `crates/core/src/ingestion/files/compact.rs` partial tombstones to track **0-based in-file emission ordinals** (`deleted_ordinals: Vec<usize>`) instead of `(u64, u64)` byte ranges so deleting one of two identical-range records survives compaction without deleting its sibling.
   - One physical file path in `discover` still maps to one `FileTable` entry so `refresh()`, `apply_changes()`, and `remove_file(path)` atomically update/tombstone all tagged records emitted by that file together.
5. **Per-segment tag directory + per-segment tag bitmap meta-index (`TagDirectory` + `TagIndex`):**
   - Each segment interns its distinct tags into dense local `u32` IDs (`0..tag_count`), mirroring `RelationTargets`.
   - `SegmentIndexes` stores `pub(crate) tags: Option<Arc<TagIndex>>` (`TagDirectory` + `Vec<Slots>`).
   - **Zero overhead for untagged collections:** when no record in a segment has tags, `tags` is `None`, zero heap allocations occur for tags, and zero tag bytes are persisted to `seg_<id>.idx`.
6. **Zero-copy row tags at the end of `MappedRows` + zero-alloc `RecordTags<'a>` on `FileHit`:**
   - Append `tag_ref_count: u32`, `tag_offsets: [u32; count + 1]`, `tag_ids: [u32; tag_ref_count]` right after `locs` in `MappedRows` **only** when `SEG_FLAG_HAS_TAGS` is set.
   - `open_segment_rows_only` (used by `detect_spilled_duplicate_ids`) reads only the base `ids + locs` prefix and passes `tag_dir_len: None`, working seamlessly for both tagged and untagged spilled segments.
   - Expose `pub tags: RecordTags<'a>` (`Copy`, zero-allocation) on `FileHit<'a>` and `pub tags: Vec<String>` on `OwnedFileHit`.
   - Emit `"tags"` in JSON export envelopes (`crates/core/src/export/envelope.rs`) when `!hit.tags.is_empty()`.
7. **Query syntax — BOTH `@record.tags` AND `#tag` / `#"quoted tag"` shorthand:**
   - `MetadataField::RecordTags` parses from `@record.tags`.
   - `#<tag>` and `#"<tag>"` / `#'<tag>'` in `parser.rs` `atom()` desugar directly into `@record.tags ?= "<tag>"`.
   - All literal predicates on `@record.tags` (without modifiers) resolve **100% exactly** via `TagIndex` in `catalog_predicate_slots` (`AccessRoute::Metadata`, `Evidence::Exact(slots)` — zero candidate I/O, O(1) segment skipping).
   - `Metadata::value` / `Metadata::matches` and `evidence.rs` implement full fallback & match-evidence parity for `@record.tags` (including modifiers `:length`, `:exists`, `:null` and field-to-field comparisons).
   - `SORT BY @record.tags` is rejected in `sort::validate` with `Err(Error::InvalidPredicate("cannot sort by @record.tags"))`.
   - `MetadataField::RecordTags` is rejected on direct in-memory `Collection` queries (matching all other `MetadataField`s).
8. **Fast live tag enumeration:**
   - `FileCollection::tag_counts_sync(&self) -> Vec<(String, u64)>` (synchronous, in-memory `TagIndex` minus tombstones, sorted by `(count desc, tag asc)`).
   - `FileCollection::tag_counts(&self, query: Option<&Query<'_>>) -> Result<Vec<(String, u64)>, Error>` and `tag_counts_cancellable(...)`.
   - `FileIndex::tag_counts_sync(&self, collections: Option<&[&str]>) -> Vec<(String, u64)>`.
9. **`JsonLoader` declarative root tags & sub-records + Musenalm + CLI/TUI:**
   - `JsonLoader::tags(...)`, `JsonLoader::sub_record(...)`, `JsonLoader::sub_record_with_id(...)`, persisted in `JSON_LOADER_CONFIG_VERSION = 4` and hashed into `schema_fingerprint`.
   - **Zero regression on untagged `JsonLoader`:** keep `examples/musenalm/.objekte/collections/*.schema.json` untouched so `bench_musenalm_json` Q001–Q480 counts and timings remain directly comparable to base commit `04e60b2d8b`.
   - Update `examples/musenalm/obj.json` and `crates/loader-json/examples/musenalm.rs` to tag collections and extract `entries.items` (`#entry_item`) and `entries.agents` (`#entry_agent`).
   - Update `crates/cli`: `obj.json` `tags`/`sub_records`, repeatable `--tag` CLI flag, TUI `Ctrl+O` **Collections & Tags** picker (`Enter` select single collection or tag; `Space` multi-toggle tags; `All tags` clear), header scope label (`entries · #entry_item`), filter bar `#tag` autocomplete, and preview/detail tag display.

### Explicitly Out of Scope (Do Not Implement)
- Do **not** add tags to in-memory `Collection<R>` (only `FileCollection<L>` / `FileIndex<L>`).
- Do **not** add tag-scoped relation syntax (`Event::Relation` stays `{ collection, id }`).
- Do **not** add `!#tag` syntax — negation stays `!(#tag)` consistent with `!(...)` everywhere in `parser.rs`.
- Do **not** modify `examples/musenalm/.objekte/collections/*.schema.json` or `examples/musenalm/data/**`.

---

## 2. Subtask Plan & Execution Order

Implement in this exact dependency order. Each phase must compile and pass its crate tests before starting the next:

| Phase | Scope | Primary Files |
| --- | --- | --- |
| **Phase 1: Core Storage & Catalog** | Constants, errors, `storage/tags.rs`, `SegmentIndexes`/`SegmentBuilder`/`repack.rs`, `Row`/`RecordTags`/`FileHit`/`MappedRows`, range relaxation, `compact.rs` ordinal tombstones, `persist.rs` v10 | `crates/core/src/collection.rs`, `query/error.rs`, `storage/{mod,tags,build,repack}.rs`, `ingestion/files/{mod,catalog,mapped_catalog,build,delta,pack,compact,persist,delivery}.rs`, `export/envelope.rs` |
| **Phase 2: Core Query & Tag Counts** | `MetadataField::RecordTags`, `#tag` parser shorthand, `sort::validate`, `file_filter.rs` `TagIndex` fast path, `metadata.rs`, `evidence.rs`, `tag_counts_sync` / `tag_counts` | `crates/core/src/query/{mod,parser,sort,predicate,metadata,file_filter,evidence,files}.rs`, `ingestion/files/index_store.rs` |
| **Phase 3: Core Call-Site Updates & Tests** | Update all existing `obj-core` tests & `bench_file_ingestion` for new `emit` / `add_record` / `FileHit` / `record_ids` signatures; write `storage/tags.test.rs` & `ingestion/files/tags.test.rs` | `crates/core/src/**/*.test.rs`, `crates/core/src/helpers/raw_text_loader.rs`, `crates/core/examples/bench_file_ingestion.rs` |
| **Phase 4: `obj-loader-json` & Musenalm** | `SubRecordRule`, `JsonLoader::tags` / `sub_record` / `sub_record_with_id`, config v4 & `schema_fingerprint`, `examples/musenalm/obj.json`, `examples/musenalm.rs`, update `bench_musenalm_json` / `bench_amazon_reviews` / `loader-json` tests | `crates/loader-json/src/{lib,index,record}.rs`, `crates/loader-json/src/{loader,index}.test.rs`, `crates/loader-json/examples/**`, `examples/musenalm/obj.json` |
| **Phase 5: `obj-cli` & TUI** | `config.rs` (`tags`, `sub_records`), `args.rs` (`--tag`), `runner.rs` / `stream.rs` (`OwnedHit.tags`), TUI `Ctrl+O` Collections & Tags picker, `#tag` autocomplete, preview/detail tags, CLI & TUI tests | `crates/cli/src/{args,config,runner,runner/stream}.rs`, `crates/cli/src/tui/{app,mod,view,autocomplete,record}.rs`, `crates/cli/src/**/*.test.rs` |
| **Phase 6: Full Validation & Benchmarks** | `cargo test --workspace`, `musenalm` example, `bench_file_ingestion`, `bench_musenalm_json` vs `04e60b2d8b`, completion report | Integration worktree |

---

## 3. Exact Step-by-Step Specification

---

### Step 1: Constants, Tag Validation, & Errors

#### 1.1 `crates/core/src/query/error.rs`
Add to `pub enum Error`:
```rust
    InvalidTag(String),
    TooManyTags,
```
Add matching `fmt::Display` arms:
```rust
    Self::InvalidTag(tag) => write!(formatter, "invalid record tag {tag:?}"),
    Self::TooManyTags => formatter.write_str("record or segment tag limit exceeded"),
```

#### 1.2 `crates/core/src/collection.rs` & `crates/core/src/lib.rs`
Add to `crates/core/src/collection.rs`:
```rust
/// Maximum UTF-8 byte length of one record tag.
pub const TAG_BYTES_MAX: usize = 128;
/// Maximum number of tags attached to a single emitted record.
pub const TAGS_PER_RECORD_MAX: usize = 64;
/// Maximum number of distinct tags interned inside one segment.
pub const TAGS_PER_SEGMENT_MAX: usize = 65_536;

const _: () = {
    assert!(TAG_BYTES_MAX > 0);
    assert!(TAGS_PER_RECORD_MAX > 0);
    assert!(TAGS_PER_SEGMENT_MAX > 0);
    assert!(TAGS_PER_SEGMENT_MAX <= u32::MAX as usize);
};

/// Return `true` when `tag` is non-empty, within `TAG_BYTES_MAX`, and has no ASCII control bytes.
pub fn is_valid_tag(tag: &str) -> bool {
    !tag.is_empty() && tag.len() <= TAG_BYTES_MAX && !tag.bytes().any(|b| b < 0x20)
}

/// Validate a slice of record tags before ingestion or loader configuration.
pub fn validate_tags(tags: &[&str]) -> Result<(), Error> {
    if tags.len() > TAGS_PER_RECORD_MAX {
        return Err(Error::TooManyTags);
    }
    for &tag in tags {
        if !is_valid_tag(tag) {
            return Err(Error::InvalidTag(tag.to_owned()));
        }
    }
    assert!(tags.len() <= TAGS_PER_RECORD_MAX);
    Ok(())
}
```
Re-export `TAG_BYTES_MAX`, `TAGS_PER_RECORD_MAX`, `TAGS_PER_SEGMENT_MAX`, `is_valid_tag`, `validate_tags` from `crates/core/src/lib.rs`.

---

### Step 2: Per-Segment Tag Directory & Tag Meta-Index (`crates/core/src/storage/tags.rs`)

Create `crates/core/src/storage/tags.rs`, export `#[cfg(feature = "file-ingestion")] pub(crate) mod tags;` from `crates/core/src/storage/mod.rs`, and wire unit tests via `#[cfg(test)] #[path = "tags.test.rs"] mod tests;`.

#### 2.1 Types
```rust
use super::{SegmentIndexes, Slots};
use crate::Error;
use std::{ops::Range, sync::Arc};

/// Per-segment intern table mapping distinct UTF-8 tags to dense local `u32` IDs (`0..len`).
/// Immutable once sealed inside `TagIndex`. An empty directory allocates zero bytes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct TagDirectory {
    names: Vec<Box<str>>,
}

/// Immutable per-segment tag meta-index mapping each local `u32` tag ID to its exact `Slots`.
#[derive(Clone, Debug)]
pub(crate) struct TagIndex {
    directory: TagDirectory,
    postings: Vec<Slots>,
}

/// Mutable open-segment accumulator for record tags, supporting per-file rollback checkpoints.
#[derive(Default)]
pub(crate) struct TagIndexBuilder {
    directory: TagDirectory,
    postings: Vec<Vec<u32>>,
}

/// Saved lengths for restoring `TagIndexBuilder` on parse-error rollback.
#[derive(Clone)]
pub(crate) struct TagIndexCheckpoint {
    dir_len: usize,
    posting_lens: Vec<usize>,
}
```

#### 2.2 Exact Semantics & Methods

1. **`TagDirectory`:**
   - `pub(crate) fn is_empty(&self) -> bool { self.names.is_empty() }`
   - `pub(crate) fn len(&self) -> usize { self.names.len() }`
   - `pub(crate) fn names(&self) -> &[Box<str>] { &self.names }`
   - `pub(crate) fn lookup(&self, tag: &str) -> Option<u32>`: linear scan (`self.names.iter().position(|n| n.as_ref() == tag).map(|i| i as u32)` — identical to `RelationTargets::lookup`).
   - `pub(crate) fn name(&self, id: u32) -> &str`: `assert!((id as usize) < self.names.len()); &self.names[id as usize]`.
   - `pub(crate) fn intern(&mut self, tag: &str) -> Result<u32, Error>`:
     - `assert!(crate::is_valid_tag(tag));`
     - If `let Some(id) = self.lookup(tag)` return `Ok(id)`.
     - If `self.names.len() >= crate::TAGS_PER_SEGMENT_MAX` return `Err(Error::TooManyTags)`.
     - `let id = u32::try_from(self.names.len()).map_err(|_| Error::TooManyTags)?;`
     - `self.names.push(tag.into());`
     - `assert_eq!(self.names[id as usize].as_ref(), tag);`
     - `Ok(id)`
   - `pub(crate) fn truncate(&mut self, len: usize)`: `assert!(len <= self.names.len()); self.names.truncate(len);`.

2. **`TagIndexBuilder`:**
   - `pub(crate) fn add_record(&mut self, slot: u32, tags: &[&str], out_ids: &mut Vec<u32>) -> Result<(), Error>`:
     - `out_ids.clear();`
     - If `tags.is_empty()` return `Ok(())`.
     - `crate::validate_tags(tags)?;`
     - Capture `let cp = self.checkpoint();` so if `intern` fails mid-record (`TooManyTags`), we call `self.rollback(cp); out_ids.clear();` before returning `Err`!
     - For `&tag` in `tags`:
       - `let id = match self.directory.intern(tag) { Ok(id) => id, Err(e) => { self.rollback(cp); out_ids.clear(); return Err(e); } };`
       - If `out_ids.contains(&id)` continue (deduplicate in first-seen order).
       - If `id as usize == self.postings.len()` { `self.postings.push(Vec::new());` }
       - `assert_eq!(self.postings.len(), self.directory.len());`
       - `assert!(self.postings[id as usize].last().is_none_or(|&prev| prev < slot));`
       - `self.postings[id as usize].push(slot);`
       - `out_ids.push(id);`
     - `assert!(out_ids.len() <= tags.len());`
     - `Ok(())`
   - `pub(crate) fn checkpoint(&self) -> TagIndexCheckpoint`:
     - `assert_eq!(self.directory.len(), self.postings.len());`
     - `TagIndexCheckpoint { dir_len: self.directory.len(), posting_lens: self.postings.iter().map(Vec::len).collect() }`
   - `pub(crate) fn rollback(&mut self, cp: TagIndexCheckpoint)`:
     - `assert!(cp.dir_len <= self.directory.len());`
     - `assert_eq!(cp.dir_len, cp.posting_lens.len());`
     - `self.directory.truncate(cp.dir_len);`
     - `self.postings.truncate(cp.dir_len);`
     - For `(posting, len)` in `self.postings.iter_mut().zip(cp.posting_lens)`:
       - `assert!(len <= posting.len());`
       - `posting.truncate(len);`
   - `pub(crate) fn reset(&mut self)`: `self.directory.truncate(0); self.postings.clear();`.
   - `pub(crate) fn finish(&mut self) -> Option<Arc<TagIndex>>`:
     - `assert_eq!(self.directory.len(), self.postings.len());`
     - `let directory = std::mem::take(&mut self.directory);`
     - `let raw_postings = std::mem::take(&mut self.postings);`
     - If `directory.is_empty()` return `None`.
     - Convert each `Vec<u32>` with `Slots::from_sorted(p.into_iter())` (assert `!slots.is_empty()` for every entry).
     - Return `Some(Arc::new(TagIndex::from_parts(directory, postings)))`.

3. **`TagIndex`:**
   - `pub(crate) fn from_parts(directory: TagDirectory, postings: Vec<Slots>) -> Self`:
     - `assert!(!directory.is_empty());`
     - `assert_eq!(directory.len(), postings.len());`
     - `Self { directory, postings }`
   - `pub(crate) fn directory(&self) -> &TagDirectory { &self.directory }`
   - `pub(crate) fn postings(&self) -> &[Slots] { &self.postings }`
   - `pub(crate) fn slots(&self, tag: &str) -> Option<&Slots>`:
     - `self.directory.lookup(tag).map(|id| &self.postings[id as usize])`
   - `pub(crate) fn any_tagged(&self) -> Slots`:
     - Union of all `self.postings`.
   - `pub(crate) fn matching(&self, mut pred: impl FnMut(&str) -> bool) -> Slots`:
     - Union of `self.postings[i]` for every `i` where `pred(self.directory.name(i as u32))`.
   - `pub(crate) fn all_matching(&self, mut pred: impl FnMut(&str) -> bool) -> Slots`:
     - `let mut matched = self.any_tagged();`
     - For `(i, posting)` in `self.postings.iter().enumerate()`:
       - If `!pred(self.directory.name(i as u32))` { `matched.subtract(posting);` }
     - `matched`
   - `pub(crate) fn repack_slices(parts: &[(&SegmentIndexes, &Range<u32>, u32)]) -> Result<(Option<Arc<TagIndex>>, Vec<Vec<u32>>), Error>`:
     - Merges surviving tag postings across all slices using `src_posting.window(range.clone(), *base)` and builds a per-slice `remap: Vec<u32>` mapping `old_tag_id -> new_tag_id` (or `u32::MAX` if no surviving row in `range` carries `old_tag_id`).
     - Returns `(None, remaps)` if no surviving rows have any tags; otherwise `(Some(Arc::new(TagIndex::from_parts(dst_dir, dst_postings))), remaps)`.

#### 2.3 Wire into `SegmentIndexes`, `SegmentBuilder`, `SegmentCheckpoint`, `repack.rs`, `pack.rs`

1. **`crates/core/src/storage/build.rs`:**
   - Add `#[cfg(feature = "file-ingestion")] pub(crate) tags: Option<Arc<super::tags::TagIndex>>` to `SegmentIndexes` (initialized `None` in `from_persisted` and `empty_indexes`).
   - Add `#[cfg(feature = "file-ingestion")] tags: super::tags::TagIndexBuilder` to `SegmentBuilder`.
   - Add `#[cfg(feature = "file-ingestion")] tags: super::tags::TagIndexCheckpoint` to `SegmentCheckpoint`.
   - Update `SegmentBuilder::add_file_record`:
     ```rust
     #[cfg(feature = "file-ingestion")]
     pub(crate) fn add_file_record(
         &mut self,
         index: &mut SegmentIndexes,
         record: &dyn crate::Record,
         seen: &mut super::paths::SeenPathTrie,
         tags: &[&str],
         out_tag_ids: &mut Vec<u32>,
     ) -> Result<(), Error>
     ```
     - Validate `crate::validate_tags(tags)?;` at entry (fail fast before touching any builder).
     - Record `let slot = index.count;` and `let tag_cp = self.tags.checkpoint();`, then call `self.tags.add_record(slot, tags, out_tag_ids)?;` before field/FTS indexing.
     - Run field/FTS indexing; if it returns `Err(e)`, roll back via `self.tags.rollback(tag_cp); out_tag_ids.clear();` before returning `Err(e)`.
     - Assert `index.count == slot + 1`.
   - In `SegmentBuilder::finish_with_workers`: set `index.tags = self.tags.finish();` (under `#[cfg(feature = "file-ingestion")]`).
   - In `SegmentBuilder::checkpoint` / `rollback`: include `tags: self.tags.checkpoint()` / `self.tags.rollback(cp.tags)`.
   - In `SegmentBuilder::start`: call `self.tags.reset();`.
2. **`crates/core/src/storage/repack.rs`:**
   - Change `pub(crate) fn repack(parts: Vec<IndexSlice>, count: u32, workers: usize) -> Result<(SegmentIndexes, Vec<Vec<u32>>), Error>`:
     - Fast path (`parts.len() == 1 && parts[0].range == (0..parts[0].index.count)`):
       - Compute identity remap `let remap = parts[0].index.tags.as_ref().map_or_else(Vec::new, |t| (0..t.directory().len() as u32).collect());`
       - Return `Ok((parts.into_iter().next().unwrap().index, vec![remap]))`.
     - General path:
       - Collect `let slice_list: Vec<_> = slices(&parts).collect();`
       - Call `let (tags, remaps) = super::tags::TagIndex::repack_slices(&slice_list)?;`
       - Set `indexes.tags = tags;`
       - Return `Ok((indexes, remaps))`.
3. **Remapping `Row.tags` in BOTH callers of `repack`:**
   - Helper `pub(super) fn remap_row_tags(rows: &mut [Row], slice_lens: &[usize], remaps: &[Vec<u32>], tags: Option<&crate::storage::tags::TagIndex>)`:
     - Assert `slice_lens.len() == remaps.len()`.
     - Walk `rows` chunked by `slice_lens`: for each `(row, remap)` remap every `id` in `row.tags.iter_mut()` using `let new_id = remap[*id as usize]; assert_ne!(new_id, u32::MAX); *id = new_id;`.
     - In debug builds (`debug_assert!`), verify every `(slot, row)` has every `id` in `row.tags` present in `tags.unwrap().postings()[id as usize].contains(slot as u32)`.
   - **Caller 1: `crates/core/src/ingestion/files/pack.rs` (`Job::seal`):**
     - Record `let slice_lens: Vec<usize> = self.slices.iter().map(|s| (s.range.end - s.range.start) as usize).collect();` before moving `self.slices` into `repack`.
     - Call `let (indexes, remaps) = repack(self.slices, count, workers)?;`
     - Call `remap_row_tags(&mut self.rows, &slice_lens, &remaps, indexes.tags.as_deref());`
   - **Caller 2: `crates/core/src/ingestion/files/build.rs` (`rollback_and_fail`):**
     - Call `let (indexes, remaps) = repack(vec![slice], mixed.committed_end_slot, 1)?;`
     - Call `remap_row_tags(&mut piece.rows, &[mixed.committed_end_slot as usize], &remaps, indexes.tags.as_deref());`

---

### Step 3: Row Catalog, `MappedRows` Wire Layout, `RecordTags<'a>`, & Unrestricted Ranges

#### 3.1 `Row` and `RecordTags<'a>` (`crates/core/src/ingestion/files/catalog.rs`, `delivery.rs`, `mod.rs`, `lib.rs`)
1. **`Row` (`catalog.rs`):**
   ```rust
   #[derive(Clone)]
   pub(super) struct Row {
       pub id: Arc<str>,
       pub loc: Location,
       pub tags: Box<[u32]>,
   }
   ```
2. **`RecordTags<'a>` (`catalog.rs`, re-exported in `ingestion/files/mod.rs` and `crates/core/src/lib.rs`):**
   ```rust
   /// Zero-allocation borrowed view of one record's deduplicated UTF-8 tags.
   #[derive(Clone, Copy, Default)]
   pub struct RecordTags<'a> {
       repr: RecordTagsRepr<'a>,
   }

   #[derive(Clone, Copy, Default)]
   enum RecordTagsRepr<'a> {
       #[default]
       Empty,
       Owned {
           dir: &'a crate::storage::tags::TagDirectory,
           ids: &'a [u32],
       },
       Mapped {
           dir: &'a crate::storage::tags::TagDirectory,
           bytes: &'a [u8],
       },
       Slice(&'a [&'a str]),
       Strings(&'a [String]),
   }
   ```
   - `Strings(&'a [String])` allows `OwnedHit::file_hit()` (`crates/cli/src/runner/stream.rs`) and `decode_hit_value()` (`crates/cli/src/tui/record.rs`) to borrow `&hit.tags` with zero allocation!
   - Implement on `RecordTags<'a>`:
     - `pub const fn empty() -> Self`
     - `pub const fn from_slice(tags: &'a [&'a str]) -> Self`
     - `pub const fn from_strings(tags: &'a [String]) -> Self`
     - `pub(super) fn from_owned(dir: &'a TagDirectory, ids: &'a [u32]) -> Self`
     - `pub(super) fn from_mapped(dir: &'a TagDirectory, bytes: &'a [u8]) -> Self` (assert `bytes.len().is_multiple_of(4)`)
     - `pub fn len(&self) -> usize`
     - `pub fn is_empty(&self) -> bool`
     - `pub fn get(&self, index: usize) -> Option<&'a str>` (for `Mapped`: `word(bytes, index * 4)` -> `dir.name(id)`)
     - `pub fn iter(&self) -> RecordTagsIter<'a>` (`ExactSizeIterator + DoubleEndedIterator`)
     - `pub fn contains(&self, tag: &str) -> bool`
     - `pub fn to_vec(&self) -> Vec<String>` (`if self.is_empty() { return Vec::new(); }` so untagged hits perform zero allocation!)
   - Implement `fmt::Debug` (using `f.debug_list().entries(self.iter()).finish()`), `PartialEq`, `Eq`, and `IntoIterator` for `RecordTags<'a>` and `&RecordTags<'a>`.
3. **`FileHit<'a>` & `OwnedFileHit`:**
   - Add `pub tags: RecordTags<'a>` to `FileHit<'a>` (`catalog.rs`).
   - Add `pub tags: Vec<String>` to `OwnedFileHit` (`delivery.rs`); update `From<&FileHit<'_>>` to set `tags: hit.tags.to_vec()`.
   - In `FileCatalog::hit(&self, i: usize) -> FileHit<'_>`:
     - Populate `tags: segment.rows.tags(handle.slot, segment.indexes.tags.as_deref())`.
   - Add `pub(crate) fn tag_index(&self, segment: usize) -> Option<&crate::storage::tags::TagIndex>` on `FileCatalog`.

#### 3.2 `MappedRows` Trailing Row-Tag Layout (`crates/core/src/ingestion/files/mapped_catalog.rs`)
Exact byte layout of the segment row section (`SEG_HEADER_BYTES ..`):
```text
Offset                            Field                   Size
───────────────────────────────────────────────────────────────────────────────
0                                 id_bytes_len: u32       4
4                                 id_ends: [u32; count]   4 * count
id_bytes_rel = 4 + 4*count        id_bytes                id_bytes_len
locs_rel = id_bytes_rel+id_len    locs: [Location; count] 20 * count
base_end = locs_rel + 20*count    ─────── (end of section if !has_tags) ───────
base_end                          tag_ref_count: u32      4               (only if has_tags)
tag_offsets_rel = base_end + 4    tag_offsets: [u32; c+1] 4 * (count + 1) (only if has_tags)
tag_ids_rel = offsets + 4*(c+1)   tag_ids: [u32; refs]    4 * tag_ref_count (only if has_tags)
```
- Update `MappedRows`:
  - Store `tag_offsets_rel: Option<u32>` and `tag_ids_rel: u32`.
  - Update `MappedRows::from_bytes(bytes: FlatBytes, count: u32, verify: bool, file_count: usize, tag_dir_len: Option<u32>) -> Result<Self, Error>`:
    - Always validate `id_bytes_len`, `id_ends`, `locs_rel`, `base_end`.
    - If `tag_dir_len.is_none()`: require `base_end == raw.len()` (identical to before).
    - If `let Some(dir_len) = tag_dir_len`:
      - Require `dir_len > 0` and `base_end + 4 <= raw.len()`.
      - Read `tag_ref_count = word(raw, base_end)`.
      - Compute `tag_offsets_rel = base_end + 4`, `tag_ids_rel = tag_offsets_rel + (count + 1) * 4`, `total_end = tag_ids_rel + tag_ref_count * 4` (all checked arithmetic!).
      - Require `total_end == raw.len()`.
      - Require `word(raw, tag_offsets_rel) == 0` and `word(raw, tag_offsets_rel + count * 4) == tag_ref_count`.
      - When `verify` is true: in `validate_all`, verify for every `slot in 0..count` that `start <= end && end <= tag_ref_count` and every `tag_id` in `start..end` satisfies `tag_id < dir_len`!
  - Add `pub(super) fn has_tags(&self) -> bool { self.tag_offsets_rel.is_some() }`.
  - Add `pub(super) fn tag_bytes(&self, slot: u32) -> &[u8]`: returns `&[]` if `tag_offsets_rel.is_none()`, else slices `&raw[tag_ids_rel + start*4 .. tag_ids_rel + end*4]`.
  - Add `pub(super) fn owned_tags(&self, slot: u32) -> Box<[u32]>`: returns `Box::default()` if empty, else decodes LE `u32`s into `Box<[u32]>`.
- Update `SegmentRows`:
  - `to_owned_remapped`: copy `tags` from `Owned` rows (`r.tags.clone()`) and from `Mapped` rows (`rows.owned_tags(slot)`).
  - Add `pub(super) fn tags<'a>(&'a self, slot: u32, index: Option<&'a TagIndex>) -> RecordTags<'a>`:
    - If `index` is `None`: return `RecordTags::empty()`.
    - `Owned(rows)` -> `RecordTags::from_owned(index.directory(), &rows[slot as usize].tags)`.
    - `Mapped(rows)` -> `RecordTags::from_mapped(index.directory(), rows.tag_bytes(slot))`.

#### 3.3 Lift Identical-Range Restrictions (`delta.rs`, `catalog.rs`, `compact.rs`)
1. **`crates/core/src/ingestion/files/delta.rs` (`validate_record_ranges`):**
   - Remove the duplicate-range rejection (`ranges.windows(2).any(|w| w[0].0 == w[1].0 && w[0].1 == w[1].1)`).
   - Keep `ranges.sort_unstable()` (each tuple is `(start, end, ordinal)`, so ties remain in ascending emission ordinal order!).
2. **`crates/core/src/ingestion/files/catalog.rs` (`FileCatalog::record_ids`):**
   - Replace `pub fn record_id(&self, path: &Path, range: Range<u64>) -> Option<&str>` with:
     ```rust
     /// Return all live record IDs at `(path, range)` in logical in-file ordinal order.
     pub fn record_ids(&self, path: &Path, range: Range<u64>) -> Vec<&str> {
         let Some(file) = self.lookup_path(path) else {
             return Vec::new();
         };
         let Some(p) = self.placement(file) else {
             return Vec::new();
         };
         let key = (range.start, range.end);
         let offset = |i: usize| p.range_order.get(i);
         let mut left = 0;
         let mut right = p.count;
         while left < right {
             let mid = left + (right - left) / 2;
             let loc = self.sources.row_loc(p.first + offset(mid));
             if (loc.start, loc.end) < key {
                 left = mid + 1;
             } else {
                 right = mid;
             }
         }
         let mut out = Vec::new();
         while left < p.count {
             let physical = p.first + offset(left);
             let loc = self.sources.row_loc(physical);
             if (loc.start, loc.end) != key {
                 break;
             }
             if !self.tombstones.is_deleted(self.sources.handle(physical)) {
                 out.push(self.sources.row_id(physical));
             }
             left += 1;
         }
         assert!(out.len() <= p.count);
         out
     }
     ```
3. **`crates/core/src/ingestion/files/compact.rs` (Ordinal-Based Partial Tombstones):**
   - **Critical gotcha:** Previously, `compact.rs` saved partial tombstones as `deleted_ranges: Vec<(u64, u64)>` and re-applied them by checking `ranges.contains(&(loc.start, loc.end))`. With identical byte ranges allowed, two records in one file can share `(0, len)`; deleting record 0 would wrongly tombstone record 1 during compaction!
   - Fix BOTH disk-backed and inline paths in `compact.rs`:
     - Rename `deleted_ranges` → `deleted_ordinals: Vec<usize>` and `disk_deleted_ranges` → `disk_deleted_ordinals: HashMap<PathBuf, Vec<usize>>`.
     - In `collect_file_deleted_ordinals(old, placement)`: collect every `local_ord in 0..placement.count` where `old.tombstones.is_deleted(old.sources.handle(placement.first + local_ord))`.
     - In `apply_partial_ordinal_tombstones(segment, segment_index, segment_base, files, deleted_ordinals, tombstones)`:
       - For `slot in 0..segment.indexes.count`:
         - `let loc = segment.rows.loc(slot);`
         - `let src = files.delta_source(loc.file);`
         - If `let Some(ordinals) = deleted_ordinals.get(src.path.as_ref())`:
           - `let placed = src.placed.get().expect("rebuilt file placed");`
           - `let physical = segment_base + slot as usize;`
           - `assert!(physical >= placed.first);`
           - `let local_ord = physical - placed.first;`
           - `assert!(local_ord < placed.count);`
           - If `ordinals.contains(&local_ord)` { `tombstones.mark_deleted(RecordHandle { segment: segment_index, slot }, count);` }
     - Do the exact same ordinal lookup (`physical - placed.first`) for rebuilt inline sources (`RebuiltInlineSource::deleted_ordinals`).

---

### Step 4: Persistence (`crates/core/src/ingestion/files/persist.rs`)

1. Bump constants & compile-time assertions:
   ```rust
   const SEG_FORMAT_VERSION: u32 = 10;
   const SEG_FLAG_HAS_RAW_FALLBACK: u32 = 1 << 1;
   const SEG_FLAG_HAS_RELATION_TARGETS: u32 = 1 << 2;
   const SEG_FLAG_HAS_TAGS: u32 = 1 << 3;
   ```
   Update `const _: () = { assert!(SEG_FORMAT_VERSION == 10); assert!(SEG_FLAG_HAS_TAGS == 8); ... };`.

2. **Exact `seg_<id>.idx` v10 layout:**
   ```text
   [0..32]           Header (magic="OBJSEG01", ver=10, record_count, field_count, flags, checksum)
   [32..row_end]     Row section (MappedRows: ids + locs, PLUS trailing row tags iff SEG_FLAG_HAS_TAGS)
   [row_end..]       Optional raw_fallback slot mask (iff SEG_FLAG_HAS_RAW_FALLBACK)
                     Optional relation_targets table (iff SEG_FLAG_HAS_RELATION_TARGETS)
                     Optional tag directory + tag postings (iff SEG_FLAG_HAS_TAGS):
                       tag_count: u32 (1..=TAGS_PER_SEGMENT_MAX)
                       For each tag 0..tag_count:
                         name_len: u32
                         name_bytes: [u8; name_len]
                         slot_mask (via existing write_slot_mask / read_slot_mask)
                     custom_fts_count: u32
                     field directories + FTS directories + flat blobs (unchanged)
   ```

3. **Encoder changes (`serialize_segment`, `encode_segment_rows`, `encode_row_catalog`, `encode_segment_flags`):**
   - `let has_tags = segment.indexes.tags.is_some();`
   - Pass `has_tags` to `encode_segment_rows(&segment.rows, has_tags, &mut body)?`.
   - In `encode_row_catalog(rows, has_tags, out)`: when `has_tags`, append `total_refs: u32`, `tag_offsets: [u32; rows.len() + 1]`, and `tag_ids: [u32; total_refs]`.
   - In `encode_segment_flags`: if `let Some(tag_index) = &segment.indexes.tags`, set `flags |= SEG_FLAG_HAS_TAGS`, push `tag_count`, and for each `(name, posting)` push `name_len`, `name.as_bytes()`, and `write_slot_mask(posting, body)`.

4. **Decoder changes (`open_mapped_segment`, `open_segment_rows`, `read_segment_tags`, `open_segment_rows_only`):**
   - In `open_mapped_segment`:
     - Allow `SEG_FLAG_HAS_TAGS` in the known flags mask (`1 | SEG_FLAG_HAS_RAW_FALLBACK | SEG_FLAG_HAS_RELATION_TARGETS | SEG_FLAG_HAS_TAGS`).
     - `let has_tags = (flags & SEG_FLAG_HAS_TAGS) != 0;`
     - Slice the row section bytes in `slice_segment_rows(&mut cursor, &backing, record_count, has_tags)?` (computing `base_len = 4 + id_len + count * 24`; if `has_tags`, reading `tag_ref_count = word(raw, SEG_HEADER_BYTES + base_len)` with bounds check, and adding `4 + (count + 1) * 4 + tag_ref_count * 4`).
     - Read `raw_fallback`, `targets`, and then `tags = read_segment_tags(&mut cursor, flags, record_count)?`:
       - If `has_tags`: read `count = cursor.read_u32()?`, reject if `count == 0 || count as usize > crate::TAGS_PER_SEGMENT_MAX`; for `i in 0..count`, read `name = cursor.read_str()?`, reject if `!crate::is_valid_tag(&name) || dir.intern(&name)? != i`, read `len = cursor.read_u32()? as usize`, `mask = try_decode_slots(cursor.read_bytes(len)?, record_count)?`, reject if `mask.is_empty()`. Return `Some(Arc::new(TagIndex::from_parts(dir, postings)))`.
     - Now validate and construct `MappedRows::from_bytes(row_section, record_count, cache_options.verify_segment_checksums, file_count, tags.as_ref().map(|t| t.directory().len() as u32))?`!
     - Set `indexes.tags = tags;`.
   - **Critical gotcha — `open_segment_rows_only` (`persist.rs:1681`):**
     - Used by `detect_spilled_duplicate_ids` during streaming `build_to_cache` / `FileIndexCacheBuilder`.
     - Because trailing row tags appear **after** `locs`, `open_segment_rows_only` only needs to read `section_len` (base `ids + locs`) and call `MappedRows::from_bytes(FlatBytes::Owned(buf.into()), expected_count, false, usize::MAX, None)`. Do **not** fail when `SEG_FLAG_HAS_TAGS` is set on the spilled file!

---

### Step 5: Ingestion Signatures & Lifecycle (`mod.rs`, `build.rs`, `delta.rs`)

1. **`crates/core/src/ingestion/files/mod.rs`:**
   - Update `FileLoader::records` and `FileLoader::inline_records` `emit` signature to:
     `emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send`
   - Re-export `RecordTags` from `catalog` (and in `crates/core/src/lib.rs`).
2. **`crates/core/src/ingestion/files/build.rs`:**
   - Add `tag_ids: Vec<u32>` scratch buffer to `WorkerSegment`.
   - Update `WorkerSegment::add(&mut self, id: Arc<str>, loc: Location, tags: &[&str], record: &dyn Record) -> Result<(), Error>`:
     - Calls `builder.add_file_record(index, record, seen, tags, &mut self.tag_ids)?`.
     - Constructs `Row { id, loc, tags: if self.tag_ids.is_empty() { Box::default() } else { self.tag_ids.as_slice().into() } }`.
   - Update `FileBuild::emit` and `parse_file` to forward `tags: &[&str]`.
   - Update `emit_raw_fallback` to pass `&[]`.
   - Update `rollback_and_fail` mixed-segment repack to remap `piece.rows` tag IDs using the `remaps` returned by `repack`.
3. **`crates/core/src/ingestion/files/delta.rs`:**
   - Update `InlineBuilder::parse` to accept `(range, name, tags, record)` from `loader.inline_records`, passing `tags` into `self.builder.add_file_record(...)` and populating `Row.tags`.
   - Update `FileCollection::add_record(&mut self, id: impl Into<Arc<str>>, payload: impl Into<Vec<u8>>, tags: &[&str], record: &dyn Record) -> Result<RecordHandle, Error>` to index `tags` into `SegmentBuilder` and set `Row.tags`.

---

### Step 6: Query Language, Exact `TagIndex` Execution, Evidence, & `tag_counts`

#### 6.1 `MetadataField::RecordTags` (`crates/core/src/query/mod.rs`, `sort.rs`, `metadata.rs`)
1. Add `RecordTags` to `pub enum MetadataField` (`query/mod.rs`), with `Self::RecordTags => "@record.tags"` in `as_str`.
2. In `crates/core/src/query/sort.rs` (`validate`):
   ```rust
   if sorts
       .iter()
       .any(|sort| sort.path.metadata() == Some(crate::MetadataField::RecordTags))
   {
       return Err(Error::InvalidPredicate("cannot sort by @record.tags"));
   }
   ```
3. In `crates/core/src/query/metadata.rs`:
   - In `Metadata::value`:
     ```rust
     RecordTags => Literal::Array(
         hit.tags
             .iter()
             .map(|t| Literal::String(t.into()))
             .collect(),
     ),
     ```
   - Define `pub(crate) struct TagListRecord<'a>(pub(crate) crate::ingestion::RecordTags<'a>);` implementing `Record` (emitting `Event::Array` followed by `Event::Element(&Literal::String(tag.into()))` for each tag).
   - In `Metadata::matches`: when `p.left_meta == Some(MetadataField::RecordTags)` or `p.right_meta == Some(MetadataField::RecordTags)`, pass `&TagListRecord(hit.tags)` as the `&dyn Record` so fallback evaluation uses zero heap allocation and shares 100% identical array semantics with `Predicate::matches_rows`!

#### 6.2 `#tag` & `#"quoted tag"` Shorthand (`crates/core/src/query/parser.rs`)
1. In `MetadataField` lookup (`parser.rs:670`): add `"@record.tags" => RecordTags,`.
2. In `Parser::atom` (`parser.rs:256`, right after `try_named_fts()`):
   ```rust
   if self.eat("#") {
       return self.tag_leaf();
   }
   ```
3. Add `fn tag_leaf(&mut self) -> Result<Term<'a>, Error>`:
   ```rust
   fn tag_leaf(&mut self) -> Result<Term<'a>, Error> {
       let tag = if self.rest().starts_with(['"', '\'']) {
           let value = self.string(false)?;
           if !crate::is_valid_tag(&value) {
               return Err(self.error("invalid tag name"));
           }
           Cow::Owned(value)
       } else {
           let start = self.pos;
           while let Some(ch) = self.rest().chars().next() {
               if ch.is_whitespace() || "()&|=<>~!?,'\"#".contains(ch) {
                   break;
               }
               self.pos += ch.len_utf8();
           }
           let raw = &self.input[start..self.pos];
           if !crate::is_valid_tag(raw) {
               return Err(self.error("expected valid tag name after #"));
           }
           Cow::Borrowed(raw)
       };
       Ok(Term::Predicate {
           path: Target::Metadata(MetadataField::RecordTags),
           comparison: Comparison::Eq,
           quantifier: Quantifier::Any,
           operand: Operand::Literal(Literal::String(tag)),
       })
   }
   ```

#### 6.3 Exact `TagIndex` Resolution (`crates/core/src/query/file_filter.rs` & `predicate.rs`)
1. In `crates/core/src/query/predicate.rs`, change `fn literal_event_matches` (line 609) to `pub(super) fn literal_event_matches`.
2. In `crates/core/src/query/file_filter.rs` inside `catalog_predicate_slots` (right after the `RecordRaw` fast path at line 546):
   ```rust
   if predicate.left_meta == Some(crate::MetadataField::RecordTags)
       && predicate.right_meta.is_none()
       && predicate.modifier.is_none()
       && let Some(value) = predicate.literal()
       && let Some(mut slots) = eval_record_tag_predicate(
           predicate,
           value,
           collection.catalog.tag_index(range.index() as usize),
           range.count(),
           scratch,
       )?
   {
       if let Some(input) = input {
           slots.intersect(input);
       }
       return Ok(slots);
   }
   ```
3. Exact truth table for `eval_record_tag_predicate(predicate, value, tag_index, count, scratch) -> Result<Option<Slots>, Error>`:
   - **Case A — `BoundValue::Container(lit)`:**
     - Only `Literal::Array(items)` can equal a tag array; check `items.is_empty()`:
       - If `items.is_empty()` (`@record.tags = []` or `@record.tags != []`):
         - `Comparison::Eq`: `let mut all = Slots::all(count); if let Some(ti) = tag_index { all.subtract(&ti.any_tagged()); } Ok(Some(all))`
         - `Comparison::Ne`: `Ok(Some(tag_index.map_or_else(Slots::default, |ti| ti.any_tagged())))`
         - Any other comparison: `Ok(Some(Slots::default()))`
       - If `!items.is_empty()` (e.g. `@record.tags = ["a", "b"]` exact array equality — rare): return `Ok(None)` so `catalog_predicate_slots` falls through to `metadata.matches` per row!
     - If `lit` is not `Literal::Array`: return `Ok(Some(Slots::default()))` for `Eq`, `Ok(Some(Slots::all(count)))` for `Ne`, `Ok(Some(Slots::default()))` otherwise (a tag array never equals an object literal).
   - **Case B — `#tag` / `@record.tags ?= "x"` hot path (`Comparison::Eq`, `Quantifier::Any`, `BoundValue::Text(target)`):**
     - `Ok(Some(tag_index.and_then(|ti| ti.slots(target)).cloned().unwrap_or_default()))`
   - **Case C — General scalar `BoundValue` (any `Comparison` + `Quantifier::Any` or `Quantifier::All`):**
     - If `tag_index` is `None`: return `Ok(Some(Slots::default()))` (an empty array never satisfies a scalar element predicate in `obj`!).
     - Let `ti = tag_index.unwrap();`
     - Precompute matching per tag in `ti.directory()` using `super::predicate::literal_event_matches(Event::Text(name), predicate.comparison, value, scratch)?` (propagate any `Err` cleanly rather than swallowing inside a closure).
     - If `predicate.quantifier == Quantifier::Any`: union `ti.postings()[i]` for every `i` where `matched[i]` is true.
     - If `predicate.quantifier == Quantifier::All`: start from `ti.any_tagged()`, subtract `ti.postings()[i]` for every `i` where `!matched[i]`.
     - Return `Ok(Some(result))`.

#### 6.4 Match Evidence (`crates/core/src/query/evidence.rs`)
In `evidence.rs:365-374`:
- When `field == MetadataField::RecordTags`:
  - If `p.modifier.is_none()` and `let Some(val) = p.literal()` and `!matches!(val, BoundValue::Container(_))`:
    - For each `tag` in `h.tags.iter()`:
      - If `super::predicate::literal_event_matches(Event::Text(tag), p.comparison, val, &mut self.scratch.fold)?`:
        - Respect `self.options.max_matches` / `self.out.truncated`; call `self.predicate_match(p, index, Target::Metadata(field), Event::Text(tag))`.
    - Return `Ok(true)`.
  - Otherwise fall through to `value.read(...)` (emits `Event::Array` match for `= []` or `:length` modifiers).

#### 6.5 Tag Enumeration API (`crates/core/src/query/files.rs`, `ingestion/files/index_store.rs`)
1. On `FileCollection<L>` (`crates/core/src/query/files.rs`):
   ```rust
   /// Count live records per tag synchronously from per-segment tag indexes, sorted by
   /// `(count desc, tag asc)`.
   pub fn tag_counts_sync(&self) -> Vec<(String, u64)>
   ```
   - Accumulate into `BTreeMap<&str, u64>` across `0..self.segments.len()`:
     - For each segment with `Some(ti)`: `let tomb = self.catalog.tombstones.segment(seg);`
     - For `(name, posting)` in `ti.directory().names().iter().zip(ti.postings())`:
       - `let live = posting.len() - posting.intersect_len(tomb);`
       - If `live > 0`, `*counts.entry(name.as_ref()).or_default() += live;`
   - Convert to `Vec<(String, u64)>` and sort by `b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0))`.
2. On `FileCollection<L>` (`crates/core/src/query/files.rs`):
   ```rust
   /// Count live records per tag, optionally scoped by `query`.
   pub async fn tag_counts(&self, query: Option<&Query<'_>>) -> Result<Vec<(String, u64)>, Error>

   /// Count live records per tag with cancellation support.
   pub async fn tag_counts_cancellable(
       &self,
       query: Option<&Query<'_>>,
       cancel: &crate::CancelToken,
   ) -> Result<Vec<(String, u64)>, Error>
   ```
   - When `query` is `None` or `query.terms.is_empty()`: check `cancel.check()?` and return `Ok(self.tag_counts_sync())`.
   - When `query` has terms: reuse `self.plan_file_query` + `self.select_live_ordinals_with_relations(filter, false, cancel)` (exact same pattern as `scoped_facets` at `files.rs:474-504`!), then intersect each segment's `TagIndex` postings with `&hits[seg].slots`!
3. On `FileIndex<L>` (`crates/core/src/ingestion/files/index_store.rs`):
   ```rust
   /// Aggregate live record counts per tag across `collections` (or all loaded collections if `None`).
   pub fn tag_counts_sync(&self, collections: Option<&[&str]>) -> Vec<(String, u64)>
   ```
   - Sum `col.tag_counts_sync()` across matching collections into a `BTreeMap<String, u64>` and sort by `(Reverse(count), name)`.

---

### Step 7: JSON Export Envelope (`crates/core/src/export/envelope.rs`)

In `Object::metadata` (`crates/core/src/export/envelope.rs:42-64`), right after `self.field("id", &hit.id)?;`:
```rust
if !hit.tags.is_empty() {
    self.field("tags", &crate::query::metadata::TagListRecord(hit.tags))?;
}
```
(Expose `TagListRecord` as `pub(crate)` in `crates/core/src/query/metadata.rs`.)
Untagged records produce byte-for-byte identical JSON envelopes as before.

---

### Step 8: Complete Workspace Call-Site Inventory for Core Signature Updates

Update **every** existing implementation/call site in the workspace cleanly:

1. **`FileLoader::records` & `inline_records` (add `tags: &[&str]` parameter to `emit`):**
   - `crates/core/src/ingestion/files/mod.rs` (trait definition + default `inline_records`)
   - `crates/core/src/helpers/raw_text_loader.rs` (`records` and `inline_records` pass `&[]`)
   - `crates/core/examples/bench_file_ingestion.rs` (`&[]`)
   - `crates/core/src/query/relation.test.rs` (`&[]`)
   - `crates/core/src/ingestion/files/{files,publication,tombstones,delta,persist,index_store,delivery,custom_fts_scan}.test.rs` (`&[]` or forward `tags`)
   - `crates/loader-json/src/lib.rs` (Step 9 below)
   - `crates/loader-json/examples/bench_amazon_reviews.rs` (forward `tags`)
   - `crates/loader-json/examples/bench_musenalm_json/main.rs` (`TimedLoader` forwards `tags`)
2. **`FileCollection::add_record` (add `&[]` as 3rd argument):**
   - `crates/core/src/query/relation.test.rs:86`
   - `crates/core/src/ingestion/files/files.test.rs:2080`
   - `crates/core/src/ingestion/files/delta.test.rs:975,1178,1181,1219`
   - `crates/core/src/ingestion/files/persist.test.rs:1428`
   - `crates/core/src/ingestion/files/delivery.test.rs:417`
   - `crates/loader-json/src/index.test.rs:492`
3. **`FileHit { ... }` struct literals (add `tags: RecordTags::empty()` or `RecordTags::from_strings(&self.tags)`):**
   - `crates/core/src/ingestion/files/catalog.rs:966` (real tags from segment)
   - `crates/core/src/export/json.test.rs:257`
   - `crates/core/src/query/metadata.test.rs:62,135`
   - `crates/cli/src/runner/stream.rs:505,518` (`from_strings(&self.tags)` on `OwnedHit`, `empty()` on `OwnedRawHit`)
   - `crates/cli/src/tui/record.rs:302` (`from_strings(&hit.tags)`)
4. **`FileCatalog::record_id` → `record_ids`:**
   - `crates/core/src/ingestion/files/{files,publication,tombstones,delta,persist}.test.rs`
   - `crates/loader-json/src/loader.test.rs:128`
5. **`MappedRows::from_bytes` (add `tag_dir_len: Option<u32>`):**
   - `crates/core/src/ingestion/files/persist.rs:596,1711`
   - `crates/core/src/ingestion/files/mapped_catalog.test.rs:27,44,49`

---

### Step 9: `JsonLoader` Root Tags & Declarative Sub-Record Extraction (`crates/loader-json/`)

#### 9.1 Public API (`crates/loader-json/src/lib.rs`)
Add and re-export:
```rust
/// Maximum number of declarative sub-record extraction rules on one `JsonLoader`.
pub const SUB_RECORDS_MAX: usize = 32;

/// Declarative rule emitting elements of a top-level JSON array or object field as tagged records.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubRecordRule {
    pub field: String,
    pub id_field: Option<String>,
    pub tags: Vec<String>,
}
```
Add fields to `JsonLoader`:
- `root_tags: Vec<String>`
- `sub_records: Vec<SubRecordRule>`

Add builder methods to `JsonLoader`:
- `pub fn tags<I, S>(mut self, tags: I) -> Result<Self, Error> where I: IntoIterator<Item = S>, S: Into<String>`:
  - Collect into `Vec<String>`, deduplicate preserving order, validate via `obj_core::validate_tags`, assign `self.root_tags`.
- `pub fn sub_record<I, S>(self, field: impl Into<String>, tags: I) -> Result<Self, Error> where I: IntoIterator<Item = S>, S: Into<String>`
- `pub fn sub_record_with_id<I, S>(self, field: impl Into<String>, id_field: impl Into<String>, tags: I) -> Result<Self, Error> where I: IntoIterator<Item = S>, S: Into<String>`
- `pub fn sub_records(mut self, rules: impl IntoIterator<Item = SubRecordRule>) -> Result<Self, Error>`
- Validation on each `SubRecordRule`:
  - Reject empty `field`, empty `id_field` (`Some("")`), `self.sub_records.len() >= SUB_RECORDS_MAX`, or invalid `tags` (`obj_core::validate_tags`). Deduplicate `rule.tags` preserving order.

#### 9.2 Zero-Copy Sub-Record Helpers (`crates/loader-json/src/record.rs`)
Add tiny helpers on `SonicRecord<'a>`:
- `pub(super) fn is_object(&self) -> bool { self.raw.starts_with('{') }`
- `pub(super) fn field_raw(&self, name: &str) -> Option<&'a str>`: finds visible `field` in `self.layout.fields` with `field.name == name`, returns `Some(&self.raw[field.current.clone()])`.
- `pub(super) fn child_node(&'a self, raw: &'a str, lazy: Option<&'a LazyValue<'a>>) -> Node<'a>`:
  - Constructs `Node { types: self.types.map(TypeTrie::root), raw, path: self.path, escaped: self.escaped, lazy }`.
  - Notice `types` starts at `TypeTrie::root` so configured `field_types`/`relations` on top-level sub-record fields (like `owner`, `agent`, `created`) apply directly to the emitted sub-record!

#### 9.3 Single-Pass Emission (`crates/loader-json/src/lib.rs`)
In `JsonLoader::records` and `JsonLoader::inline_records`:
1. Parse `SonicRecord` once.
2. Fast path when `self.root_tags.is_empty() && self.sub_records.is_empty()`:
   - Call `emit(0..input.version.len, root_id, &[], &self.wrapped(&row))` directly — zero overhead!
3. General path:
   - Build borrowed `&[&str]` slice from `self.root_tags` and emit root `(0..input.version.len, root_id, &root_refs, &self.wrapped(&row))?`.
   - If `!self.sub_records.is_empty() && row.is_object()`:
     - `let base_ptr = input.bytes.as_ptr() as usize;`
     - For `rule` in `&self.sub_records`:
       - `let Some(raw_slice) = row.field_raw(&rule.field) else { continue; };`
       - Build `rule_refs: Vec<&str>` from `rule.tags` (small stack/local vec).
       - If `raw_slice.starts_with('[')`:
         - For `(idx, entry)` in `sonic_rs::to_array_iter(raw_slice).enumerate()`:
           - `let elem = entry.map_err(|e| record::invalid(input.path, e))?;`
           - `let elem_raw = elem.as_raw_str();`
           - `let start = (elem_raw.as_ptr() as usize - base_ptr) as u64;`
           - `let end = start + elem_raw.len() as u64;`
           - `assert!(start <= end); assert!(end <= input.version.len);`
           - Resolve `elem_id`: if `let Some(id_key) = rule.id_field.as_deref()`, try `extract_sub_id(elem_raw, id_key)` (uses `sonic_rs::get_from_str(elem_raw, &[id_key])`: if `Ok(v)` and string non-empty or number, return it; else fallback `format!("{root_id}#{}[{idx}]", rule.field)`).
           - `let node = row.child_node(elem_raw, Some(&elem));`
           - `emit(start..end, &elem_id, &rule_refs, &self.wrapped(&node))?;`
       - Else if `raw_slice.starts_with('{')`:
         - Compute `(start..end)` from `raw_slice`, resolve `elem_id` via `id_field` or `format!("{root_id}#{}", rule.field)`, `let lazy = sonic_rs::from_str::<sonic_rs::LazyValue>(raw_slice).map_err(|e| record::invalid(input.path, e))?;`, `let node = row.child_node(raw_slice, Some(&lazy));`, `emit(start..end, &elem_id, &rule_refs, &self.wrapped(&node))?;`.
- `JsonLoader::decode` and `JsonLoader::scan` require **zero changes** — every emitted sub-record slice `file[start..end]` is already a standalone valid JSON value!

#### 9.4 Config Persistence v4 & `schema_fingerprint` (`crates/loader-json/src/index.rs`, `lib.rs`)
- Bump `JSON_LOADER_CONFIG_VERSION` from `3` to `4` (update `const _: () = { assert!(JSON_LOADER_CONFIG_VERSION == 4); };`).
- Add `pub(super) fn append_tags_and_sub_records(root_tags: &[String], sub_records: &[SubRecordRule], out: &mut Vec<u8>)`:
  - Encode `root_tags.len() as u64`, then each `(len as u64, bytes)`.
  - Encode `sub_records.len() as u64`, then for each rule: `field`, `id_field` (`0u8` for `None`, `1u8` + `(len, bytes)` for `Some`), and `tags` (`count as u64`, then each `(len, bytes)`).
- Call `append_tags_and_sub_records` in BOTH `IndexLoader::encode_config` and `FileLoader::schema_fingerprint`, and decode/reconstruct in `IndexLoader::decode_config`!

---

### Step 10: Musenalm Example Adjustments

1. **`examples/musenalm/obj.json`:**
   - Do **not** modify `examples/musenalm/.objekte/collections/*.schema.json`.
   - Add `"tags"` to all 7 collections:
     - `"agents"`: `"tags": ["agent"]`
     - `"contents"`: `"tags": ["content"]`
     - `"entries"`:
       - `"tags": ["entry"]`
       - `"sub_records"`:
         ```json
         "sub_records": [
           { "field": "items", "id_field": "source_id", "tags": ["entry_item"] },
           { "field": "agents", "id_field": "source_id", "tags": ["entry_agent"] }
         ]
         ```
       - Add `"owner"`, `"condition"`, `"location"`, `"identifier"`, `"basis"`, `"public"`, `"type"`, `"agent"` to `"entries"."fields"` (keeping all existing fields intact).
     - `"items"`: `"tags": ["item"]`
     - `"pages"`: `"tags": ["page"]`
     - `"places"`: `"tags": ["place"]`
     - `"series"`: `"tags": ["series"]`

2. **`crates/loader-json/examples/musenalm.rs`:**
   - Load all 7 collections from `fixture::schemas()?` as before.
   - Attach singular root tags (`"agent"`, `"content"`, `"entry"`, `"item"`, `"page"`, `"place"`, `"series"`).
   - On `"entries"`, attach `.sub_record_with_id("items", "source_id", ["entry_item"])?`, `.sub_record_with_id("agents", "source_id", ["entry_agent"])?`, and append indexed fields `["owner", "condition", "location", "identifier", "basis", "public", "type", "agent"]`.
   - Print per-collection record counts + `tag_counts_sync()` summary.
   - Run and print verification queries on `entries`: unfiltered `""`, `#entry`, `#entry_item`, `#entry_agent`, and `#entry_item && basis = true`, asserting `entry_count + entry_item_count + entry_agent_count == entries.catalog().len() as u64`.

---

### Step 11: CLI (`--tag`, `obj.json`) & TUI (`Ctrl+O` Collections & Tags, `#tag` Autocomplete, Preview/Detail)

#### 11.1 `crates/cli/src/config.rs`
- Add `SubRecordConfigFile`:
  ```rust
  /// One declarative sub-record rule inside a collection block of `obj.json`.
  #[derive(Clone, Debug, Deserialize)]
  #[serde(deny_unknown_fields)]
  struct SubRecordConfigFile {
      field: String,
      #[serde(default)]
      id_field: Option<String>,
      #[serde(default)]
      tags: Vec<String>,
  }
  ```
- Add `#[serde(default)] tags: Vec<String>` and `#[serde(default)] sub_records: Vec<SubRecordConfigFile>` to `CollectionConfigFile`.
- Add `pub tags: Vec<String>` and `pub sub_records: Vec<obj_loader_json::SubRecordRule>` to `CollectionSpec`.
- In `CollectionSpec::make_loader()`, apply `.tags(self.tags.iter())` (when non-empty) and `.sub_records(self.sub_records.clone())` (when non-empty).

#### 11.2 `crates/cli/src/args.rs`, `runner.rs`, `runner/stream.rs`
- Add repeatable `--tag <TAG>` CLI option to `Arguments`:
  ```rust
  /// Filter results to records carrying this tag (repeatable; combined with AND).
  #[arg(long = "tag")]
  pub tags: Vec<String>,
  ```
- Add `pub tags: Vec<String>` to `OwnedHit` (`runner.rs`), populated in `OwnedHit::from_result` via `res.hit.tags.to_vec()`.
- Update `OwnedHit::file_hit` (`runner/stream.rs`) to pass `tags: obj_core::ingestion::RecordTags::from_strings(&self.tags)`.
- Update `OwnedRawHit::file_hit` to pass `tags: obj_core::ingestion::RecordTags::empty()`.
- Add helper `pub fn append_tag_filters(query: &mut Query<'static>, tags: &[String]) -> Result<(), String>` in `runner.rs` (validates each tag with `obj_core::is_valid_tag`, pushes `Term::Predicate` matching `#tag`) and call it for CLI `--tag` flags in `runner.rs` and for TUI `selected_tags` in `tui/app.rs`!

#### 11.3 TUI `Ctrl+O` Collections & Tags Picker (`crates/cli/src/tui/app.rs`, `mod.rs`, `view.rs`)
1. **State & methods on `App` (`crates/cli/src/tui/app.rs`):**
   - Add `pub selected_tags: Vec<String>` to `App` (initialized empty; always sorted and deduplicated).
   - Define:
     ```rust
     /// One selectable row in the `Ctrl+O` Collections & Tags overlay.
     #[derive(Clone, Debug, Eq, PartialEq)]
     pub enum ScopePickerItem {
         AllCollections,
         Collection(usize),
         AllTags,
         Tag { name: String, count: u64 },
     }
     ```
   - `pub fn available_tags(&self) -> Vec<(String, u64)>`:
     - Aggregates `col.tag_counts_sync()` across all built slots matching `self.scope` (`All` -> all slots, `Single(i)` -> slot `i`), sorted by `(count desc, name asc)`.
   - `pub fn has_any_tags(&self) -> bool`:
     - True if any built slot in `self.slots` has `!col.tag_counts_sync().is_empty()`.
   - `pub fn scope_picker_items(&self) -> Vec<ScopePickerItem>`:
     - Starts with `AllCollections`, followed by `Collection(0..self.slots.len())`.
     - Computes `let tags = self.available_tags();`.
     - If `!tags.is_empty()`: pushes `AllTags`, then `Tag { name, count }` for each entry in `tags`.
   - `pub fn toggle_tag(&mut self, tag: &str)`:
     - Removes `tag` if present; otherwise inserts and sorts `self.selected_tags`.
   - `pub fn select_scope_picker_item(&mut self, toggle: bool)`:
     - Reads `items.get(self.collection_picker).cloned()`.
     - `AllCollections` (when `!toggle`): sets `self.scope = Scope::All`, closes overlay, resets `self.column_offset = 0`, calls `self.launch_query(false)`.
     - `Collection(idx)` (when `!toggle`): sets `self.scope = Scope::Single(idx)`, prunes `self.selected_tags` to tags present in `self.available_tags()` (if slot `idx` is built), closes overlay, resets `self.column_offset = 0`, calls `self.launch_query(false)`.
     - `AllTags`: clears `self.selected_tags`; if `!toggle`, closes overlay; calls `self.launch_query(false)`.
     - `Tag { name, .. }`:
       - If `toggle`: calls `self.toggle_tag(&name)` (keeps overlay open for multi-tag selection!), calls `self.launch_query(false)`.
       - If `!toggle`: sets `self.selected_tags = vec![name]`, closes overlay, calls `self.launch_query(false)`.
   - In `App::current_query`: call `crate::runner::append_tag_filters(&mut query, &self.selected_tags)?` so virtual paging, HUD telemetry, and JSON export (`export_job`) all honor `selected_tags` automatically!
   - In `App::scope_label(&self) -> String`: append `format!(" · {}", self.selected_tags.iter().map(|t| format!("#{t}")).collect::<Vec<_>>().join(" "))` when `!self.selected_tags.is_empty()`.
   - Update `PaletteAction::SwitchCollection.label()` to `("Switch collection / tags", "Ctrl+O")`.

2. **Key Handling (`crates/cli/src/tui/mod.rs`):**
   - `Up` / `k` on `Overlay::Collections`: `app.collection_picker = app.collection_picker.saturating_sub(1);`
   - `Down` / `j` on `Overlay::Collections`: `let max_idx = app.scope_picker_items().len().saturating_sub(1); app.collection_picker = (app.collection_picker + 1).min(max_idx);`
   - `Enter` on `Overlay::Collections`: `app.select_scope_picker_item(false);`
   - `Space` on `Overlay::Collections`: `app.select_scope_picker_item(true);`

3. **Rendering (`crates/cli/src/tui/view.rs`):**
   - `draw_header`: render `" ▾"` whenever `app.slots.len() > 1 || app.has_any_tags()`.
   - `draw_collections_overlay`:
     - Build `items = app.scope_picker_items()`; `has_tags = items.iter().any(|i| matches!(i, ScopePickerItem::AllTags))`.
     - Title: `"Collections & Tags · Enter select · Space toggle tag · Esc close"` when `has_tags`, else `"Collections · Enter select · Esc close"`.
     - Render visual lines:
       - `AllCollections`: active indicator `● ` when `app.scope == Scope::All` (else `  `), `"All collections"`, total rec/segs.
       - `Collection(idx)`: active indicator `● ` when `app.scope == Scope::Single(idx)` (else `  `), collection name (`theme.violet`), rec/fields/FTS.
       - Before `AllTags`: insert a non-selectable divider line `"  ── Tags ──"` (`theme.faint`).
       - `AllTags`: `[x] All tags` when `app.selected_tags.is_empty()` else `[ ] All tags`.
       - `Tag { name, count }`: `[x] #<name>` when `app.selected_tags.contains(&name)` else `[ ] #<name>`, styled in `theme.green`, plus `"{count} rec"`.
     - Clamp modal height to `(lines.len() as u16 + 2).min(24)` and compute vertical scroll offset so the highlighted `app.collection_picker` line stays visible inside `inner.height`!
   - `draw_preview_pane` & `draw_detail_header` (`view.rs`):
     - When `!hit.tags.is_empty()`, append compact tag pills (e.g. ` · #entry_item #rare` in `theme.green`) to the title/meta row so tags are immediately visible when browsing results!

4. **Filter Bar `#tag` Autocomplete (`crates/cli/src/tui/autocomplete.rs`):**
   - Add `Tag` to `enum CompletionKind`.
   - In `parse_completion_context`: when `op.is_none()` and `typed.starts_with('#')`:
     - Strip leading `#` (and optional leading `"` or `'`).
     - Return `CompletionKind::Tag` with `prefix` = typed tag prefix, `range` = `#` start char offset through token end char offset.
   - In `AutocompleteState::update`:
     - Handle `CompletionKind::Tag` **even when `!explicit`** (opens automatically as soon as `#` is typed!).
     - Fetch `index.tag_counts_sync(Some(&selected_refs))`, filter case-insensitively by `ctx.prefix`, take top 12.
     - Format `insert`: if tag contains whitespace or any char in `"()&|=<>~!?,'\"#"`, emit `format!("#\"{}\"", escaped)`; else `format!("#{tag}")`.
     - Set `display = insert.clone()`, `hint = format!("({count})")`.
   - In `field_items`: include `@record.tags` if metadata fields are completed (or when `prefix.starts_with('@')`, suggest `@record.tags`, `@record.id`, `@record.collection`, `@record.raw`, etc.).

---

## 4. Exhaustive Verification & Test Matrix

All new tests must live in separate `*.test.rs` files:

1. **`crates/core/src/storage/tags.test.rs`:**
   - `TagDirectory` intern, lookup, duplicate stability, truncate, `TAGS_PER_SEGMENT_MAX`, invalid tag panic/error boundaries.
   - `TagIndexBuilder` multi-tag deduplication preserving order, mid-record `TooManyTags` rollback leaving state clean, `checkpoint`/`rollback` removing newly interned tags, `finish()` returning `None` when empty.
   - `TagIndex` `slots`, `any_tagged`, `matching`, `all_matching`, and `repack_slices` (multi-slice merge, dropped tag -> `u32::MAX`, exact slot rebasing).
2. **`crates/core/src/ingestion/files/tags.test.rs`:**
   - **Single-pass multi-emit** (`#entries` at `0..len`, `#items` at nested `item_start..item_end`, multi-tagged `["items", "rare"]`, untagged `&[]`): verify `hit.tags` in `decode`, `scan`, `FileDelivery::Locator`/`Bytes`/`Record`, and `OwnedFileHit.tags`.
   - **Overlapping AND identical byte ranges (`0..len` emitted twice with different tags and different records):**
     - Buffered reads (`FileCollection::build`) and mapped reads (`unsafe { FileCollection::build_mapped }`), payload retention, `load_value`, `FileCatalog::record_ids`.
     - Delete ONLY the first of two identical-range records via `delete_handle`, run `compact()`, and assert record 0 remains deleted while record 1 remains live and decodes cleanly!
   - **Query equivalence oracle:** compare `FileCollection::query` against a brute-force oracle for:
     - `#items`, `#"quoted tag"`, `#"tag with spaces"`, `!(#items)`, `#items && #rare`, `#items || #entries`,
     - `@record.tags ?= "items"`, `@record.tags = "items"` (exclusively tagged), `@record.tags = []` (untagged), `@record.tags != []` (any tagged), `@record.tags ?~ "item%"`, `@record.tags ?=i "ITEMS"`, `@record.tags ?!= "rare"`, `@record.tags:length = 2`,
     - unfiltered query `""` matching all records (tagged + untagged).
     - Assert `summary.candidates_scanned == 0` and `summary.scan_files_opened == 0` on all tag + indexed-field queries!
   - **Facets, `tag_counts`, & MatchEvidence:**
     - `FacetRequest` scoped by `#items` counts items (not entries).
     - `tag_counts_sync()`, `tag_counts(None)`, and `tag_counts(Some(query))` reflect tombstones accurately.
     - `EvidenceOptions` on `#items` produces `FieldMatch { target: Target::Metadata(MetadataField::RecordTags), ... }`.
   - **Relations + tags:** `FileIndex` query combining `#tag` with dotted relation traversal (including self-relations inside one collection).
   - **Lifecycle & persistence:**
     - Parse-error rollback (both open-segment rollback AND mixed-segment repack rollback) leaves zero leaked tags or stale `TagIndex` slots.
     - Raw fallback records are untagged (`&[]`).
     - `refresh()` / `apply_changes()` / `remove_file()` atomically update/tombstone all tagged records from a file together.
     - `save()` + `open()` (`use_mmap: true` AND `use_mmap: false`), `build_to_cache`, `FileIndexCacheBuilder` streaming spill (including `open_segment_rows_only` duplicate-ID check on tagged segments!).
     - JSON export envelope includes `"tags"` when tagged and omits `"tags"` when untagged.
   - **Negative & corruption tests:** empty tag `""`, control byte `"a\nb"`, tag `> TAG_BYTES_MAX`, `> TAGS_PER_RECORD_MAX`, bare `#`, `#""`, `SORT BY @record.tags`, `@record.tags` on direct in-memory `Collection`, truncated/corrupt `SEG_FLAG_HAS_TAGS` segment rejected on `open()`.
3. **`crates/loader-json/src/loader.test.rs` & `index.test.rs`:**
   - `JsonLoader::tags`, `sub_record`, `sub_record_with_id` (array & single object fields, empty/missing array, fallback ID when `id_field` missing, `decode`/`scan` on sub-record slices, `JsonIndex` save/open round-trip preserving config v4, `schema_fingerprint` invalidation when tags or sub-records change).
4. **`crates/cli/src/` tests (`config.test.rs`, `args.test.rs`, `runner.test.rs`, `tui/{app,view,autocomplete}.test.rs`):**
   - `examples/musenalm/obj.json` parses and builds tagged loaders with `entries` sub-records (`entry_item`, `entry_agent`).
   - `--tag` repeatable CLI flag filters results cleanly.
   - TUI `Ctrl+O`: navigation over Collections & Tags, `Enter` single-tag select, `Space` multi-tag toggle, `AllTags` clear, switching collection prunes unavailable tags, `scope_label()` shows `#tag`, `current_query()` and `export_job()` include selected tags.
   - TUI `view.test.rs`: renders `Collections & Tags` modal (with scrolling when tall) and preview/detail tag badges at compact and wide sizes.
   - TUI `autocomplete.test.rs`: typing `#` and `#en` suggests `#entry`, `#entry_item`, `#entry_agent` with counts and auto-quotes tags with spaces.

---

## 5. Validation Commands & Completion Checklist

Run all of these on `integration/record-tags` and record results in the `Implementation report` when moving this document to `docs/ai/done/record-tags.md`:

1. **Full workspace tests & clippy:**
   - `cargo test --workspace`
   - `cargo clippy --workspace --all-targets`
2. **Musenalm example:**
   - `cargo run --release -p obj-loader-json --example musenalm`
3. **Benchmarks (compare against base commit `04e60b2d8b` under identical conditions):**
   - `cargo run --release -p obj-core --features file-ingestion --example bench_file_ingestion`
   - `cargo run --release -p obj-loader-json --example bench_musenalm_json -- --legacy-only`
   - `cargo run --release -p obj-loader-json --example bench_musenalm_json -- --build-only`
   - Confirm zero regression on untagged build time, segment size, mmap open latency, and query latency.

## Implementation report

Completed `record-tags` on 2026-12-04 in `/home/simon/source/obj-integration-record-tags`. The user requested current main, so the integration branch starts at `be4563de76`. Performance comparisons use the specification's `04e60b2d8b`.

### Implementation

All implementation commits are on `integration/record-tags`.

| Commit | Changes |
| --- | --- |
| `be8d88e77f` | Added segment-local tag dictionaries and exact postings, format v10, tag metadata and evidence, enumeration and JSON envelopes. Accepted identical byte ranges and preserved partial deletions by emission ordinal. |
| `9ec6000819` | Added root and nested JSON projections, exact source slices, config v4 and fingerprinting. Configured all seven Musenalm collections. |
| `a108978ecd` | Added repeatable CLI tag filters and config validation, the TUI collection and tag picker, autocomplete, scope labels, export scoping and record tag display. |
| `6dfe648dc9` | Preserved caller-supplied inline IDs, indexed values and tags through compaction. Added rollback, duplicate-range delivery, cache corruption, export, relation, spill and mutation coverage. Kept the untagged indexing path short and specialized ASCII bigram insertion after profiling packed-file builds. |
| `be334142d4` | Compared indexed tag membership, negation, comparisons and modifiers against unindexed JSON arrays. |
| `20300d636b` | Skipped redundant ASCII gram and codepoint updates within runs of repeated input bytes. |

Inline compaction copies sealed postings and rows because replaying a loader can change a caller-supplied projection. The parser owns bare tag literals to preserve the established lifetime of parsed queries. Nonempty literal tag arrays compare in row order using catalog metadata. The JSON benchmark uses the original untagged schemas and dataset.

### Verification

- `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets` passed.
- `cargo test --workspace` passed 62 CLI, 394 core and 56 loader tests, plus four doctests. `cargo test -p obj-core --no-default-features` passed 192 unit tests and two doctests.
- `cargo run --release -p obj-loader-json --example musenalm` produced 158,935 records across seven collections. The entries collection contains 4,928 roots, 4,180 item projections and 6,269 agent projections. The unfiltered query returned all 15,377. The indexed expression `#entry_item && basis = true` matched 4,177.
- Buffered and mapped fixtures verify four distinct IDs sharing identical source bytes. Retained scan payloads are reused for all four. Exact tag queries assert zero candidate scans and zero scan file opens. Headless TUI tests exercise selection, scrolling, quoted completion, preview rendering and export scope.

### Untagged release benchmarks

The host ran Linux 7.2.13 on an AMD Ryzen 7 5700G with 16 logical CPUs using rustc 1.100.1. Both releases ran in the same worktree against the same source data. The baseline executable was built from an archive of its Cargo workspace. Cache directories reside under the integration worktree's `target/` on disk.

The prescribed release commands were:

```sh
cargo run --release -p obj-core --features file-ingestion --example bench_file_ingestion
cargo run --release -p obj-loader-json --example bench_musenalm_json -- --legacy-only
cargo run --release -p obj-loader-json --example bench_musenalm_json -- --build-only
```

The already built release binaries also ran the default 480-query suite, `--build-to-cache` and `--open-cache … --open-only`. Five successive comparisons alternated revision order. Each revision matched the expected count and page size for all 480 queries on every full pass. The ordered query IDs, totals and emitted counts matched across revisions.

| Measurement | 04e60b2d8b | Integration |
| --- | ---: | ---: |
| Build only, ms | 570.06 | 554.79 |
| Legacy Q001–150, ms | 1,223.55 | 1,137.24 |
| Full suite Q001–150, ms | 1,218.81 | 1,133.35 |
| Full suite Q151–480, ms | 1,938.20 | 1,859.85 |
| Open after a query pass, ms | 2.00 | 2.01 |
| Warm open, default layout, ms | 2.027 | 2.001 |
| Warm open, fixed layout, ms | 1.662 | 1.654 |
| Open following cache eviction advice, fixed layout, ms | 24.351 | 24.589 |
| Default segment files, bytes | 49,875,940 | 49,775,089 |
| Default whole cache, bytes | 67,716,226 | 67,615,389 |
| Fixed segment files, bytes | 47,835,609 | 47,835,609 |
| Fixed whole cache, bytes | 63,893,687 | 63,893,701 |

Warm reopen measurements used 60 alternating fresh processes per revision and cache layout. Another 20 per revision used Linux file-cache eviction advice on the fixed-layout cache before opening. The fixed layout was built with one CPU and `--segment-records 65536`. Its eleven segments match in size individually. The 14 extra bytes in `index.bin` encode the two empty v4 config lists for each of the seven collections. Concurrent builds can produce different segment boundaries.

The core ingestion fixture contains 4,096 fixed-width records totaling 262,144 bytes. Times below are median microseconds for build and scan-to-locator delivery. The stock example uses one and four workers. A second run changed only the runtime thread count to 16 and the worker sweep to 1, 4 and 16. It ran eight paired repetitions with alternating revision order. Each invocation discards its warm-up.

| Fixture | Workers | Baseline build | Integration build | Baseline scan | Integration scan |
| --- | ---: | ---: | ---: | ---: | ---: |
| Stock packed | 1 | 2,532.0 | 2,133.0 | 1,527.0 | 1,585.0 |
| Stock packed | 4 | 2,156.0 | 1,881.0 | 643.0 | 702.0 |
| Stock separate files | 1 | 26,469.0 | 25,866.0 | 22,546.0 | 22,590.0 |
| Stock separate files | 4 | 8,048.0 | 8,196.0 | 6,098.0 | 6,222.0 |
| 16-thread runtime packed | 1 | 2,700.5 | 2,104.5 | 1,534.0 | 1,575.0 |
| 16-thread runtime packed | 4 | 2,263.5 | 2,447.0 | 697.5 | 698.5 |
| 16-thread runtime packed | 16 | 2,905.0 | 2,557.5 | 689.0 | 693.0 |
| 16-thread runtime separate files | 1 | 27,697.5 | 27,148.0 | 24,149.0 | 24,286.0 |
| 16-thread runtime separate files | 4 | 8,587.0 | 8,501.5 | 6,456.5 | 6,512.5 |
| 16-thread runtime separate files | 16 | 6,142.0 | 5,827.5 | 2,904.0 | 2,963.5 |

The five-run Musenalm medians improved by 2.7% for building, 7.1% for the legacy query pass and 4.0% for the extended pass. Warm mmap open medians were within 0.03 ms. The eviction-advised median increased by 0.24 ms. Packed synthetic build medians improved at one and sixteen workers. The four-worker packed build on the 16-thread runtime took 0.18 ms longer. Synthetic scan-to-locator medians were also higher by 0.001–0.14 ms. The measurements support equal untagged segment size and faster end-to-end Musenalm queries. They do not establish zero regression in every synthetic configuration.

### Integration and cleanup

The integration worktree is retained for the merge decision. All work was committed directly to its integration branch. The prior merged multi-collection fanout worktree was removed and its branch ref preserved. Local benchmark captures are under `target/record-tags-verified/` in the integration worktree.

### Review follow-up (`9fd5d2869b`, `51deb2f9cb`)

- Enabled `Modifier::Lower` on both the `TagIndex` fast path (`crates/core/src/query/file_filter.rs`) and per-tag `MatchEvidence` (`crates/core/src/query/evidence.rs`) so `@record.tags ?=i` and `@record.tags:lower` use the segment tag dictionary and emit per-tag text spans.
- Reverted the out-of-scope `crates/core/src/storage/bigram.rs` edits back to `be4563de76`.
- Returned `Error::Storage` instead of `Error::InvalidRecordRange` on `usize` overflow in `slice_segment_rows` (`crates/core/src/ingestion/files/persist.rs`).
- Unified `#tag` / `#"..."` formatting across TUI autocomplete, scope labels, preview/detail headers, and the Collections & Tags picker, and formatted/clipped picker tag rows with `fmt_count_u64` and `clip_width`.
- Added tests for `?=i` / `:lower` per-tag `MatchEvidence`, mixed-segment file failure rollback with tags (both strict and raw-fallback modes), and CLI `--tag` validation.
- Re-verified with `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` (63 CLI, 395 core, 56 loader, 4 doctests), `cargo test -p obj-core --no-default-features` (192 tests, 2 doctests), and `cargo run --release -p obj-loader-json --example musenalm` (158,935 records; `entries`: 15,377).

### Single-collection Musenalm & per-folder rules (`fb98b33aa9`)

- Added `FolderRule` (`path`, `tags`, `sub_records`) and dotted sub-record path extraction (`field: "a.b"`) to `JsonLoader`, bumping `JsonLoader` config encoding to v5 and hashing folder rules in `schema_fingerprint`.
- Added per-folder `folders: { "<subdir>": { "tags": [...], "sub_records": [...] } }` configuration to `obj.json` (`crates/cli/src/config.rs`).
- Streamlined the TUI `Ctrl+O` scope picker to show a clean `Tags` picker (without redundant collection rows) when a workspace has a single tagged collection.
- Collapsed `examples/musenalm/obj.json` and `crates/loader-json/examples/musenalm.rs` into one single `musenalm` collection over `data/` (`recursive: true`) with folder rules for `agents`, `contents`, `entries` (emitting root `#entry` preserving `items.*` plus `#entry_item` and `#entry_agent` sub-records), `items`, `pages`, `places`, and `series`.
- Re-verified with `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` (65 CLI, 395 core, 57 loader, 4 doctests), and `cargo run --release -p obj-loader-json --example musenalm` (158,935 records in one collection; `#entry && items.basis = true`: 3,910; `#entry_item && basis = true`: 4,177).

### Filename ID mode & Musenalm self-relations (`25f517e4ee`)

- Added `RecordIdMode` (`RelativePath` default, `Filename` basename stem) to `JsonLoader` (`crates/loader-json/src/lib.rs`, `index.rs`) and `"id_mode": "filename"` to `obj.json` (`crates/cli/src/config.rs`), keeping folder-rule matching against the full relative directory while allowing bare-ID foreign keys across subdirectories to resolve.
- Wired `"id_mode": "filename"`, all 7 Musenalm self-relations (`agent`, `agents[*].agent`, `contributors[*].agents`, `entries[*]`, `entry`, `places[*]`, `related_entries[*].entry`), and indexed join fields (`agents.agent`, `contributors.agents`, `entries`, `name`, `places`, `preferred_title`, `related_entries.entry`) in `examples/musenalm/obj.json` and `crates/loader-json/examples/musenalm.rs`.
- Re-verified with `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` (66 CLI, 395 core, 58 loader, 4 doctests), and `cargo run --release -p obj-loader-json --example musenalm`: `#entry && agents.agent.name ?= "Krause"` (5), `#entry_agent && agent.name = "Krause"` (5), `#entry && places.name ?= "Berlin"` (514), and `#content && entry.agents.agent.name ?= "Krause"` (102) all executed with `scanned=0, files_opened=0`.

### Restore seven Musenalm collections with relations & fresh `main` benchmark (`12e6fee035`)

- Restored all seven separate collections (`agents`, `contents`, `entries`, `items`, `pages`, `places`, `series`) in `examples/musenalm/obj.json` and `crates/loader-json/examples/musenalm.rs`, keeping `"id_mode": "filename"`, collection tags, `entries` sub-records (`#entry_item`, `#entry_agent`), and all cross-collection relations (`contents` → `entries`/`agents`, `entries` → `agents`/`places`, `series` → `entries`). Kept `FolderRule`, `RecordIdMode::Filename`, and single-collection TUI tag-picker support in `obj-loader-json` and `obj-cli`.
- Paired alternating release benchmark against `main` (`be4563de76`) after reverting `bigram.rs`: `--build-only` median `577.76 ms` vs `586.13 ms` (`+1.4%`; worker insert sum `3,033.16 ms` vs `3,277.51 ms`), all 480 queries `3,142.87 ms` vs `3,145.07 ms` (`+0.07%`, `480/480` exact parity), `--relations` `157.92 ms` vs `155.86 ms` (`-1.3%`), warm mmap `--open-only` `2.313 ms` vs `2.171 ms` (`-6.1%`).
- Re-verified with `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` (66 CLI, 395 core, 58 loader, 4 doctests), and `cargo run --release -p obj-loader-json --example musenalm` (158,935 records across 7 collections; all 4 relation queries `scanned=0, files_opened=0`).

### Musenalm model cleanup (`fdb80979e8`)

- Removed the redundant standalone `items` collection and the `entry_agent` sub-record/tag from `examples/musenalm/obj.json` and `crates/loader-json/examples/musenalm.rs`. Musenalm now configures six collections (`agents`, `contents`, `entries`, `pages`, `places`, `series`), with `entries` projecting its `items` array as `#item` alongside root `#entry` records and keeping cross-collection relations (`agents[*].agent` → `agents`, `places[*]` → `places`, `contents` → `entries`/`agents`, `series` → `entries`).
- Re-verified with `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` (66 CLI, 395 core, 58 loader, 4 doctests), and `cargo run --release -p obj-loader-json --example musenalm` (148,486 total records; `entries`: 4,928 `#entry` + 4,180 `#item` = 9,108; all relation queries `scanned=0, files_opened=0`).
