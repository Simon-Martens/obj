use super::*;
use obj_core::{CaseSensitivity, FileDelivery, IndexTarget, Query, Term};
use std::{
    fs,
    sync::atomic::{AtomicUsize, Ordering},
};

/// Per-test source directory, removed after the collection drops.
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "obj-json-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn write(&self, path: &str, text: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fn loader(&self) -> JsonLoader {
        JsonLoader::new(&self.0).unwrap()
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
async fn ids<'a>(
    collection: &'a FileCollection<JsonLoader>,
    query: Query<'static>,
) -> Vec<&'a str> {
    let mut ids = Vec::new();
    let summary = collection
        .query(query)
        .delivery(FileDelivery::Locator)
        .for_each(|result| {
            ids.push(result.hit.id);
        })
        .await
        .unwrap();
    assert_eq!(ids.len() as u64, summary.total);
    ids
}

#[test]
fn json_discovery_batches_fill_segments_across_worker_boundaries() {
    let dir = Directory::new();
    for i in 0..145 {
        dir.write(&format!("{i}.json"), r#"{"title":"Faust"}"#);
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let collection = dir
            .loader()
            .load(
                Settings::default(),
                BuildOptions {
                    segment_records: Some(64),
                    max_workers: std::num::NonZeroUsize::new(8),
                    ..BuildOptions::default()
                },
            )
            .await
            .unwrap();
        let mut counts = std::collections::BTreeMap::new();
        collection
            .query(Query::default())
            .delivery(FileDelivery::Locator)
            .for_each(|r| {
                *counts.entry(r.hit.handle.segment).or_insert(0) += 1;
            })
            .await
            .unwrap();
        assert_eq!(counts.into_values().collect::<Vec<_>>(), [64, 64, 17]);
    });
}

#[test]
fn directory_options_control_records_order_and_identity() {
    let dir = Directory::new();
    dir.write("group/entry.json", "[true,1.2]");
    dir.write("other/group/entry.record", r#""nested""#);
    dir.write("entry.json", "null");
    dir.write("z.record", "false");
    dir.write("notes.txt", "unrelated text");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&dir.0, dir.0.join("group/cycle")).unwrap();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let flat = dir
            .loader()
            .load(Settings::default(), BuildOptions::default())
            .await
            .unwrap();
        assert_eq!(ids(&flat, Query::default()).await, ["entry"]);
        let all = dir
            .loader()
            .recursive(true)
            .extensions(["*.json", ".record"])
            .unwrap()
            .load(Settings::default(), BuildOptions::default())
            .await
            .unwrap();
        let nested = Path::new("group").join("entry");
        let other = Path::new("other").join("group").join("entry");
        assert_eq!(
            ids(&all, Query::default()).await,
            [
                "entry",
                nested.to_str().unwrap(),
                other.to_str().unwrap(),
                "z"
            ]
        );
        let [hit]: [_; 1] = all
            .catalog()
            .metadata(nested.to_str().unwrap())
            .try_into()
            .unwrap();
        assert_eq!(hit.range, 0..10);
        assert_eq!(
            all.catalog()
                .record_ids(&dir.0.join("group/entry.json"), 0..10)
                .first()
                .copied(),
            Some(hit.id)
        );
        let custom = dir
            .loader()
            .extensions(["record"])
            .unwrap()
            .load(Settings::default(), BuildOptions::default())
            .await
            .unwrap();
        assert_eq!(ids(&custom, Query::default()).await, ["z"]);
    });
}

