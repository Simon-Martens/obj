use super::*;
fn directory() -> PathBuf {
    let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("obj-export-test-{}-{id}", std::process::id()));
    fs::create_dir(&p).unwrap();
    p
}
#[test]
fn atomic_file_writer_commits_and_replaces_existing_file() {
    let dir = directory();
    let target = dir.join("dest");
    fs::write(&target, "old").unwrap();
    let mut w = AtomicFileWriter::create(&target).unwrap();
    w.write_all(b"new").unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"old");
    assert_eq!(w.commit().unwrap(), 3);
    assert_eq!(fs::read(&target).unwrap(), b"new");
    fs::remove_dir_all(dir).unwrap();
}
#[test]
fn atomic_file_writer_drop_cleans_up_temp_file_without_touching_target() {
    let dir = directory();
    let target = dir.join("dest");
    fs::write(&target, "old").unwrap();
    let mut w = AtomicFileWriter::create(&target).unwrap();
    w.write_all(b"incomplete").unwrap();
    drop(w);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    assert_eq!(fs::read(&target).unwrap(), b"old");
    fs::remove_dir_all(dir).unwrap();
}
