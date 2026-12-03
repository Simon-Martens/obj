//! Adversarial live schedules and multi-segment rejection; all waits are event driven.
use super::*;
use crate::{CaseSensitivity, Query};
use std::{
    fs,
    num::NonZeroUsize,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Notify;

/// Reproducible file fixtures, also used on Windows runners.
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        static ID: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "obj-live-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&p).unwrap();
        Self(p)
    }
    fn file(&self, name: &str, data: &[u8]) -> PathBuf {
        let p = self.0.join(name);
        fs::write(&p, data).unwrap();
        p
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
/// Gates independently hold discovery open and suspend the first parser.
#[derive(Default)]
struct Gates {
    parsing: Notify,
    parser: Notify,
    discovery: Notify,
}
struct Loader {
    paths: Vec<PathBuf>,
    gates: Option<Arc<Gates>>,
}
impl FileLoader for Loader {
    type Scratch = String;
    async fn discover(&self, tx: Discovery) -> Result<(), Error> {
        for path in &self.paths {
            tx.send(vec![path.clone()]).await?;
        }
        if let Some(g) = &self.gates {
            g.discovery.notified().await;
        }
        Ok(())
    }
    async fn records(
        &self,
        input: FileInput<'_>,
        _: &mut String,
        mut emit: impl FnMut(Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        let name = input.path.file_stem().unwrap().to_str().unwrap();
        if name == "slow"
            && let Some(g) = &self.gates
        {
            g.parsing.notify_one();
            g.parser.notified().await;
        }
        match name {
            "broken" | "large" => {
                for i in 0..8193 {
                    if name == "broken" && i == 1 {
                        emit(i..i + 1, "fast", &"item")?;
                    } else if name == "large" && matches!(i, 4095 | 4096) {
                        emit(i..i + 1, "shared", &"item")?;
                    } else {
                        emit(i..i + 1, &format!("r{i}"), &"item")?;
                    }
                }
                if name == "broken" {
                    return Err(Error::FileSchema("invalid last record".into()));
                }
            }
            "slow" => emit(0..input.version.len, "fast", &"ok")?,
            "bad-range" => {
                emit(0..1, "rejected-range-a", &"item")?;
                emit(0..1, "rejected-range-b", &"item")?;
            }
            "empty" => {}
            "dup-a" | "dup-b" => {
                emit(0..1, name, &"first")?;
                emit(1..2, "shared", &"second")?;
            }
            _ => emit(0..input.version.len, name, &"ok")?,
        }
        Ok(())
    }
    fn decode(
        &self,
        _: FileHit<'_>,
        bytes: &[u8],
        _: &mut String,
        emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let text = std::str::from_utf8(bytes).map_err(|e| Error::Reader(e.to_string()))?;
        emit(&text)
    }
    async fn scan(&self, q: ScanQuery<'_>, _: &[u8], s: &mut String) -> Result<ScanResult, Error> {
        q.evaluate(&"ok", s)
    }
}
fn opts(n: usize) -> BuildOptions {
    BuildOptions {
        max_workers: NonZeroUsize::new(n),
        ..BuildOptions::default()
    }
}
#[test]
fn metadata_then_search_while_an_earlier_file_and_discovery_are_blocked() {
    if opts(2).workers(2) < 2 {
        return;
    }
    let d = Directory::new();
    let gates = Arc::new(Gates::default());
    let slow = d.file("slow", b"123");
    let fast = d.file("fast", b"ok");
    let mut corrupt = vec![b'x'; 8193];
    corrupt.extend_from_slice(b"\xffStra\xc3\x9fe abZbcZaXc");
    let broken = d.file("broken", &corrupt);
    let mut paths = vec![slow.clone(), fast.clone()];
    paths.extend((1..64).map(|i| d.file(&format!("filler{i}"), b"ok")));
    paths.push(broken.clone());
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let session = FileCollection::start(
            Loader {
                paths,
                gates: Some(gates.clone()),
            },
            Settings::default(),
            BuildOptions {
                index_failed_as_raw_text: false,
                segment_records: Some(64),
                ..opts(2)
            },
        )
        .unwrap();
        let mut events = session.subscribe();
        gates.parsing.notified().await;
        loop {
            let p = session.progress();
            if p.records == 64 && p.failed_files == 1 {
                break;
            }
            assert_eq!(p.state, BuildState::Building);
            events.changed().await.unwrap();
        }
        let changes = session.changes_since(0);
        assert_eq!(changes.files.len(), 66);
        let row = changes.files.iter().find(|f| *f.path == slow).unwrap();
        assert!(matches!(row.status, FileStatus::Parsing));
        assert_eq!(row.version.unwrap().len, 3);
        let created = |path: &Path| fs::metadata(path).unwrap().created().ok();
        assert_eq!(row.version.unwrap().created, created(&slow));
        let partial = session.snapshot();
        assert_eq!(partial.state(), &BuildState::Building);
        assert_eq!(partial.catalog().record_id(&fast, 0..2), Some("fast"));
        let [hit]: [_; 1] = partial.catalog().metadata("fast").try_into().unwrap();
        assert_eq!(hit.version.created, created(&fast));
        let summary = partial
            .query(Query::default())
            .delivery(FileDelivery::Locator)
            .for_each(|result| {
                if result.hit.id == "fast" {
                    assert_eq!(result.hit.handle, hit.handle);
                }
            })
            .await
            .unwrap();
        assert_eq!(summary.total, 64);
        assert_eq!(summary.revision, partial.revision());
        assert!(!summary.complete);
        assert_eq!(partial.failed_files()[0].kind, FailureKind::Schema);
        assert_eq!(
            partial.failed_files()[0].version.unwrap().created,
            created(&broken)
        );
        assert_eq!(
            partial
                .search_failed("STRASSE", CaseSensitivity::Insensitive)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            partial
                .search_failed("abc", CaseSensitivity::Sensitive)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(partial.catalog().metadata("r0").is_empty());
        gates.parser.notify_one();
        gates.discovery.notify_one();
        let finished = session.finish().await.unwrap();
        assert_eq!(finished.state(), &BuildState::Complete);
        let summary = finished
            .query(Query::default())
            .delivery(FileDelivery::Locator)
            .for_each(|_| {})
            .await
            .unwrap();
        assert!(summary.complete);
        assert_eq!(summary.revision, finished.revision());
        let indexed = finished.files().find(|f| *f.path == slow).unwrap();
        assert!(matches!(indexed.status, FileStatus::Indexed(1)));
        assert_eq!(indexed.version, row.version);
        assert_eq!(finished.catalog().resolve(hit.handle).unwrap().ordinal, 1);
        assert_eq!(partial.catalog().len(), 64);
        let [earlier, later]: [_; 2] = finished.catalog().metadata("fast").try_into().unwrap();
        assert_eq!(
            (earlier.path.as_ref(), later.path.as_ref()),
            (slow.as_path(), fast.as_path())
        );
        assert_eq!((earlier.ordinal, later.ordinal), (0, 1));
        assert_eq!(later.handle, hit.handle);
        assert_eq!(partial.catalog().metadata("fast").len(), 1);
        fs::write(broken, b"changed").unwrap();
        assert!(matches!(
            partial
                .search_failed("STRASSE", CaseSensitivity::Insensitive)
                .await,
            Err(Error::StaleSource(_))
        ));
    })
}
#[test]
fn accepted_multi_segment_file_zero_rows_duplicate_race_and_unreadable_file() {
    let d = Directory::new();
    let paths = vec![
        d.file("large", &vec![b'x'; 8193]),
        d.file("dup-a", b"aa"),
        d.file("dup-b", b"bb"),
        d.file("empty", b""),
        d.0.join("missing"),
    ];
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let loader = Loader { paths: paths.clone(), gates: None };
        let session = FileCollection::start(loader, Settings::default(), opts(3)).unwrap();
        let mut events = session.subscribe();
        loop {
            let snapshot = session.snapshot();
            if !snapshot.catalog().metadata("r0").is_empty() {
                assert_eq!(snapshot.catalog().metadata("r8192").len(), 1);
            }
            if snapshot.state() != &BuildState::Building { break }
            events.changed().await.unwrap();
        }
        let changes = session.changes_since(0);
        assert!(changes.files.iter().any(|r| matches!(r.status, FileStatus::Indexed(0))));
        assert!(changes.files.iter().any(|r|
            matches!(&r.status, FileStatus::Failed(e) if e.kind == FailureKind::Open && !e.searchable())
            && r.version.is_none()));
        let col = session.finish().await.unwrap();
        assert_eq!(col.catalog().len(), 8197);
        assert_eq!(col.failed_files().len(), 1);
        let [left, right, a, b]: [_; 4] = col.catalog().metadata("shared").try_into().unwrap();
        assert_ne!(left.handle, right.handle);
        assert_eq!((left.ordinal, right.ordinal), (4095, 4096));
        for hit in [left, right] {
            assert_eq!(col.catalog().record_id(&paths[0], hit.range), Some("shared"));
        }
        assert_eq!((a.path.as_ref(), b.path.as_ref()), (paths[1].as_path(), paths[2].as_path()));
        assert_ne!(a.handle, b.handle);
        for i in [0, 8191, 8192] {
            let [hit]: [_; 1] = col.catalog().metadata(&format!("r{i}")).try_into().unwrap();
            assert_eq!(hit.ordinal, i);
            assert_eq!(col.catalog().record_id(&paths[0], i..i + 1), Some(hit.id));
        }
    })
}
#[test]
fn cancellation_freezes_snapshot_and_wakes_waiters() {
    let d = Directory::new();
    let gates = Arc::new(Gates::default());
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let session = FileCollection::start(
            Loader {
                paths: vec![d.file("slow", b"a")],
                gates: Some(gates.clone()),
            },
            Settings::default(),
            opts(1),
        )
        .unwrap();
        gates.parsing.notified().await;
        let mut cursor = session.subscribe();
        let before = session.snapshot();
        session.cancel();
        cursor.changed().await.unwrap();
        assert_eq!(before.state(), &BuildState::Building);
        assert_eq!(session.snapshot().state(), &BuildState::Cancelled);
        assert!(matches!(session.finish().await, Err(Error::Cancelled)));
    })
}

