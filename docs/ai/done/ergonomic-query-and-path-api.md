# Task: Ergonomic Query Builders, Owned `.collect()`, `Path` Helpers & Unified `JsonLoader` Schema

- **Task ID:** `ergonomic-query-and-path-api`
- **Target Integration Branch:** `integration/ergonomic-query-and-path-api`
- **Target Integration Worktree:** `../obj-integration-ergonomic-query-and-path-api`
- **Status:** Detailed implementation blueprint — pending explicit user authorization
- **Affected Crates:** `obj-core`, `obj-loader-json`, `obj-cli`
- **Format Change:** **None.** Zero on-disk segment, manifest, or `JsonLoader` config wire-format changes.

> **Instructions for the implementation agent:**
> - Follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.
> - Work only in `../obj-integration-ergonomic-query-and-path-api` on branch `integration/ergonomic-query-and-path-api`. Never commit or push to `main`. Never write to `docs/human/`.
> - **Do not preserve legacy `execute_*` methods** (`docs/human/coding_style.md`: *"Do not preserve legacy code paths"*). Removing the old combinatorial methods ensures the Rust compiler finds every remaining call site.
> - Follow every step **in exact order**. Do not invent alternative names, signatures, or architectures. Put all tests in dedicated `.test.rs` files.
> - Keep every function `<= 70` lines and every line `<= 100` columns. Add doc comments to every new struct/enum.

---

## 1. Goals (The 3 Ergonomic Fixes)

1. **Collapse combinatorial `execute_*` methods into one fluent query builder per collection type:**
   - Replace the 6× `Collection::execute*` methods with `Collection::query(&q)` / `Collection::parse_query("...")` returning `CollectionQuery`.
   - Replace the 6× `FileCollection::execute*` methods with `FileCollection::query(q)` / `FileCollection::parse_query("...")` returning `FileQuery`.
   - Replace the 4× `FileIndex::execute*` methods with `FileIndex::query(name, q)` / `FileIndex::parse_query(name, "...")` returning `IndexQuery`.
   - Replace `Workspace::execute*` in `obj-cli` with `Workspace::query(selected, &q)` returning `WorkspaceQuery`.
2. **Eliminate callback `Ok::<_, Infallible>(())` boilerplate and add `.collect()` / `.count()`:**
   - Add `.for_each(|hit| ...)` (infallible callback), `.try_for_each(|hit| -> Result<(), E>)` (fallible callback), `.collect()` (returns owned `CollectionPage` or `FilePage`), and `.count()` (returns exact `u64` total with `limit = Some(0)`).
3. **Ergonomic `Path` / `Settings` builders & unified schema-on-`JsonLoader`:**
   - Add `Path::field("year")`, `Path::from_keys(["a", "b"])`, `Path::parse("a[*].b")`, `Path::root()`, `.key()`, `.each()`, `.index()`.
   - Add fluent `Settings` builders (`Settings::new().field(...).parse_field(...).auto_fts(false)`).
   - Add schema-on-loader methods on `JsonLoader` (`index_field`, `index_fields`, `index_typed_field`, `index_id_field`, `index_relation`, `auto_fts`, `settings`, `build`, `open`, `build_into`) and adopt them in `obj-loader-json` and `obj-cli`.

---

## 2. Explicit Step-by-Step Implementation Plan

### Step 1: Ergonomic `Path`, `Settings`, and `Query` Builders (`obj-core`)

1. **`crates/core/src/model/path.rs`:**
   Add these constructors and chainers to `impl Path`:
   ```rust
   impl Path {
       /// Empty path selecting the record root (`@root`).
       pub fn root() -> Self {
           Self(Vec::new())
       }

       /// Single top-level literal property key (does not parse dots or brackets).
       pub fn field(name: impl Into<String>) -> Self {
           Self(vec![PathStep::Key(name.into())])
       }

       /// Sequence of literal property keys (e.g. `Path::from_keys(["contributors", "type"])`).
       pub fn from_keys<I, S>(keys: I) -> Self
       where
           I: IntoIterator<Item = S>,
           S: Into<String>,
       {
           Self(keys.into_iter().map(|k| PathStep::Key(k.into())).collect())
       }

       /// Parse query path syntax such as `"contributors[*].type"` or `"data[\"@context\"]"`.
       pub fn parse(input: &str) -> Result<Self, crate::Error> {
           input.parse()
       }

       /// Append a literal property key step.
       pub fn key(mut self, name: impl Into<String>) -> Self {
           self.0.push(PathStep::Key(name.into()));
           self
       }

       /// Append a wildcard array element step (`[*]`).
       pub fn each(mut self) -> Self {
           self.0.push(PathStep::Each);
           self
       }

       /// Append a fixed array index step (`[index]`).
       pub fn index(mut self, index: u32) -> Self {
           self.0.push(PathStep::Index(index));
           self
       }
   }
   ```

