//! Exhaustive tests for incremental delta updates, `refresh()`, `compact()`, and inline records.
use super::*;
use crate::{CaseSensitivity, PathStep, Query, Sort, SortDirection, Term};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

/// Private temporary directory removed on drop, even when an assertion fails.
struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "obj-delta-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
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

/// Shared loader counters recording disk parses and inline parses separately.
#[derive(Default)]
struct OpenTracker {
    disk_opens: AtomicUsize,
    opened_paths: Mutex<Vec<PathBuf>>,
    inline_calls: AtomicUsize,
}

impl OpenTracker {
    fn reset(&self) {
        self.disk_opens.store(0, Ordering::SeqCst);
        self.opened_paths.lock().unwrap().clear();
        self.inline_calls.store(0, Ordering::SeqCst);
    }

    fn disk_opens(&self) -> usize {
        self.disk_opens.load(Ordering::SeqCst)
    }

    fn opened_paths(&self) -> Vec<PathBuf> {
        self.opened_paths.lock().unwrap().clone()
    }
}

/// Directory-scanning JSON/JSONL loader with open counting and inline record support.
struct CountingJsonLoader {
    dir: PathBuf,
    path_order: bool,
    tracker: Arc<OpenTracker>,
}

impl CountingJsonLoader {
    fn new(dir: &TestDir, path_order: bool) -> (Self, Arc<OpenTracker>) {
        let tracker = Arc::new(OpenTracker::default());
        let loader = Self {
            dir: dir.0.clone(),
            path_order,
            tracker: tracker.clone(),
        };
        (loader, tracker)
    }
}

/// Emit each non-empty newline-delimited JSON object from `input` with exact byte ranges.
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
        emit(start..end, id, &[], &value)?;
    }
    Ok(())
}

impl FileLoader for CountingJsonLoader {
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
        self.tracker.disk_opens.fetch_add(1, Ordering::SeqCst);
        self.tracker
            .opened_paths
            .lock()
            .unwrap()
            .push(input.path.to_path_buf());
        emit_jsonl(input, None, emit)
    }

    async fn inline_records(
        &self,
        id: &str,
        input: FileInput<'_>,
        _: &mut crate::TextScratch,
        emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        self.tracker.inline_calls.fetch_add(1, Ordering::SeqCst);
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
        emit(&value)
    }

    async fn scan(
        &self,
        query: ScanQuery<'_>,
        bytes: &[u8],
        scratch: &mut crate::TextScratch,
    ) -> Result<ScanResult, Error> {
        let value: Value =
            serde_json::from_slice(bytes).map_err(|e| Error::Reader(e.to_string()))?;
        query.evaluate(&value, scratch)
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(2)
        .build()
        .unwrap()
}

fn opts(max_workers: usize, segment_records: Option<u32>) -> BuildOptions {
    BuildOptions {
        max_workers: NonZeroUsize::new(max_workers),
        segment_records,
        ..BuildOptions::default()
    }
}

fn field(name: &str) -> crate::Path {
    crate::Path(vec![PathStep::Key(name.into())])
}

fn delta_settings() -> Settings {
    Settings {
        fields: vec![field("group"), field("score")],
        auto_fts: true,
        ..Default::default()
    }
}

fn make_doc(id: &str, group: &str, score: i64, tag: &str, rank: i64, body: &str) -> String {
    serde_json::json!({
        "id": id,
        "group": group,
        "score": score,
        "tag": tag,
        "rank": rank,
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
            format!("needle payload {i}")
        } else {
            format!("haystack payload {i}")
        };
        let json = make_doc(&id, group, i as i64, "base", (1000 - i) as i64, &body);
        let path = dir.write(&format!("f{i:03}.json"), json.as_bytes());
        out.push((path, json));
    }
    out
}

fn write_jsonl_records(
    dir: &TestDir,
    name: &str,
    prefix: &str,
    count: usize,
) -> (PathBuf, Vec<(String, Range<u64>, String)>) {
    let mut content = String::new();
    let mut records = Vec::with_capacity(count);
    for i in 0..count {
        if i > 0 {
            content.push('\n');
        }
        let start = content.len() as u64;
        let id = format!("{prefix}-{i:03}");
        let group = if i % 2 == 0 { "alpha" } else { "beta" };
        let body = if i % 2 == 0 {
            "needle item"
        } else {
            "plain item"
        };
        let line = make_doc(&id, group, i as i64, prefix, i as i64, body);
        content.push_str(&line);
        records.push((id, start..content.len() as u64, line));
    }
    (dir.write(name, content.as_bytes()), records)
}

fn file_entry<L: FileLoader>(col: &FileCollection<L>, path: &Path) -> Option<FileEntry> {
    col.files().find(|entry| entry.path.as_ref() == path)
}

async fn collect_query<L: FileLoader>(
    col: &FileCollection<L>,
    query: Query<'static>,
    delivery: FileDelivery,
) -> (Vec<(String, Option<Vec<u8>>)>, FileQuerySummary) {
    let mut hits = Vec::new();
    let summary = col
        .query(query)
        .delivery(delivery)
        .for_each(|result| {
            hits.push((result.hit.id.to_owned(), result.payload.map(|b| b.to_vec())));
        })
        .await
        .unwrap();
    assert_eq!(summary.emitted, hits.len() as u64);
    assert_eq!(summary.revision, col.revision());
    (hits, summary)
}

fn group_and_fts_query(group: &str, needle: &str) -> Query<'static> {
    let group_term = crate::parse_filter(&format!(r#"group = "{group}""#)).unwrap();
    Query {
        terms: vec![
            group_term,
            Term::Fts {
                index: None,
                needle: needle.to_owned(),
                case: CaseSensitivity::Sensitive,
            },
        ],
        ..Query::default()
    }
}

fn fts_and_group_sorted_query(needle: &str, group: &str) -> Query<'static> {
    let mut query = group_and_fts_query(group, needle);
    query.sort = vec![Sort {
        collation: None,
        path: field("rank").into(),
        direction: SortDirection::Ascending,
    }];
    query
}

async fn assert_after_add_update_remove(
    col: &FileCollection<CountingJsonLoader>,
    added: &(PathBuf, String),
    updated: &(PathBuf, String),
    old_len: u64,
    removed: &(PathBuf, String),
    doc0_json: &str,
) {
    let (hits, summary) = collect_query(
        col,
        fts_and_group_sorted_query("needle", "alpha"),
        FileDelivery::Bytes,
    )
    .await;
    assert_eq!(summary.total, 3);
    assert_eq!(
        hits,
        vec![
            ("doc-010".into(), Some(added.1.as_bytes().to_vec())),
            ("doc-002".into(), Some(updated.1.as_bytes().to_vec())),
            ("doc-000".into(), Some(doc0_json.as_bytes().to_vec())),
        ]
    );
    assert_eq!(col.catalog().len(), 10);
    assert_eq!(col.catalog().metadata("doc-010").len(), 1);
    assert_eq!(col.catalog().metadata("doc-002").len(), 1);
    assert!(col.catalog().metadata("doc-006").is_empty());
    assert_eq!(
        col.catalog()
            .record_ids(&added.0, 0..added.1.len() as u64)
            .first()
            .copied(),
        Some("doc-010")
    );
    assert_eq!(
        col.catalog()
            .record_ids(&updated.0, 0..old_len)
            .first()
            .copied(),
        None
    );
    assert_eq!(
        col.catalog()
            .record_ids(&updated.0, 0..updated.1.len() as u64)
            .first()
            .copied(),
        Some("doc-002")
    );
    assert_eq!(
        col.catalog()
            .record_ids(&removed.0, 0..removed.1.len() as u64)
            .first()
            .copied(),
        None
    );
    let active_paths: HashSet<_> = col.files().map(|f| f.path.to_path_buf()).collect();
    assert_eq!(active_paths.len(), 10);
    assert!(active_paths.contains(&added.0));
    assert!(!active_paths.contains(&removed.0));
}