#[test]
fn truncated_open_file_keeps_metadata_and_reports_read_failure() {
    let d = Directory::new();
    let path = d.file("truncated", &vec![0; read::WINDOW as usize + 1]);
    let publisher = live::Publisher::new(Settings::default(), opts(1), false, false);
    let mut batch = publisher.register(vec![path.clone()]).unwrap().into();
    let mut reader = input::Input::default();

    // Oversized input defers its payload read after opening and announcing its metadata.
    reader.read(&mut batch, &publisher, false).unwrap();
    assert!(reader.oversized());
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(0)
        .unwrap();
    reader.read(&mut batch, &publisher, true).unwrap();
    assert!(reader.files.is_empty());

    let snapshot = publisher.snapshot(Arc::new(Loader {
        paths: vec![path],
        gates: None,
    }));
    assert!(snapshot.catalog().is_empty());
    let [failure] = snapshot.failed_files() else {
        panic!("expected one read failure")
    };
    assert_eq!(failure.kind, FailureKind::Read);
    assert_eq!(failure.version.unwrap().len, read::WINDOW + 1);
    assert!(!failure.searchable());
    assert!(matches!(
        snapshot.files().next().unwrap().status,
        FileStatus::Failed(_)
    ));
}

#[test]
fn fatal_duplicate_source_preserves_already_published_segment() {
    let d = Directory::new();
    let path = d.file("good", b"ok");
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        // The worker publishes a full segment before claiming the duplicate source.
        let mut paths = vec![path.clone()];
        paths.extend((1..64).map(|i| d.file(&format!("filler{i}"), b"ok")));
        paths.push(path.clone());
        let session = FileCollection::start(
            Loader { paths, gates: None },
            Settings::default(),
            BuildOptions {
                segment_records: Some(64),
                ..opts(1)
            },
        )
        .unwrap();
        let mut revisions = session.subscribe();
        while session.progress().state == BuildState::Building {
            revisions.changed().await.unwrap();
        }
        let snapshot = session.snapshot();
        let BuildState::Failed(error) = snapshot.state() else {
            panic!("expected a fatal build error")
        };
        assert!(
            matches!(error, Error::Reader(message) if message.contains("duplicate source path"))
        );
        assert_eq!(snapshot.catalog().record_id(&path, 0..2), Some("good"));
        assert_eq!(
            snapshot
                .query(Query::default())
                .delivery(FileDelivery::Locator)
                .try_for_each(|_| Ok::<_, ()>(()))
                .await
                .unwrap()
                .total,
            64
        );
        assert!(snapshot.failed_files().is_empty());
        assert_eq!(session.finish().await.err().as_ref(), Some(error));
    });
}

