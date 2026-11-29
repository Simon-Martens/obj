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
    opened: Mutex<Vec<PathBuf>>,
    pointers: Mutex<Vec<(u64, usize)>>,
    reject_scan: bool,
    scanned: Mutex<Vec<u64>>,
}
impl FileLoader for JsonLoader {
    type Scratch = String;
    async fn files(&self) -> Result<Vec<PathBuf>, Error> {
        let mut seen = std::collections::HashSet::new();
        Ok(self
            .locations
            .iter()
            .filter(|(path, _)| seen.insert(path))
            .map(|(p, _)| p.clone())
            .collect())
    }
    async fn records(
        &self,
        input: FileInput<'_>,
        _: &mut String,
        mut emit: impl FnMut(Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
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
            let value: Value =
                crate::helpers::json_from_slice(bytes).map_err(|e| Error::Reader(e.to_string()))?;
            emit(r.clone(), value["id"].as_str().unwrap(), &value)?;
        }
        Ok(())
    }
    async fn scan(
        &self,
        query: ScanQuery<'_>,
        bytes: &[u8],
        scratch: &mut String,
    ) -> Result<ScanResult, Error> {
        if self.reject_scan {
            return Err(Error::Reader("scan failed".into()));
        }
        if let Some(gate) = &self.scan_gate {
            gate.wait().await;
        }
        let row: Value =
            crate::helpers::json_from_slice(bytes).map_err(|e| Error::Reader(e.to_string()))?;
        self.scanned.lock().unwrap().push(query.hit().ordinal);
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
            };
            let direct = Collection::build(&rows, settings.clone()).unwrap();
            let files = FileCollection::build(fixture(&folder, &ROWS), settings, workers(2))
                .await
                .unwrap();
            let hit = files.catalog().metadata("a").unwrap();
            assert_eq!(
                files.catalog().record_id(hit.path, hit.range.clone()),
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
                    needle: "STRASSE".into(),
                    case: CaseSensitivity::Insensitive,
                }],
                ..Default::default()
            });
            for mut query in queries {
                for sort in [None, Some("rank"), Some("title")] {
                    query.sort = sort.map(|name| Sort {
                        path: field(name),
                        direction: SortDirection::Descending,
                    });
                    for offset in [0, 1] {
                        query.offset = offset;
                        query.limit = Some(2);
                        let mut expected = Vec::new();
                        let summary = direct
                            .execute(&query, |h| {
                                expected.push(h.ordinal);
                                Ok::<_, ()>(())
                            })
                            .unwrap();
                        let mut actual = Vec::new();
                        assert_eq!(
                            files
                                .execute(query.clone(), |h| {
                                    actual.push(h.ordinal);
                                    Ok::<_, ()>(())
                                })
                                .await
                                .unwrap(),
                            summary
                        );
                        assert_eq!(actual, expected);
                    }
                }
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
            },
            workers(1),
        )
        .await
        .unwrap();
        fs::write(path, "changed").unwrap();
        let mut exact = Query::parse(r#"rank = "2""#).unwrap();
        exact.sort = Some(Sort {
            path: field("rank"),
            direction: SortDirection::Ascending,
        });
        assert_eq!(
            files
                .execute(exact, |_| Ok::<_, ()>(()))
                .await
                .unwrap()
                .total,
            2
        );
        assert!(matches!(
            files
                .execute(Query::parse(r#""Faust""#).unwrap(), |_| Ok::<_, ()>(()))
                .await,
            Err(ExecuteError::Query(Error::StaleSource(_)))
        ));
    });
}