#[test]
fn add_update_remove_file_end_to_end() {
    let dir = TestDir::new();
    let mut docs = write_numbered_docs(&dir, 10);
    runtime().block_on(async {
        let (loader, _) = CountingJsonLoader::new(&dir, true);
        let mut col = FileCollection::build(loader, delta_settings(), opts(1, Some(64)))
            .await
            .unwrap();
        // Initial alpha + "needle": doc-000 (rank 1000) and doc-006 (rank 994).
        let (hits, summary) = collect_query(
            &col,
            fts_and_group_sorted_query("needle", "alpha"),
            FileDelivery::Bytes,
        )
        .await;
        assert_eq!(summary.total, 2);
        assert_eq!(
            hits,
            vec![
                ("doc-006".into(), Some(docs[6].1.as_bytes().to_vec())),
                ("doc-000".into(), Some(docs[0].1.as_bytes().to_vec())),
            ]
        );
        // 1. add_file: new file with lowest rank.
        let added_json = make_doc("doc-010", "alpha", 10, "new", 5, "needle added");
        let added_path = dir.write("f010.json", added_json.as_bytes());
        let s_add = col.add_file(&added_path).await.unwrap();
        assert_eq!(
            (s_add.files_added, s_add.records_added, s_add.files_failed),
            (1, 1, 0)
        );
        // 2. update_file: modify doc-002 on disk and re-index.
        let old_len = docs[2].1.len() as u64;
        let updated_json = make_doc("doc-002", "alpha", 200, "upd", 10, "needle updated payload");
        fs::write(&docs[2].0, updated_json.as_bytes()).unwrap();
        docs[2].1 = updated_json.clone();
        let s_upd = col.update_file(&docs[2].0).await.unwrap();
        assert_eq!(
            (
                s_upd.files_updated,
                s_upd.records_added,
                s_upd.records_deleted
            ),
            (1, 1, 1)
        );
        // 3. remove_file: delete doc-006 from disk and catalog.
        fs::remove_file(&docs[6].0).unwrap();
        assert_eq!(col.remove_file(&docs[6].0), Some(1));
        assert_after_add_update_remove(
            &col,
            &(added_path, added_json),
            &docs[2],
            old_len,
            &docs[6],
            &docs[0].1,
        )
        .await;
    });
}

