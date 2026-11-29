use super::*;
use obj_core::{CaseSensitivity, IndexTarget, Query, Term};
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
        .execute(query, |hit| {
            ids.push(hit.id);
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
        let hit = all.catalog().metadata(nested.to_str().unwrap()).unwrap();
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
fn errors_name_the_file_and_duplicate_stems_fail() {
    let dir = Directory::new();
    assert!(dir.loader().extensions(["foo*"]).is_err());
    assert!("items[*].name = 2".parse::<obj_core::Path>().is_err());
    dir.write("bad.json", "{");
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let error = dir
            .loader()
            .load(Settings::default(), BuildOptions::default())
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("bad.json"));
        dir.write("bad.json", "{}");
        dir.write("bad.record", "[]");
        let error = dir
            .loader()
            .extensions(["json", "record"])
            .unwrap()
            .load(Settings::default(), BuildOptions::default())
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("duplicate record ID bad"));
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

#[cfg(all(feature = "macos-ready-queue", target_os = "macos"))]
#[test]
fn queued_batches_match_direct_indexes_across_oversized_files() {
    let (done, finished) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let dir = Directory::new();
        let padding = " ".repeat(256 * 1024);
        for i in 0..400 {
            let prefix = if matches!(i % 100, 0 | 1 | 65) {
                &padding[..]
            } else {
                ""
            };
            dir.write(
                &format!("{i:03}.json"),
                &format!("{prefix}{{\"title\":\"batch test\",\"rank\":{i}}}"),
            );
        }
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let options = BuildOptions {
                max_workers: std::num::NonZeroUsize::new(4),
            };
            let settings = Settings {
                auto_fts: true,
                fields: vec!["rank".parse().unwrap()],
            };
            let direct = FileCollection::build(dir.loader(), settings.clone(), options)
                .await
                .unwrap();
            let shared = dir.loader().load(settings, options).await.unwrap();
            assert_eq!(shared.catalog().len(), 400);
            for i in 0..400 {
                let id = format!("{i:03}");
                let a = direct.catalog().metadata(&id).unwrap();
                let b = shared.catalog().metadata(&id).unwrap();
                assert_eq!(
                    (a.ordinal, a.path, a.range, a.version),
                    (b.ordinal, b.path, b.range, b.version)
                );
            }
            for predicate in ["rank = 65", "\"batch\""] {
                let query = Query::parse(predicate).unwrap();
                assert_eq!(ids(&direct, query.clone()).await, ids(&shared, query).await);
            }
        });
        done.send(()).unwrap();
    });
    finished
        .recv_timeout(std::time::Duration::from_secs(20))
        .unwrap();
    thread.join().unwrap();
}