#[test]
fn single_worker_grows_its_staging_tail_only_for_the_first_small_file() {
    let directory = Directory::new();
    let paths = (0..32)
        .map(|i| directory.file(&format!("file-{i}"), b"ok"))
        .collect();
    let loader = Arc::new(Loader { paths, gates: None });
    let publisher = Arc::new(live::Publisher::new(
        Settings::default(),
        opts(1),
        false,
        false,
    ));
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(build::run(
            loader.clone(),
            publisher.clone(),
            (
                opts(1).resolve_segment_records().unwrap(),
                opts(1).resolve_segment_bytes().unwrap(),
            ),
        ))
        .unwrap();
    assert_eq!(publisher.snapshot(loader).catalog().len(), 32);
    assert_eq!(publisher.tail_growth_files.lock().unwrap().as_slice(), &[0]);
}

#[test]
fn single_worker_discards_rejected_rows_and_parts_before_its_next_file() {
    let directory = Directory::new();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for (name, kind) in [
        ("broken", FailureKind::Schema),
        ("bad-range", FailureKind::InvalidRange),
    ] {
        let paths = vec![
            directory.file("before", b"ok"),
            directory.file(name, &vec![b'x'; 8193]),
            directory.file("empty", b""),
            directory.file("after", b"ok"),
        ];
        let loader = Loader { paths, gates: None };
        runtime.block_on(async {
            let collection = FileCollection::build(loader, Settings::default(), opts(1))
                .await
                .unwrap();
            let mut ids = Vec::new();
            collection
                .query(Query::default())
                .delivery(FileDelivery::Locator)
                .for_each(|hit| {
                    ids.push(hit.hit.id);
                })
                .await
                .unwrap();
            assert_eq!(ids, ["before", "after"]);
            for id in [
                "r0",
                "fast",
                "r4096",
                "r8192",
                "rejected-range-a",
                "rejected-range-b",
            ] {
                assert!(collection.catalog().metadata(id).is_empty());
            }
            let empty = collection
                .files()
                .find(|f| f.path.ends_with("empty"))
                .unwrap();
            assert!(matches!(empty.status, FileStatus::Indexed(0)));
            let [failed] = collection.failed_files() else {
                panic!("expected exactly one failure")
            };
            assert_eq!(failed.kind, kind);
            assert!(failed.path.ends_with(name));
        });
    }
}

