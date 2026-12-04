use super::*;

fn projected(folder: &Folder) -> JsonLoader {
    let mut loader = fixture(folder, &ROWS[..1]);
    loader.projections = true;
    loader
}

async fn check(collection: &FileCollection<JsonLoader>, filter: &str, want: &[&str]) {
    let query = Query::parse(filter).unwrap();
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
            let mut scanned = Vec::new();
            let summary = col
                .query(Query::parse("note = 'Straße'").unwrap())
                .delivery(FileDelivery::BytesAndRecord)
                .for_each(|result| {
                    scanned.push(result.hit.id.to_owned());
                    assert_eq!(result.payload.unwrap(), ROWS[0].as_bytes());
                    assert!(result.record.is_some());
                })
                .await
                .unwrap();
            assert_eq!(scanned, ["root", "item", "other", "a"]);
            assert_eq!(summary.candidates_scanned, 4);
            assert_eq!(summary.payload_bytes_reused, 4 * ROWS[0].len() as u64);
            for id in &scanned {
                let handle = col.catalog().metadata(id)[0].handle;
                assert_eq!(
                    col.load_value(handle).await.unwrap(),
                    col.load_value(col.catalog().metadata("root")[0].handle)
                        .await
                        .unwrap()
                );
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

#[test]
fn metadata_evidence_facets_and_invalid_predicates() {
    let folder = Folder::new();
    runtime().block_on(async {
        let col = FileCollection::build(
            projected(&folder),
            Settings::default().field(field("title")),
            workers(1),
        )
        .await
        .unwrap();
        let q = Query::parse("#rare").unwrap();
        let mut request = crate::FacetRequest::new(field("title"));
        request.query = Some(&q);
        assert_eq!(col.facets(&request).await.unwrap().buckets[0].count, 1);
        col.query(q)
            .evidence(Default::default())
            .for_each(|result| {
                let matched = &result.evidence.as_ref().unwrap().matches[0];
                assert_eq!(
                    matched.target,
                    crate::Target::Metadata(crate::MetadataField::RecordTags)
                );
                assert_eq!(matched.value.as_deref(), Some("rare"));
                let mut out = Vec::new();
                crate::write_file_result_json(None, &result, &mut out, &Default::default())
                    .unwrap();
                let envelope: Value = serde_json::from_slice(&out).unwrap();
                assert_eq!(
                    envelope["tags"],
                    serde_json::json!(["items", "rare", "quoted tag"])
                );
            })
            .await
            .unwrap();
        for filter in [
            "@record.tags ?=i \"ITEMS\"",
            "@record.tags:lower ?= \"items\"",
        ] {
            let mut ids = Vec::new();
            let summary = col
                .query(Query::parse(filter).unwrap())
                .evidence(Default::default())
                .for_each(|result| {
                    ids.push(result.hit.id.to_owned());
                    let matches = &result.evidence.as_ref().unwrap().matches;
                    assert_eq!(matches.len(), 1, "{filter}");
                    assert_eq!(
                        matches[0].target,
                        crate::Target::Metadata(crate::MetadataField::RecordTags)
                    );
                    assert_eq!(matches[0].value.as_deref(), Some("items"), "{filter}");
                })
                .await
                .unwrap();
            assert_eq!(ids, ["item", "other"], "{filter}");
            assert_eq!(summary.candidates_scanned, 0, "{filter}");
            assert_eq!(summary.scan_files_opened, 0, "{filter}");
        }
        for invalid in ["#", "#\"\""] {
            assert!(Query::parse(invalid).is_err());
        }
        assert!(matches!(
            col.query(Query::parse("SORT BY @record.tags").unwrap())
                .count()
                .await,
            Err(Error::InvalidPredicate(_))
        ));
        for (query, want) in [
            ("@record.tags ?!= 'rare'", &["root", "item", "other"][..]),
            ("@record.tags = ['items']", &["other"]),
            (
                "@record.tags:exists = true",
                &["root", "item", "other", "a"],
            ),
            ("@record.tags:null = true", &[]),
        ] {
            check(&col, query, want).await;
        }
    });
}

#[test]
fn invalid_inline_tags_and_truncated_tagged_cache_are_rejected() {
    let folder = Folder::new();
    let cache = Folder::new();
    runtime().block_on(async {
        let mut col = FileCollection::build(projected(&folder), Settings::default(), workers(1))
            .await
            .unwrap();
        for name in ["", "a\nb", &"x".repeat(crate::TAG_BYTES_MAX + 1)] {
            assert!(matches!(
                col.add_record("bad", vec![], &[name], &true),
                Err(Error::InvalidTag(_))
            ));
        }
        assert!(matches!(
            col.add_record("bad", vec![], &["x"; crate::TAGS_PER_RECORD_MAX + 1], &true),
            Err(Error::TooManyTags)
        ));
        check(&col, "", &["root", "item", "other", "a"]).await;
        col.query(Query::parse("@record.tags = []").unwrap())
            .for_each(|result| {
                let mut out = Vec::new();
                crate::write_file_result_json(None, &result, &mut out, &Default::default())
                    .unwrap();
                assert!(
                    serde_json::from_slice::<Value>(&out)
                        .unwrap()
                        .get("tags")
                        .is_none()
                );
            })
            .await
            .unwrap();
        col.save(&cache.0).unwrap();
        let path = fs::read_dir(&cache.0)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|ext| ext == "idx"))
            .unwrap();
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(file.metadata().unwrap().len() - 1).unwrap();
        for use_mmap in [false, true] {
            assert!(matches!(
                FileCollection::open(
                    JsonLoader::default(),
                    Settings::default(),
                    workers(1),
                    &cache.0,
                    CacheOptions {
                        use_mmap,
                        verify_segment_checksums: true
                    }
                ),
                Err(OpenError::CorruptCache(_))
            ));
        }
    });
}