2. **`crates/core/src/collection.rs`:**
   Add fluent builders on `impl Settings`:
   ```rust
   impl Settings {
       /// Default settings (no indexed field paths, `auto_fts: true`).
       pub fn new() -> Self {
           Self::default()
       }

       /// Create settings indexing `fields` with `auto_fts: true`.
       pub fn with_fields(fields: impl IntoIterator<Item = Path>) -> Self {
           let mut settings = Self::new();
           for path in fields {
               settings = settings.field(path);
           }
           settings
       }

       /// Add one field path to index (deduplicated, preserving insertion order).
       pub fn field(mut self, path: Path) -> Self {
           if !self.fields.contains(&path) {
               self.fields.push(path);
           }
           self
       }

       /// Parse and add one field path to index.
       pub fn parse_field(self, path: &str) -> Result<Self, Error> {
           Ok(self.field(Path::parse(path)?))
       }

       /// Parse and add multiple field paths to index.
       pub fn parse_fields<I, S>(mut self, paths: I) -> Result<Self, Error>
       where
           I: IntoIterator<Item = S>,
           S: AsRef<str>,
       {
           for path in paths {
               self = self.parse_field(path.as_ref())?;
           }
           Ok(self)
       }

       /// Enable or disable whole-record automatic full-text indexing.
       pub fn auto_fts(mut self, enabled: bool) -> Self {
           self.auto_fts = enabled;
           self
       }
   }
   ```

3. **`crates/core/src/query/mod.rs`:**
   Add fluent setters on `impl<'a> Query<'a>` (all non-conflicting with the public struct fields):
   ```rust
   impl<'a> Query<'a> {
       /// Set the number of matching records to skip before emitting the page.
       pub fn offset(mut self, offset: u64) -> Self {
           self.offset = offset;
           self
       }

       /// Cap the number of records emitted in the page.
       pub fn limit(mut self, limit: u64) -> Self {
           self.limit = Some(limit);
           self
       }

       /// Set or clear the page limit (`None` emits all matches after `offset`).
       pub fn limit_opt(mut self, limit: Option<u64>) -> Self {
           self.limit = limit;
           self
       }

       /// Pin the UTC nanosecond clock used by relative temporal macros (`@now`, `@today`).
       pub fn now_utc_ns(mut self, now_utc_ns: i128) -> Self {
           self.now_utc_ns = Some(now_utc_ns);
           self
       }

       /// Append a whole-record FTS term to the conjunction.
       pub fn with_fts(mut self, needle: impl Into<String>, case: CaseSensitivity) -> Self {
           self.terms.push(Term::Fts {
               needle: needle.into(),
               case,
           });
           self
       }

       /// Append a sort key.
       pub fn with_sort(mut self, sort: Sort) -> Self {
           self.sort.push(sort);
           self
       }
   }
   ```

---

### Step 2: Resident `CollectionQuery` & `CollectionPage` (`crates/core/src/query/execute.rs`)

**File:** `crates/core/src/query/execute.rs` (re-export `CollectionPage` and `CollectionQuery` from `crates/core/src/query/mod.rs` and `crates/core/src/lib.rs`)

1. Define `CollectionPage` and `CollectionQuery`:
   ```rust
   /// Page of borrowed resident hits paired with its exact query summary.
   #[derive(Clone, Debug, Eq, PartialEq)]
   pub struct CollectionPage<'a, R> {
       pub summary: QuerySummary,
       pub hits: Vec<Hit<'a, R>>,
   }

   /// Fluent query runner bound to a resident [`Collection`].
   pub struct CollectionQuery<'col, 'rec, 'q, R> {
       collection: &'col Collection<'rec, R>,
       query: std::borrow::Cow<'q, Query<'q>>,
       evidence: Option<crate::EvidenceOptions>,
       cancel: crate::CancelToken,
   }
   ```

2. Add constructors on `impl<'rec, R> Collection<'rec, R>`:
   ```rust
   /// Start a fluent query execution against this resident collection.
   pub fn query<'col, 'q>(&'col self, query: &'q Query<'q>) -> CollectionQuery<'col, 'rec, 'q, R> {
       CollectionQuery {
           collection: self,
           query: std::borrow::Cow::Borrowed(query),
           evidence: None,
           cancel: crate::CancelToken::none(),
       }
   }

   /// Parse a query string and start a fluent query execution against this collection.
   pub fn parse_query<'col>(
       &'col self,
       input: &str,
   ) -> Result<CollectionQuery<'col, 'rec, 'static, R>, Error> {
       Ok(CollectionQuery {
           collection: self,
           query: std::borrow::Cow::Owned(Query::parse(input)?),
           evidence: None,
           cancel: crate::CancelToken::none(),
       })
   }
   ```

