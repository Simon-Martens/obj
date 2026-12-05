//! Exhaustive tests for `relpath` helpers and multi-collection persistent `FileIndex`.
use super::*;
use crate::{
    CaseSensitivity, PathStep, Query,
    ingestion::files::relpath::{
        compute_relative_path, is_valid_subdir_component, normalize_lexical, resolve_relative_path,
        safe_collection_subdir,
    },
    storage::Store,
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

/// Private temporary directory removed on drop, even when an assertion fails.
struct TestDir(PathBuf);

impl TestDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "obj-index-store-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        assert!(path.is_dir());
        assert!(!path.as_os_str().is_empty());
        Self(path)
    }

    fn path(&self, rel: &str) -> PathBuf {
        assert!(!rel.is_empty());
        let path = self.0.join(rel);
        assert!(path.starts_with(&self.0));
        path
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        assert!(path.is_file());
        assert_eq!(fs::metadata(&path).unwrap().len(), bytes.len() as u64);
        path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Minimal `IndexLoader` scanning a directory for files with one configured extension.
struct TestIndexLoader {
    source_dir: PathBuf,
    ext: String,
    path_order: bool,
}

impl TestIndexLoader {
    fn new(source_dir: PathBuf, ext: &str, path_order: bool) -> Self {
        assert!(!source_dir.as_os_str().is_empty());
        assert!(!ext.is_empty());
        Self {
            source_dir,
            ext: ext.to_owned(),
            path_order,
        }
    }
}

impl FileLoader for TestIndexLoader {
    type Scratch = crate::TextScratch;

    async fn discover(&self, sender: Discovery) -> Result<(), Error> {
        assert!(self.source_dir.is_dir());
        let mut paths = Vec::new();
        for entry in fs::read_dir(&self.source_dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) == Some(self.ext.as_str()) {
                paths.push(path);
            }
        }
        paths.sort();
        assert!(paths.iter().all(|p| p.starts_with(&self.source_dir)));
        sender.ordered(paths.into_iter()).await
    }

    fn path_order(&self) -> bool {
        assert!(!self.source_dir.as_os_str().is_empty());
        assert!(!self.ext.is_empty());
        self.path_order
    }

    async fn records(
        &self,
        input: FileInput<'_>,
        _: &mut crate::TextScratch,
        mut emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        assert_eq!(input.bytes.len() as u64, input.version.len);
        let value: Value = serde_json::from_slice(input.bytes)
            .map_err(|err| Error::FileSchema(err.to_string()))?;
        let id = value["id"]
            .as_str()
            .ok_or_else(|| Error::FileSchema("missing string id".into()))?;
        assert!(!id.is_empty());
        if let Some(target) = value["entry_ref"].as_str() {
            let relation = crate::Value::Relation {
                collection: "entries".into(),
                id: target.to_owned().into(),
            };
            let row = crate::Value::Object([("entry_ref".into(), relation)].into());
            return emit(0..input.version.len, id, &[], &row);
        }
        emit(0..input.version.len, id, &[], &value)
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
        assert!(!bytes.is_empty());
        let value: Value =
            serde_json::from_slice(bytes).map_err(|e| Error::Reader(e.to_string()))?;
        assert!(value.is_object());
        query.evaluate(&value, scratch)
    }
}

impl IndexLoader for TestIndexLoader {
    fn source_dir(&self) -> &Path {
        assert!(!self.source_dir.as_os_str().is_empty());
        assert!(!self.ext.is_empty());
        &self.source_dir
    }