async fn assert_reborn_path_visible(
    col: &FileCollection<CountingJsonLoader>,
    a_path: &Path,
    keep_path: &Path,
    v4: &str,
) {
    assert_eq!(col.catalog().len(), 2);
    assert!(col.catalog().metadata("a-v3").is_empty());
    assert_eq!(col.catalog().metadata("a-reborn").len(), 1);
    assert_eq!(
        col.catalog()
            .record_ids(a_path, 0..v4.len() as u64)
            .first()
            .copied(),
        Some("a-reborn")
    );
    let (old_hits, _) = collect_query(
        col,
        Query::parse(r#""version_step_3""#).unwrap(),
        FileDelivery::Locator,
    )
    .await;
    assert!(old_hits.is_empty());
    let (new_hits, _) = collect_query(
        col,
        group_and_fts_query("gamma", "reborn_unique_token"),
        FileDelivery::Bytes,
    )
    .await;
    assert_eq!(
        new_hits,
        vec![("a-reborn".into(), Some(v4.as_bytes().to_vec()))]
    );
    let files: Vec<_> = col.files().map(|e| e.path.to_path_buf()).collect();
    assert_eq!(files.len(), 2);
    let file_set: HashSet<_> = files.into_iter().collect();
    assert_eq!(
        file_set,
        HashSet::from([a_path.to_path_buf(), keep_path.to_path_buf()])
    );
}

#[test]
fn repeated_updates_and_remove_readd_same_path() {
    let dir = TestDir::new();
    let v0 = make_doc("a-v0", "alpha", 1, "t0", 50, "version_zero");
    let a_path = dir.write("a.json", v0.as_bytes());
    let keep = make_doc("keep", "beta", 2, "keep", 10, "keeper");
    let keep_path = dir.write("keep.json", keep.as_bytes());
    runtime().block_on(async {
        let (loader, _) = CountingJsonLoader::new(&dir, true);
        let mut col = FileCollection::build(loader, delta_settings(), opts(1, Some(64)))
            .await
            .unwrap();
        for step in 1..=3 {
            let body = format!("version_step_{step}");
            let id = format!("a-v{step}");
            let doc = make_doc(&id, "alpha", step * 10, "upd", step, &body);
            fs::write(&a_path, doc.as_bytes()).unwrap();
            let summary = col.update_file(&a_path).await.unwrap();
            assert_eq!(
                (
                    summary.files_updated,
                    summary.records_deleted,
                    summary.records_added
                ),
                (1, 1, 1)
            );
        }
        assert_eq!(col.catalog().len(), 2);
        for old_id in ["a-v0", "a-v1", "a-v2"] {
            assert!(col.catalog().metadata(old_id).is_empty());
        }
        assert_eq!(col.catalog().metadata("a-v3").len(), 1);
        assert_eq!(col.remove_file(&a_path), Some(1));
        fs::remove_file(&a_path).unwrap();
        assert_eq!(col.catalog().len(), 1);
        assert!(file_entry(&col, &a_path).is_none());
        let v4 = make_doc("a-reborn", "gamma", 99, "fresh", 1, "reborn_unique_token");
        fs::write(&a_path, v4.as_bytes()).unwrap();
        let summary = col.add_file(&a_path).await.unwrap();
        assert_eq!(
            (
                summary.files_added,
                summary.files_updated,
                summary.records_added
            ),
            (1, 0, 1)
        );
        assert_reborn_path_visible(&col, &a_path, &keep_path, &v4).await;
    });
}

#[test]
fn apply_changes_normalizes_duplicates_overlaps_and_noops() {
    let dir = TestDir::new();
    let a = dir.write("a.json", make_doc("a0", "g", 1, "t", 1, "a_old").as_bytes());
    let b = dir.write("b.json", make_doc("b0", "g", 2, "t", 2, "b_old").as_bytes());
    let c = dir.write("c.json", make_doc("c0", "g", 3, "t", 3, "c_old").as_bytes());
    let unknown = dir.path("missing.json");
    runtime().block_on(async {
        let (loader, _) = CountingJsonLoader::new(&dir, true);
        let mut col = FileCollection::build(loader, delta_settings(), opts(1, Some(64)))
            .await
            .unwrap();
        let rev0 = col.revision();
        // Empty mutation and removing unknown path are both no-ops leaving revision unchanged.
        let noop = col.apply_changes(FileMutation::default()).await.unwrap();
        assert_eq!(
            (noop.files_added, noop.files_updated, noop.files_removed),
            (0, 0, 0)
        );
        assert_eq!(col.revision(), rev0);
        let noop_rm = col
            .apply_changes(FileMutation {
                removed: vec![unknown.clone()],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(noop_rm.files_removed, 0);
        assert_eq!(col.revision(), rev0);
        // Overlapping added/updated/removed paths normalize cleanly: writes beat removals.
        let a_new = make_doc("a1", "g", 10, "t", 1, "a_new_body");
        let b_new = make_doc("b1", "g", 20, "t", 2, "b_new_body");
        let d_new = make_doc("d1", "g", 40, "t", 4, "d_new_body");
        fs::write(&a, a_new.as_bytes()).unwrap();
        fs::write(&b, b_new.as_bytes()).unwrap();
        let d = dir.write("d.json", d_new.as_bytes());
        let summary = col
            .apply_changes(FileMutation {
                added: vec![a.clone(), d.clone(), d.clone()],
                updated: vec![b.clone(), a.clone()],
                removed: vec![b.clone(), c.clone(), c.clone(), unknown],
            })
            .await
            .unwrap();
        assert_eq!(summary.files_added, 1);
        assert_eq!(summary.files_updated, 2);
        assert_eq!(summary.files_removed, 1);
        assert_eq!((summary.records_added, summary.records_deleted), (3, 3));
        assert_eq!(col.revision(), rev0 + 1);
        let (hits, _) = collect_query(&col, Query::default(), FileDelivery::Bytes).await;
        assert_eq!(
            hits,
            vec![
                ("a1".into(), Some(a_new.as_bytes().to_vec())),
                ("b1".into(), Some(b_new.as_bytes().to_vec())),
                ("d1".into(), Some(d_new.as_bytes().to_vec())),
            ]
        );
        assert!(file_entry(&col, &c).is_none());
    });
}

#[test]
fn refresh_zero_opens_on_unchanged_files() {
    let dir = TestDir::new();
    // 49 initial files: 46 untouched + 2 modified + 1 deleted, plus 1 added -> 49 active after refresh.
    let docs = write_numbered_docs(&dir, 49);
    runtime().block_on(async {
        let (loader, tracker) = CountingJsonLoader::new(&dir, true);
        let mut col = FileCollection::build(loader, delta_settings(), opts(2, Some(64)))
            .await
            .unwrap();
        assert_eq!(tracker.disk_opens(), 49);
        tracker.reset();
        // Modify 2 files with longer payloads so (len, modified) strictly changes.
        let upd_a = make_doc("doc-005", "updated", 500, "u", 1, "refreshed_alpha_payload");
        let upd_b = make_doc("doc-033", "updated", 330, "u", 2, "refreshed_beta_payload");
        fs::write(&docs[5].0, upd_a.as_bytes()).unwrap();
        fs::write(&docs[33].0, upd_b.as_bytes()).unwrap();
        let added_json = make_doc("doc-049", "added", 490, "a", 3, "refreshed_added_payload");
        let added_path = dir.write("f049.json", added_json.as_bytes());
        fs::remove_file(&docs[12].0).unwrap();
        let s1 = col.refresh().await.unwrap();
        assert_eq!(s1.files_unchanged, 46);
        assert_eq!(
            (s1.files_updated, s1.files_added, s1.files_removed),
            (2, 1, 1)
        );
        assert_eq!(s1.files_failed, 0);
        assert_eq!(tracker.disk_opens(), 3);
        let opened: HashSet<_> = tracker.opened_paths().into_iter().collect();
        let expected_opened: HashSet<_> =
            [docs[5].0.clone(), docs[33].0.clone(), added_path.clone()].into();
        assert_eq!(opened, expected_opened);
        assert_eq!(col.catalog().len(), 49);
        assert!(col.catalog().metadata("doc-012").is_empty());
        let (hits, _) = collect_query(
            &col,
            Query::parse(r#"group = "updated""#).unwrap(),
            FileDelivery::Bytes,
        )
        .await;
        assert_eq!(
            hits,
            vec![
                ("doc-005".into(), Some(upd_a.as_bytes().to_vec())),
                ("doc-033".into(), Some(upd_b.as_bytes().to_vec())),
            ]
        );
        // Second refresh with zero changes must open 0 files and keep revision unchanged.
        tracker.reset();
        let rev_before = col.revision();
        let s2 = col.refresh().await.unwrap();
        assert_eq!(s2.files_unchanged, 49);
        assert_eq!(
            (s2.files_added, s2.files_updated, s2.files_removed),
            (0, 0, 0)
        );
        assert_eq!(tracker.disk_opens(), 0);
        assert_eq!(col.revision(), rev_before);
    });
}

async fn assert_quarantined_file(col: &FileCollection<CountingJsonLoader>, b: &Path) {
    assert_eq!(col.catalog().len(), 3);
    assert!(col.catalog().metadata("b").is_empty());
    assert_eq!(col.failed_files().len(), 1);
    assert_eq!(col.failed_files()[0].path.as_ref(), b);
    assert!(matches!(
        file_entry(col, b).unwrap().status,
        FileStatus::Failed(_)
    ));
    let found = col
        .search_failed("not valid", CaseSensitivity::Insensitive)
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].path.as_ref(), b);
    let (stale, _) = collect_query(
        col,
        Query::parse(r#""quasar_initial""#).unwrap(),
        FileDelivery::Locator,
    )
    .await;
    assert!(stale.is_empty());
}

async fn assert_recovered_file(
    col: &FileCollection<CountingJsonLoader>,
    a: &Path,
    b: &Path,
    c: &Path,
    fixed: &str,
) {
    assert!(col.failed_files().is_empty());
    assert!(
        col.search_failed("not valid", CaseSensitivity::Insensitive)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        file_entry(col, b).unwrap().status,
        FileStatus::Indexed(1)
    ));
    assert_eq!(col.catalog().len(), 3);
    let (hits, _) = collect_query(
        col,
        group_and_fts_query("restored", "quasar_recovered"),
        FileDelivery::Bytes,
    )
    .await;
    assert_eq!(hits, vec![("b".into(), Some(fixed.as_bytes().to_vec()))]);
    assert!(file_entry(col, a).is_some() && file_entry(col, c).is_some());
}

#[test]
fn refresh_quarantines_corrupt_file_and_recovers_when_fixed() {
    let dir = TestDir::new();
    let a = dir.write(
        "a.json",
        make_doc("a", "g", 1, "t", 1, "alpha_ok").as_bytes(),
    );
    let b = dir.write(
        "b.json",
        make_doc("b", "g", 2, "t", 2, "quasar_initial").as_bytes(),
    );
    let c = dir.write(
        "c.json",
        make_doc("c", "g", 3, "t", 3, "charlie_ok").as_bytes(),
    );
    runtime().block_on(async {
        let (loader, _) = CountingJsonLoader::new(&dir, true);
        let mut col = FileCollection::build(loader, delta_settings(), opts(1, Some(64)))
            .await
            .unwrap();
        assert!(col.failed_files().is_empty());
        fs::write(&b, b"{not valid json at all").unwrap();
        let s_bad = col.refresh().await.unwrap();
        assert_eq!(
            (
                s_bad.files_unchanged,
                s_bad.files_updated,
                s_bad.files_failed
            ),
            (2, 1, 1)
        );
        assert_eq!((s_bad.records_deleted, s_bad.records_added), (1, 1));
        assert_quarantined_file(&col, &b).await;
        let fixed = make_doc("b", "restored", 22, "t", 2, "quasar_recovered");
        fs::write(&b, fixed.as_bytes()).unwrap();
        let s_fix = col.refresh().await.unwrap();
        assert_eq!(
            (
                s_fix.files_unchanged,
                s_fix.files_updated,
                s_fix.files_failed
            ),
            (2, 1, 0)
        );
        assert_eq!(s_fix.records_added, 1);
        assert_recovered_file(&col, &a, &b, &c, &fixed).await;
    });
}

async fn assert_full_parity(
    col: &FileCollection<CountingJsonLoader>,
    expected: &[(String, String)],
) {
    let (all_hits, all_summary) = collect_query(col, Query::default(), FileDelivery::Bytes).await;
    assert_eq!(all_summary.total, expected.len() as u64);
    let expected_pairs: Vec<_> = expected
        .iter()
        .map(|(id, json)| (id.clone(), Some(json.as_bytes().to_vec())))
        .collect();
    assert_eq!(all_hits, expected_pairs);
    let (fts_hits, fts_summary) = collect_query(
        col,
        group_and_fts_query("alpha", "needle"),
        FileDelivery::Bytes,
    )
    .await;
    let expected_fts: Vec<_> = expected
        .iter()
        .filter(|(_, json)| json.contains(r#""group":"alpha""#) && json.contains("needle"))
        .map(|(id, json)| (id.clone(), Some(json.as_bytes().to_vec())))
        .collect();
    assert_eq!(fts_summary.total, expected_fts.len() as u64);
    assert_eq!(fts_hits, expected_fts);
}

#[test]
fn compact_reuses_clean_segments_and_reclaims_tombstones() {
    let dir = TestDir::new();
    let docs = write_numbered_docs(&dir, 192);
    runtime().block_on(async {
        let (loader, tracker) = CountingJsonLoader::new(&dir, true);
        let mut col = FileCollection::build(loader, delta_settings(), opts(1, Some(64)))
            .await
            .unwrap();
        assert_eq!(col.segments.len(), 3);
        // Remove 20 files in segment 2 (indices 128..148); segments 0 and 1 stay 100% clean.
        for (path, _) in &docs[128..148] {
            assert_eq!(col.remove_file(path), Some(1));
        }
        tracker.reset();
        let summary = col.compact(CompactPolicy::default()).await.unwrap();
        assert_eq!(summary.segments_before, 3);
        assert_eq!(summary.segments_reused, 2);
        assert!(summary.segments_rebuilt >= 1);
        assert_eq!(summary.tombstones_reclaimed, 20);
        assert_eq!(col.deleted_records(), 0);
        assert_eq!(col.catalog().len(), 172);
        // Zero files from segments 0 and 1 (indices 0..128) may be reopened.
        let clean_paths: HashSet<_> = docs[..128].iter().map(|(p, _)| p.clone()).collect();
        let reopened = tracker.opened_paths();
        assert_eq!(reopened.len(), 44);
        assert!(reopened.iter().all(|p| !clean_paths.contains(p)));
        let expected: Vec<_> = docs
            .iter()
            .enumerate()
            .filter(|(i, _)| !(128..148).contains(i))
            .map(|(i, (_, json))| (format!("doc-{i:03}"), json.clone()))
            .collect();
        assert_full_parity(&col, &expected).await;
    });
}

#[test]
fn compact_drops_fully_dead_segment_with_zero_opens() {
    let dir = TestDir::new();
    let docs = write_numbered_docs(&dir, 192);
    runtime().block_on(async {
        let (loader, tracker) = CountingJsonLoader::new(&dir, true);
        let mut col = FileCollection::build(loader, delta_settings(), opts(1, Some(64)))
            .await
            .unwrap();
        assert_eq!(col.segments.len(), 3);
        for (path, _) in &docs[64..128] {
            assert_eq!(col.remove_file(path), Some(1));
        }
        tracker.reset();
        let summary = col.compact(CompactPolicy::default()).await.unwrap();
        assert_eq!(summary.segments_before, 3);
        assert_eq!(summary.segments_after, 2);
        assert_eq!(summary.segments_reused, 2);
        assert_eq!(summary.segments_rebuilt, 0);
        assert_eq!(summary.tombstones_reclaimed, 64);
        assert_eq!(tracker.disk_opens(), 0);
        assert_eq!(col.deleted_records(), 0);
        let expected: Vec<_> = docs
            .iter()
            .enumerate()
            .filter(|(i, _)| !(64..128).contains(i))
            .map(|(i, (_, json))| (format!("doc-{i:03}"), json.clone()))
            .collect();
        assert_full_parity(&col, &expected).await;
    });
}

#[test]
fn compact_rebuilds_multi_segment_spanning_file_when_tail_is_dirty() {
    let dir = TestDir::new();
    // b_span.jsonl has 80 records -> spans [seg1 (64), seg2 (16)]; a_clean.jsonl occupies seg0 (64).
    let (span_path, span_rows) = write_jsonl_records(&dir, "b_span.jsonl", "span", 80);
    let (clean_path, clean_rows) = write_jsonl_records(&dir, "a_clean.jsonl", "clean", 64);
    runtime().block_on(async {
        let (loader, tracker) = CountingJsonLoader::new(&dir, true);
        let mut col = FileCollection::build(loader, delta_settings(), opts(1, Some(64)))
            .await
            .unwrap();
        assert_eq!(col.segments.len(), 3);
        assert_eq!(col.segments[0].count(), 64);
        assert_eq!(col.segments[1].count(), 64);
        assert_eq!(col.segments[2].count(), 16);
        // Delete 4 records in seg2 (25% >= 20%); seg0 and seg1 have 0 tombstones.
        for slot in 0..4 {
            assert!(col.delete_handle(RecordHandle { segment: 2, slot }));
        }
        tracker.reset();
        let summary = col.compact(CompactPolicy::default()).await.unwrap();
        assert_eq!(summary.segments_reused, 1);
        assert_eq!(summary.segments_rebuilt, 2);
        assert_eq!(summary.segments_after, 3);
        // Only b_span.jsonl is reopened; clean segment a_clean.jsonl is never reopened.
        assert_eq!(tracker.opened_paths(), vec![span_path.clone()]);
        assert_eq!(col.catalog().len(), 140);
        assert!(matches!(
            file_entry(&col, &span_path).unwrap().status,
            FileStatus::Indexed(76)
        ));
        assert!(matches!(
            file_entry(&col, &clean_path).unwrap().status,
            FileStatus::Indexed(64)
        ));
        let mut expected = Vec::with_capacity(140);
        for (id, _, json) in &clean_rows {
            expected.push((id.clone(), json.clone()));
        }
        for (i, (id, _, json)) in span_rows.iter().enumerate() {
            if !(64..68).contains(&i) {
                expected.push((id.clone(), json.clone()));
            }
        }
        assert_full_parity(&col, &expected).await;
    });
}

#[test]
fn snapshot_isolation_under_file_table_growth() {
    let dir = TestDir::new();
    let _initial = write_numbered_docs(&dir, 5);
    runtime().block_on(async {
        let (loader, _) = CountingJsonLoader::new(&dir, true);
        let mut orig = FileCollection::build(loader, delta_settings(), opts(1, Some(64)))
            .await
            .unwrap();
        assert_eq!(orig.catalog().len(), 5);
        // Clone while FileTable has a partial tail page (len = 5 < 256).
        let mut clone = orig.clone();
        let orig_json = make_doc("only-orig", "orig_g", 100, "x", 1, "orig_unique");
        let clone_json = make_doc("only-clone", "clone_g", 200, "x", 2, "clone_unique");
        let orig_path = dir.write("z_orig.json", orig_json.as_bytes());
        let clone_path = dir.write("z_clone.json", clone_json.as_bytes());
        orig.add_file(&orig_path).await.unwrap();
        clone.add_file(&clone_path).await.unwrap();
        assert_eq!(orig.catalog().len(), 6);
        assert_eq!(clone.catalog().len(), 6);
        assert_eq!(orig.catalog().metadata("only-orig").len(), 1);
        assert!(orig.catalog().metadata("only-clone").is_empty());
        assert_eq!(clone.catalog().metadata("only-clone").len(), 1);
        assert!(clone.catalog().metadata("only-orig").is_empty());
        assert!(
            file_entry(&orig, &orig_path).is_some() && file_entry(&orig, &clone_path).is_none()
        );
        assert!(
            file_entry(&clone, &clone_path).is_some() && file_entry(&clone, &orig_path).is_none()
        );
        let (orig_hits, _) = collect_query(
            &orig,
            Query::parse(r#""orig_unique""#).unwrap(),
            FileDelivery::Bytes,
        )
        .await;
        assert_eq!(
            orig_hits,
            vec![("only-orig".into(), Some(orig_json.as_bytes().to_vec()))]
        );
        let (clone_hits, _) = collect_query(
            &clone,
            Query::parse(r#""clone_unique""#).unwrap(),
            FileDelivery::Bytes,
        )
        .await;
        assert_eq!(
            clone_hits,
            vec![("only-clone".into(), Some(clone_json.as_bytes().to_vec()))]
        );
    });
}

#[test]
fn build_mapped_rejects_incremental_mutations_and_compact() {
    let dir = TestDir::new();
    let docs = write_numbered_docs(&dir, 3);
    let extra = dir.write(
        "extra.json",
        make_doc("e", "g", 9, "t", 9, "extra").as_bytes(),
    );
    runtime().block_on(async {
        let (loader, _) = CountingJsonLoader::new(&dir, true);
        // SAFETY: test files are not modified while the mapped collection is alive.
        let mut col = unsafe {
            FileCollection::build_mapped(loader, delta_settings(), opts(1, Some(64)))
                .await
                .unwrap()
        };
        let payload = make_doc("inline", "g", 1, "t", 1, "mem");
        let val: Value = serde_json::from_str(&payload).unwrap();
        assert!(matches!(
            col.apply_changes(FileMutation {
                added: vec![extra.clone()],
                ..Default::default()
            })
            .await,
            Err(Error::Reader(_))
        ));
        assert!(matches!(col.add_file(&extra).await, Err(Error::Reader(_))));
        assert!(matches!(
            col.update_file(&docs[0].0).await,
            Err(Error::Reader(_))
        ));
        assert!(matches!(
            col.add(payload.as_bytes(), "inline").await,
            Err(Error::Reader(_))
        ));
        assert!(matches!(
            col.add_record("inline", payload.as_bytes(), &[], &val),
            Err(Error::Reader(_))
        ));
        assert!(matches!(col.refresh().await, Err(Error::Reader(_))));
        assert!(matches!(
            col.compact(CompactPolicy::default()).await,
            Err(Error::Reader(_))
        ));
    });
}

#[test]
fn compact_preserves_partial_delete_handle_on_multi_record_file() {
    let dir = TestDir::new();
    let (multi, records) = write_jsonl_records(&dir, "multi.jsonl", "m", 4);
    runtime().block_on(async {
        let (loader, _) = CountingJsonLoader::new(&dir, true);
        let mut col = FileCollection::build(loader, delta_settings(), opts(1, Some(64)))
            .await
            .unwrap();
        // Delete record 1 (1/4 = 25% >= 20% default compaction threshold).
        let h1 = col.catalog().metadata("m-001")[0].handle;
        assert!(col.delete_handle(h1));
        let summary = col.compact(CompactPolicy::default()).await.unwrap();
        assert_eq!((summary.segments_reused, summary.segments_rebuilt), (0, 1));
        assert_eq!(col.catalog().len(), 3);
        assert_eq!(col.deleted_records(), 1);
        assert!(col.catalog().metadata("m-001").is_empty());
        assert_eq!(
            col.catalog()
                .record_ids(&multi, records[1].1.clone())
                .first()
                .copied(),
            None
        );
        assert!(matches!(
            file_entry(&col, &multi).unwrap().status,
            FileStatus::Indexed(3)
        ));
        let expected: Vec<_> = [0, 2, 3]
            .into_iter()
            .map(|i| (records[i].0.clone(), records[i].2.clone()))
            .collect();
        assert_full_parity(&col, &expected).await;
        for i in [0, 2, 3] {
            assert_eq!(
                col.catalog()
                    .record_ids(&multi, records[i].1.clone())
                    .first()
                    .copied(),
                Some(records[i].0.as_str())
            );
        }
    });
}

async fn assert_inline_scans_and_refresh(
    col: &mut FileCollection<CountingJsonLoader>,
    expected_inline: &[(String, Option<Vec<u8>>)],
    disk_paths: &[PathBuf],
) {
    let (scan_hits, scan_sum) = collect_query(
        col,
        Query::parse(r#"tag = "mem_only""#).unwrap(),
        FileDelivery::Bytes,
    )
    .await;
    assert_eq!(scan_hits, expected_inline);
    assert_eq!(scan_sum.delivery_files_opened, 0);
    let (narrow_hits, narrow_sum) = collect_query(
        col,
        Query {
            terms: vec![
                crate::parse_filter(r#"group = "mem""#).unwrap(),
                crate::parse_filter(r#"tag = "mem_only""#).unwrap(),
            ],
            ..Query::default()
        },
        FileDelivery::Bytes,
    )
    .await;
    assert_eq!(narrow_hits, expected_inline);
    assert_eq!(
        (
            narrow_sum.scan_files_opened,
            narrow_sum.delivery_files_opened
        ),
        (0, 0)
    );
    let listed: Vec<_> = col.files().map(|e| e.path.to_path_buf()).collect();
    assert_eq!(listed, disk_paths);
    let refreshed = col.refresh().await.unwrap();
    assert_eq!((refreshed.files_unchanged, refreshed.files_removed), (2, 0));
    assert_eq!(col.catalog().len(), 6);
}

async fn assert_inline_queries_and_refresh(
    col: &mut FileCollection<CountingJsonLoader>,
    inline_docs: &[(&str, String)],
    disk_paths: &[PathBuf],
) {
    let (idx_hits, idx_sum) = collect_query(
        col,
        Query {
            terms: vec![crate::parse_filter(r#"group = "mem""#).unwrap()],
            sort: vec![Sort {
                collation: None,
                path: field("rank").into(),
                direction: SortDirection::Ascending,
            }],
            ..Query::default()
        },
        FileDelivery::Bytes,
    )
    .await;
    assert_eq!(
        (idx_sum.scan_files_opened, idx_sum.delivery_files_opened),
        (0, 0)
    );
    let expected_inline: Vec<_> = inline_docs
        .iter()
        .map(|(id, json)| ((*id).to_owned(), Some(json.as_bytes().to_vec())))
        .collect();
    assert_eq!(idx_hits, expected_inline);
    let (fts_hits, fts_sum) = collect_query(
        col,
        Query::parse(r#""inline_magic""#).unwrap(),
        FileDelivery::Bytes,
    )
    .await;
    assert_eq!(fts_hits, expected_inline);
    assert_eq!(fts_sum.delivery_files_opened, 0);
    assert_inline_scans_and_refresh(col, &expected_inline, disk_paths).await;
}

async fn assert_inline_deletes(
    col: &mut FileCollection<CountingJsonLoader>,
    h0: RecordHandle,
    inline_docs: &[(&str, String)],
) {
    assert!(col.delete_handle(h0));
    assert_eq!(col.delete_by_id("in-rec-0"), 1);
    assert!(col.catalog().resolve(h0).is_none());
    assert!(col.catalog().metadata("in-rec-0").is_empty());
    assert_eq!(col.catalog().len(), 4);
    let (left, sum) = collect_query(
        col,
        Query::parse(r#""inline_magic""#).unwrap(),
        FileDelivery::Bytes,
    )
    .await;
    assert_eq!(sum.delivery_files_opened, 0);
    assert_eq!(
        left,
        vec![
            (
                "in-add-1".into(),
                Some(inline_docs[1].1.as_bytes().to_vec())
            ),
            (
                "in-rec-1".into(),
                Some(inline_docs[3].1.as_bytes().to_vec())
            ),
        ]
    );
}

#[test]
fn inline_add_and_add_record_queries_delivery_refresh_and_deletes() {
    let dir = TestDir::new();
    let d0 = dir.write(
        "d0.json",
        make_doc("d0", "disk", 1, "disk_t", 100, "disk0").as_bytes(),
    );
    let d1 = dir.write(
        "d1.json",
        make_doc("d1", "disk", 2, "disk_t", 200, "disk1").as_bytes(),
    );
    runtime().block_on(async {
        let (loader, _) = CountingJsonLoader::new(&dir, true);
        let mut col = FileCollection::build(loader, delta_settings(), opts(1, Some(64)))
            .await
            .unwrap();
        let inline_docs = [
            (
                "in-add-0",
                make_doc("in-add-0", "mem", 10, "mem_only", 1, "inline_magic zero"),
            ),
            (
                "in-add-1",
                make_doc("in-add-1", "mem", 11, "mem_only", 2, "inline_magic one"),
            ),
            (
                "in-rec-0",
                make_doc("in-rec-0", "mem", 12, "mem_only", 3, "inline_magic two"),
            ),
            (
                "in-rec-1",
                make_doc("in-rec-1", "mem", 13, "mem_only", 4, "inline_magic three"),
            ),
        ];
        let h0 = col
            .add(inline_docs[0].1.as_bytes(), "in-add-0")
            .await
            .unwrap();
        let h1 = col
            .add(inline_docs[1].1.as_bytes(), "in-add-1")
            .await
            .unwrap();
        let v2: Value = serde_json::from_str(&inline_docs[2].1).unwrap();
        let v3: Value = serde_json::from_str(&inline_docs[3].1).unwrap();
        let h2 = col
            .add_record("in-rec-0", inline_docs[2].1.as_bytes(), &[], &v2)
            .unwrap();
        let h3 = col
            .add_record("in-rec-1", inline_docs[3].1.as_bytes(), &[], &v3)
            .unwrap();
        assert_eq!(col.catalog().resolve(h0[0]).unwrap().id, "in-add-0");
        assert_eq!(col.catalog().resolve(h2).unwrap().id, "in-rec-0");
        assert_eq!(col.catalog().metadata("in-add-1")[0].handle, h1[0]);
        assert_eq!(col.catalog().metadata("in-rec-1")[0].handle, h3);
        assert_inline_queries_and_refresh(&mut col, &inline_docs, &[d0, d1]).await;
        assert_inline_deletes(&mut col, h0[0], &inline_docs).await;
    });
}

#[test]
fn inline_compact_packs_small_segments_with_zero_disk_opens() {
    let dir = TestDir::new();
    // 64 disk files fill segment 0 cleanly; 12 inline records add 12 small segments (> 8).
    let _disk = write_numbered_docs(&dir, 64);
    runtime().block_on(async {
        let (loader, tracker) = CountingJsonLoader::new(&dir, true);
        let mut col = FileCollection::build(loader, delta_settings(), opts(1, Some(64)))
            .await
            .unwrap();
        assert_eq!(col.segments.len(), 1);
        let mut inline_docs = Vec::with_capacity(12);
        let mut handles = Vec::with_capacity(12);
        for i in 0..12 {
            let id = format!("mem-{i:02}");
            let json = make_doc(
                &id,
                "inline_pack",
                i as i64,
                "pack",
                i as i64,
                "packed_inline",
            );
            let handle = if i < 8 {
                col.add(json.as_bytes(), id.as_str()).await.unwrap()[0]
            } else {
                let val: Value = serde_json::from_str(&json).unwrap();
                col.add_record(id.as_str(), json.as_bytes(), &[], &val)
                    .unwrap()
            };
            inline_docs.push((id, json));
            handles.push(handle);
        }
        assert_eq!(col.segments.len(), 13);
        // Delete 3 inline records (indices 1, 5 via delete_handle, index 10 via delete_by_id).
        assert!(col.delete_handle(handles[1]));
        assert!(col.delete_handle(handles[5]));
        assert_eq!(col.delete_by_id("mem-10"), 1);
        tracker.reset();
        let summary = col.compact(CompactPolicy::default()).await.unwrap();
        assert_eq!(summary.segments_before, 13);
        assert_eq!(summary.segments_reused, 1);
        assert_eq!(summary.segments_rebuilt, 1);
        assert_eq!(summary.segments_after, 2);
        assert_eq!(summary.tombstones_reclaimed, 3);
        assert_eq!(tracker.disk_opens(), 0);
        assert_eq!(col.catalog().len(), 64 + 9);
        for dead in ["mem-01", "mem-05", "mem-10"] {
            assert!(col.catalog().metadata(dead).is_empty());
        }
        let expected_live: Vec<_> = inline_docs
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !matches!(i, 1 | 5 | 10))
            .map(|(_, (id, json))| (id, Some(json.as_bytes().to_vec())))
            .collect();
        let (hits, q_sum) = collect_query(
            &col,
            group_and_fts_query("inline_pack", "packed_inline"),
            FileDelivery::Bytes,
        )
        .await;
        assert_eq!(q_sum.delivery_files_opened, 0);
        assert_eq!(hits, expected_live);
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

async fn build_save_and_reopen(
    data: &TestDir,
    cache: &TestDir,
) -> (FileCollection<CountingJsonLoader>, Arc<OpenTracker>) {
    let (loader, _) = CountingJsonLoader::new(data, true);
    let mut built = FileCollection::build(loader, delta_settings(), opts(1, Some(64)))
        .await
        .unwrap();
    built.save(&cache.0).unwrap();

    let (loader2, tracker) = CountingJsonLoader::new(data, true);
    let col = FileCollection::open(
        loader2,
        delta_settings(),
        opts(1, Some(64)),
        &cache.0,
        CacheOptions::default(),
    )
    .unwrap();
    assert_eq!(tracker.disk_opens(), 0);
    assert!(col.saved_at().is_some());
    (col, tracker)
}

async fn assert_racy_edit_searchable(col: &FileCollection<CountingJsonLoader>, new_doc: &str) {
    let (new_hits, _) = collect_query(
        col,
        group_and_fts_query("gamma", "after__zzzz"),
        FileDelivery::Bytes,
    )
    .await;
    assert_eq!(
        new_hits,
        vec![("doc-0".into(), Some(new_doc.as_bytes().to_vec()))]
    );
    let (old_hits, _) = collect_query(
        col,
        Query::parse(r#""before_aaaa""#).unwrap(),
        FileDelivery::Locator,
    )
    .await;
    assert!(old_hits.is_empty());
}

#[test]
fn racy_edit_same_len_and_mtime_eq_saved_at_is_detected() {
    let data = TestDir::new();
    let cache = TestDir::new();
    let old_doc = make_doc("doc-0", "alpha", 1, "t", 1, "before_aaaa");
    let new_doc = make_doc("doc-0", "gamma", 1, "t", 1, "after__zzzz");
    assert_eq!(new_doc.len(), old_doc.len());
    let f0 = data.write("f0.json", old_doc.as_bytes());
    let f1 = data.write(
        "f1.json",
        make_doc("doc-1", "alpha", 2, "t", 2, "stable_file").as_bytes(),
    );
    let f2 = data.write(
        "f2.json",
        make_doc("doc-2", "alpha", 3, "t", 3, "another_one").as_bytes(),
    );
    let f3 = data.write(
        "f3.json",
        make_doc("doc-3", "alpha", 4, "t", 4, "racy_same_b").as_bytes(),
    );
    let now = SystemTime::now();
    set_mtime(&f1, now - Duration::from_secs(30));
    set_mtime(&f2, now - Duration::from_secs(30));
    // Placing `f0` and `f3` at `now + 5s` guarantees `mtime >= saved_at` after `save()` on every
    // filesystem regardless of timestamp granularity, with identical `(len, mtime)` before/after.
    let racy_mtime = set_mtime(&f0, now + Duration::from_secs(5));
    set_mtime(&f3, racy_mtime);

    runtime().block_on(async {
        let (mut col, tracker) = build_save_and_reopen(&data, &cache).await;
        assert!(racy_mtime >= col.saved_at().unwrap());

        fs::write(&f0, new_doc.as_bytes()).unwrap();
        assert_eq!(set_mtime(&f0, racy_mtime), racy_mtime);
        assert_eq!(fs::metadata(&f0).unwrap().len(), old_doc.len() as u64);

        tracker.reset();
        let summary = col.refresh().await.unwrap();
        assert_eq!(
            (
                summary.files_unchanged,
                summary.files_metadata_only,
                summary.files_updated,
                summary.files_added,
                summary.files_removed,
            ),
            (3, 0, 1, 0, 0)
        );
        assert_eq!(tracker.opened_paths(), vec![f0.clone()]);
        assert_racy_edit_searchable(&col, &new_doc).await;
    });
}

#[test]
fn touch_without_byte_change_updates_metadata_only() {
    let data = TestDir::new();
    let cache = TestDir::new();
    let docs = write_numbered_docs(&data, 5);
    let past = SystemTime::now() - Duration::from_secs(30);
    for (path, _) in &docs {
        set_mtime(path, past);
    }

    runtime().block_on(async {
        let (mut col, tracker) = build_save_and_reopen(&data, &cache).await;
        let before = col.clone();
        let target = &docs[2].0;
        let old_mtime = file_entry(&before, target)
            .unwrap()
            .version
            .unwrap()
            .modified;
        let new_mtime = set_mtime(target, past + Duration::from_secs(10));
        assert_ne!(new_mtime, old_mtime);

        tracker.reset();
        let s1 = col.refresh().await.unwrap();
        assert_eq!(
            (
                s1.files_metadata_only,
                s1.files_unchanged,
                s1.files_updated,
                s1.files_added,
                s1.files_removed,
            ),
            (1, 4, 0, 0, 0)
        );
        assert_eq!(
            (s1.records_added, s1.records_deleted, s1.segments_added),
            (0, 0, 0)
        );
        assert_eq!(col.deleted_records(), 0);
        assert_eq!(tracker.disk_opens(), 0);

        // Snapshot isolation: `before` retains the old `FileVersion.modified`.
        assert_eq!(
            file_entry(&before, target)
                .unwrap()
                .version
                .unwrap()
                .modified,
            old_mtime
        );
        assert_eq!(
            file_entry(&col, target).unwrap().version.unwrap().modified,
            new_mtime
        );

        let s2 = col.refresh().await.unwrap();
        assert_eq!((s2.files_unchanged, s2.files_metadata_only), (5, 0));
        assert_eq!(tracker.disk_opens(), 0);
    });
}

#[test]
fn uniform_builds_pack_worker_tails_and_preserve_query_results() {
    runtime().block_on(async {
        for (workers, n) in [(1, 23), (4, 64), (8, 65), (32, 209)] {
            let dir = TestDir::new();
            let docs = write_numbered_docs(&dir, n);
            let expected: Vec<_> = docs
                .iter()
                .enumerate()
                .map(|(i, (_, json))| (format!("doc-{i:03}"), json.clone()))
                .collect();
            let options = opts(workers, Some(64));
            let (loader, tracker) = CountingJsonLoader::new(&dir, true);
            let col = FileCollection::build(loader, delta_settings(), options)
                .await
                .unwrap();
            assert_eq!(tracker.disk_opens(), n);
            let sizes: Vec<_> = col.segments.iter().map(|s| s.count()).collect();
            assert_eq!(
                sizes,
                (0..n)
                    .step_by(64)
                    .map(|start| 64.min(n - start) as u32)
                    .collect::<Vec<_>>()
            );
            assert_full_parity(&col, &expected).await;
            let sorted = Query::parse("score >= 3 SORT BY score DESC").unwrap();
            let (hits, _) = collect_query(&col, sorted, FileDelivery::Locator).await;
            assert_eq!(
                hits.into_iter().map(|(id, _)| id).collect::<Vec<_>>(),
                (3..n)
                    .rev()
                    .map(|i| format!("doc-{i:03}"))
                    .collect::<Vec<_>>()
            );
        }
    });
}

#[test]
fn mixed_file_sizes_share_segments_through_refresh_compact_and_reopen() {
    let dir = TestDir::new();
    let cache = TestDir::new();
    let options = opts(8, Some(64));
    let (a, rows_a) = write_jsonl_records(&dir, "a.jsonl", "first", 15);
    let (b, rows_b) = write_jsonl_records(&dir, "b.jsonl", "span", 131);
    dir.write("empty.jsonl", b"");
    dir.write("bad.jsonl", b"{");
    runtime().block_on(async {
        let (loader, tracker) = CountingJsonLoader::new(&dir, true);
        let mut col = FileCollection::build(loader, delta_settings(), options)
            .await
            .unwrap();
        assert_eq!(tracker.disk_opens(), 4);
        assert_eq!(
            col.segments.iter().map(|s| s.count()).collect::<Vec<_>>(),
            [64, 64, 19]
        );
        assert_eq!(col.failed_files().len(), 1);
        for (path, rows) in [(&a, &rows_a), (&b, &rows_b)] {
            for (id, range, _) in rows {
                let hit = &col.catalog().metadata(id)[0];
                assert_eq!(
                    col.catalog().resolve(hit.handle).unwrap().path.as_ref(),
                    path
                );
                assert_eq!(
                    col.catalog()
                        .record_ids(path, range.clone())
                        .first()
                        .copied(),
                    Some(id.as_str())
                );
            }
        }
        let (_c, _) = write_jsonl_records(&dir, "c.jsonl", "delta", 139);
        col.refresh().await.unwrap();
        assert_eq!(
            col.segments[3..]
                .iter()
                .map(|s| s.count())
                .collect::<Vec<_>>(),
            [64, 64, 11]
        );
        col.compact(CompactPolicy {
            min_deleted_ratio: 0.0,
            max_small_segments: 0,
        })
        .await
        .unwrap();
        col.save(&cache.0).unwrap();
        let (loader, _) = CountingJsonLoader::new(&dir, true);
        let opened = FileCollection::open(
            loader,
            delta_settings(),
            options,
            &cache.0,
            Default::default(),
        )
        .unwrap();
        assert_eq!(
            opened
                .segments
                .iter()
                .map(|s| s.count())
                .collect::<Vec<_>>(),
            [64, 64, 64, 64, 30]
        );
        assert_eq!(opened.catalog().len(), 286);
        assert_eq!(opened.catalog().metadata("delta-138")[0].ordinal, 285);
    });
}

#[test]
fn compaction_repacks_disk_and_inline_tails_with_duplicate_field_memberships() {
    let dir = TestDir::new();
    let cache = TestDir::new();
    let settings = Settings {
        fields: vec!["tags[*]".parse().unwrap()],
        auto_fts: true,
        ..Default::default()
    };
    let options = BuildOptions {
        segment_bytes: Some(70),
        ..opts(4, Some(64))
    };
    let json = |id: usize| format!(r#"{{"id":"id-{id}","tags":["x","x","x"]}}"#);
    for id in 0..11 {
        dir.write(&format!("{id:02}.json"), json(id).as_bytes());
    }
    runtime().block_on(async {
        let (loader, _) = CountingJsonLoader::new(&dir, true);
        let mut col = FileCollection::build(loader, settings.clone(), options)
            .await
            .unwrap();
        // Every input record has three flat entries of 14 bytes and fills the budget in pairs.
        assert_eq!(
            col.segments.iter().map(|s| s.count()).collect::<Vec<_>>(),
            [2, 2, 2, 2, 2, 1]
        );
        col.add(json(11).as_bytes(), "inline").await.unwrap();
        col.compact(CompactPolicy {
            min_deleted_ratio: 0.0,
            max_small_segments: 0,
        })
        .await
        .unwrap();
        col.save(&cache.0).unwrap();
        let (loader, _) = CountingJsonLoader::new(&dir, true);
        let col =
            FileCollection::open(loader, settings, options, &cache.0, Default::default()).unwrap();
        let q = Query::parse("tags[*] ?= 'x'").unwrap();
        let (hits, _) = collect_query(&col, q, FileDelivery::Locator).await;
        assert_eq!(hits.len(), 12);
        // Repacking sealed dictionaries stages one canonical key per slot (14 bytes).
        assert_eq!(
            col.segments.iter().map(|s| s.count()).collect::<Vec<_>>(),
            [5, 5, 2]
        );
    });
}

#[test]
fn coalesced_field_flags_keep_array_traversal_and_container_sort_semantics() {
    let dir = TestDir::new();
    let settings = Settings {
        fields: vec![field("tag"), "nested.name".parse().unwrap()],
        auto_fts: false,
        ..Default::default()
    };
    for i in 0..31 {
        let doc = if i == 7 {
            serde_json::json!({"id":"special", "tag":["match"], "nested":[{"name":"match"}]})
        } else {
            serde_json::json!({"id":format!("row{i}"),"tag":"other","nested":{"name":"other"}})
        };
        dir.write(&format!("{i}.json"), doc.to_string().as_bytes());
    }
    runtime().block_on(async {
        let (loader, _) = CountingJsonLoader::new(&dir, true);
        let collection = FileCollection::build(loader, settings, opts(8, Some(64)))
            .await
            .unwrap();
        assert_eq!(collection.segments.len(), 1);
        assert_eq!(
            collection
                .explain(&Query::parse("SORT BY tag").unwrap())
                .unwrap()
                .sort,
            crate::diagnostics::SortRoute::Computed
        );
        for source in ["tag = 'match'", "nested.name = 'match'"] {
            let query = Query::parse(source).unwrap();
            let (hits, _) = collect_query(&collection, query, FileDelivery::Locator).await;
            assert_eq!(hits, [("special".to_string(), None)]);
        }
    });
}

#[test]
fn compact_preserves_clean_byte_budgeted_segments_before_dirty_suffix() {
    let dir = TestDir::new();
    for id in 0..14 {
        let json = format!(r#"{{"id":"id-{id}","tags":["x","x","x"]}}"#);
        dir.write(&format!("{id:02}.json"), json.as_bytes());
    }
    runtime().block_on(async {
        let (loader, _) = CountingJsonLoader::new(&dir, true);
        let mut col = FileCollection::build(
            loader,
            Settings {
                fields: vec!["tags[*]".parse().unwrap()],
                auto_fts: false,
                ..Default::default()
            },
            BuildOptions {
                segment_bytes: Some(70),
                ..opts(1, Some(64))
            },
        )
        .await
        .unwrap();
        assert_eq!(
            col.segments.iter().map(|s| s.count()).collect::<Vec<_>>(),
            [2; 7]
        );
        let ids = col
            .catalog
            .sources
            .chunks
            .iter()
            .map(|s| s.disk_id)
            .collect::<Vec<_>>();
        assert!(col.delete_handle(RecordHandle {
            segment: 6,
            slot: 1
        }));
        let summary = col
            .compact(CompactPolicy {
                min_deleted_ratio: 0.1,
                max_small_segments: usize::MAX,
            })
            .await
            .unwrap();
        assert!(summary.segments_reused >= 5);
        assert!(
            col.catalog
                .sources
                .chunks
                .iter()
                .take(5)
                .map(|s| s.disk_id)
                .eq(ids[..5].iter().copied())
        );
    });
}