3. Implement chainers and terminal methods on `impl<'col, 'rec, 'q, R> CollectionQuery<'col, 'rec, 'q, R>`:
   ```rust
   impl<'col, 'rec, 'q, R> CollectionQuery<'col, 'rec, 'q, R> {
       /// Set the number of matching records to skip.
       pub fn offset(mut self, offset: u64) -> Self {
           self.query.to_mut().offset = offset;
           self
       }

       /// Cap the number of records emitted in the page.
       pub fn limit(mut self, limit: u64) -> Self {
           self.query.to_mut().limit = Some(limit);
           self
       }

       /// Set or clear the page limit.
       pub fn limit_opt(mut self, limit: Option<u64>) -> Self {
           self.query.to_mut().limit = limit;
           self
       }

       /// Attach bounded match evidence to each emitted hit.
       pub fn evidence(mut self, options: crate::EvidenceOptions) -> Self {
           self.evidence = Some(options);
           self
       }

       /// Optionally attach match evidence to each emitted hit.
       pub fn evidence_opt(mut self, options: Option<crate::EvidenceOptions>) -> Self {
           self.evidence = options;
           self
       }

       /// Attach a cooperative cancellation token.
       pub fn cancel(mut self, cancel: &crate::CancelToken) -> Self {
           self.cancel = cancel.clone();
           self
       }

       /// Execute and stream hits to a fallible callback.
       pub fn try_for_each<E>(
           self,
           emit: impl FnMut(Hit<'rec, R>) -> Result<(), E>,
       ) -> Result<QuerySummary, ExecuteError<E>> {
           let query = self.query.as_ref();
           match self.evidence {
               Some(options) => {
                   self.collection
                       .execute_with_evidence_inner(query, options, &self.cancel, emit)
               }
               None => self.collection.execute_inner(query, &self.cancel, emit),
           }
       }

       /// Execute and stream hits to an infallible callback.
       pub fn for_each(self, mut emit: impl FnMut(Hit<'rec, R>)) -> Result<QuerySummary, Error> {
           match self.try_for_each(|hit| {
               emit(hit);
               Ok::<_, std::convert::Infallible>(())
           }) {
               Ok(summary) => Ok(summary),
               Err(ExecuteError::Query(err)) => Err(err),
               Err(ExecuteError::Callback(never)) => match never {},
           }
       }

       /// Execute and collect the page of borrowed hits plus exact summary.
       pub fn collect(self) -> Result<CollectionPage<'rec, R>, Error> {
           let mut hits = Vec::new();
           let summary = self.for_each(|hit| hits.push(hit))?;
           assert_eq!(hits.len() as u64, summary.emitted);
           Ok(CollectionPage { summary, hits })
       }

       /// Count all matching records without emitting any page hits.
       pub fn count(self) -> Result<u64, Error> {
           let summary = self.limit(0).for_each(|_| {})?;
           assert_eq!(summary.emitted, 0);
           Ok(summary.total)
       }

       /// Execute with full diagnostics and stream hits to a fallible callback.
       pub fn try_diagnostics<E>(
           self,
           emit: impl FnMut(Hit<'rec, R>) -> Result<(), E>,
       ) -> Result<QueryDiagnostics, ExecuteError<E>> {
           assert!(
               self.evidence.is_none(),
               "diagnostics cannot be combined with evidence"
           );
           self.collection
               .execute_with_diagnostics_inner(self.query.as_ref(), &self.cancel, emit)
       }

       /// Execute with full diagnostics and stream hits to an infallible callback.
       pub fn diagnostics(
           self,
           mut emit: impl FnMut(Hit<'rec, R>),
       ) -> Result<QueryDiagnostics, Error> {
           match self.try_diagnostics(|hit| {
               emit(hit);
               Ok::<_, std::convert::Infallible>(())
           }) {
               Ok(diag) => Ok(diag),
               Err(ExecuteError::Query(err)) => Err(err),
               Err(ExecuteError::Callback(never)) => match never {},
           }
       }
   }
   ```

4. **Remove** the 6 old public methods on `Collection` (`execute`, `execute_cancellable`, `execute_with_evidence`, `execute_with_evidence_cancellable`, `execute_with_diagnostics`, `execute_with_diagnostics_cancellable`) and keep the 3 private bodies (`execute_inner`, `execute_with_evidence_inner`, `execute_with_diagnostics_inner`).

5. Update `crates/core/src/export/delivery.rs` (line 62) to use `self.query(query).cancel(cancel).try_for_each(...)` and update its doc comments (lines 30–32) to reference `CollectionQuery`, `FileQuery`, and `IndexQuery`.

---

### Step 3: Owned File Result Types, `FileQuery`, and `IndexQuery` (`obj-core`, `#[cfg(feature = "file-ingestion")]`)

1. **`crates/core/src/ingestion/files/delivery.rs`:**
   Add these owned result types (and re-export them from `ingestion/files/mod.rs`, `ingestion/mod.rs`, and `crates/core/src/lib.rs` under `#[cfg(feature = "file-ingestion")]`):
   ```rust
   /// Owned record metadata independent of snapshot borrows.
   #[derive(Clone, Debug, Eq, PartialEq)]
   pub struct OwnedFileHit {
       pub is_raw_fallback: bool,
       pub ordinal: u64,
       pub handle: super::RecordHandle,
       pub id: String,
       pub path: std::path::PathBuf,
       pub range: std::ops::Range<u64>,
       pub version: super::FileVersion,
   }

   impl From<&FileHit<'_>> for OwnedFileHit {
       fn from(hit: &FileHit<'_>) -> Self {
           Self {
               is_raw_fallback: hit.is_raw_fallback,
               ordinal: hit.ordinal,
               handle: hit.handle,
               id: hit.id.to_owned(),
               path: hit.path.to_path_buf(),
               range: hit.range.clone(),
               version: hit.version,
           }
       }
   }

   /// Owned structured hit returned by [`FileQuery::collect`] and [`IndexQuery::collect`].
   #[derive(Clone, Debug, Eq, PartialEq)]
   pub struct OwnedFileResult {
       pub hit: OwnedFileHit,
       pub payload: Option<Vec<u8>>,
       pub record: Option<crate::Value>,
       pub evidence: Option<crate::MatchEvidence>,
   }

   impl OwnedFileResult {
       /// Clone borrowed hit metadata, bytes, and decoded record into an owned result.
       pub fn from_borrowed(result: FileResult<'_, '_>) -> Result<Self, Error> {
           Ok(Self {
               hit: OwnedFileHit::from(&result.hit),
               payload: result.payload.map(<[u8]>::to_vec),
               record: result.record.map(crate::Value::from_record).transpose()?,
               evidence: result.evidence,
           })
       }
   }

   /// Owned raw fallback hit returned by [`FileQuery::collect`] and [`IndexQuery::collect`].
   #[derive(Clone, Debug, Eq, PartialEq)]
   pub struct OwnedRawFallbackResult {
       pub hit: OwnedFileHit,
       pub payload: Option<Vec<u8>>,
       pub error: Option<String>,
       pub failure_kind: Option<super::FailureKind>,
       pub evidence: Option<crate::MatchEvidence>,
   }

   impl OwnedRawFallbackResult {
       /// Clone borrowed raw fallback metadata and bytes into an owned result.
       pub fn from_borrowed(result: RawFallbackResult<'_, '_>) -> Self {
           Self {
               hit: OwnedFileHit::from(&result.hit),
               payload: result.payload.map(<[u8]>::to_vec),
               error: result.error.map(str::to_owned),
               failure_kind: result.failure_kind,
               evidence: result.evidence,
           }
       }
   }

   /// Owned structured and raw result pages paired with the execution summary.
   #[derive(Clone, Debug, Eq, PartialEq)]
   pub struct FilePage {
       pub summary: FileQuerySummary,
       pub hits: Vec<OwnedFileResult>,
       pub raw: Vec<OwnedRawFallbackResult>,
   }
   ```