#[test]
fn zero_length_record_delivers_a_present_empty_slice() {
    let directory = Directory::new();
    let path = directory.file("zero", b"");
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        for mapped in [false, true] {
            let loader = Loader {
                paths: vec![path.clone()],
                gates: None,
            };
            let files = if mapped {
                // The empty file stays immutable until all queries complete.
                unsafe { FileCollection::build_mapped(loader, Settings::default(), opts(1)) }.await
            } else {
                FileCollection::build(loader, Settings::default(), opts(1)).await
            }
            .unwrap();
            let summary = files
                .query(Query::default())
                .delivery(FileDelivery::Bytes)
                .for_each(|result| {
                    assert_eq!(result.hit.range, 0..0);
                    assert_eq!(result.payload, Some([].as_slice()));
                })
                .await
                .unwrap();
            assert_eq!(summary.emitted, 1);
            assert_eq!(summary.delivery_files_opened, 1);
            assert_eq!(summary.payload_bytes_read, 0);
        }
    });
}

/// Reads one JSON record per line and submits the supplied batches in order.
struct JsonLines {
    batches: Vec<Vec<PathBuf>>,
}
impl FileLoader for JsonLines {
    type Scratch = ();
    async fn discover(&self, tx: Discovery) -> Result<(), Error> {
        for batch in &self.batches {
            tx.send(batch.clone()).await?;
        }
        Ok(())
    }
    async fn records(
        &self,
        input: FileInput<'_>,
        _: &mut (),
        mut emit: impl FnMut(Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        let mut start = 0u64;
        for line in input.bytes.split_inclusive(|&byte| byte == b'\n') {
            let row: serde_json::Value = serde_json::from_slice(line).unwrap();
            let end = start + line.len() as u64;
            emit(start..end, row["id"].as_str().unwrap(), &row)?;
            start = end;
        }
        Ok(())
    }
    fn decode(
        &self,
        _: FileHit<'_>,
        bytes: &[u8],
        _: &mut (),
        emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let row: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        emit(&row)
    }
}
async fn assert_jsonl_publication(counts: &[usize], segments: &[u32], workers: usize, giant: bool) {
    use std::{collections::BTreeSet, fmt::Write};
    let d = Directory::new();
    let mut paths = Vec::new();
    let mut expected = BTreeSet::new();
    let mut marked = BTreeSet::new();
    for (f, &count) in counts.iter().enumerate() {
        let mut data = String::new();
        for r in 0..count {
            let id = format!("f{f}-{r}");
            let text = if (f + r) % 7 == 0 {
                marked.insert(id.clone());
                "needle Ω燕"
            } else {
                "needle"
            };
            writeln!(data, r#"{{"id":"{id}","text":"{text}"}}"#).unwrap();
            expected.insert(id);
        }
        paths.push(d.file(&format!("f{f}.jsonl"), data.as_bytes()));
    }
    // One ordered batch forces the giant file to encounter a partially filled destination.
    let batches = if giant {
        vec![paths.clone()]
    } else {
        paths.iter().map(|p| vec![p.clone()]).collect()
    };
    let session = FileCollection::start(
        JsonLines { batches },
        Settings {
            fields: vec![],
            auto_fts: true,
        },
        BuildOptions {
            segment_records: Some(64),
            ..opts(workers)
        },
    )
    .unwrap();
    let mut events = session.subscribe();
    loop {
        let snapshot = session.snapshot();
        for (f, &count) in counts.iter().enumerate() {
            let entries = snapshot.files().find(|e| *e.path == paths[f]);
            let indexed =
                entries.is_some_and(|e| matches!(e.status, FileStatus::Indexed(n) if n == count));
            for r in 0..count {
                assert_eq!(
                    snapshot.catalog().metadata(&format!("f{f}-{r}")).len(),
                    usize::from(indexed)
                );
            }
        }
        if snapshot.state() != &BuildState::Building {
            break;
        }
        events.changed().await.unwrap();
    }
    if giant {
        assert!(session.repack_calls() > 0);
    } else {
        assert_eq!(session.repack_calls(), 0);
    }
    let final_snapshot = session.finish().await.unwrap();
    assert_eq!(
        final_snapshot
            .segments
            .iter()
            .map(|s| s.count())
            .collect::<Vec<_>>(),
        segments
    );
    for (literal, wanted) in [(r#""needle""#, expected), (r#""Ω燕""#, marked)] {
        let mut ids = BTreeSet::new();
        let summary = final_snapshot
            .query(Query::parse(literal).unwrap())
            .delivery(FileDelivery::Locator)
            .for_each(|result| {
                assert!(ids.insert(result.hit.id.to_owned()));
            })
            .await
            .unwrap();
        assert_eq!(summary.total, wanted.len() as u64);
        assert_eq!(ids, wanted);
    }
}

#[test]
fn coprime_parallel_jsonl_files_publish_atomically_without_repacking() {
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(assert_jsonl_publication(
            &[30; 12],
            &[64, 64, 64, 64, 64, 40],
            4,
            false,
        ));
}

#[test]
fn giant_jsonl_file_publishes_all_its_segments_atomically_after_collision() {
    let mut counts = vec![1; 10];
    counts.push(200);
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(assert_jsonl_publication(
            &counts,
            &[64, 64, 64, 18],
            4,
            true,
        ));
}

#[test]
fn current_thread_runtime_seals_nonempty_eof_remainder() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(assert_jsonl_publication(&[1; 70], &[64, 6], 4, false));
}

#[test]
fn parallel_single_record_files_build_full_segments_without_repacking() {
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(assert_jsonl_publication(
            &[1; 200],
            &[64, 64, 64, 8],
            8,
            false,
        ));
}

#[test]
fn late_watch_starts_at_current_revision_and_survives_consuming_finish() {
    let dir = Directory::new();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let gates = Arc::new(Gates::default());
        let session = FileCollection::start(
            Loader {
                paths: vec![dir.file("slow", b"a")],
                gates: Some(gates.clone()),
            },
            Settings::default(),
            opts(1),
        )
        .unwrap();
        // Let metadata advance while there are no receivers.
        gates.parsing.notified().await;
        let current = session.progress().revision;
        assert!(current > 0);
        let cursor = session.subscribe();
        assert_eq!(*cursor.borrow(), current);
        let mut observer = cursor.clone();
        drop(cursor);
        let finish = tokio::spawn(session.finish());
        gates.parser.notify_one();
        gates.discovery.notify_one();
        let collection = finish.await.unwrap().unwrap();
        observer.changed().await.unwrap();
        assert_eq!(*observer.borrow_and_update(), collection.revision());
        assert_eq!(collection.catalog().len(), 1);
    });
}