#[test]
fn loader_schema_and_search_agree_for_indexed_and_scanned_json() {
    let dir = Directory::new();
    dir.write("a.json",r#"{"only_key":"Fa\u0075st","books":[{"year":1808}],"amount":123456789012345678901234567890}"#);
    dir.write("b.json", r#"{"books":[{"year":1809}],"title":"Straße"}"#);
    dir.write("c.json", r#"["Fa","ust",true,null]"#);
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let path: obj_core::Path = r#"books[*]["year"]"#.parse().unwrap();
        for indexed in [true, false] {
            let schema = Settings {
                fields: if indexed {
                    vec![path.clone()]
                } else {
                    Vec::new()
                },
                auto_fts: indexed,
                ..Default::default()
            };
            let collection = dir
                .loader()
                .load(schema, BuildOptions::default())
                .await
                .unwrap();
            let targets = collection
                .indexes()
                .map(|i| i.target.clone())
                .collect::<Vec<_>>();
            if indexed {
                assert_eq!(
                    targets,
                    [IndexTarget::Field(path.clone()), IndexTarget::WholeRecord]
                );
            } else {
                assert!(targets.is_empty());
            }
            for (filter, expected) in [
                (r#""Faust""#, vec!["a"]),
                (r#""only_key""#, vec![]),
                ("books[*].year ?= 1808", vec!["a"]),
                (r#""45678901234567890""#, vec!["a"]),
                ("amount = 123456789012345678901234567890", vec!["a"]),
                (r#""true""#, vec![]),
            ] {
                assert_eq!(
                    ids(&collection, Query::parse(filter).unwrap()).await,
                    expected,
                    "{filter}"
                );
            }
            let query = Query {
                terms: vec![Term::Fts {
                    index: None,
                    case: CaseSensitivity::Insensitive,
                    needle: "STRASSE".into(),
                }],
                ..Query::default()
            };
            assert_eq!(ids(&collection, query).await, ["b"]);
        }
    });
}

#[test]
fn errors_name_the_file_and_duplicate_stems_are_searchable() {
    let dir = Directory::new();
    assert!(dir.loader().extensions(["foo*"]).is_err());
    assert!("items[*].name = 2".parse::<obj_core::Path>().is_err());
    dir.write("bad.json", "{");
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let error = dir
            .loader()
            .load(Settings::default(), BuildOptions::default())
            .await
            .unwrap();
        assert!(error.failed_files()[0].message.contains("bad.json"));
        dir.write("bad.json", "{}");
        dir.write("bad.record", "[]");
        let collection = dir
            .loader()
            .extensions(["json", "record"])
            .unwrap()
            .load(Settings::default(), BuildOptions::default())
            .await
            .unwrap();
        assert!(collection.failed_files().is_empty());
        assert_eq!(ids(&collection, Query::default()).await, ["bad", "bad"]);
        let [json, record]: [_; 2] = collection.catalog().metadata("bad").try_into().unwrap();
        assert_eq!(json.path, dir.0.join("bad.json"));
        assert_eq!(record.path, dir.0.join("bad.record"));
    });
}

#[test]
fn large_directory_lists_paths_in_order() {
    let dir = Directory::new();
    for i in (0..2051).rev() {
        fs::write(dir.0.join(format!("{i}.json")), i.to_string()).unwrap();
    }
    let mut expected: Vec<_> = (0..2051).map(|i| dir.0.join(format!("{i}.json"))).collect();
    expected.sort();
    let actual = discovery::files(dir.0.clone(), &["json".into()], false).unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn field_restriction_is_local_to_conjunctive_text_evidence() {
    let dir = Directory::new();
    for (name, group, text) in [
        ("a", 1, "battery"),
        ("b", 1, "cable"),
        ("c", 2, "battery"),
        ("d", 2, "cable"),
    ] {
        dir.write(
            &format!("{name}.json"),
            &serde_json::json!({"group":group,"text":text}).to_string(),
        );
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        for indexed in [true, false] {
            let collection = dir
                .loader()
                .load(
                    Settings {
                        fields: if indexed {
                            vec!["group".parse().unwrap()]
                        } else {
                            Vec::new()
                        },
                        auto_fts: indexed,
                        ..Default::default()
                    },
                    BuildOptions::default(),
                )
                .await
                .unwrap();
            let field = || obj_core::parse_filter("group = 1").unwrap();
            let text = || Term::Fts {
                index: None,
                needle: "battery".into(),
                case: CaseSensitivity::Sensitive,
            };
            let both = || Term::And(vec![field(), text()]);
            for (terms, expected) in [
                (vec![field(), text()], vec!["a"]),
                (vec![text(), field()], vec!["a"]),
                (
                    vec![Term::Or(vec![
                        both(),
                        Term::And(vec![Term::Not(Box::new(field())), text()]),
                    ])],
                    vec!["a", "c"],
                ),
                (vec![Term::Not(Box::new(both()))], vec!["b", "c", "d"]),
                (vec![field(), Term::Not(Box::new(text()))], vec!["b"]),
            ] {
                assert_eq!(
                    ids(
                        &collection,
                        Query {
                            terms,
                            ..Query::default()
                        }
                    )
                    .await,
                    expected
                );
            }
        }
    });
}

#[test]
fn scanned_payloads_decode_into_matching_documents_without_reopening() {
    let dir = Directory::new();
    let expected = [
        serde_json::json!({"value": "needle", "number": 3}),
        serde_json::json!(["needle", 4]),
    ];
    dir.write("a.json", &expected[0].to_string());
    dir.write("b.json", "null");
    dir.write("c.json", &expected[1].to_string());
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let files = dir
            .loader()
            .load(Settings::default(), BuildOptions::default())
            .await
            .unwrap();
        let mut values = Vec::<serde_json::Value>::new();
        let summary = files
            .query(Query::parse(r#""needle""#).unwrap())
            .delivery(FileDelivery::Bytes)
            .try_for_each(|result| {
                values.push(serde_json::from_slice(result.payload.unwrap())?);
                Ok::<_, serde_json::Error>(())
            })
            .await
            .unwrap();
        assert_eq!(values, expected);
        assert!(summary.payload_bytes_reused > 0);
        assert_eq!(
            (summary.delivery_files_opened, summary.payload_bytes_read),
            (0, 0)
        );
    });
}

async fn assert_inline_payload(
    col: &FileCollection<JsonLoader>,
    query: &str,
    expected_id: &str,
    expected_bytes: &[u8],
) {
    let mut payloads = Vec::new();
    let sum = col
        .query(Query::parse(query).unwrap())
        .delivery(FileDelivery::Bytes)
        .for_each(|r| {
            payloads.push((r.hit.id.to_owned(), r.payload.unwrap().to_vec()));
        })
        .await
        .unwrap();
    assert_eq!(sum.delivery_files_opened, 0);
    assert_eq!(
        payloads,
        vec![(expected_id.to_owned(), expected_bytes.to_vec())]
    );
}

async fn assert_compacted_json_collection(
    col: &mut FileCollection<JsonLoader>,
    remove_path: PathBuf,
    mem: &[u8],
) {
    assert_eq!(col.remove_file(remove_path), Some(1));
    let policy = obj_core::ingestion::CompactPolicy {
        min_deleted_ratio: 0.2,
        max_small_segments: 1,
    };
    let compacted = col.compact(policy).await.unwrap();
    assert!(compacted.segments_after < compacted.segments_before);
    assert_eq!(col.deleted_records(), 0);
    assert_eq!(
        ids(col, Query::parse(r#"group = "alpha""#).unwrap()).await,
        vec!["a", "b", "inline-1"]
    );
    assert_inline_payload(col, r#""inline_live""#, "inline-1", mem).await;
}

#[test]
fn json_loader_inline_add_delta_refresh_and_compact_end_to_end() {
    let dir = Directory::new();
    dir.write("a.json", r#"{"group":"alpha","year":2020,"note":"orig_a"}"#);
    dir.write("b.json", r#"{"group":"beta","year":2021,"note":"orig_b"}"#);
    let schema = Settings {
        fields: vec!["group".parse().unwrap(), "year".parse().unwrap()],
        auto_fts: true,
        ..Default::default()
    };
    let options = BuildOptions {
        segment_records: Some(64),
        ..BuildOptions::default()
    };
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let mut col = dir.loader().load(schema, options).await.unwrap();
        let mem = r#"{"group":"alpha","year":2025,"note":"inline_live"}"#;
        assert_eq!(col.add(mem.as_bytes(), "inline-1").await.unwrap().len(), 1);
        dir.write(
            "c.json",
            r#"{"group":"alpha","year":2022,"note":"added_c"}"#,
        );
        let added = col.add_file(dir.0.join("c.json")).await.unwrap();
        assert_eq!(added.files_added, 1);
        dir.write("a.json", r#"{"group":"alpha","year":2023,"note":"upd_a"}"#);
        let updated = col.update_file(dir.0.join("a.json")).await.unwrap();
        assert_eq!(updated.files_updated, 1);
        dir.write(
            "b.json",
            r#"{"group":"alpha","year":2024,"note":"ref_b_v2"}"#,
        );
        dir.write("d.json", r#"{"group":"beta","year":2026,"note":"ref_d"}"#);
        let refreshed = col.refresh().await.unwrap();
        assert_eq!(
            (
                refreshed.files_unchanged,
                refreshed.files_updated,
                refreshed.files_added
            ),
            (2, 1, 1)
        );
        assert_eq!(col.catalog().len(), 5);
        assert_compacted_json_collection(&mut col, dir.0.join("c.json"), mem.as_bytes()).await;
    });
}

#[test]
fn json_loader_delivers_structured_records_and_loads_values_by_handle() {
    use obj_core::{FileDelivery, Path, Value};

    let dir = Directory::new();
    dir.write(
        "doc.json",
        r#"{"title":"Faust","year":1808,"nested":{"ok":true}}"#,
    );
    let schema = Settings {
        fields: vec!["year".parse().unwrap()],
        auto_fts: true,
        ..Default::default()
    };
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let col = dir
            .loader()
            .load(schema, BuildOptions::default())
            .await
            .unwrap();
        let mut got = Vec::new();
        let mut handle = None;
        col.query(Query::parse("year = 1808").unwrap())
            .delivery(FileDelivery::Record)
            .for_each(|res| {
                assert!(res.payload.is_none());
                let val = Value::from_record(res.record.unwrap()).unwrap();
                got.push(val);
                handle = Some(res.hit.handle);
            })
            .await
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(
            got[0].get(&"nested.ok".parse::<Path>().unwrap()),
            Some(&Value::Bool(true))
        );
        let loaded = col.load_value(handle.unwrap()).await.unwrap();
        assert_eq!(loaded, got[0]);
    });
}

#[test]
fn malformed_unindexed_subtrees_are_reported_on_ingestion() {
    let dir = Directory::new();
    dir.write("bad.json", r#"{"ok":1,"ignored":{"bad":[1,]}}"#);
    dir.write("escape.json", r#"{"ok":1,"ignored":{"bad":"\uZZZZ"}}"#);
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let col = dir
            .loader()
            .load(
                Settings {
                    fields: vec![],
                    auto_fts: false,
                    ..Default::default()
                },
                BuildOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(col.catalog().len(), 2);
        let stats = col
            .query(Query::default())
            .delivery(FileDelivery::Locator)
            .for_each(|_| {})
            .await
            .unwrap();
        assert_eq!((stats.total, stats.raw_total), (0, 2));
        let failures = col.failed_files();
        assert_eq!(failures.len(), 2);
        for file in failures {
            assert!(file.message.contains(".json"));
        }
    });
}

#[test]
fn regex_verification_uses_visible_decoded_scalar_spans() {
    let dir = Directory::new();
    dir.write(
        "a.json",
        r#"{"title":"Goethe","n":1808,"url":"https://gnd"}"#,
    );
    dir.write(
        "b.json",
        r#"{"middle":"b\u00fccher","x":{"a":"Goethe","a":"shadow"},"line":"one\ntwo"}"#,
    );
    dir.write(
        "c.json",
        r#"{"Goethe":true,"parts":["Goe","the"],"empty":""}"#,
    );
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        for indexed in [true, false] {
            let col = dir
                .loader()
                .load(
                    Settings {
                        auto_fts: indexed,
                        ..Default::default()
                    },
                    BuildOptions::default(),
                )
                .await
                .unwrap();
            for (pattern, expected) in [
                ("/^Goethe$/", vec!["a"]),
                ("/^180[0-9]$/", vec!["a"]),
                ("/^bücher$/i", vec!["b"]),
                ("/^two$/m", vec!["b"]),
                ("/^$/", vec!["c"]),
                ("/Goethe/ && '1808':i", vec!["a"]),
                (r"/https:\/\/gnd/", vec!["a"]),
                ("/Goe.*the/", vec!["a"]),
                ("/one.two/s", vec!["b"]),
            ] {
                assert_eq!(
                    ids(&col, Query::parse(pattern).unwrap()).await,
                    expected,
                    "{pattern} indexed={indexed}"
                );
            }
        }
    });
}

#[test]
fn loader_fts_and_decode_share_canonical_domain_strings() {
    use obj_core::{DatetimeKey, Value};
    let dir = Directory::new();
    dir.write("a.json", r#"{"meta":{"ts":"2026-03-01 02:00:00+02:00"}}"#);
    let loader = || {
        dir.loader()
            .with_field_type("meta.ts".parse().unwrap(), FieldType::Datetime)
            .unwrap()
    };
    let value = Value::Datetime(DatetimeKey::parse("2026-03-01T00:00:00Z").unwrap());
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        for auto_fts in [false, true] {
            let col = loader()
                .load(
                    Settings {
                        auto_fts,
                        ..Settings::default()
                    },
                    BuildOptions::default(),
                )
                .await
                .unwrap();
            for filter in [
                r#""2026-03-01T00:00:00Z""#,
                r"/2026-03-01T00:00:00Z/",
                r#"meta.ts = "2026-03-01 00:00:00""#,
            ] {
                let mut handles = Vec::new();
                col.query(Query::parse(filter).unwrap())
                    .delivery(FileDelivery::Record)
                    .evidence(Default::default())
                    .try_for_each(|r| {
                        let path = "meta.ts".parse().unwrap();
                        assert_eq!(
                            obj_core::extract_field(r.record.unwrap(), &path)?,
                            Some(value.clone())
                        );
                        assert!(
                            r.evidence
                                .unwrap()
                                .matches
                                .iter()
                                .any(|m| m.target == path.clone().into())
                        );
                        handles.push(r.hit.handle);
                        Ok::<_, Error>(())
                    })
                    .await
                    .unwrap();
                assert_eq!(handles.len(), 1, "{filter}");
                let row = col.load_value(handles[0]).await.unwrap();
                assert_eq!(
                    obj_core::extract_field(&row, &"meta.ts".parse().unwrap()).unwrap(),
                    Some(value.clone())
                );
            }
            assert!(
                ids(&col, Query::parse(r#""02:00:00+02:00""#).unwrap())
                    .await
                    .is_empty()
            );
        }
    });
}

#[test]
fn json_loader_config_v6_round_trips_literal_steps_and_detects_truncation() {
    use obj_core::{IndexLoader, PathStep};
    let dir = Directory::new();
    let path = FieldPath(vec![
        PathStep::Key("x[*].y".into()),
        PathStep::Each,
        PathStep::Index(7),
    ]);
    let loader = dir
        .loader()
        .with_field_type(path, FieldType::Ip)
        .unwrap()
        .with_field_type(FieldPath::default(), FieldType::Date)
        .unwrap()
        .with_field_type("u".parse().unwrap(), FieldType::Url)
        .unwrap()
        .with_field_type("e".parse().unwrap(), FieldType::Email)
        .unwrap()
        .with_field_type("f".parse().unwrap(), FieldType::File)
        .unwrap()
        .with_field_type("d".parse().unwrap(), FieldType::Directory)
        .unwrap();
    let mut encoded = Vec::new();
    loader.encode_config(&mut encoded).unwrap();
    assert_eq!(encoded[0], 6);
    let opened = JsonLoader::decode_config(dir.0.clone(), &encoded).unwrap();
    assert_eq!(
        opened.configured_field_types(),
        loader.configured_field_types()
    );
    let mut fingerprint = Vec::new();
    opened.schema_fingerprint(&mut fingerprint);
    assert!(encoded.ends_with(&fingerprint));
    for n in 0..encoded.len() {
        assert!(JsonLoader::decode_config(dir.0.clone(), &encoded[..n]).is_err());
    }
    encoded[0] = 1;
    assert!(JsonLoader::decode_config(dir.0.clone(), &encoded).is_err());
}

#[test]
fn conflicting_field_type_after_relation_returns_error() {
    let dir = Directory::new();
    let path: FieldPath = "ref".parse().unwrap();
    let base = || {
        dir.loader()
            .with_relation(path.clone(), Some("places"))
            .unwrap()
    };
    assert!(
        base()
            .with_field_type(path.clone(), FieldType::Date)
            .is_err()
    );
    assert!(
        base()
            .field_types(std::collections::BTreeMap::from([(
                path.clone(),
                FieldType::Id
            )]))
            .is_err()
    );
    assert!(base().with_field_type(path, FieldType::Auto).is_ok());
}

#[test]
fn json_loader_rejects_empty_index_relation_target() {
    let dir = Directory::new();
    assert!(matches!(
        dir.loader().index_relation("entry", ""),
        Err(Error::InvalidPredicate("relation target cannot be empty"))
    ));
}

#[tokio::test]
async fn versioned_json_cache_requires_matching_extractors_and_settings() {
    let source = Directory::new();
    let cache_dir = Directory::new();
    source.write("book.json", r#"{"title":"Faust","body":"other"}"#);
    let load = || {
        let title = FieldPath::field("title");
        source
            .loader()
            .loader_version("ü".repeat(300))
            .custom_fts("titles", move |row, sink| {
                title.visit(row, |value| {
                    value.read(&mut |event| match event {
                        obj_core::Event::Text(span) => sink.emit(span),
                        _ => Ok(std::ops::ControlFlow::Continue(())),
                    })
                })
            })
            .unwrap()
    };
    let settings = load().configured_settings().clone();
    let build = BuildOptions::default();
    let cache = obj_core::CacheOptions::default();
    load()
        .build_to_cache(build, &cache_dir.0, cache, &obj_core::CancelToken::none())
        .await
        .unwrap();
    let open =
        |loader, settings| FileCollection::open(loader, settings, build, &cache_dir.0, cache);
    assert!(matches!(
        open(source.loader(), settings.clone()),
        Err(obj_core::OpenError::SchemaChanged)
    ));
    assert!(matches!(
        open(load(), settings.clone().loader_version("")),
        Err(obj_core::OpenError::SchemaChanged)
    ));
    let collection = open(load(), settings).unwrap();
    let query = Query::default().with_fts("Faust", CaseSensitivity::Sensitive, Some("titles"));
    assert_eq!(ids(&collection, query).await, ["book"]);
}

#[test]
fn configured_projections_preserve_source_slices_ids_and_config() {
    use obj_core::IndexLoader;
    let dir = Directory::new();
    dir.write(
        "root.json",
        r#"  {"items":[{"key":"named"},{"key":123},{}],"single":{"x":1},"empty":[]} "#,
    );
    let loader = dir
        .loader()
        .tags(["root", "root"])
        .unwrap()
        .sub_record_with_id("items", "key", ["item", "rare"])
        .unwrap()
        .sub_record("single", ["nested"])
        .unwrap()
        .sub_record("absent", ["missing"])
        .unwrap()
        .sub_record("empty", ["missing"])
        .unwrap();
    let mut config = Vec::new();
    loader.encode_config(&mut config).unwrap();
    assert_eq!(config[0], 6);
    let reopened = JsonLoader::decode_config(dir.0.clone(), &config).unwrap();
    let mut fingerprint = Vec::new();
    reopened.schema_fingerprint(&mut fingerprint);
    let mut untagged = Vec::new();
    dir.loader().schema_fingerprint(&mut untagged);
    assert_ne!(untagged, fingerprint);
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let col = reopened.build(Default::default()).await.unwrap();
        assert_eq!(
            ids(&col, Query::default()).await,
            ["root", "named", "123", "root#items[2]", "root#single"]
        );
        assert_eq!(
            ids(&col, Query::parse("#item && key = 123").unwrap()).await,
            ["123"]
        );
        assert_eq!(
            ids(&col, Query::parse("#nested && x = 1").unwrap()).await,
            ["root#single"]
        );
        col.query(Query::parse("#nested").unwrap())
            .delivery(FileDelivery::BytesAndRecord)
            .for_each(|res| {
                assert_eq!(res.payload.unwrap(), br#"{"x":1}"#);
                assert!(res.record.is_some());
            })
            .await
            .unwrap();
    });
}

#[tokio::test]
async fn file_mutations_replace_all_projections_and_inline_compaction_preserves_ordinals() {
    let dir = Directory::new();
    let path = dir.0.join("root.json");
    dir.write("root.json", r#"{"items":[{"x":1}]}"#);
    let mut col = dir
        .loader()
        .tags(["root"])
        .unwrap()
        .sub_record("items", ["item"])
        .unwrap()
        .sub_record("items", ["sibling"])
        .unwrap()
        .build(Default::default())
        .await
        .unwrap();
    assert_eq!(col.catalog().len(), 3);
    dir.write("root.json", r#"{"items":[{},{}]}"#);
    col.refresh().await.unwrap();
    assert_eq!(ids(&col, Query::parse("#item").unwrap()).await.len(), 2);
    dir.write("root.json", r#"{"items":[]}"#);
    col.apply_changes(obj_core::ingestion::FileMutation {
        updated: vec![path.clone()],
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(col.tag_counts_sync(), [("root".to_owned(), 1)]);
    assert_eq!(col.remove_file(path), Some(1));
    let handles = col
        .add(br#"{"items":[{"x":2}]}"#.to_vec(), "inline")
        .await
        .unwrap();
    assert_eq!(handles.len(), 3);
    assert!(col.delete_handle(handles[1]));
    col.compact(Default::default()).await.unwrap();
    assert!(ids(&col, Query::parse("#item").unwrap()).await.is_empty());
    assert_eq!(ids(&col, Query::parse("#sibling").unwrap()).await.len(), 1);
}

#[tokio::test]
async fn compaction_preserves_caller_supplied_inline_projection() {
    let dir = Directory::new();
    let mut col = dir
        .loader()
        .tags(["root"])
        .unwrap()
        .sub_record("items", ["item"])
        .unwrap()
        .settings(Settings::default().field("x".parse().unwrap()))
        .build(Default::default())
        .await
        .unwrap();
    let record = serde_json::json!({"x":17});
    col.add_record(
        "projection",
        br#"{"items":[{}]}"#.to_vec(),
        &["custom"],
        &record,
    )
    .unwrap();
    col.compact(obj_core::CompactPolicy {
        min_deleted_ratio: 0.0,
        max_small_segments: 0,
    })
    .await
    .unwrap();
    assert_eq!(col.catalog().len(), 1);
    assert_eq!(
        ids(&col, Query::parse("#custom && x = 17").unwrap()).await,
        ["projection"]
    );
}

#[tokio::test]
async fn folder_rules_and_nested_sub_record_paths_round_trip() {
    use obj_core::IndexLoader;
    let dir = Directory::new();
    dir.write("top.json", r#"{"kind":"top"}"#);
    dir.write("agents/a1.json", r#"{"name":"Goethe"}"#);
    dir.write(
        "entries/e1.json",
        r#"{"items":[{"source_id":"it1","basis":true}],"nested":{"notes":[{"id":"n1","v":7}]}}"#,
    );
    dir.write(
        "entries/special/e2.json",
        r#"{"items":[{"source_id":"it2","basis":false}]}"#,
    );
    dir.write("entries_other/o1.json", r#"{"items":[{"basis":true}]}"#);
    let loader = dir
        .loader()
        .recursive(true)
        .tags(["all"])
        .unwrap()
        .folder_tags("agents", ["agent"])
        .unwrap()
        .folder_rule(FolderRule {
            path: "./entries/".into(),
            tags: vec!["entry".into(), "all".into()],
            sub_records: vec![
                SubRecordRule {
                    field: "items".into(),
                    id_field: Some("source_id".into()),
                    tags: vec!["entry_item".into()],
                },
                SubRecordRule {
                    field: "nested.notes".into(),
                    id_field: Some("id".into()),
                    tags: vec!["note".into()],
                },
            ],
        })
        .unwrap()
        .folder_tags("entries/special", ["special"])
        .unwrap();
    assert_eq!(loader.configured_folder_rules()[1].path, "entries");
    for bad in ["", ".", "/abs", "../escape", "entries/../agents"] {
        assert!(dir.loader().folder_tags(bad, ["x"]).is_err(), "{bad:?}");
    }
    assert!(
        dir.loader()
            .folder_tags("entries", ["a"])
            .unwrap()
            .folder_tags("./entries/", ["b"])
            .is_err()
    );
    for bad in ["", ".a", "a.", "a..b"] {
        assert!(dir.loader().sub_record(bad, ["x"]).is_err(), "{bad:?}");
    }
    let mut encoded = Vec::new();
    loader.encode_config(&mut encoded).unwrap();
    assert_eq!(encoded[0], 6);
    let reopened = JsonLoader::decode_config(dir.0.clone(), &encoded).unwrap();
    assert_eq!(
        reopened.configured_folder_rules(),
        loader.configured_folder_rules()
    );
    let mut fp_with_folders = Vec::new();
    reopened.schema_fingerprint(&mut fp_with_folders);
    let mut fp_without = Vec::new();
    dir.loader()
        .recursive(true)
        .tags(["all"])
        .unwrap()
        .schema_fingerprint(&mut fp_without);
    assert_ne!(fp_with_folders, fp_without);
    let col = reopened.build(Default::default()).await.unwrap();
    assert_eq!(
        ids(&col, Query::parse("#agent").unwrap()).await,
        ["agents/a1"]
    );
    assert_eq!(
        ids(&col, Query::parse("#entry").unwrap()).await,
        ["entries/e1", "entries/special/e2"]
    );
    assert_eq!(
        ids(&col, Query::parse("#special").unwrap()).await,
        ["entries/special/e2"]
    );
    assert_eq!(
        ids(&col, Query::parse("#entry && items.basis = true").unwrap()).await,
        ["entries/e1"]
    );
    assert_eq!(
        ids(&col, Query::parse("#entry_item && basis = true").unwrap()).await,
        ["it1"]
    );
    assert_eq!(
        ids(&col, Query::parse("#entry_item").unwrap()).await,
        ["it1", "it2"]
    );
    assert_eq!(
        ids(&col, Query::parse("#note && v = 7").unwrap()).await,
        ["n1"]
    );
    col.query(Query::parse("#note").unwrap())
        .delivery(FileDelivery::BytesAndRecord)
        .for_each(|res| {
            assert_eq!(res.payload.unwrap(), br#"{"id":"n1","v":7}"#);
            assert!(res.record.is_some());
        })
        .await
        .unwrap();
    assert_eq!(
        ids(
            &col,
            Query::parse("#all && !(#agent) && !(#entry)").unwrap()
        )
        .await,
        ["entries_other/o1", "top"]
    );
}

#[tokio::test]
async fn filename_id_mode_resolves_folder_self_relations_and_persists() {
    use obj_core::IndexLoader;
    let dir = Directory::new();
    dir.write("agents/a1.json", r#"{"name":"Krause"}"#);
    dir.write("agents/a2.json", r#"{"name":"Goethe"}"#);
    dir.write(
        "entries/e1.json",
        r#"{"title":"Almanach","agents":[{"source_id":"ea1","agent":"a1"}]}"#,
    );
    dir.write(
        "entries/e2.json",
        r#"{"title":"Other","agents":[{"source_id":"ea2","agent":"a2"}]}"#,
    );
    let loader = dir
        .loader()
        .recursive(true)
        .record_id_mode(RecordIdMode::Filename)
        .folder_tags("agents", ["agent"])
        .unwrap()
        .folder_rule(FolderRule {
            path: "entries".into(),
            tags: vec!["entry".into()],
            sub_records: vec![SubRecordRule {
                field: "agents".into(),
                id_field: Some("source_id".into()),
                tags: vec!["entry_agent".into()],
            }],
        })
        .unwrap()
        .index_field("name")
        .unwrap()
        .index_relation("agents[*].agent", "docs")
        .unwrap()
        .index_relation("agent", "docs")
        .unwrap();
    let mut encoded = Vec::new();
    loader.encode_config(&mut encoded).unwrap();
    let reopened = JsonLoader::decode_config(dir.0.clone(), &encoded).unwrap();
    assert_eq!(reopened.configured_record_id_mode(), RecordIdMode::Filename);
    let mut fp_filename = Vec::new();
    reopened.schema_fingerprint(&mut fp_filename);
    let mut fp_rel = Vec::new();
    JsonLoader::decode_config(dir.0.clone(), &encoded)
        .unwrap()
        .record_id_mode(RecordIdMode::RelativePath)
        .schema_fingerprint(&mut fp_rel);
    assert_ne!(fp_filename, fp_rel);

    let mut index = JsonIndex::new();
    loader
        .build_into(&mut index, "docs", BuildOptions::default())
        .await
        .unwrap();
    for (filter, want) in [
        (r#"#entry && agents.agent.name ?= "Krause""#, &["e1"][..]),
        (r#"#entry_agent && agent.name = "Krause""#, &["ea1"]),
        (r#"#agent && name = "Goethe""#, &["a2"]),
    ] {
        let mut found = Vec::new();
        let summary = index
            .query("docs", Query::parse(filter).unwrap())
            .delivery(FileDelivery::Locator)
            .for_each(|res| found.push(res.hit.id.to_owned()))
            .await
            .unwrap();
        assert_eq!(found, want, "{filter}");
        assert_eq!(summary.candidates_scanned, 0, "{filter}");
        assert_eq!(summary.scan_files_opened, 0, "{filter}");
    }
}

#[tokio::test]
async fn wildcard_index_relation_and_typed_field_normalize_settings_paths() {
    let dir = Directory::new();
    dir.write("places/p1.json", r#"{"name":"Weimar"}"#);
    dir.write("places/p2.json", r#"{"name":"Berlin"}"#);
    dir.write(
        "docs/d1.json",
        r#"{"places":["p1","p2"],"dates":["1796-01-15","1797-05-01"]}"#,
    );
    dir.write(
        "docs/d2.json",
        r#"{"places":["p2"],"dates":["1800-03-10"]}"#,
    );

    let mut index = JsonIndex::new();
    JsonLoader::new(dir.0.join("places"))
        .unwrap()
        .index_field("name")
        .unwrap()
        .build_into(&mut index, "places", BuildOptions::default())
        .await
        .unwrap();
    let docs_loader = JsonLoader::new(dir.0.join("docs"))
        .unwrap()
        .index_relation("places[*]", "places")
        .unwrap()
        .index_typed_field("dates[*]", FieldType::Date)
        .unwrap();
    assert_eq!(
        docs_loader
            .settings
            .fields
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec!["places", "dates"]
    );
    docs_loader
        .build_into(&mut index, "docs", BuildOptions::default())
        .await
        .unwrap();

    for (filter, want) in [
        (r#"places.name ?= "Weimar""#, &["d1"][..]),
        (r#"dates ?= 1796-01-15"#, &["d1"]),
        (r#"dates >= 1800-01-01"#, &["d2"]),
    ] {
        let mut found = Vec::new();
        let summary = index
            .query("docs", Query::parse(filter).unwrap())
            .delivery(FileDelivery::Locator)
            .for_each(|res| found.push(res.hit.id.to_owned()))
            .await
            .unwrap();
        assert_eq!(found, want, "{filter}");
        assert_eq!(summary.candidates_scanned, 0, "{filter}");
        assert_eq!(summary.scan_files_opened, 0, "{filter}");
    }
}

#[tokio::test]
async fn schema_integrity_and_filtered_pages_follow_live_rows() {
    use obj_core::{Schema, SchemaMode, SchemaOptions, UniquenessScope, ValidationRoute};
    let dir = Directory::new();
    dir.write("people/p.json", "{}");
    dir.write("docs/a.json", r#"{"code":"x","author":"p","n":1}"#);
    dir.write("docs/b.json", r#"{"code":"x","author":"p","n":2}"#);
    dir.write("docs/c.json", r#"{"code":"y","author":"p","n":3}"#);
    let mut index = JsonIndex::new();
    JsonLoader::new(dir.0.join("people"))
        .unwrap()
        .build_into(&mut index, "people", Default::default())
        .await
        .unwrap();
    JsonLoader::new(dir.0.join("docs"))
        .unwrap()
        .index_relation("author", "people")
        .unwrap()
        .index_field("code")
        .unwrap()
        .index_field("n")
        .unwrap()
        .build_into(&mut index, "docs", Default::default())
        .await
        .unwrap();
    let schema = Arc::new(
        serde_json::from_str::<Schema>(
            r#"{"type":"object","fields":{
       "code":{"type":"string","unique":true},"author":{"type":{"relation":{"target":"people"}}}
    }}"#,
        )
        .unwrap()
        .compile()
        .unwrap(),
    );
    let opts = SchemaOptions {
        mode: SchemaMode::InvalidOnly,
        allow_scan: false,
        ..Default::default()
    };
    let query = Query::parse("n >= 2 SORT BY n DESC").unwrap();
    let page = index
        .query("docs", query.clone())
        .schema(schema.clone(), opts.clone())
        .limit(1)
        .collect()
        .await
        .unwrap();
    assert_eq!(page.hits[0].hit.id, "b");
    assert_eq!(
        (
            page.summary.total,
            page.summary.delivery_files_opened,
            page.summary.scan_files_opened
        ),
        (1, 0, 0)
    );
    assert!(matches!(
        page.hits[0].validation.as_ref().unwrap().violations[0].kind,
        obj_core::ViolationKind::DuplicateValue { occurrences: 2 }
    ));
    let count = index
        .query("docs", query)
        .schema(
            schema.clone(),
            SchemaOptions {
                uniqueness_scope: UniquenessScope::QueryScope,
                ..opts.clone()
            },
        )
        .count()
        .await
        .unwrap();
    assert_eq!(count, 0);
    index.collection_mut("docs").unwrap().delete_by_id("a");
    let cancel = obj_core::CancelToken::none();
    let good = index
        .validate("docs", schema.clone(), opts.clone(), None, &cancel)
        .await
        .unwrap();
    assert_eq!((good.valid, good.files_opened), (2, 0));
    index.collection_mut("people").unwrap().delete_by_id("p");
    let bad = index
        .validate("docs", schema.clone(), opts.clone(), None, &cancel)
        .await
        .unwrap();
    assert_eq!((bad.invalid, bad.candidates_scanned), (2, 0));
    assert!(
        bad.by_rule
            .iter()
            .any(|r| r.route == ValidationRoute::IndexRelation && r.violating_records == 2)
    );
    let schemas = [("docs".into(), schema)].into_iter().collect();
    let sorted = index
        .query_many(&["docs", "people"], Query::parse("SORT BY n DESC").unwrap())
        .schemas(schemas, opts)
        .offset(1)
        .limit(1)
        .for_each(|r| {
            assert_eq!(r.result.hit.id, "b");
            assert!(!r.result.validation.unwrap().valid);
        })
        .await
        .unwrap();
    assert_eq!(sorted.total, 2);
}

#[tokio::test]
async fn standalone_file_collection_relation_and_query_modes() {
    use obj_core::{CancelToken, FileDelivery, Schema, SchemaMode, SchemaOptions, ValidationRoute};

    let dir = Directory::new();
    dir.write("docs/a.json", r#"{"author":"p1","score":10}"#);
    dir.write("docs/b.json", r#"{"author":"p2","score":2}"#);
    let col = JsonLoader::new(dir.0.join("docs"))
        .unwrap()
        .index_relation("author", "people")
        .unwrap()
        .index_field("score")
        .unwrap()
        .build(Default::default())
        .await
        .unwrap();
    let schema = Arc::new(
        serde_json::from_str::<Schema>(
            r#"{"type":"object","fields":{
                "author":{"type":{"relation":{"target":"people"}}},
                "score":{"type":"integer","number":{"min":"5"}}
            }}"#,
        )
        .unwrap()
        .compile()
        .unwrap(),
    );
    let opts = SchemaOptions {
        allow_scan: false,
        ..Default::default()
    };
    let summary = col
        .validate(schema.clone(), opts.clone(), None, &CancelToken::none())
        .await
        .unwrap();
    assert_eq!((summary.checked, summary.valid, summary.invalid), (2, 1, 1));
    assert_eq!((summary.files_opened, summary.candidates_scanned), (0, 0));
    assert!(
        summary
            .by_rule
            .iter()
            .any(|r| r.route == ValidationRoute::IndexDictionary)
    );
    let valid = col
        .query(Query::default())
        .schema(
            schema.clone(),
            SchemaOptions {
                mode: SchemaMode::ValidOnly,
                ..opts.clone()
            },
        )
        .collect()
        .await
        .unwrap();
    assert_eq!(valid.hits.len(), 1);
    assert_eq!(valid.hits[0].hit.id, "a");
    assert_eq!(valid.summary.delivery_files_opened, 0);

    let annotated = col
        .query(Query::default())
        .schema(
            schema.clone(),
            SchemaOptions {
                mode: SchemaMode::Annotate,
                ..opts.clone()
            },
        )
        .delivery(FileDelivery::Bytes)
        .collect()
        .await
        .unwrap();
    assert_eq!(annotated.hits.len(), 2);
    assert!(annotated.hits.iter().all(|h| h.payload.is_some()));
    assert_eq!(
        annotated
            .hits
            .iter()
            .filter(|h| !h.validation.as_ref().unwrap().valid)
            .count(),
        1
    );

    let cancel_source = obj_core::CancelSource::new();
    cancel_source.cancel();
    let cancelled = cancel_source.token();
    assert!(matches!(
        col.validate(schema, opts, None, &cancelled).await,
        Err(obj_core::Error::Cancelled)
    ));
}

#[tokio::test]
async fn persisted_file_collection_reopen_disables_seen_paths_shortcut() {
    use obj_core::{CancelToken, Error, Schema, SchemaOptions};

    let dir = Directory::new();
    dir.write("docs/a.json", r#"{"name":"ok"}"#);
    dir.write("docs/b.json", r#"{"name":"ok","extra":1}"#);
    let make_loader = || {
        JsonLoader::new(dir.0.join("docs"))
            .unwrap()
            .index_field("name")
            .unwrap()
    };
    let mut col = make_loader().build(Default::default()).await.unwrap();
    let index_dir = dir.0.join("idx");
    col.save(&index_dir).unwrap();
    let reopened = make_loader()
        .open(Default::default(), &index_dir, Default::default())
        .unwrap();
    let schema = Arc::new(
        serde_json::from_str::<Schema>(
            r#"{"type":"object","additional_fields":false,"fields":{"name":{"type":"string"}}}"#,
        )
        .unwrap()
        .compile()
        .unwrap(),
    );
    let no_scan = SchemaOptions {
        allow_scan: false,
        ..Default::default()
    };
    assert!(matches!(
        reopened
            .validate(schema.clone(), no_scan, None, &CancelToken::none())
            .await,
        Err(Error::SchemaRequiresScan { .. })
    ));
    let scanned = reopened
        .validate(schema, SchemaOptions::default(), None, &CancelToken::none())
        .await
        .unwrap();
    assert_eq!((scanned.checked, scanned.valid, scanned.invalid), (2, 1, 1));
    assert_eq!(scanned.candidates_scanned, 2);
}

#[tokio::test]
async fn file_collection_refresh_and_raw_fallback_validation() {
    use obj_core::{CancelToken, Schema, SchemaOptions};

    let dir = Directory::new();
    dir.write("docs/a.json", r#"{"code":"dup"}"#);
    dir.write("docs/b.json", r#"{"code":"dup"}"#);
    dir.write("docs/broken.json", "{not valid json");
    let mut col = JsonLoader::new(dir.0.join("docs"))
        .unwrap()
        .index_field("code")
        .unwrap()
        .build(Default::default())
        .await
        .unwrap();
    let schema = Arc::new(
        serde_json::from_str::<Schema>(
            r#"{"type":"object","fields":{"code":{"type":"string","unique":true}}}"#,
        )
        .unwrap()
        .compile()
        .unwrap(),
    );
    let opts = SchemaOptions {
        allow_scan: false,
        ..Default::default()
    };
    let before = col
        .validate(schema.clone(), opts.clone(), None, &CancelToken::none())
        .await
        .unwrap();
    assert_eq!(
        (before.checked, before.invalid, before.files_opened),
        (2, 2, 0)
    );

    dir.write("docs/b.json", r#"{"code":"unique"}"#);
    col.refresh().await.unwrap();
    let after = col
        .validate(schema, opts, None, &CancelToken::none())
        .await
        .unwrap();
    assert_eq!((after.checked, after.valid, after.invalid), (2, 2, 0));
}

#[tokio::test]
async fn multi_collection_sorted_annotate_and_relation_filtered_validate() {
    use obj_core::{CancelToken, FileDelivery, Schema, SchemaMode, SchemaOptions};

    let dir = Directory::new();
    dir.write("people/ada.json", r#"{"name":"Ada"}"#);
    dir.write("people/bob.json", r#"{"name":"Bob"}"#);
    dir.write("docs/real.txt", "asset");
    dir.write(
        "docs/d1.json",
        r#"{"author":"ada","asset":"real.txt","n":2,"extra":"ok"}"#,
    );
    dir.write(
        "docs/d2.json",
        r#"{"author":"bob","asset":"missing.txt","n":1,"extra":99}"#,
    );
    let mut index = JsonIndex::new();
    JsonLoader::new(dir.0.join("people"))
        .unwrap()
        .index_field("name")
        .unwrap()
        .build_into(&mut index, "people", Default::default())
        .await
        .unwrap();
    JsonLoader::new(dir.0.join("docs"))
        .unwrap()
        .index_relation("author", "people")
        .unwrap()
        .index_field("asset")
        .unwrap()
        .index_field("n")
        .unwrap()
        .build_into(&mut index, "docs", Default::default())
        .await
        .unwrap();
    let doc_schema = Arc::new(
        serde_json::from_str::<Schema>(
            r#"{"type":"object","fields":{
                "asset":{"type":"file","path_check":"exists"},
                "extra":{"type":"string"}
            }}"#,
        )
        .unwrap()
        .compile()
        .unwrap(),
    );
    let filtered = index
        .validate(
            "docs",
            doc_schema.clone(),
            SchemaOptions {
                check_filesystem: true,
                ..Default::default()
            },
            Some(Arc::new(Query::parse(r#"author.name = "Ada""#).unwrap())),
            &CancelToken::none(),
        )
        .await
        .unwrap();
    assert_eq!(
        (filtered.checked, filtered.valid, filtered.invalid),
        (1, 1, 0)
    );
    assert_eq!(filtered.fs_stats_performed, 1);

    let schemas: std::collections::BTreeMap<String, Arc<obj_core::CompiledSchema>> =
        [("docs".into(), doc_schema)].into_iter().collect();
    let count_annotate = index
        .query_many(&["docs", "people"], Query::default())
        .schemas(schemas.clone(), SchemaOptions::default())
        .count()
        .await
        .unwrap();
    assert_eq!(count_annotate, 4);

    let mut seen = Vec::new();
    index
        .query_many(&["docs", "people"], Query::parse("SORT BY n DESC").unwrap())
        .schemas(
            schemas,
            SchemaOptions {
                mode: SchemaMode::Annotate,
                ..Default::default()
            },
        )
        .delivery(FileDelivery::Locator)
        .for_each(|r| {
            assert!(r.result.record.is_none());
            assert!(r.result.payload.is_none());
            seen.push((
                r.collection.to_owned(),
                r.result.hit.id.to_owned(),
                r.result.validation.map(|v| v.valid),
            ));
        })
        .await
        .unwrap();
    assert_eq!(seen.len(), 4);
    assert!(seen.contains(&("docs".into(), "d1".into(), Some(true))));
    assert!(seen.contains(&("docs".into(), "d2".into(), Some(false))));
    assert!(seen.contains(&("people".into(), "ada".into(), None)));
}

#[tokio::test]
async fn extension_rules_use_file_indexes_and_count_direct_elements() {
    use obj_core::{Schema, SchemaMode, SchemaOptions};
    let dir = Directory::new();
    dir.write(
        "a.json",
        r#"{"n":0.3,"payload":"eyJpdGVtcyI6WzFdfQ","tags":["a"]}"#,
    );
    dir.write(
        "b.json",
        r#"{"n":0.31,"payload":"eyJpdGVtcyI6WzIsMl19","tags":[["a"]]}"#,
    );
    let loader = || {
        JsonLoader::new(&dir.0)
            .unwrap()
            .index_field("n")
            .unwrap()
            .index_field("payload")
            .unwrap()
            .index_field("tags")
            .unwrap()
    };
    let col = loader().build(Default::default()).await.unwrap();
    let mut index = JsonIndex::new();
    loader()
        .build_into(&mut index, "docs", Default::default())
        .await
        .unwrap();
    let compile = |s| {
        Arc::new(
            serde_json::from_str::<Schema>(s)
                .unwrap()
                .compile()
                .unwrap(),
        )
    };
    let schema = compile(
        r#"{"type":"object","fields":{"n":{"type":"number","number":{"multiple_of":"0.1"}},"payload":{"type":"string","content":{"encoding":"base64url","media_type":"application/json","schema":{"type":"object","fields":{"items":{"type":"array","items":{"unique":true}}}}}}}}"#,
    );
    let options = SchemaOptions {
        allow_scan: false,
        ..Default::default()
    };
    let cancel = obj_core::CancelToken::none();
    for summary in [
        col.validate(schema.clone(), options.clone(), None, &cancel)
            .await
            .unwrap(),
        index
            .validate("docs", schema, options.clone(), None, &cancel)
            .await
            .unwrap(),
    ] {
        assert!(
            summary
                .by_rule
                .iter()
                .any(|r| r.route == obj_core::ValidationRoute::IndexUniqueness
                    && r.violating_records == 1)
        );
        assert_eq!(
            (
                summary.checked,
                summary.invalid,
                summary.files_opened,
                summary.candidates_scanned
            ),
            (2, 1, 0, 0)
        );
    }
    let schema = compile(
        r#"{"type":"object","fields":{"tags":{"type":"array","contains":{"type":"string"}}}}"#,
    );
    assert!(matches!(
        col.validate(schema.clone(), options, None, &cancel).await,
        Err(obj_core::Error::SchemaRequiresScan { .. })
    ));
    for (mode, ids) in [
        (SchemaMode::ValidOnly, vec!["a"]),
        (SchemaMode::InvalidOnly, vec!["b"]),
        (SchemaMode::Annotate, vec!["a", "b"]),
    ] {
        let page = col
            .query(Query::default())
            .schema(
                schema.clone(),
                SchemaOptions {
                    mode,
                    ..Default::default()
                },
            )
            .collect()
            .await
            .unwrap();
        assert_eq!(
            page.hits
                .iter()
                .map(|h| h.hit.id.as_str())
                .collect::<Vec<_>>(),
            ids
        );
    }
}

#[tokio::test]
async fn temporal_bounds_validate_typed_and_text_indexes_without_opening_files() {
    use obj_core::{Schema, SchemaOptions, ValidationRoute};
    let dir = Directory::new();
    dir.write("a.json",r#"{"published":"2024-02-29","opens":"12:00:00.000000001","updated":"2024-03-01T05:30:00+05:30"}"#);
    dir.write(
        "b.json",
        r#"{"published":"2024-02-28","opens":"11:59:59","updated":"2024-02-29T16:59:59-07:00"}"#,
    );
    let schema = Arc::new(
        serde_json::from_str::<Schema>(
            r#"{"type":"object","fields":{
        "published":{"type":"date","temporal":{"min":"2024-02-29"}},
        "opens":{"type":"time","temporal":{"exclusive_min":"12:00:00"}},
        "updated":{"type":"datetime","temporal":{"min":"2024-03-01T00:00:00Z"}}
    }}"#,
        )
        .unwrap()
        .compile()
        .unwrap(),
    );
    for typed in [true, false] {
        let mut loader = dir.loader();
        for (key, ty) in [
            ("published", FieldType::Date),
            ("opens", FieldType::Time),
            ("updated", FieldType::Datetime),
        ] {
            loader = if typed {
                loader.index_typed_field(key, ty)
            } else {
                loader.index_field(key)
            }
            .unwrap();
        }
        let col = loader.build(Default::default()).await.unwrap();
        let summary = col
            .validate(
                schema.clone(),
                SchemaOptions {
                    allow_scan: false,
                    ..Default::default()
                },
                None,
                &obj_core::CancelToken::none(),
            )
            .await
            .unwrap();
        assert_eq!(
            (
                summary.valid,
                summary.invalid,
                summary.candidates_scanned,
                summary.files_opened
            ),
            (1, 1, 0, 0)
        );
        assert_eq!(summary.by_rule.len(), 3);
        assert!(
            summary
                .by_rule
                .iter()
                .all(|r| r.route == ValidationRoute::IndexDictionary && r.violating_records == 1)
        );
    }
}

#[tokio::test]
async fn fused_schema_scan_reads_each_candidate_once_and_reuses_winning_bytes() {
    use obj_core::{CancelToken, Schema, SchemaMode, SchemaOptions, UniquenessScope};
    let dir = Directory::new();
    for i in 0..256 {
        let row = serde_json::json!({"note":if i%3==0{"other"}else{"needle"},
            "gate":i%2==0,"rank":255-i,"ref":"000.json","code":i/2,"alias":i/2,
            "a":1,"b":2,"c":3,"d":4,"r":0,"s":0,"t":0});
        dir.write(&format!("{i:03}.json"), &row.to_string());
    }
    let schema = |unique: bool| {
        let mut fields = serde_json::json!({"ref":{"type":"file","path_check":"exists"},
            "gate":{"type":"bool","enum":[true]},"code":{"type":"integer","unique":unique},
            "alias":{"type":"integer","unique":unique}});
        for name in ["a", "b", "c", "d", "r", "s", "t"] {
            fields[name] = serde_json::json!({"type":"integer"});
        }
        Arc::new(
            serde_json::from_value::<Schema>(serde_json::json!({"type":"object","fields":fields}))
                .unwrap()
                .compile()
                .unwrap(),
        )
    };
    let cancel = CancelToken::none();
    let mut previous = None;
    for workers in [1, 8] {
        let mut loader = dir.loader().auto_fts(false);
        for field in ["a", "b", "c", "d", "gate", "code"] {
            loader = loader.index_field(field).unwrap();
        }
        let col = loader
            .build(BuildOptions {
                max_workers: std::num::NonZeroUsize::new(workers),
                segment_records: Some(64),
                ..Default::default()
            })
            .await
            .unwrap();
        let unique = schema(true);
        let full = col
            .validate(unique.clone(), SchemaOptions::default(), None, &cancel)
            .await
            .unwrap();
        assert_eq!(
            (
                full.checked,
                full.invalid,
                full.files_opened,
                full.candidates_scanned,
                full.fs_stats_performed
            ),
            (256, 256, 256, 256, 1)
        );
        for mode in [SchemaMode::ValidOnly, SchemaMode::InvalidOnly] {
            let opts = SchemaOptions {
                mode,
                uniqueness_scope: UniquenessScope::QueryScope,
                ..Default::default()
            };
            for delivery in [FileDelivery::Bytes, FileDelivery::Record] {
                let mut query = Query::parse("note = \"needle\" SORT BY rank").unwrap();
                query.limit = Some(16);
                let page = col
                    .query(query)
                    .schema(unique.clone(), opts.clone())
                    .delivery(delivery)
                    .collect()
                    .await
                    .unwrap();
                assert_eq!(page.summary.scan_files_opened, 256);
                assert_eq!(page.summary.delivery_files_opened, 0);
                assert_eq!(page.hits.len(), 16);
                for hit in &page.hits {
                    let i = hit.hit.id.parse::<usize>().unwrap();
                    let valid = i % 2 == 0 && (i + 1) % 3 == 0;
                    assert_eq!(valid, mode == SchemaMode::ValidOnly);
                    assert_eq!(hit.validation.as_ref().unwrap().valid, valid);
                }
            }
        }
        let query = Query::parse("note = \"needle\"").unwrap();
        let selected = col
            .query(query.clone())
            .schema(
                schema(false),
                SchemaOptions {
                    mode: SchemaMode::ValidOnly,
                    ..Default::default()
                },
            )
            .delivery(FileDelivery::Bytes)
            .collect()
            .await
            .unwrap();
        assert_eq!(
            (
                selected.summary.total,
                selected.summary.scan_files_opened,
                selected.summary.delivery_files_opened
            ),
            (85, 128, 0)
        );
        let filtered = col
            .validate(
                unique.clone(),
                SchemaOptions {
                    uniqueness_scope: UniquenessScope::QueryScope,
                    ..Default::default()
                },
                Some(Arc::new(query)),
                &cancel,
            )
            .await
            .unwrap();
        let result = (
            filtered.valid,
            filtered.invalid,
            filtered.by_rule,
            filtered.fs_stats_performed,
        );
        if let Some(first) = &previous {
            assert_eq!(first, &result);
        }
        previous = Some(result);
    }
}

#[tokio::test]
async fn schema_workers_agree_on_randomized_filtered_annotations_and_scoped_stats() {
    use obj_core::{CancelToken, Schema, SchemaMode, SchemaOptions, UniquenessScope};
    let dir = Directory::new();
    let mut seed = 8093u32;
    for i in 0..257 {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let n = seed >> 16;
        let hit = !n.is_multiple_of(4);
        dir.write(
            &format!("{i:03}.json"),
            &serde_json::json!({
                "note":if hit{"yes"}else{"no"},
                "path":if hit{"000.json".to_string()}else{format!("nonmatch-{i}")},
                "n": n%23, "keys":[n%179, n%241],
                "content":if n.is_multiple_of(5){"{}"}else{"{\"flag\":false}"}
            })
            .to_string(),
        );
    }
    let definition = serde_json::json!({"type":"object","fields":{
        "path":{"type":"file","path_check":"exists"},
        "n":{"type":"number","number":{"multiple_of":"3"}},
        "keys":{"type":"array","items":{"type":"integer","unique":true}},
        "content":{"type":"string","content":{"media_type":"application/json","schema":{
            "type":"object","fields":{"flag":{"type":"bool","required":true}}}}}
    }});
    let schema = Arc::new(
        serde_json::from_value::<Schema>(definition)
            .unwrap()
            .compile()
            .unwrap(),
    );
    let query = Query::parse("note = \"yes\" SORT BY n DESC").unwrap();
    let options = SchemaOptions {
        uniqueness_scope: UniquenessScope::QueryScope,
        max_violations_per_record: 2,
        ..Default::default()
    };
    let mut reference = None;
    for workers in [1, 8] {
        let col = dir
            .loader()
            .auto_fts(false)
            .index_field("path")
            .unwrap()
            .build(BuildOptions {
                max_workers: std::num::NonZeroUsize::new(workers),
                segment_records: Some(64),
                ..Default::default()
            })
            .await
            .unwrap();
        let summary = col
            .validate(
                schema.clone(),
                options.clone(),
                Some(Arc::new(query.clone())),
                &CancelToken::none(),
            )
            .await
            .unwrap();
        assert_eq!(summary.fs_stats_performed, 1);
        assert_eq!(summary.files_opened, 257);
        let mut results = Vec::new();
        for mode in [
            SchemaMode::Annotate,
            SchemaMode::InvalidOnly,
            SchemaMode::ValidOnly,
        ] {
            let page = col
                .query(query.clone())
                .schema(
                    schema.clone(),
                    SchemaOptions {
                        mode,
                        ..options.clone()
                    },
                )
                .delivery(FileDelivery::Record)
                .collect()
                .await
                .unwrap();
            results.push(
                page.hits
                    .into_iter()
                    .map(|h| (h.hit.id, h.validation.unwrap()))
                    .collect::<Vec<_>>(),
            );
        }
        let current = (
            summary.checked,
            summary.valid,
            summary.invalid,
            summary.by_rule,
            results,
        );
        if let Some(first) = &reference {
            assert_eq!(first, &current);
        }
        reference = Some(current);
        let source = obj_core::CancelSource::new();
        let cancel = source.token();
        source.cancel();
        assert!(matches!(
            col.validate(schema.clone(), options.clone(), None, &cancel)
                .await,
            Err(Error::Cancelled)
        ));
    }
}

#[tokio::test]
async fn late_unique_winners_reopen_only_when_the_retention_budget_is_exhausted() {
    use obj_core::{Schema, SchemaMode, SchemaOptions};
    let dir = Directory::new();
    let padding = "x".repeat(600 * 1024);
    for i in 0..18 {
        let row = serde_json::json!({"key":if i<16{i/2}else{i},"padding":padding});
        dir.write(&format!("{i:02}.json"), &row.to_string());
    }
    let schema = Arc::new(
        serde_json::from_value::<Schema>(serde_json::json!({
            "type":"object","fields":{"key":{"type":"integer","unique":true}}
        }))
        .unwrap()
        .compile()
        .unwrap(),
    );
    let col = dir
        .loader()
        .auto_fts(false)
        .build(BuildOptions {
            max_workers: std::num::NonZeroUsize::new(1),
            ..Default::default()
        })
        .await
        .unwrap();
    let page = col
        .query(Query::parse("SORT BY key DESC").unwrap())
        .schema(
            schema,
            SchemaOptions {
                mode: SchemaMode::ValidOnly,
                ..Default::default()
            },
        )
        .delivery(FileDelivery::Bytes)
        .collect()
        .await
        .unwrap();
    assert_eq!(
        page.hits
            .iter()
            .map(|h| h.hit.id.as_str())
            .collect::<Vec<_>>(),
        ["17", "16"]
    );
    assert_eq!(page.summary.scan_files_opened, 18);
    assert_eq!(page.summary.delivery_files_opened, 2);
    assert!(
        page.hits
            .iter()
            .all(|h| h.payload.as_ref().unwrap().len() > padding.len())
    );
}

#[tokio::test]
async fn indexed_invalidity_prunes_pending_filter_before_a_file_open() {
    use obj_core::{Schema, SchemaMode, SchemaOptions};
    let dir = Directory::new();
    for i in 0..32 {
        dir.write(
            &format!("{i}.json"),
            &serde_json::json!({"n":i,"note":"yes"}).to_string(),
        );
    }
    let col = dir
        .loader()
        .auto_fts(false)
        .index_field("n")
        .unwrap()
        .build(Default::default())
        .await
        .unwrap();
    let schema = Arc::new(
        serde_json::from_value::<Schema>(serde_json::json!({
            "type":"object","fields":{"n":{"type":"number","number":{"max":"30"}}}
        }))
        .unwrap()
        .compile()
        .unwrap(),
    );
    let page = col
        .query(Query::parse("note = \"yes\"").unwrap())
        .schema(
            schema,
            SchemaOptions {
                mode: SchemaMode::InvalidOnly,
                ..Default::default()
            },
        )
        .delivery(FileDelivery::Record)
        .collect()
        .await
        .unwrap();
    assert_eq!(page.hits[0].hit.id, "31");
    assert_eq!(
        (
            page.summary.total,
            page.summary.scan_files_opened,
            page.summary.delivery_files_opened
        ),
        (1, 1, 0)
    );
}

#[tokio::test]
async fn annotate_unique_scan_reports_exact_io_counts() {
    use obj_core::{Schema, SchemaMode, SchemaOptions, UniquenessScope};

    let dir = Directory::new();
    for i in 0..16 {
        let code = if i < 2 { "dup" } else { "ok" };
        let tag = if i % 2 == 0 { "keep" } else { "skip" };
        dir.write(
            &format!("{i:02}.json"),
            &serde_json::json!({"code": if i < 2 { code.into() } else { format!("{code}-{i}") }, "tag": tag})
                .to_string(),
        );
    }
    let unindexed = dir
        .loader()
        .auto_fts(false)
        .build(Default::default())
        .await
        .unwrap();
    let indexed = dir
        .loader()
        .auto_fts(false)
        .index_field("code")
        .unwrap()
        .build(Default::default())
        .await
        .unwrap();
    let schema = Arc::new(
        serde_json::from_value::<Schema>(serde_json::json!({
            "type": "object",
            "fields": { "code": { "type": "string", "unique": true } }
        }))
        .unwrap()
        .compile()
        .unwrap(),
    );

    let full = unindexed
        .query(Query::default())
        .schema(
            schema.clone(),
            SchemaOptions {
                mode: SchemaMode::Annotate,
                ..Default::default()
            },
        )
        .delivery(FileDelivery::Record)
        .collect()
        .await
        .unwrap();
    assert_eq!(
        (
            full.summary.total,
            full.summary.candidates_scanned,
            full.summary.scan_files_opened,
            full.summary.delivery_files_opened
        ),
        (16, 16, 16, 0)
    );
    assert_eq!(
        full.hits
            .iter()
            .filter(|h| !h.validation.as_ref().unwrap().valid)
            .count(),
        2
    );

    let scoped = unindexed
        .query(Query::parse(r#"tag = "keep""#).unwrap())
        .schema(
            schema.clone(),
            SchemaOptions {
                mode: SchemaMode::Annotate,
                uniqueness_scope: UniquenessScope::QueryScope,
                ..Default::default()
            },
        )
        .delivery(FileDelivery::Record)
        .collect()
        .await
        .unwrap();
    assert_eq!(
        (
            scoped.summary.total,
            scoped.summary.candidates_scanned,
            scoped.summary.scan_files_opened,
            scoped.summary.delivery_files_opened
        ),
        (8, 16, 16, 0)
    );
    assert!(
        scoped
            .hits
            .iter()
            .all(|h| h.validation.as_ref().unwrap().valid)
    );

    let indexed_filtered = indexed
        .query(Query::parse(r#"tag = "keep""#).unwrap())
        .schema(
            schema,
            SchemaOptions {
                mode: SchemaMode::Annotate,
                ..Default::default()
            },
        )
        .delivery(FileDelivery::Record)
        .collect()
        .await
        .unwrap();
    assert_eq!(
        (
            indexed_filtered.summary.total,
            indexed_filtered.summary.candidates_scanned,
            indexed_filtered.summary.scan_files_opened,
            indexed_filtered.summary.delivery_files_opened
        ),
        (8, 16, 16, 0)
    );
    assert_eq!(
        indexed_filtered
            .hits
            .iter()
            .filter(|h| !h.validation.as_ref().unwrap().valid)
            .count(),
        1
    );
}