#[test]
fn indexed_tag_membership_agrees_with_unindexed_array_predicates() {
    let dir = Folder::new();
    runtime().block_on(async {
        let collection = FileCollection::build(projected(&dir), Settings::default(), workers(1))
            .await
            .unwrap();
        let names = ["root", "item", "other", "a"];
        let rows = [
            vec!["entries"],
            vec!["items", "rare", "quoted tag"],
            vec!["items"],
            vec![],
        ]
        .map(|tags| serde_json::json!({"tags": tags, "title": "Faust"}));
        let oracle = Collection::build(
            &rows,
            Settings {
                auto_fts: false,
                ..Default::default()
            },
        )
        .unwrap();
        for (file, plain) in [
            ("", ""),
            ("#items", "tags ?= 'items'"),
            ("#'quoted tag'", "tags ?= 'quoted tag'"),
            ("!(#items)", "!(tags ?= 'items')"),
            ("#items && #rare", "tags ?= 'items' && tags ?= 'rare'"),
            ("#items || #entries", "tags ?= 'items' || tags ?= 'entries'"),
            ("@record.tags = 'items'", "tags = 'items'"),
            ("@record.tags = []", "tags = []"),
            ("@record.tags != []", "tags != []"),
            ("@record.tags ?~ 'item%'", "tags ?~ 'item%'"),
            ("@record.tags ?=i 'ITEMS'", "tags:lower ?= 'items'"),
            ("@record.tags ?!= 'rare'", "tags ?!= 'rare'"),
            ("@record.tags:length = 3", "tags:length = 3"),
        ] {
            let mut expected = Vec::new();
            oracle
                .query(&Query::parse(plain).unwrap())
                .for_each(|h| expected.push(names[h.ordinal as usize]))
                .unwrap();
            check(&collection, file, &expected).await;
        }
    });
}

#[test]
fn mixed_segment_file_failure_rolls_back_tags_and_preserves_valid_files() {
    struct HalfFailingTaggedLoader(Vec<PathBuf>);
    impl FileLoader for HalfFailingTaggedLoader {
        type Scratch = ();
        async fn discover(&self, sender: Discovery) -> Result<(), Error> {
            sender.ordered(self.0.clone().into_iter()).await
        }
        async fn records(
            &self,
            input: FileInput<'_>,
            _: &mut (),
            mut emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
        ) -> Result<(), Error> {
            let range = 0..input.version.len;
            if input.path.file_name().is_some_and(|n| n == "good.json") {
                emit(range, "ok", &["good"], &true)
            } else {
                emit(range, "doomed", &["poison", "good"], &true)?;
                Err(Error::InvalidRecordRange)
            }
        }
        fn decode(
            &self,
            _: FileHit<'_>,
            _: &[u8],
            _: &mut (),
            emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
        ) -> Result<(), Error> {
            emit(&true)
        }
    }
    let dir = Folder::new();
    let cache = Folder::new();
    let good = dir.0.join("good.json");
    let bad = dir.0.join("bad.json");
    fs::write(&good, "true").unwrap();
    fs::write(&bad, "true").unwrap();
    runtime().block_on(async {
        for fallback in [false, true] {
            let mut opts = workers(1);
            opts.index_failed_as_raw_text = fallback;
            let col = FileCollection::build(
                HalfFailingTaggedLoader(vec![good.clone(), bad.clone()]),
                Settings::default(),
                opts,
            )
            .await
            .unwrap();
            assert_eq!(col.failed_files().len(), 1);
            assert_eq!(col.catalog().len(), if fallback { 2 } else { 1 });
            assert_eq!(col.tag_counts_sync(), [("good".to_owned(), 1)]);
            let subdir = cache.0.join(if fallback { "raw" } else { "strict" });
            col.save(&subdir).unwrap();
            for use_mmap in [false, true] {
                let reopened = FileCollection::open(
                    HalfFailingTaggedLoader(vec![good.clone(), bad.clone()]),
                    Settings::default(),
                    opts,
                    &subdir,
                    CacheOptions {
                        use_mmap,
                        verify_segment_checksums: true,
                    },
                )
                .unwrap();
                assert_eq!(reopened.tag_counts_sync(), [("good".to_owned(), 1)]);
                let mut ids = Vec::new();
                reopened
                    .query(Query::parse("#good").unwrap())
                    .for_each(|r| ids.push(r.hit.id.to_owned()))
                    .await
                    .unwrap();
                assert_eq!(ids, ["ok"]);
                assert_eq!(
                    reopened
                        .query(Query::parse("#poison").unwrap())
                        .count()
                        .await
                        .unwrap(),
                    0
                );
                if fallback {
                    let summary = reopened
                        .query(Query::parse("@record.raw = true && @record.tags = []").unwrap())
                        .for_each(|_| {})
                        .await
                        .unwrap();
                    assert_eq!((summary.total, summary.raw_total), (0, 1));
                }
            }
        }
    });
}