#[test]
fn prepared_text_survives_byte_boundaries_and_preceding_sealed_slices() {
    use std::{collections::BTreeSet, fmt::Write};
    let dir = Directory::new();
    let mut next = 0usize;
    let mut marker_ids = BTreeSet::new();
    let mut write_file = |count: usize| {
        let start = next;
        let mut lines = String::new();
        for row in start..start + count {
            let text = if row % 5 == 2 {
                marker_ids.insert(format!("r{row}"));
                "Straße燕"
            } else {
                "plain"
            };
            writeln!(
                lines,
                r#"{{"id":"r{row}","tag":"x","text":"{text}","split":["q","w"]}}"#
            )
            .unwrap();
        }
        next += count;
        dir.file(&format!("f{start}.jsonl"), lines.as_bytes())
    };
    // Two 138-record sealed pieces encounter fourteen pending rows. Subsequent read
    // batches cross word boundaries inside both a mixed job and a fresh destination.
    let mut batches = vec![
        (0..14).map(|_| write_file(1)).collect(),
        vec![write_file(276)],
    ];
    for count in [32, 60, 64, 19] {
        batches.push((0..count).map(|_| write_file(1)).collect());
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let session = FileCollection::start(
            JsonLines { batches },
            Settings {
                fields: vec!["tag".parse().unwrap()],
                auto_fts: true,
            },
            BuildOptions {
                segment_bytes: Some(14 * 138),
                segment_records: Some(256),
                ..opts(1)
            },
        )
        .unwrap();
        let col = session.finish().await.unwrap();
        assert_eq!(
            col.segments.iter().map(|s| s.count()).collect::<Vec<_>>(),
            [138, 138, 138, 51]
        );
        for (needle, case, expected) in [
            ("STRASSE", CaseSensitivity::Insensitive, marker_ids.clone()),
            ("燕", CaseSensitivity::Sensitive, marker_ids),
            ("qw", CaseSensitivity::Sensitive, BTreeSet::new()),
        ] {
            let query = Query {
                terms: vec![crate::Term::Fts {
                    needle: needle.into(),
                    case,
                }],
                ..Default::default()
            };
            let mut ids = BTreeSet::new();
            let summary = col
                .query(query)
                .delivery(FileDelivery::Locator)
                .for_each(|r| {
                    assert!(ids.insert(r.hit.id.to_owned()));
                })
                .await
                .unwrap();
            assert_eq!(ids, expected);
            assert_eq!(summary.total, expected.len() as u64);
            if needle == "qw" {
                assert_eq!(summary.candidates_scanned, 0);
            }
        }
    });
}