2. **`crates/core/src/query/files.rs` (`FileQuery`):**
   Define `FileQuery<'col, L: FileLoader>` and re-export it from `crates/core/src/query/mod.rs` and `crates/core/src/lib.rs`:
   ```rust
   /// Fluent query runner bound to one [`FileCollection`].
   pub struct FileQuery<'col, L: FileLoader> {
       collection: &'col FileCollection<L>,
       query: Arc<Query<'static>>,
       delivery: FileDelivery,
       evidence: Option<crate::EvidenceOptions>,
       raw: Option<crate::RawQueryOptions>,
       cancel: crate::CancelToken,
   }
   ```
   Add constructors on `impl<L: FileLoader> FileCollection<L>`:
   ```rust
   /// Start a fluent query execution against this file-backed collection.
   /// Defaults to [`FileDelivery::Locator`].
   pub fn query(&self, query: impl Into<Arc<Query<'static>>>) -> FileQuery<'_, L> {
       FileQuery {
           collection: self,
           query: query.into(),
           delivery: FileDelivery::Locator,
           evidence: None,
           raw: None,
           cancel: crate::CancelToken::none(),
       }
   }

   /// Parse a query string and start a fluent query execution against this collection.
   pub fn parse_query(&self, input: &str) -> Result<FileQuery<'_, L>, Error> {
       Ok(self.query(Query::parse(input)?))
   }
   ```
   Implement on `impl<'col, L: FileLoader> FileQuery<'col, L>`:
   - Chainers:
     - `pub fn delivery(mut self, delivery: FileDelivery) -> Self`
     - `pub fn offset(mut self, offset: u64) -> Self { Arc::make_mut(&mut self.query).offset = offset; self }`
     - `pub fn limit(mut self, limit: u64) -> Self { Arc::make_mut(&mut self.query).limit = Some(limit); self }`
     - `pub fn limit_opt(mut self, limit: Option<u64>) -> Self { Arc::make_mut(&mut self.query).limit = limit; self }`
     - `pub fn evidence(mut self, options: crate::EvidenceOptions) -> Self { self.evidence = Some(options); self }`
     - `pub fn evidence_opt(mut self, options: Option<crate::EvidenceOptions>) -> Self { self.evidence = options; self }`
     - `pub fn raw(mut self, options: crate::RawQueryOptions) -> Self { self.raw = Some(options); self }`
     - `pub fn raw_opt(mut self, options: Option<crate::RawQueryOptions>) -> Self { self.raw = options; self }`
     - `pub fn cancel(mut self, cancel: &crate::CancelToken) -> Self { self.cancel = cancel.clone(); self }`
   - Terminal methods:
     - `pub async fn try_for_each_with_raw<E>(self, emit: impl for<'b> FnMut(FileResult<'col, 'b>) -> Result<(), E>, emit_raw: impl for<'b> FnMut(RawFallbackResult<'col, 'b>) -> Result<(), E>) -> Result<FileQuerySummary, ExecuteError<E>>` — calls `self.collection.execute_sections_with_relations(self.query, None, None, self.delivery, self.evidence, self.raw, &self.cancel, emit, emit_raw).await`.
     - `pub async fn try_for_each<E>(self, emit: impl for<'b> FnMut(FileResult<'col, 'b>) -> Result<(), E>) -> Result<FileQuerySummary, ExecuteError<E>>` — delegates to `self.try_for_each_with_raw(emit, |_| Ok(()))`.
     - `pub async fn for_each_with_raw(self, mut emit: impl for<'b> FnMut(FileResult<'col, 'b>), mut emit_raw: impl for<'b> FnMut(RawFallbackResult<'col, 'b>)) -> Result<FileQuerySummary, Error>` — wraps callbacks with `Ok::<_, std::convert::Infallible>(())` and unwraps `Infallible`.
     - `pub async fn for_each(self, mut emit: impl for<'b> FnMut(FileResult<'col, 'b>)) -> Result<FileQuerySummary, Error>` — delegates to `self.for_each_with_raw(emit, |_| {})`.
     - `pub async fn collect(self) -> Result<crate::FilePage, Error>`:
       ```rust
       pub async fn collect(self) -> Result<crate::FilePage, Error> {
           let mut hits = Vec::new();
           let mut raw = Vec::new();
           let summary = self
               .try_for_each_with_raw(
                   |res| {
                       hits.push(crate::OwnedFileResult::from_borrowed(res)?);
                       Ok(())
                   },
                   |res| {
                       raw.push(crate::OwnedRawFallbackResult::from_borrowed(res));
                       Ok(())
                   },
               )
               .await
               .map_err(|err| match err {
                   ExecuteError::Query(e) | ExecuteError::Callback(e) => e,
               })?;
           assert_eq!(hits.len() as u64, summary.emitted);
           assert_eq!(raw.len() as u64, summary.raw_emitted);
           Ok(crate::FilePage { summary, hits, raw })
       }
       ```
     - `pub async fn count(self) -> Result<u64, Error>`:
       ```rust
       pub async fn count(self) -> Result<u64, Error> {
           let summary = self
               .delivery(FileDelivery::Locator)
               .limit(0)
               .raw_opt(None)
               .for_each(|_| {})
               .await?;
           assert_eq!(summary.emitted, 0);
           Ok(summary.total)
       }
       ```
   - **Remove** the 6 old public `FileCollection::execute*` methods (`execute`, `execute_cancellable`, `execute_with_evidence`, `execute_with_evidence_cancellable`, `execute_with_raw`, `execute_with_raw_cancellable`).
   - Update `crates/core/src/ingestion/files/mod.rs` (around line 371) and `crates/core/src/query/files.rs` (`export_json`) to call `self.query(...)`.

