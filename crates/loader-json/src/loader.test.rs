use super::*;
use obj_core::{CaseSensitivity, FileDelivery, IndexTarget, Query, Term};
use std::{
    convert::Infallible,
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
        .execute(query, FileDelivery::Locator, |result| {
            ids.push(result.hit.id);
            Ok::<_, Infallible>(())
        })
        .await
        .unwrap();
    assert_eq!(ids.len() as u64, summary.total);
    ids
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
                .record_id(&dir.0.join("group/entry.json"), 0..10),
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
                    },
                    BuildOptions::default(),
                )
                .await
                .unwrap();
            let field = || obj_core::parse_filter("group = 1").unwrap();
            let text = || Term::Fts {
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
            .execute(
                Query::parse(r#""needle""#).unwrap(),
                FileDelivery::Bytes,
                |result| {
                    values.push(obj_core::helpers::json_from_slice(result.payload.unwrap())?);
                    Ok::<_, serde_json::Error>(())
                },
            )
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