#[test]
fn consuming_session_releases_change_history_and_preserves_catalog() {
    let directory = Directory::new();
    let path = directory.file("slow", b"ok");
    let missing = directory.0.join("missing");
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let gates = Arc::new(Gates::default());
        let session = FileCollection::start(
            Loader {
                paths: vec![path.clone(), missing],
                gates: Some(gates.clone()),
            },
            Settings::default(),
            opts(1),
        )
        .unwrap();
        gates.parsing.notified().await;
        let publisher = session.publisher().clone();
        assert_eq!(session.changes_since(0).files[0].version.unwrap().len, 2);
        assert!(!publisher.state.lock().unwrap().changes.is_empty());

        let finish = tokio::spawn(session.finish());
        while !publisher.unobserved.load(Ordering::Relaxed) {
            tokio::task::yield_now().await;
        }
        gates.parser.notify_one();
        gates.discovery.notify_one();
        let collection = finish.await.unwrap().unwrap();
        {
            let state = publisher.state.lock().unwrap();
            assert_eq!(state.visible_files, 2);
            assert_eq!(state.changes.capacity(), 0);
        }
        assert_eq!(collection.failed_files().len(), 1);
        assert_eq!(collection.catalog().record_id(&path, 0..2), Some("fast"));
        assert_eq!(
            collection
                .query(Query::default())
                .delivery(FileDelivery::Locator)
                .try_for_each(|_| Ok::<_, ()>(()))
                .await
                .unwrap()
                .total,
            1
        );
    });
}