3. **`crates/core/src/query/relation.rs` (`IndexQuery`):**
   Define `IndexQuery<'idx, L: IndexLoader>` (re-export from `query/mod.rs` and `crates/core/src/lib.rs`) with the **exact same** chainer methods and **exact same** 6 terminal methods as `FileQuery`:
   ```rust
   /// Fluent query runner bound to one named collection inside a [`FileIndex`].
   pub struct IndexQuery<'idx, L: IndexLoader> {
       index: &'idx FileIndex<L>,
       collection: &'idx str,
       query: Arc<Query<'static>>,
       delivery: FileDelivery,
       evidence: Option<crate::EvidenceOptions>,
       raw: Option<crate::RawQueryOptions>,
       cancel: CancelToken,
   }
   ```
   Constructors on `impl<L: IndexLoader> FileIndex<L>`:
   - `pub fn query<'a>(&'a self, collection: &'a str, query: impl Into<Arc<Query<'static>>>) -> IndexQuery<'a, L>`
   - `pub fn parse_query<'a>(&'a self, collection: &'a str, input: &str) -> Result<IndexQuery<'a, L>, Error>`
   - `try_for_each_with_raw` calls the existing internal relation-execution body (renamed to `execute_sections_inner`).
   - **Remove** the 4 old public `FileIndex::execute*` methods (`execute`, `execute_cancellable`, `execute_with_evidence_cancellable`, `execute_with_raw_cancellable`).
   - Update `FileIndex::export_json` (around line 320) to use `self.query(...)`.

---

### Step 4: Unified Schema-on-Loader API in `obj-loader-json`

**File:** `crates/loader-json/src/lib.rs` (and `crates/loader-json/src/index.rs` if needed — note: `build_into` goes directly on `impl JsonLoader` in `lib.rs` to avoid Rust orphan rules!)

1. Add `settings: Settings` field to `struct JsonLoader` (initialized to `Settings::default()` in `JsonLoader::new`).
   - **Do NOT touch `JSON_LOADER_CONFIG_VERSION` (`3`) or `encode_config` / `decode_config`** — `FileCollection` and `FileIndex` already persist `Settings` in `manifest.bin`!