#[test]
fn invalid_inputs_fail_without_a_partial_catalog() {
    let folder = Folder::new();
    runtime().block_on(async {
        let empty = FileCollection::build(JsonLoader::default(), Settings::default(), workers(2))
            .await
            .unwrap();
        assert!(empty.catalog().is_empty());
        for failure in 0..5 {
            let mut loader = fixture(&folder, &ROWS);
            match failure {
                0 => loader.locations.push(loader.locations[0].clone()),
                1 => loader.locations[0].1.end = u64::MAX,
                2 => loader.locations[0].1.start = u64::MAX,
                3 => loader = fixture(&folder, &[ROWS[0], ROWS[0]]),
                _ => loader.locations[0].1.end = 1,
            }
            assert!(
                FileCollection::build(loader, Settings::default(), workers(2))
                    .await
                    .is_err()
            );
        }
        let mut loader = fixture(&folder, &ROWS);
        loader.reject_scan = true;
        let files = FileCollection::build(loader, Settings::default(), workers(2))
            .await
            .unwrap();
        assert!(matches!(
            files
                .execute(Query::parse(r#""Faust""#).unwrap(), |_| Ok::<_, ()>(()))
                .await,
            Err(ExecuteError::Query(Error::Reader(_)))
        ));
        assert_eq!(
            files.execute(Query::default(), |_| Err("stop")).await,
            Err(ExecuteError::Callback("stop"))
        );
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
            let id = files.catalog().record_id(path, range.clone()).unwrap();
            assert_eq!(
                files.catalog().metadata(id).unwrap().ordinal,
                ordinal as u64
            );
        }
        let mut hits = Vec::new();
        files
            .execute(Query::parse("flag = true").unwrap(), |h| {
                hits.push(h.ordinal);
                Ok::<_, ()>(())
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
            send(files.execute(Query::parse(r#""a""#).unwrap(), |h| {
                ids.push(h.id.to_owned());
                Ok::<_, ()>(())
            }))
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
fn read_ahead_reuses_two_buffers_across_successive_batches() {
    let folder = Folder::new();
    runtime().block_on(async {
        let mut loader = JsonLoader::default();
        for n in 0..256 {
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
        assert_eq!(addresses.len(), 256);
        assert_ne!(addresses[0].1, addresses[64].1);
        assert_eq!(addresses[0].1, addresses[128].1);
        assert_eq!(addresses[64].1, addresses[192].1);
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
                .execute(Query::parse(r#"!("abc")"#).unwrap(), |hit| {
                    hits.push(hit.id);
                    Ok::<_, ()>(())
                })
                .await
                .unwrap();
            assert_eq!(hits, ["large", "false"]);
            assert_eq!(files.catalog().metadata("real").unwrap().ordinal, 0);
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
            },
            workers(2),
        )
        .await
        .unwrap();
        let mut query =
            Query::parse(r#"rank = "2" && ("Faust" || "Else") && !("missing")"#).unwrap();
        query.sort = Some(Sort {
            path: field("note"),
            direction: SortDirection::Ascending,
        });
        let mut ids = Vec::new();
        files
            .execute(query, |hit| {
                ids.push(hit.id);
                Ok::<_, ()>(())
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
            },
            workers(2),
        )
        .await
        .unwrap();
        let mut query = Query::parse(r#"rank = "2" || "FaXs""#).unwrap();
        query.sort = Some(Sort {
            path: field("title"),
            direction: SortDirection::Ascending,
        });
        for (offset, expected) in [(3, vec![1, 3]), (2, vec![0, 1, 2, 3])] {
            query.offset = offset;
            let summary = files
                .execute(query.clone(), |_| Ok::<_, ()>(()))
                .await
                .unwrap();
            assert_eq!(summary.total, 3);
            let mut seen = std::mem::take(&mut *files.loader.scanned.lock().unwrap());
            seen.sort_unstable();
            assert_eq!(seen, expected);
        }
    });
}

#[test]
fn prefetch_can_finish_while_current_bytes_are_borrowed() {
    use super::read_ahead::{ReadAhead, ReadBudget};
    let folder = Folder::new();
    let paths = [folder.0.join("first"), folder.0.join("second")];
    fs::write(&paths[0], b"one").unwrap();
    fs::write(&paths[1], b"two").unwrap();
    let sources = Arc::new(Sources::new(paths.to_vec(), false).unwrap());
    let (done, received) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        runtime().block_on(async {
            let mut reads = ReadAhead::new(Arc::new(ReadBudget::new(1)), sources.clone());
            reads.start(0..1);
            let mut first = reads.receive().await.unwrap();
            reads.prefetch(&mut first.input, 1..2);
            let first_bytes = first.input.record(&sources, 0, 0).bytes;
            let second = reads.receive().await.unwrap();
            assert_eq!(first_bytes, b"one");
            assert_eq!(second.input.record(&sources, 1, 0).bytes, b"two");
        });
        done.send(()).unwrap();
    });
    received
        .recv_timeout(std::time::Duration::from_secs(15))
        .unwrap();
    thread.join().unwrap();
}

#[test]
fn oversized_successors_keep_file_order_with_one_blocking_thread() {
    let (done, received) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let folder = Folder::new();
        runtime().block_on(async {
            let mut loader = JsonLoader::default();
            for n in 0..12 {
                let id = n.to_string();
                let row = format!(r#"{{"id":"{id}"}}"#);
                let path = folder.0.join(id);
                fs::write(&path, &row).unwrap();
                if n % 3 != 2 {
                    fs::OpenOptions::new()
                        .write(true)
                        .open(&path)
                        .unwrap()
                        .set_len(read::WINDOW + 1)
                        .unwrap();
                }
                loader.locations.push((path, 0..row.len() as u64));
            }
            let files = FileCollection::build(loader, Settings::default(), workers(2))
                .await
                .unwrap();
            for n in 0..12 {
                assert_eq!(files.catalog().metadata(&n.to_string()).unwrap().ordinal, n);
            }
        });
        done.send(()).unwrap();
    });
    received
        .recv_timeout(std::time::Duration::from_secs(15))
        .unwrap();
    thread.join().unwrap();
}
