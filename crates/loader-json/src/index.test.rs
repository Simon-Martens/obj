//! End-to-end tests for multi-collection persistent `JsonIndex` (`FileIndex<JsonLoader>`).
use super::*;
use obj_core::{
    CacheOptions, CompactPolicy, FileDelivery, FileQuerySummary, PathStep, Query, Sort,
    SortDirection,
};
use serde_json::{Value, json};
use std::{
    fs,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, SystemTime},
};

/// Temporary workspace directory automatically deleted on drop.
struct Workspace(PathBuf);

impl Workspace {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "obj-json-index-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        assert!(dir.is_dir());
        assert!(!dir.as_os_str().is_empty());
        Self(dir)
    }

    fn path(&self, rel: &str) -> PathBuf {
        assert!(!rel.is_empty());
        let path = self.0.join(rel);
        assert!(path.starts_with(&self.0));
        path
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        assert!(path.is_file());
        assert_eq!(fs::metadata(&path).unwrap().len(), text.len() as u64);
        path
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Owned snapshot of one delivered JSON search hit for exact parity checks.
#[derive(Clone, Debug, Eq, PartialEq)]
struct HitSnapshot {
    id: String,
    path: PathBuf,
    payload: Vec<u8>,
}

fn runtime() -> tokio::runtime::Runtime {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(2)
        .build()
        .unwrap();
    assert!(rt.metrics().num_workers() >= 1);
    assert_eq!(rt.metrics().num_workers(), 2);
    rt
}

fn field(name: &str) -> obj_core::Path {
    assert!(!name.is_empty());
    let path = obj_core::Path(vec![PathStep::Key(name.into())]);
    assert_eq!(path.0.len(), 1);
    path
}

fn set_mtime(path: &Path, time: SystemTime) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
    assert!(path.is_file());
    assert!(fs::metadata(path).unwrap().modified().unwrap() >= SystemTime::UNIX_EPOCH);
}

async fn run_bytes(
    col: &FileCollection<JsonLoader>,
    query: Query<'static>,
) -> (Vec<HitSnapshot>, FileQuerySummary) {
    let mut hits = Vec::new();
    let summary = col
        .query(query)
        .delivery(FileDelivery::Bytes)
        .for_each(|res| {
            hits.push(HitSnapshot {
                id: res.hit.id.to_owned(),
                path: res.hit.path.to_path_buf(),
                payload: res.payload.unwrap().to_vec(),
            });
        })
        .await
        .unwrap();
    assert_eq!(summary.emitted, hits.len() as u64);
    assert_eq!(summary.revision, col.revision());
    (hits, summary)
}

async fn run_locator_ids(col: &FileCollection<JsonLoader>, query: Query<'static>) -> Vec<String> {
    let mut ids = Vec::new();
    let summary = col
        .query(query)
        .delivery(FileDelivery::Locator)
        .for_each(|res| {
            ids.push(res.hit.id.to_owned());
        })
        .await
        .unwrap();
    assert_eq!(summary.emitted, ids.len() as u64);
    assert_eq!(summary.revision, col.revision());
    ids
}