#[test]
fn unobserved_refresh_and_compaction_preserve_updated_file() {
    let directory = Directory::new();
    let path = directory.file("good", b"a");
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let mut collection = FileCollection::build(
            Loader {
                paths: vec![path.clone()],
                gates: None,
            },
            Settings::default(),
            opts(1),
        )
        .await
        .unwrap();
        fs::write(&path, b"updated").unwrap();
        let refresh = collection.refresh().await.unwrap();
        assert_eq!(refresh.files_updated, 1);
        collection
            .compact(CompactPolicy {
                min_deleted_ratio: 0.0,
                max_small_segments: 0,
            })
            .await
            .unwrap();
        assert_eq!(collection.catalog().record_id(&path, 0..7), Some("good"));
        assert!(collection.failed_files().is_empty());
    });
}

#[test]
fn observed_change_cursor_delivers_failure_after_open_revision() {
    let directory = Directory::new();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let gates = Arc::new(Gates::default());
        let session = FileCollection::start(
            Loader {
                paths: vec![directory.file("slow", b"ok"), directory.0.join("missing")],
                gates: Some(gates.clone()),
            },
            Settings::default(), opts(1),
        ).unwrap();
        let mut revisions = session.subscribe();
        gates.parsing.notified().await;
        let opened = session.changes_since(0);
        assert_eq!(opened.files.len(), 1);
        assert_eq!(opened.files[0].version.unwrap().len, 2);
        assert!(matches!(opened.files[0].status, FileStatus::Parsing));
        gates.parser.notify_one();
        while session.progress().failed_files == 0 { revisions.changed().await.unwrap(); }
        let failed = session.changes_since(opened.revision);
        assert_eq!(failed.files.len(), 1);
        assert!(matches!(&failed.files[0].status, FileStatus::Failed(file) if file.kind == FailureKind::Open));
        let publisher = session.publisher().clone();
        gates.discovery.notify_one();
        session.finish().await.unwrap();
        assert!(!publisher.unobserved.load(Ordering::Relaxed));
        assert!(!publisher.state.lock().unwrap().changes.is_empty());
    });
}