    fn encode_config(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        let before = out.len();
        out.push(1);
        out.push(u8::from(self.path_order));
        let ext_bytes = self.ext.as_bytes();
        out.extend_from_slice(&(ext_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(ext_bytes);
        assert!(out.len() > before + 6);
        assert_eq!(out[before], 1);
        Ok(())
    }

    fn decode_config(source_dir: PathBuf, config: &[u8]) -> Result<Self, Error> {
        if config.len() < 6 || config[0] != 1 {
            return Err(Error::Storage("invalid TestIndexLoader config".into()));
        }
        let path_order = config[1] != 0;
        let len = u32::from_le_bytes(config[2..6].try_into().unwrap()) as usize;
        if config.len() != 6 + len {
            return Err(Error::Storage("corrupt TestIndexLoader ext length".into()));
        }
        let ext = std::str::from_utf8(&config[6..])
            .map_err(|_| Error::Storage("non-UTF-8 ext".into()))?
            .to_owned();
        assert!(!ext.is_empty());
        assert!(!source_dir.as_os_str().is_empty());
        Ok(Self {
            source_dir,
            ext,
            path_order,
        })
    }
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

fn field(name: &str) -> crate::Path {
    assert!(!name.is_empty());
    let path = crate::Path(vec![PathStep::Key(name.into())]);
    assert_eq!(path.0.len(), 1);
    path
}

fn opts(segment_records: u32) -> BuildOptions {
    assert!(segment_records > 0);
    let options = BuildOptions {
        max_workers: NonZeroUsize::new(1),
        segment_records: Some(segment_records),
        ..BuildOptions::default()
    };
    assert_eq!(options.segment_records, Some(segment_records));
    options
}

fn make_doc(id: &str, group: &str, score: i64, body: &str) -> String {
    assert!(!id.is_empty());
    let doc = json!({ "id": id, "group": group, "score": score, "body": body }).to_string();
    assert!(doc.contains(id));
    doc
}

async fn query_ids_and_bytes(
    col: &FileCollection<TestIndexLoader>,
    query: Query<'static>,
) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let summary = col
        .query(query)
        .delivery(FileDelivery::Bytes)
        .for_each(|res| {
            out.push((res.hit.id.to_owned(), res.payload.unwrap().to_vec()));
        })
        .await
        .unwrap();
    assert_eq!(summary.emitted, out.len() as u64);
    assert_eq!(summary.revision, col.revision());
    out
}

fn flip_last_byte(path: &Path, mask: u8) {
    let mut bytes = fs::read(path).unwrap();
    assert!(!bytes.is_empty());
    let last = bytes.len() - 1;
    bytes[last] ^= mask;
    fs::write(path, &bytes).unwrap();
    assert_eq!(fs::read(path).unwrap()[last], bytes[last]);
}

#[test]
fn relpath_normalize_lexical_collapses_dots_and_parent_dirs() {
    // `std::path::absolute` intentionally preserves `..`; `normalize_lexical` must collapse it.
    let raw_parent = Path::new("/ws/a/b/../c");
    let abs = std::path::absolute(raw_parent).unwrap();
    assert!(
        abs.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    );
    assert_eq!(normalize_lexical(&abs), PathBuf::from("/ws/a/c"));
    assert_eq!(
        normalize_lexical(Path::new("/ws/a/b/../../c")),
        PathBuf::from("/ws/c")
    );
    assert_eq!(
        normalize_lexical(Path::new("/../../root_only")),
        PathBuf::from("/root_only")
    );
    assert_eq!(
        normalize_lexical(Path::new("a/./b/../c/.")),
        PathBuf::from("a/c")
    );
    assert_eq!(
        normalize_lexical(Path::new("../a/../b")),
        PathBuf::from("../b")
    );
    assert_eq!(normalize_lexical(Path::new(".")), PathBuf::from("."));
    assert_eq!(normalize_lexical(Path::new("a/..")), PathBuf::from("."));
}

#[test]
fn relpath_compute_and_resolve_relative_paths() {
    let base = Path::new("/workspace/my.index");
    let sibling = Path::new("/workspace/data/agents");
    let child = Path::new("/workspace/my.index/nested/item.json");

    let rel_same = compute_relative_path(base, base).unwrap();
    assert_eq!(rel_same, PathBuf::from("."));
    assert_eq!(resolve_relative_path(base, &rel_same), base);

    let rel_child = compute_relative_path(base, child).unwrap();
    assert_eq!(rel_child, PathBuf::from("nested/item.json"));
    assert_eq!(resolve_relative_path(base, &rel_child), child);

    let rel_sibling = compute_relative_path(base, sibling).unwrap();
    assert_eq!(rel_sibling, PathBuf::from("../data/agents"));
    let resolved = resolve_relative_path(base, &rel_sibling);
    assert_eq!(resolved, sibling);
    assert!(
        !resolved
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    );

    let unnormalized = Path::new("/workspace/tmp/../data/./agents");
    assert_eq!(
        compute_relative_path(base, unnormalized).unwrap(),
        PathBuf::from("../data/agents")
    );
}

#[test]
fn relpath_safe_collection_subdir_and_validation() {
    // Pure lowercase ASCII names map directly.
    assert_eq!(safe_collection_subdir("agents"), "agents");
    assert_eq!(safe_collection_subdir("my-col_01"), "my-col_01");

    // Uppercase, special characters, traversal names, and hash-shaped names get hashed.
    let upper = safe_collection_subdir("Entries");
    let lower = safe_collection_subdir("entries");
    assert_eq!(lower, "entries");
    assert_ne!(upper, lower);
    assert_ne!(upper.to_ascii_lowercase(), lower.to_ascii_lowercase());
    assert!(upper.starts_with("entries_") && upper.len() == "entries_".len() + 16);
    assert_eq!(upper, safe_collection_subdir("Entries"));

    for special in [
        "AGENTS",
        "my col",
        "a/b",
        "..",
        ".",
        "café",
        "foo_0123456789abcdef",
    ] {
        let sub = safe_collection_subdir(special);
        assert!(is_valid_subdir_component(&sub), "invalid subdir {sub:?}");
        assert_ne!(sub, special);
    }

    for valid in ["agents", "entries_0123456789abcdef", "a-b_1"] {
        assert!(is_valid_subdir_component(valid));
    }
    for invalid in ["", ".", "..", "a/b", "/abs", "../escape", "a/."] {
        assert!(!is_valid_subdir_component(invalid));
    }
}

async fn assert_way2_opened_parity(
    opened: &FileIndex<TestIndexLoader>,
    settings_a: &Settings,
    settings_b: &Settings,
    doc_a: &str,
    doc_b: &str,
) {
    assert!(!opened.is_empty());
    assert_eq!((opened.len(), opened.revision()), (2, 2));
    let names: Vec<_> = opened.collections().map(|(n, _)| n).collect();
    assert_eq!(names, vec!["alpha", "beta"]);
    assert_eq!(opened.collection("alpha").unwrap().settings(), settings_a);
    assert_eq!(opened.collection("beta").unwrap().settings(), settings_b);
    assert!(opened.collection("alpha").unwrap().saved_at().is_some());

    let Store::Flat(store_a) = opened.collection("alpha").unwrap().catalog.sources.chunks[0]
        .indexes
        .fields_slice()[0]
        .store_ref()
    else {
        panic!("expected mmap FlatFieldStore");
    };
    assert!(store_a.is_mapped());
    assert_eq!(
        query_ids_and_bytes(
            opened.collection("alpha").unwrap(),
            Query::parse(r#""alpha_needle_token""#).unwrap(),
        )
        .await,
        vec![("a-1".into(), doc_a.as_bytes().to_vec())]
    );
    assert_eq!(
        query_ids_and_bytes(
            opened.collection("beta").unwrap(),
            Query::parse(r#"group = "team_b""#).unwrap(),
        )
        .await,
        vec![("b-1".into(), doc_b.as_bytes().to_vec())]
    );
}

#[test]
fn file_index_way1_build_insert_save_and_way2_open_parity() {
    let ws = TestDir::new("way1-way2");
    let dir_a = ws.path("data/alpha");
    let dir_b = ws.path("data/beta");
    let doc_a = make_doc("a-1", "team_a", 10, "alpha_needle_token");
    let doc_b = make_doc("b-1", "team_b", 20, "beta_only_record");
    ws.write("data/alpha/a1.json", doc_a.as_bytes());
    ws.write("data/beta/b1.rec", doc_b.as_bytes());
    let index_dir = ws.path("nested/missing/my.index");
    assert!(!index_dir.exists());

    let settings_a = Settings {
        fields: vec![field("group"), field("score")],
        auto_fts: true,
        ..Default::default()
    };
    let settings_b = Settings {
        fields: vec![field("group")],
        auto_fts: false,
        ..Default::default()
    };
    runtime().block_on(async {
        let mut index = FileIndex::<TestIndexLoader>::new();
        assert!(index.is_empty());
        assert_eq!((index.len(), index.revision()), (0, 0));

        index
            .build_collection(
                "alpha",
                TestIndexLoader::new(dir_a, "json", true),
                settings_a.clone(),
                opts(64),
            )
            .await
            .unwrap();
        let prebuilt = FileCollection::build(
            TestIndexLoader::new(dir_b, "rec", false),
            settings_b.clone(),
            opts(64),
        )
        .await
        .unwrap();
        assert!(index.insert_collection("beta", prebuilt).is_none());
        assert_eq!((index.len(), index.revision()), (2, 2));

        index.save(&index_dir).unwrap();
        assert!(index_dir.join("index.bin").is_file());
        assert!(index_dir.join("collections/alpha/manifest.bin").is_file());
        assert!(index_dir.join("collections/beta/manifest.bin").is_file());

        // Way 2: synchronous open without passing Settings or source_dirs.
        let opened =
            FileIndex::<TestIndexLoader>::open(&index_dir, opts(64), CacheOptions::default())
                .unwrap();
        assert_way2_opened_parity(&opened, &settings_a, &settings_b, &doc_a, &doc_b).await;
    });
}

fn assert_corrupt_files_fail_open(index_dir: &Path, strict: CacheOptions) {
    let idx_bin = index_dir.join("index.bin");
    let orig_idx = fs::read(&idx_bin).unwrap();
    let mut bad_ver = orig_idx.clone();
    bad_ver[8..12].copy_from_slice(&99u32.to_le_bytes());
    fs::write(&idx_bin, &bad_ver).unwrap();
    assert_eq!(
        FileIndex::<TestIndexLoader>::open(index_dir, opts(64), strict).err(),
        Some(OpenError::IncompatibleVersion)
    );

    fs::write(&idx_bin, &orig_idx).unwrap();
    flip_last_byte(&idx_bin, 0xff);
    assert!(matches!(
        FileIndex::<TestIndexLoader>::open(index_dir, opts(64), strict),
        Err(OpenError::CorruptCache(_))
    ));
    fs::write(&idx_bin, &orig_idx).unwrap();

    let col_dir = index_dir.join("collections/alpha");
    for file_name in ["manifest.bin", "tombstones.bin", "seg_00000001.idx"] {
        let target = col_dir.join(file_name);
        let backup = fs::read(&target).unwrap();
        flip_last_byte(&target, 0xff);
        assert!(
            matches!(
                FileIndex::<TestIndexLoader>::open(index_dir, opts(64), strict),
                Err(OpenError::CorruptCache(_))
            ),
            "expected CorruptCache for {file_name}"
        );
        fs::write(&target, &backup).unwrap();
    }
}

#[test]
fn file_index_open_error_matrix() {
    let ws = TestDir::new("open-err");
    let data = ws.path("data");
    ws.write("data/a.json", make_doc("a", "g", 1, "hello").as_bytes());
    let missing_dir = ws.path("does_not_exist");
    let index_dir = ws.path("idx");
    let strict = CacheOptions {
        verify_segment_checksums: true,
        ..CacheOptions::default()
    };

    assert_eq!(
        FileIndex::<TestIndexLoader>::open(&missing_dir, opts(64), strict).err(),
        Some(OpenError::MissingCache)
    );
    assert!(!missing_dir.exists());

    runtime().block_on(async {
        let mut index = FileIndex::<TestIndexLoader>::new();
        index
            .build_collection(
                "alpha",
                TestIndexLoader::new(data, "json", true),
                Settings {
                    fields: vec![field("group")],
                    auto_fts: true,
                    ..Default::default()
                },
                opts(64),
            )
            .await
            .unwrap();
        index.save(&index_dir).unwrap();
        assert_corrupt_files_fail_open(&index_dir, strict);
        let ok = FileIndex::<TestIndexLoader>::open(&index_dir, opts(64), strict).unwrap();
        assert_eq!(ok.len(), 1);
    });
}

#[test]
fn file_index_remove_collection_cleans_orphan_subdir_on_save() {
    let ws = TestDir::new("orphan-subdir");
    let dir_keep = ws.path("data/keep");
    let dir_old = ws.path("data/old");
    ws.write(
        "data/keep/k.json",
        make_doc("k-1", "keep", 1, "keep_body").as_bytes(),
    );
    ws.write(
        "data/old/o.json",
        make_doc("o-1", "old", 2, "old_body").as_bytes(),
    );
    let index_dir = ws.path("my.index");
    let settings = Settings {
        fields: vec![field("group")],
        auto_fts: true,
        ..Default::default()
    };

    runtime().block_on(async {
        let mut index = FileIndex::<TestIndexLoader>::new();
        index
            .build_collection(
                "keep",
                TestIndexLoader::new(dir_keep, "json", true),
                settings.clone(),
                opts(64),
            )
            .await
            .unwrap();
        index
            .build_collection(
                "old",
                TestIndexLoader::new(dir_old, "json", true),
                settings,
                opts(64),
            )
            .await
            .unwrap();
        index.save(&index_dir).unwrap();
        assert!(index_dir.join("collections/keep").is_dir());
        assert!(index_dir.join("collections/old").is_dir());

        let rev_before = index.revision();
        assert!(index.remove_collection("old").is_some());
        assert!(index.remove_collection("old").is_none());
        assert_eq!(index.revision(), rev_before + 1);
        index.save(&index_dir).unwrap();

        assert!(index_dir.join("collections/keep").is_dir());
        assert!(!index_dir.join("collections/old").exists());

        let reopened =
            FileIndex::<TestIndexLoader>::open(&index_dir, opts(64), CacheOptions::default())
                .unwrap();
        assert_eq!(reopened.len(), 1);
        assert!(reopened.collection("keep").is_some());
        assert!(reopened.collection("old").is_none());
    });
}

#[test]
fn file_index_collection_replacement_overwrites_stale_segments() {
    let ws = TestDir::new("replace-uid");
    let dir_old = ws.path("data/old");
    let dir_new = ws.path("data/new");
    let old_doc = make_doc("old-1", "old_grp", 1, "stale_segment_payload");
    let new_doc = make_doc("new-1", "new_grp", 99, "fresh_replaced_payload");
    ws.write("data/old/old.json", old_doc.as_bytes());
    ws.write("data/new/new.json", new_doc.as_bytes());
    let index_dir = ws.path("my.index");
    let settings = Settings {
        fields: vec![field("group"), field("score")],
        auto_fts: true,
        ..Default::default()
    };

    runtime().block_on(async {
        let mut index = FileIndex::<TestIndexLoader>::new();
        index
            .build_collection(
                "items",
                TestIndexLoader::new(dir_old, "json", true),
                settings.clone(),
                opts(64),
            )
            .await
            .unwrap();
        index.save(&index_dir).unwrap();
        assert!(
            index_dir
                .join("collections/items/seg_00000001.idx")
                .is_file()
        );

        // Brand-new FileCollection restarts at disk_id = 1 with a distinct collection_uid.
        let replacement = FileCollection::build(
            TestIndexLoader::new(dir_new, "json", true),
            settings,
            opts(64),
        )
        .await
        .unwrap();
        assert!(index.insert_collection("items", replacement).is_some());
        index.save(&index_dir).unwrap();

        let reopened = FileIndex::<TestIndexLoader>::open(
            &index_dir,
            opts(64),
            CacheOptions {
                verify_segment_checksums: true,
                ..CacheOptions::default()
            },
        )
        .unwrap();
        let col = reopened.collection("items").unwrap();
        assert_eq!(
            query_ids_and_bytes(col, Query::default()).await,
            vec![("new-1".into(), new_doc.into_bytes())]
        );
        assert!(
            query_ids_and_bytes(col, Query::parse(r#""stale_segment_payload""#).unwrap())
                .await
                .is_empty()
        );
        assert_eq!(
            query_ids_and_bytes(col, Query::parse(r#"group = "new_grp""#).unwrap())
                .await
                .len(),
            1
        );
    });
}

#[test]
fn file_index_case_insensitive_subdir_collision_safety() {
    let ws = TestDir::new("case-collision");
    let dir_upper = ws.path("data/upper");
    let dir_lower = ws.path("data/lower");
    let doc_upper = make_doc("upper-1", "upper_g", 1, "upper_entries_token");
    let doc_lower = make_doc("lower-1", "lower_g", 2, "lower_entries_token");
    ws.write("data/upper/u.json", doc_upper.as_bytes());
    ws.write("data/lower/l.json", doc_lower.as_bytes());
    let index_dir = ws.path("my.index");
    let settings = Settings {
        fields: vec![field("group")],
        auto_fts: true,
        ..Default::default()
    };

    runtime().block_on(async {
        let mut index = FileIndex::<TestIndexLoader>::new();
        index
            .build_collection(
                "Entries",
                TestIndexLoader::new(dir_upper, "json", true),
                settings.clone(),
                opts(64),
            )
            .await
            .unwrap();
        index
            .build_collection(
                "entries",
                TestIndexLoader::new(dir_lower, "json", true),
                settings,
                opts(64),
            )
            .await
            .unwrap();
        index.save(&index_dir).unwrap();

        let subdirs: Vec<String> = fs::read_dir(index_dir.join("collections"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        let lower_set: HashSet<String> = subdirs.iter().map(|s| s.to_ascii_lowercase()).collect();
        assert_eq!(subdirs.len(), 2);
        assert_eq!(lower_set.len(), 2);

        let reopened =
            FileIndex::<TestIndexLoader>::open(&index_dir, opts(64), CacheOptions::default())
                .unwrap();
        assert_eq!(reopened.len(), 2);
        assert_eq!(
            query_ids_and_bytes(reopened.collection("Entries").unwrap(), Query::default()).await,
            vec![("upper-1".into(), doc_upper.into_bytes())]
        );
        assert_eq!(
            query_ids_and_bytes(reopened.collection("entries").unwrap(), Query::default()).await,
            vec![("lower-1".into(), doc_lower.into_bytes())]
        );
    });
}

#[test]
fn file_index_failed_file_relocates_after_workspace_rename() {
    let root = TestDir::new("failed-reloc");
    let old_ws = root.path("workspace");
    let new_ws = root.path("moved_workspace");
    let old_data = old_ws.join("data");
    let old_index = old_ws.join("my.index");
    let good_doc = make_doc("good-1", "ok", 1, "good_body");
    root.write("workspace/data/good.json", good_doc.as_bytes());
    let old_broken = root.write("workspace/data/broken.json", b"{broken_reloc_token");

    runtime().block_on(async {
        let mut index = FileIndex::<TestIndexLoader>::new();
        index
            .build_collection(
                "docs",
                TestIndexLoader::new(old_data, "json", true),
                Settings {
                    fields: vec![field("group")],
                    auto_fts: true,
                    ..Default::default()
                },
                opts(64),
            )
            .await
            .unwrap();
        assert_eq!(
            index.collection("docs").unwrap().failed_files()[0]
                .path
                .as_ref(),
            old_broken.as_path()
        );
        index.save(&old_index).unwrap();

        fs::rename(&old_ws, &new_ws).unwrap();
        let expected_broken = new_ws.join("data/broken.json");
        let reopened = FileIndex::<TestIndexLoader>::open(
            new_ws.join("my.index"),
            opts(64),
            CacheOptions::default(),
        )
        .unwrap();
        let col = reopened.collection("docs").unwrap();
        assert_eq!(col.failed_files().len(), 1);
        assert_eq!(col.failed_files()[0].path.as_ref(), expected_broken);
        assert_ne!(col.failed_files()[0].path.as_ref(), old_broken);

        let failed_entry = col
            .files()
            .find(|e| e.path.as_ref() == expected_broken)
            .expect("relocated failed file missing from files()");
        assert!(matches!(failed_entry.status, FileStatus::Failed(_)));
        let found = col
            .search_failed("broken_reloc_token", CaseSensitivity::Insensitive)
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path.as_ref(), expected_broken);
    });
}

#[test]
fn standalone_file_collection_open_rejects_file_index_subdir() {
    let ws = TestDir::new("reject-subdir");
    let data = ws.path("data");
    ws.write("data/a.json", make_doc("a-1", "g", 1, "body").as_bytes());
    let index_dir = ws.path("my.index");
    let settings = Settings {
        fields: vec![field("group")],
        auto_fts: true,
        ..Default::default()
    };

    runtime().block_on(async {
        let mut index = FileIndex::<TestIndexLoader>::new();
        index
            .build_collection(
                "items",
                TestIndexLoader::new(data.clone(), "json", true),
                settings.clone(),
                opts(64),
            )
            .await
            .unwrap();
        index.save(&index_dir).unwrap();

        let col_subdir = index_dir.join("collections/items");
        assert!(col_subdir.join("manifest.bin").is_file());
        let res = FileCollection::open(
            TestIndexLoader::new(data, "json", true),
            settings,
            opts(64),
            &col_subdir,
            CacheOptions::default(),
        );
        assert!(matches!(res, Err(OpenError::CorruptCache(_))));
    });
}

#[test]
fn file_index_internal_collection_ids_stay_consistent_across_replace_and_remove() {
    let ws = TestDir::new("collection-ids");
    let a = ws.path("a");
    let b = ws.path("b");
    let c = ws.path("c");
    ws.write("a/1.json", make_doc("a-1", "g", 1, "alpha").as_bytes());
    ws.write("b/1.json", make_doc("b-1", "g", 2, "beta").as_bytes());
    ws.write("c/1.json", make_doc("c-1", "g", 3, "gamma").as_bytes());

    runtime().block_on(async {
        let mut index = FileIndex::<TestIndexLoader>::new();
        index
            .build_collection(
                "alpha",
                TestIndexLoader::new(a.clone(), "json", true),
                Settings::default(),
                opts(64),
            )
            .await
            .unwrap();
        index
            .build_collection(
                "beta",
                TestIndexLoader::new(b, "json", true),
                Settings::default(),
                opts(64),
            )
            .await
            .unwrap();

        let alpha_id = index.collection_id("alpha").unwrap();
        let beta_id = index.collection_id("beta").unwrap();
        assert_ne!(alpha_id, beta_id);
        assert_eq!(index.collection_name(alpha_id), Some("alpha"));
        assert_eq!(index.collection_name(beta_id), Some("beta"));
        assert_eq!(
            index.collection_by_id(alpha_id).unwrap().name(),
            Some("alpha")
        );

        // Replacing an existing collection preserves its internal CollectionId.
        let replacement = FileCollection::build(
            TestIndexLoader::new(a, "json", true),
            Settings::default(),
            opts(64),
        )
        .await
        .unwrap();
        assert!(index.insert_collection("alpha", replacement).is_some());
        assert_eq!(index.collection_id("alpha"), Some(alpha_id));

        // Removing frees the ID and subsequent insertion reuses the dense slot.
        assert!(index.remove_collection("alpha").is_some());
        assert!(index.collection_id("alpha").is_none());
        assert!(index.collection_by_id(alpha_id).is_none());
        assert!(index.collection_name(alpha_id).is_none());

        index
            .build_collection(
                "gamma",
                TestIndexLoader::new(c, "json", true),
                Settings::default(),
                opts(64),
            )
            .await
            .unwrap();
        assert_eq!(index.collection_id("gamma"), Some(alpha_id));
        assert_eq!(index.collection_name(alpha_id), Some("gamma"));
        let names: Vec<_> = index.collections().map(|(n, _)| n).collect();
        assert_eq!(names, ["beta", "gamma"]);
    });
}

#[tokio::test]
async fn file_index_cache_builder_preserves_relations_and_atomicity_on_failure() {
    let ws = TestDir::new("stream-relations");
    let dir = ws.path("cache");
    ws.write("entries/e.json", br#"{"id":"e","score":7}"#);
    ws.write("contents/c.json", br#"{"id":"c","entry_ref":"e"}"#);
    let cancel = crate::CancelSource::new();
    let options = opts(64);
    let builder = || {
        FileIndex::cache_builder(&dir, options, CacheOptions::default(), &cancel.token()).unwrap()
    };
    let loader = |name| TestIndexLoader::new(ws.path(name), "json", true);
    let settings = |field: &str| Settings::default().parse_field(field).unwrap();
    let mut staged = builder();
    staged
        .add_collection("entries", loader("entries"), settings("score"))
        .await
        .unwrap();
    staged
        .add_collection("contents", loader("contents"), settings("entry_ref"))
        .await
        .unwrap();
    let index = staged.finish().unwrap();
    let open =
        || FileIndex::<TestIndexLoader>::open(&dir, options, CacheOptions::default()).unwrap();
    let query = || Query::parse("entry_ref.score = 7").unwrap();
    for index in [index, open()] {
        assert_eq!(index.query("contents", query()).count().await.unwrap(), 1);
    }
    let top = fs::read(dir.join("index.bin")).unwrap();
    let manifest = dir.join("collections/entries/manifest.bin");
    let before = fs::read(&manifest).unwrap();
    ws.write("entries/e.json", br#"{"id":"e","score":9}"#);
    let mut staged = builder();
    staged
        .add_collection("entries", loader("entries"), settings("score"))
        .await
        .unwrap();
    cancel.cancel();
    assert_eq!(
        staged
            .add_collection("contents", loader("contents"), settings("entry_ref"))
            .await
            .err(),
        Some(Error::Cancelled)
    );
    drop(staged);
    for name in ["entries", "contents"] {
        assert!(
            fs::read_dir(dir.join("collections").join(name))
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().starts_with(".build-"))
        );
    }
    assert_eq!(fs::read(manifest).unwrap(), before);
    assert_eq!(fs::read(dir.join("index.bin")).unwrap(), top);
    assert_eq!(open().query("contents", query()).count().await.unwrap(), 1);
}

async fn build_remap_index(ws: &TestDir) -> FileIndex<TestIndexLoader> {
    let mut index = FileIndex::new();
    for name in ["a", "b"] {
        ws.write(
            &format!("{name}/one.json"),
            make_doc(name, "team", 1, "body").as_bytes(),
        );
        index
            .build_collection(
                name,
                TestIndexLoader::new(ws.path(name), "json", true),
                super::persist_tests::base_settings(),
                opts(64),
            )
            .await
            .unwrap();
    }
    assert_eq!(index.len(), 2);
    assert_eq!(index.revision(), 2);
    index
}

#[tokio::test]
async fn index_save_remaps_all_collections_to_mmap() {
    let ws = TestDir::new("remap-index");
    let dir = ws.path("cache");
    let mut index = build_remap_index(&ws).await;
    for pass in 0..2 {
        if pass == 1 {
            ws.write(
                "a/one.json",
                make_doc("changed", "next", 2, "edited").as_bytes(),
            );
            let summary = index.collection_mut("a").unwrap().refresh().await.unwrap();
            assert_eq!(summary.files_updated, 1);
        }
        index.save(&dir).unwrap();
        let opened =
            FileIndex::<TestIndexLoader>::open(&dir, opts(64), CacheOptions::default()).unwrap();
        for (name, col) in index.collections() {
            super::persist_tests::assert_segment_backing(col, true);
            assert_eq!(col.name(), Some(name));
            assert_eq!(col.path_root.as_deref(), Some(ws.path(name).as_path()));
            let query = Query::default();
            let results = query_ids_and_bytes(col, query.clone()).await;
            assert_eq!(
                results,
                query_ids_and_bytes(opened.collection(name).unwrap(), query).await
            );
        }
    }
}

#[tokio::test]
async fn index_save_error_leaves_index_unmodified() {
    let ws = TestDir::new("remap-locked");
    let mut index = build_remap_index(&ws).await;
    let before = index.clone();
    let _lock = super::persist_codec::cache_writer(&ws.0).unwrap();
    assert!(index.save(&ws.0).is_err());
    assert_eq!(
        (index.revision(), index.len()),
        (before.revision(), before.len())
    );
    for (name, col) in before.collections() {
        let current = index.collection(name).unwrap();
        assert!(Arc::ptr_eq(&col.catalog, &current.catalog));
        assert_eq!(
            query_ids_and_bytes(col, Query::default()).await,
            query_ids_and_bytes(current, Query::default()).await
        );
    }
}

#[tokio::test]
async fn late_index_reopen_failure_preserves_earlier_collections_and_heap_timestamp() {
    let ws = TestDir::new("index-reopen-failure");
    let dir = ws.path("cache");
    let mut index = build_remap_index(&ws).await;
    index.save(&dir).unwrap();
    let options = CacheOptions {
        use_mmap: false,
        verify_segment_checksums: true,
    };
    let owned = FileIndex::<TestIndexLoader>::open(&dir, opts(64), options).unwrap();
    index.insert_collection("aa", owned.collection("a").unwrap().clone());
    index.save(&dir).unwrap();
    let heap = index.collection("aa").unwrap();
    assert_eq!(heap.cache_options(), options);
    super::persist_tests::assert_segment_backing(heap, false);
    let persisted = FileIndex::<TestIndexLoader>::open(&dir, opts(64), options).unwrap();
    assert_eq!(
        heap.saved_at(),
        persisted.collection("aa").unwrap().saved_at()
    );
    let before = index.clone();
    // Replace the directory entry atomically so existing mmap readers retain the valid inode.
    let path = dir.join("collections/b/seg_00000001.idx");
    let mut bytes = fs::read(&path).unwrap();
    // Preserve the reusable header and length, but break row decoding during the last reopen.
    let start = super::persist::SEG_HEADER_BYTES;
    bytes[start..start + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    fs::rename(ws.write("bad-segment", &bytes), path).unwrap();
    assert!(matches!(index.save(&dir), Err(Error::Storage(_))));
    for (name, col) in before.collections() {
        let current = index.collection(name).unwrap();
        assert!(Arc::ptr_eq(&col.catalog, &current.catalog));
        assert_eq!(
            query_ids_and_bytes(col, Query::default()).await,
            query_ids_and_bytes(current, Query::default()).await
        );
    }
}
