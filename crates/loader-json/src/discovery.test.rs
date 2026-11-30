//! Tests for portable directory traversal and parallel metadata discovery.
use super::walk_metadata;
use obj_core::ingestion::DiscoveredFile;
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Isolated temporary directory removed automatically on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("obj_discovery_{tag}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(dir.is_dir());
        Self(dir)
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, bytes).unwrap();
        assert!(path.is_file());
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn exts(items: &[&str]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

fn assert_discovered_matches_fs(entries: &[DiscoveredFile], expected: &[&Path]) {
    let mut paths: Vec<&Path> = entries.iter().map(|e| e.path.as_path()).collect();
    paths.sort();
    let mut exp = expected.to_vec();
    exp.sort();
    assert_eq!(paths, exp);
    for entry in entries {
        let meta = fs::metadata(&entry.path).unwrap();
        assert_eq!(entry.version.len, meta.len());
        assert_eq!(entry.version.modified, meta.modified().unwrap());
        assert_eq!(entry.version.created, meta.created().ok());
    }
}

#[test]
fn portable_walk_metadata_respects_recursion_extensions_and_skips_symlinks() {
    let dir = TempDir::new("portable");
    let root_json = dir.write("root.json", br#"{"ok":true}"#);
    let root_rec = dir.write("root.record", br#"{"rec":123456}"#);
    let _ignore_txt = dir.write("ignore.txt", b"not json");
    let child_json = dir.write("sub/child.json", b"");
    let deep_rec = dir.write("sub/deep/leaf.record", b"[1,2,3]");
    let _deep_log = dir.write("sub/deep/skip.log", b"log");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&root_json, dir.0.join("link_file.json")).unwrap();
        std::os::unix::fs::symlink(&dir.0, dir.0.join("sub/cycle_dir")).unwrap();
    }

    let wanted = exts(&["json", "record"]);
    let flat = walk_metadata(dir.0.clone(), &wanted, false).unwrap();
    assert_eq!(flat.len(), 2);
    assert_discovered_matches_fs(&flat, &[root_json.as_path(), root_rec.as_path()]);

    let deep = walk_metadata(dir.0.clone(), &wanted, true).unwrap();
    assert_eq!(deep.len(), 4);
    assert_discovered_matches_fs(
        &deep,
        &[
            root_json.as_path(),
            root_rec.as_path(),
            child_json.as_path(),
            deep_rec.as_path(),
        ],
    );
}

#[test]
fn portable_walk_metadata_parallel_stat_above_threshold() {
    let dir = TempDir::new("parallel");
    let count = 300usize;
    for i in 0..count {
        dir.write(&format!("f{i:04}.json"), format!("{i}").as_bytes());
    }
    let found = walk_metadata(dir.0.clone(), &exts(&["json"]), false).unwrap();
    assert_eq!(found.len(), count);
    for entry in &found {
        let meta = fs::metadata(&entry.path).unwrap();
        assert_eq!(entry.version.len, meta.len());
        assert_eq!(entry.version.modified, meta.modified().unwrap());
    }
}