2. Add these fluent methods on `impl JsonLoader`:
   ```rust
   /// Replace the collection index settings carried by this loader.
   pub fn settings(mut self, settings: Settings) -> Self {
       self.settings = settings;
       self
   }

   /// Borrow the collection index settings carried by this loader.
   pub fn configured_settings(&self) -> &Settings {
       &self.settings
   }

   /// Enable or disable whole-record automatic FTS indexing on this loader's settings.
   pub fn auto_fts(mut self, enabled: bool) -> Self {
       self.settings.auto_fts = enabled;
       self
   }

   /// Parse `path` and add it to the indexed field list (deduplicated).
   pub fn index_field(mut self, path: &str) -> Result<Self, Error> {
       self.settings = self.settings.parse_field(path)?;
       Ok(self)
   }

   /// Parse and add multiple field paths to the indexed field list.
   pub fn index_fields<I, S>(mut self, paths: I) -> Result<Self, Error>
   where
       I: IntoIterator<Item = S>,
       S: AsRef<str>,
   {
       self.settings = self.settings.parse_fields(paths)?;
       Ok(self)
   }

   /// Declare a semantic field type on `path` AND index `path` in one call.
   pub fn index_typed_field(self, path: &str, ty: FieldType) -> Result<Self, Error> {
       let parsed = FieldPath::parse(path)?;
       let loader = self.with_field_type(parsed.clone(), ty)?;
       Ok(loader.add_indexed_path(parsed))
   }

   /// Declare `path` as an identifier field (`FieldType::Id`) AND index it in one call.
   pub fn index_id_field(self, path: &str) -> Result<Self, Error> {
       self.index_typed_field(path, FieldType::Id)
   }

   /// Declare `path` as a relation to `target` AND index `path` in one call.
   pub fn index_relation(self, path: &str, target: impl Into<String>) -> Result<Self, Error> {
       let target = target.into();
       if target.is_empty() {
           return Err(Error::InvalidPredicate("relation target cannot be empty"));
       }
       let parsed = FieldPath::parse(path)?;
       let loader = self.with_relation(parsed.clone(), Some(target))?;
       Ok(loader.add_indexed_path(parsed))
   }

   fn add_indexed_path(mut self, path: FieldPath) -> Self {
       self.settings = self.settings.field(path);
       self
   }

   /// Build a [`FileCollection`] using the `Settings` configured on this loader.
   pub async fn build(self, options: BuildOptions) -> Result<FileCollection<Self>, Error> {
       let settings = self.settings.clone();
       FileCollection::build(self, settings, options).await
   }

   /// Open a persisted [`FileCollection`] cache using the `Settings` configured on this loader.
   pub fn open(
       self,
       options: BuildOptions,
       cache_dir: impl AsRef<Path>,
       cache_options: obj_core::CacheOptions,
   ) -> Result<FileCollection<Self>, obj_core::OpenError> {
       let settings = self.settings.clone();
       FileCollection::open(self, settings, options, cache_dir, cache_options)
   }

   /// Build this loader as a named collection inside `index` using its configured `Settings`.
   pub async fn build_into(
       self,
       index: &mut JsonIndex,
       name: impl Into<String>,
       options: BuildOptions,
   ) -> Result<(), Error> {
       let settings = self.settings.clone();
       index.build_collection(name, self, settings, options).await
   }
   ```
   - Keep `with_field_type`, `field_types`, `with_id_field`, `with_relation`, `relations` untouched so callers (like `obj.json` in `obj-cli`) can still declare **unindexed** typed fields or unindexed relations when explicitly desired!
   - Update the crate-level doctest in `crates/loader-json/src/lib.rs` (lines 3–14) to showcase `.index_field("year")?.build(BuildOptions::default()).await?`.

---

### Step 5: Adopt the New APIs in `obj-cli`

1. **`crates/cli/src/config.rs`:**
   - In `CollectionSpec::make_loader`: attach `.settings(self.settings.clone())` to the returned `JsonLoader`.
   - Use `FieldPath::parse(...)` instead of `FieldPath::from_str(...)`.
2. **`crates/cli/src/runner.rs`:**
   - In `build_index` (line 548): use `spec.make_loader()?.build_into(&mut index, spec.name.clone(), config.build_options).await`.
   - In `collect_sections` (line 711) and `Candidates::collect` (line 1015): replace `index.execute_with_raw_cancellable(...)` with:
     ```rust
     index
         .query(name, query)
         .delivery(delivery)
         .evidence_opt(evidence.structured())
         .raw(raw)
         .cancel(cancel)
         .try_for_each_with_raw(|res| ..., |r| ...)
         .await
     ```
   - Add a `WorkspaceQuery<'ws, 'sel, 'q>` builder on `Workspace` replacing `Workspace::execute`, `Workspace::execute_cancellable`, `Workspace::execute_with_options`, and `Workspace::execute_sections`:
     ```rust
     /// Fluent query runner bound to a [`Workspace`].
     pub struct WorkspaceQuery<'ws, 'sel, 'q> {
         workspace: &'ws Workspace,
         selected: &'sel [String],
         query: &'q Query<'static>,
         delivery: FileDelivery,
         evidence: SectionEvidence,
         cancel: obj_core::CancelToken,
     }
     ```
     With `Workspace::query(&self, selected_names, query) -> WorkspaceQuery`, `.delivery(...)`, `.evidence(Option<EvidenceOptions>)`, `pub(crate) fn section_evidence(mut self, evidence: SectionEvidence) -> Self`, `.cancel(&CancelToken)`, and `pub async fn run(self) -> Result<ExecutedQuery, RunError>`!
   - Update `crates/cli/src/lib.rs:334` to call `self.ws.query(self.selected, &query).delivery(delivery).section_evidence(evidence).cancel(self.cancel).run().await?`.
   - Update `crates/cli/src/runner.test.rs` to call `ws.query(&["a".into(), "b".into()], &q).delivery(...).run().await`!
3. **`crates/cli/src/runner/stream.rs`:**
   - Replace BOTH `index.execute_with_raw_cancellable(...)` calls (lines 152 and 300) with `index.query(name, ...).delivery(...).evidence_opt(...).raw(...).cancel(cancel).try_for_each_with_raw(...)`!

---

### Step 6: Mechanical Migration of All Remaining Callers, Examples & Tests

Because the old `execute*` methods were removed in Steps 2–3, run `cargo check --workspace --all-targets --all-features --locked --offline` and `cargo check -p obj-core --no-default-features --locked --offline` to list every remaining call site, and apply this exact 1-to-1 translation:

