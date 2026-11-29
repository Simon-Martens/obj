use super::*;
use crate::{
    CaseSensitivity, Collection, ExecuteError, PathStep, Sort, SortDirection, helpers::scan_bytes,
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

/// Discovers known fixture ranges. ID and logical data are parsed in the open callback.
#[derive(Default)]
struct JsonLoader {
    locations: Vec<(PathBuf, Range<u64>)>,
    gate: Option<(Gate, Gate)>,
    pointers: Mutex<Vec<(u64, usize)>>,
    reject_scan: bool,
}
impl FileLoader for JsonLoader {
    type Scratch = String;
    async fn discover(&self, out: &mut Discovery) -> Result<(), Error> {
        for (path, range) in &self.locations {
            out.push(path, range.clone())?;
        }
        Ok(())
    }
    async fn open<T: Send>(
        &self,
        input: FileInput<'_>,
        _: &mut String,
        emit: impl FnOnce(&str, &dyn Record) -> Result<T, Error> + Send,
    ) -> Result<T, Error> {
        if let Some((gate, _)) = &self.gate {
            gate.wait().await;
        }
        self.pointers
            .lock()
            .unwrap()
            .push((input.range.start, input.bytes.as_ptr() as usize));
        let value: Value = crate::helpers::json_from_slice(input.bytes)
            .map_err(|e| Error::Reader(e.to_string()))?;
        emit(value["id"].as_str().unwrap(), &value)
    }
    async fn scan(
        &self,
        query: ScanQuery<'_>,
        batch: Candidates<'_>,
        scratch: &mut String,
        matched: &mut [bool],
    ) -> Result<(), Error> {
        if self.reject_scan {
            return Err(Error::Reader("scan failed".into()));
        }
        if let Some((_, gate)) = &self.gate {
            gate.wait().await;
        }
        for ((_, bytes), out) in batch.iter().zip(matched) {
            let value: Value =
                crate::helpers::json_from_slice(bytes).map_err(|e| Error::Reader(e.to_string()))?;
            // This fixture contains string-valued fields. Search their decoded values only.
            *out = if let Some(text) = query.text {
                let mut yes = false;
                for span in value
                    .as_object()
                    .unwrap()
                    .values()
                    .filter_map(Value::as_str)
                {
                    yes |= scan_bytes(text, span.as_bytes(), scratch)?;
                }
                yes
            } else {
                query.matches_record(&value, scratch)?
            };
        }
        Ok(())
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
fn parallel_callbacks_borrow_the_same_mapping_and_keep_discovery_order() {
    if workers(2).workers(2) < 2 {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let folder = Folder::new();
        runtime().block_on(async {
            let mut loader = fixture(&folder, &ROWS[..2]);
            loader.gate = Some((Gate::new(), Gate::new()));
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
