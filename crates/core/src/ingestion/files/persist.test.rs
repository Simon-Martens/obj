//! Exhaustive tests for on-disk segment persistence (`save` / `open`) and zero-copy `mmap`.
use super::*;
use crate::{
    CaseSensitivity, Comparison, Literal, Operand, PathStep, Quantifier, Query, Sort,
    SortDirection, Term, storage::Store,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    convert::Infallible,
    fs,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, SystemTime},
};

/// Private temporary directory removed on drop, even when an assertion fails.
pub(super) struct TestDir(pub(super) PathBuf);

impl TestDir {
    pub(super) fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "obj-persist-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    pub(super) fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.path(name);
        fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Shared loader counter recording `FileLoader::records()` disk parses.
#[derive(Default)]
struct OpenTracker {
    disk_opens: AtomicUsize,
    single_batch: std::sync::atomic::AtomicBool,
    interrupt: std::sync::Mutex<Option<(PathBuf, Option<crate::CancelSource>)>>,
}

impl OpenTracker {
    fn reset(&self) {
        self.disk_opens.store(0, Ordering::SeqCst);
    }

    fn disk_opens(&self) -> usize {
        self.disk_opens.load(Ordering::SeqCst)
    }
}

/// Directory-scanning JSON/JSONL loader supporting inline records and deterministic path order.
pub(super) struct PersistJsonLoader {
    dir: PathBuf,
    path_order: bool,
    tracker: Arc<OpenTracker>,
}

impl PersistJsonLoader {
    pub(super) fn new(dir: &TestDir) -> Self {
        Self::with_tracker(dir).0
    }

    fn with_tracker(dir: &TestDir) -> (Self, Arc<OpenTracker>) {
        let tracker = Arc::new(OpenTracker::default());
        let loader = Self {
            dir: dir.0.clone(),
            path_order: true,
            tracker: tracker.clone(),
        };
        (loader, tracker)
    }
}

/// A parsed record with independent derived title and ID search spans.
struct PersistRow<'a>(&'a Value);