| Old Call | Replacement |
| --- | --- |
| `col.execute(&q, \|h\| { ...; Ok::<_, _>(()) })` | `col.query(&q).for_each(\|h\| { ... })` (or `col.query(&q).collect()`) |
| `col.execute(&q, fallible)` | `col.query(&q).try_for_each(fallible)` |
| `col.execute_cancellable(&q, &tok, fallible)` | `col.query(&q).cancel(&tok).try_for_each(fallible)` |
| `col.execute_with_evidence(&q, ev, \|h\| { ... })` | `col.query(&q).evidence(ev).for_each(\|h\| { ... })` |
| `col.execute_with_evidence_cancellable(&q, ev, &tok, f)` | `col.query(&q).evidence(ev).cancel(&tok).try_for_each(f)` |
| `col.execute_with_diagnostics(&q, \|h\| { ... })` | `col.query(&q).diagnostics(\|h\| { ... })` |
| `col.execute_with_diagnostics_cancellable(&q, &tok, f)` | `col.query(&q).cancel(&tok).try_diagnostics(f)` |
| `fcol.execute(q, d, \|r\| { ...; Ok::<_, _>(()) })` | `fcol.query(q).delivery(d).for_each(\|r\| { ... })` (or `.collect()` / `.count()`) |
| `fcol.execute(q, d, fallible)` | `fcol.query(q).delivery(d).try_for_each(fallible)` |
| `fcol.execute_cancellable(q, d, &tok, f)` | `fcol.query(q).delivery(d).cancel(&tok).try_for_each(f)` |
| `fcol.execute_with_evidence(q, d, ev, f)` | `fcol.query(q).delivery(d).evidence(ev).try_for_each(f)` |
| `fcol.execute_with_evidence_cancellable(q, d, ev, &tok, f)` | `fcol.query(q).delivery(d).evidence(ev).cancel(&tok).try_for_each(f)` |
| `fcol.execute_with_raw(q, d, ev, raw, f1, f2)` | `fcol.query(q).delivery(d).evidence_opt(ev).raw(raw).try_for_each_with_raw(f1, f2)` |
| `fcol.execute_with_raw_cancellable(q, d, ev, raw, &tok, f1, f2)` | `fcol.query(q).delivery(d).evidence_opt(ev).raw(raw).cancel(&tok).try_for_each_with_raw(f1, f2)` |
| `index.execute(name, q, d, f)` | `index.query(name, q).delivery(d).try_for_each(f)` (or `.for_each` / `.collect`) |
| `index.execute_cancellable(name, q, d, &tok, f)` | `index.query(name, q).delivery(d).cancel(&tok).try_for_each(f)` |
| `index.execute_with_evidence_cancellable(name, q, d, ev, &tok, f)` | `index.query(name, q).delivery(d).evidence(ev).cancel(&tok).try_for_each(f)` |
| `index.execute_with_raw_cancellable(name, q, d, ev, raw, &tok, f1, f2)` | `index.query(name, q).delivery(d).evidence_opt(ev).raw(raw).cancel(&tok).try_for_each_with_raw(f1, f2)` |

Also update:
- `crates/core/src/lib.rs` doctest (`Path::field("year")`, `Settings::new().field(...)`, `catalog.query(&query).for_each(...)`).
- `crates/loader-json/examples/bench_amazon_reviews.rs` (`Path::field("rating")`, `col.query(query).delivery(FileDelivery::Locator).for_each(|_| {})`).
- `crates/loader-json/examples/musenalm.rs` and `crates/loader-json/examples/bench_musenalm_json/{main,extended,relations}.rs`.
- `crates/core/examples/bench_file_ingestion.rs` and `crates/core/examples/bench_slot_intersections.rs`.

---

## 3. Explicit New Tests (All in `.test.rs` Files)

1. **`crates/core/src/model/model.test.rs`:**
   - `path_and_settings_ergonomic_builders`:
     - Verify `Path::root()`, `Path::field("@context")` (literal key with special chars), `Path::from_keys(["a", "b"])`, `Path::parse("a[*].b[0]")`, and `.key().each().index()` chaining match hand-built `Path(vec![...])`.
     - Verify `Settings::new().field(...).parse_field(...).parse_fields([...]).auto_fts(false)` deduplicates repeated paths and preserves insertion order.

2. **`crates/core/src/query/query.test.rs`:**
   - `collection_query_builder_collect_for_each_count_and_diagnostics`:
     - Exercise `col.parse_query("year >= 1800 SORT BY year ASC")?.offset(1).limit(2).collect()?`, `.for_each(...)`, `.count()?`, `.evidence(...).collect()?`, `.cancel(&cancelled).for_each(...)` (returns `Err(Error::Cancelled)`), and `.diagnostics(...)`.

3. **`crates/core/src/ingestion/files/files.test.rs` & `crates/core/src/query/relation.test.rs`:**
   - `file_query_builder_collect_count_raw_and_cancel`:
     - Verify `col.parse_query(...)?.delivery(FileDelivery::BytesAndRecord).offset(1).limit(3).evidence(...).raw(...).collect().await?` populates `FilePage { summary, hits, raw }` with owned `OwnedFileHit`, `payload: Some(...)`, `record: Some(Value)`, and `evidence: Some(...)`.
     - Verify `col.parse_query(...)?.count().await?` returns exact `total` with zero emitted hits.
     - Verify `for_each`, `for_each_with_raw`, `try_for_each` (propagating callback error), and `cancel` work identically.
   - `index_query_builder_collect_count_and_relations`:
     - Verify `index.parse_query("contents", "entry.year >= 1800")?.limit(5).delivery(FileDelivery::Record).collect().await?` and `.count().await?`.

