//! Exhaustive tests for in-memory tombstones, file removal, query parity, and snapshot isolation.
use super::*;
use crate::{CaseSensitivity, PathStep, Query, Sort, SortDirection};
use serde_json::Value;
use std::{
    cmp::Ordering as CmpOrdering,
    collections::HashSet,
    fs,
    num::NonZeroUsize,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::sync::Notify;

/// Private temporary directory removed on drop, even when an assertion fails.
struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "obj-tombstone-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Specification and expected fields for one JSONL fixture record.
#[derive(Clone, Debug)]
struct FixtureRow {
    id: String,
    file: PathBuf,
    range: Range<u64>,
    json: String,
    group: String,
    score: i64,
    bucket: Option<i64>,
    tag: String,
    body: String,
    sort_note: Option<String>,
    logical_order: usize,
}

/// Multi-file JSONL loader tracking scanned ordinals and paths for tombstone assertions.
struct MultiJsonLoader {
    paths: Vec<PathBuf>,
    path_order: bool,
    scanned_ordinals: Mutex<Vec<u64>>,
    scanned_paths: Mutex<Vec<PathBuf>>,
}

impl MultiJsonLoader {
    fn new(paths: Vec<PathBuf>, path_order: bool) -> Self {
        Self {
            paths,
            path_order,
            scanned_ordinals: Mutex::default(),
            scanned_paths: Mutex::default(),
        }
    }

    fn take_scanned(&self) -> (Vec<u64>, Vec<PathBuf>) {
        let ordinals = std::mem::take(&mut *self.scanned_ordinals.lock().unwrap());
        let paths = std::mem::take(&mut *self.scanned_paths.lock().unwrap());
        (ordinals, paths)
    }
}

/// Emit each newline-delimited JSON object from `input` with exact byte ranges.
fn emit_jsonl_lines(
    input: FileInput<'_>,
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
            .ok_or_else(|| Error::FileSchema("missing string id".into()))?;
        emit(start..end, id, &[], &value)?;
    }
    Ok(())
}

impl FileLoader for MultiJsonLoader {
    type Scratch = crate::TextScratch;

    async fn discover(&self, sender: Discovery) -> Result<(), Error> {
        for chunk in self.paths.chunks(2) {
            sender.send(chunk.to_vec()).await?;
        }
        Ok(())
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
        emit_jsonl_lines(input, emit)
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
        self.scanned_ordinals
            .lock()
            .unwrap()
            .push(query.hit().ordinal);
        self.scanned_paths
            .lock()
            .unwrap()
            .push(query.hit().path.to_path_buf());
        let value: Value =
            serde_json::from_slice(bytes).map_err(|e| Error::Reader(e.to_string()))?;
        query.evaluate(&value, scratch)
    }
}

/// Synchronization gates for pausing selected files during a live build.
#[derive(Default)]
struct BuildGates {
    slow_started: Notify,
    slow_release: Notify,
    failed_started: Notify,
    failed_release: Notify,
}

/// JSONL loader that blocks two designated files so tests can snapshot mid-build.
struct GatedJsonLoader {
    paths: Vec<PathBuf>,
    gates: Arc<BuildGates>,
}

impl FileLoader for GatedJsonLoader {
    type Scratch = crate::TextScratch;

    async fn discover(&self, sender: Discovery) -> Result<(), Error> {
        for path in &self.paths {
            sender.send(vec![path.clone()]).await?;
        }
        Ok(())
    }

