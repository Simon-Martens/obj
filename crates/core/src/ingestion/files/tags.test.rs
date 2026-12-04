use super::*;

fn projected(folder: &Folder) -> JsonLoader {
    let mut loader = fixture(folder, &ROWS[..1]);
    loader.projections = true;
    loader
}

async fn check(collection: &FileCollection<JsonLoader>, filter: &str, want: &[&str]) {
    let query = if filter.is_empty() {
        Query::default()
    } else {
        Query::parse(filter).unwrap()
    };
    let mut ids = Vec::new();
    let summary = collection
        .query(query)
        .delivery(FileDelivery::Locator)
        .for_each(|result| ids.push(result.hit.id.to_owned()))
        .await
        .unwrap();
    assert_eq!(ids, want, "{filter}");
    assert_eq!(summary.candidates_scanned, 0, "{filter}");
    assert_eq!(summary.scan_files_opened, 0, "{filter}");
}

#[test]
fn projected_rows_query_delivery_and_reopen() {
    let folder = Folder::new();
    let cache = Folder::new();
    runtime().block_on(async {
        for mapped in [false, true] {
            let loader = projected(&folder);
            let col = if mapped {
                // This fixture owns the path and keeps its bytes immutable until the mapping drops.
                unsafe {
                    FileCollection::build_mapped(loader, Settings::default(), workers(1)).await
                }
            } else {
                FileCollection::build(loader, Settings::default(), workers(1)).await
            }
            .unwrap();
            let range = 0..ROWS[0].len() as u64;
            assert_eq!(
                col.catalog().record_ids(&folder.0.join("rows"), range),
                ["root", "item", "other", "a"]
            );
            for (filter, want) in [
                ("", &["root", "item", "other", "a"][..]),
                ("#items", &["item", "other"]),
                ("#items && #rare", &["item"]),
                ("#items || #entries", &["root", "item", "other"]),
                ("!(#items)", &["root", "a"]),
                ("#\"quoted tag\"", &["item"]),
                ("@record.tags = []", &["a"]),
                ("@record.tags != []", &["root", "item", "other"]),
                ("@record.tags = \"items\"", &["other"]),
                ("@record.tags ?=i \"ITEMS\"", &["item", "other"]),
                ("@record.tags ?~ \"item%\"", &["item", "other"]),
                ("@record.tags:length = 3", &["item"]),
            ] {
                check(&col, filter, want).await;
            }
            assert_eq!(col.tag_counts_sync()[0], ("items".to_owned(), 2));
            assert_eq!(
                col.tag_counts(Some(&Query::parse("#rare").unwrap()))
                    .await
                    .unwrap()
                    .len(),
                3
            );
            for mode in [
                FileDelivery::Locator,
                FileDelivery::Bytes,
                FileDelivery::Record,
                FileDelivery::BytesAndRecord,
            ] {
                col.query(Query::parse("#rare").unwrap())
                    .delivery(mode)
                    .for_each(|result| {
                        assert_eq!(
                            OwnedFileHit::from(&result.hit).tags,
                            ["items", "rare", "quoted tag"]
                        );
                        if let Some(bytes) = result.payload {
                            assert_eq!(bytes, ROWS[0].as_bytes());
                        }
                    })
                    .await
                    .unwrap();
            }
            col.save(&cache.0).unwrap();
            for use_mmap in [false, true] {
                let reopened = FileCollection::open(
                    JsonLoader::default(),
                    Settings::default(),
                    workers(1),
                    &cache.0,
                    CacheOptions {
                        use_mmap,
                        verify_segment_checksums: true,
                        ..Default::default()
                    },
                )
                .unwrap();
                check(&reopened, "#rare", &["item"]).await;
                assert_eq!(
                    reopened.catalog().metadata("item")[0].tags.to_vec(),
                    ["items", "rare", "quoted tag"]
                );
            }
        }
    });
}

#[test]
fn compact_preserves_identical_range_siblings() {
    let folder = Folder::new();
    runtime().block_on(async {
        let mut col = FileCollection::build(projected(&folder), Settings::default(), workers(1))
            .await
            .unwrap();
        assert!(col.delete_handle(col.catalog().metadata("root")[0].handle));
        col.compact(CompactPolicy::default()).await.unwrap();
        check(&col, "", &["item", "other", "a"]).await;
        check(&col, "#items", &["item", "other"]).await;
        assert_eq!(col.tag_counts_sync().len(), 3);
    });
}