impl Record for PersistRow<'_> {
    fn read(&self, emit: &mut crate::Visitor<'_>) -> Result<(), Error> {
        self.0.read(emit)
    }

    fn read_fts(&self, index: &str, sink: &mut crate::FtsSink<'_>) -> Result<(), Error> {
        match index {
            "custom_norm" if self.0["title"] == "Normalized Word" => {
                let _ = sink.emit("normalized_word")?;
            }
            "ids" => {
                if let Some(id) = self.0["id"].as_str() {
                    let _ = sink.emit(id)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Emit every non-empty JSONL record from `input` with exact byte ranges.
fn emit_jsonl(
    input: FileInput<'_>,
    fallback_id: Option<&str>,
    mut emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut offset = 0usize;
    for chunk in input.bytes.split(|&byte| byte == b'\n') {
        let start = offset as u64;
        let end = (offset + chunk.len()) as u64;
        offset += chunk.len() + 1;
        if chunk.is_empty() {
            continue;
        }
        let value: Value =
            serde_json::from_slice(chunk).map_err(|err| Error::FileSchema(err.to_string()))?;
        let id = value["id"]
            .as_str()
            .or(fallback_id)
            .ok_or_else(|| Error::FileSchema("missing string id".into()))?;
        emit(start..end, id, &[], &PersistRow(&value))?;
    }
    Ok(())
}

impl FileLoader for PersistJsonLoader {
    type Scratch = crate::TextScratch;

    async fn discover(&self, sender: Discovery) -> Result<(), Error> {
        let mut paths = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let path = entry?.path();
            let ext = path.extension().and_then(|e| e.to_str());
            if matches!(ext, Some("json" | "jsonl")) {
                paths.push(path);
            }
        }
        paths.sort();
        if self.tracker.single_batch.load(Ordering::Relaxed) {
            return sender.send(paths).await;
        }
        sender.ordered(paths.into_iter()).await
    }

    fn path_order(&self) -> bool {
        self.path_order
    }

    async fn records(
        &self,
        input: FileInput<'_>,
        _: &mut crate::TextScratch,
        emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        if input.path.ends_with("reverse.jsonl") && input.bytes == b"01" {
            let mut emit = emit;
            emit(1..2, "second", &[], &json!({}))?;
            return emit(0..1, "first", &[], &json!({}));
        }
        if input.bytes == b"stop after spill"
            && let Some((dir, cancel)) = self.tracker.interrupt.lock().unwrap().take()
        {
            assert!(fs::read_dir(dir).unwrap().flatten().any(|e| {
                e.file_name().to_string_lossy().starts_with(".build-")
                    && list_cache_files(&e.path())
                        .iter()
                        .any(|n| n.ends_with(".idx"))
            }));
            if let Some(source) = cancel {
                source.cancel();
                return Ok(());
            }
            return Err(Error::Storage("injected loader failure".into()));
        }
        self.tracker.disk_opens.fetch_add(1, Ordering::SeqCst);
        emit_jsonl(input, None, emit)
    }

    async fn inline_records(
        &self,
        id: &str,
        input: FileInput<'_>,
        _: &mut crate::TextScratch,
        emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        emit_jsonl(input, Some(id), emit)
    }

    fn decode(
        &self,
        _: FileHit<'_>,
        bytes: &[u8],
        _: &mut crate::TextScratch,
        emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let value: Value =
            serde_json::from_slice(bytes).map_err(|e| Error::Reader(e.to_string()))?;
        emit(&PersistRow(&value))
    }

    async fn scan(
        &self,
        query: ScanQuery<'_>,
        bytes: &[u8],
        scratch: &mut crate::TextScratch,
    ) -> Result<ScanResult, Error> {
        let value: Value =
            serde_json::from_slice(bytes).map_err(|e| Error::Reader(e.to_string()))?;
        query.evaluate(&PersistRow(&value), scratch)
    }
}

/// Owned snapshot of one delivered `FileResult` for exact parity comparisons.
#[derive(Clone, Debug, Eq, PartialEq)]
struct OwnedHit {
    ordinal: u64,
    handle: RecordHandle,
    id: String,
    path: PathBuf,
    range: Range<u64>,
    version: FileVersion,
    payload: Option<Vec<u8>>,
}

/// Owned snapshot of one `FileEntry` for exact `files()` parity comparisons.
#[derive(Clone, Debug, Eq, PartialEq)]
struct OwnedFileEntry {
    path: PathBuf,
    version: Option<FileVersion>,
    status: OwnedFileStatus,
}

/// Owned mirror of `FileStatus` implementing `Eq` for exact parity assertions.
#[derive(Clone, Debug, Eq, PartialEq)]
enum OwnedFileStatus {
    Parsing,
    Indexed(usize),
    Failed(PathBuf, Option<FileVersion>, FailureKind, String),
}

/// Saved file identity `(inode, modified)` used to prove untouched segment files are not rewritten.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileStamp {
    #[cfg(unix)]
    ino: u64,
    modified: SystemTime,
}

/// Fixture handles and paths created for the full Milestone 4 round-trip parity test.
struct RoundtripFixture {
    multi_path: PathBuf,
    multi_ranges: Vec<(String, Range<u64>)>,
    removed_path: PathBuf,
    removed_range: Range<u64>,
    single_path: PathBuf,
    single_range: Range<u64>,
    failed_path: PathBuf,
    deleted_handle: RecordHandle,
    live_handles: Vec<RecordHandle>,
}

fn file_stamp(path: &Path) -> FileStamp {
    let meta = fs::metadata(path).unwrap();
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(&meta);
    FileStamp {
        #[cfg(unix)]
        ino,
        modified: meta.modified().unwrap(),
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(2)
        .build()
        .unwrap()
}

pub(super) fn opts(max_workers: usize, segment_records: Option<u32>) -> BuildOptions {
    BuildOptions {
        max_workers: NonZeroUsize::new(max_workers),
        segment_records,
        ..BuildOptions::default()
    }
}

fn field(name: &str) -> crate::Path {
    crate::Path(vec![PathStep::Key(name.into())])
}

pub(super) fn base_settings() -> Settings {
    Settings {
        fields: vec![field("group"), field("score")],
        auto_fts: true,
        ..Default::default()
    }
}

fn roundtrip_settings() -> Settings {
    Settings {
        fields: vec![
            field("group"),
            field("score"),
            field("scalar"),
            field("val"),
            field("empty_field"),
        ],
        auto_fts: true,
        ..Default::default()
    }
}

fn cmp_term(path: &str, comparison: Comparison, literal: Literal<'static>) -> Term<'static> {
    Term::Predicate {
        path: field(path).into(),
        comparison,
        quantifier: Quantifier::Any,
        operand: Operand::Literal(literal),
    }
}

fn query_of(terms: Vec<Term<'static>>) -> Query<'static> {
    Query {
        terms,
        ..Query::default()
    }
}

fn make_simple_doc(id: &str, group: &str, score: i64, rank: i64, body: &str) -> String {
    json!({
        "id": id,
        "group": group,
        "score": score,
        "rank": rank,
        "tag": format!("tag-{group}"),
        "body": body,
    })
    .to_string()
}

fn write_numbered_docs(dir: &TestDir, count: usize) -> Vec<(PathBuf, String)> {
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let id = format!("doc-{i:03}");
        let group = if i % 2 == 0 { "alpha" } else { "beta" };
        let body = if i % 3 == 0 {
            format!("needle café payload {i}")
        } else {
            format!("haystack payload {i}")
        };
        let doc = make_simple_doc(&id, group, i as i64 - 50, (1000 - i) as i64, &body);
        let path = dir.write(&format!("f{i:03}.json"), doc.as_bytes());
        out.push((path, doc));
    }
    out
}

fn scalar_variant_value(index: usize) -> Value {
    match index % 13 {
        0 => Value::Null,
        1 => json!(false),
        2 => json!(true),
        3 => json!(-42.5),
        4 => json!(-10),
        5 => json!(0),
        6 => json!(0.25),
        7 => json!(12.375),
        8 => json!(100),
        9 => json!(""),
        10 => json!("café"),
        11 => json!("日本語"),
        _ => json!("naïve"),
    }
}

fn mixed_variant_value(index: usize) -> Value {
    match index % 14 {
        10 => json!([]),
        11 => json!([1, 2]),
        12 => json!({}),
        13 => json!({"k": 1}),
        _ => scalar_variant_value(index),
    }
}

fn make_rich_doc(index: usize, id: &str) -> String {
    let group = match index % 3 {
        0 => "alpha",
        1 => "beta",
        _ => "gamma",
    };
    let score = match index % 5 {
        0 => json!(-42.5 + index as f64),
        1 => json!(0),
        2 => json!(12.375),
        3 => json!(-(index as i64)),
        _ => json!(index as i64 * 10),
    };
    let body = match index % 4 {
        0 => format!("Needle Café {index} 日本語"),
        1 => format!("quasar naïve {index}"),
        2 => format!("zebra signal {index}"),
        _ => format!("plain record {index}"),
    };
    json!({
        "id": id,
        "group": group,
        "score": score,
        "scalar": scalar_variant_value(index),
        "val": mixed_variant_value(index),
        "rank": (500 - index as i64),
        "note": if index.is_multiple_of(7) { "scan_hit" } else { "scan_other" },
        "body": body,
    })
    .to_string()
}

fn write_roundtrip_dataset(
    dir: &TestDir,
) -> (PathBuf, Vec<(String, Range<u64>)>, PathBuf, PathBuf) {
    // 136 single-record files guarantee >= 2 full 64-record segments plus a 3rd partial segment.
    let mut single_path = PathBuf::new();
    for i in 0..136 {
        let id = if i == 10 || i == 90 {
            "dup-id".to_owned()
        } else {
            format!("rec-{i:03}")
        };
        let doc = make_rich_doc(i, &id);
        let path = dir.write(&format!("d{i:03}.json"), doc.as_bytes());
        if i == 5 {
            single_path = path;
        }
    }
    // Multi-record JSONL file including a duplicate ID and diverse scalar variants.
    let mut jsonl = String::new();
    let mut multi_ranges = Vec::new();
    for j in 0..8 {
        if j > 0 {
            jsonl.push('\n');
        }
        let start = jsonl.len() as u64;
        let id = if j == 3 {
            "dup-id".to_owned()
        } else {
            format!("multi-{j:02}")
        };
        let line = make_rich_doc(140 + j, &id);
        jsonl.push_str(&line);
        multi_ranges.push((id, start..jsonl.len() as u64));
    }
    let multi_path = dir.write("m_multi.jsonl", jsonl.as_bytes());
    let failed_path = dir.write("z_broken.json", b"{broken_failed_payload_token");
    (multi_path, multi_ranges, single_path, failed_path)
}

async fn run_query<L: FileLoader>(
    col: &FileCollection<L>,
    query: Query<'static>,
    delivery: FileDelivery,
) -> (Vec<OwnedHit>, FileQuerySummary) {
    let mut hits = Vec::new();
    let summary = col
        .query(query)
        .delivery(delivery)
        .for_each(|res| {
            hits.push(OwnedHit {
                ordinal: res.hit.ordinal,
                handle: res.hit.handle,
                id: res.hit.id.to_owned(),
                path: res.hit.path.to_path_buf(),
                range: res.hit.range,
                version: res.hit.version,
                payload: res.payload.map(|b| b.to_vec()),
            });
        })
        .await
        .unwrap();
    assert_eq!(summary.emitted, hits.len() as u64);
    assert_eq!(summary.revision, col.revision());
    (hits, summary)
}

async fn assert_query_parity<L: FileLoader>(
    expected: &FileCollection<L>,
    actual: &FileCollection<L>,
    query: Query<'static>,
) {
    for delivery in [FileDelivery::Locator, FileDelivery::Bytes] {
        let (exp_hits, exp_sum) = run_query(expected, query.clone(), delivery).await;
        let (act_hits, act_sum) = run_query(actual, query.clone(), delivery).await;
        assert_eq!(act_sum.total, exp_sum.total, "total mismatch for {query:?}");
        assert_eq!(
            act_sum.emitted, exp_sum.emitted,
            "emitted mismatch for {query:?}"
        );
        assert_eq!(
            act_sum.revision, exp_sum.revision,
            "revision mismatch for {query:?}"
        );
        assert_eq!(act_hits, exp_hits, "hits mismatch for {query:?}");
    }
}

fn owned_hits(hits: Vec<FileHit<'_>>) -> Vec<OwnedHit> {
    hits.into_iter()
        .map(|h| OwnedHit {
            ordinal: h.ordinal,
            handle: h.handle,
            id: h.id.to_owned(),
            path: h.path.to_path_buf(),
            range: h.range,
            version: h.version,
            payload: None,
        })
        .collect()
}

fn owned_file_entries<L: FileLoader>(col: &FileCollection<L>) -> Vec<OwnedFileEntry> {
    let mut entries: Vec<_> = col
        .files()
        .map(|entry| OwnedFileEntry {
            path: entry.path.to_path_buf(),
            version: entry.version,
            status: match entry.status {
                FileStatus::Parsing => OwnedFileStatus::Parsing,
                FileStatus::Indexed(n) => OwnedFileStatus::Indexed(n),
                FileStatus::Failed(f) => OwnedFileStatus::Failed(
                    f.path.to_path_buf(),
                    f.version,
                    f.kind,
                    f.message.to_string(),
                ),
            },
        })
        .collect();
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    entries
}

fn owned_failures(
    failures: &[FailedFile],
) -> Vec<(PathBuf, Option<FileVersion>, FailureKind, String)> {
    failures
        .iter()
        .map(|f| {
            (
                f.path.to_path_buf(),
                f.version,
                f.kind,
                f.message.to_string(),
            )
        })
        .collect()
}

fn eq_q(path: &str, literal: Literal<'static>) -> Query<'static> {
    query_of(vec![cmp_term(path, Comparison::Eq, literal)])
}

fn scalar_eq_queries() -> Vec<Query<'static>> {
    let mut obj = BTreeMap::new();
    obj.insert("k".into(), Literal::Number("1".into()));
    let arr = vec![Literal::Number("1".into()), Literal::Number("2".into())];
    vec![
        eq_q("scalar", Literal::Null),
        eq_q("scalar", Literal::Bool(false)),
        eq_q("scalar", Literal::Bool(true)),
        eq_q("scalar", Literal::Number("-42.5".into())),
        eq_q("scalar", Literal::Number("0".into())),
        eq_q("scalar", Literal::Number("0.25".into())),
        eq_q("scalar", Literal::Number("12.375".into())),
        eq_q("scalar", Literal::Number("100".into())),
        eq_q("scalar", Literal::String("".into())),
        eq_q("scalar", Literal::String("café".into())),
        eq_q("scalar", Literal::String("日本語".into())),
        eq_q("val", Literal::Array(vec![])),
        eq_q("val", Literal::Array(arr)),
        eq_q("val", Literal::Object(BTreeMap::new())),
        eq_q("val", Literal::Object(obj)),
    ]
}

fn range_and_fts_queries() -> Vec<Query<'static>> {
    vec![
        query_of(vec![cmp_term(
            "score",
            Comparison::Lt,
            Literal::Number("0".into()),
        )]),
        query_of(vec![cmp_term(
            "score",
            Comparison::Le,
            Literal::Number("12.375".into()),
        )]),
        query_of(vec![cmp_term(
            "score",
            Comparison::Gt,
            Literal::Number("0".into()),
        )]),
        query_of(vec![cmp_term(
            "score",
            Comparison::Ge,
            Literal::Number("100".into()),
        )]),
        query_of(vec![cmp_term(
            "scalar",
            Comparison::Ge,
            Literal::String("café".into()),
        )]),
        query_of(vec![cmp_term(
            "scalar",
            Comparison::Lt,
            Literal::Bool(true),
        )]),
        query_of(vec![Term::Fts {
            index: None,
            needle: "café".into(),
            case: CaseSensitivity::Insensitive,
        }]),
        query_of(vec![Term::Fts {
            index: None,
            needle: "Needle".into(),
            case: CaseSensitivity::Sensitive,
        }]),
        query_of(vec![
            cmp_term("group", Comparison::Eq, Literal::String("alpha".into())),
            Term::Fts {
                index: None,
                needle: "日本語".into(),
                case: CaseSensitivity::Sensitive,
            },
        ]),
        eq_q("note", Literal::String("scan_hit".into())),
    ]
}

fn sort_and_order_queries() -> Vec<Query<'static>> {
    let sort_by = |name: &str, direction: SortDirection| {
        vec![Sort {
            collation: None,
            path: field(name).into(),
            direction,
        }]
    };
    vec![
        Query {
            offset: 10,
            limit: Some(25),
            ..Query::default()
        },
        Query::default(),
        Query {
            terms: vec![cmp_term(
                "group",
                Comparison::Eq,
                Literal::String("gamma".into()),
            )],
            offset: 2,
            limit: Some(15),
            ..Query::default()
        },
        // Indexed sort asc/desc on pure-scalar `score`.
        Query {
            sort: sort_by("score", SortDirection::Ascending),
            ..Query::default()
        },
        Query {
            sort: sort_by("score", SortDirection::Descending),
            ..Query::default()
        },
        // Computed sort asc/desc on unindexed `rank`.
        Query {
            terms: vec![cmp_term(
                "group",
                Comparison::Eq,
                Literal::String("alpha".into()),
            )],
            sort: sort_by("rank", SortDirection::Ascending),
            ..Query::default()
        },
        Query {
            terms: vec![cmp_term(
                "group",
                Comparison::Eq,
                Literal::String("beta".into()),
            )],
            sort: sort_by("rank", SortDirection::Descending),
            ..Query::default()
        },
    ]
}

fn assert_roundtrip_id_and_handle_parity(
    orig: &FileCollection<PersistJsonLoader>,
    reopened: &FileCollection<PersistJsonLoader>,
    fixture: &RoundtripFixture,
) {
    assert_eq!(reopened.catalog().len(), orig.catalog().len());
    assert_eq!(reopened.deleted_records(), orig.deleted_records());
    assert_eq!(reopened.revision(), orig.revision());
    for id in [
        "rec-000", "rec-005", "rec-020", "dup-id", "multi-00", "multi-02", "missing",
    ] {
        assert_eq!(
            owned_hits(reopened.catalog().metadata(id)),
            owned_hits(orig.catalog().metadata(id))
        );
    }
    assert_eq!(
        reopened
            .catalog()
            .record_ids(&fixture.single_path, fixture.single_range.clone())
            .first()
            .copied(),
        orig.catalog()
            .record_ids(&fixture.single_path, fixture.single_range.clone())
            .first()
            .copied()
    );
    assert_eq!(
        reopened
            .catalog()
            .record_ids(&fixture.removed_path, fixture.removed_range.clone())
            .first()
            .copied(),
        None
    );
    for (_, range) in &fixture.multi_ranges {
        assert_eq!(
            reopened
                .catalog()
                .record_ids(&fixture.multi_path, range.clone())
                .first()
                .copied(),
            orig.catalog()
                .record_ids(&fixture.multi_path, range.clone())
                .first()
                .copied()
        );
    }
    assert!(reopened.catalog().resolve(fixture.deleted_handle).is_none());
    assert!(
        reopened
            .catalog()
            .resolve(RecordHandle {
                segment: 99,
                slot: 0
            })
            .is_none()
    );
    for &handle in &fixture.live_handles {
        assert_eq!(
            reopened
                .catalog()
                .resolve(handle)
                .map(|h| owned_hits(vec![h])),
            orig.catalog().resolve(handle).map(|h| owned_hits(vec![h]))
        );
    }
}

async fn assert_roundtrip_files_and_failures_parity(
    orig: &FileCollection<PersistJsonLoader>,
    reopened: &FileCollection<PersistJsonLoader>,
    failed_path: &Path,
) {
    assert_eq!(owned_file_entries(reopened), owned_file_entries(orig));
    assert_eq!(
        owned_failures(reopened.failed_files()),
        owned_failures(orig.failed_files())
    );
    assert_eq!(reopened.failed_files().len(), 1);
    assert_eq!(reopened.failed_files()[0].path.as_ref(), failed_path);
    for case in [CaseSensitivity::Insensitive, CaseSensitivity::Sensitive] {
        let exp = orig
            .search_failed("broken_failed_payload", case)
            .await
            .unwrap();
        let act = reopened
            .search_failed("broken_failed_payload", case)
            .await
            .unwrap();
        assert_eq!(owned_failures(&act), owned_failures(&exp));
        assert_eq!(act.len(), 1);
    }
}

fn assert_all_segments_mapped<L: FileLoader>(col: &FileCollection<L>, expect_fts: bool) {
    assert!(!col.catalog.sources.chunks.is_empty());
    let mut non_empty_field_seen = false;
    let mut non_empty_fts_seen = false;
    for seg in &col.catalog.sources.chunks {
        for field_seg in seg.indexes.fields_slice() {
            let Store::Flat(store) = field_seg.store_ref() else {
                panic!("expected persisted FlatFieldStore");
            };
            assert!(store.is_mapped(), "FlatFieldStore must be mmap-backed");
            if store.len() > 0 {
                assert!(!store.as_raw_bytes().is_empty());
                non_empty_field_seen = true;
            }
        }
        match seg.indexes.text_ref() {
            Some(text) => {
                assert!(expect_fts);
                assert!(text.is_mapped(), "BigramIndex must be mmap-backed");
                let (adjacent, skip_one, codepoints) =
                    (text.adjacent(), text.skip_one(), text.codepoints());
                assert!(adjacent.is_mapped());
                assert!(skip_one.is_mapped());
                assert!(codepoints.is_mapped());
                if adjacent.len() > 0 && skip_one.len() > 0 {
                    assert!(!adjacent.as_raw_bytes().is_empty());
                    assert!(!skip_one.as_raw_bytes().is_empty());
                    non_empty_fts_seen = true;
                }
            }
            None => assert!(!expect_fts),
        }
    }
    assert!(non_empty_field_seen);
    assert_eq!(non_empty_fts_seen, expect_fts);
}

#[test]
fn roundtrip_full_parity_all_scalar_keys_fts_tombstones_and_failures() {
    let data = TestDir::new("rt-data");
    let cache = TestDir::new("rt-cache");
    let (multi_path, multi_ranges, single_path, failed_path) = write_roundtrip_dataset(&data);
    let removed_path = data.path("d020.json");
    let removed_range = 0..fs::metadata(&removed_path).unwrap().len();
    let single_range = 0..fs::metadata(&single_path).unwrap().len();
    runtime().block_on(async {
        let mut orig = FileCollection::build(
            PersistJsonLoader::new(&data),
            roundtrip_settings(),
            opts(1, Some(64)),
        )
        .await
        .unwrap();
        assert!(orig.segments.len() >= 3);
        assert_eq!(orig.remove_file(&removed_path), Some(1));
        let deleted_handle = orig.catalog().metadata("multi-02")[0].handle;
        assert!(orig.delete_handle(deleted_handle));
        let live_handles = vec![
            orig.catalog().metadata("rec-000")[0].handle,
            orig.catalog().metadata("dup-id")[0].handle,
            orig.catalog().metadata("multi-00")[0].handle,
        ];
        orig.clone().save(&cache.0).unwrap();
        let reopened = FileCollection::open(
            PersistJsonLoader::new(&data),
            roundtrip_settings(),
            opts(1, Some(64)),
            &cache.0,
            CacheOptions {
                verify_segment_checksums: true,
                ..CacheOptions::default()
            },
        )
        .unwrap();
        assert_eq!(reopened.settings(), &roundtrip_settings());
        assert!(reopened.saved_at().is_some());
        assert_all_segments_mapped(&reopened, true);
        let fixture = RoundtripFixture {
            multi_path,
            multi_ranges,
            removed_path,
            removed_range,
            single_path,
            single_range,
            failed_path,
            deleted_handle,
            live_handles,
        };
        assert_roundtrip_id_and_handle_parity(&orig, &reopened, &fixture);
        assert_roundtrip_files_and_failures_parity(&orig, &reopened, &fixture.failed_path).await;
        for query in scalar_eq_queries()
            .into_iter()
            .chain(range_and_fts_queries())
            .chain(sort_and_order_queries())
        {
            assert_query_parity(&orig, &reopened, query).await;
        }
    });
}

#[test]
fn incremental_refresh_and_save_reuses_untouched_segment_files() {
    let data = TestDir::new("inc-data");
    let cache = TestDir::new("inc-cache");
    let docs = write_numbered_docs(&data, 128);
    runtime().block_on(async {
        let mut col = FileCollection::build(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
        )
        .await
        .unwrap();
        assert_eq!(col.segments.len(), 2);
        col.save(&cache.0).unwrap();
        let seg1 = cache.path("seg_00000001.idx");
        let seg2 = cache.path("seg_00000002.idx");
        let seg3 = cache.path("seg_00000003.idx");
        assert!(seg1.exists() && seg2.exists() && !seg3.exists());
        let stamp1 = file_stamp(&seg1);
        let stamp2 = file_stamp(&seg2);

        let updated = make_simple_doc("doc-010", "updated_grp", 777, 1, "fresh_delta_needle");
        fs::write(&docs[10].0, updated.as_bytes()).unwrap();
        let summary = col.refresh().await.unwrap();
        assert_eq!((summary.files_unchanged, summary.files_updated), (127, 1));
        assert_eq!(col.segments.len(), 3);
        col.save(&cache.0).unwrap();

        assert_eq!(file_stamp(&seg1), stamp1);
        assert_eq!(file_stamp(&seg2), stamp2);
        assert!(seg3.exists());

        let reopened = FileCollection::open(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
            &cache.0,
            CacheOptions {
                verify_segment_checksums: true,
                ..CacheOptions::default()
            },
        )
        .unwrap();
        assert_all_segments_mapped(&reopened, true);
        let (hits, q_sum) = run_query(
            &reopened,
            Query::parse(r#"group = "updated_grp""#).unwrap(),
            FileDelivery::Bytes,
        )
        .await;
        assert_eq!(q_sum.total, 1);
        assert_eq!(hits[0].id, "doc-010");
        assert_eq!(hits[0].payload.as_deref(), Some(updated.as_bytes()));
        assert_query_parity(&col, &reopened, Query::default()).await;
    });
}

fn list_cache_files(dir: &Path) -> HashSet<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn orphan_cleanup_after_compact_and_save() {
    let data = TestDir::new("orph-data");
    let cache = TestDir::new("orph-cache");
    let docs = write_numbered_docs(&data, 192);
    runtime().block_on(async {
        let mut col = FileCollection::build(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
        )
        .await
        .unwrap();
        assert_eq!(col.segments.len(), 3);
        col.save(&cache.0).unwrap();
        let seg1_stamp = file_stamp(&cache.path("seg_00000001.idx"));
        cache.write("seg_00000099.idx.tmp", b"stale tmp");
        cache.write("manifest.bin.tmp", b"stale manifest tmp");

        for (path, _) in &docs[64..128] {
            assert_eq!(col.remove_file(path), Some(1));
        }
        for (path, _) in &docs[128..148] {
            assert_eq!(col.remove_file(path), Some(1));
        }
        let compact = col.compact(CompactPolicy::default()).await.unwrap();
        assert_eq!(compact.segments_reused, 1);
        assert_eq!(compact.segments_rebuilt, 1);
        col.save(&cache.0).unwrap();

        let files = list_cache_files(&cache.0);
        assert!(!files.iter().any(|name| name.ends_with(".tmp")));
        assert!(files.contains("seg_00000001.idx"));
        assert!(!files.contains("seg_00000002.idx"));
        assert!(!files.contains("seg_00000003.idx"));
        assert!(files.contains("seg_00000004.idx"));
        assert_eq!(file_stamp(&cache.path("seg_00000001.idx")), seg1_stamp);

        let reopened = FileCollection::open(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
            &cache.0,
            CacheOptions {
                verify_segment_checksums: true,
                ..CacheOptions::default()
            },
        )
        .unwrap();
        assert_all_segments_mapped(&reopened, true);
        assert_query_parity(&col, &reopened, Query::default()).await;
        assert_query_parity(&col, &reopened, Query::parse(r#""needle""#).unwrap()).await;
    });
}

#[test]
fn compact_shifted_file_ids_rewrites_segments_and_cleans_stale() {
    let data = TestDir::new("shift-data");
    let cache = TestDir::new("shift-cache");
    let docs = write_numbered_docs(&data, 192);
    runtime().block_on(async {
        let mut col = FileCollection::build(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
        )
        .await
        .unwrap();
        col.save(&cache.0).unwrap();
        // Drop every file in segment 0 so segments 1 and 2 shift file_ids during compaction.
        for (path, _) in &docs[0..64] {
            assert_eq!(col.remove_file(path), Some(1));
        }
        let compact = col.compact(CompactPolicy::default()).await.unwrap();
        assert_eq!((compact.segments_reused, compact.segments_rebuilt), (2, 0));
        col.save(&cache.0).unwrap();

        let files = list_cache_files(&cache.0);
        assert!(!files.contains("seg_00000001.idx"));
        assert!(!files.contains("seg_00000002.idx"));
        assert!(!files.contains("seg_00000003.idx"));
        assert!(files.contains("seg_00000004.idx"));
        assert!(files.contains("seg_00000005.idx"));

        let reopened = FileCollection::open(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
            &cache.0,
            CacheOptions {
                verify_segment_checksums: true,
                ..CacheOptions::default()
            },
        )
        .unwrap();
        assert_all_segments_mapped(&reopened, true);
        for (i, (path, json)) in docs.iter().enumerate() {
            let id = format!("doc-{i:03}");
            if i < 64 {
                assert!(reopened.catalog().metadata(&id).is_empty());
                assert_eq!(
                    reopened
                        .catalog()
                        .record_ids(path, 0..json.len() as u64)
                        .first()
                        .copied(),
                    None
                );
            } else {
                assert_eq!(
                    reopened
                        .catalog()
                        .record_ids(path, 0..json.len() as u64)
                        .first()
                        .copied(),
                    Some(id.as_str())
                );
                let meta = reopened.catalog().metadata(&id);
                assert_eq!(meta.len(), 1);
                assert_eq!(meta[0].path, path.as_path());
            }
        }
        assert_query_parity(&col, &reopened, Query::default()).await;
    });
}

async fn assert_open_err_then_rebuild_and_open(
    data: &TestDir,
    cache: &TestDir,
    settings: Settings,
    cache_opts: CacheOptions,
    check_err: impl FnOnce(&OpenError),
) -> FileCollection<PersistJsonLoader> {
    let (loader, tracker) = PersistJsonLoader::with_tracker(data);
    let err = FileCollection::open(
        loader,
        settings.clone(),
        opts(1, Some(64)),
        &cache.0,
        cache_opts,
    )
    .err()
    .expect("open must return explicit OpenError without rebuilding");
    check_err(&err);
    assert_eq!(tracker.disk_opens(), 0);

    let mut rebuilt = FileCollection::build(
        PersistJsonLoader::new(data),
        settings.clone(),
        opts(1, Some(64)),
    )
    .await
    .unwrap();
    rebuilt.save(&cache.0).unwrap();

    let (loader2, tracker2) = PersistJsonLoader::with_tracker(data);
    let loaded =
        FileCollection::open(loader2, settings, opts(1, Some(64)), &cache.0, cache_opts).unwrap();
    assert_eq!(tracker2.disk_opens(), 0);
    assert!(loaded.saved_at().is_some());
    assert_query_parity(&rebuilt, &loaded, Query::default()).await;
    loaded
}

#[test]
fn open_error_missing_incompatible_version_and_schema_changed() {
    let data = TestDir::new("fb-meta-data");
    let cache = TestDir::new("fb-meta-cache");
    let _docs = write_numbered_docs(&data, 80);
    let strict = CacheOptions {
        verify_segment_checksums: true,
        ..CacheOptions::default()
    };
    runtime().block_on(async {
        // 1. Empty directory -> MissingCache without creating cache files.
        let missing = FileCollection::open(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
            &cache.0,
            strict,
        );
        assert_eq!(missing.err(), Some(OpenError::MissingCache));
        assert!(list_cache_files(&cache.0).is_empty());
        assert_open_err_then_rebuild_and_open(&data, &cache, base_settings(), strict, |e| {
            assert_eq!(e, &OpenError::MissingCache);
        })
        .await;

        // 2. Mutate version bytes [8..12] in manifest.bin -> IncompatibleVersion.
        let manifest = cache.path("manifest.bin");
        let mut bytes = fs::read(&manifest).unwrap();
        bytes[8..12].copy_from_slice(&11u32.to_le_bytes());
        fs::write(&manifest, &bytes).unwrap();
        assert_open_err_then_rebuild_and_open(&data, &cache, base_settings(), strict, |e| {
            assert_eq!(e, &OpenError::IncompatibleVersion);
        })
        .await;

        // 3. Change Settings.fields -> SchemaChanged.
        let extra_fields = Settings {
            fields: vec![field("group"), field("score"), field("rank")],
            auto_fts: true,
            ..Default::default()
        };
        let loaded =
            assert_open_err_then_rebuild_and_open(&data, &cache, extra_fields, strict, |e| {
                assert_eq!(e, &OpenError::SchemaChanged);
            })
            .await;
        assert_all_segments_mapped(&loaded, true);

        // 4. Change Settings.auto_fts -> SchemaChanged.
        let no_fts = Settings {
            fields: vec![field("group"), field("score"), field("rank")],
            auto_fts: false,
            ..Default::default()
        };
        let loaded_no_fts =
            assert_open_err_then_rebuild_and_open(&data, &cache, no_fts, strict, |e| {
                assert_eq!(e, &OpenError::SchemaChanged);
            })
            .await;
        assert_all_segments_mapped(&loaded_no_fts, false);
    });
}

#[test]
fn same_field_count_schema_change_overwrites_segments_on_save() {
    let data = TestDir::new("fb-same-count-data");
    let cache = TestDir::new("fb-same-count-cache");
    let docs = write_numbered_docs(&data, 80);
    let strict = CacheOptions {
        verify_segment_checksums: true,
        ..CacheOptions::default()
    };
    runtime().block_on(async {
        assert_open_err_then_rebuild_and_open(&data, &cache, base_settings(), strict, |e| {
            assert_eq!(e, &OpenError::MissingCache);
        })
        .await;

        // Swap `score` for `rank` while keeping field_count == 2 and auto_fts == true.
        // A fresh build has a new `collection_uid`, so `save` overwrites `seg_00000001.idx`.
        let swapped = Settings {
            fields: vec![field("group"), field("rank")],
            auto_fts: true,
            ..Default::default()
        };
        let loaded = assert_open_err_then_rebuild_and_open(&data, &cache, swapped, strict, |e| {
            assert_eq!(e, &OpenError::SchemaChanged);
        })
        .await;
        assert_all_segments_mapped(&loaded, true);
        // `doc-005` has rank == 995 (1000 - 5); stale `score` segments would miss it.
        let (hits, sum) = run_query(
            &loaded,
            Query::parse("rank = 995").unwrap(),
            FileDelivery::Bytes,
        )
        .await;
        assert_eq!(sum.total, 1);
        assert_eq!(hits[0].id, "doc-005");
        assert_eq!(hits[0].payload.as_deref(), Some(docs[5].1.as_bytes()));
    });
}

fn flip_last_byte(path: &Path, mask: u8) {
    let mut bytes = fs::read(path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= mask;
    fs::write(path, &bytes).unwrap();
}

#[test]
fn open_error_corrupt_manifest_and_tombstones() {
    let data = TestDir::new("fb-corrupt-meta-data");
    let cache = TestDir::new("fb-corrupt-meta-cache");
    let _docs = write_numbered_docs(&data, 80);
    let strict = CacheOptions {
        verify_segment_checksums: true,
        ..CacheOptions::default()
    };
    runtime().block_on(async {
        assert_open_err_then_rebuild_and_open(&data, &cache, base_settings(), strict, |e| {
            assert_eq!(e, &OpenError::MissingCache);
        })
        .await;

        // 1. Corrupt body bytes in manifest.bin -> CorruptCache without silent rebuild.
        flip_last_byte(&cache.path("manifest.bin"), 0xff);
        assert_open_err_then_rebuild_and_open(&data, &cache, base_settings(), strict, |e| {
            assert!(matches!(e, OpenError::CorruptCache(_)));
        })
        .await;

        // 2. Corrupt bytes in tombstones.bin -> CorruptCache without silent rebuild.
        flip_last_byte(&cache.path("tombstones.bin"), 0xff);
        let repaired =
            assert_open_err_then_rebuild_and_open(&data, &cache, base_settings(), strict, |e| {
                assert!(matches!(e, OpenError::CorruptCache(_)));
            })
            .await;
        assert_all_segments_mapped(&repaired, true);
    });
}

#[test]
fn open_error_corrupt_truncated_and_checksum_segment() {
    let data = TestDir::new("fb-corrupt-seg-data");
    let cache = TestDir::new("fb-corrupt-seg-cache");
    let _docs = write_numbered_docs(&data, 80);
    let strict = CacheOptions {
        verify_segment_checksums: true,
        ..CacheOptions::default()
    };
    runtime().block_on(async {
        assert_open_err_then_rebuild_and_open(&data, &cache, base_settings(), strict, |e| {
            assert_eq!(e, &OpenError::MissingCache);
        })
        .await;

        // 1. Truncate seg_00000001.idx -> CorruptCache without silent rebuild.
        let seg1 = cache.path("seg_00000001.idx");
        let s_bytes = fs::read(&seg1).unwrap();
        fs::write(&seg1, &s_bytes[..16]).unwrap();
        assert_open_err_then_rebuild_and_open(&data, &cache, base_settings(), strict, |e| {
            assert!(matches!(e, OpenError::CorruptCache(_)));
        })
        .await;

        // 2. Flip a payload byte inside seg_00000001.idx with verify_segment_checksums: true.
        flip_last_byte(&seg1, 0x01);
        let repaired =
            assert_open_err_then_rebuild_and_open(&data, &cache, base_settings(), strict, |e| {
                assert!(matches!(e, OpenError::CorruptCache(_)));
            })
            .await;
        assert_all_segments_mapped(&repaired, true);
    });
}

#[test]
fn zero_copy_mmap_verification_contrasts_in_memory_and_loaded_segments() {
    let data = TestDir::new("mmap-data");
    let cache = TestDir::new("mmap-cache");
    let _docs = write_numbered_docs(&data, 96);
    let settings = Settings {
        fields: vec![field("group"), field("score"), field("never_present")],
        auto_fts: true,
        ..Default::default()
    };
    runtime().block_on(async {
        let mut in_mem = FileCollection::build(
            PersistJsonLoader::new(&data),
            settings.clone(),
            opts(1, Some(64)),
        )
        .await
        .unwrap();
        assert_eq!(in_mem.segments.len(), 2);
        for seg in &in_mem.catalog.sources.chunks {
            for field_seg in seg.indexes.fields_slice() {
                let Store::Flat(store) = field_seg.store_ref() else {
                    panic!("expected FlatFieldStore on default backend");
                };
                assert!(!store.is_mapped());
            }
            assert!(!seg.indexes.text_ref().unwrap().is_mapped());
        }
        in_mem.save(&cache.0).unwrap();
        let loaded = FileCollection::open(
            PersistJsonLoader::new(&data),
            settings,
            opts(1, Some(64)),
            &cache.0,
            CacheOptions::default(),
        )
        .unwrap();
        assert_all_segments_mapped(&loaded, true);
        // Even the empty `never_present` field store has a zero-length Mapped slice.
        for seg in &loaded.catalog.sources.chunks {
            let Store::Flat(empty_store) = seg.indexes.fields_slice()[2].store_ref() else {
                panic!("expected FlatFieldStore");
            };
            assert_eq!(empty_store.len(), 0);
            assert!(empty_store.is_mapped());
            assert!(empty_store.as_raw_bytes().is_empty());
        }
    });
}

async fn assert_reopened_inline_queries_and_refresh(
    reopened: &mut FileCollection<PersistJsonLoader>,
    inline_docs: &[(&str, String)],
    disk_docs: &[(PathBuf, String)],
) {
    let (hits, sum) = run_query(
        reopened,
        Query::parse(r#"group = "mem""#).unwrap(),
        FileDelivery::Bytes,
    )
    .await;
    assert_eq!(sum.total, 2);
    assert_eq!((sum.scan_files_opened, sum.delivery_files_opened), (0, 0));
    assert_eq!(hits[0].id, inline_docs[0].0);
    assert_eq!(
        hits[0].payload.as_deref(),
        Some(inline_docs[0].1.as_bytes())
    );
    assert_eq!(hits[1].id, inline_docs[1].0);
    assert_eq!(
        hits[1].payload.as_deref(),
        Some(inline_docs[1].1.as_bytes())
    );

    let (fts_hits, fts_sum) = run_query(
        reopened,
        Query::parse(r#""inline_persist_token""#).unwrap(),
        FileDelivery::Bytes,
    )
    .await;
    assert_eq!(fts_sum.total, 2);
    assert_eq!(fts_sum.delivery_files_opened, 0);
    assert_eq!(fts_hits.len(), 2);

    // Inline records never appear in `files()` and survive `refresh()` even when disk files change.
    let listed: Vec<_> = reopened.files().map(|e| e.path.to_path_buf()).collect();
    assert_eq!(listed.len(), disk_docs.len());
    let updated_disk = make_simple_doc("doc-000", "disk_upd", 999, 1, "disk_refreshed");
    fs::write(&disk_docs[0].0, updated_disk.as_bytes()).unwrap();
    let refreshed = reopened.refresh().await.unwrap();
    assert_eq!(
        (
            refreshed.files_unchanged,
            refreshed.files_updated,
            refreshed.files_removed
        ),
        (disk_docs.len() as u64 - 1, 1, 0)
    );
    let (after_hits, after_sum) = run_query(
        reopened,
        Query::parse(r#""inline_persist_token""#).unwrap(),
        FileDelivery::Bytes,
    )
    .await;
    assert_eq!(after_sum.total, 2);
    assert_eq!(after_sum.delivery_files_opened, 0);
    assert_eq!(
        after_hits[0].payload.as_deref(),
        Some(inline_docs[0].1.as_bytes())
    );
    assert_eq!(
        after_hits[1].payload.as_deref(),
        Some(inline_docs[1].1.as_bytes())
    );
}

#[test]
fn inline_add_and_add_record_persist_across_reopen_and_refresh() {
    let data = TestDir::new("inline-data");
    let cache = TestDir::new("inline-cache");
    let disk_docs = write_numbered_docs(&data, 4);
    runtime().block_on(async {
        let mut col = FileCollection::build(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
        )
        .await
        .unwrap();
        let add_doc = make_simple_doc("in-add", "mem", 10, 1, "inline_persist_token add");
        let rec_doc = make_simple_doc("in-rec", "mem", 20, 2, "inline_persist_token rec");
        let del_doc = make_simple_doc("in-del", "mem", 30, 3, "inline_persist_token del");
        let h_add = col.add(add_doc.as_bytes(), "in-add").await.unwrap()[0];
        let rec_val: Value = serde_json::from_str(&rec_doc).unwrap();
        let h_rec = col
            .add_record("in-rec", rec_doc.as_bytes(), &[], &rec_val)
            .unwrap();
        let h_del = col.add(del_doc.as_bytes(), "in-del").await.unwrap()[0];
        assert!(col.delete_handle(h_del));
        col.save(&cache.0).unwrap();

        let mut reopened = FileCollection::open(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
            &cache.0,
            CacheOptions {
                verify_segment_checksums: true,
                ..CacheOptions::default()
            },
        )
        .unwrap();
        assert_all_segments_mapped(&reopened, true);
        assert_eq!(reopened.catalog().resolve(h_add).unwrap().id, "in-add");
        assert_eq!(reopened.catalog().resolve(h_rec).unwrap().id, "in-rec");
        assert!(reopened.catalog().resolve(h_del).is_none());
        assert!(reopened.catalog().metadata("in-del").is_empty());
        assert_query_parity(&col, &reopened, Query::default()).await;
        assert_reopened_inline_queries_and_refresh(
            &mut reopened,
            &[("in-add", add_doc), ("in-rec", rec_doc)],
            &disk_docs,
        )
        .await;
    });
}

/// Set `path`'s modification timestamp and return the filesystem's recorded value.
fn set_mtime(path: &Path, time: SystemTime) -> SystemTime {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
    let recorded = fs::metadata(path).unwrap().modified().unwrap();
    assert!(path.is_file());
    assert!(recorded >= SystemTime::UNIX_EPOCH);
    recorded
}

/// Apply 2 edits, 2 metadata-only touches, 1 addition, and 1 deletion on disk.
fn apply_lifecycle_disk_mutations(data: &TestDir, docs: &[(PathBuf, String)], past: SystemTime) {
    let edit_mtime = past + Duration::from_secs(15);
    let touch_mtime = past + Duration::from_secs(10);

    let upd_a = make_simple_doc("doc-010", "modified", 901, 5, "delta_lifecycle_tok a");
    let upd_b = make_simple_doc("doc-075", "modified", 902, 6, "delta_lifecycle_tok b");
    fs::write(&docs[10].0, upd_a.as_bytes()).unwrap();
    fs::write(&docs[75].0, upd_b.as_bytes()).unwrap();
    set_mtime(&docs[10].0, edit_mtime);
    set_mtime(&docs[75].0, edit_mtime);

    assert_ne!(set_mtime(&docs[20].0, touch_mtime), past);
    assert_ne!(set_mtime(&docs[80].0, touch_mtime), past);

    let added = make_simple_doc("doc-100", "added", 903, 7, "delta_lifecycle_tok new");
    let added_path = data.write("f100.json", added.as_bytes());
    set_mtime(&added_path, edit_mtime);

    fs::remove_file(&docs[50].0).unwrap();
    assert!(!docs[50].0.exists());
}

fn hit_content_key(hit: OwnedHit) -> (String, PathBuf, Range<u64>, FileVersion, Option<Vec<u8>>) {
    assert!(!hit.id.is_empty());
    assert!(!hit.path.as_os_str().is_empty());
    (hit.id, hit.path, hit.range, hit.version, hit.payload)
}

async fn assert_content_parity_vs_fresh(
    fresh: &FileCollection<PersistJsonLoader>,
    actual: &FileCollection<PersistJsonLoader>,
) {
    assert_eq!(actual.catalog().len(), fresh.catalog().len());
    assert!(actual.catalog().metadata("doc-050").is_empty());
    let queries = [
        (Query::default(), false),
        (Query::parse(r#"group = "modified""#).unwrap(), false),
        (Query::parse(r#"group = "added""#).unwrap(), false),
        (Query::parse(r#"group = "alpha""#).unwrap(), false),
        (Query::parse("score >= 0").unwrap(), false),
        (Query::parse(r#""needle""#).unwrap(), false),
        (Query::parse(r#""delta_lifecycle_tok""#).unwrap(), false),
        (
            Query {
                sort: vec![Sort {
                    collation: None,
                    path: field("score").into(),
                    direction: SortDirection::Ascending,
                }],
                ..Query::default()
            },
            true,
        ),
        (
            Query {
                sort: vec![Sort {
                    collation: None,
                    path: field("rank").into(),
                    direction: SortDirection::Descending,
                }],
                ..Query::default()
            },
            true,
        ),
    ];
    for (query, ordered) in queries {
        for delivery in [FileDelivery::Locator, FileDelivery::Bytes] {
            let (exp_hits, exp_sum) = run_query(fresh, query.clone(), delivery).await;
            let (act_hits, act_sum) = run_query(actual, query.clone(), delivery).await;
            assert_eq!(act_sum.total, exp_sum.total);
            assert_eq!(act_sum.emitted, exp_sum.emitted);
            let mut exp: Vec<_> = exp_hits.into_iter().map(hit_content_key).collect();
            let mut act: Vec<_> = act_hits.into_iter().map(hit_content_key).collect();
            if !ordered {
                exp.sort_by(|a, b| a.0.cmp(&b.0));
                act.sort_by(|a, b| a.0.cmp(&b.0));
            }
            assert_eq!(act, exp);
        }
    }
}

fn open_cached_with_tracker(
    data: &TestDir,
    cache: &TestDir,
) -> (FileCollection<PersistJsonLoader>, Arc<OpenTracker>) {
    let (loader, tracker) = PersistJsonLoader::with_tracker(data);
    let col = FileCollection::open(
        loader,
        base_settings(),
        opts(1, Some(64)),
        &cache.0,
        CacheOptions {
            verify_segment_checksums: true,
            ..CacheOptions::default()
        },
    )
    .unwrap();
    assert!(col.saved_at().is_some());
    assert_eq!(tracker.disk_opens(), 0);
    (col, tracker)
}

#[test]
fn persisted_open_refresh_touch_edit_add_delete_save_reopen() {
    let data = TestDir::new("m5-lifecycle-data");
    let cache = TestDir::new("m5-lifecycle-cache");
    let docs = write_numbered_docs(&data, 100);
    let past = SystemTime::now() - Duration::from_secs(30);
    for (path, _) in &docs {
        set_mtime(path, past);
    }

    runtime().block_on(async {
        let mut initial = FileCollection::build(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
        )
        .await
        .unwrap();
        initial.save(&cache.0).unwrap();

        apply_lifecycle_disk_mutations(&data, &docs, past);

        let (mut reopened1, tracker1) = open_cached_with_tracker(&data, &cache);
        tracker1.reset();
        let s1 = reopened1.refresh().await.unwrap();
        assert_eq!(
            (
                s1.files_unchanged,
                s1.files_metadata_only,
                s1.files_updated,
                s1.files_added,
                s1.files_removed,
            ),
            (95, 2, 2, 1, 1)
        );
        assert_eq!(tracker1.disk_opens(), 3);
        reopened1.save(&cache.0).unwrap();

        let (mut reopened2, tracker2) = open_cached_with_tracker(&data, &cache);
        assert_all_segments_mapped(&reopened2, true);
        let fresh = FileCollection::build(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
        )
        .await
        .unwrap();
        assert_content_parity_vs_fresh(&fresh, &reopened2).await;

        let s2 = reopened2.refresh().await.unwrap();
        assert_eq!(
            (
                s2.files_unchanged,
                s2.files_metadata_only,
                s2.files_updated,
                s2.files_added,
                s2.files_removed,
            ),
            (100, 0, 0, 0, 0)
        );
        assert_eq!(tracker2.disk_opens(), 0);
    });
}

fn assert_owned_segment_buffers(owned: &FileCollection<PersistJsonLoader>) {
    assert!(!owned.catalog.sources.chunks.is_empty());
    for seg in &owned.catalog.sources.chunks {
        for field_seg in seg.indexes.fields_slice() {
            let Store::Flat(store) = field_seg.store_ref() else {
                panic!("expected FlatFieldStore");
            };
            assert!(!store.is_mapped(), "use_mmap=false must use owned buffers");
        }
        let text = seg.indexes.text_ref().expect("FTS enabled");
        assert!(
            !text.is_mapped(),
            "use_mmap=false must use owned FTS buffers"
        );
    }
}

#[test]
fn open_without_mmap_loads_owned_buffers_with_full_parity() {
    assert!(CacheOptions::default().use_mmap);
    assert!(!CacheOptions::default().verify_segment_checksums);
    let data = TestDir::new("no-mmap-data");
    let cache = TestDir::new("no-mmap-cache");
    let _docs = write_numbered_docs(&data, 80);

    runtime().block_on(async {
        let built = FileCollection::build(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
        )
        .await
        .unwrap();
        built.clone().save(&cache.0).unwrap();

        let owned = FileCollection::open(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
            &cache.0,
            CacheOptions {
                verify_segment_checksums: true,
                use_mmap: false,
            },
        )
        .unwrap();
        assert_owned_segment_buffers(&owned);
        let queries = [
            Query::parse(r#"group = "alpha""#).unwrap(),
            Query::parse("score >= 20 && score <= 60").unwrap(),
            Query {
                terms: vec![Term::Fts {
                    index: None,
                    needle: "needle".into(),
                    case: CaseSensitivity::Sensitive,
                }],
                sort: vec![Sort {
                    collation: None,
                    path: field("score").into(),
                    direction: SortDirection::Descending,
                }],
                limit: Some(25),
                ..Query::default()
            },
        ];
        for q in &queries {
            assert_query_parity(&built, &owned, q.clone()).await;
        }

        let mapped = FileCollection::open(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
            &cache.0,
            CacheOptions::default(),
        )
        .unwrap();
        assert_all_segments_mapped(&mapped, true);
        for q in &queries {
            assert_query_parity(&built, &mapped, q.clone()).await;
        }
    });
}

#[test]
fn open_refresh_and_remove_match_paths_containing_parent_dir_components() {
    let data = TestDir::new("dotdot-core-data");
    let cache = TestDir::new("dotdot-core-cache");
    let docs = write_numbered_docs(&data, 6);
    let past = SystemTime::now() - Duration::from_secs(30);
    for (path, _) in &docs {
        set_mtime(path, past);
    }
    let nested = data.0.join("nested");
    fs::create_dir_all(&nested).unwrap();
    let dotdot_root = nested.join("..");
    assert!(dotdot_root.to_string_lossy().contains(".."));

    let make_dotdot_loader = || {
        let tracker = Arc::new(OpenTracker::default());
        let loader = PersistJsonLoader {
            dir: dotdot_root.clone(),
            path_order: true,
            tracker: tracker.clone(),
        };
        (loader, tracker)
    };

    runtime().block_on(async {
        let (build_loader, _) = make_dotdot_loader();
        let mut built = FileCollection::build(build_loader, base_settings(), opts(1, Some(64)))
            .await
            .unwrap();
        built.save(&cache.0).unwrap();

        let (open_loader, tracker) = make_dotdot_loader();
        let mut reopened = FileCollection::open(
            open_loader,
            base_settings(),
            opts(1, Some(64)),
            &cache.0,
            CacheOptions::default(),
        )
        .unwrap();
        tracker.reset();
        let noop = reopened.refresh().await.unwrap();
        assert_eq!(noop.files_unchanged, docs.len() as u64);
        assert_eq!(noop.files_added, 0);
        assert_eq!(noop.files_updated, 0);
        assert_eq!(noop.files_removed, 0);
        assert_eq!(tracker.disk_opens(), 0);

        let dotdot_file = dotdot_root.join(docs[0].0.file_name().unwrap());
        assert_eq!(reopened.remove_file(&dotdot_file), Some(1));
        assert_eq!(reopened.deleted_records(), 1);
    });
}

#[test]
fn open_uses_persisted_file_order_and_sort_by_path_handles_shared_and_mixed_parents() {
    use super::catalog::{FileTable, Placement, Source};
    use std::sync::OnceLock;

    let data = TestDir::new("precompute_bases_data");
    let cache = TestDir::new("precompute_bases_cache");
    let _docs = write_numbered_docs(&data, 20);

    runtime().block_on(async {
        let mut built = FileCollection::build(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
        )
        .await
        .unwrap();
        built.save(&cache.0).unwrap();

        let reopened = FileCollection::open(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
            &cache.0,
            CacheOptions::default(),
        )
        .unwrap();
        assert!(reopened.catalog.bases.get().is_none());
        assert_query_parity(&built, &reopened, Query::default()).await;
    });

    // Verify FileTable::order directly for unsorted shared-parent, mixed-parent, and path_order=false.
    let make_table = |paths: &[&str]| {
        let mut table = FileTable::default();
        for (i, p) in paths.iter().enumerate() {
            let mut src = Source::new(Arc::from(Path::new(p)));
            src.placed = OnceLock::from(Placement {
                first: i,
                count: 1,
                revision: 1,
                range_order: None,
            });
            table.push(src);
        }
        table
    };

    let shared = make_table(&["/dir/c.json", "/dir/a.json", "/dir/b.json"]);
    assert_eq!(shared.order(1, true).files, vec![1, 2, 0]);
    assert_eq!(shared.order(1, false).files, vec![0, 1, 2]);

    let already_sorted = make_table(&["/dir/a.json", "/dir/b.json", "/dir/c.json"]);
    assert_eq!(already_sorted.order(1, true).files, vec![0, 1, 2]);

    let mixed = make_table(&["/b/x.json", "/a/z.json", "/a/a.json"]);
    assert_eq!(mixed.order(1, true).files, vec![2, 1, 0]);
}

#[test]
fn exact_scalars_survive_reopen_refresh_and_compaction() {
    async fn check(
        col: &FileCollection<PersistJsonLoader>,
        needle: &'static str,
        expected: &[&str],
    ) {
        let query = query_of(vec![Term::Fts {
            index: None,
            needle: needle.into(),
            case: CaseSensitivity::Sensitive,
        }]);
        let (hits, summary) = run_query(col, query, FileDelivery::Locator).await;
        assert!(
            hits.iter()
                .map(|h| h.id.as_str())
                .eq(expected.iter().copied())
        );
        assert_eq!(summary.total, expected.len() as u64);
        if needle.chars().count() == 1 {
            assert_eq!(
                (summary.scan_files_opened, summary.candidates_scanned),
                (0, 0)
            );
        }
    }

    let data = TestDir::new("scalar-data");
    let cache = TestDir::new("scalar-cache");
    data.write("0.json", br#"{"id":"0","v":"a"}"#);
    data.write("1.json", r#"{"id":"1","v":"ü🎉Der"}"#.as_bytes());
    data.write("2.json", r#"{"id":"2","v":"AÜder"}"#.as_bytes());
    runtime().block_on(async {
        let mut col = FileCollection::build(
            PersistJsonLoader::new(&data),
            base_settings(),
            opts(1, Some(64)),
        )
        .await
        .unwrap();
        col.save(&cache.0).unwrap();
        for use_mmap in [false, true] {
            let opened = FileCollection::open(
                PersistJsonLoader::new(&data),
                base_settings(),
                opts(1, Some(64)),
                &cache.0,
                CacheOptions {
                    use_mmap,
                    verify_segment_checksums: true,
                },
            )
            .unwrap();
            assert_eq!(
                opened.catalog.sources.chunks[0]
                    .indexes
                    .text_ref()
                    .unwrap()
                    .is_mapped(),
                use_mmap
            );
            for (needle, id) in [("a", "0"), ("ü", "1"), ("🎉", "1"), ("Der", "1")] {
                check(&opened, needle, &[id]).await;
            }
        }
        fs::remove_file(data.path("1.json")).unwrap();
        data.write("0.json", r#"{"id":"0","v":"Ω中"}"#.as_bytes());
        data.write("3.json", r#"{"id":"3","v":"🎉"}"#.as_bytes());
        col.refresh().await.unwrap();
        for compact in [false, true] {
            if compact {
                col.compact(CompactPolicy::default()).await.unwrap();
            }
            check(&col, "a", &[]).await;
            check(&col, "ü", &[]).await;
            check(&col, "🎉", &["3"]).await;
            check(&col, "中", &["0"]).await;
        }
        // SEG v5 predates the native domain flags in each field directory entry.
        let seg = cache.path("seg_00000001.idx");
        let mut bytes = fs::read(&seg).unwrap();
        bytes[8..12].copy_from_slice(&5u32.to_le_bytes());
        fs::write(seg, bytes).unwrap();
        assert!(
            FileCollection::open(
                PersistJsonLoader::new(&data),
                base_settings(),
                opts(1, Some(64)),
                &cache.0,
                CacheOptions::default()
            )
            .is_err()
        );
    });
}

#[test]
fn modifiers_survive_heap_and_mapped_reopen_refresh_and_compaction() {
    async fn check(col: &FileCollection<PersistJsonLoader>, changed: bool) {
        for (filter, expected) in [
            ("id:exists = false", 0),
            ("rows.v:exists = false", 1),
            ("rows.v:null = true", if changed { 0 } else { 1 }),
            ("rows.v:exists = true", 2),
            ("rows.v:length = 0", 1),
            ("rows.v ?= ''", 1),
            ("rows.v:length > 0", 1),
        ] {
            let (_, summary) =
                run_query(col, Query::parse(filter).unwrap(), FileDelivery::Locator).await;
            assert_eq!(
                (
                    summary.total,
                    summary.scan_files_opened,
                    summary.candidates_scanned
                ),
                (expected, 0, 0),
                "{filter}"
            );
        }
    }
    let data = TestDir::new("modifier-data");
    let cache = TestDir::new("modifier-cache");
    data.write("0.json", br#"{"id":"0","rows":[{"v":[null,[""]]}]}"#);
    data.write("1.json", br#"{"id":"1","rows":[{"v":[]}]}"#);
    data.write("2.json", br#"{"id":"2","rows":[]}"#);
    let settings = Settings {
        fields: vec!["id".parse().unwrap(), "rows.v".parse().unwrap()],
        auto_fts: false,
        ..Default::default()
    };
    runtime().block_on(async {
        let mut col = FileCollection::build(
            PersistJsonLoader::new(&data),
            settings.clone(),
            opts(1, Some(64)),
        )
        .await
        .unwrap();
        check(&col, false).await;
        col.save(&cache.0).unwrap();
        for use_mmap in [false, true] {
            let opened = FileCollection::open(
                PersistJsonLoader::new(&data),
                settings.clone(),
                opts(1, Some(64)),
                &cache.0,
                CacheOptions {
                    use_mmap,
                    verify_segment_checksums: true,
                },
            )
            .unwrap();
            let fields = opened.catalog.sources.chunks[0].indexes.fields_slice();
            assert!(fields[0].present.is_none());
            assert_eq!(fields[1].present.as_ref().unwrap().len(), 2);
            check(&opened, false).await;
        }
        data.write("0.json", br#"{"id":"0","rows":[{"v":[""]}]}"#);
        col.refresh().await.unwrap();
        check(&col, true).await;
        col.compact(CompactPolicy::default()).await.unwrap();
        check(&col, true).await;
    });
}

async fn assert_raw_cache_hits(col: &FileCollection<PersistJsonLoader>, names: &[&str]) {
    let query = Query::parse("@record.raw = true").unwrap();
    let mut ids = Vec::new();
    let summary = col
        .query(query)
        .delivery(FileDelivery::Locator)
        .evidence_opt(None)
        .raw(Default::default())
        .try_for_each_with_raw(
            |_| -> Result<(), Infallible> { panic!("structured row for raw-only filter") },
            |raw| {
                assert!(raw.hit.is_raw_fallback);
                assert!(raw.error.is_some_and(|s| !s.is_empty()));
                assert_eq!(raw.failure_kind, Some(FailureKind::Schema));
                assert!(raw.payload.is_none());
                assert_eq!(raw.hit.range, 0..13);
                ids.push(raw.hit.id);
                Ok(())
            },
        )
        .await
        .unwrap();
    assert_eq!(ids, names);
    assert_eq!(summary.total, 0);
    assert_eq!(summary.raw_total, names.len() as u64);
    assert_eq!(summary.raw_emitted, summary.raw_total);
    assert_eq!(summary.candidates_scanned, 0);
    assert_eq!(col.failed_files().len(), names.len());
}

#[test]
fn raw_file_masks_and_diagnostics_survive_refresh_compact_save_and_open() {
    runtime().block_on(async {
        let data = TestDir::new("raw_sources");
        let cache = TestDir::new("raw_cache");
        data.write("a.json", br#"{"id":"a","year":1800}"#);
        data.write("b.json", b"broken needle");
        data.write("c.json", b"broken needle");
        let options = opts(1, Some(64));
        let (loader, tracker) = PersistJsonLoader::with_tracker(&data);
        let mut col = FileCollection::build(loader, base_settings(), options)
            .await
            .unwrap();
        assert_raw_cache_hits(&col, &["b.json", "c.json"]).await;
        tracker.reset();
        assert_eq!(col.refresh().await.unwrap().files_unchanged, 3);
        assert_eq!(tracker.disk_opens(), 0);
        data.write("b.json", br#"{"id":"repaired","year":1800}"#);
        let refresh = col.refresh().await.unwrap();
        assert_eq!(
            (
                refresh.files_updated,
                refresh.records_deleted,
                refresh.records_added
            ),
            (1, 1, 1)
        );
        assert_eq!(col.catalog().metadata("repaired").len(), 1);
        assert_raw_cache_hits(&col, &["c.json"]).await;
        col.compact(CompactPolicy {
            min_deleted_ratio: 0.0,
            max_small_segments: 0,
        })
        .await
        .unwrap();
        assert_raw_cache_hits(&col, &["c.json"]).await;
        col.save(&cache.0).unwrap();
        for use_mmap in [false, true] {
            let open = |options| {
                FileCollection::open(
                    PersistJsonLoader::new(&data),
                    base_settings(),
                    options,
                    &cache.0,
                    CacheOptions {
                        use_mmap,
                        verify_segment_checksums: true,
                    },
                )
            };
            let mut opened = open(options).unwrap();
            assert_raw_cache_hits(&opened, &["c.json"]).await;
            assert_eq!(opened.remove_file(data.path("c.json")), Some(1));
            assert_raw_cache_hits(&opened, &[]).await;
            assert_eq!(
                open(BuildOptions {
                    index_failed_as_raw_text: false,
                    ..options
                })
                .err(),
                Some(OpenError::SchemaChanged)
            );
        }
    });
}

/// Each file emits a configured `path=target` relation or `path=text:value` scalar.
struct RelationTestLoader(PathBuf);

impl RelationTestLoader {
    fn row(bytes: &[u8]) -> Result<crate::Value, Error> {
        let line = std::str::from_utf8(bytes).map_err(|e| Error::Reader(e.to_string()))?;
        let (path, target) = line
            .split_once('=')
            .ok_or(Error::InvalidPredicate("expected path=target"))?;
        let value = if let Some(text) = target.strip_prefix("text:") {
            crate::Value::String(text.to_owned().into())
        } else {
            crate::Value::Relation {
                collection: target.to_owned().into(),
                id: "123".into(),
            }
        };
        Ok(crate::Value::Object([(path.into(), value)].into()))
    }
}

impl FileLoader for RelationTestLoader {
    type Scratch = ();
    async fn discover(&self, sender: Discovery) -> Result<(), Error> {
        let mut files = fs::read_dir(&self.0)?
            .map(|e| e.map(|v| v.path()))
            .collect::<Result<Vec<_>, _>>()?;
        files.sort();
        sender.ordered(files.into_iter()).await
    }
    async fn records(
        &self,
        input: FileInput<'_>,
        _: &mut (),
        mut emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        emit(
            0..input.bytes.len() as u64,
            "row",
            &[],
            &Self::row(input.bytes)?,
        )
    }
    fn decode(
        &self,
        _: FileHit<'_>,
        bytes: &[u8],
        _: &mut (),
        emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        emit(&Self::row(bytes)?)
    }
}

fn open_relation_fixture(
    data: &TestDir,
    cache: &TestDir,
    settings: &Settings,
    use_mmap: bool,
) -> FileCollection<RelationTestLoader> {
    FileCollection::open(
        RelationTestLoader(data.0.clone()),
        settings.clone(),
        Default::default(),
        &cache.0,
        CacheOptions {
            use_mmap,
            verify_segment_checksums: true,
        },
    )
    .unwrap()
}

#[test]
fn persisted_file_relations_survive_incremental_adds_tombstones_and_compaction() {
    runtime().block_on(async {
        let data = TestDir::new("relation-persist-data");
        let cache = TestDir::new("relation-persist-cache");
        let original = data.write("first", b"z=places");
        let settings = Settings {
            fields: vec!["a".parse().unwrap(), "z".parse().unwrap()],
            auto_fts: false,
            ..Default::default()
        };
        let build = || RelationTestLoader(data.0.clone());
        let mut col = FileCollection::build(build(), settings.clone(), Default::default())
            .await
            .unwrap();
        col.save(&cache.0).unwrap();
        for use_mmap in [false, true] {
            let open = || open_relation_fixture(&data, &cache, &settings, use_mmap);
            let mut col = open();
            let path = "z".parse().unwrap();
            assert_eq!(col.relations().count(), 1);
            assert_eq!(
                col.relation_slots(&path, "places", &["123"]).unwrap()[0].len(),
                1
            );
            let added = data.write("second", b"a=agents");
            col.add_file(&added).await.unwrap();
            col.save(&cache.0).unwrap();
            let mut col = open();
            assert_eq!(col.relations().count(), 2);
            assert_eq!(
                col.relation_target_slots(&path, "places").unwrap()[0].len(),
                1
            );
            assert_eq!(col.remove_file(&original), Some(1));
            assert!(
                col.relation_slots(&path, "places", &["123"])
                    .unwrap()
                    .iter()
                    .all(|s| s.is_empty())
            );
            col.compact(CompactPolicy::default()).await.unwrap();
            col.save(&cache.0).unwrap();
            let reopened = open();
            assert_eq!(
                reopened
                    .relations()
                    .map(|(p, _)| p.to_string())
                    .collect::<Vec<_>>(),
                ["a"]
            );
            assert_eq!(
                reopened
                    .relation_target_slots(&"a".parse().unwrap(), "agents")
                    .unwrap()
                    .iter()
                    .map(|s| s.len())
                    .sum::<u64>(),
                1
            );
            fs::remove_file(added).unwrap();
            let mut restored = FileCollection::build(build(), settings.clone(), Default::default())
                .await
                .unwrap();
            restored.save(&cache.0).unwrap();
        }
    });
}

#[test]
fn late_file_relation_on_declared_field_preserves_earlier_plain_string_membership() {
    runtime().block_on(async {
        let data = TestDir::new("late-relation");
        data.write("first", b"ref=text:before");
        let settings = Settings {
            fields: vec!["ref".parse().unwrap()],
            auto_fts: false,
            ..Default::default()
        };
        let mut col = FileCollection::build(
            RelationTestLoader(data.0.clone()),
            settings,
            Default::default(),
        )
        .await
        .unwrap();
        let later = data.write("second", b"ref=places");
        col.add_file(later).await.unwrap();
        let facets = col
            .facets(&crate::FacetRequest::new("ref".parse().unwrap()))
            .await
            .unwrap();
        assert_eq!(facets.distinct_total, 2);
        let summary = col
            .query(Query::parse(r#"ref = "before""#).unwrap())
            .delivery(crate::FileDelivery::Locator)
            .for_each(|_| {})
            .await
            .unwrap();
        assert_eq!(summary.total, 1);
    });
}

fn assert_forward_row(col: &FileCollection<PersistJsonLoader>, id: &str, group: &str) {
    let hit = &col.catalog.metadata(id)[0];
    let path = field("group");
    let expected = crate::IndexedFieldValue::Scalar(crate::Value::String(group.to_owned().into()));
    assert_eq!(
        col.field_column(&path).unwrap().get(hit.handle).unwrap(),
        expected
    );
    assert_eq!(
        col.indexed_field_value(hit.handle, &path).unwrap(),
        Some(expected)
    );
    let missing = field("unindexed");
    assert!(col.field_column(&missing).is_none());
    assert_eq!(col.indexed_field_value(hit.handle, &missing).unwrap(), None);
}

fn assert_reopened_forward_columns(
    data: &TestDir,
    cache: &TestDir,
    settings: &Settings,
    build: BuildOptions,
) {
    for use_mmap in [false, true] {
        for verify_segment_checksums in [false, true] {
            let opened = FileCollection::open(
                PersistJsonLoader::new(data),
                settings.clone(),
                build,
                &cache.0,
                CacheOptions {
                    use_mmap,
                    verify_segment_checksums,
                },
            )
            .unwrap();
            if use_mmap {
                assert_all_segments_mapped(&opened, false);
            }
            assert_forward_row(&opened, "doc-130", "alpha");
        }
    }
}

#[test]
fn forward_field_column_round_trips_through_save_mmap_delta_and_compact() {
    runtime().block_on(async {
        let data = TestDir::new("forward-data");
        let cache = TestDir::new("forward-cache");
        let docs = write_numbered_docs(&data, 132);
        let settings = Settings {
            fields: vec![field("group"), field("id"), field("tag")],
            auto_fts: false,
            ..Default::default()
        };
        let build = opts(1, Some(64));
        let mut col = FileCollection::build(PersistJsonLoader::new(&data), settings.clone(), build)
            .await
            .unwrap();
        assert_forward_row(&col, "doc-130", "alpha");
        col.save(&cache.0).unwrap();
        assert_reopened_forward_columns(&data, &cache, &settings, build);
        let removed = col.catalog.metadata("doc-001")[0].handle;
        assert_eq!(col.remove_file(&docs[1].0), Some(1));
        assert!(
            col.field_column(&field("group"))
                .unwrap()
                .get(removed)
                .is_err()
        );
        assert!(col.indexed_field_value(removed, &field("group")).is_err());
        fs::write(
            &docs[0].0,
            make_simple_doc("doc-000", "new", 0, 1, "edited"),
        )
        .unwrap();
        let added = data.write("added.json", br#"{"id":"added","group":"added"}"#);
        col.apply_changes(FileMutation {
            added: vec![added],
            updated: vec![docs[0].0.clone()],
            ..Default::default()
        })
        .await
        .unwrap();
        for compact in [false, true] {
            if compact {
                col.compact(CompactPolicy {
                    min_deleted_ratio: 0.0,
                    max_small_segments: 0,
                })
                .await
                .unwrap();
            }
            assert_forward_row(&col, "doc-000", "new");
            assert_forward_row(&col, "added", "added");
            assert_forward_row(&col, "doc-130", "alpha");
        }
    });
}

#[test]
fn compact_forward_relations_with_different_segment_local_ids() {
    runtime().block_on(async {
        let data = TestDir::new("forward-intern");
        let cache = TestDir::new("forward-intern-cache");
        let first = data.write("first", b"ref=people");
        let settings = Settings {
            fields: vec![field("ref")],
            auto_fts: false,
            ..Default::default()
        };
        let build = opts(1, Some(64));
        let loader = || RelationTestLoader(data.0.clone());
        let mut col = FileCollection::build(loader(), settings.clone(), build)
            .await
            .unwrap();
        let second = data.write("second", b"ref=places");
        col.add_file(&second).await.unwrap();
        let check = |col: &FileCollection<RelationTestLoader>| {
            let hits = col.catalog.metadata("row");
            assert_eq!(hits.len(), 2);
            let path = field("ref");
            for hit in hits {
                let name = if hit.path == first {
                    "people"
                } else {
                    assert_eq!(hit.path, second);
                    "places"
                };
                let expected = crate::IndexedFieldValue::Scalar(crate::Value::Relation {
                    collection: name.into(),
                    id: "123".into(),
                });
                assert_eq!(
                    col.field_column(&path).unwrap().get(hit.handle).unwrap(),
                    expected
                );
            }
        };
        check(&col);
        col.compact(CompactPolicy {
            min_deleted_ratio: 0.0,
            max_small_segments: 0,
        })
        .await
        .unwrap();
        check(&col);
        col.save(&cache.0).unwrap();
        check(
            &FileCollection::open(loader(), settings, build, &cache.0, Default::default()).unwrap(),
        );
    });
}

#[test]
fn corrupt_forward_section_detected_with_checksum_verification() {
    runtime().block_on(async {
        let data = TestDir::new("forward-corrupt-data");
        let cache = TestDir::new("forward-corrupt-cache");
        data.write("x.json", br#"{"id":"x","v":1}"#);
        let settings = Settings {
            fields: vec![field("v")],
            auto_fts: false,
            ..Default::default()
        };
        let build = opts(1, Some(64));
        FileCollection::build(PersistJsonLoader::new(&data), settings.clone(), build)
            .await
            .unwrap()
            .save(&cache.0)
            .unwrap();
        // Without an FTS blob the final byte belongs to the last field's forward payload.
        flip_last_byte(&cache.path("seg_00000001.idx"), 1);
        assert!(matches!(
            FileCollection::open(
                PersistJsonLoader::new(&data),
                settings,
                build,
                &cache.0,
                CacheOptions {
                    use_mmap: true,
                    verify_segment_checksums: true
                }
            ),
            Err(OpenError::CorruptCache(_))
        ));
    });
}

#[tokio::test]
async fn open_mmap_catalog_supports_lazy_routes_post_open_mutations_and_resave() {
    for use_mmap in [true, false] {
        check_mapped_mutations(use_mmap).await;
    }
}

async fn check_mapped_mutations(use_mmap: bool) {
    let data = TestDir::new("mapped-mutations");
    let cache = TestDir::new("mapped-mutations-cache");
    let (multi, ranges, single, broken) = write_roundtrip_dataset(&data);
    let build = opts(1, Some(64));
    let open = || {
        FileCollection::open(
            PersistJsonLoader::new(&data),
            roundtrip_settings(),
            build,
            &cache.0,
            CacheOptions {
                use_mmap,
                verify_segment_checksums: true,
            },
        )
        .unwrap()
    };
    let mut col = FileCollection::build(PersistJsonLoader::new(&data), roundtrip_settings(), build)
        .await
        .unwrap();
    let inline = col.add(br#"{"id":"inline"}"#, "inline").await.unwrap()[0];
    col.save(&cache.0).unwrap();
    let mut col = open();
    assert!(col.catalog.routes.read().unwrap().paths.is_empty());
    assert!(col.catalog.routes.read().unwrap().ids_empty());
    assert!(col.catalog.bases.get().is_none());
    assert!(col.segments.len() > 1 && col.catalog.has_duplicate_ids());
    assert_eq!(col.catalog.metadata("dup-id").len(), 3);
    assert_eq!(col.catalog.resolve(inline).unwrap().id, "inline");
    assert_eq!(
        col.catalog
            .record_ids(&multi, ranges[0].1.clone())
            .first()
            .copied(),
        Some("multi-00")
    );
    assert!(matches!(
        col.file_entry(&broken).unwrap().status,
        FileStatus::Failed(_)
    ));
    let before = col.clone();
    fs::write(&single, br#"{"id":"replacement"}"#).unwrap();
    col.update_file(&single).await.unwrap();
    assert_eq!(col.catalog.metadata("replacement").len(), 1);
    assert!(col.catalog.metadata("rec-005").is_empty());
    let removed = data.path("d001.json");
    fs::remove_file(&removed).unwrap();
    assert_eq!(col.remove_file(&removed), Some(1));
    assert!(col.file_entry(&removed).is_none());
    col.add(br#"{"id":"rec-000"}"#, "dup-inline").await.unwrap();
    assert_eq!(col.catalog.metadata("rec-000").len(), 2);
    let touched = data.path("d002.json");
    let old_version = before.file_entry(&touched).unwrap().version.unwrap();
    let stamp = set_mtime(&touched, old_version.modified + Duration::from_secs(2));
    assert_eq!(col.refresh().await.unwrap().files_metadata_only, 1);
    assert_eq!(
        before.file_entry(&touched).unwrap().version.unwrap(),
        old_version
    );
    col.save(&cache.0).unwrap();
    check_resaved_mutations(&col, open(), &touched, stamp).await;
}

async fn check_resaved_mutations(
    col: &FileCollection<PersistJsonLoader>,
    mut reopened: FileCollection<PersistJsonLoader>,
    touched: &Path,
    stamp: SystemTime,
) {
    for compact in [false, true] {
        if compact {
            reopened
                .compact(CompactPolicy {
                    min_deleted_ratio: 0.0,
                    max_small_segments: 0,
                })
                .await
                .unwrap();
        }
        assert_eq!(
            reopened
                .file_entry(touched)
                .unwrap()
                .version
                .unwrap()
                .modified,
            stamp
        );
        assert!(reopened.catalog.has_duplicate_ids());
        assert_eq!(reopened.catalog.metadata("rec-000").len(), 2);
        assert_eq!(reopened.catalog.metadata("dup-id").len(), 3);
        assert!(reopened.catalog.metadata("rec-001").is_empty());
        assert_eq!(reopened.catalog.metadata("replacement").len(), 1);
        let page = |hits: Vec<OwnedHit>| hits.into_iter().map(hit_content_key).collect::<Vec<_>>();
        let query = Query::default();
        let (expected, _) = run_query(col, query.clone(), FileDelivery::Bytes).await;
        let (actual, _) = run_query(&reopened, query, FileDelivery::Bytes).await;
        assert_eq!(page(actual), page(expected));
    }
}

#[tokio::test]
async fn open_corrupt_manifest_meta_and_catalog_checksums() {
    let data = TestDir::new("bad-sections");
    let cache = TestDir::new("bad-sections-cache");
    data.write("a.json", br#"{"id":"a"}"#);
    let build = opts(1, Some(64));
    let mut col = FileCollection::build(PersistJsonLoader::new(&data), base_settings(), build)
        .await
        .unwrap();
    col.save(&cache.0).unwrap();
    let path = cache.path("manifest.bin");
    let original = fs::read(&path).unwrap();
    for (offset, verify) in [
        (Some(128), false),
        (Some(original.len() - 1), true),
        (None, false),
    ] {
        let mut bytes = original.clone();
        if let Some(i) = offset {
            bytes[i] ^= 1;
        } else {
            bytes.pop();
        }
        fs::write(&path, bytes).unwrap();
        for use_mmap in [true, false] {
            let result = FileCollection::open(
                PersistJsonLoader::new(&data),
                base_settings(),
                build,
                &cache.0,
                CacheOptions {
                    use_mmap,
                    verify_segment_checksums: verify,
                },
            );
            assert!(matches!(result, Err(OpenError::CorruptCache(_))));
        }
    }
}

fn stream_build<'a>(
    data: &TestDir,
    cache: &'a TestDir,
    options: BuildOptions,
    cache_options: CacheOptions,
    cancel: &'a crate::CancelToken,
) -> impl Future<Output = Result<FileCollection<PersistJsonLoader>, Error>> + 'a {
    FileCollection::build_to_cache(
        PersistJsonLoader::new(data),
        roundtrip_settings(),
        options,
        &cache.0,
        cache_options,
        cancel,
    )
}

fn assert_no_staging(dir: &Path) {
    assert!(
        list_cache_files(dir)
            .iter()
            .all(|n| !n.starts_with(".build-"))
    );
}

#[tokio::test]
async fn build_to_cache_matches_build_save_open_across_all_features() {
    for use_mmap in [true, false] {
        let data = TestDir::new("stream-data");
        let cache = TestDir::new("stream-cache");
        let reference = TestDir::new("stream-reference");
        let (multi, ranges, single, broken) = write_roundtrip_dataset(&data);
        write_numbered_docs(&data, 20);
        data.write("empty.jsonl", b"");
        data.write("reverse.jsonl", b"01");
        fs::write(&broken, b"broken-file!!").unwrap();
        let build = BuildOptions {
            index_failed_as_raw_text: true,
            ..opts(1, Some(64))
        };
        let open = CacheOptions {
            use_mmap,
            verify_segment_checksums: true,
        };
        let reopen = |cache: &TestDir| {
            FileCollection::open(
                PersistJsonLoader::new(&data),
                roundtrip_settings(),
                build,
                &cache.0,
                open,
            )
            .unwrap()
        };
        let heap =
            FileCollection::build(PersistJsonLoader::new(&data), roundtrip_settings(), build)
                .await
                .unwrap();
        heap.clone().save(&reference.0).unwrap();
        let expected = reopen(&reference);
        let mut col = stream_build(&data, &cache, build, open, &crate::CancelToken::none())
            .await
            .unwrap();
        assert_no_staging(&cache.0);
        assert!(col.catalog.unchanged_base().is_some());
        assert!(col.catalog.routes.read().unwrap().ids_empty());
        assert!(col.catalog.routes.read().unwrap().paths.is_empty());
        assert!(col.catalog.has_duplicate_ids());
        assert_eq!(col.catalog.metadata("dup-id").len(), 3);
        assert_eq!(
            col.catalog
                .record_ids(&multi, ranges[0].1.clone())
                .first()
                .copied(),
            Some("multi-00")
        );
        assert_eq!(
            col.catalog
                .record_ids(&data.path("reverse.jsonl"), 0..1)
                .first()
                .copied(),
            Some("first")
        );
        assert_stream_parity(&col, &expected).await;
        fs::write(&single, br#"{"id":"replacement"}"#).unwrap();
        col.update_file(&single).await.unwrap();
        fs::remove_file(&broken).unwrap();
        col.remove_file(&broken).unwrap();
        col.refresh().await.unwrap();
        col.save(&cache.0).unwrap();
        let mut reopened = reopen(&cache);
        reopened.compact(CompactPolicy::default()).await.unwrap();
        assert_eq!(reopened.catalog.metadata("replacement").len(), 1);
        assert!(reopened.file_entry(&broken).is_none());
    }
}

async fn assert_stream_parity(
    col: &FileCollection<PersistJsonLoader>,
    expected: &FileCollection<PersistJsonLoader>,
) {
    assert_eq!(owned_file_entries(col), owned_file_entries(expected));
    assert_eq!(
        owned_failures(col.failed_files()),
        owned_failures(expected.failed_files())
    );
    assert_raw_cache_hits(col, &["z_broken.json"]).await;
    for q in [Query::default(), Query::parse("score >= 0").unwrap()] {
        let hits = |h: Vec<OwnedHit>| h.into_iter().map(hit_content_key).collect::<Vec<_>>();
        let (left, _) = run_query(expected, q.clone(), FileDelivery::Locator).await;
        let (right, _) = run_query(col, q, FileDelivery::Locator).await;
        assert_eq!(hits(left), hits(right));
    }
}

#[tokio::test]
async fn build_to_cache_rebuild_uses_fresh_disk_ids_and_cleans_old_segments() {
    let data = TestDir::new("stream-rebuild");
    let cache = TestDir::new("stream-rebuild-cache");
    write_numbered_docs(&data, 150);
    let cancel = crate::CancelToken::none();
    let build = || {
        stream_build(
            &data,
            &cache,
            opts(2, Some(64)),
            CacheOptions::default(),
            &cancel,
        )
    };
    let old = build().await.unwrap();
    let files = list_cache_files(&cache.0);
    for id in 1..=3 {
        assert!(files.contains(&format!("seg_{id:08}.idx")));
    }
    let new = build().await.unwrap();
    let files = list_cache_files(&cache.0);
    for id in 1..=3 {
        assert!(!files.contains(&format!("seg_{id:08}.idx")));
    }
    for id in 4..=6 {
        assert!(files.contains(&format!("seg_{id:08}.idx")));
    }
    for col in [&old, &new] {
        assert_eq!(
            col.query(Query::default())
                .collect()
                .await
                .unwrap()
                .summary
                .total,
            150
        );
    }
    assert_no_staging(&cache.0);
}

#[tokio::test]
async fn build_to_cache_empty_collection_roundtrips() {
    let data = TestDir::new("stream-empty");
    let cache = TestDir::new("stream-empty-cache");
    let opt = BuildOptions::default();
    let c = stream_build(
        &data,
        &cache,
        opt,
        CacheOptions::default(),
        &crate::CancelToken::none(),
    )
    .await
    .unwrap();
    assert!(c.catalog.is_empty());
    assert!(cache.path("manifest.bin").is_file());
    let opened = FileCollection::open(
        PersistJsonLoader::new(&data),
        roundtrip_settings(),
        opt,
        &cache.0,
        CacheOptions::default(),
    )
    .unwrap();
    assert!(opened.catalog.is_empty());
}

#[tokio::test]
async fn build_to_cache_failure_and_cancellation_preserve_existing_cache() {
    let data = TestDir::new("stream-fail-data");
    let cache = TestDir::new("stream-fail-cache");
    let options = opts(1, Some(64));
    let source = crate::CancelSource::new();
    write_numbered_docs(&data, 150);
    stream_build(
        &data,
        &cache,
        options,
        CacheOptions::default(),
        &source.token(),
    )
    .await
    .unwrap();
    let manifest = fs::read(cache.path("manifest.bin")).unwrap();
    data.write("zzz-error.json", b"stop after spill");
    for cancel in [false, true] {
        let loader = PersistJsonLoader::new(&data);
        loader
            .tracker
            .interrupt
            .lock()
            .unwrap()
            .replace((cache.0.clone(), cancel.then(|| source.clone())));
        let result = FileCollection::build_to_cache(
            loader,
            roundtrip_settings(),
            options,
            &cache.0,
            CacheOptions::default(),
            &source.token(),
        )
        .await;
        let error = result.err().unwrap();
        if cancel {
            assert_eq!(error, Error::Cancelled);
        } else {
            assert_eq!(error, Error::Storage("injected loader failure".into()));
        }
        assert_no_staging(&cache.0);
        assert_eq!(manifest, fs::read(cache.path("manifest.bin")).unwrap());
        let reopened = FileCollection::open(
            PersistJsonLoader::new(&data),
            roundtrip_settings(),
            options,
            &cache.0,
            CacheOptions::default(),
        )
        .unwrap();
        assert_eq!(reopened.query(Query::default()).count().await.unwrap(), 150);
    }
    assert_eq!(
        stream_build(
            &data,
            &cache,
            options,
            CacheOptions::default(),
            &source.token()
        )
        .await
        .err(),
        Some(Error::Cancelled)
    );
}

#[tokio::test]
async fn build_to_cache_giant_file_repack_spills_cleanly() {
    let data = TestDir::new("stream-repack");
    let cache = TestDir::new("stream-repack-cache");
    write_numbered_docs(&data, 10);
    let rows = (0..200)
        .map(|i| format!(r#"{{"id":"giant-{i:03}"}}"#))
        .collect::<Vec<_>>();
    data.write("z-giant.jsonl", rows.join("\n").as_bytes());
    // Keep the ten small files and the giant file in one ordered discovery batch so that
    // the giant file's sealed pieces must be repacked into the partially filled first segment.
    let loader = PersistJsonLoader::new(&data);
    loader.tracker.single_batch.store(true, Ordering::Relaxed);
    let col = FileCollection::build_to_cache(
        loader,
        roundtrip_settings(),
        opts(4, Some(64)),
        &cache.0,
        CacheOptions::default(),
        &crate::CancelToken::none(),
    )
    .await
    .unwrap();
    let (hits, summary) = run_query(&col, Query::default(), FileDelivery::Locator).await;
    assert_eq!(summary.total, 210);
    assert_eq!(hits.len(), 210);
    for (i, hit) in hits[10..].iter().enumerate() {
        assert_eq!(hit.id, format!("giant-{i:03}"));
    }
    assert_no_staging(&cache.0);
}

#[tokio::test]
async fn overlapping_writers_preserve_staging_and_prior_cache() {
    let data = TestDir::new("stream-exclusive");
    let cache = TestDir::new("stream-exclusive-cache");
    write_numbered_docs(&data, 2);
    let cancel = crate::CancelToken::none();
    let options = opts(1, Some(64));
    let mut live = stream_build(&data, &cache, options, CacheOptions::default(), &cancel)
        .await
        .unwrap();
    let staged = super::persist::stage_collection_to_cache(
        Arc::new(PersistJsonLoader::new(&data)),
        roundtrip_settings(),
        options,
        &cache.0,
        &cache.0,
        false,
        &cancel,
    )
    .await
    .unwrap();
    assert!(live.save(&cache.0).is_err());
    assert!(
        stream_build(&data, &cache, options, CacheOptions::default(), &cancel)
            .await
            .is_err()
    );
    assert!(staged.sink.stage_dir().join("manifest.bin").is_file());
    drop(staged);
    live.save(&cache.0).unwrap();
    assert_no_staging(&cache.0);
}

#[test]
fn dynamic_spill_worker_limit_scales_with_cpus_memory_and_settings() {
    const MIB: usize = 1024 * 1024;
    let defaults = (4096, 8 * MIB);
    let big_mem = Some(32 * 1024 * MIB);
    assert_eq!(super::build::spill_worker_limit(1, big_mem, 1, defaults), 1);
    assert_eq!(super::build::spill_worker_limit(4, big_mem, 1, defaults), 4);
    assert_eq!(
        super::build::spill_worker_limit(32, big_mem, 1, defaults),
        12
    );
    assert_eq!(
        super::build::spill_worker_limit(32, big_mem, 0, defaults),
        16
    );
    assert!(
        super::build::spill_worker_limit(64, big_mem, 1, defaults)
            > super::build::spill_worker_limit(32, big_mem, 1, defaults)
    );
    assert_eq!(
        super::build::spill_worker_limit(32, big_mem, 2, defaults),
        8
    );
    // Tight container memory clamps concurrency automatically to avoid OOM.
    assert_eq!(
        super::build::spill_worker_limit(32, Some(200 * MIB), 1, defaults),
        1
    );
    assert_eq!(
        super::build::spill_worker_limit(32, Some(512 * MIB), 1, defaults),
        4
    );
    // Larger segment limits reduce concurrency proportionally to per-worker scratch cost.
    assert!(
        super::build::spill_worker_limit(32, big_mem, 1, (16384, 32 * MIB))
            < super::build::spill_worker_limit(32, big_mem, 1, defaults)
    );
}

#[test]
fn parse_meminfo_available_reads_available_and_falls_back_to_free() {
    let meminfo =
        "MemTotal:       32465240 kB\nMemFree:         1884924 kB\nMemAvailable:   22637508 kB\n";
    assert_eq!(
        super::build::parse_meminfo_available(meminfo),
        Some(22_637_508 * 1024)
    );
    let no_avail = "MemTotal: 1000 kB\nMemFree: 512 kB\n";
    assert_eq!(
        super::build::parse_meminfo_available(no_avail),
        Some(512 * 1024)
    );
    assert_eq!(super::build::parse_meminfo_available("invalid"), None);
}

#[tokio::test]
async fn build_to_cache_giant_failing_file_recovers_prior_files_and_cleans_spilled_segments() {
    let data = TestDir::new("late-error");
    write_numbered_docs(&data, 20);
    let rows = (0..200)
        .map(|i| {
            if i == 179 {
                "invalid".into()
            } else {
                format!(r#"{{"id":"giant-{i}"}}"#)
            }
        })
        .collect::<Vec<_>>();
    data.write("f009a.jsonl", rows.join("\n").as_bytes());
    for raw in [false, true] {
        let cache = TestDir::new("late-error-cache");
        let options = BuildOptions {
            index_failed_as_raw_text: raw,
            ..opts(1, Some(64))
        };
        let col = stream_build(
            &data,
            &cache,
            options,
            Default::default(),
            &crate::CancelToken::none(),
        )
        .await
        .unwrap();
        let live_count = col.segments.len();
        drop(col);
        assert_no_staging(&cache.0);
        assert_eq!(
            list_cache_files(&cache.0)
                .iter()
                .filter(|n| n.ends_with(".idx"))
                .count(),
            live_count
        );
        let reopened = FileCollection::open(
            PersistJsonLoader::new(&data),
            roundtrip_settings(),
            options,
            &cache.0,
            Default::default(),
        )
        .unwrap();
        let (hits, _) = run_query(&reopened, Query::default(), FileDelivery::Locator).await;
        assert_eq!(hits.len(), 20);
        assert_eq!(reopened.catalog().len(), 20 + usize::from(raw));
        let fallback = reopened.catalog().metadata("f009a.jsonl");
        assert_eq!(fallback.len(), usize::from(raw));
        assert!(fallback.iter().all(|hit| hit.is_raw_fallback));
        assert!(hits.iter().all(|h| !h.id.starts_with("giant-")));
        for i in 0..20 {
            assert_eq!(reopened.catalog().metadata(&format!("doc-{i:03}")).len(), 1);
        }
        assert_eq!(reopened.failed_files().len(), 1);
    }
}

#[tokio::test]
async fn build_to_cache_multi_worker_eof_tail_packing_and_empty_files() {
    let data = TestDir::new("worker-tails");
    let cache = TestDir::new("worker-tails-cache");
    write_numbered_docs(&data, 150);
    for i in 0..5 {
        data.write(&format!("empty-{i}.jsonl"), b"");
    }
    let col = stream_build(
        &data,
        &cache,
        opts(4, Some(64)),
        Default::default(),
        &crate::CancelToken::none(),
    )
    .await
    .unwrap();
    let counts: Vec<_> = col.segments.iter().map(|s| s.count()).collect();
    assert_eq!(counts, [64, 64, 22]);
    let (hits, _) = run_query(&col, Query::default(), FileDelivery::Locator).await;
    assert_eq!(hits.len(), 150);
    for i in 0..150 {
        assert_eq!(col.catalog().metadata(&format!("doc-{i:03}")).len(), 1);
    }
    assert_eq!(
        col.files()
            .filter(|f| matches!(f.status, FileStatus::Indexed(0)))
            .count(),
        5
    );
}

#[tokio::test]
async fn rollback_publishes_pending_segments_with_their_surviving_file_tail() {
    let data = TestDir::new("pending-rollback");
    let rows = |name: &str, count| {
        (0..count)
            .map(|i| format!(r#"{{"id":"{name}-{i}"}}"#))
            .collect::<Vec<_>>()
            .join("\n")
    };
    data.write("a.jsonl", rows("first", 75).as_bytes());
    // The failed source seals the previous file's 11-row tail and a second full segment.
    data.write(
        "b.jsonl",
        format!("{}\ninvalid", rows("bad", 130)).as_bytes(),
    );
    data.write("c.jsonl", rows("last", 3).as_bytes());
    let options = BuildOptions {
        index_failed_as_raw_text: false,
        ..opts(1, Some(64))
    };
    for spill in [false, true] {
        let cache = TestDir::new("pending-rollback-cache");
        let col = if spill {
            stream_build(
                &data,
                &cache,
                options,
                Default::default(),
                &crate::CancelToken::none(),
            )
            .await
            .unwrap()
        } else {
            FileCollection::build(PersistJsonLoader::new(&data), roundtrip_settings(), options)
                .await
                .unwrap()
        };
        let (hits, _) = run_query(&col, Query::default(), FileDelivery::Locator).await;
        let expected = (0..75)
            .map(|i| format!("first-{i}"))
            .chain((0..3).map(|i| format!("last-{i}")));
        assert!(
            hits.iter()
                .map(|h| &h.id)
                .eq(expected.collect::<Vec<_>>().iter())
        );
        assert_eq!(col.failed_files().len(), 1);
    }
}

#[tokio::test]
async fn named_indexes_roundtrip_with_both_writers_and_backings() {
    let data = TestDir::new("named-data");
    let cache = TestDir::new("named-cache");
    data.write(
        "a.json",
        br#"{"id":"a","year":1900,"body":"body_word","title":"Normalized Word"}"#,
    );
    data.write("b.json", b"malformed normalized_word");
    data.write(
        "c.json",
        br#"{"id":"c","year":1901,"body":"body_word","title":"other"}"#,
    );
    let options = BuildOptions {
        index_failed_as_raw_text: true,
        ..opts(1, Some(64))
    };
    let settings = Settings::new()
        .fts_index("custom_norm")
        .fts_index("ids")
        .loader_version("ü".repeat(300));
    for streaming in [false, true] {
        let loader = PersistJsonLoader::new(&data);
        if streaming {
            FileCollection::build_to_cache(
                loader,
                settings.clone(),
                options,
                &cache.0,
                CacheOptions::default(),
                &crate::CancelToken::none(),
            )
            .await
            .unwrap();
        } else {
            FileCollection::build(loader, settings.clone(), options)
                .await
                .unwrap()
                .save(&cache.0)
                .unwrap();
        }
        for use_mmap in [false, true] {
            let loader = PersistJsonLoader::new(&data);
            let col = FileCollection::open(
                loader,
                settings.clone(),
                options,
                &cache.0,
                CacheOptions {
                    use_mmap,
                    verify_segment_checksums: true,
                },
            )
            .unwrap();
            assert!(
                col.indexes()
                    .any(|i| i.target == crate::IndexTarget::Fts("ids".into()))
            );
            assert!(
                col.catalog
                    .sources
                    .chunks
                    .iter()
                    .any(|s| s.indexes.raw_fallback.is_some())
            );
            let query = Query::parse(
                r#"year >= 1800 && "body_word" && custom_norm:"normalized_word":i SORT BY year"#,
            )
            .unwrap();
            let (hits, summary) = run_query(&col, query, FileDelivery::Locator).await;
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].id, "a");
            assert_eq!(summary.raw_total, 0);
        }
    }
}

#[tokio::test]
async fn persisted_named_index_order_and_loader_version_define_schema() {
    let data = TestDir::new("named-schema-data");
    let cache = TestDir::new("named-schema-cache");
    data.write("a.json", br#"{"id":"a"}"#);
    let loader = || PersistJsonLoader::new(&data);
    let build = opts(1, Some(64));
    let long = "缓存".repeat(120);
    for version in ["", long.as_str()] {
        let settings = Settings::new()
            .fts_index("first")
            .fts_index("second")
            .loader_version(version);
        FileCollection::build(loader(), settings.clone(), build)
            .await
            .unwrap()
            .save(&cache.0)
            .unwrap();
        for names in [
            vec!["second", "first"],
            vec!["first"],
            vec!["first", "renamed"],
            vec!["first", "second", "third"],
        ] {
            let mut changed = settings.clone();
            changed.fts_indexes = names.into_iter().map(str::to_owned).collect();
            assert_eq!(
                FileCollection::open(loader(), changed, build, &cache.0, Default::default()).err(),
                Some(OpenError::SchemaChanged)
            );
        }
        for different in ["", "1.2.3", long.as_str()] {
            if different != version {
                let changed = settings.clone().loader_version(different);
                assert_eq!(
                    FileCollection::open(loader(), changed, build, &cache.0, Default::default())
                        .err(),
                    Some(OpenError::SchemaChanged)
                );
            }
        }
    }
}

#[tokio::test]
async fn named_postings_survive_delta_and_tombstone_repack() {
    let data = TestDir::new("named-repack-data");
    let cache = TestDir::new("named-repack-cache");
    let p = data.write("first.json", br#"{"id":"first","title":"Normalized Word"}"#);
    data.write(
        "second.json",
        br#"{"id":"second","title":"Normalized Word"}"#,
    );
    data.write("other.json", br#"{"id":"other","title":"other"}"#);
    let settings = Settings::new()
        .auto_fts(false)
        .fts_index("custom_norm")
        .fts_index("ids");
    let options = opts(1, Some(64));
    let mut col = FileCollection::build_to_cache(
        PersistJsonLoader::new(&data),
        settings.clone(),
        options,
        &cache.0,
        Default::default(),
        &crate::CancelToken::none(),
    )
    .await
    .unwrap();
    assert_eq!(col.delete_by_id("second"), 1);
    fs::remove_file(&p).unwrap();
    col.remove_file(&p).unwrap();
    data.write("added.json", br#"{"id":"added","title":"Normalized Word"}"#);
    col.refresh().await.unwrap();
    let compacted = col
        .compact(CompactPolicy {
            min_deleted_ratio: 0.01,
            max_small_segments: 0,
        })
        .await
        .unwrap();
    assert!(compacted.segments_rebuilt > 0);
    col.save(&cache.0).unwrap();
    let reopened = FileCollection::open(
        PersistJsonLoader::new(&data),
        settings,
        options,
        &cache.0,
        Default::default(),
    )
    .unwrap();
    for q in [r#"custom_norm:"normalized_word""#, r#"ids:/^added$/"#] {
        let (hits, _) = run_query(&reopened, Query::parse(q).unwrap(), FileDelivery::Locator).await;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "added");
    }
}

#[tokio::test]
async fn file_build_stream_and_open_validate_custom_index_declarations() {
    let data = TestDir::new("invalid-fts-data");
    let cache = TestDir::new("invalid-fts-cache");
    let open = CacheOptions::default();
    let options = BuildOptions::default();
    let loader = || PersistJsonLoader::new(&data);
    let cancel = crate::CancelToken::none();
    let mut invalid: Vec<_> = ["", "1abc", "-abc", "a.b", "a:b", "a/b", "a b", "ü"]
        .into_iter()
        .map(|name| Settings::new().fts_index(name))
        .collect();
    invalid.push(Settings::new().fts_index("x".repeat(65)));
    invalid.push(Settings {
        fts_indexes: (0..=32).map(|i| format!("n{i}")).collect(),
        ..Settings::default()
    });
    invalid.push(Settings {
        fts_indexes: vec!["ok".into(), "ok".into()],
        ..Settings::default()
    });
    for settings in invalid {
        let build = FileCollection::build(loader(), settings.clone(), options)
            .await
            .err()
            .unwrap();
        assert!(matches!(
            build,
            Error::InvalidFtsIndex(_) | Error::DuplicateFtsIndex(_)
        ));
        let staged = FileCollection::build_to_cache(
            loader(),
            settings.clone(),
            options,
            &cache.0,
            open,
            &cancel,
        )
        .await
        .err()
        .unwrap();
        assert_eq!(staged, build);
        let reopened = FileCollection::open(loader(), settings, options, &cache.0, open).err();
        assert!(matches!(reopened, Some(OpenError::InvalidSettings(_))));
    }
}

/// Check every sealed segment has the requested backing, including newly produced deltas.
pub(super) fn assert_segment_backing<L>(col: &FileCollection<L>, mapped: bool) {
    assert!(!col.catalog.sources.chunks.is_empty());
    for segment in &col.catalog.sources.chunks {
        let fts = segment.indexes.text_ref().expect("fixture enables FTS");
        assert_eq!(fts.is_mapped(), mapped);
        for field in segment.indexes.fields_slice() {
            assert_eq!(
                matches!(field.store_ref(), Store::Flat(s) if s.is_mapped()),
                mapped
            );
        }
    }
    if mapped {
        assert!(col.catalog.unchanged_base().is_some());
        let routes = col.catalog.routes.read().unwrap();
        assert!(routes.ids_empty());
        assert!(routes.paths.is_empty());
    }
}

async fn build_for_remap(data: &TestDir) -> FileCollection<PersistJsonLoader> {
    FileCollection::build(
        PersistJsonLoader::new(data),
        base_settings(),
        opts(1, Some(64)),
    )
    .await
    .unwrap()
}

fn reopen_for_remap(
    data: &TestDir,
    cache: &TestDir,
    options: CacheOptions,
) -> FileCollection<PersistJsonLoader> {
    FileCollection::open(
        PersistJsonLoader::new(data),
        base_settings(),
        opts(1, Some(64)),
        &cache.0,
        options,
    )
    .unwrap()
}

#[tokio::test]
async fn save_remaps_built_and_delta_segments_to_mmap() {
    let data = TestDir::new("remap-delta");
    let cache = TestDir::new("remap-cache");
    let docs = write_numbered_docs(&data, 64);
    let mut col = build_for_remap(&data).await;
    assert_segment_backing(&col, false);
    assert!(col.catalog.unchanged_base().is_none());
    col.save(&cache.0).unwrap();
    assert_segment_backing(&col, true);
    assert!(col.saved_at().is_some());
    let path = cache.path("seg_00000001.idx");
    let stamp = file_stamp(&path);
    fs::write(&docs[0].0, br#"{"id":"updated"}"#).unwrap();
    data.write("new.json", br#"{"id":"new"}"#);
    let changes = col.refresh().await.unwrap();
    assert_eq!((changes.files_updated, changes.files_added), (1, 1));
    let (last, bases) = col.catalog.sources.chunks.split_last().unwrap();
    assert!(!last.indexes.text_ref().unwrap().is_mapped());
    assert!(!bases.is_empty());
    assert!(
        bases
            .iter()
            .all(|s| s.indexes.text_ref().unwrap().is_mapped())
    );
    col.save(&cache.0).unwrap();
    assert_segment_backing(&col, true);
    assert_eq!(stamp, file_stamp(&path));
    let opened = reopen_for_remap(&data, &cache, CacheOptions::default());
    assert_query_parity(&col, &opened, Query::default()).await;
}

#[tokio::test]
async fn save_remaps_compacted_segments_to_mmap() {
    let data = TestDir::new("remap-compact");
    let cache = TestDir::new("remap-cache");
    let docs = write_numbered_docs(&data, 32);
    let mut col = build_for_remap(&data).await;
    col.save(&cache.0).unwrap();
    for (path, _) in &docs[..16] {
        assert_eq!(col.remove_file(path), Some(1));
    }
    assert!(
        col.compact(CompactPolicy::default())
            .await
            .unwrap()
            .segments_rebuilt
            > 0
    );
    assert_segment_backing(&col, false);
    col.save(&cache.0).unwrap();
    assert_segment_backing(&col, true);
    let opened = reopen_for_remap(&data, &cache, CacheOptions::default());
    assert_query_parity(&col, &opened, Query::default()).await;
}

#[tokio::test]
async fn save_preserves_name_path_root_and_state() {
    let data = TestDir::new("remap-name");
    let cache = TestDir::new("remap-cache");
    let mut col = build_for_remap(&data)
        .await
        .with_name("entries")
        .with_path_root(&data.0);
    col.save(&cache.0).unwrap();
    assert_eq!(col.name(), Some("entries"));
    assert_eq!(col.path_root.as_deref(), Some(data.0.as_path()));
    assert_eq!(col.state(), &BuildState::Complete);
}

#[tokio::test]
async fn save_respects_use_mmap_false() {
    let data = TestDir::new("remap-owned");
    let cache = TestDir::new("remap-cache");
    let docs = write_numbered_docs(&data, 3);
    build_for_remap(&data).await.save(&cache.0).unwrap();
    let options = CacheOptions {
        use_mmap: false,
        verify_segment_checksums: false,
    };
    let mut col = reopen_for_remap(&data, &cache, options);
    fs::write(&docs[0].0, br#"{"id":"replacement"}"#).unwrap();
    col.refresh().await.unwrap();
    col.save(&cache.0).unwrap();
    assert_segment_backing(&col, false);
    assert_eq!(col.cache_options(), options);
    assert_eq!(
        col.saved_at(),
        reopen_for_remap(&data, &cache, options).saved_at()
    );
    assert!(col.saved_at().is_some());
}

#[tokio::test]
async fn persisted_forks_restore_segments_with_changed_header_or_length() {
    let data = TestDir::new("persisted-forks");
    let cache = TestDir::new("fork-cache");
    // Only the ID bytes differ so the first replacement exercises the header comparison alone.
    let settings = Settings {
        auto_fts: false,
        ..Default::default()
    };
    let options = opts(1, Some(64));
    let mut first = FileCollection::build(PersistJsonLoader::new(&data), settings.clone(), options)
        .await
        .unwrap();
    first.save(&cache.0).unwrap();
    let mut second = first.clone();
    first
        .add(br#"{"id":"prior"}"#.to_vec(), "prior")
        .await
        .unwrap();
    second
        .add(br#"{"id":"later"}"#.to_vec(), "later")
        .await
        .unwrap();
    first.save(&cache.0).unwrap();
    let segment = first.catalog.sources.chunks.last().unwrap();
    let path = cache.path(&format!("seg_{:08}.idx", segment.disk_id));
    let prior = fs::read(&path).unwrap();
    second.save(&cache.0).unwrap();
    let later = fs::read(&path).unwrap();
    assert_eq!(prior.len(), later.len());
    let header = super::persist::SEG_HEADER_BYTES;
    assert_ne!(&prior[..header], &later[..header]);
    first.save(&cache.0).unwrap();
    assert_eq!(fs::read(&path).unwrap(), prior);
    // Keep the header identical while changing the length on a separate inode.
    let mut longer = prior.clone();
    longer.push(0);
    fs::rename(cache.write("longer", &longer), &path).unwrap();
    first.save(&cache.0).unwrap();
    assert_eq!(fs::read(&path).unwrap(), prior);
    let reopened = FileCollection::open(
        PersistJsonLoader::new(&data),
        settings,
        options,
        &cache.0,
        CacheOptions::default(),
    )
    .unwrap();
    assert_eq!(reopened.catalog().metadata("prior").len(), 1);
    assert!(reopened.catalog().metadata("later").is_empty());
}

#[tokio::test]
async fn compact_preserves_clean_segment_identity_and_reuses_file_on_save() {
    let data = TestDir::new("compact-identity");
    let cache = TestDir::new("compact-cache");
    let docs = write_numbered_docs(&data, 128);
    let mut col = build_for_remap(&data).await;
    assert!(matches!(col.save(""), Err(Error::Storage(_))));
    col.save(&cache.0).unwrap();
    assert_eq!(col.segments.len(), 2);
    let clean_path = cache.path("seg_00000001.idx");
    let clean_stamp = file_stamp(&clean_path);
    let clean_identity = col.catalog.sources.chunks[0].disk_identity;
    assert!(clean_identity.is_some());
    for (path, _) in &docs[64..96] {
        assert_eq!(col.remove_file(path), Some(1));
    }
    let summary = col.compact(CompactPolicy::default()).await.unwrap();
    assert_eq!((summary.segments_reused, summary.segments_rebuilt), (1, 1));
    assert_eq!(col.catalog.sources.chunks[0].disk_identity, clean_identity);
    assert!(
        col.catalog.sources.chunks[0]
            .indexes
            .text_ref()
            .unwrap()
            .is_mapped()
    );
    assert!(col.catalog.sources.chunks[1].disk_identity.is_none());
    col.save(&cache.0).unwrap();
    assert_eq!(file_stamp(&clean_path), clean_stamp);
    assert_segment_backing(&col, true);
    let opened = reopen_for_remap(&data, &cache, CacheOptions::default());
    assert_query_parity(&col, &opened, Query::default()).await;
}
