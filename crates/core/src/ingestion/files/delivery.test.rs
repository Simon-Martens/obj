//! Byte delivery through the public query API, with deterministic one-worker budgets.
use super::*;

/// Compare the complete ordered page to independent fixture bytes, and check accounting.
async fn check_page(
    files: &FileCollection<JsonLoader>,
    query: Query<'static>,
    delivery: FileDelivery,
    rows: &[&str],
    ordinals: &[usize],
) -> FileQuerySummary {
    let mut count = 0;
    let mut bytes = 0;
    fn send<T: Send>(future: T) -> T {
        future
    }
    let summary = send(
        files
            .query(query)
            .delivery(delivery)
            .try_for_each(|result| {
                let ordinal = ordinals[count];
                let expected = rows[ordinal].as_bytes();
                assert_eq!(result.hit.ordinal as usize, ordinal);
                assert_eq!(
                    result.hit.range.end - result.hit.range.start,
                    expected.len() as u64
                );
                match delivery {
                    FileDelivery::Locator => {
                        assert!(result.payload.is_none());
                        assert!(result.record.is_none());
                    }
                    FileDelivery::Bytes => {
                        assert_eq!(result.payload.unwrap(), expected);
                        assert!(result.record.is_none());
                        bytes += expected.len() as u64;
                    }
                    FileDelivery::Record => {
                        assert!(result.payload.is_none());
                        assert!(result.record.is_some());
                        bytes += expected.len() as u64;
                    }
                    FileDelivery::BytesAndRecord => {
                        assert_eq!(result.payload.unwrap(), expected);
                        assert!(result.record.is_some());
                        bytes += expected.len() as u64;
                    }
                }
                count += 1;
                Ok::<_, ()>(())
            }),
    )
    .await
    .unwrap();
    assert_eq!(count, ordinals.len());
    assert_eq!(summary.emitted, count as u64);
    assert_eq!(summary.revision, files.revision());
    assert!(summary.complete);
    assert_eq!(summary.first_hit_ns.is_some(), count > 0);
    assert!(summary.first_hit_ns.unwrap_or(0) <= summary.elapsed_ns);
    assert_eq!(
        summary.payload_bytes_read + summary.payload_bytes_reused,
        bytes
    );
    if count == 0 || delivery == FileDelivery::Locator {
        assert_eq!(summary.delivery_files_opened, 0);
    }
    summary
}