    async fn records(
        &self,
        input: FileInput<'_>,
        _: &mut crate::TextScratch,
        emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        let name = input.path.file_name().and_then(|n| n.to_str());
        if name == Some("slow.jsonl") {
            self.gates.slow_started.notify_one();
            self.gates.slow_release.notified().await;
        } else if name == Some("slow_broken.jsonl") {
            self.gates.failed_started.notify_one();
            self.gates.failed_release.notified().await;
        }
        emit_jsonl_lines(input, emit)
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

/// Multi-file parity fixture holding the built collection and row oracle.
struct ParityFixture {
    _dir: TestDir,
    rows: Vec<FixtureRow>,
    col: FileCollection<MultiJsonLoader>,
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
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

fn file_entry<L: FileLoader>(col: &FileCollection<L>, path: &Path) -> Option<FileEntry> {
    col.files().find(|entry| entry.path.as_ref() == path)
}

fn make_row_json(
    id: &str,
    group: &str,
    score: i64,
    bucket: Option<i64>,
    tag: &str,
    body: &str,
    sort_note: Option<&str>,
) -> String {
    let mut map = serde_json::Map::new();
    map.insert("id".into(), Value::String(id.into()));
    map.insert("group".into(), Value::String(group.into()));
    map.insert("score".into(), Value::from(score));
    if let Some(value) = bucket {
        map.insert("bucket".into(), Value::from(value));
    }
    map.insert("tag".into(), Value::String(tag.into()));
    map.insert("body".into(), Value::String(body.into()));
    if let Some(note) = sort_note {
        map.insert("sort_note".into(), Value::String(note.into()));
    }
    Value::Object(map).to_string()
}

fn write_simple_file(dir: &TestDir, name: &str, ids: &[&str]) -> (PathBuf, Vec<Range<u64>>) {
    let mut content = String::new();
    let mut ranges = Vec::with_capacity(ids.len());
    for (index, id) in ids.iter().enumerate() {
        if index > 0 {
            content.push('\n');
        }
        let start = content.len() as u64;
        let line = make_row_json(id, "g", index as i64, Some(0), "t", "body", Some("n"));
        content.push_str(&line);
        ranges.push(start..content.len() as u64);
    }
    (dir.write(name, content.as_bytes()), ranges)
}

fn build_parity_rows(
    dir: &TestDir,
    file_sizes: &[usize],
    path_order: bool,
) -> (Vec<PathBuf>, Vec<FixtureRow>) {
    let mut paths = Vec::with_capacity(file_sizes.len());
    let mut rows = Vec::new();
    let mut global = 0usize;
    for (file_idx, &count) in file_sizes.iter().enumerate() {
        let name = format!("f{file_idx:02}.jsonl");
        let mut content = String::new();
        let file_path = dir.0.join(&name);
        for local in 0..count {
            if local > 0 {
                content.push('\n');
            }
            let start = content.len() as u64;
            let row = build_fixture_row(global, &file_path, start);
            content.push_str(&row.json);
            rows.push(row);
            global += 1;
        }
        fs::write(&file_path, content.as_bytes()).unwrap();
        paths.push(file_path);
    }
    if path_order {
        paths.reverse();
    }
    (paths, rows)
}

fn build_fixture_row(index: usize, file: &Path, start: u64) -> FixtureRow {
    let id = if matches!(index, 10 | 75 | 140) {
        "dup-tag".to_owned()
    } else {
        format!("rec-{index:03}")
    };
    let group = if index % 13 == 1 {
        "sparse"
    } else if index % 16 == 3 {
        "certain"
    } else if index.is_multiple_of(2) {
        "alpha"
    } else {
        "beta"
    };
    let score = index as i64;
    let bucket = (!index.is_multiple_of(17)).then_some((index % 7) as i64);
    let tag = if index.is_multiple_of(5) {
        "keep"
    } else if index % 11 == 2 {
        "maybe"
    } else {
        "other"
    };
    let body = if index.is_multiple_of(4) {
        "has needle token"
    } else if index % 4 == 2 {
        // Contains every adjacent and skip-one gram of "needle" without matching it.
        "neeZeedZedlZdle"
    } else {
        "plain haystack"
    };
    let sort_note = (!index.is_multiple_of(19)).then(|| format!("k{:03}", (index * 37) % 160));
    let json = make_row_json(&id, group, score, bucket, tag, body, sort_note.as_deref());
    let end = start + json.len() as u64;
    FixtureRow {
        id,
        file: file.to_path_buf(),
        range: start..end,
        json,
        group: group.to_owned(),
        score,
        bucket,
        tag: tag.to_owned(),
        body: body.to_owned(),
        sort_note,
        logical_order: index,
    }
}

fn delete_segment_boundaries(
    col: &mut FileCollection<MultiJsonLoader>,
    rows: &[FixtureRow],
    deleted: &mut HashSet<usize>,
) {
    let segment_counts: Vec<u32> = col.segments.iter().map(|s| s.count()).collect();
    for (segment, count) in segment_counts.into_iter().enumerate() {
        assert!(count > 0);
        for slot in [0, count / 2, count - 1] {
            let handle = RecordHandle { segment, slot };
            if let Some(hit) = col.catalog().resolve(handle) {
                let idx = rows
                    .iter()
                    .position(|r| r.file == hit.path && r.range == hit.range)
                    .unwrap();
                assert!(col.delete_handle(handle));
                deleted.insert(idx);
            }
        }
    }
}

async fn build_parity_fixture(
    settings: Settings,
    path_order: bool,
) -> (ParityFixture, HashSet<usize>) {
    let dir = TestDir::new();
    // File 1 spans records 30..70, crossing the 64-record segment boundary.
    let sizes = [30, 40, 30, 30, 30];
    let (paths, rows) = build_parity_rows(&dir, &sizes, path_order);
    let loader = MultiJsonLoader::new(paths, path_order);
    let mut col = FileCollection::build(loader, settings, opts(1, Some(64)))
        .await
        .unwrap();
    assert!(col.segments.len() >= 3);
    assert_eq!(col.catalog().len(), 160);
    let mut deleted = HashSet::new();
    // Delete duplicate ID across segments via delete_by_id.
    assert_eq!(col.delete_by_id("dup-tag"), 3);
    deleted.extend([10, 75, 140]);
    // Remove file 1 (records 30..70) via remove_file.
    let file_one = dir.0.join("f01.jsonl");
    assert_eq!(col.remove_file(&file_one), Some(40));
    deleted.extend(30..70);
    // Delete start, middle, and end slots of every segment via delete_handle.
    delete_segment_boundaries(&mut col, &rows, &mut deleted);
    assert_eq!(col.deleted_records(), deleted.len() as u64);
    assert_eq!(col.catalog().len(), 160 - deleted.len());
    (
        ParityFixture {
            _dir: dir,
            rows,
            col,
        },
        deleted,
    )
}

fn live_rows<'a>(rows: &'a [FixtureRow], deleted: &HashSet<usize>) -> Vec<&'a FixtureRow> {
    rows.iter()
        .enumerate()
        .filter(|(idx, _)| !deleted.contains(idx))
        .map(|(_, row)| row)
        .collect()
}

fn compare_optional<T: Ord>(left: Option<&T>, right: Option<&T>, desc: bool) -> CmpOrdering {
    match (left, right) {
        (Some(a), Some(b)) => {
            if desc {
                b.cmp(a)
            } else {
                a.cmp(b)
            }
        }
        (Some(_), None) => CmpOrdering::Less,
        (None, Some(_)) => CmpOrdering::Greater,
        (None, None) => CmpOrdering::Equal,
    }
}

async fn assert_query_parity(
    col: &FileCollection<MultiJsonLoader>,
    query: Query<'static>,
    delivery: FileDelivery,
    expected_all: &[&FixtureRow],
) -> FileQuerySummary {
    let start = (query.offset as usize).min(expected_all.len());
    let limit = query.limit.map_or(expected_all.len(), |l| l as usize);
    let expected_page = &expected_all[start..(start + limit).min(expected_all.len())];
    let mut actual_ids = Vec::new();
    let mut actual_bytes = Vec::new();
    let summary = col
        .query(query)
        .delivery(delivery)
        .for_each(|result| {
            actual_ids.push(result.hit.id.to_owned());
            if let Some(payload) = result.payload {
                actual_bytes.push(payload.to_vec());
            } else {
                assert_eq!(delivery, FileDelivery::Locator);
            }
        })
        .await
        .unwrap();
    assert_eq!(summary.total, expected_all.len() as u64);
    assert_eq!(summary.emitted, expected_page.len() as u64);
    assert_eq!(summary.revision, col.revision());
    let expected_ids: Vec<_> = expected_page.iter().map(|r| r.id.clone()).collect();
    assert_eq!(actual_ids, expected_ids);
    if delivery == FileDelivery::Bytes {
        let expected_bytes: Vec<_> = expected_page
            .iter()
            .map(|r| r.json.as_bytes().to_vec())
            .collect();
        assert_eq!(actual_bytes, expected_bytes);
    }
    summary
}

#[test]
fn tombstones_unit_mark_range_and_deleted_in_range_across_segments() {
    let mut ranges = Vec::new();
    segmentation::append(&mut ranges, 64).unwrap();
    segmentation::append(&mut ranges, 64).unwrap();
    segmentation::append(&mut ranges, 22).unwrap();
    let mut tombstones = tombstones::Tombstones::new(ranges.len());
    assert!(tombstones.is_empty());
    assert_eq!(tombstones.mark_range(&ranges, 10..10), 0);
    assert_eq!(tombstones.mark_range(&ranges, 60..130), 70);
    assert_eq!(tombstones.deleted_count(), 70);
    assert_eq!(tombstones.deleted_in_range(&ranges, 0..64), 4);
    assert_eq!(tombstones.deleted_in_range(&ranges, 64..128), 64);
    assert_eq!(tombstones.deleted_in_range(&ranges, 128..150), 2);
    // Overlapping mark_range counts only newly deleted slots.
    assert_eq!(tombstones.mark_range(&ranges, 58..132), 4);
    assert_eq!(tombstones.deleted_count(), 74);
    tombstones.push_segment();
    assert_eq!(tombstones.per_segment().len(), 4);
    assert!(tombstones.segment(3).is_empty());
}

fn assert_invalid_handles_rejected<L: FileLoader>(col: &mut FileCollection<L>) {
    let rev = col.revision();
    let deleted = col.deleted_records();
    let invalid = [
        RecordHandle {
            segment: col.segments.len(),
            slot: 0,
        },
        RecordHandle {
            segment: usize::MAX,
            slot: 0,
        },
        RecordHandle {
            segment: 0,
            slot: col.segments[0].count(),
        },
        RecordHandle {
            segment: 0,
            slot: u32::MAX,
        },
    ];
    for bad in invalid {
        assert!(!col.delete_handle(bad));
    }
    assert_eq!(col.deleted_records(), deleted);
    assert_eq!(col.revision(), rev);
}

#[test]
fn delete_handle_updates_counts_revision_lookups_and_is_idempotent() {
    let dir = TestDir::new();
    let (file_a, ranges_a) = write_simple_file(&dir, "a.jsonl", &["a0", "a1", "a2"]);
    let (file_b, ranges_b) = write_simple_file(&dir, "b.jsonl", &["b0", "b1"]);
    runtime().block_on(async {
        let loader = MultiJsonLoader::new(vec![file_a.clone(), file_b.clone()], false);
        let mut col = FileCollection::build(loader, Settings::default(), opts(1, None))
            .await
            .unwrap();
        let rev0 = col.revision();
        let handle = col.catalog().metadata("a1")[0].handle;
        assert!(col.delete_handle(handle));
        assert_eq!(col.deleted_records(), 1);
        assert_eq!(col.catalog().deleted_len(), 1);
        assert_eq!(col.catalog().len(), 4);
        assert_eq!(col.revision(), rev0 + 1);
        assert!(col.catalog().resolve(handle).is_none());
        assert_eq!(
            col.catalog()
                .record_ids(&file_a, ranges_a[1].clone())
                .first()
                .copied(),
            None
        );
        assert!(col.catalog().metadata("a1").is_empty());
        assert!(matches!(
            file_entry(&col, &file_a).unwrap().status,
            FileStatus::Indexed(2)
        ));
        assert!(matches!(
            file_entry(&col, &file_b).unwrap().status,
            FileStatus::Indexed(2)
        ));
        // Idempotent repeat delete and out-of-range handles leave state untouched.
        assert!(!col.delete_handle(handle));
        assert_invalid_handles_rejected(&mut col);
        assert_eq!(
            col.catalog()
                .record_ids(&file_a, ranges_a[0].clone())
                .first()
                .copied(),
            Some("a0")
        );
        assert_eq!(
            col.catalog()
                .record_ids(&file_b, ranges_b[1].clone())
                .first()
                .copied(),
            Some("b1")
        );
        // Deleting the last two records of file_a leaves Indexed(0) until remove_file.
        let h0 = col.catalog().metadata("a0")[0].handle;
        let h2 = col.catalog().metadata("a2")[0].handle;
        assert!(col.delete_handle(h0));
        assert!(col.delete_handle(h2));
        assert!(matches!(
            file_entry(&col, &file_a).unwrap().status,
            FileStatus::Indexed(0)
        ));
        assert_eq!(col.remove_file(&file_a), Some(0));
        assert!(file_entry(&col, &file_a).is_none());
    });
}

#[test]
fn delete_by_id_handles_unique_duplicate_multi_segment_partial_and_missing_ids() {
    let dir = TestDir::new();
    let ids_a: Vec<String> = (0..40)
        .map(|i| match i {
            5 | 35 => "dup".into(),
            10 => "partial".into(),
            20 => "unique".into(),
            _ => format!("a-{i}"),
        })
        .collect();
    let ids_b: Vec<String> = (0..40)
        .map(|i| match i {
            30 => "dup".into(),
            15 | 32 => "partial".into(),
            _ => format!("b-{i}"),
        })
        .collect();
    let refs_a: Vec<&str> = ids_a.iter().map(String::as_str).collect();
    let refs_b: Vec<&str> = ids_b.iter().map(String::as_str).collect();
    let (file_a, _) = write_simple_file(&dir, "a.jsonl", &refs_a);
    let (file_b, _) = write_simple_file(&dir, "b.jsonl", &refs_b);
    runtime().block_on(async {
        let loader = MultiJsonLoader::new(vec![file_a.clone(), file_b.clone()], false);
        let mut col = FileCollection::build(loader, Settings::default(), opts(1, Some(64)))
            .await
            .unwrap();
        assert_eq!(col.segments.len(), 2);
        let dup_hits: Vec<_> = col
            .catalog()
            .metadata("dup")
            .into_iter()
            .map(|h| (h.handle, h.path.into_owned(), h.range))
            .collect();
        assert_eq!(dup_hits.len(), 3);
        let dup_files: HashSet<_> = dup_hits.iter().map(|(_, p, _)| p.clone()).collect();
        let dup_segs: HashSet<_> = dup_hits.iter().map(|(h, _, _)| h.segment).collect();
        assert_eq!(dup_files.len(), 2);
        assert_eq!(dup_segs.len(), 2);
        let rev0 = col.revision();
        assert_eq!(col.delete_by_id("dup"), 3);
        assert_eq!(col.revision(), rev0 + 1);
        assert_eq!(col.deleted_records(), 3);
        assert!(col.catalog().metadata("dup").is_empty());
        for (handle, path, range) in dup_hits {
            assert!(col.catalog().resolve(handle).is_none());
            assert_eq!(
                col.catalog().record_ids(&path, range).first().copied(),
                None
            );
        }
        assert_eq!(col.delete_by_id("dup"), 0);
        assert_eq!(col.delete_by_id("missing-id"), 0);
        assert_eq!(col.revision(), rev0 + 1);
        assert_eq!(col.delete_by_id("unique"), 1);
        assert!(col.catalog().metadata("unique").is_empty());
        assert_eq!(col.delete_by_id("unique"), 0);
        // Pre-deleting one slot of "partial" leaves only 2 newly deleted.
        let one_partial = col.catalog().metadata("partial")[0].handle;
        assert!(col.delete_handle(one_partial));
        assert_eq!(col.delete_by_id("partial"), 2);
        assert!(col.catalog().metadata("partial").is_empty());
    });
}

#[test]
fn remove_file_handles_single_multi_record_and_multi_segment_files() {
    let dir = TestDir::new();
    let single_ids = ["s0"];
    let multi_ids: Vec<String> = (0..10).map(|i| format!("m{i}")).collect();
    let large_ids: Vec<String> = (0..150).map(|i| format!("l{i}")).collect();
    let tail_ids = ["t0", "t1", "t2"];
    let multi_refs: Vec<&str> = multi_ids.iter().map(String::as_str).collect();
    let large_refs: Vec<&str> = large_ids.iter().map(String::as_str).collect();
    let (single, single_r) = write_simple_file(&dir, "single.jsonl", &single_ids);
    let (multi, _) = write_simple_file(&dir, "multi.jsonl", &multi_refs);
    let (large, large_r) = write_simple_file(&dir, "large.jsonl", &large_refs);
    let (tail, _) = write_simple_file(&dir, "tail.jsonl", &tail_ids);
    runtime().block_on(async {
        let loader = MultiJsonLoader::new(
            vec![single.clone(), multi.clone(), large.clone(), tail.clone()],
            false,
        );
        let mut col = FileCollection::build(loader, Settings::default(), opts(1, Some(64)))
            .await
            .unwrap();
        let large_handles: Vec<_> = large_ids
            .iter()
            .map(|id| col.catalog().metadata(id)[0].handle)
            .collect();
        let large_segs: HashSet<_> = large_handles.iter().map(|h| h.segment).collect();
        assert!(large_segs.len() >= 3);
        // Single-record file.
        assert_eq!(col.remove_file(&single), Some(1));
        assert!(file_entry(&col, &single).is_none());
        assert_eq!(
            col.catalog()
                .record_ids(&single, single_r[0].clone())
                .first()
                .copied(),
            None
        );
        let rev_after_single = col.revision();
        assert_eq!(col.remove_file(&single), None);
        assert_eq!(col.revision(), rev_after_single);
        // Multi-record file with 2 pre-deleted records returns remaining 8.
        let m0 = col.catalog().metadata("m0")[0].handle;
        let m9 = col.catalog().metadata("m9")[0].handle;
        assert!(col.delete_handle(m0));
        assert!(col.delete_handle(m9));
        assert_eq!(col.remove_file(&multi), Some(8));
        assert!(file_entry(&col, &multi).is_none());
        assert_eq!(col.remove_file(&multi), None);
        // Multi-segment file (150 records across >= 3 segments).
        assert_eq!(col.remove_file(&large), Some(150));
        assert!(file_entry(&col, &large).is_none());
        assert_eq!(col.remove_file(&large), None);
        for (handle, range) in large_handles.into_iter().zip(large_r) {
            assert!(col.catalog().resolve(handle).is_none());
            assert_eq!(
                col.catalog().record_ids(&large, range).first().copied(),
                None
            );
        }
        // Unknown path returns None and leaves revision unchanged.
        let rev_now = col.revision();
        assert_eq!(col.remove_file(dir.0.join("unknown.jsonl")), None);
        assert_eq!(col.revision(), rev_now);
        assert_eq!(col.catalog().len(), 3);
        assert!(file_entry(&col, &tail).is_some());
    });
}

#[test]
fn remove_file_handles_empty_indexed_and_failed_files() {
    let dir = TestDir::new();
    let (good, _) = write_simple_file(&dir, "good.jsonl", &["g0", "g1"]);
    let empty = dir.write("empty.jsonl", b"");
    let broken = dir.write("broken.jsonl", b"{not valid json");
    runtime().block_on(async {
        let loader = MultiJsonLoader::new(vec![good.clone(), empty.clone(), broken.clone()], false);
        let mut col = FileCollection::build(
            loader,
            Settings::default(),
            BuildOptions {
                index_failed_as_raw_text: false,
                ..opts(1, None)
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            file_entry(&col, &empty).unwrap().status,
            FileStatus::Indexed(0)
        ));
        assert!(matches!(
            file_entry(&col, &broken).unwrap().status,
            FileStatus::Failed(_)
        ));
        assert_eq!(col.failed_files().len(), 1);
        // Remove empty indexed file.
        let rev0 = col.revision();
        assert_eq!(col.remove_file(&empty), Some(0));
        assert_eq!(col.revision(), rev0 + 1);
        assert!(file_entry(&col, &empty).is_none());
        assert_eq!(col.remove_file(&empty), None);
        assert_eq!(col.revision(), rev0 + 1);
        // Remove failed file.
        assert_eq!(col.remove_file(&broken), Some(0));
        assert_eq!(col.revision(), rev0 + 2);
        assert!(col.failed_files().is_empty());
        assert!(file_entry(&col, &broken).is_none());
        assert!(
            col.search_failed("valid", CaseSensitivity::Insensitive)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(col.remove_file(&broken), None);
        assert_eq!(col.revision(), rev0 + 2);
        assert_eq!(col.catalog().len(), 2);
        assert_eq!(col.deleted_records(), 0);
    });
}

#[test]
fn remove_file_early_preserves_metadata_and_delete_by_id_at_collection_tail() {
    let dir = TestDir::new();
    let early_ids: Vec<String> = (0..80).map(|i| format!("early-{i}")).collect();
    let late_ids: Vec<String> = (0..20).map(|i| format!("late-{i}")).collect();
    let early_refs: Vec<&str> = early_ids.iter().map(String::as_str).collect();
    let late_refs: Vec<&str> = late_ids.iter().map(String::as_str).collect();
    let (early, _) = write_simple_file(&dir, "early.jsonl", &early_refs);
    let (late, late_ranges) = write_simple_file(&dir, "late.jsonl", &late_refs);
    runtime().block_on(async {
        let loader = MultiJsonLoader::new(vec![early.clone(), late.clone()], false);
        let mut col = FileCollection::build(loader, Settings::default(), opts(1, Some(64)))
            .await
            .unwrap();
        assert_eq!(col.remove_file(&early), Some(80));
        // Physical ordinals 80..100 are strictly >= live catalog().len() == 20.
        assert_eq!(col.catalog().len(), 20);
        assert_eq!(col.catalog().physical_len(), 100);
        for (idx, id) in late_ids.iter().enumerate() {
            let [hit]: [_; 1] = col.catalog().metadata(id).try_into().unwrap();
            assert_eq!(hit.id, id);
            assert_eq!(hit.path, late.as_path());
            assert_eq!(hit.range, late_ranges[idx]);
            assert_eq!(col.catalog().resolve(hit.handle).unwrap().id, id);
        }
        assert_eq!(col.delete_by_id("late-19"), 1);
        assert!(col.catalog().metadata("late-19").is_empty());
        assert_eq!(col.catalog().len(), 19);
    });
}

fn parity_settings() -> Settings {
    Settings {
        fields: vec![field("group"), field("score"), field("bucket")],
        auto_fts: true,
        ..Default::default()
    }
}

#[test]
fn query_parity_indexed_filters_and_input_order_dense_and_sparse() {
    runtime().block_on(async {
        for path_order in [false, true] {
            let (fixture, deleted) = build_parity_fixture(parity_settings(), path_order).await;
            let live = live_rows(&fixture.rows, &deleted);
            let dense_threshold = fixture.col.catalog().physical_len().div_ceil(8);
            // Dense InputOrder: Query::default() and range score >= 20 && score < 140.
            assert!(live.len() >= dense_threshold);
            let dense_q = Query {
                offset: 7,
                limit: Some(15),
                ..Query::default()
            };
            let summary =
                assert_query_parity(&fixture.col, dense_q, FileDelivery::Bytes, &live).await;
            assert!(summary.delivery_files_opened > 0);
            assert_eq!(summary.payload_bytes_reused, 0);
            assert_eq!(summary.candidates_scanned, 0);

            let range_expected: Vec<_> = live
                .iter()
                .copied()
                .filter(|r| r.score >= 20 && r.score < 140)
                .collect();
            assert!(range_expected.len() >= dense_threshold);
            let mut range_q = Query::parse("score >= 20 && score < 140").unwrap();
            range_q.offset = 3;
            range_q.limit = Some(20);
            assert_query_parity(
                &fixture.col,
                range_q,
                FileDelivery::Locator,
                &range_expected,
            )
            .await;

            // Sparse InputOrder: group = "sparse" and high score range.
            let sparse_expected: Vec<_> = live
                .iter()
                .copied()
                .filter(|r| r.group == "sparse")
                .collect();
            assert!(!sparse_expected.is_empty() && sparse_expected.len() < dense_threshold);
            let mut sparse_q = Query::parse(r#"group = "sparse""#).unwrap();
            sparse_q.offset = 1;
            sparse_q.limit = Some(4);
            assert_query_parity(
                &fixture.col,
                sparse_q,
                FileDelivery::Bytes,
                &sparse_expected,
            )
            .await;

            let high_expected: Vec<_> = live.iter().copied().filter(|r| r.score >= 145).collect();
            assert!(!high_expected.is_empty() && high_expected.len() < dense_threshold);
            let high_q = Query::parse("score >= 145").unwrap();
            assert_query_parity(&fixture.col, high_q, FileDelivery::Locator, &high_expected).await;
        }
    });
}

#[test]
fn query_parity_fts_and_unindexed_skip_tombstones_and_deleted_disk_files() {
    runtime().block_on(async {
        let (mut fixture, mut deleted) = build_parity_fixture(parity_settings(), false).await;
        // Also delete every record of f04.jsonl individually via delete_handle.
        let file_one = fixture._dir.0.join("f01.jsonl");
        let file_four = fixture._dir.0.join("f04.jsonl");
        for (idx, row) in fixture.rows.iter().enumerate() {
            if row.file == file_four && !deleted.contains(&idx) {
                let handle = fixture.col.catalog().metadata(&row.id)[0].handle;
                assert!(fixture.col.delete_handle(handle));
                deleted.insert(idx);
            }
        }
        // Corrupt the removed file and delete the handle-emptied file on disk.
        fs::write(&file_one, b"CORRUPTED ON DISK").unwrap();
        fs::remove_file(&file_four).unwrap();
        let live = live_rows(&fixture.rows, &deleted);
        let fts_expected: Vec<_> = live
            .iter()
            .copied()
            .filter(|r| r.body.contains("needle"))
            .collect();
        let fts_candidates = live
            .iter()
            .filter(|r| r.body.contains("needle") || r.body.contains("neeZeed"))
            .count();
        assert!(!fts_expected.is_empty());
        assert!(fts_candidates > fts_expected.len());
        let mut fts_q = Query::parse(r#""needle""#).unwrap();
        fts_q.offset = 2;
        fts_q.limit = Some(5);
        let fts_summary =
            assert_query_parity(&fixture.col, fts_q, FileDelivery::Bytes, &fts_expected).await;
        let (scanned_ords, scanned_paths) = fixture.col.loader.take_scanned();
        assert_eq!(fts_summary.candidates_scanned, fts_candidates as u64);
        assert_eq!(fts_summary.delivery_files_opened, 0);
        assert_eq!(fts_summary.payload_bytes_read, 0);
        assert!(fts_summary.payload_bytes_reused > 0);
        for ord in scanned_ords {
            assert!(!deleted.contains(&(ord as usize)));
        }
        assert!(
            scanned_paths
                .iter()
                .all(|p| p != &file_one && p != &file_four)
        );
        // Whole-record candidates for this field exclude the live rows without "keep".
        let tag_expected: Vec<_> = live.iter().copied().filter(|r| r.tag == "keep").collect();
        let tag_q = Query::parse(r#"tag = "keep""#).unwrap();
        let tag_summary =
            assert_query_parity(&fixture.col, tag_q, FileDelivery::Bytes, &tag_expected).await;
        let (tag_ords, tag_paths) = fixture.col.loader.take_scanned();
        assert_eq!(tag_summary.candidates_scanned, tag_expected.len() as u64);
        assert!(tag_ords.iter().all(|&o| !deleted.contains(&(o as usize))));
        assert!(tag_paths.iter().all(|p| p != &file_one && p != &file_four));
    });
}

fn sort_by_note<'a>(rows: &[&'a FixtureRow], desc: bool) -> Vec<&'a FixtureRow> {
    let mut sorted = rows.to_vec();
    sorted.sort_by(|a, b| {
        compare_optional(a.sort_note.as_ref(), b.sort_note.as_ref(), desc)
            .then_with(|| a.logical_order.cmp(&b.logical_order))
    });
    sorted
}

#[test]
fn query_parity_indexed_and_computed_sorts_with_tombstones() {
    runtime().block_on(async {
        let (fixture, deleted) = build_parity_fixture(parity_settings(), true).await;
        fs::write(fixture._dir.0.join("f01.jsonl"), b"CORRUPTED").unwrap();
        let live = live_rows(&fixture.rows, &deleted);
        let alpha: Vec<_> = live
            .iter()
            .copied()
            .filter(|r| r.group == "alpha")
            .collect();
        for direction in [SortDirection::Ascending, SortDirection::Descending] {
            let desc = direction == SortDirection::Descending;
            // Indexed sort on `bucket` (ties across segments + missing keys).
            let mut by_bucket = live.clone();
            by_bucket.sort_by(|a, b| {
                compare_optional(a.bucket.as_ref(), b.bucket.as_ref(), desc)
                    .then_with(|| a.logical_order.cmp(&b.logical_order))
            });
            let idx_q = Query {
                sort: vec![Sort {
                    collation: None,
                    path: field("bucket").into(),
                    direction,
                }],
                offset: 10,
                limit: Some(12),
                ..Query::default()
            };
            let idx_summary =
                assert_query_parity(&fixture.col, idx_q, FileDelivery::Bytes, &by_bucket).await;
            assert_eq!(idx_summary.candidates_scanned, 0);
            assert!(idx_summary.delivery_files_opened > 0);
            // Computed sort on `sort_note` (unindexed, missing keys) with indexed filter.
            let by_note = sort_by_note(&alpha, desc);
            let mut comp_q = Query::parse(r#"group = "alpha""#).unwrap();
            comp_q.sort = vec![Sort {
                collation: None,
                path: field("sort_note").into(),
                direction,
            }];
            comp_q.offset = 4;
            comp_q.limit = Some(6);
            let comp_summary =
                assert_query_parity(&fixture.col, comp_q, FileDelivery::Bytes, &by_note).await;
            assert_eq!(comp_summary.candidates_scanned, alpha.len() as u64);
            assert_eq!(comp_summary.delivery_files_opened, 0);
            assert_eq!(comp_summary.payload_bytes_read, 0);
            assert!(comp_summary.payload_bytes_reused > 0);
        }
    });
}

#[test]
fn computed_sort_deferred_path_respects_tombstones() {
    runtime().block_on(async {
        let settings = Settings {
            fields: vec![field("group")],
            auto_fts: false,
            ..Default::default()
        };
        let (fixture, deleted) = build_parity_fixture(settings, false).await;
        // Corrupt the removed file on disk to prove deferred scan never reopens it.
        fs::write(fixture._dir.0.join("f01.jsonl"), b"CORRUPTED").unwrap();
        let live = live_rows(&fixture.rows, &deleted);
        let certain_count = live.iter().filter(|r| r.group == "certain").count();
        let pending_count = live.len() - certain_count;
        let expected_base: Vec<_> = live
            .iter()
            .copied()
            .filter(|r| r.group == "certain" || r.tag == "maybe")
            .collect();
        // Confirm tombstones exist in both the certain and pending subsets.
        assert!(deleted.iter().any(|&i| fixture.rows[i].group == "certain"));
        assert!(deleted.iter().any(|&i| fixture.rows[i].tag == "maybe"));
        assert!(certain_count > 0 && expected_base.len() > certain_count);
        assert!(certain_count + pending_count > expected_base.len());
        // Case A: certain <= offset < final total -> second scan fires for live certain hits only.
        for direction in [SortDirection::Ascending, SortDirection::Descending] {
            let expected = sort_by_note(&expected_base, direction == SortDirection::Descending);
            let mut query = Query::parse(r#"group = "certain" || tag = "maybe""#).unwrap();
            query.sort = vec![Sort {
                collation: None,
                path: field("sort_note").into(),
                direction,
            }];
            query.offset = certain_count as u64;
            query.limit = Some(4);
            let summary =
                assert_query_parity(&fixture.col, query, FileDelivery::Bytes, &expected).await;
            let (scanned, _) = fixture.col.loader.take_scanned();
            assert_eq!(summary.candidates_scanned, live.len() as u64);
            assert_eq!(summary.delivery_files_opened, 0);
            assert!(summary.payload_bytes_reused > 0);
            assert!(scanned.iter().all(|&o| !deleted.contains(&(o as usize))));
        }
        // Case B: certain <= offset and final total <= offset < certain + pending -> deferred skipped.
        let mut skip_q = Query::parse(r#"group = "certain" || tag = "maybe""#).unwrap();
        skip_q.sort = vec![Sort {
            collation: None,
            path: field("sort_note").into(),
            direction: SortDirection::Ascending,
        }];
        skip_q.offset = expected_base.len() as u64;
        skip_q.limit = Some(4);
        let summary =
            assert_query_parity(&fixture.col, skip_q, FileDelivery::Bytes, &expected_base).await;
        let (scanned, _) = fixture.col.loader.take_scanned();
        assert_eq!(summary.emitted, 0);
        assert_eq!(summary.first_hit_ns, None);
        assert_eq!(summary.candidates_scanned, pending_count as u64);
        assert!(scanned.iter().all(|&o| !deleted.contains(&(o as usize))));
    });
}

#[test]
fn cloned_snapshot_is_isolated_from_deletions_and_file_removals() {
    let dir = TestDir::new();
    let (file_a, ranges_a) = write_simple_file(&dir, "a.jsonl", &["a0", "dup", "a2"]);
    let (file_b, _) = write_simple_file(&dir, "b.jsonl", &["dup", "b1"]);
    let broken = dir.write("broken.jsonl", b"{broken");
    runtime().block_on(async {
        let loader =
            MultiJsonLoader::new(vec![file_a.clone(), file_b.clone(), broken.clone()], false);
        let mut col = FileCollection::build(loader, Settings::default(), opts(1, None))
            .await
            .unwrap();
        let mut snap = col.clone();
        let snap_rev = snap.revision();
        let handle_a0 = col.catalog().metadata("a0")[0].handle;
        let handle_b1 = col.catalog().metadata("b1")[0].handle;
        assert!(col.delete_handle(handle_a0));
        assert_eq!(col.delete_by_id("dup"), 2);
        assert_eq!(col.remove_file(&file_a), Some(1));
        assert_eq!(col.remove_file(&broken), Some(1));
        // Original clone sees every record, file, and failure untouched.
        assert_eq!(snap.revision(), snap_rev);
        assert!(col.revision() > snap_rev);
        assert_eq!(snap.deleted_records(), 0);
        assert_eq!(snap.catalog().deleted_len(), 0);
        assert_eq!(snap.catalog().len(), 6);
        assert_eq!(snap.files().count(), 3);
        assert_eq!(snap.failed_files().len(), 1);
        assert_eq!(snap.catalog().metadata("dup").len(), 2);
        assert!(snap.catalog().resolve(handle_a0).is_some());
        assert_eq!(
            snap.catalog()
                .record_ids(&file_a, ranges_a[0].clone())
                .first()
                .copied(),
            Some("a0")
        );
        let snap_summary = snap
            .query(Query::default())
            .delivery(FileDelivery::Bytes)
            .for_each(|_| {})
            .await
            .unwrap();
        assert_eq!((snap_summary.total, snap_summary.raw_total), (5, 1));
        // Mutated collection sees only b1 and omits removed files.
        assert_eq!(col.catalog().len(), 1);
        assert_eq!(col.files().count(), 1);
        assert!(col.failed_files().is_empty());
        let col_summary = col
            .query(Query::default())
            .delivery(FileDelivery::Bytes)
            .for_each(|hit| {
                assert_eq!(hit.hit.id, "b1");
            })
            .await
            .unwrap();
        assert_eq!(col_summary.total, 1);
        // Mutating the clone independently does not affect col.
        assert!(snap.delete_handle(handle_b1));
        assert!(snap.catalog().resolve(handle_b1).is_none());
        assert!(col.catalog().resolve(handle_b1).is_some());
    });
}

#[test]
fn mutating_mid_build_snapshot_does_not_leak_later_published_files() {
    if opts(3, None).workers(3) < 3 {
        return;
    }
    let dir = TestDir::new();
    let ids: Vec<_> = (0..64).map(|i| format!("f{i}")).collect();
    let fast_ids: Vec<_> = ids.iter().map(String::as_str).collect();
    let (fast, _) = write_simple_file(&dir, "fast.jsonl", &fast_ids);
    let (slow, slow_ranges) = write_simple_file(&dir, "slow.jsonl", &["s0", "s1"]);
    let slow_broken = dir.write("slow_broken.jsonl", b"{corrupt");
    let gates = Arc::new(BuildGates::default());
    runtime().block_on(async {
        let loader = GatedJsonLoader {
            paths: vec![slow.clone(), slow_broken.clone(), fast.clone()],
            gates: gates.clone(),
        };
        let session =
            FileCollection::start(loader, Settings::default(), opts(3, Some(64))).unwrap();
        let mut events = session.subscribe();
        gates.slow_started.notified().await;
        gates.failed_started.notified().await;
        while session.progress().records < fast_ids.len() {
            events.changed().await.unwrap();
        }
        // Snapshot before slow.jsonl and slow_broken.jsonl finish; keep bases uninitialized.
        let mut partial = session.snapshot();
        gates.slow_release.notify_one();
        gates.failed_release.notify_one();
        let finished = session.finish().await.unwrap();
        assert_eq!(finished.catalog().len(), 67);
        assert_eq!(finished.failed_files().len(), 1);
        // Advance partial.revision() strictly past finished.revision() via deletions.
        for id in &fast_ids[..63] {
            let handle = partial.catalog().metadata(id)[0].handle;
            assert!(partial.delete_handle(handle));
        }
        assert!(partial.revision() > finished.revision());
        assert_eq!(partial.catalog().len(), 1);
        assert!(matches!(
            file_entry(&partial, &slow).unwrap().status,
            FileStatus::Parsing
        ));
        assert!(matches!(
            file_entry(&partial, &slow_broken).unwrap().status,
            FileStatus::Parsing
        ));
        assert!(partial.failed_files().is_empty());
        assert_eq!(
            partial
                .catalog()
                .record_ids(&slow, slow_ranges[0].clone())
                .first()
                .copied(),
            None
        );
        assert!(partial.catalog().metadata("s0").is_empty());
        assert_eq!(partial.remove_file(&slow), None);
        assert_eq!(partial.remove_file(&slow_broken), None);
        // Lazily initializing FileOrder on partial must still fence on source_revision.
        let mut seen = Vec::new();
        let summary = partial
            .query(Query::default())
            .delivery(FileDelivery::Bytes)
            .for_each(|hit| {
                seen.push(hit.hit.id.to_owned());
            })
            .await
            .unwrap();
        assert_eq!(summary.total, 1);
        assert_eq!(seen, ["f63"]);
    });
}

fn empty_queries() -> Vec<Query<'static>> {
    let indexed_asc = Query {
        sort: vec![Sort {
            collation: None,
            path: field("score").into(),
            direction: SortDirection::Ascending,
        }],
        ..Query::default()
    };
    let mut indexed_desc = Query::parse("score >= 10").unwrap();
    indexed_desc.sort = vec![Sort {
        collation: None,
        path: field("score").into(),
        direction: SortDirection::Descending,
    }];
    let mut computed_asc = Query::parse(r#"group = "alpha""#).unwrap();
    computed_asc.sort = vec![Sort {
        collation: None,
        path: field("sort_note").into(),
        direction: SortDirection::Ascending,
    }];
    let mut computed_desc = Query::parse(r#"group = "certain" || tag = "maybe""#).unwrap();
    computed_desc.sort = vec![Sort {
        collation: None,
        path: field("sort_note").into(),
        direction: SortDirection::Descending,
    }];
    vec![
        Query::default(),
        Query::parse(r#"group = "alpha""#).unwrap(),
        Query::parse("score >= 10 && score < 80").unwrap(),
        Query::parse(r#""needle""#).unwrap(),
        Query::parse(r#"tag = "keep""#).unwrap(),
        indexed_asc,
        indexed_desc,
        computed_asc,
        computed_desc,
    ]
}

#[test]
fn deleting_all_records_empties_collection_and_zeroes_all_query_routes() {
    let dir = TestDir::new();
    let (paths, rows) = build_parity_rows(&dir, &[30, 30, 30], false);
    runtime().block_on(async {
        let loader = MultiJsonLoader::new(paths.clone(), false);
        let mut col = FileCollection::build(loader, parity_settings(), opts(1, Some(64)))
            .await
            .unwrap();
        assert_eq!(col.segments.len(), 2);
        assert_eq!(col.catalog().len(), 90);
        // Delete all 90 records using remove_file, delete_by_id, and delete_handle.
        assert_eq!(col.remove_file(&paths[0]), Some(30));
        for row in &rows[30..60] {
            col.delete_by_id(&row.id);
        }
        for seg in 0..col.segments.len() {
            for slot in 0..col.segments[seg].count() {
                col.delete_handle(RecordHandle { segment: seg, slot });
            }
        }
        assert!(col.catalog().is_empty());
        assert_eq!(col.catalog().len(), 0);
        assert_eq!(col.catalog().deleted_len(), 90);
        assert_eq!(col.deleted_records(), 90);
        assert!(col.catalog().metadata(&rows[0].id).is_empty());
        assert!(
            col.catalog()
                .resolve(RecordHandle {
                    segment: 0,
                    slot: 0
                })
                .is_none()
        );
        assert_eq!(
            col.catalog()
                .record_ids(&rows[89].file, rows[89].range.clone())
                .first()
                .copied(),
            None
        );
        for base in empty_queries() {
            for delivery in [FileDelivery::Locator, FileDelivery::Bytes] {
                for (offset, limit) in [(0, None), (0, Some(10)), (1, Some(5))] {
                    let mut query = base.clone();
                    query.offset = offset;
                    query.limit = limit;
                    let summary = col
                        .query(query)
                        .delivery(delivery)
                        .try_for_each::<()>(|_| panic!("unexpected hit on empty collection"))
                        .await
                        .unwrap();
                    assert_eq!(summary.total, 0);
                    assert_eq!(summary.emitted, 0);
                    assert_eq!(summary.first_hit_ns, None);
                    assert_eq!(summary.candidates_scanned, 0);
                    assert_eq!(summary.scan_files_opened, 0);
                    assert_eq!(summary.delivery_files_opened, 0);
                    assert_eq!(summary.payload_bytes_reused, 0);
                    assert_eq!(summary.payload_bytes_read, 0);
                    assert_eq!(summary.revision, col.revision());
                }
            }
        }
    });
}