4. **`crates/loader-json/src/loader.test.rs` & `crates/loader-json/src/index.test.rs`:**
   - `json_loader_unified_schema_build_open_and_build_into`:
     - Configure one `JsonLoader` using `.index_fields(["year", "rating"])?.index_typed_field("published", FieldType::Date)?.index_id_field("code")?.index_relation("entry", "entries")?.auto_fts(false)`.
     - Verify `.build(BuildOptions::default()).await?`, `save()`, `.open(...)`, and `.build_into(&mut index, "docs", BuildOptions::default()).await?` all produce covering indexes on every declared field, typed domain postings on `published`/`code`, and relation postings on `entry`, with zero duplicate entries in `col.settings().fields`.
     - Verify `index_relation("entry", "")` returns `Err`.

---

## 4. Mandatory Validation & Benchmark Commands

Run all commands in `../obj-integration-ergonomic-query-and-path-api` with `--locked --offline`:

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

### Benchmark Parity Check
Run `bench_musenalm_json --legacy-only` (release build) and confirm 150/150 exact counts/page sizes and zero latency regression (the builders are thin zero-cost wrappers over the same execution engine).

---

## 5. Non-Goals

- Do **not** change any on-disk `.idx`, `manifest.bin`, `index.bin`, or `JsonLoader` config version/format.
- Do **not** alter `FileLoader` trait methods in this task.
- Do **not** modify `docs/human/`.

## Implementation report

Completed on 2026-12-03. Task `ergonomic-query-and-path-api` was implemented in
`5591234b7a` on `integration/ergonomic-query-and-path-api`, based on `eea312dea6`.

Resident collections, file collections and named index collections now expose fluent query
builders. Resident pages borrow the original records. File pages own the selected metadata,
payload, decoded record and evidence, including separately paginated raw fallback results.
The streaming terminals call the existing execution engine. Count requests set a zero page limit.

The CLI workspace, stream and JSON export paths, examples and tests use the new API. The CLI
builder lives on the existing `OpenedWorkspace` type. Path and settings builders support literal
keys, parsed paths and ordered field deduplication. JSON loaders carry settings through build,
open and named collection construction. The new `build_into` method returns unit after a successful
core build, as specified. This implementation preserves the file and loader wire formats.

### Validation

The mandatory commands in section 4 all passed on Linux x86_64 with Rust 1.100.0. Both migration
checks from step 6 also passed. All Cargo dependency resolution used the locked, offline workspace.

| Check | Result |
| --- | --- |
| Formatting and the three Clippy configurations | Passed, with warnings denied in Clippy |
| Workspace tests, all targets and features | 464 passed (360 core, 48 JSON loader, 56 CLI) |
| Core without default features | 187 unit tests and 2 doctests passed |
| CLI without default features, all targets | 37 passed |
| Workspace doctests with all features | 6 passed |

Tests cover ordered path deduplication, resident pagination and evidence, exact counts,
cancellation, callback errors, independent raw result delivery, relation traversal, and typed
index coverage after building and reopening a JSON cache or building into a named index.

### Release benchmark

Built each revision with
`cargo build --release -p obj-loader-json --example bench_musenalm_json --locked --offline`
and ran its `target/release/examples/bench_musenalm_json --legacy-only` binary against the
repository Musenalm fixture (148,486 records). After a warm-up for each binary, nine measured
runs per revision alternated execution order. Each run checked all 150 expected counts and
page sizes and produced identical per-query totals and emitted counts across both revisions.

| Revision | Median query pass | Measured range |
| --- | ---: | ---: |
| Base | 686.8 ms | 673.2–697.1 ms |
| Integration | 674.0 ms | 663.3–793.9 ms |

The median was 1.9% lower on the integration revision. Individual wall-clock samples varied.

The implementation used one integration worktree and no subtask branches. The worktree at
`/home/simon/source/obj-integration-ergonomic-query-and-path-api` is retained for merge review.

### Review follow-up (`51293bfaf9`)

- Split `IndexQuery<'idx, 'name, L>` lifetimes so `FileResult<'idx, 'b>` borrows the index
  independently of the collection name `&str`, and relaxed `LightCandidates::collect` in `obj-cli`.
- Cleared attached evidence in `CollectionQuery::count`, `FileQuery::count`, and `IndexQuery::count`.
- Documented `JsonLoader::configured_settings()` behavior on loaders decoded from a persisted
  `JsonIndex`.
- Wrapped a 131-column line in `crates/core/src/ingestion/files/delivery.test.rs` and added test
  coverage for `Settings::with_fields`, `Query` fluent setters, `.evidence(...).count()`, and
  decoupled `IndexQuery` lifetimes.
- Re-ran the full section 4 validation matrix (`cargo fmt --all --check`, all 3 Clippy configs
  with `-D warnings`, workspace tests with all features, `obj-core` and `obj-cli` with
  `--no-default-features`, and workspace doctests) — all passed.