#[test]
fn deferred_workers_overlap_after_pending_hits_fill_the_byte_budget() {
    if workers(2).workers(2) < 2 {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let folder = Folder::new();
        runtime().block_on(async {
            const PENDING: usize = 32;
            let mut records = Vec::new();
            for i in 0..PENDING + 2 {
                let certain = i >= PENDING;
                let mut row =
                    format!(r#"{{"id":"{i}","order":{i},"certain":{certain},"text":"yes"}}"#);
                if !certain {
                    // Each worker's 16 pending hits exactly fill its four MiB share.
                    row.extend(std::iter::repeat_n(' ', read::WINDOW as usize - row.len()));
                }
                records.push(row);
            }
            let rows: Vec<_> = records.iter().map(String::as_str).collect();
            let mut loader = fixture(&folder, &rows);
            loader.scan_gate = Some(Gate::new());
            loader.deferred_gate = Some((PENDING as u64, Gate::new()));
            let settings = Settings {
                auto_fts: false,
                fields: vec![field("certain")],
                ..Default::default()
            };
            let files = FileCollection::build(loader, settings, workers(2))
                .await
                .unwrap();
            let mut query = Query::parse(r#"certain = true || text = "yes""#).unwrap();
            query.sort = vec![Sort {
                collation: None,
                path: field("order").into(),
                direction: SortDirection::Ascending,
            }];
            query.offset = 2;
            let page = (2..rows.len()).collect::<Vec<_>>();
            let summary = check_page(&files, query, FileDelivery::Bytes, &rows, &page).await;
            assert_eq!(summary.candidates_scanned, rows.len() as u64);
            assert_eq!(
                summary.payload_bytes_reused,
                (PENDING as u64 - 2) * read::WINDOW
            );
            assert_eq!(
                summary.payload_bytes_read,
                (rows[PENDING].len() + rows[PENDING + 1].len()) as u64
            );
            assert_eq!(summary.delivery_files_opened, 1);
        });
        tx.send(()).unwrap();
    });
    rx.recv_timeout(std::time::Duration::from_secs(15))
        .expect("two deferred workers must reach the gate");
    thread.join().unwrap();
}

#[test]
fn packed_records_use_scan_bytes_or_one_delivery_open() {
    let folder = Folder::new();
    let rows: Vec<_> = (0..80)
        .map(|n| format!(r#"{{"id":"{n}","title":"needle","group":1}}"#))
        .collect();
    let rows: Vec<_> = rows.iter().map(String::as_str).collect();
    runtime().block_on(async {
        for mapped in [false, true] {
            let loader = fixture(&folder, &rows);
            let settings = Settings {
                auto_fts: false,
                fields: vec![field("group")],
                ..Default::default()
            };
            let files = if mapped {
                // This private input stays immutable until the mapped collection drops.
                unsafe { FileCollection::build_mapped(loader, settings, workers(1)) }.await
            } else {
                FileCollection::build(loader, settings, workers(1)).await
            }
            .unwrap();
            for filter in [r#""needle""#, r#"title = "needle""#] {
                let mut query = Query::parse(filter).unwrap();
                query.limit = Some(10);
                let ordinals: Vec<_> = (0..10).collect();
                for mode in [FileDelivery::Locator, FileDelivery::Bytes] {
                    let summary = check_page(&files, query.clone(), mode, &rows, &ordinals).await;
                    assert_eq!(summary.candidates_scanned, 80);
                    assert!(summary.scan_files_opened > 0);
                    assert_eq!(summary.delivery_files_opened, 0);
                    assert_eq!(summary.payload_bytes_read, 0);
                }
            }
            let mut query = Query::parse("group = 1").unwrap();
            query.sort = vec![Sort {
                collation: None,
                path: field("group").into(),
                direction: SortDirection::Descending,
            }];
            for limit in [20, 80] {
                query.limit = Some(limit);
                let ordinals: Vec<_> = (0..limit as usize).collect();
                let summary =
                    check_page(&files, query.clone(), FileDelivery::Bytes, &rows, &ordinals).await;
                assert_eq!(
                    (summary.candidates_scanned, summary.scan_files_opened),
                    (0, 0)
                );
                assert_eq!(summary.payload_bytes_reused, 0);
                // The 80-record page crosses the 64-slot window boundary in the same file.
                assert_eq!(summary.delivery_files_opened, 1);
            }
            for (offset, limit) in [(0, Some(0)), (80, None)] {
                query.offset = offset;
                query.limit = limit;
                let summary =
                    check_page(&files, query.clone(), FileDelivery::Bytes, &rows, &[]).await;
                assert_eq!(summary.total, 80);
            }
        }
    });
}

#[test]
fn top_k_prefers_present_keys_and_unbounded_page_falls_back_within_budget() {
    let folder = Folder::new();
    let padding = " ".repeat(100 * 1024);
    let mut rows = Vec::new();
    let mut loader = JsonLoader::default();
    for i in 0..120 {
        // Initially fill the heap with missing keys. Later ties use input order.
        let rank = if i < 20 {
            String::new()
        } else {
            format!(r#","rank":{}"#, i / 2)
        };
        let row = format!(r#"{{"id":"{i}","text":"needle"{rank}}}{padding}"#);
        let path = folder.0.join(format!("{i:03}"));
        fs::write(&path, &row).unwrap();
        loader.locations.push((path, 0..row.len() as u64));
        rows.push(row);
    }
    let rows: Vec<_> = rows.iter().map(String::as_str).collect();
    runtime().block_on(async {
        let files = FileCollection::build(
            loader,
            Settings {
                fields: vec![],
                auto_fts: false,
                ..Default::default()
            },
            workers(1),
        )
        .await
        .unwrap();
        let mut query = Query::parse(r#""needle""#).unwrap();
        query.limit = Some(5);
        let page = check_page(
            &files,
            query.clone(),
            FileDelivery::Bytes,
            &rows,
            &[0, 1, 2, 3, 4],
        )
        .await;
        assert_eq!(page.delivery_files_opened, 0);
        assert_eq!(page.payload_bytes_read, 0);

        for (direction, expected) in [
            (
                SortDirection::Ascending,
                vec![20, 21, 22, 23, 24, 25, 26, 27, 28, 29],
            ),
            (
                SortDirection::Descending,
                vec![118, 119, 116, 117, 114, 115, 112, 113, 110, 111],
            ),
        ] {
            query.limit = Some(10);
            query.sort = vec![Sort {
                collation: None,
                path: field("rank").into(),
                direction,
            }];
            let page =
                check_page(&files, query.clone(), FileDelivery::Bytes, &rows, &expected).await;
            assert!(page.scan_files_opened > 0);
            assert_eq!(
                (page.delivery_files_opened, page.payload_bytes_read),
                (0, 0)
            );
        }
        query.sort.clear();
        query.limit = None;
        let expected: Vec<_> = (0..rows.len()).collect();
        let page = check_page(&files, query, FileDelivery::Bytes, &rows, &expected).await;
        assert!(page.payload_bytes_reused > 0 && page.payload_bytes_reused <= 8 * 1024 * 1024);
        assert!(page.payload_bytes_read > 0 && page.delivery_files_opened > 0);
    });
}

#[test]
fn certain_and_scanned_hits_are_interleaved_in_page_order() {
    let folder = Folder::new();
    let mut loader = JsonLoader::default();
    for (i, row) in ROWS.iter().enumerate() {
        let path = folder.0.join(i.to_string());
        fs::write(&path, row).unwrap();
        loader.locations.push((path, 0..row.len() as u64));
    }
    runtime().block_on(async {
        let files = FileCollection::build(
            loader,
            Settings {
                auto_fts: false,
                fields: vec![field("rank")],
                ..Default::default()
            },
            workers(1),
        )
        .await
        .unwrap();
        let query = Query::parse(r#"rank = "2" || "FaXs""#).unwrap();
        let summary = check_page(&files, query, FileDelivery::Bytes, &ROWS, &[0, 1, 2]).await;
        assert_eq!(summary.delivery_files_opened, 2);
        assert_eq!(summary.payload_bytes_reused, ROWS[1].len() as u64);
        assert_eq!(
            summary.payload_bytes_read,
            (ROWS[0].len() + ROWS[2].len()) as u64
        );
    });
}

#[test]
fn oversized_records_use_fallback_and_callback_error_prevents_next_window() {
    let folder = Folder::new();
    let big = format!(
        r#"{{"id":"large","text":"needle"}}{}"#,
        " ".repeat(300 * 1024)
    );
    let mut loader = fixture(&folder, &[&big]);
    let second = folder.0.join("other");
    fs::write(&second, ROWS[0]).unwrap();
    loader
        .locations
        .push((second.clone(), 0..ROWS[0].len() as u64));
    runtime().block_on(async {
        let files = FileCollection::build(loader, Settings::default(), workers(1))
            .await
            .unwrap();
        let query = Query::parse(r#""needle""#).unwrap();
        let page = check_page(&files, query, FileDelivery::Bytes, &[&big, ROWS[0]], &[0]).await;
        assert_eq!(page.payload_bytes_read, big.len() as u64);
        assert_eq!(page.payload_bytes_reused, 0);

        // The first missing record occupies a whole window. Opening the second would fail.
        fs::write(second, "changed").unwrap();
        let mut calls = 0;
        let result = files
            .query(Query::default())
            .delivery(FileDelivery::Bytes)
            .try_for_each(|result| {
                calls += 1;
                assert_eq!(result.hit.id, "large");
                assert_eq!(result.payload, Some(big.as_bytes()));
                Err("stop")
            })
            .await;
        assert_eq!(result, Err(ExecuteError::Callback("stop")));
        assert_eq!(calls, 1);
    });
}

#[test]
fn bounded_packed_scan_delivers_exact_slices_from_one_arena() {
    let folder = Folder::new();
    let rows: Vec<_> = (0..128)
        .map(|n| format!(r#"{{"id":"{n}","text":"needle"}}"#))
        .collect();
    let rows: Vec<_> = rows.iter().map(String::as_str).collect();
    runtime().block_on(async {
        let files = FileCollection::build(fixture(&folder, &rows), Settings::default(), workers(1))
            .await
            .unwrap();
        let query = Query::parse(r#""needle""#).unwrap();
        let mut next_address = None;
        let summary = files
            .query(query)
            .delivery(FileDelivery::Bytes)
            .for_each(|hit| {
                let bytes = hit.payload.unwrap();
                assert_eq!(bytes, rows[hit.hit.ordinal as usize].as_bytes());
                // Append-only retention packs slices across successive reader windows.
                let address = bytes.as_ptr() as usize;
                if let Some(next) = next_address {
                    assert_eq!(address, next);
                }
                next_address = Some(address + bytes.len());
            })
            .await
            .unwrap();
        assert_eq!(summary.candidates_scanned, rows.len() as u64);
        assert_eq!(summary.emitted, rows.len() as u64);
        assert_eq!(
            summary.payload_bytes_reused,
            rows.iter().map(|s| s.len() as u64).sum::<u64>()
        );
        assert_eq!(summary.delivery_files_opened, 0);
        assert_eq!(summary.payload_bytes_read, 0);
    });
}

#[test]
fn record_and_bytes_and_record_delivery_and_load_value_work_across_disk_and_inline() {
    use crate::{ExecuteError, Value, extract_field};

    let folder = Folder::new();
    let path = folder.0.join("items.jsonl");
    let rows = [
        r#"{"id":"r0","tag":"alpha","score":10,"note":"hello world"}"#,
        r#"{"id":"r1","tag":"alpha","score":25,"note":"second match"}"#,
        r#"{"id":"r2","tag":"beta","score":5,"note":"other"}"#,
    ];
    let (mut loader, raw) = (JsonLoader::default(), rows.join("\n"));
    let mut offset = 0u64;
    for row in &rows {
        let len = row.len() as u64;
        loader.locations.push((path.clone(), offset..offset + len));
        offset += len + 1;
    }
    fs::write(&path, &raw).unwrap();

    let settings = Settings {
        fields: vec![field("tag"), field("score")],
        auto_fts: true,
        ..Default::default()
    };
    runtime().block_on(async {
        let mut files = FileCollection::build(loader, settings, workers(1))
            .await
            .unwrap();
        let inline_raw = br#"{"id":"mem0","tag":"alpha","score":99,"note":"hello inline"}"#;
        let inline_doc: serde_json::Value = serde_json::from_slice(inline_raw).unwrap();
        let inline_handle = files
            .add_record("mem0", inline_raw.to_vec(), &[], &inline_doc)
            .unwrap();
        assert_eq!(inline_handle.slot, 0);

        // 1. FileDelivery::Record on scanned FTS query reuses Phase 1 retained bytes.
        let query = Query::parse(r#"tag = "alpha" && "hello" SORT BY score DESC"#).unwrap();
        let mut decoded = Vec::new();
        let mut handles = Vec::new();
        let summary = files
            .query(query.clone())
            .delivery(FileDelivery::Record)
            .for_each(|res| {
                assert!(res.payload.is_none());
                let rec = res
                    .record
                    .expect("FileDelivery::Record must lend &dyn Record");
                let val = Value::from_record(rec).unwrap();
                let score = extract_field(rec, &field("score")).unwrap();
                assert_eq!(score.as_ref(), val.get(&field("score")));
                decoded.push((res.hit.id.to_owned(), val));
                handles.push(res.hit.handle);
            })
            .await
            .unwrap();
        assert_eq!(summary.total, 2);
        assert_eq!(summary.delivery_files_opened, 0);
        assert_eq!(decoded[0].0, "mem0");
        assert_eq!(decoded[0].1.get(&field("score")), Some(&Value::from(99u64)));
        assert_eq!(decoded[1].0, "r0");
        assert_eq!(decoded[1].1.get(&field("score")), Some(&Value::from(10u64)));

        // 2. FileDelivery::BytesAndRecord exposes both raw slice and structured record.
        let mut both_count = 0usize;
        files
            .query(query.clone())
            .delivery(FileDelivery::BytesAndRecord)
            .for_each(|res| {
                assert!(res.payload.is_some());
                assert!(res.record.is_some());
                both_count += 1;
            })
            .await
            .unwrap();
        assert_eq!(both_count, 2);

        // 3. Callback error propagation short-circuits cleanly.
        let err = files
            .query(query)
            .delivery(FileDelivery::Record)
            .try_for_each(|_| Err::<(), &str>("stop"))
            .await
            .unwrap_err();
        assert!(matches!(err, ExecuteError::Callback("stop")));

        // 4. load_value works for both inline and disk handles, and detects stale sources.
        let mem_val = files.load_value(handles[0]).await.unwrap();
        assert_eq!(
            mem_val.get(&field("note")),
            Some(&Value::from("hello inline"))
        );
        let disk_val = files.load_value(handles[1]).await.unwrap();
        assert_eq!(
            disk_val.get(&field("note")),
            Some(&Value::from("hello world"))
        );

        fs::write(&path, b"{}").unwrap();
        assert!(matches!(
            files.load_value(handles[1]).await,
            Err(Error::StaleSource(_))
        ));
    });
}

/// Test loader whose `decode` intentionally emits two records for one hit.
struct DoubleEmitLoader(JsonLoader);
impl FileLoader for DoubleEmitLoader {
    type Scratch = crate::TextScratch;
    async fn discover(&self, sender: Discovery) -> Result<(), Error> {
        self.0.discover(sender).await
    }
    fn path_order(&self) -> bool {
        self.0.path_order()
    }
    async fn records(
        &self,
        input: FileInput<'_>,
        scratch: &mut crate::TextScratch,
        emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        self.0.records(input, scratch, emit).await
    }
    async fn scan(
        &self,
        query: ScanQuery<'_>,
        bytes: &[u8],
        scratch: &mut crate::TextScratch,
    ) -> Result<ScanResult, Error> {
        self.0.scan(query, bytes, scratch).await
    }
    fn decode(
        &self,
        hit: FileHit<'_>,
        bytes: &[u8],
        scratch: &mut Self::Scratch,
        emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.0.decode(hit.clone(), bytes, scratch, emit)?;
        self.0.decode(hit, bytes, scratch, emit)
    }
}

#[test]
fn decode_rejects_multiple_emits_in_execute_and_load_value() {
    let folder = Folder::new();
    runtime().block_on(async {
        let loader = fixture(&folder, &[r#"{"id":"r0","tag":"alpha"}"#]);
        let files = FileCollection::build(DoubleEmitLoader(loader), Settings::default(), workers(1))
            .await.unwrap();
        for delivery in [FileDelivery::Record, FileDelivery::BytesAndRecord] {
            let mut count = 0;
            let result = files.query(Query::default()).delivery(delivery).try_for_each(|_| {
                count += 1;
                Ok::<_, ()>(())
            }).await;
            assert!(matches!(result, Err(ExecuteError::Query(Error::Reader(msg))) if msg == "loader decode emitted multiple records"));
            assert_eq!(count, 1);
        }
        let mut handle = None;
        files
            .query(Query::default())
            .delivery(FileDelivery::Locator)
            .for_each(|res| handle = Some(res.hit.handle))
            .await
            .unwrap();
        assert!(matches!(files.load_value(handle.unwrap()).await, Err(Error::Reader(msg)) if msg == "loader decode emitted multiple records"));
    });
}