async fn assert_parity(
    expected: &FileCollection<JsonLoader>,
    actual: &FileCollection<JsonLoader>,
    queries: &[Query<'static>],
) {
    assert_eq!(actual.settings(), expected.settings());
    assert_eq!(actual.revision(), expected.revision());
    for query in queries {
        let (exp_hits, exp_sum) = run_bytes(expected, query.clone()).await;
        let (act_hits, act_sum) = run_bytes(actual, query.clone()).await;
        assert_eq!(act_sum.total, exp_sum.total);
        assert_eq!(act_hits, exp_hits);
    }
}

fn seed_three_collections(ws: &Workspace) {
    ws.write(
        "data/agents/a1.json",
        &json!({"name": "Goethe", "born": 1749, "bio": "Weimar poet"}).to_string(),
    );
    ws.write(
        "data/agents/a2.json",
        &json!({"name": "Schiller", "born": 1759, "bio": "Jena dramatist"}).to_string(),
    );
    ws.write(
        "data/entries/e1.json",
        &json!({"year": 1796, "title": "Almanach top"}).to_string(),
    );
    ws.write(
        "data/entries/sub/e2.record",
        &json!({"year": 1798, "title": "Nested record ballad"}).to_string(),
    );
    ws.write("data/entries/sub/ignored.txt", "not indexed");
    ws.write(
        "data/contents/c1.json",
        &json!({"kind": "poem", "pages": 12, "text": "Faust prologue"}).to_string(),
    );
    ws.write(
        "data/contents/c2.json",
        &json!({"kind": "essay", "pages": 4, "text": "Aesthetic letters"}).to_string(),
    );
    assert!(ws.path("data/entries/sub/e2.record").is_file());
    assert!(ws.path("data/contents/c2.json").is_file());
}

async fn build_three_collection_index(ws: &Workspace) -> JsonIndex {
    let mut idx = JsonIndex::new();
    let agents_settings = Settings {
        fields: vec![field("name"), field("born")],
        auto_fts: true,
        ..Default::default()
    };
    let entries_settings = Settings {
        fields: vec![field("year")],
        auto_fts: true,
        ..Default::default()
    };
    let contents_settings = Settings {
        fields: vec![field("kind"), field("pages")],
        auto_fts: false,
        ..Default::default()
    };
    idx.build_collection(
        "agents",
        JsonLoader::new(ws.path("data/agents")).unwrap(),
        agents_settings,
        BuildOptions::default(),
    )
    .await
    .unwrap();
    idx.build_collection(
        "entries",
        JsonLoader::new(ws.path("data/entries"))
            .unwrap()
            .recursive(true)
            .extensions(["json", "record"])
            .unwrap(),
        entries_settings,
        BuildOptions::default(),
    )
    .await
    .unwrap();
    idx.build_collection(
        "contents",
        JsonLoader::new(ws.path("data/contents")).unwrap(),
        contents_settings,
        BuildOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(idx.len(), 3);
    assert_eq!(idx.revision(), 3);
    idx
}

async fn assert_three_collection_parity(orig: &JsonIndex, reopened: &JsonIndex) {
    assert_eq!(reopened.len(), 3);
    assert_eq!(reopened.revision(), orig.revision());
    let sort_born = Query {
        sort: vec![Sort {
            collation: None,
            path: field("born").into(),
            direction: SortDirection::Descending,
        }],
        ..Query::default()
    };
    assert_parity(
        orig.collection("agents").unwrap(),
        reopened.collection("agents").unwrap(),
        &[
            Query::default(),
            Query::parse(r#"born >= 1750"#).unwrap(),
            Query::parse(r#""Weimar""#).unwrap(),
            sort_born,
        ],
    )
    .await;
    assert_parity(
        orig.collection("entries").unwrap(),
        reopened.collection("entries").unwrap(),
        &[
            Query::default(),
            Query::parse("year = 1798").unwrap(),
            Query::parse(r#""ballad""#).unwrap(),
        ],
    )
    .await;
    assert_parity(
        orig.collection("contents").unwrap(),
        reopened.collection("contents").unwrap(),
        &[Query::default(), Query::parse(r#"kind = "poem""#).unwrap()],
    )
    .await;
}

#[test]
fn json_index_way1_and_way2_three_collections_parity() {
    let ws = Workspace::new("three-col");
    seed_three_collections(&ws);
    let index_dir = ws.path("brand_new/my.index");
    assert!(!index_dir.exists());

    runtime().block_on(async {
        let orig = build_three_collection_index(&ws).await;
        orig.clone().save(&index_dir).unwrap();
        assert!(index_dir.join("index.bin").is_file());
        for name in ["agents", "entries", "contents"] {
            assert!(index_dir.join("collections").join(name).is_dir());
        }

        // Way 2: synchronous open with zero Settings or source_dirs supplied.
        let mut reopened =
            JsonIndex::open(&index_dir, BuildOptions::default(), CacheOptions::default()).unwrap();
        assert_three_collection_parity(&orig, &reopened).await;

        // Verify persisted recursive + extensions config works on refresh after open.
        ws.write(
            "data/entries/deep/e3.record",
            &json!({"year": 1800, "title": "Deep record"}).to_string(),
        );
        ws.write("data/entries/deep/skip.txt", "skip me");
        let refreshed = reopened
            .collection_mut("entries")
            .unwrap()
            .refresh()
            .await
            .unwrap();
        assert_eq!(refreshed.files_added, 1);
        let (hits, _) = run_bytes(
            reopened.collection("entries").unwrap(),
            Query::parse("year = 1800").unwrap(),
        )
        .await;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "deep/e3");
    });
}

async fn assert_relocated_paths_and_noop_refresh(
    reopened: &mut JsonIndex,
    moved_ws: &Path,
    expected_a: &[u8],
    expected_b: &[u8],
) {
    let path_a = moved_ws.join("data/a/a1.json");
    let path_b = moved_ws.join("data/b/b1.json");

    let col_a = reopened.collection("a").unwrap();
    let files_a: Vec<PathBuf> = col_a.files().map(|e| e.path.to_path_buf()).collect();
    assert_eq!(files_a, vec![path_a.clone()]);
    let (hits_a, _) = run_bytes(col_a, Query::default()).await;
    assert_eq!(hits_a.len(), 1);
    assert_eq!(hits_a[0].path, path_a);
    assert_eq!(hits_a[0].payload, expected_a);

    let col_b = reopened.collection("b").unwrap();
    let (hits_b, _) = run_bytes(col_b, Query::default()).await;
    assert_eq!(hits_b.len(), 1);
    assert_eq!(hits_b[0].path, path_b);
    assert_eq!(hits_b[0].payload, expected_b);

    for name in ["a", "b"] {
        let noop = reopened
            .collection_mut(name)
            .unwrap()
            .refresh()
            .await
            .unwrap();
        assert_eq!(
            (
                noop.files_unchanged,
                noop.files_added,
                noop.files_updated,
                noop.files_removed,
            ),
            (1, 0, 0, 0)
        );
    }
}

async fn assert_relocated_edit_refresh_and_resave(
    reopened: &mut JsonIndex,
    moved_ws: &Path,
    moved_index: &Path,
) {
    let edited_a = json!({"tag": "edited", "v": 99, "note": "moved_edit_tok"}).to_string();
    let moved_a = moved_ws.join("data/a/a1.json");
    fs::write(&moved_a, edited_a.as_bytes()).unwrap();
    let s = reopened
        .collection_mut("a")
        .unwrap()
        .refresh()
        .await
        .unwrap();
    assert_eq!((s.files_updated, s.files_unchanged), (1, 0));
    reopened.save(moved_index).unwrap();

    let final_idx = JsonIndex::open(
        moved_index,
        BuildOptions::default(),
        CacheOptions::default(),
    )
    .unwrap();
    let (hits, _) = run_bytes(
        final_idx.collection("a").unwrap(),
        Query::parse(r#"tag = "edited""#).unwrap(),
    )
    .await;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, moved_a);
    assert_eq!(hits[0].payload, edited_a.as_bytes());
}

#[test]
fn json_index_full_workspace_relocation_refresh_and_resave() {
    let root = Workspace::new("relocate");
    let orig_ws = root.path("workspace");
    let moved_ws = root.path("moved_workspace");
    let doc_a = json!({"tag": "alpha", "v": 1, "note": "orig_a"}).to_string();
    let doc_b = json!({"tag": "beta", "v": 2, "note": "orig_b"}).to_string();
    let p_a = root.write("workspace/data/a/a1.json", &doc_a);
    let p_b = root.write("workspace/data/b/b1.json", &doc_b);
    let past = SystemTime::now() - Duration::from_secs(30);
    set_mtime(&p_a, past);
    set_mtime(&p_b, past);
    let settings = Settings {
        fields: vec![field("tag"), field("v")],
        auto_fts: true,
        ..Default::default()
    };

    runtime().block_on(async {
        let mut idx = JsonIndex::new();
        idx.build_collection(
            "a",
            JsonLoader::new(orig_ws.join("data/a")).unwrap(),
            settings.clone(),
            BuildOptions::default(),
        )
        .await
        .unwrap();
        idx.build_collection(
            "b",
            JsonLoader::new(orig_ws.join("data/b")).unwrap(),
            settings,
            BuildOptions::default(),
        )
        .await
        .unwrap();
        idx.save(orig_ws.join("my.index")).unwrap();

        fs::rename(&orig_ws, &moved_ws).unwrap();
        assert!(!orig_ws.exists());
        assert!(moved_ws.is_dir());
        let moved_index = moved_ws.join("my.index");
        let mut reopened = JsonIndex::open(
            &moved_index,
            BuildOptions::default(),
            CacheOptions::default(),
        )
        .unwrap();
        assert_relocated_paths_and_noop_refresh(
            &mut reopened,
            &moved_ws,
            doc_a.as_bytes(),
            doc_b.as_bytes(),
        )
        .await;
        assert_relocated_edit_refresh_and_resave(&mut reopened, &moved_ws, &moved_index).await;
    });
}

async fn assert_inline_records_persisted(
    col: &FileCollection<JsonLoader>,
    add_doc: &str,
    rec_doc: &str,
) {
    let (hits, sum) = run_bytes(col, Query::parse(r#"group = "mem""#).unwrap()).await;
    assert_eq!(sum.total, 2);
    assert_eq!(sum.delivery_files_opened, 0);
    assert_eq!(hits[0].payload, add_doc.as_bytes());
    assert_eq!(hits[1].payload, rec_doc.as_bytes());

    let (fts_hits, fts_sum) =
        run_bytes(col, Query::parse(r#""inline_json_idx_tok""#).unwrap()).await;
    assert_eq!(fts_sum.total, 2);
    assert_eq!(fts_sum.delivery_files_opened, 0);
    assert_eq!(fts_hits.len(), 2);
}

#[test]
fn json_index_inline_add_and_add_record_persist_and_survive_refresh() {
    let ws = Workspace::new("inline");
    let disk_path = ws.write(
        "data/d1.json",
        &json!({"group": "disk", "body": "disk_body"}).to_string(),
    );
    let index_dir = ws.path("my.index");
    let settings = Settings {
        fields: vec![field("group")],
        auto_fts: true,
        ..Default::default()
    };

    runtime().block_on(async {
        let mut idx = JsonIndex::new();
        let col = idx
            .build_collection(
                "docs",
                JsonLoader::new(ws.path("data")).unwrap(),
                settings,
                BuildOptions::default(),
            )
            .await
            .unwrap();
        let add_doc = json!({"group": "mem", "body": "inline_json_idx_tok add"}).to_string();
        let rec_doc = json!({"group": "mem", "body": "inline_json_idx_tok rec"}).to_string();
        let rec_val: Value = serde_json::from_str(&rec_doc).unwrap();
        assert_eq!(
            col.add(add_doc.as_bytes(), "in-add").await.unwrap().len(),
            1
        );
        col.add_record("in-rec", rec_doc.as_bytes(), &[], &rec_val)
            .unwrap();
        idx.save(&index_dir).unwrap();

        let mut reopened =
            JsonIndex::open(&index_dir, BuildOptions::default(), CacheOptions::default()).unwrap();
        assert_inline_records_persisted(reopened.collection("docs").unwrap(), &add_doc, &rec_doc)
            .await;

        let upd_disk = json!({"group": "disk_upd", "body": "disk_body_edited"}).to_string();
        fs::write(&disk_path, upd_disk.as_bytes()).unwrap();
        let refreshed = reopened
            .collection_mut("docs")
            .unwrap()
            .refresh()
            .await
            .unwrap();
        assert_eq!((refreshed.files_updated, refreshed.files_removed), (1, 0));
        assert_inline_records_persisted(reopened.collection("docs").unwrap(), &add_doc, &rec_doc)
            .await;
    });
}

async fn assert_explicit_refresh_and_compact(reopened: &mut JsonIndex, edited: &str) {
    let col = reopened.collection("items").unwrap();
    assert_eq!(col.deleted_records(), 64);
    assert!(
        run_locator_ids(col, Query::parse(r#"group = "updated_on_disk""#).unwrap())
            .await
            .is_empty()
    );
    let cached = run_locator_ids(
        col,
        Query {
            terms: vec![
                obj_core::parse_filter(r#"group = "orig""#).unwrap(),
                obj_core::parse_filter("n = 0").unwrap(),
            ],
            ..Query::default()
        },
    )
    .await;
    assert_eq!(cached, vec!["f000"]);

    let r = reopened
        .collection_mut("items")
        .unwrap()
        .refresh()
        .await
        .unwrap();
    assert_eq!(r.files_updated, 1);
    let (new_hits, _) = run_bytes(
        reopened.collection("items").unwrap(),
        Query::parse(r#"group = "updated_on_disk""#).unwrap(),
    )
    .await;
    assert_eq!(new_hits.len(), 1);
    assert_eq!(new_hits[0].payload, edited.as_bytes());
    assert_eq!(reopened.collection("items").unwrap().deleted_records(), 65);

    let c = reopened
        .collection_mut("items")
        .unwrap()
        .compact(CompactPolicy::default())
        .await
        .unwrap();
    assert_eq!(c.tombstones_reclaimed, 64);
    assert_eq!(c.segments_after, c.segments_before - 1);
    assert_eq!(reopened.collection("items").unwrap().deleted_records(), 1);
}

#[test]
fn json_index_open_never_auto_refreshes_or_auto_compacts() {
    let ws = Workspace::new("no-auto");
    let mut paths = Vec::new();
    for i in 0..128 {
        let doc = json!({"group": "orig", "n": i, "body": format!("cached_tok_{i}")}).to_string();
        paths.push(ws.write(&format!("data/f{i:03}.json"), &doc));
    }
    let index_dir = ws.path("my.index");
    let build_opts = BuildOptions {
        max_workers: NonZeroUsize::new(1),
        segment_records: Some(64),
        ..BuildOptions::default()
    };
    let settings = Settings {
        fields: vec![field("group"), field("n")],
        auto_fts: true,
        ..Default::default()
    };

    runtime().block_on(async {
        let mut idx = JsonIndex::new();
        let col = idx
            .build_collection(
                "items",
                JsonLoader::new(ws.path("data")).unwrap(),
                settings,
                build_opts,
            )
            .await
            .unwrap();
        // Tombstone all 64 records in segment 1 and delete them on disk.
        for path in &paths[64..128] {
            assert_eq!(col.remove_file(path), Some(1));
            fs::remove_file(path).unwrap();
        }
        assert_eq!(col.deleted_records(), 64);
        idx.save(&index_dir).unwrap();

        let edited = json!({"group": "updated_on_disk", "n": 0, "body": "fresh_tok_0"}).to_string();
        fs::write(&paths[0], edited.as_bytes()).unwrap();

        let mut reopened =
            JsonIndex::open(&index_dir, build_opts, CacheOptions::default()).unwrap();
        assert_explicit_refresh_and_compact(&mut reopened, &edited).await;
    });
}

#[test]
fn json_index_clone_isolates_snapshot_during_refresh() {
    let ws = Workspace::new("clone-snapshot");
    let p0 = ws.write("data/a.json", r#"{"group":"v1","n":1,"body":"alpha"}"#);
    let _p1 = ws.write("data/b.json", r#"{"group":"v1","n":2,"body":"beta"}"#);
    let settings = Settings {
        fields: vec![field("group"), field("n")],
        auto_fts: true,
        ..Default::default()
    };
    runtime().block_on(async {
        let mut live = JsonIndex::new();
        live.build_collection(
            "docs",
            JsonLoader::new(ws.path("data")).unwrap(),
            settings,
            BuildOptions::default(),
        )
        .await
        .unwrap();

        // Clone an O(1) snapshot, then mutate disk and refresh only the clone.
        let mut refreshed = live.clone();
        assert_eq!(refreshed.revision(), live.revision());
        fs::write(&p0, r#"{"group":"v2","n":1,"body":"gamma_updated"}"#).unwrap();
        let summary = refreshed
            .collection_mut("docs")
            .unwrap()
            .refresh()
            .await
            .unwrap();
        assert_eq!(summary.files_updated, 1);

        // Original published snapshot still sees v1; refreshed clone sees v2.
        let old_v1 = run_locator_ids(
            live.collection("docs").unwrap(),
            Query::parse(r#"group = "v1""#).unwrap(),
        )
        .await;
        let old_v2 = run_locator_ids(
            live.collection("docs").unwrap(),
            Query::parse(r#"group = "v2""#).unwrap(),
        )
        .await;
        let new_v2 = run_locator_ids(
            refreshed.collection("docs").unwrap(),
            Query::parse(r#"group = "v2""#).unwrap(),
        )
        .await;
        assert_eq!(old_v1.len(), 2);
        assert!(old_v2.is_empty());
        assert_eq!(new_v2.len(), 1);
    });
}

#[test]
fn json_loader_parent_dir_path_roundtrips_save_open_refresh_and_mutations() {
    let ws = Workspace::new("dotdot-paths");
    let p0 = ws.write("data/a.json", r#"{"group":"v1","n":1,"body":"alpha"}"#);
    let _p1 = ws.write("data/b.json", r#"{"group":"v1","n":2,"body":"beta"}"#);
    fs::create_dir_all(ws.path("data/nested")).unwrap();
    let dotdot_dir = ws.path("data/nested").join("..");
    let cache_dir = ws.path("cache");
    let index_dir = ws.path("my.index");
    let settings = Settings {
        fields: vec![field("group"), field("n")],
        auto_fts: true,
        ..Default::default()
    };

    let loader = JsonLoader::new(&dotdot_dir).unwrap();
    assert!(
        !obj_core::IndexLoader::source_dir(&loader)
            .to_string_lossy()
            .contains("..")
    );

    runtime().block_on(async {
        let mut built = FileCollection::build(loader, settings.clone(), BuildOptions::default())
            .await
            .unwrap();
        built.save(&cache_dir).unwrap();

        let mut reopened = FileCollection::open(
            JsonLoader::new(&dotdot_dir).unwrap(),
            settings.clone(),
            BuildOptions::default(),
            &cache_dir,
            CacheOptions::default(),
        )
        .unwrap();
        let noop = reopened.refresh().await.unwrap();
        assert_eq!(noop.files_unchanged, 2);
        assert_eq!(noop.files_added, 0);
        assert_eq!(noop.files_updated, 0);
        assert_eq!(noop.files_removed, 0);

        fs::write(&p0, r#"{"group":"v2","n":1,"body":"gamma"}"#).unwrap();
        let dotdot_p0 = dotdot_dir.join("a.json");
        let upd = reopened.update_file(&dotdot_p0).await.unwrap();
        assert_eq!(upd.files_updated, 1);
        assert_eq!(reopened.remove_file(&dotdot_p0), Some(1));

        let mut idx = JsonIndex::new();
        idx.build_collection(
            "docs",
            JsonLoader::new(&dotdot_dir).unwrap(),
            settings,
            BuildOptions::default(),
        )
        .await
        .unwrap();
        idx.save(&index_dir).unwrap();
        let mut reopened_idx =
            JsonIndex::open(&index_dir, BuildOptions::default(), CacheOptions::default()).unwrap();
        let idx_noop = reopened_idx
            .collection_mut("docs")
            .unwrap()
            .refresh()
            .await
            .unwrap();
        assert_eq!(idx_noop.files_unchanged, 2);
        assert_eq!(idx_noop.files_updated, 0);
    });
}

#[test]
fn facets_follow_live_records_and_seen_paths_survive_cache_lifecycle() {
    runtime().block_on(async {
        let ws = Workspace::new("facets");
        seed_three_collections(&ws);
        let mut index = build_three_collection_index(&ws).await;
        assert!(
            index
                .collection("contents")
                .unwrap()
                .known_fields()
                .iter()
                .all(|f| f.indexed)
        );
        index.save(ws.path("cache")).unwrap();
        for use_mmap in [false, true] {
            let mut index = JsonIndex::open(
                ws.path("cache"),
                BuildOptions::default(),
                CacheOptions {
                    use_mmap,
                    ..Default::default()
                },
            )
            .unwrap();
            let entries = index.collection_mut("entries").unwrap();
            let expected = entries.known_fields();
            assert!(
                expected
                    .iter()
                    .any(|f| f.path == field("title") && !f.indexed)
            );
            let mut r = obj_core::FacetRequest::new(field("year"));
            assert_eq!(entries.facets(&r).await.unwrap().distinct_total, 2);
            let indexed = Query::parse("year >= 1798").unwrap();
            r.query = Some(&indexed);
            let p = entries.facets(&r).await.unwrap();
            assert_eq!((p.scanned_candidates, p.distinct_total), (0, 1));
            let residual = Query::parse(r#"title ~ "Almanach""#).unwrap();
            r.query = Some(&residual);
            let p = entries.facets(&r).await.unwrap();
            assert!(p.scanned_candidates > 0);
            assert_eq!(p.distinct_total, 1);
            let name = if use_mmap { "extra2" } else { "extra1" };
            ws.write(
                &format!("data/entries/{name}.json"),
                r#"{"year":1810,"new":[{"nested":true}]}"#,
            );
            entries.refresh().await.unwrap();
            assert!(
                entries
                    .known_fields()
                    .iter()
                    .any(|f| f.path == "new.nested".parse().unwrap())
            );
            assert_eq!(entries.delete_by_id("e1"), 1);
            r.query = None;
            let p = entries.facets(&r).await.unwrap();
            assert_eq!((p.scanned_candidates, p.distinct_total), (0, 2));
            let before = entries.known_fields();
            entries.compact(CompactPolicy::default()).await.unwrap();
            assert_eq!(before, entries.known_fields());
        }
    });
}

#[test]
fn evidence_respects_delivery_page_handles_and_metadata_only_io() {
    let ws = Workspace::new("evidence");
    seed_three_collections(&ws);
    runtime().block_on(async {
        let idx = build_three_collection_index(&ws).await;
        let entries = idx.collection("entries").unwrap();
        let mut query = Query::parse("year >= 1796").unwrap();
        query.offset = 1;
        query.limit = Some(1);
        for delivery in [
            FileDelivery::Locator,
            FileDelivery::Bytes,
            FileDelivery::Record,
            FileDelivery::BytesAndRecord,
        ] {
            let mut rows = Vec::new();
            let summary = entries
                .query(query.clone())
                .delivery(delivery)
                .evidence(Default::default())
                .for_each(|hit| {
                    assert_eq!(
                        hit.record.is_some(),
                        matches!(
                            delivery,
                            FileDelivery::Record | FileDelivery::BytesAndRecord
                        )
                    );
                    assert_eq!(
                        hit.payload.is_some(),
                        matches!(delivery, FileDelivery::Bytes | FileDelivery::BytesAndRecord)
                    );
                    rows.push((hit.hit.handle, hit.evidence.unwrap()));
                })
                .await
                .unwrap();
            assert_eq!(summary.emitted, 1);
            assert_eq!(summary.total, 2);
            assert_eq!(summary.delivery_files_opened, 1);
            let (handle, evidence) = rows.pop().unwrap();
            assert_eq!(
                evidence,
                entries
                    .collect_evidence(&query, handle, &Default::default())
                    .await
                    .unwrap()
            );
            assert_eq!(evidence.matches[0].target.to_string(), "year");
        }
        let query = Query::parse(r#"@file.name ~ "e1""#).unwrap();
        fs::remove_file(ws.path("data/entries/e1.json")).unwrap();
        let mut winner = None;
        let s = entries
            .query(query.clone())
            .delivery(FileDelivery::Locator)
            .evidence(Default::default())
            .for_each(|hit| {
                winner = Some(hit.hit.handle);
                let m = hit.evidence.unwrap().matches.remove(0);
                assert_eq!(m.target.to_string(), "@file.name");
                assert_eq!(m.spans[0], obj_core::MatchSpan { start: 0, end: 2 });
            })
            .await
            .unwrap();
        assert_eq!(
            (s.emitted, s.delivery_files_opened, s.scan_files_opened),
            (1, 0, 0)
        );
        assert!(
            entries
                .collect_evidence(&query, winner.unwrap(), &Default::default())
                .await
                .is_ok()
        );
    });
}

#[test]
fn collated_pages_match_resident_order_and_retain_winning_bytes() {
    use obj_core::diagnostics::SortRoute;
    let ws = Workspace::new("collated");
    let tail = "a".repeat(48);
    let rows = [
        "Zürich", "Ähren", "Öl", "Aachen", "äpfel", "Ähre", "AHRE", "A", "B", "C",
    ]
    .into_iter()
    .enumerate()
    .map(|(i, title)| {
        let row = json!({"title":format!("{title}{tail}"),"year":i%2,"n":i});
        ws.write(&format!("data/vol{i}.json"), &row.to_string());
        row
    })
    .collect::<Vec<_>>();
    ws.write(
        "data/vol10.json",
        &json!({"title":format!("Ähren{tail}z"),"year":0,"n":10}).to_string(),
    );
    let mut rows = rows;
    rows.push(json!({"title":format!("Ähren{tail}z"),"year":0,"n":10}));
    let settings = Settings {
        fields: vec![field("title"), field("year")],
        auto_fts: false,
        ..Default::default()
    };
    let resident = obj_core::Collection::build(rows.as_slice(), settings.clone()).unwrap();
    runtime().block_on(async {
        let mut idx = JsonIndex::new();
        let col = idx
            .build_collection(
                "docs",
                JsonLoader::new(ws.path("data")).unwrap(),
                settings,
                BuildOptions::default(),
            )
            .await
            .unwrap();
        for filter in [
            r#"SORT BY title COLLATE "de-DE""#,
            r#"SORT BY year, title COLLATE "de-DE:primary""#,
        ] {
            let mut query = Query::parse(filter).unwrap();
            query.offset = 2;
            query.limit = Some(5);
            let route = col.explain(&query).unwrap().sort;
            assert_eq!(resident.explain(&query).unwrap().sort, route);
            assert!(matches!(
                (query.sort.len(), route),
                (1, SortRoute::Computed) | (2, SortRoute::IndexedPrefix { .. })
            ));
            let mut expected = Vec::new();
            resident
                .query(&query)
                .for_each(|hit| {
                    expected.push(hit.record["n"].as_u64().unwrap());
                })
                .unwrap();
            for delivery in [FileDelivery::Bytes, FileDelivery::Locator] {
                let mut actual = Vec::new();
                col.query(query.clone())
                    .delivery(delivery)
                    .for_each(|r| {
                        let n = r.hit.path.file_stem().unwrap().to_str().unwrap()[3..]
                            .parse::<u64>()
                            .unwrap();
                        if delivery == FileDelivery::Bytes {
                            let value: Value = serde_json::from_slice(r.payload.unwrap()).unwrap();
                            assert_eq!(value["n"], n);
                        }
                        actual.push(n);
                    })
                    .await
                    .unwrap();
                assert_eq!(actual, expected);
            }
        }
        let query = Query::parse(r#"SORT BY @file.name COLLATE "de-DE:numeric""#).unwrap();
        let mut names = vec![];
        let stats = col
            .query(query)
            .delivery(FileDelivery::Locator)
            .for_each(|r| {
                names.push(r.hit.path.file_name().unwrap().to_owned());
            })
            .await
            .unwrap();
        assert_eq!(stats.scan_files_opened + stats.delivery_files_opened, 0);
        assert_eq!(names.last().unwrap().to_str(), Some("vol10.json"));
    });
}

#[test]
fn equal_collated_metadata_prefix_orders_the_whole_bucket_by_suffix() {
    let ws = Workspace::new("collated-prefix");
    ws.write("data/CAFE.json", r#"{"n":3}"#);
    ws.write("data/Café.json", r#"{"n":1}"#);
    ws.write("data/cafe.json", r#"{"n":2}"#);
    runtime().block_on(async {
        let mut idx = JsonIndex::new();
        let col = idx
            .build_collection(
                "docs",
                JsonLoader::new(ws.path("data")).unwrap(),
                Default::default(),
                BuildOptions::default(),
            )
            .await
            .unwrap();
        let mut q = Query::parse(r#"SORT BY @file.name COLLATE "de:primary", n"#).unwrap();
        q.limit = Some(2);
        let (page, stats) = run_bytes(col, q).await;
        assert_eq!(stats.total, 3);
        assert_eq!(
            page.iter()
                .map(|r| r.payload.as_slice())
                .collect::<Vec<_>>(),
            [br#"{"n":1}"#, br#"{"n":2}"#]
        );
    });
}

#[test]
fn typed_schema_and_facets_survive_reopen_refresh_and_compaction() {
    runtime().block_on(async {
        let ws = Workspace::new("domain-cache");
        let body = r#"{"day":"1900-01-02","ip":"2001:db8::1","seen":"yes"}"#;
        ws.write("docs/a.json", body);
        let settings = Settings {
            fields: vec![field("day"), field("ip")],
            auto_fts: true,
            ..Default::default()
        };
        let schema = std::collections::BTreeMap::from([
            (field("day"), obj_core::FieldType::Date),
            (field("ip"), obj_core::FieldType::Ip),
        ]);
        let loader = JsonLoader::new(ws.path("docs"))
            .unwrap()
            .field_types(schema.clone())
            .unwrap();
        let mut index = JsonIndex::new();
        index
            .build_collection("docs", loader, settings.clone(), Default::default())
            .await
            .unwrap();
        index.save(ws.path("cache")).unwrap();
        for use_mmap in [false, true] {
            let mut index = JsonIndex::open(
                ws.path("cache"),
                Default::default(),
                CacheOptions {
                    use_mmap,
                    ..Default::default()
                },
            )
            .unwrap();
            let col = index.collection_mut("docs").unwrap();
            assert_eq!(col.settings(), &settings);
            assert_eq!(col.loader().configured_field_types(), &schema);
            assert!(col.known_fields().iter().any(|f| f.path == field("seen")));
            let summary = col
                .query(Query::parse(r#"day >= "1900-01-02""#).unwrap())
                .delivery(FileDelivery::Locator)
                .for_each(|_| {})
                .await
                .unwrap();
            assert_eq!(summary.total, 1);
            assert_eq!(summary.candidates_scanned, 0);
            ws.write("docs/b.json", body);
            col.refresh().await.unwrap();
            col.delete_by_id("a");
            col.compact(CompactPolicy::default()).await.unwrap();
            let facets = col
                .facets(&obj_core::FacetRequest::new(field("day")))
                .await
                .unwrap();
            assert_eq!(
                facets.buckets[0].value,
                obj_core::Value::Date(obj_core::DateKey::parse("1900-01-02").unwrap())
            );
            assert_eq!(facets.buckets[0].count, 1);
            let result =
                run_locator_ids(col, Query::parse(r#"ip = "2001:db8::/32""#).unwrap()).await;
            assert_eq!(result, ["b"]);
        }
    });
}

#[test]
fn metadata_temporal_filters_use_only_the_file_catalog() {
    runtime().block_on(async {
        let ws = Workspace::new("domain-metadata");
        ws.write("docs/a.json", "{}");
        let now = obj_core::DatetimeKey::parse("2026-03-15T12:00:00Z")
            .unwrap()
            .0;
        set_mtime(
            &ws.path("docs/a.json"),
            SystemTime::UNIX_EPOCH + std::time::Duration::from_secs((now / 1_000_000_000) as u64),
        );
        let mut index = JsonIndex::new();
        let col = index
            .build_collection(
                "docs",
                JsonLoader::new(ws.path("docs")).unwrap(),
                Settings::default(),
                Default::default(),
            )
            .await
            .unwrap();
        fs::remove_file(ws.path("docs/a.json")).unwrap();
        for filter in [
            "@file.modified >= @todayStart",
            "@file.modified >= @monthStart && @file.modified <= @monthEnd",
            r#"@file.modified >= "2026-01-01 00:00:00""#,
            "@file.modified = 2026-03",
            "@file.modified >= @now - 7d",
        ] {
            let mut query = Query::parse(filter).unwrap();
            query.now_utc_ns = Some(now);
            let stats = col
                .query(query)
                .delivery(FileDelivery::Locator)
                .for_each(|_| {})
                .await
                .unwrap();
            assert_eq!(stats.total, 1, "{filter}");
            assert_eq!(
                stats.candidates_scanned + stats.scan_files_opened + stats.delivery_files_opened,
                0,
                "{filter}"
            );
        }
    });
}

#[test]
fn standalone_cache_rejects_a_changed_loader_schema() {
    runtime().block_on(async {
        let ws = Workspace::new("standalone-domain-schema");
        ws.write("docs/a.json", r#"{"day":"1900-01-02"}"#);
        let settings = Settings {
            fields: vec![field("day")],
            auto_fts: false,
            ..Default::default()
        };
        let loader = || JsonLoader::new(ws.path("docs")).unwrap();
        let typed = || {
            loader()
                .with_field_type(field("day"), obj_core::FieldType::Date)
                .unwrap()
        };
        let mut collection = FileCollection::build(typed(), settings.clone(), Default::default())
            .await
            .unwrap();
        collection.save(ws.path("cache")).unwrap();
        for use_mmap in [false, true] {
            let open = |loader| {
                FileCollection::open(
                    loader,
                    settings.clone(),
                    Default::default(),
                    ws.path("cache"),
                    CacheOptions {
                        use_mmap,
                        ..Default::default()
                    },
                )
            };
            assert!(open(typed()).is_ok());
            for changed in [
                loader(),
                loader()
                    .with_field_type(field("day"), obj_core::FieldType::Time)
                    .unwrap(),
            ] {
                assert_eq!(
                    open(changed).err(),
                    Some(obj_core::OpenError::SchemaChanged)
                );
            }
        }
    });
}

#[test]
fn declared_identifier_postings_and_relation_edges_survive_cache_and_changes() {
    runtime().block_on(async {
        let ws = Workspace::new("relation-cache");
        ws.write("docs/a.json", r#"{"ref":"123","id":"a"}"#);
        ws.write("places/123.json", "{}");
        let loader = JsonLoader::new(ws.path("docs"))
            .unwrap()
            .with_id_field(field("id"))
            .unwrap()
            .with_relation(field("ref"), Some("places"))
            .unwrap();
        let settings = Settings {
            fields: vec![field("id"), field("ref")],
            auto_fts: false,
            ..Default::default()
        };
        let mut index = JsonIndex::new();
        index
            .build_collection("docs", loader, settings, Default::default())
            .await
            .unwrap();
        assert_eq!(index.relations().len(), 1);
        assert!(!index.relations()[0].target_loaded);
        index
            .build_collection(
                "places",
                JsonLoader::new(ws.path("places")).unwrap(),
                Settings::default(),
                Default::default(),
            )
            .await
            .unwrap();
        assert!(index.relations()[0].target_loaded);
        index.save(ws.path("cache")).unwrap();
        for use_mmap in [false, true] {
            let mut index = JsonIndex::open(
                ws.path("cache"),
                Default::default(),
                CacheOptions {
                    use_mmap,
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(index.relations()[0].target_loaded);
            let col = index.collection_mut("docs").unwrap();
            assert_eq!(col.indexes().len(), 2);
            assert_eq!(col.id_fields().collect::<Vec<_>>(), [&field("id")]);
            assert_eq!(
                run_locator_ids(col, Query::parse("id = @record.id").unwrap()).await,
                ["a"]
            );
            let summary = col
                .query(Query::parse(r#"ref = "123""#).unwrap())
                .delivery(FileDelivery::Locator)
                .for_each(|_| {})
                .await
                .unwrap();
            assert_eq!(summary.total, 1);
            assert_eq!(summary.candidates_scanned, 0);
            let facets = col
                .facets(&obj_core::FacetRequest::new(field("ref")))
                .await
                .unwrap();
            assert_eq!(
                facets.buckets[0].value,
                obj_core::Value::Relation {
                    collection: "places".into(),
                    id: "123".into(),
                }
            );
        }
    });
}

#[test]
fn unindexed_relations_survive_seen_paths_persistence_and_incremental_refresh() {
    runtime().block_on(async {
        let ws = Workspace::new("unindexed-relations");
        ws.write("docs/a.json", r#"{"entry":"e1"}"#);
        ws.write("entries/e1.json", "{}");
        let loader = JsonLoader::new(ws.path("docs"))
            .unwrap()
            .with_relation(field("entry"), Some("entries"))
            .unwrap()
            .with_relation(field("author"), Some("agents"))
            .unwrap();
        let settings = Settings {
            fields: vec![],
            auto_fts: true,
            ..Default::default()
        };
        let mut index = JsonIndex::new();
        index
            .build_collection("docs", loader, settings, Default::default())
            .await
            .unwrap();
        // Only the whole-record FTS index exists, yet `entry -> entries` is recorded.
        let docs = index.collection("docs").unwrap();
        assert_eq!(docs.indexes().len(), 1);
        assert_eq!(index.relations().len(), 1);
        assert_eq!(index.relations()[0].target, "entries");
        assert!(!index.relations()[0].target_loaded);

        index
            .build_collection(
                "entries",
                JsonLoader::new(ws.path("entries")).unwrap(),
                Settings::default(),
                Default::default(),
            )
            .await
            .unwrap();
        assert!(index.relations()[0].target_loaded);
        index.save(ws.path("cache")).unwrap();

        for use_mmap in [false, true] {
            let mut opened = JsonIndex::open(
                ws.path("cache"),
                Default::default(),
                CacheOptions {
                    use_mmap,
                    verify_segment_checksums: true,
                },
            )
            .unwrap();
            assert_eq!(opened.relations().len(), 1);
            assert_eq!(opened.relations()[0].path, field("entry"));
            assert!(opened.relations()[0].target_loaded);

            // Adding a file with a new unindexed relation path updates seen_relations too.
            ws.write("docs/b.json", r#"{"entry":"e1","author":"a1"}"#);
            opened
                .collection_mut("docs")
                .unwrap()
                .refresh()
                .await
                .unwrap();
            let paths: Vec<_> = opened
                .collection("docs")
                .unwrap()
                .relations()
                .map(|(p, t)| (p.to_string(), t.to_vec()))
                .collect();
            assert_eq!(
                paths,
                vec![
                    ("author".into(), vec!["agents".into()]),
                    ("entry".into(), vec!["entries".into()]),
                ]
            );
            fs::remove_file(ws.path("docs/b.json")).unwrap();
        }
    });
}

async fn relation_page(
    index: &JsonIndex,
    name: &str,
    query: Query<'static>,
) -> (Vec<String>, FileQuerySummary) {
    let mut ids = Vec::new();
    let summary = index
        .query(name, query)
        .delivery(FileDelivery::Locator)
        .for_each(|r| {
            ids.push(r.hit.id.to_owned());
        })
        .await
        .unwrap();
    (ids, summary)
}

#[test]
fn dotted_relations_filter_indexed_and_unindexed_sources() {
    runtime().block_on(async {
        let ws = Workspace::new("relation-query");
        ws.write(
            "docs/song.json",
            r#"{"entry":"a","year":1805,"text":"Goethe"}"#,
        );
        ws.write("docs/missing.json", r#"{"entry":"missing"}"#);
        ws.write("entries/a.json", r#"{"year":1805,"title":"Faust"}"#);
        for indexed in [true, false] {
            let mut index = JsonIndex::new();
            for (name, fields) in [
                ("entries", vec![field("year"), field("title")]),
                (
                    "docs",
                    if indexed {
                        vec![field("entry")]
                    } else {
                        vec![]
                    },
                ),
            ] {
                let mut loader = JsonLoader::new(ws.path(name)).unwrap();
                if name == "docs" {
                    loader = loader
                        .with_relation(field("entry"), Some("entries"))
                        .unwrap();
                }
                index
                    .build_collection(
                        name,
                        loader,
                        Settings {
                            fields,
                            auto_fts: true,
                            ..Default::default()
                        },
                        Default::default(),
                    )
                    .await
                    .unwrap();
            }
            for filter in ["entry.year = year", "year = entry.year"] {
                let (ids, _) = relation_page(&index, "docs", Query::parse(filter).unwrap()).await;
                assert_eq!(ids, ["song"]);
            }
            let (ids, _) = relation_page(
                &index,
                "docs",
                Query::parse("SORT BY entry.year DESC").unwrap(),
            )
            .await;
            assert_eq!(ids, ["song", "missing"]);
            for (filter, want) in [
                ("entry.year >= 1800", "song"),
                (r#"entry.year >= 1800 && entry.title = "Faust""#, "song"),
                ("entry.title:exists = false", "missing"),
                ("!(entry.year >= 1800)", "missing"),
            ] {
                let (ids, summary) =
                    relation_page(&index, "docs", Query::parse(filter).unwrap()).await;
                assert_eq!(ids, [want], "{filter}");
                if indexed {
                    assert_eq!(summary.candidates_scanned, 0);
                }
            }
        }
    });
}

#[test]
fn relation_filters_sort_and_temporal_bounds_follow_refreshed_mmap_targets() {
    runtime().block_on(async {
        let ws = Workspace::new("relation-refresh");
        for (dir, id, target) in [
            ("indexed", "a", "live"),
            ("indexed", "b", "broken"),
            ("indexed", "c", "new"),
            ("unindexed", "a", "live"),
            ("unindexed", "b", "broken"),
            ("unindexed", "c", "new"),
        ] {
            ws.write(
                &format!("{dir}/{id}.json"),
                &json!({"r":target}).to_string(),
            );
        }
        let live = ws.write(
            "targets/live.json",
            r#"{"title":"Z","date":"2024-02-29T12:00:00Z"}"#,
        );
        ws.write("targets/broken.json", "{malformed");
        let build = BuildOptions {
            index_failed_as_raw_text: true,
            ..Default::default()
        };
        let mut index = reopen_relation_fixture(&ws, build).await;
        for stage in 0..3 {
            for name in ["indexed", "unindexed"] {
                for filter in [
                    "r.date >= @today",
                    "r.date >= @now - 30d",
                    "r.title:exists = true",
                ] {
                    let mut query = Query::parse(&format!("{filter} SORT BY r.title ASC")).unwrap();
                    query.now_utc_ns = Some(
                        obj_core::DatetimeKey::parse("2024-02-29T00:00:00Z")
                            .unwrap()
                            .0,
                    );
                    let (ids, _) = relation_page(&index, name, query).await;
                    assert_eq!(
                        ids,
                        match stage {
                            0 => vec!["a"],
                            1 => vec!["c", "a"],
                            _ => vec!["c"],
                        },
                        "{filter}"
                    );
                }
            }
            if stage == 0 {
                ws.write(
                    "targets/new.json",
                    r#"{"title":"A","date":"2024-03-01T12:00:00Z"}"#,
                );
                ws.write(
                    "targets/live.json",
                    r#"{"title":"Revised","date":"2024-03-02T12:00:00Z"}"#,
                );
            } else if stage == 1 {
                fs::remove_file(&live).unwrap();
            } else {
                break;
            }
            index
                .collection_mut("targets")
                .unwrap()
                .refresh()
                .await
                .unwrap();
        }
    });
}

async fn reopen_relation_fixture(ws: &Workspace, build: BuildOptions) -> JsonIndex {
    let mut index = JsonIndex::new();
    for name in ["indexed", "unindexed"] {
        let loader = JsonLoader::new(ws.path(name))
            .unwrap()
            .with_relation(field("r"), Some("targets"))
            .unwrap();
        let fields = if name == "indexed" {
            vec![field("r")]
        } else {
            vec![]
        };
        index
            .build_collection(
                name,
                loader,
                Settings {
                    fields,
                    auto_fts: true,
                    ..Default::default()
                },
                build,
            )
            .await
            .unwrap();
    }
    let loader = JsonLoader::new(ws.path("targets"))
        .unwrap()
        .with_field_type(field("date"), obj_core::FieldType::Datetime)
        .unwrap();
    index
        .build_collection(
            "targets",
            loader,
            Settings {
                fields: vec![field("date"), field("title")],
                auto_fts: true,
                ..Default::default()
            },
            build,
        )
        .await
        .unwrap();
    index.save(ws.path("cache")).unwrap();
    JsonIndex::open(
        ws.path("cache"),
        build,
        CacheOptions {
            use_mmap: true,
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn file_index_export_json_streams_typed_and_relation_queries() {
    use obj_core::{CancelToken, JsonStreamFormat::*, RelationJsonMode::*};
    runtime().block_on(async {
        let ws = Workspace::new("export");
        let index = export_index(&ws).await;
        let query = Query::parse(r#"entry.title = "Faust""#).unwrap();
        for format in [JsonArray, JsonArrayPretty, Ndjson] {
            for relations in [Object, IdString] {
                let options = obj_core::JsonExportOptions {
                    format,
                    relations,
                    include_metadata: true,
                    locator_only: false,
                    evidence: Some(Default::default()),
                };
                let mut out = Vec::new();
                index
                    .export_json(
                        "docs",
                        query.clone(),
                        &options,
                        &CancelToken::none(),
                        &mut out,
                    )
                    .await
                    .unwrap();
                let doc: Value = serde_json::from_slice(&out).unwrap();
                let row = if format == Ndjson { &doc } else { &doc[0] };
                assert_eq!(row["collection"], "docs");
                assert!(row["matches"].is_array());
                assert!(row["matches_truncated"].is_boolean());
                assert_eq!(row["data"]["ip"], "2001:db8::1");
                assert_eq!(row["data"]["created"], "2024-02-29T00:00:00Z");
                assert_eq!(
                    row["data"]["entry"],
                    if relations == Object {
                        json!({"collection":"entries","id":"a"})
                    } else {
                        json!("a")
                    }
                );
            }
        }
        let source = obj_core::CancelSource::new();
        source.cancel();
        let mut out = Vec::new();
        let err = index
            .export_json(
                "docs",
                query,
                &Default::default(),
                &source.token(),
                &mut out,
            )
            .await;
        assert!(matches!(
            err,
            Err(obj_core::ExecuteError::Query(Error::Cancelled))
        ));
        assert!(out.is_empty());
    });
}

async fn export_index(ws: &Workspace) -> JsonIndex {
    use obj_core::FieldType;
    ws.write(
        "docs/song.json",
        r#"{"id":"s","entry":"a","created":"2024-02-29T01:00:00+01:00","ip":"2001:0db8::1"}"#,
    );
    ws.write("entries/a.json", r#"{"title":"Faust"}"#);
    let mut index = JsonIndex::new();
    for name in ["entries", "docs"] {
        let mut loader = JsonLoader::new(ws.path(name)).unwrap();
        if name == "docs" {
            loader = loader
                .with_relation(field("entry"), Some("entries"))
                .unwrap();
            for (p, t) in [
                ("created", FieldType::Datetime),
                ("ip", FieldType::Ip),
                ("id", FieldType::Id),
            ] {
                loader = loader.with_field_type(field(p), t).unwrap();
            }
        }
        index
            .build_collection(name, loader, Settings::default(), Default::default())
            .await
            .unwrap();
    }
    index
}

#[test]
fn json_loader_unified_schema_build_open_and_build_into() {
    runtime().block_on(async {
        let ws = Workspace::new("builder-schema");
        ws.write(
            "docs/a.json",
            r#"{"year":1801,"rating":3,"published":"1801-01-02","code":"a","entry":"e"}"#,
        );
        let schema = || unified_loader(&ws);
        let build = BuildOptions::default();
        let mut col = schema().build(build).await.unwrap();
        assert_unified_schema(&col).await;
        let cache = ws.path("cache");
        col.save(&cache).unwrap();
        drop(col);
        let reopened = schema()
            .open(build, &cache, CacheOptions::default())
            .unwrap();
        assert_unified_schema(&reopened).await;
        let mut index = JsonIndex::new();
        schema()
            .build_into(&mut index, "docs", build)
            .await
            .unwrap();
        assert_unified_schema(index.collection("docs").unwrap()).await;
    });
}

async fn assert_unified_schema(col: &FileCollection<JsonLoader>) {
    let paths = ["year", "rating", "published", "code", "entry"].map(field);
    assert_eq!(col.settings().fields, paths);
    assert!(!col.settings().auto_fts);
    for path in paths {
        assert!(
            col.indexes()
                .any(|i| i.target == obj_core::IndexTarget::Field(path.clone())
                    && i.covered_slots == 1
                    && i.equality)
        );
    }
    let page = col.query(Query::default()).collect().await.unwrap();
    let handle = page.hits[0].hit.handle;
    for (name, value) in [
        (
            "published",
            obj_core::Value::Date(obj_core::DateKey::parse("1801-01-02").unwrap()),
        ),
        ("code", obj_core::Value::Id("a".into())),
        (
            "entry",
            obj_core::Value::Relation {
                collection: "entries".into(),
                id: "e".into(),
            },
        ),
    ] {
        let stored = col
            .indexed_field_value(handle, &field(name))
            .unwrap()
            .unwrap();
        assert_eq!(stored.as_scalar(), Some(&value));
    }
}

fn unified_loader(ws: &Workspace) -> JsonLoader {
    JsonLoader::new(ws.path("docs"))
        .unwrap()
        .index_fields(["year", "rating"])
        .unwrap()
        .index_typed_field("published", FieldType::Date)
        .unwrap()
        .index_id_field("code")
        .unwrap()
        .index_relation("entry", "entries")
        .unwrap()
        .index_field("year")
        .unwrap()
        .auto_fts(false)
}

#[tokio::test]
async fn json_loader_build_to_cache_and_build_into_cache() {
    let ws = Workspace::new("stream-unified");
    ws.write(
        "docs/a.json",
        r#"{"year":1801,"rating":3,"published":"1801-01-02","code":"a","entry":"e"}"#,
    );
    let build = BuildOptions::default();
    let open = CacheOptions::default();
    let token = obj_core::CancelToken::none();
    let col = unified_loader(&ws)
        .build_to_cache(build, ws.path("cache"), open, &token)
        .await
        .unwrap();
    assert_unified_schema(&col).await;
    let mut builder = JsonIndex::cache_builder(ws.path("index"), build, open, &token).unwrap();
    unified_loader(&ws)
        .build_into_cache(&mut builder, "docs")
        .await
        .unwrap();
    let index = builder.finish().unwrap();
    assert_unified_schema(index.collection("docs").unwrap()).await;
}

/// Format two selected fields into a single searchable span across their boundary.
fn author_extractor(loader: JsonLoader) -> Result<JsonLoader, Error> {
    let paths = [field("first"), field("last")];
    loader.custom_fts("author", move |row, sink| {
        let output = sink.buffer();
        for path in &paths {
            path.visit(row, |child| {
                child.read(&mut |event| {
                    if let obj_core::Event::Text(name) = event {
                        if !output.is_empty() {
                            output.push('/');
                        }
                        output.push_str(name);
                    }
                    Ok(std::ops::ControlFlow::Break(()))
                })
            })?;
        }
        let _ = sink.emit_buffer()?;
        Ok(())
    })
}

fn assert_extractor_open_errors(ws: &Workspace, build: BuildOptions, cache: CacheOptions) {
    assert!(matches!(
        JsonIndex::open(ws.path("saved"), build, cache),
        Err(obj_core::OpenError::SchemaChanged)
    ));
    let changed = JsonIndex::open_with(ws.path("saved"), build, cache, |_, loader, settings| {
        settings.loader_version = "2".into();
        author_extractor(loader)
    });
    assert!(matches!(changed, Err(obj_core::OpenError::SchemaChanged)));
    // Setting loader_version via the loader builder inside open_with must also be respected.
    let changed_via_loader =
        JsonIndex::open_with(ws.path("saved"), build, cache, |_, loader, _| {
            author_extractor(loader.loader_version("2"))
        });
    assert!(matches!(
        changed_via_loader,
        Err(obj_core::OpenError::SchemaChanged)
    ));
    // Registering an extra custom FTS extractor not present in the persisted cache must fail fast.
    let extra_extractor = JsonIndex::open_with(ws.path("saved"), build, cache, |_, loader, _| {
        author_extractor(loader)?.custom_fts("extra", |_, _| Ok(()))
    });
    assert!(matches!(
        extra_extractor,
        Err(obj_core::OpenError::SchemaChanged)
    ));
    // Errors returned by the configure callback itself must not be swallowed into SchemaChanged.
    let bad_config = JsonIndex::open_with(ws.path("saved"), build, cache, |_, loader, _| {
        loader.custom_fts("bad.name", |_, _| Ok(()))
    });
    assert!(matches!(
        bad_config,
        Err(obj_core::OpenError::InvalidSettings(_))
    ));
}

#[tokio::test]
async fn staged_and_reopened_named_indexes_use_attached_extractors() {
    let ws = Workspace::new("named-fts");
    ws.write(
        "docs/a.json",
        r#"{"first":"Ada","last":"Lovelace","body":"omitted"}"#,
    );
    let load = || {
        JsonLoader::new(ws.path("docs"))
            .unwrap()
            .loader_version("1")
    };
    assert!(matches!(
        load().custom_fts("bad.name", |_, _| Ok(())),
        Err(Error::InvalidFtsIndex(_))
    ));
    assert!(matches!(
        author_extractor(load())
            .unwrap()
            .custom_fts("author", |_, _| Ok(())),
        Err(Error::DuplicateFtsIndex(_))
    ));
    let build = BuildOptions::default();
    let cache = CacheOptions::default();
    let missing = load()
        .settings(Settings::new().fts_index("missing"))
        .build(build)
        .await;
    assert!(matches!(missing, Err(Error::UnknownFtsIndex(name)) if name == "missing"));
    let token = obj_core::CancelToken::none();
    let mut builder = JsonIndex::cache_builder(ws.path("index"), build, cache, &token).unwrap();
    author_extractor(load())
        .unwrap()
        .build_into_cache(&mut builder, "people")
        .await
        .unwrap();
    let mut index = builder.finish().unwrap();
    index.save(ws.path("saved")).unwrap();
    assert_extractor_open_errors(&ws, build, cache);
    // Calling `.settings(...)` after `.custom_fts(...)` preserves registered custom FTS names.
    let preserved = author_extractor(load())
        .unwrap()
        .settings(Settings::new().field(field("first")));
    assert_eq!(
        preserved.configured_settings().fts_indexes,
        vec!["author".to_string()]
    );
    let reopened =
        JsonIndex::open_with(ws.path("saved"), build, cache, |name, loader, settings| {
            assert_eq!(name, "people");
            assert_eq!(settings.loader_version, "1");
            author_extractor(loader)
        })
        .unwrap();
    for index in [&index, &reopened] {
        assert_author_queries(index).await;
    }
}

async fn assert_author_queries(index: &JsonIndex) {
    let people = index.collection("people").unwrap();
    for query in [
        r#"author:"Ada/Lovelace""#,
        r#"author:"ADA/LOVELACE":i"#,
        "author:/ada.lovelace/i",
    ] {
        assert_eq!(
            run_bytes(people, Query::parse(query).unwrap())
                .await
                .0
                .len(),
            1
        );
    }
    for query in [r#"author:"omitted""#, r#""Ada/Lovelace""#] {
        assert!(
            run_bytes(people, Query::parse(query).unwrap())
                .await
                .0
                .is_empty()
        );
    }
}

#[tokio::test]
async fn related_column_comparisons_retain_custom_text_truth_from_decoded_sources() {
    let ws = Workspace::new("relation-custom-text");
    ws.write("entries/a.json", r#"{"year":1843}"#);
    for (id, name, year) in [
        ("match", "Ada", 1843),
        ("other", "Ada", 1842),
        ("wrong", "Bea", 1843),
    ] {
        ws.write(
            &format!("docs/{id}.json"),
            &json!({
                "entry": "a", "first": name, "last": "Lovelace", "year": year,
            })
            .to_string(),
        );
    }
    let mut index = JsonIndex::new();
    let entries = JsonLoader::new(ws.path("entries")).unwrap();
    index
        .build_collection("entries", entries, Settings::new(), Default::default())
        .await
        .unwrap();
    let docs = author_extractor(JsonLoader::new(ws.path("docs")).unwrap())
        .unwrap()
        .with_relation(field("entry"), Some("entries"))
        .unwrap();
    let settings = docs.configured_settings().clone().field(field("entry"));
    index
        .build_collection("docs", docs, settings, Default::default())
        .await
        .unwrap();
    for q in [
        "year = entry.year && author:'Ada/Lovelace'",
        "author:/^ada.lovelace$/i && year = entry.year",
        "(year = entry.year || author:'nobody') && author:'Ada/Lovelace'",
    ] {
        let (ids, _) = relation_page(&index, "docs", Query::parse(q).unwrap()).await;
        assert_eq!(ids, ["match"], "{q}");
    }
}

#[tokio::test]
async fn spilled_tagged_duplicates_and_self_relations_round_trip() {
    let ws = Workspace::new("tagged-spill");
    let rows = (0..135)
        .map(|i| serde_json::json!({"key":if i%2==0 {"a"}else{"b"},"parent":"root","n":i}))
        .collect::<Vec<_>>();
    ws.write(
        "docs/root.json",
        &serde_json::json!({"name":"parent","children":rows}).to_string(),
    );
    let load = || {
        JsonLoader::new(ws.path("docs"))
            .unwrap()
            .settings(
                Settings::default()
                    .field(field("name"))
                    .field(field("parent")),
            )
            .with_relation(field("parent"), Some("docs"))
            .unwrap()
            .tags(["root"])
            .unwrap()
            .sub_record_with_id("children", "key", ["child"])
            .unwrap()
    };
    let build = BuildOptions {
        segment_records: Some(64),
        ..Default::default()
    };
    let cancel = obj_core::CancelToken::none();
    let col = load()
        .build_to_cache(build, ws.path("cache"), Default::default(), &cancel)
        .await
        .unwrap();
    assert_eq!(col.catalog().metadata("a").len(), 68);
    assert_eq!(
        col.tag_counts_sync(),
        [("child".to_owned(), 135), ("root".to_owned(), 1)]
    );
    let mut builder =
        JsonIndex::cache_builder(ws.path("index"), build, Default::default(), &cancel).unwrap();
    load().build_into_cache(&mut builder, "docs").await.unwrap();
    let index = builder.finish().unwrap();
    assert_eq!(
        index
            .query(
                "docs",
                Query::parse("#child && parent.name = 'parent'").unwrap()
            )
            .count()
            .await
            .unwrap(),
        135
    );
    assert_eq!(
        index.tag_counts_sync(Some(&["docs"])),
        col.tag_counts_sync()
    );
    assert!(index.tag_counts_sync(Some(&[])).is_empty());
}

#[tokio::test]
async fn json_index_persists_and_queries_url_email_file_and_directory_types() {
    let ws = Workspace::new("typed-string-scalars");
    ws.write(
        "docs/a.json",
        r#"{"site":"https://a.example","mail":"a@example.org","doc":"/tmp/a.txt","dir":"/tmp/a"}"#,
    );
    ws.write(
        "docs/b.json",
        r#"{"site":"https://b.example","mail":"b@example.org","doc":"/tmp/b.txt","dir":"/tmp/b"}"#,
    );
    let loader = JsonLoader::new(ws.path("docs"))
        .unwrap()
        .index_typed_field("site", FieldType::Url)
        .unwrap()
        .index_typed_field("mail", FieldType::Email)
        .unwrap()
        .index_typed_field("doc", FieldType::File)
        .unwrap()
        .index_typed_field("dir", FieldType::Directory)
        .unwrap();
    let cache = ws.path("cache");
    let mut index = JsonIndex::new();
    loader
        .build_into(&mut index, "docs", BuildOptions::default())
        .await
        .unwrap();
    index.save(&cache).unwrap();
    let reopened =
        JsonIndex::open(&cache, BuildOptions::default(), CacheOptions::default()).unwrap();
    let col = reopened.collection("docs").unwrap();
    let page = col
        .query(Query::parse(r#"site = "https://a.example""#).unwrap())
        .collect()
        .await
        .unwrap();
    assert_eq!(page.hits.len(), 1);
    let handle = page.hits[0].hit.handle;
    for (name, expected) in [
        ("site", obj_core::Value::Url("https://a.example".into())),
        ("mail", obj_core::Value::Email("a@example.org".into())),
        ("doc", obj_core::Value::File("/tmp/a.txt".into())),
        ("dir", obj_core::Value::Directory("/tmp/a".into())),
    ] {
        let stored = col
            .indexed_field_value(handle, &field(name))
            .unwrap()
            .unwrap();
        assert_eq!(stored.as_scalar(), Some(&expected), "{name}");
    }
    let facets = col
        .facets(&obj_core::FacetRequest::new(field("dir")))
        .await
        .unwrap();
    assert_eq!(facets.distinct_total, 2);
    assert_eq!(
        facets.buckets[0].value,
        obj_core::Value::Directory("/tmp/a".into())
    );
}

async fn shared_json_files(index: &JsonIndex, names: &[&str]) -> Vec<String> {
    let mut files = Vec::new();
    let summary = index
        .query_many(names, Query::default())
        .for_each(|row| {
            let file = row.result.hit.path.file_name().unwrap().to_str().unwrap();
            files.push(format!("{}/{file}", row.collection));
        })
        .await
        .unwrap();
    files.sort();
    assert!(summary.complete);
    assert_eq!(files.len() as u64, summary.total);
    files
}

async fn build_shared_json_fixture(ws: &Workspace, cache: &Path, options: BuildOptions) {
    let mut index = JsonIndex::new();
    for name in ["entries", "authors"] {
        ws.write(&format!("{name}/one.json"), r#"{"title":"initial"}"#);
        index
            .build_collection(
                name,
                JsonLoader::new(ws.path(name)).unwrap(),
                Settings::default(),
                options,
            )
            .await
            .unwrap();
    }
    index.save(cache).unwrap();
}

#[tokio::test]
async fn shared_json_index_background_refresh_compact_save_workflow() {
    let ws = Workspace::new("shared-index");
    let cache = ws.path("cache");
    let options = BuildOptions::default();
    build_shared_json_fixture(&ws, &cache, options).await;
    let shared = SharedJsonIndex::open(&cache, options, CacheOptions::default()).unwrap();
    let extra = shared.snapshot().collection("authors").unwrap().clone();
    ws.write("entries/two.json", r#"{"title":"new"}"#);
    let (entered_tx, entered) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();
    let writer = shared.clone();
    let dir = cache.clone();
    let task = tokio::spawn(async move {
        let mut guard = writer.write().await;
        guard
            .collection_mut("entries")
            .unwrap()
            .refresh()
            .await
            .unwrap();
        entered_tx.send(()).unwrap();
        release_rx.await.unwrap();
        guard
            .collection_mut("entries")
            .unwrap()
            .compact(CompactPolicy::default())
            .await
            .unwrap();
        guard.save(&dir).await.unwrap();
        guard.commit();
    });
    entered.await.unwrap();
    assert_eq!(
        shared_json_files(&shared.snapshot(), &["entries", "authors"]).await,
        ["authors/one.json", "entries/one.json"]
    );
    let mut insert = Box::pin(shared.insert_collection("extra", extra));
    tokio::select! { biased;
        _ = &mut insert => panic!("guard still holds the gate"),
        () = std::future::ready(()) => {}
    }
    release.send(()).unwrap();
    task.await.unwrap();
    assert!(insert.await.is_none());
    let expected = [
        "authors/one.json",
        "entries/one.json",
        "entries/two.json",
        "extra/one.json",
    ];
    let names = ["authors", "entries", "extra"];
    assert_eq!(
        shared_json_files(&shared.snapshot(), &names).await,
        expected
    );
    shared.save(&cache).await.unwrap();
    let reopened = SharedJsonIndex::open(&cache, options, CacheOptions::default()).unwrap();
    assert_eq!(
        shared_json_files(&reopened.snapshot(), &names).await,
        expected
    );
}

/// Verify config getters, inventory, build/open stats, manifest v14 round-trip, and v13 rejection.
#[tokio::test]
async fn introspection_getters_inventory_build_stats_and_manifest_roundtrip() {
    let ws = Workspace::new("introspect");
    ws.write("agents/a1.json", r#"{"name":"Goethe","born":1749}"#);
    ws.write(
        "entries/e1.json",
        r#"{"title":"Faust","year":1808,"author":"a1","tags":["drama"]}"#,
    );
    ws.write("entries/e2.json", r#"{"title":null,"author":"a1"}"#);
    let options = BuildOptions::default();
    let loader = JsonLoader::new(ws.path("entries"))
        .unwrap()
        .recursive(true)
        .extensions(["json", ".jsonld"])
        .unwrap()
        .tags(["entry"])
        .unwrap()
        .sub_record("items", ["item"])
        .unwrap()
        .index_field("title")
        .unwrap()
        .index_relation("author", "agents")
        .unwrap();
    assert!(loader.is_recursive());
    assert_eq!(loader.configured_tags(), ["entry"]);
    assert_eq!(loader.configured_sub_records().len(), 1);
    assert_eq!(loader.configured_extensions().len(), 2);

    let mut index = JsonIndex::new();
    let agents = JsonLoader::new(ws.path("agents"))
        .unwrap()
        .index_field("name")
        .unwrap()
        .build(options)
        .await
        .unwrap();
    let entries = loader.build(options).await.unwrap();
    let built_stats = entries.build_stats().expect("built stats");
    assert_eq!(built_stats.origin, obj_core::LoadOrigin::Built);
    assert_eq!(built_stats.files_discovered, 2);
    assert_eq!(built_stats.files_indexed, 2);
    assert_eq!(built_stats.records, 2);
    assert!(built_stats.source_bytes_read > 0);
    assert_eq!(entries.build_options(), options);
    assert_eq!(entries.segments_len(), 1);
    assert!(entries.seen_paths_complete());
    assert!(!entries.inventory().unwrap().is_empty());

    assert!(index.insert_collection("agents", agents).is_none());
    assert!(index.insert_collection("entries", entries).is_none());
    let cache = ws.path("cache");
    index.save(&cache).unwrap();

    let reopened = JsonIndex::open(&cache, options, CacheOptions::default()).unwrap();
    let open_stats = reopened.open_stats().expect("index open stats");
    assert_eq!(open_stats.collections_loaded, 2);
    assert!(reopened.path_root().is_some());
    let re_entries = reopened.collection("entries").unwrap();
    assert!(re_entries.seen_paths_complete());
    assert!(re_entries.path_root().is_some());
    let open_col_stats = re_entries.build_stats().expect("opened col stats");
    assert_eq!(open_col_stats.origin, obj_core::LoadOrigin::OpenedCache);
    assert!(open_col_stats.cache_bytes_mapped > 0);
    let fields = re_entries.known_fields();
    let title = fields
        .iter()
        .find(|f| f.path.to_string() == "title")
        .unwrap();
    assert_eq!(
        title.observed_types,
        obj_core::ObservedTypes::STRING.union(obj_core::ObservedTypes::NULL)
    );
    let author = fields
        .iter()
        .find(|f| f.path.to_string() == "author")
        .unwrap();
    assert_eq!(author.observed_types, obj_core::ObservedTypes::RELATION);
    assert_eq!(author.relation_targets, vec!["agents"]);
    let tags = fields
        .iter()
        .find(|f| f.path.to_string() == "tags")
        .unwrap();
    assert_eq!(
        tags.observed_types,
        obj_core::ObservedTypes::ARRAY.union(obj_core::ObservedTypes::STRING)
    );
    assert!(serde_json::to_value(open_col_stats).is_ok());
    assert!(serde_json::to_value(re_entries.inventory().unwrap()).is_ok());
    assert!(serde_json::to_value(re_entries.files().collect::<Vec<_>>()).is_ok());

    // Downgrading manifest version to 13 must fail with IncompatibleVersion.
    let manifest_path = cache
        .join("collections")
        .join("entries")
        .join("manifest.bin");
    let mut raw = std::fs::read(&manifest_path).unwrap();
    raw[8..12].copy_from_slice(&13u32.to_le_bytes());
    std::fs::write(&manifest_path, raw).unwrap();
    let err = JsonIndex::open(&cache, options, CacheOptions::default())
        .err()
        .expect("v13 manifest must fail");
    assert_eq!(err, obj_core::OpenError::IncompatibleVersion);
}

/// Verify multi-collection per_collection stats, explain(), and export_json/locator_only.
#[tokio::test]
async fn multi_index_query_per_collection_stats_explain_and_export_json() {
    let ws = Workspace::new("multi-meta");
    ws.write("a/1.json", r#"{"title":"Alpha","rank":2}"#);
    ws.write("a/2.json", r#"{"title":"Gamma","rank":4}"#);
    ws.write("b/1.json", r#"{"title":"Beta","rank":1}"#);
    ws.write("b/2.json", r#"{"title":"Delta","rank":3}"#);
    let mut index = JsonIndex::new();
    for name in ["a", "b"] {
        let col = JsonLoader::new(ws.path(name))
            .unwrap()
            .index_field("rank")
            .unwrap()
            .build(BuildOptions::default())
            .await
            .unwrap();
        assert!(index.insert_collection(name, col).is_none());
    }

    let query = Query::parse("rank >= 1 SORT BY rank ASC").unwrap();
    let plans = index
        .query_many(&["a", "b"], query.clone())
        .explain()
        .unwrap();
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[0].0, "a");
    assert_eq!(plans[1].0, "b");
    assert!(serde_json::to_value(&plans).is_ok());

    let mut limited = query.clone();
    limited.limit = Some(2);
    let mut out = Vec::new();
    let opts = obj_core::JsonExportOptions {
        format: obj_core::JsonStreamFormat::JsonArray,
        relations: obj_core::RelationJsonMode::Object,
        include_metadata: true,
        locator_only: false,
        evidence: None,
    };
    let summary = index
        .query_many(&["a", "b"], limited.clone())
        .export_json(&opts, &mut out)
        .await
        .unwrap();
    assert_eq!(summary.total, 4);
    assert_eq!(summary.emitted, 2);
    assert_eq!(summary.per_collection.len(), 2);
    assert_eq!(summary.per_collection[0].collection, "a");
    assert_eq!(summary.per_collection[0].total, 2);
    assert_eq!(summary.per_collection[0].emitted, 1);
    assert_eq!(summary.per_collection[1].collection, "b");
    assert_eq!(summary.per_collection[1].total, 2);
    assert_eq!(summary.per_collection[1].emitted, 1);
    let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["collection"], "b");
    assert_eq!(rows[0]["data"]["title"], "Beta");
    assert_eq!(rows[1]["collection"], "a");
    assert_eq!(rows[1]["data"]["title"], "Alpha");

    let mut loc_out = Vec::new();
    let loc_opts = obj_core::JsonExportOptions {
        locator_only: true,
        ..opts
    };
    let loc_summary = index
        .query_many(&["a", "b"], limited.clone())
        .export_json(&loc_opts, &mut loc_out)
        .await
        .unwrap();
    assert_eq!(loc_summary.delivery_files_opened, 0);
    let loc_rows: Vec<Value> = serde_json::from_slice(&loc_out).unwrap();
    assert_eq!(loc_rows.len(), 2);
    assert!(loc_rows[0].get("data").is_none());
    assert_eq!(loc_rows[0]["collection"], "b");
    assert!(serde_json::to_value(&loc_summary).is_ok());

    // Sorted export with deferred evidence must keep per_collection I/O sums exact.
    let mut ev_out = Vec::new();
    let ev_opts = obj_core::JsonExportOptions {
        evidence: Some(Default::default()),
        ..opts
    };
    let ev_summary = index
        .query_many(&["a", "b"], limited)
        .export_json(&ev_opts, &mut ev_out)
        .await
        .unwrap();
    assert_eq!(ev_summary.emitted, 2);
    assert_eq!(
        ev_summary
            .per_collection
            .iter()
            .map(|c| c.delivery_files_opened)
            .sum::<u64>(),
        ev_summary.delivery_files_opened
    );
    assert_eq!(
        ev_summary
            .per_collection
            .iter()
            .map(|c| c.payload_bytes_read)
            .sum::<u64>(),
        ev_summary.payload_bytes_read
    );
}
