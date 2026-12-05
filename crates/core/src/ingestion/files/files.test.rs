use super::*;
use crate::{
    CaseSensitivity, Collection, ExecuteError, PathStep, Query, Sort, SortDirection, Term,
};
use serde_json::Value;
use std::{
    fs,
    num::NonZeroUsize,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

/// Private test input removed even when an assertion fails.
struct Folder(PathBuf);
impl Folder {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "obj-file-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Folder {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

/// Two overlapping callbacks can rendezvous without tying up the blocking file I/O pool.
struct Gate {
    barrier: tokio::sync::Barrier,
    arrivals: AtomicUsize,
}
impl Gate {
    fn new() -> Self {
        Self {
            barrier: tokio::sync::Barrier::new(2),
            arrivals: 0.into(),
        }
    }
    async fn wait(&self) {
        if self.arrivals.fetch_add(1, Ordering::Relaxed) < 2 {
            self.barrier.wait().await;
        }
    }
}

/// The records callback emits fixture ranges directly from each opened file.
#[derive(Default)]
struct JsonLoader {
    locations: Vec<(PathBuf, Range<u64>)>,
    record_gate: Option<Gate>,
    scan_gate: Option<Gate>,
    deferred_gate: Option<(u64, Gate)>,
    opened: Mutex<Vec<PathBuf>>,
    pointers: Mutex<Vec<(u64, usize)>>,
    cancel_on_second: Option<crate::CancelSource>,
    reject_scan: bool,
    recover_lines: bool,
    projections: bool,
    path_order: bool,
    ordered_discovery: bool,
    scanned: Mutex<Vec<u64>>,
}
impl FileLoader for JsonLoader {
    type Scratch = crate::TextScratch;
    async fn discover(&self, sender: Discovery) -> Result<(), Error> {
        let mut seen = std::collections::HashSet::new();
        let paths: Vec<_> = self
            .locations
            .iter()
            .filter(|(path, _)| seen.insert(path))
            .map(|(p, _)| p.clone())
            .collect();
        if self.path_order && !self.ordered_discovery {
            for chunk in paths.chunks(2) {
                sender.send(chunk.to_vec()).await?;
            }
            return Ok(());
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
        mut emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        self.opened.lock().unwrap().push(input.path.to_owned());
        if let Some(gate) = &self.record_gate {
            gate.wait().await;
        }
        for (path, r) in &self.locations {
            if path != input.path {
                continue;
            }
            if r.end > input.version.len || r.end < r.start {
                return Err(Error::Reader("invalid fixture range".into()));
            }
            let bytes = &input.bytes[r.start as usize..r.end as usize];
            self.pointers
                .lock()
                .unwrap()
                .push((r.start, bytes.as_ptr() as usize));
            let value: Value = match serde_json::from_slice(bytes) {
                Ok(value) => value,
                Err(_) if self.recover_lines => {
                    emit(
                        r.clone(),
                        "broken-line",
                        &[],
                        &crate::helpers::RawTextRecord::fallback(bytes),
                    )?;
                    continue;
                }
                Err(e) => return Err(Error::Reader(e.to_string())),
            };
            if self.projections {
                emit(r.clone(), "root", &["entries"], &value)?;
                emit(
                    r.clone(),
                    "item",
                    &["items", "rare", "items", "quoted tag"],
                    &value,
                )?;
                emit(r.clone(), "other", &["items"], &value)?;
            }
            emit(r.clone(), value["id"].as_str().unwrap(), &[], &value)?;
        }
        Ok(())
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
        if self.reject_scan {
            return Err(Error::Reader("scan failed".into()));
        }
        if let Some(gate) = &self.scan_gate {
            gate.wait().await;
        }
        if let Some((start, gate)) = &self.deferred_gate
            && query.hit().ordinal >= *start
        {
            gate.wait().await;
        }
        let row: Value = serde_json::from_slice(bytes).map_err(|e| Error::Reader(e.to_string()))?;
        let mut scanned = self.scanned.lock().unwrap();
        scanned.push(query.hit().ordinal);
        if scanned.len() == 2
            && let Some(source) = &self.cancel_on_second
        {
            source.cancel();
        }
        drop(scanned);
        query.evaluate(&row, scratch)
    }
}

fn fixture(folder: &Folder, lines: &[&str]) -> JsonLoader {
    let path = folder.0.join("rows");
    fs::write(&path, lines.join("\n")).unwrap();
    let mut start = 0;
    let mut loader = JsonLoader::default();
    for line in lines {
        let end = start + line.len() as u64;
        loader.locations.push((path.clone(), start..end));
        start = end + 1;
    }
    loader
}
fn workers(n: usize) -> BuildOptions {
    BuildOptions {
        max_workers: NonZeroUsize::new(n),
        ..BuildOptions::default()
    }
}
fn field(name: &str) -> crate::Path {
    crate::Path(vec![PathStep::Key(name.into())])
}
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .build()
        .unwrap()
}
const ROWS: [&str; 4] = [
    r#"{"id":"a","title":"Fa\u0075st","rank":"2","note":"Straße"}"#,
    r#"{"id":"b","title":"FaXs","rank":"1","note":"Straße"}"#,
    r#"{"id":"c","title":"Faust","rank":"2","note":"Else"}"#,
    r#"{"id":"d","title":"faust","note":"Other"}"#,
];

#[test]
fn file_queries_match_direct_order_counts_and_pages() {
    let folder = Folder::new();
    runtime().block_on(async {
        let rows = ROWS
            .iter()
            .map(|s| serde_json::from_str::<Value>(s).unwrap())
            .collect::<Vec<_>>();
        for indexed in [false, true] {
            let settings = Settings {
                fields: if indexed { vec![field("rank")] } else { vec![] },
                auto_fts: indexed,
                ..Default::default()
            };
            let direct = Collection::build(&rows, settings.clone()).unwrap();
            let files = FileCollection::build(fixture(&folder, &ROWS), settings, workers(2))
                .await
                .unwrap();
            let [hit]: [_; 1] = files.catalog().metadata("a").try_into().unwrap();
            assert_eq!(
                files
                    .catalog()
                    .record_ids(&hit.path, hit.range.clone())
                    .first()
                    .copied(),
                Some("a")
            );
            assert_eq!(
                hit.version.modified,
                fs::metadata(hit.path).unwrap().modified().unwrap()
            );
            assert_eq!(files.catalog().len(), 4);
            let mut queries = vec![
                r#""Faust""#,
                r#""a""#,
                r#"rank = "2" && !("Straße")"#,
                r#""Faust" || rank = "1""#,
                r#""title""#,
            ]
            .into_iter()
            .map(|q| Query::parse(q).unwrap())
            .collect::<Vec<_>>();
            queries.push(Query {
                terms: vec![Term::Fts {
                    index: None,
                    needle: "STRASSE".into(),
                    case: CaseSensitivity::Insensitive,
                }],
                ..Default::default()
            });
            for mut query in queries {
                for sort in [None, Some("rank"), Some("title")] {
                    query.sort = sort
                        .into_iter()
                        .map(|name| Sort {
                            collation: None,
                            path: field(name).into(),
                            direction: SortDirection::Descending,
                        })
                        .collect();
                    for offset in [0, 1] {
                        query.offset = offset;
                        query.limit = Some(2);
                        let mut expected = Vec::new();
                        let summary = direct
                            .query(&query)
                            .for_each(|h| {
                                expected.push(h.ordinal);
                            })
                            .unwrap();
                        let mut actual = Vec::new();
                        let file_summary = files
                            .query(query.clone())
                            .delivery(FileDelivery::Locator)
                            .for_each(|h| {
                                assert!(h.payload.is_none());
                                actual.push(h.hit.ordinal);
                            })
                            .await
                            .unwrap();
                        assert_eq!(
                            (file_summary.total, file_summary.emitted),
                            (summary.total, summary.emitted)
                        );
                        assert_eq!(actual, expected);
                    }
                }
            }
        }
    });
}

#[test]
fn interleaved_segments_page_in_logical_path_order() {
    let folder = Folder::new();
    runtime().block_on(async {
        let mut loader = JsonLoader {
            path_order: true,
            ..Default::default()
        };
        let mut ids = vec!["c".to_owned(), "a".to_owned(), "d".to_owned()];
        ids.extend((0..61).map(|i| format!("z{i}")));
        ids.push("b".into());
        for id in &ids {
            let path = folder.0.join(id);
            let bytes = serde_json::to_vec(&serde_json::json!({
                "id": id, "indexed": "same", "computed": "same"
            }))
            .unwrap();
            fs::write(&path, &bytes).unwrap();
            loader.locations.push((path, 0..bytes.len() as u64));
        }
        let settings = Settings {
            fields: vec![field("indexed")],
            auto_fts: false,
            ..Default::default()
        };
        let files = FileCollection::build(
            loader,
            settings,
            BuildOptions {
                segment_records: Some(64),
                ..workers(1)
            },
        )
        .await
        .unwrap();
        let [b]: [_; 1] = files.catalog().metadata("b").try_into().unwrap();
        let [c]: [_; 1] = files.catalog().metadata("c").try_into().unwrap();
        assert_ne!(b.handle.segment, c.handle.segment);
        assert_eq!(
            files
                .catalog()
                .record_ids(&b.path, b.range.clone())
                .first()
                .copied(),
            Some("b")
        );
        for key in [None, Some("indexed"), Some("computed")] {
            for direction in [SortDirection::Ascending, SortDirection::Descending] {
                let query = Query {
                    sort: key
                        .into_iter()
                        .map(|name| Sort {
                            collation: None,
                            path: field(name).into(),
                            direction,
                        })
                        .collect(),
                    offset: 1,
                    limit: Some(2),
                    ..Default::default()
                };
                let mut page = Vec::new();
                let summary = files
                    .query(query)
                    .delivery(FileDelivery::Locator)
                    .for_each(|h| {
                        page.push((h.hit.id, h.hit.ordinal, h.hit.handle));
                    })
                    .await
                    .unwrap();
                assert_eq!(summary.total, 65);
                assert_eq!(page, [("b", 1, b.handle), ("c", 2, c.handle)]);
            }
        }
    });
}

#[test]
fn exact_index_and_sort_need_no_source_and_stale_scans_fail() {
    let folder = Folder::new();
    runtime().block_on(async {
        let loader = fixture(&folder, &ROWS);
        let path = loader.locations[0].0.clone();
        let files = FileCollection::build(
            loader,
            Settings {
                auto_fts: true,
                fields: vec![field("rank")],
                ..Default::default()
            },
            workers(1),
        )
        .await
        .unwrap();
        fs::write(path, "changed").unwrap();
        let mut exact = Query::parse(r#"rank = "2""#).unwrap();
        exact.sort = vec![Sort {
            collation: None,
            path: field("rank").into(),
            direction: SortDirection::Ascending,
        }];
        assert_eq!(
            files
                .query(exact.clone())
                .delivery(FileDelivery::Locator)
                .try_for_each(|_| Ok::<_, ()>(()))
                .await
                .unwrap()
                .total,
            2
        );
        assert!(matches!(
            files
                .query(exact)
                .delivery(FileDelivery::Bytes)
                .try_for_each(|_| Ok::<_, ()>(()))
                .await,
            Err(ExecuteError::Query(Error::StaleSource(_)))
        ));
        assert!(matches!(
            files
                .query(Query::parse(r#""Faust""#).unwrap())
                .delivery(FileDelivery::Locator)
                .try_for_each(|_| Ok::<_, ()>(()))
                .await,
            Err(ExecuteError::Query(Error::StaleSource(_)))
        ));
    });
}

#[test]
fn invalid_sources_are_quarantined_without_partial_records() {
    let folder = Folder::new();
    runtime().block_on(async {
        let empty = FileCollection::build(JsonLoader::default(), Settings::default(), workers(2))
            .await
            .unwrap();
        assert!(empty.catalog().is_empty());
        for failure in 1..4 {
            let mut loader = fixture(&folder, &ROWS);
            match failure {
                1 => loader.locations[0].1.end = u64::MAX,
                2 => loader.locations[0].1.start = u64::MAX,
                _ => loader.locations[0].1.end = 1,
            }
            let collection = FileCollection::build(loader, Settings::default(), workers(2))
                .await
                .unwrap();
            assert_eq!(collection.failed_files().len(), 1);
            assert_eq!(collection.catalog().len(), 1);
            let summary = collection
                .query(Query::default())
                .delivery(FileDelivery::Locator)
                .for_each(|_| {})
                .await
                .unwrap();
            assert_eq!((summary.total, summary.raw_total), (0, 1));
        }
        let mut loader = fixture(&folder, &ROWS);
        loader.reject_scan = true;
        let files = FileCollection::build(loader, Settings::default(), workers(2))
            .await
            .unwrap();
        assert!(matches!(
            files
                .query(Query::parse(r#""Faust""#).unwrap())
                .delivery(FileDelivery::Locator)
                .try_for_each(|_| Ok::<_, ()>(()))
                .await,
            Err(ExecuteError::Query(Error::Reader(_)))
        ));
        assert_eq!(
            files
                .query(Query::default())
                .delivery(FileDelivery::Locator)
                .try_for_each(|_| Err("stop"))
                .await,
            Err(ExecuteError::Callback("stop"))
        );
    });
}

#[test]
fn repeated_id_within_one_file_keeps_each_range() {
    let folder = Folder::new();
    runtime().block_on(async {
        let loader = fixture(&folder, &[ROWS[0], ROWS[0]]);
        let files = FileCollection::build(loader, Settings::default(), workers(1))
            .await
            .unwrap();
        assert!(files.failed_files().is_empty());
        let [first, second]: [_; 2] = files.catalog().metadata("a").try_into().unwrap();
        assert_eq!((first.ordinal, second.ordinal), (0, 1));
        assert_ne!(first.handle, second.handle);
        assert!(first.range.end < second.range.start);
        for hit in [first, second] {
            assert_eq!(
                files
                    .catalog()
                    .record_ids(&hit.path, hit.range)
                    .first()
                    .copied(),
                Some("a")
            );
        }
    });
}

#[test]
fn unequal_file_groups_open_once_and_keep_absolute_ordinals() {
    let folder = Folder::new();
    let mut loader = JsonLoader::default();
    if workers(2).workers(2) == 2 {
        loader.record_gate = Some(Gate::new());
    }
    let mut paths = Vec::new();
    for (file, rows) in [1, 2, RECORDS_PER_SEGMENT + 1].into_iter().enumerate() {
        let path = folder.0.join(file.to_string());
        let mut bytes = String::new();
        for slot in 0..rows {
            let start = bytes.len() as u64;
            bytes.push_str(&format!(
                r#"{{"id":"{file}-{slot}","flag":{}}}"#,
                slot == rows - 1
            ));
            loader
                .locations
                .push((path.clone(), start..bytes.len() as u64));
        }
        fs::write(&path, bytes).unwrap();
        paths.push(path);
    }
    runtime().block_on(async {
        let files = FileCollection::build(loader, Settings::default(), workers(2))
            .await
            .unwrap();
        let mut opened = files.loader.opened.lock().unwrap().clone();
        opened.sort();
        assert_eq!(opened, paths);
        for (ordinal, (path, range)) in files.loader.locations.iter().enumerate() {
            let id = files
                .catalog()
                .record_ids(path, range.clone())
                .first()
                .copied()
                .unwrap();
            assert_eq!(files.catalog().metadata(id)[0].ordinal, ordinal as u64);
        }
        let mut hits = Vec::new();
        files
            .query(Query::parse("flag = true").unwrap())
            .delivery(FileDelivery::Locator)
            .for_each(|h| {
                hits.push(h.hit.ordinal);
            })
            .await
            .unwrap();
        assert_eq!(hits, [0, 2, u64::from(RECORDS_PER_SEGMENT) + 3]);
    });
}

#[test]
fn parallel_callbacks_borrow_the_same_mapping_and_keep_discovery_order() {
    if workers(2).workers(2) < 2 {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let folder = Folder::new();
        runtime().block_on(async {
            let mut loader = fixture(&folder, &ROWS[..2]);
            loader.scan_gate = Some(Gate::new());
            // The private file is immutable until the collection and its workers have finished.
            let files =
                unsafe { FileCollection::build_mapped(loader, Settings::default(), workers(2)) }
                    .await
                    .unwrap();
            let mut ids = Vec::new();
            fn send<T: Send>(future: T) -> T {
                future
            }
            send(
                files
                    .query(Query::parse(r#""a""#).unwrap())
                    .delivery(FileDelivery::Locator)
                    .try_for_each(|h| {
                        ids.push(h.hit.id.to_owned());
                        Ok::<_, ()>(())
                    }),
            )
            .await
            .unwrap();
            assert_eq!(ids, ["a", "b"]);
            let ptrs = files.loader.pointers.lock().unwrap();
            assert_eq!(
                ptrs[0].1 - ptrs[0].0 as usize,
                ptrs[1].1 - ptrs[1].0 as usize
            );
        });
        tx.send(()).unwrap();
    });
    rx.recv_timeout(std::time::Duration::from_secs(15)).unwrap();
    thread.join().unwrap();
}

#[test]
fn ordinary_reader_reuses_its_allocation_for_successive_files() {
    let folder = Folder::new();
    runtime().block_on(async {
        let mut loader = JsonLoader::default();
        for n in 0..128 {
            let id = format!("{n:03}");
            let bytes = format!(r#"{{"id":"{id}"}}"#);
            let path = folder.0.join(&id);
            fs::write(&path, &bytes).unwrap();
            loader.locations.push((path, 0..bytes.len() as u64));
        }
        let files = FileCollection::build(loader, Settings::default(), workers(1))
            .await
            .unwrap();
        let addresses = files.loader.pointers.lock().unwrap();
        assert_eq!(addresses.len(), 128);
        assert_eq!(addresses[0].1, addresses[64].1);
    });
}

#[test]
fn reordered_ranges_oversized_records_and_bigram_false_positives() {
    let folder = Folder::new();
    runtime().block_on(async {
        let large = format!(r#"{{"id":"large","text":"{}"}}"#, "x".repeat(300_000));
        let items = [
            r#"{"id":"false","text":"abZbcZaXc"}"#,
            &large,
            r#"{"id":"real","text":"abc"}"#,
        ];
        for mapped in [false, true] {
            let mut loader = fixture(&folder, &items);
            loader.locations.reverse();
            let files = if mapped {
                // The next fixture rewrite happens after this collection leaves scope.
                unsafe { FileCollection::build_mapped(loader, Settings::default(), workers(1)) }
                    .await
            } else {
                FileCollection::build(loader, Settings::default(), workers(1)).await
            }
            .unwrap();
            let mut hits = Vec::new();
            files
                .query(Query::parse(r#"!("abc")"#).unwrap())
                .delivery(FileDelivery::Locator)
                .for_each(|hit| {
                    hits.push(hit.hit.id);
                })
                .await
                .unwrap();
            assert_eq!(hits, ["large", "false"]);
            assert_eq!(files.catalog().metadata("real")[0].ordinal, 0);
        }
    });
}

#[test]
fn compound_filter_and_computed_order_share_one_decode_per_candidate() {
    let folder = Folder::new();
    runtime().block_on(async {
        let files = FileCollection::build(
            fixture(&folder, &ROWS),
            Settings {
                fields: vec![field("rank")],
                auto_fts: false,
                ..Default::default()
            },
            workers(2),
        )
        .await
        .unwrap();
        let mut query =
            Query::parse(r#"rank = "2" && ("Faust" || "Else") && !("missing")"#).unwrap();
        query.sort = vec![Sort {
            collation: None,
            path: field("note").into(),
            direction: SortDirection::Ascending,
        }];
        let mut ids = Vec::new();
        files
            .query(query)
            .delivery(FileDelivery::Locator)
            .for_each(|hit| {
                ids.push(hit.hit.id);
            })
            .await
            .unwrap();
        assert_eq!(ids, ["c", "a"]);
        let mut reads = files.loader.scanned.lock().unwrap().clone();
        reads.sort_unstable();
        assert_eq!(reads, [0, 2]);
    });
}

#[test]
fn computed_sort_opens_proven_matches_only_when_page_needs_them() {
    let folder = Folder::new();
    runtime().block_on(async {
        let files = FileCollection::build(
            fixture(&folder, &ROWS),
            Settings {
                fields: vec![field("rank")],
                auto_fts: false,
                ..Default::default()
            },
            workers(2),
        )
        .await
        .unwrap();
        let mut query = Query::parse(r#"rank = "2" || "FaXs""#).unwrap();
        query.sort = vec![Sort {
            collation: None,
            path: field("title").into(),
            direction: SortDirection::Ascending,
        }];
        for (offset, expected) in [(3, vec![1, 3]), (2, vec![0, 1, 2, 3])] {
            query.offset = offset;
            let mut emitted_bytes = 0;
            let summary = files
                .query(query.clone())
                .delivery(FileDelivery::Bytes)
                .for_each(|result| {
                    let expected = ROWS[result.hit.ordinal as usize].as_bytes();
                    assert_eq!(result.payload, Some(expected));
                    emitted_bytes += expected.len() as u64;
                })
                .await
                .unwrap();
            assert_eq!(summary.total, 3);
            assert_eq!(summary.candidates_scanned, expected.len() as u64);
            assert_eq!(summary.delivery_files_opened, 0);
            assert_eq!(summary.payload_bytes_read, 0);
            assert_eq!(summary.payload_bytes_reused, emitted_bytes);
            let mut seen = std::mem::take(&mut *files.loader.scanned.lock().unwrap());
            seen.sort_unstable();
            assert_eq!(seen, expected);
        }
    });
}

#[path = "delivery.test.rs"]
mod delivery;

#[test]
fn file_table_orders_normalized_siblings_and_parent_components() {
    for names in [
        ["/dir/a/", "/dir/a-b", "/dir//b", "/dir/./c"],
        ["/dir/a", "/dir/..", "/dir//b", "/dir/./c"],
    ] {
        let mut table = catalog::FileTable::default();
        let paths = names.map(Path::new);
        for (first, path) in paths.iter().enumerate() {
            let source = catalog::Source::new(Arc::from(*path));
            source.placed.get_or_init(|| catalog::Placement {
                first,
                count: 1,
                revision: 1,
                range_order: None,
            });
            table.push(source);
        }
        let ordered = table.order(1, true);
        let actual: Vec<_> = ordered.files.iter().map(|&file| paths[file]).collect();
        let mut expected = paths;
        expected.sort_unstable();
        assert_eq!(actual, expected);
    }
}

#[test]
fn file_table_snapshots_share_pages_without_exposing_later_entries() {
    let source = |i: usize| catalog::Source::new(PathBuf::from(i.to_string()).into());
    let mut table = catalog::FileTable::default();
    table.push(source(0));
    table.push(source(1));
    let snapshot = table.clone();
    for i in 2..260 {
        table.push(source(i));
    }

    assert_eq!(snapshot.len(), 2);
    assert!(snapshot.placement(2, u64::MAX).is_none());
    assert!(std::ptr::eq(
        snapshot.delta_source(0),
        table.delta_source(0)
    ));
    assert!(std::ptr::eq(
        snapshot.delta_source(1),
        table.delta_source(1)
    ));
    assert!(snapshot.delta_source(0).placed.get().is_none());
    let placement = table
        .delta_source(0)
        .placed
        .get_or_init(|| catalog::Placement {
            first: 0,
            count: 1,
            revision: 1,
            range_order: None,
        });
    assert!(std::ptr::eq(
        snapshot.delta_source(0).placed.get().unwrap(),
        placement
    ));
    assert_eq!(table.delta_source(259).path.as_ref(), Path::new("259"));
    assert!(snapshot.placement(259, u64::MAX).is_none());
}

#[test]
fn file_and_resident_sort_validate_the_same_pages() {
    let folder = Folder::new();
    let lines = [r#"{"id":"a","v":1}"#, r#"{"id":"b","v":[]}"#];
    runtime().block_on(async {
        let settings = Settings {
            auto_fts: false,
            fields: Vec::new(),
            ..Default::default()
        };
        let rows = lines.map(|line| serde_json::from_str::<Value>(line).unwrap());
        let direct = Collection::build(&rows, settings.clone()).unwrap();
        let files = FileCollection::build(fixture(&folder, &lines), settings, workers(1))
            .await
            .unwrap();
        for (offset, limit) in [(0, 0), (0, 1), (100, 1)] {
            let query = Query {
                offset,
                limit: Some(limit),
                sort: vec![Sort {
                    collation: None,
                    path: field("v").into(),
                    direction: SortDirection::Ascending,
                }],
                ..Query::default()
            };
            let resident = direct
                .query(&query)
                .try_for_each::<()>(|_| panic!("unexpected resident hit"))
                .map(|summary| (summary.total, summary.emitted));
            let file = files
                .query(query)
                .delivery(FileDelivery::Locator)
                .try_for_each::<()>(|_| panic!("unexpected file hit"))
                .await
                .map(|summary| (summary.total, summary.emitted));
            assert_eq!(resident, file);
        }
    });
}

#[test]
fn bounded_ranges_agree_with_scans_for_file_and_memory_collections() {
    let rows: Vec<_> = (0..160)
        .map(|slot| {
            // Two distant slots keep their posting sparse, even in a single segment.
            let group = match slot {
                1 => "single",
                0 | 130 => "sparse",
                _ => "dense",
            };
            serde_json::json!({
                "id": slot.to_string(), "group": group, "value": slot,
                "values": [slot, slot + 2],
                "body": if slot % 2 == 0 { "abc" } else { "abXbcXac" },
            })
        })
        .collect();
    let lines: Vec<_> = rows.iter().map(Value::to_string).collect();
    let lines = lines.iter().map(String::as_str).collect::<Vec<_>>();
    let settings = Settings {
        fields: ["group", "value", "values[*]"]
            .map(|path| path.parse().unwrap())
            .to_vec(),
        auto_fts: true,
        ..Default::default()
    };
    let oracle = Collection::build(
        &rows,
        Settings {
            fields: vec![],
            auto_fts: false,
            ..Default::default()
        },
    )
    .unwrap();
    let indexed = Collection::build(&rows, settings.clone()).unwrap();
    let folder = Folder::new();
    runtime().block_on(async {
        let files = FileCollection::build(fixture(&folder, &lines), settings, workers(1))
            .await
            .unwrap();
        for group in ["single", "sparse", "dense", "missing"] {
            let equality = format!("group = '{group}'");
            for range in ["value >= 1", "values[*] ?>= 2"] {
                for filter in [
                    format!("{equality} && {range}"),
                    format!("{range} && {equality}"),
                    format!("'{group}' && {range}"),
                    format!("{range} && '{group}'"),
                    format!("{equality} && 'abc' && {range}"),
                ] {
                    let query = Query::parse(&filter).unwrap();
                    let expected = resident_ordinals(&oracle, &query);
                    let memory_hits = resident_ordinals(&indexed, &query);
                    let mut file_hits = Vec::new();
                    files
                        .query(query)
                        .delivery(FileDelivery::Locator)
                        .for_each(|result| {
                            file_hits.push(result.hit.ordinal);
                        })
                        .await
                        .unwrap();
                    assert_eq!(memory_hits, expected, "{filter}");
                    assert_eq!(file_hits, expected, "{filter}");
                }
            }
        }
    });
}

fn resident_ordinals(collection: &Collection<'_, Value>, query: &Query) -> Vec<u64> {
    let mut ordinals = Vec::new();
    collection
        .query(query)
        .for_each(|hit| {
            ordinals.push(hit.ordinal);
        })
        .unwrap();
    ordinals
}

#[test]
fn truncating_an_open_file_between_scan_windows_reports_the_stale_path() {
    let folder = Folder::new();
    runtime().block_on(async {
        let lines = [ROWS[0]; read::BATCH + 1];
        let loader = fixture(&folder, &lines);
        let path = loader.locations[0].0.clone();
        let files = FileCollection::build(loader, Settings::default(), workers(1))
            .await
            .unwrap();
        let catalog = &files.catalog;
        let mut reader = read::Reader::default();
        let jobs = workers::Jobs::single();
        let ordinals: Vec<_> = (0..lines.len()).collect();
        {
            let first = reader
                .window(&crate::CancelToken::none(), catalog, &ordinals, &jobs)
                .await
                .unwrap();
            assert_eq!(first.count, read::BATCH);
            assert_eq!(first.reader.bytes(0), ROWS[0].as_bytes());
        }
        assert_eq!(reader.take_files_opened(), 1);
        fs::write(&path, b"").unwrap();
        let second = reader
            .window(
                &crate::CancelToken::none(),
                catalog,
                &ordinals[read::BATCH..],
                &jobs,
            )
            .await;
        assert!(matches!(second, Err(Error::StaleSource(changed)) if changed == path));
    });
}

#[test]
fn searching_an_oversized_failed_file_detects_truncation() {
    let folder = Folder::new();
    runtime().block_on(async {
        let corrupt = format!("{}Needle", "x".repeat(read::WINDOW as usize + 1024));
        let loader = fixture(&folder, &[&corrupt]);
        let path = loader.locations[0].0.clone();
        let files = FileCollection::build(loader, Settings::default(), workers(1))
            .await
            .unwrap();
        assert_eq!(files.failed_files().len(), 1);
        let hits = files
            .search_failed("NEEDLE", CaseSensitivity::Insensitive)
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(&*hits[0].path, path);
        fs::write(&path, b"").unwrap();
        let result = files
            .search_failed("NEEDLE", CaseSensitivity::Insensitive)
            .await;
        assert!(matches!(result, Err(Error::StaleSource(changed)) if changed == path));
    });
}

#[test]
fn file_build_rejects_invalid_segment_limits() {
    let settings = Settings {
        fields: vec![field("tag")],
        auto_fts: false,
        ..Default::default()
    };
    runtime().block_on(async {
        for invalid in [Some(0), Some(100), Some(65_600)] {
            let options = BuildOptions {
                segment_records: invalid,
                ..workers(1)
            };
            let result =
                FileCollection::build(JsonLoader::default(), settings.clone(), options).await;
            assert!(matches!(result, Err(Error::Storage(_))));
        }
        let zero_bytes = BuildOptions {
            segment_bytes: Some(0),
            ..workers(1)
        };
        assert!(matches!(
            FileCollection::build(JsonLoader::default(), settings, zero_bytes).await,
            Err(Error::Storage(_))
        ));
    });
}

#[test]
fn byte_budget_sealing_and_custom_segment_records_preserve_catalog_and_queries() {
    let folder = Folder::new();
    let pad = "x".repeat(600);
    let mut loader = JsonLoader::default();
    let mut file_a = String::new();
    let path_a = folder.0.join("a.jsonl");
    for i in 0..90usize {
        let start = file_a.len() as u64;
        file_a.push_str(&format!(
            r#"{{"id":"a-{i}","tag":"{pad}-{:02}","group":{}}}"#,
            i % 5,
            i % 3
        ));
        loader
            .locations
            .push((path_a.clone(), start..file_a.len() as u64));
    }
    fs::write(&path_a, &file_a).unwrap();

    let path_b = folder.0.join("b.jsonl");
    let file_b = format!(r#"{{"id":"b-0","tag":"{pad}-00","group":0}}"#);
    fs::write(&path_b, &file_b).unwrap();
    loader
        .locations
        .push((path_b.clone(), 0..file_b.len() as u64));

    let settings = Settings {
        fields: vec![field("tag"), field("group")],
        auto_fts: false,
        ..Default::default()
    };
    let options = BuildOptions {
        segment_records: Some(64),
        segment_bytes: Some(4096),

        ..workers(1)
    };
    runtime().block_on(async {
        let files = FileCollection::build(loader, settings, options)
            .await
            .unwrap();
        // 90 records with ~600-byte keys exceed 4096 bytes every ~7 records, sealing many segments.
        assert!(files.segments.len() > 10);
        assert_eq!(files.catalog().len(), 91);
        for (ordinal, (path, range)) in files.loader.locations.iter().enumerate() {
            let id = files
                .catalog()
                .record_ids(path, range.clone())
                .first()
                .copied()
                .unwrap();
            assert_eq!(files.catalog().metadata(id)[0].ordinal, ordinal as u64);
        }
        let query = Query::parse(&format!(r#"tag = "{pad}-00" && group = 0"#)).unwrap();
        let mut hits = Vec::new();
        let summary = files
            .query(query)
            .delivery(FileDelivery::Locator)
            .for_each(|result| {
                hits.push(result.hit.ordinal);
            })
            .await
            .unwrap();
        assert_eq!(summary.total, 7);
        assert_eq!(hits, [0, 15, 30, 45, 60, 75, 90]);
    });
}

#[test]
fn file_collection_explain_and_indexes_report_exact_candidate_scan_and_sort_routes() {
    use crate::{
        IndexTarget,
        diagnostics::{AccessRoute, ScanReason, SortRoute},
    };

    let folder = Folder::new();
    let path_a = folder.0.join("a.json");
    let raw = r#"{"id":"a","tag":"alpha","other":"beta","body":"headphones"}"#;
    fs::write(&path_a, raw).unwrap();
    let mut loader = JsonLoader::default();
    loader.locations.push((path_a, 0..raw.len() as u64));

    let settings = Settings {
        fields: vec![field("tag")],
        auto_fts: true,
        ..Default::default()
    };
    runtime().block_on(async {
        let files = FileCollection::build(loader, settings, workers(1))
            .await
            .unwrap();
        let infos: Vec<_> = files.indexes().collect();
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].target, IndexTarget::Field(field("tag")));
        assert_eq!(infos[1].target, IndexTarget::WholeRecord);

        let exact = files
            .explain(&Query::parse(r#"tag = "alpha" SORT BY tag DESC"#).unwrap())
            .unwrap();
        assert_eq!(exact.terms.len(), 1);
        assert_eq!(exact.terms[0].route, AccessRoute::Exact { index: 0 });
        assert_eq!(exact.sort, SortRoute::Indexed { index: 0 });

        let mixed = files
            .explain(&Query::parse(r#"other = "beta" && "headphones" SORT BY other ASC"#).unwrap())
            .unwrap();
        assert_eq!(mixed.terms.len(), 2);
        assert_eq!(mixed.terms[0].route, AccessRoute::Candidates { index: 1 });
        let numeric = files.explain(&Query::parse("other = 1").unwrap()).unwrap();
        assert_eq!(
            numeric.terms[0].route,
            AccessRoute::Scan(ScanReason::UnindexedPath)
        );
        assert_eq!(mixed.terms[1].route, AccessRoute::Candidates { index: 1 });
        assert_eq!(mixed.sort, SortRoute::Computed);

        let input_order = files.explain(&Query::default()).unwrap();
        assert!(input_order.terms.is_empty());
        assert_eq!(input_order.sort, SortRoute::InputOrder);
    });
}

#[test]
fn string_predicates_open_only_files_with_uncertain_field_matches() {
    let folder = Folder::new();
    let mut loader = JsonLoader::default();
    for i in 0..20 {
        let path = folder.0.join(format!("{i:02}.json"));
        let mut row = serde_json::json!({"id":i.to_string(),"year":if i<5 {1808} else {2000}});
        match i {
            0 => row["title"] = "rare_needle".into(),
            9 => row["notes"] = "rare_needle".into(),
            19 => row["title"] = serde_json::json!([]),
            _ => {}
        }
        let bytes = row.to_string();
        fs::write(&path, &bytes).unwrap();
        loader.locations.push((path, 0..bytes.len() as u64));
    }
    let settings = Settings {
        fields: vec![field("year")],
        auto_fts: true,
        ..Default::default()
    };
    runtime().block_on(async {
        let files = FileCollection::build(loader, settings, workers(1))
            .await
            .unwrap();
        for (filter, scans, total) in [
            (r#"title ?= "rare_needle""#, 2, 1),
            (r#"title ~ "rare_needle""#, 2, 1),
            (r#"title ~i "RARE_NEEDLE""#, 2, 1),
            (r#"title = "never_present_xyz""#, 0, 0),
            (r#"!(title ?= "rare_needle")"#, 2, 19),
            (r#"year = 1808 && title ~ "rare_needle""#, 1, 1),
            (r#""rare_needle" && title ?= "rare_needle""#, 2, 1),
            (r#"title = "rare_needle""#, 2, 1),
            (r#"!(title = "rare_needle")"#, 2, 19),
        ] {
            let mut ids = Vec::new();
            let summary = files
                .query(Query::parse(filter).unwrap())
                .delivery(FileDelivery::Locator)
                .for_each(|r| {
                    ids.push(r.hit.id.to_owned());
                })
                .await
                .unwrap();
            assert_eq!(
                (summary.scan_files_opened, summary.total),
                (scans, total),
                "{filter}"
            );
            if filter.starts_with("!(") {
                assert!(ids.iter().any(|id| id == "19"));
            }
        }
    });
}

#[test]
fn indexed_prefix_reads_only_ties_overlapping_the_page() {
    let folder = Folder::new();
    let mut loader = JsonLoader::default();
    for i in 0..30 {
        let path = folder.0.join(format!("{i:02}"));
        let row=serde_json::json!({"id":i.to_string(),"year":1800+(i/5).min(3),"number":i,"title":format!("needle{:02}",30-i),"container":[]}).to_string();
        fs::write(&path, &row).unwrap();
        loader.locations.push((path, 0..row.len() as u64));
    }
    let settings = Settings {
        fields: vec![field("year"), field("number")],
        auto_fts: true,
        ..Default::default()
    };
    runtime().block_on(async {
        let files = FileCollection::build(loader, settings, workers(2))
            .await
            .unwrap();
        for (sort, offset, limit, delivery, opens, expected) in [
            (
                "SORT BY year, title",
                0,
                4,
                FileDelivery::Locator,
                5,
                vec![4, 3, 2, 1],
            ),
            (
                "SORT BY year, title",
                5,
                5,
                FileDelivery::Bytes,
                5,
                vec![9, 8, 7, 6, 5],
            ),
            (
                "SORT BY year DESC, title",
                0,
                5,
                FileDelivery::Locator,
                15,
                vec![29, 28, 27, 26, 25],
            ),
            (
                "SORT BY number, container",
                2,
                3,
                FileDelivery::Locator,
                0,
                vec![2, 3, 4],
            ),
            (
                "title ~ 'needle' SORT BY year, title",
                0,
                4,
                FileDelivery::Locator,
                35,
                vec![4, 3, 2, 1],
            ),
        ] {
            let mut query = Query::parse(sort).unwrap();
            query.offset = offset;
            query.limit = Some(limit);
            let mut ids = Vec::new();
            let summary = files
                .query(query)
                .delivery(delivery)
                .for_each(|row| {
                    ids.push(row.hit.id.parse::<u32>().unwrap());
                })
                .await
                .unwrap();
            assert_eq!(ids, expected);
            assert_eq!(summary.total, 30);
            assert_eq!(summary.scan_files_opened, opens);
            assert_eq!(summary.delivery_files_opened, 0);
            if delivery == FileDelivery::Bytes {
                assert!(summary.payload_bytes_reused > 0);
            }
        }
        let query = Query::parse("SORT BY year, container").unwrap();
        assert!(matches!(
            files
                .query(query)
                .delivery(FileDelivery::Locator)
                .try_for_each(|_| Ok::<_, ()>(()))
                .await,
            Err(ExecuteError::Query(Error::ContainerSortKey { .. }))
        ));
    });
}

#[path = "metadata.test.rs"]
mod metadata;

#[test]
fn cancel_file_scans_and_decoded_delivery() {
    let folder = Folder::new();
    runtime().block_on(async {
        let source = crate::CancelSource::new();
        let mut loader = JsonLoader {
            cancel_on_second: Some(source.clone()),
            ..Default::default()
        };
        for i in 0..500 {
            let path = folder.0.join(i.to_string());
            fs::write(&path, ROWS[0]).unwrap();
            loader.locations.push((path, 0..ROWS[0].len() as u64));
        }
        let files = FileCollection::build(loader, Settings::default(), workers(1))
            .await
            .unwrap();
        let scan = || Query::parse("missing != true").unwrap();
        let pre = crate::CancelSource::new();
        pre.cancel();
        for token in [pre.token(), source.token()] {
            let result = files
                .query(scan())
                .delivery(FileDelivery::Locator)
                .cancel(&token)
                .try_for_each(|_| -> Result<(), ()> { panic!("no matches") })
                .await;
            assert!(matches!(
                result,
                Err(crate::ExecuteError::Query(Error::Cancelled))
            ));
            if !source.is_cancelled() {
                assert!(files.loader.scanned.lock().unwrap().is_empty());
            }
        }
        assert_eq!(files.loader.scanned.lock().unwrap().len(), 2);
        for delivery in [
            FileDelivery::Locator,
            FileDelivery::Bytes,
            FileDelivery::Record,
            FileDelivery::BytesAndRecord,
        ] {
            for fail in [true, false] {
                let source = crate::CancelSource::new();
                let mut hits = 0;
                let result = files
                    .query(Query::default())
                    .delivery(delivery)
                    .cancel(&source.token())
                    .try_for_each(|_| {
                        hits += 1;
                        source.cancel();
                        if fail { Err(17) } else { Ok(()) }
                    })
                    .await;
                assert_eq!(hits, 1);
                assert!(matches!(
                    (fail, result),
                    (true, Err(crate::ExecuteError::Callback(17)))
                        | (false, Err(crate::ExecuteError::Query(Error::Cancelled)))
                ));
            }
        }
    });
}

#[test]
fn cancellation_reaches_a_queued_blocking_window_before_open() {
    let folder = Folder::new();
    runtime().block_on(async {
        let loader = fixture(&folder, &ROWS);
        let path = loader.locations[0].0.clone();
        let files = FileCollection::build(loader, Settings::default(), workers(1))
            .await
            .unwrap();
        // This runtime has one blocking thread. Hold it until the read has been submitted.
        let (release, gate) = std::sync::mpsc::channel();
        let blocker = tokio::task::spawn_blocking(move || gate.recv().unwrap());
        let source = crate::CancelSource::new();
        let token = source.token();
        let mut reader = read::Reader::default();
        let jobs = workers::Jobs::single();
        let window = reader.window(&token, &files.catalog, &[0], &jobs);
        tokio::pin!(window);
        tokio::select! {
            biased;
            _ = &mut window => panic!("read completed while worker was occupied"),
            () = std::future::ready(()) => {}
        }
        fs::remove_file(path).unwrap();
        source.cancel();
        release.send(()).unwrap();
        blocker.await.unwrap();
        assert!(matches!(window.await, Err(Error::Cancelled)));
    });
}

#[test]
fn broken_line_has_independent_results_and_core_decoding() {
    runtime().block_on(async {
        let folder = Folder::new();
        let broken = "{needle!!";
        let good = r#"{"id":"ok","title":"needle"}"#;
        let mut loader = fixture(&folder, &[good, broken, good, good]);
        loader.recover_lines = true;
        let col = FileCollection::build(
            loader,
            Settings {
                fields: vec![field("title")],
                ..Default::default()
            },
            workers(1),
        )
        .await
        .unwrap();
        assert_eq!(col.catalog().len(), 4);
        assert!(col.failed_files().is_empty());
        for (f, n, raw, scans) in [
            ("@record.raw = true", 0, 1, 0),
            ("@record.raw = false", 3, 0, 0),
            (r#"title = "needle""#, 3, 0, 0),
            ("/needle/", 3, 1, 4),
            (r#""needle" && @record.raw = true"#, 0, 1, 1),
        ] {
            let q = Query::parse(f).unwrap();
            let summary = col
                .query(q)
                .delivery(FileDelivery::Locator)
                .for_each(|r| {
                    assert!(!r.hit.is_raw_fallback);
                })
                .await
                .unwrap();
            assert_eq!(
                (
                    summary.total,
                    summary.raw_total,
                    summary.raw_emitted,
                    summary.candidates_scanned
                ),
                (n, raw, 0, scans),
                "{f}"
            );
        }
        let query = Query::parse("/needle/").unwrap();
        let opts = RawQueryOptions {
            evidence: Some(Default::default()),
            ..Default::default()
        };
        let mut handle = None;
        let stats = col
            .query(query.clone())
            .delivery(FileDelivery::BytesAndRecord)
            .evidence_opt(Some(Default::default()))
            .raw(opts)
            .for_each_with_raw(
                |r| {
                    assert!(r.record.is_some() && r.evidence.is_some());
                },
                |r| {
                    assert!(r.error.is_none() && r.failure_kind.is_none());
                    assert_eq!(r.payload, Some(broken.as_bytes()));
                    assert_eq!(r.evidence.unwrap().matches[0].spans[0].start, 1);
                    handle = Some(r.hit.handle);
                },
            )
            .await
            .unwrap();
        assert_eq!(
            (
                stats.total,
                stats.raw_total,
                stats.emitted,
                stats.raw_emitted
            ),
            (3, 1, 3, 1)
        );
        let handle = handle.unwrap();
        assert_eq!(col.load_raw_bytes(handle).await.unwrap(), broken.as_bytes());
        assert_eq!(
            col.load_value(handle).await.unwrap(),
            crate::Value::from(broken)
        );
        assert_eq!(
            col.collect_evidence(&query, handle, &Default::default())
                .await
                .unwrap()
                .matches[0]
                .spans[0]
                .end,
            7
        );
    });
}

#[test]
fn whole_file_diagnostics_and_pages_are_independent() {
    runtime().block_on(async {
        let dir = Folder::new();
        let mut loader = JsonLoader::default();
        for (name, content) in [
            ("a", r#"{"id":"s","title":"needle"}"#),
            ("b", "!needle"),
            ("c", "NEEDLE-broken"),
        ] {
            let path = dir.0.join(name);
            fs::write(&path, content).unwrap();
            loader.locations.push((path, 0..content.len() as u64));
        }
        let col = FileCollection::build(loader, Settings::default(), workers(1))
            .await
            .unwrap();
        assert_eq!(col.failed_files().len(), 2);
        let mut query = Query::parse(r#""needle":i SORT BY @file.name DESC"#).unwrap();
        query.limit = Some(0);
        let options = RawQueryOptions {
            offset: 1,
            limit: Some(1),
            evidence: Some(Default::default()),
        };
        let stats = col
            .query(query)
            .delivery(FileDelivery::Bytes)
            .evidence_opt(None)
            .raw(options)
            .try_for_each_with_raw(
                |_| panic!("structured page empty"),
                |raw| {
                    assert_eq!(raw.hit.id, "b");
                    assert_eq!(raw.failure_kind, Some(FailureKind::Parse));
                    assert!(raw.error.is_some());
                    assert_eq!(raw.payload, Some(b"!needle".as_slice()));
                    assert_eq!(raw.evidence.unwrap().matches[0].spans[0].start, 1);
                    Ok::<_, ()>(())
                },
            )
            .await
            .unwrap();
        assert_eq!(
            (
                stats.total,
                stats.emitted,
                stats.raw_total,
                stats.raw_emitted
            ),
            (1, 0, 2, 1)
        );
        let result = col
            .search_failed("needle", CaseSensitivity::Insensitive)
            .await
            .unwrap();
        assert_eq!(result.len(), 2);
    });
}

#[test]
fn raw_root_predicates_work_with_a_configured_root_dictionary() {
    runtime().block_on(async {
        let folder = Folder::new();
        for whole_file_fallback in [false, true] {
            let mut loader = fixture(&folder, &[r#"{"id":"good","discarded":1}"#, "broken"]);
            loader.recover_lines = true;
            let col = FileCollection::build(
                loader,
                Settings {
                    fields: vec![crate::Path::default()],
                    ..Default::default()
                },
                BuildOptions {
                    index_failed_as_raw_text: whole_file_fallback,
                    ..workers(1)
                },
            )
            .await
            .unwrap();
            let query = Query::parse(r#"@root = "broken" && @record.raw = true"#).unwrap();
            let stats = col
                .query(query)
                .delivery(FileDelivery::Locator)
                .for_each(|_| {})
                .await
                .unwrap();
            assert_eq!((stats.total, stats.raw_total), (0, 1));
            assert!(col.failed_files().is_empty());
        }

        let loader = fixture(&folder, &[r#"{"id":"good","discarded":1}"#, "broken"]);
        let col = FileCollection::build(loader, Settings::default(), workers(1))
            .await
            .unwrap();
        assert_eq!(col.catalog().len(), 1);
        assert!(col.known_fields().is_empty());
    });
}

/// Build ten multi-record files in controlled physical order, with sortable numeric record IDs.
async fn page_fixture(dir: &Folder, per_file: usize, reverse: bool) -> FileCollection<JsonLoader> {
    use std::fmt::Write;
    let mut loader = JsonLoader {
        path_order: true,
        ordered_discovery: true,
        reject_scan: true,
        ..Default::default()
    };
    for index in 0..10 {
        let file = if reverse { 9 - index } else { index };
        let path = dir.0.join(file.to_string());
        let mut bytes = String::new();
        for x in file * per_file..(file + 1) * per_file {
            let start = bytes.len() as u64;
            let sample = x.is_multiple_of(10);
            writeln!(
                bytes,
                r#"{{"id":"{x}","x":{x},"sample":{sample},"group":1}}"#
            )
            .unwrap();
            loader
                .locations
                .push((path.clone(), start..bytes.len() as u64));
        }
        fs::write(path, bytes).unwrap();
    }
    let settings = Settings {
        fields: ["x", "sample", "group"].map(field).into(),
        auto_fts: false,
        ..Default::default()
    };
    let options = BuildOptions {
        segment_records: Some(64),
        ..workers(1)
    };
    FileCollection::build(loader, settings, options)
        .await
        .unwrap()
}

/// Compare returned locators with a full sort of the live, matching physical ordinals.
async fn assert_file_page(
    files: &FileCollection<JsonLoader>,
    filter: &str,
    offset: usize,
    limit: Option<usize>,
    matches: impl Fn(usize) -> bool,
    rank: impl Fn(usize) -> usize,
) {
    let catalog = files.catalog();
    let mut expected = Vec::new();
    for physical in 0..catalog.physical_len() {
        let hit = catalog.hit(physical);
        let x = hit.id.parse().unwrap();
        if !catalog.tombstones.is_deleted(hit.handle) && matches(x) {
            expected.push((rank(x), catalog.ordinal(physical), x));
        }
    }
    expected.sort_unstable();
    let mut query = if filter.is_empty() {
        Query::default()
    } else {
        Query::parse(filter).unwrap()
    };
    query.offset = offset as u64;
    query.limit = limit.map(|n| n as u64);
    let mut page = Vec::new();
    let summary = files
        .query(query)
        .delivery(FileDelivery::Locator)
        .for_each(|row| {
            page.push((
                row.hit.ordinal as usize,
                row.hit.id.parse::<usize>().unwrap(),
            ));
        })
        .await
        .unwrap();
    assert_eq!(summary.total as usize, expected.len(), "{filter}");
    assert_eq!(summary.scan_files_opened, 0);
    assert!(
        page.into_iter().eq(expected
            .into_iter()
            .skip(offset)
            .take(limit.unwrap_or(usize::MAX))
            .map(|(_, ordinal, id)| (ordinal, id))),
        "{filter}, offset {offset}, limit {limit:?}"
    );
}

async fn update_early_page_file(files: &mut FileCollection<JsonLoader>, dir: &Folder) {
    let path = dir.0.join("0");
    let bytes = fs::read_to_string(&path)
        .unwrap()
        .replacen("\"x\":0", "\"x\":9", 1);
    fs::write(&path, bytes).unwrap();
    let delta = files
        .apply_changes(FileMutation {
            updated: vec![path],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(delta.files_updated, 1);
    assert!(!files.catalog().is_monotonic());
}

#[test]
fn file_order_monotonic_detection() {
    runtime().block_on(async {
        let dir = Folder::new();
        let mut files = page_fixture(&dir, 3, false).await;
        assert!(files.catalog().is_monotonic());
        assert_eq!(files.remove_file(dir.0.join("2")), Some(3));
        assert!(files.catalog().is_monotonic());
        assert_file_page(&files, "", 3, None, |_| true, |_| 0).await;
        update_early_page_file(&mut files, &dir).await;
        assert_file_page(&files, "", 1, None, |_| true, |_| 0).await;
        assert!(!page_fixture(&dir, 3, true).await.catalog().is_monotonic());
    });
}

#[test]
fn input_order_page_matches_full_sort_oracle() {
    runtime().block_on(async {
        let dir = Folder::new();
        let mut files = page_fixture(&dir, 32, false).await;
        assert!(files.catalog().is_monotonic());
        assert_eq!(files.remove_file(dir.0.join("1")), Some(32));
        for (start, count) in [(0, Some(1)), (52, Some(50)), (63, None)] {
            assert_file_page(&files, "", start, count, |_| true, |_| 0).await;
        }
        let files = page_fixture(&dir, 5000, true).await;
        assert!(!files.catalog().is_monotonic());
        assert_file_page(&files, "", 17, Some(50), |_| true, |_| 0).await;
        // Every tenth row satisfies the streaming estimate. Large offsets force selection.
        for (start, count) in [
            (0, Some(50)),
            (800, Some(50)),
            (0, Some(4100)),
            (4090, Some(50)),
            (4500, None),
        ] {
            assert_file_page(
                &files,
                "sample = true",
                start,
                count,
                |x| x % 10 == 0,
                |_| 0,
            )
            .await;
        }
        // The small estimated page exhausts its probe budget before the final 5% of paths.
        assert_file_page(&files, "x >= 47500", 0, Some(5), |x| x >= 47500, |_| 0).await;
    });
}

#[test]
fn indexed_sort_file_page_large_tie_bucket() {
    runtime().block_on(async {
        let dir = Folder::new();
        let mut files = page_fixture(&dir, 600, false).await;
        for updated in [false, true] {
            if updated {
                update_early_page_file(&mut files, &dir).await;
            }
            assert_eq!(files.catalog().is_monotonic(), !updated);
            for desc in [false, true] {
                let sort = if desc {
                    "SORT BY group DESC"
                } else {
                    "SORT BY group ASC"
                };
                assert_file_page(&files, sort, 10, Some(25), |_| true, |_| 0).await;
            }
        }
    });
}

#[test]
fn indexed_sort_range_seek_on_file_collection() {
    runtime().block_on(async {
        let dir = Folder::new();
        let cache = Folder::new();
        let files = page_fixture(&dir, 64, true).await;
        files.clone().save(&cache.0).unwrap();
        let reopened = FileCollection::open(
            JsonLoader {
                path_order: true,
                reject_scan: true,
                ..Default::default()
            },
            files.settings.clone(),
            files.options,
            &cache.0,
            CacheOptions::default(),
        )
        .unwrap();
        for col in [&files, &reopened] {
            assert!(col.segments.len() > 1);
            for desc in [false, true] {
                let order = if desc { "DESC" } else { "ASC" };
                assert_file_page(
                    col,
                    &format!("x >= 100 && x < 200 SORT BY x {order}"),
                    5,
                    Some(20),
                    |x| (100..200).contains(&x),
                    |x| if desc { usize::MAX - x } else { x },
                )
                .await;
            }
        }
    });
}

#[test]
fn file_result_and_evidence_envelope_match_serde_schema() {
    runtime().block_on(async {
        let dir = Folder::new();
        let row = format!(
            r#"{{"id":"ok","text":"{} needle thread"}}"#,
            "padding ".repeat(120)
        );
        let broken = "{needle thread";
        let mut loader = fixture(&dir, &[&row, broken]);
        loader.recover_lines = true;
        let col = FileCollection::build(
            loader,
            Settings {
                auto_fts: true,
                ..Default::default()
            },
            workers(1),
        )
        .await
        .unwrap();
        let q = Query::parse(r#""needle" && "thread""#).unwrap();
        let opts = crate::JsonExportOptions {
            evidence: Some(Default::default()),
            ..Default::default()
        };
        let mut bytes = Vec::new();
        col.export_json(q.clone(), &opts, &crate::CancelToken::none(), &mut bytes)
            .await
            .unwrap();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        let mut handles = vec![];
        let mut raw_handle = None;
        col.query(q)
            .delivery(FileDelivery::BytesAndRecord)
            .evidence_opt(opts.evidence)
            .raw(Default::default())
            .for_each_with_raw(
                |r| {
                    handles.push(r.hit.handle);
                    let ev = r.evidence.unwrap();
                    assert!(ev.matches.iter().any(|m| m.value_start > 0));
                    assert_eq!(
                        doc[0]["matches"],
                        serde_json::to_value(&ev.matches).unwrap()
                    );
                    let matches: Vec<crate::FieldMatch> =
                        serde_json::from_value(doc[0]["matches"].clone()).unwrap();
                    assert_eq!(matches, ev.matches);
                },
                |raw| {
                    raw_handle = Some(raw.hit.handle);
                    check_raw_envelope(raw, broken);
                },
            )
            .await
            .unwrap();
        for (h, expected) in [
            (handles[0], serde_json::from_str(&row).unwrap()),
            (raw_handle.unwrap(), Value::from(broken)),
        ] {
            let text = col.load_json_string(h, &Default::default()).await.unwrap();
            let mut bytes = Vec::new();
            col.write_handle_json(h, &mut bytes, &Default::default())
                .await
                .unwrap();
            assert_eq!(text.as_bytes(), bytes);
            assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), expected);
        }
    });
}

fn check_raw_envelope(mut raw: RawFallbackResult, broken: &str) {
    raw.failure_kind = Some(FailureKind::Parse);
    raw.error = Some("broken line");
    let mut s = crate::JsonStreamWriter::new(Vec::new(), Default::default(), Default::default());
    s.write_raw_fallback_result(None, &raw).unwrap();
    let arr: Value = serde_json::from_slice(&s.finish().unwrap()).unwrap();
    assert_eq!(arr[0]["failure_kind"], "parse");
    assert_eq!(arr[0]["error"], "broken line");
    assert_eq!(arr[0]["raw"], broken);
}

/// Execute identical requests against indexed and unindexed snapshots and retain page order.
async fn forward_test_page(
    col: &FileCollection<JsonLoader>,
    query: &str,
    delivery: FileDelivery,
) -> Result<(Vec<String>, FileQuerySummary), ExecuteError<()>> {
    let mut q = Query::parse(query).unwrap();
    q.offset = 5;
    q.limit = Some(20);
    let mut ids = Vec::new();
    let summary = col
        .query(q)
        .delivery(delivery)
        .for_each(|row| {
            ids.push(row.hit.id.to_owned());
        })
        .await?;
    Ok((ids, summary))
}

#[test]
fn forward_prefix_collated_and_small_set_sorts_match_scanned_pages() {
    runtime().block_on(async {
        let dir = Folder::new();
        let rows: Vec<_> = (0..640)
            .map(|i| {
                let mut row = serde_json::json!({"id":i.to_string(),"group":i%3,
                "sample":i%25==0,"name":(["Ä","a","Z","á"][i%4])});
                if i % 7 != 0 {
                    row["rank"] = (i % 11).into();
                }
                row.to_string()
            })
            .collect();
        let lines: Vec<_> = rows.iter().map(String::as_str).collect();
        let settings = Settings {
            fields: ["group", "rank", "sample", "name"].map(field).into(),
            auto_fts: false,
            ..Default::default()
        };
        let build = BuildOptions {
            segment_records: Some(64),
            ..workers(1)
        };
        let mut loader = fixture(&dir, &lines);
        let oracle_loader = fixture(&dir, &lines);
        loader.reject_scan = true;
        let indexed = FileCollection::build(loader, settings, build)
            .await
            .unwrap();
        assert_eq!(indexed.segments.len(), 10);
        let oracle = FileCollection::build(oracle_loader, Settings::default(), build)
            .await
            .unwrap();
        let queries = [
            "SORT BY group ASC, rank DESC",
            "SORT BY @file.size ASC, rank ASC",
            "sample = true SORT BY rank ASC",
            "sample = true SORT BY rank DESC",
            #[cfg(feature = "locale-sort")]
            r#"SORT BY name COLLATE "und-u-ks-level1" ASC"#,
            #[cfg(feature = "locale-sort")]
            r#"SORT BY name COLLATE "und-u-ks-level1" DESC"#,
        ];
        for query in queries {
            for delivery in [FileDelivery::Locator, FileDelivery::Bytes] {
                let (want, base) = forward_test_page(&oracle, query, delivery).await.unwrap();
                let (got, s) = forward_test_page(&indexed, query, delivery).await.unwrap();
                assert_eq!((got, s.total), (want, base.total), "{query}");
                assert_eq!(s.scan_files_opened, 0, "{query}");
            }
        }
    });
}

#[test]
fn forward_sort_preserves_container_errors_and_implicit_array_fallback() {
    runtime().block_on(async {
        let dir = Folder::new();
        let lines = [
            r#"{"id":"a","group":1,"rank":{},"items":[{"val":8}]}"#,
            r#"{"id":"b","group":1,"rank":1,"items":[{"val":2}]}"#,
        ];
        for fields in [
            vec![],
            vec![field("group"), field("rank"), "items.val".parse().unwrap()],
        ] {
            let col = FileCollection::build(
                fixture(&dir, &lines),
                Settings {
                    fields,
                    auto_fts: false,
                    ..Default::default()
                },
                workers(1),
            )
            .await
            .unwrap();
            let bad = Query::parse("SORT BY group, rank").unwrap();
            assert!(matches!(
                col.query(bad)
                    .delivery(FileDelivery::Locator)
                    .try_for_each(|_| Ok::<_, ()>(()))
                    .await,
                Err(ExecuteError::Query(Error::ContainerSortKey { ordinal: 0 }))
            ));
            let mut ids = Vec::new();
            let s = col
                .query(Query::parse("SORT BY items.val").unwrap())
                .delivery(FileDelivery::Locator)
                .for_each(|r| {
                    ids.push(r.hit.id.to_owned());
                })
                .await
                .unwrap();
            assert_eq!(ids, ["a", "b"]);
            assert!(s.scan_files_opened > 0);
        }
    });
}

#[test]
#[cfg(feature = "locale-sort")]
fn scanned_filter_retains_bytes_while_collation_uses_indexed_keys() {
    runtime().block_on(async {
        let dir = Folder::new();
        let col = FileCollection::build(
            fixture(&dir, &ROWS),
            Settings {
                fields: vec![field("title")],
                auto_fts: false,
                ..Default::default()
            },
            workers(1),
        )
        .await
        .unwrap();
        let mut query = Query::parse(r#"note = "Straße" SORT BY title COLLATE "de" DESC"#).unwrap();
        query.limit = Some(1);
        let mut ids = Vec::new();
        let summary = col
            .query(query)
            .delivery(FileDelivery::Bytes)
            .for_each(|row| {
                ids.push(row.hit.id.to_owned());
            })
            .await
            .unwrap();
        assert_eq!(ids, ["b"]);
        assert_eq!(summary.total, 2);
        assert!(summary.candidates_scanned > 0);
        assert!(summary.payload_bytes_reused > 0);
    });
}

/// Test record emitting a duplicate object key (`rank` twice) as streaming JSON parsers do.
struct DupRankRecord {
    group: u32,
    first_rank: u32,
    second_rank: u32,
}

impl Record for DupRankRecord {
    fn read(&self, emit: &mut crate::Visitor<'_>) -> Result<(), Error> {
        let g = crate::Value::Number(self.group.to_string().into());
        let r1 = crate::Value::Number(self.first_rank.to_string().into());
        let r2 = crate::Value::Number(self.second_rank.to_string().into());
        if emit(crate::Event::Object)?.is_break() {
            return Ok(());
        }
        if emit(crate::Event::Field("group", &g))?.is_break() {
            return Ok(());
        }
        if emit(crate::Event::Field("rank", &r1))?.is_break() {
            return Ok(());
        }
        let _ = emit(crate::Event::Field("rank", &r2))?;
        Ok(())
    }
}

#[test]
fn duplicate_object_key_falls_back_from_forward_sort() {
    runtime().block_on(async {
        let dir = Folder::new();
        let mut col = FileCollection::build(
            fixture(&dir, &[r#"{"id":"seed","group":1,"rank":5}"#]),
            Settings {
                fields: vec![field("group"), field("rank")],
                auto_fts: false,
                ..Default::default()
            },
            workers(1),
        )
        .await
        .unwrap();
        assert!(
            col.indexes[1]
                .field_index()
                .unwrap()
                .is_single_valued_forward()
        );
        let dup = DupRankRecord {
            group: 1,
            first_rank: 1,
            second_rank: 9,
        };
        col.add_record("dup", br#"{"id":"dup","group":1,"rank":9}"#, &[], &dup)
            .unwrap();
        assert!(
            !col.indexes[1]
                .field_index()
                .unwrap()
                .is_single_valued_forward()
        );
        let mut ids = Vec::new();
        let summary = col
            .query(Query::parse("SORT BY group ASC, rank DESC").unwrap())
            .delivery(FileDelivery::Locator)
            .for_each(|r| {
                ids.push(r.hit.id.to_owned());
            })
            .await
            .unwrap();
        assert_eq!(ids, ["dup", "seed"]);
        assert_eq!(summary.total, 2);
        assert!(summary.candidates_scanned > 0);
    });
}

#[test]
fn file_query_builder_collect_count_raw_and_cancel() {
    runtime().block_on(async {
        let folder = Folder::new();
        let good = r#"{"id":"ok","title":"needle"}"#;
        let broken = "{needle!!";
        let mut loader = fixture(&folder, &[good, broken, good, good]);
        loader.recover_lines = true;
        let col = FileCollection::build(loader, Settings::new(), workers(1))
            .await
            .unwrap();
        let query = || col.parse_query("/needle/").unwrap();
        let page = query()
            .delivery(FileDelivery::BytesAndRecord)
            .offset(1)
            .limit(3)
            .evidence(Default::default())
            .raw(Default::default())
            .collect()
            .await
            .unwrap();
        assert_eq!(
            (
                page.summary.total,
                page.summary.emitted,
                page.summary.raw_emitted
            ),
            (3, 2, 1)
        );
        for result in page.hits {
            assert_eq!(result.hit.id, "ok");
            assert_eq!(result.payload.as_deref(), Some(good.as_bytes()));
            assert!(result.record.is_some() && result.evidence.is_some());
        }
        assert!(page.raw[0].hit.is_raw_fallback);
        assert_eq!(page.raw[0].payload.as_deref(), Some(broken.as_bytes()));
        assert_eq!(query().count().await.unwrap(), 3);
        assert_eq!(
            query()
                .for_each(|r| assert_eq!(r.hit.id, "ok"))
                .await
                .unwrap()
                .emitted,
            3
        );
        let mut raw = 0;
        query()
            .raw(Default::default())
            .for_each_with_raw(|_| {}, |_| raw += 1)
            .await
            .unwrap();
        assert_eq!(raw, 1);
        assert!(matches!(
            query().try_for_each(|_| Err("stop")).await,
            Err(crate::ExecuteError::Callback("stop"))
        ));
        let source = crate::CancelSource::new();
        source.cancel();
        assert!(matches!(
            query().cancel(&source.token()).for_each(|_| panic!()).await,
            Err(Error::Cancelled)
        ));
    });
}

#[test]
fn catalog_visibility_helpers_partition_structured_raw_and_tombstones() {
    runtime().block_on(async {
        let folder = Folder::new();
        let good = r#"{"id":"ok","title":"needle"}"#;
        let broken = "{needle!!";
        let mut loader = JsonLoader::default();
        for (idx, body) in [good, broken, good].into_iter().enumerate() {
            let path = folder.0.join(format!("row_{idx}.json"));
            fs::write(&path, body).unwrap();
            loader.locations.push((path, 0..body.len() as u64));
        }
        loader.recover_lines = true;
        let mut col = FileCollection::build(loader, Settings::new(), workers(1))
            .await
            .unwrap();
        let h0 = col.catalog().hit(0).handle;
        let h1 = col.catalog().hit(1).handle;
        let h2 = col.catalog().hit(2).handle;
        let path0 = col.catalog().hit(0).path.into_owned();
        // Remove the first structured file so all three states coexist:
        // slot 0 = tombstoned structured, slot 1 = live raw fallback, slot 2 = live structured.
        assert_eq!(col.remove_file(&path0), Some(1));

        let catalog = col.catalog();
        assert!(!catalog.is_live_structured(h0));
        assert!(!catalog.is_live_structured(h1));
        assert!(catalog.is_live_structured(h2));

        let mut ordinals = vec![0, 1, 2];
        catalog.retain_live_structured(&mut ordinals);
        assert_eq!(ordinals, vec![2]);

        let mut slots = crate::storage::Slots::all(3);
        catalog.live_structured_slots(0, &mut slots);
        assert_eq!(slots.iter().collect::<Vec<_>>(), vec![2]);

        let mask = catalog.live_structured_mask(0, 3).unwrap();
        assert_eq!(mask.iter().collect::<Vec<_>>(), vec![2]);

        let mut hits = vec![crate::query::execute::SegmentHits {
            segment: col.segments[0],
            slots: {
                let mut s = crate::storage::Slots::default();
                s.insert(1);
                s.insert(2);
                s
            },
        }];
        let mut raw_out = Vec::new();
        assert_eq!(
            catalog.split_raw_segment_hits(&mut hits, Some(&mut raw_out)),
            1
        );
        assert_eq!(raw_out, vec![1]);
        assert_eq!(hits[0].slots.iter().collect::<Vec<_>>(), vec![2]);

        let mut verified: Vec<super::scan::Verified> =
            vec![(1, Ok(Box::new([]))), (2, Ok(Box::new([])))];
        let mut raw_verified = Vec::new();
        assert_eq!(
            catalog.split_raw_verified(&mut verified, Some(&mut raw_verified)),
            1
        );
        assert_eq!(raw_verified, vec![1]);
        assert_eq!(verified.len(), 1);
        assert_eq!(verified[0].0, 2);
    });
}

#[path = "custom_fts_scan.test.rs"]
mod custom_fts_scan;

#[path = "tags.test.rs"]
mod tags;

#[test]
fn schema_scan_keeps_all_windows_of_one_file_on_one_reader() {
    let dir = Folder::new();
    let rows: Vec<_> = (0..256)
        .map(|i| format!(r#"{{"id":"{i}","n":{i}}}"#))
        .collect();
    let lines: Vec<_> = rows.iter().map(String::as_str).collect();
    let schema = Arc::new(
        serde_json::from_str::<crate::Schema>(
            r#"{"type":"object","fields":{"n":{"type":"integer","unique":true}}}"#,
        )
        .unwrap()
        .compile()
        .unwrap(),
    );
    runtime().block_on(async {
        let options = BuildOptions {
            segment_records: Some(64),
            ..workers(8)
        };
        let col = FileCollection::build(fixture(&dir, &lines), Settings::default(), options)
            .await
            .unwrap();
        let summary = col
            .validate(
                schema,
                crate::SchemaOptions::default(),
                None,
                &crate::CancelToken::none(),
            )
            .await
            .unwrap();
        assert_eq!(
            (
                summary.valid,
                summary.candidates_scanned,
                summary.files_opened
            ),
            (256, 256, 1)
        );
    });
}
