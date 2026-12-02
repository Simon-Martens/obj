use super::{RawTextRecord, is_likely_binary};
use crate::{Record, Value};

#[test]
fn raw_text_preserves_bytes_and_checks_only_the_binary_probe() {
    let source = b"a\xffz";
    assert!(!RawTextRecord::new(source).is_raw_fallback());
    let row = RawTextRecord::fallback(source);
    assert!(row.is_raw_fallback());
    assert_eq!(row.as_bytes(), source);
    assert_eq!(Value::from_record(&row).unwrap(), Value::from("a�z"));
    let mut probe = vec![b'a'; 8193];
    probe[8192] = 0;
    assert!(!is_likely_binary(&probe));
    probe[8191] = 0;
    assert!(is_likely_binary(&probe));
}

#[cfg(feature = "file-ingestion")]
mod files {
    use crate::helpers::{RawTextLoader, RawTextMode};
    use crate::{
        BuildOptions, CacheOptions, CompactPolicy, Error, FileCollection, FileDelivery, FileIndex,
        IndexLoader, Query, Settings, Value,
    };
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
    };

    /// Isolate concurrent loader tests and release the entire fixture on completion.
    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("obj-raw-loader-{}-{n}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    async fn build(loader: RawTextLoader) -> FileCollection<RawTextLoader> {
        FileCollection::build(loader, Settings::default(), BuildOptions::default())
            .await
            .unwrap()
    }
    async fn hits(
        col: &FileCollection<RawTextLoader>,
        q: Query<'static>,
    ) -> Vec<(String, Vec<u8>)> {
        let mut rows = Vec::new();
        let stats = col
            .query(q)
            .delivery(FileDelivery::Bytes)
            .for_each(|r| {
                assert!(!r.hit.is_raw_fallback);
                rows.push((r.hit.id.to_owned(), r.payload.unwrap().to_vec()));
            })
            .await
            .unwrap();
        assert_eq!(stats.raw_total, 0);
        rows
    }

    #[tokio::test]
    async fn whole_files_support_metadata_evidence_and_lossy_text() {
        let dir = Directory::new();
        fs::write(dir.0.join("a.log"), b"foo \xff").unwrap();
        fs::write(dir.0.join("b.log"), b"FOO ok").unwrap();
        fs::write(dir.0.join("binary.log"), b"foo\0").unwrap();
        let loader = RawTextLoader::new(&dir.0).unwrap();
        let col = build(loader.clone()).await;
        for (f, n) in [
            (r#""foo""#, 1),
            (r#""foo":i"#, 2),
            (r"/^foo/i", 2),
            (r#"@file.name = "b.log""#, 1),
            ("@file.size = 5", 1),
            (r#"@root ~ "�""#, 1),
        ] {
            assert_eq!(hits(&col, Query::parse(f).unwrap()).await.len(), n, "{f}");
        }
        let mut sorted = Query::parse("SORT BY @file.name DESC").unwrap();
        sorted.offset = 1;
        sorted.limit = Some(1);
        assert_eq!(
            hits(&col, sorted).await,
            [("a.log".into(), b"foo \xff".to_vec())]
        );
        let q = Query::parse(r#""foo""#).unwrap();
        col.query(q)
            .delivery(FileDelivery::Record)
            .evidence(Default::default())
            .try_for_each(|r| {
                assert_eq!(Value::from_record(r.record.unwrap())?, Value::from("foo �"));
                let e = &r.evidence.unwrap().matches[0];
                assert_eq!(e.target, crate::Path::default().into());
                assert_eq!((e.spans[0].start, e.spans[0].end), (0, 3));
                Ok::<_, Error>(())
            })
            .await
            .unwrap();
        let col = build(loader.skip_binary(false)).await;
        assert_eq!(hits(&col, Query::parse(r#""foo""#).unwrap()).await.len(), 2);
    }

    #[tokio::test]
    async fn line_ids_ranges_and_decoding_follow_original_bytes() {
        let dir = Directory::new();
        let bytes = b"a\r\n\nlast";
        fs::write(dir.0.join("lines"), bytes).unwrap();
        fs::write(dir.0.join("empty"), b"").unwrap();
        fs::write(dir.0.join("terminated"), b"x\n").unwrap();
        let col = build(RawTextLoader::new(&dir.0).unwrap().mode(RawTextMode::Lines)).await;
        let mut rows = Vec::new();
        col.query(Query::default())
            .delivery(FileDelivery::BytesAndRecord)
            .try_for_each(|r| {
                rows.push((
                    r.hit.id.to_owned(),
                    r.hit.range,
                    r.payload.unwrap().to_vec(),
                    Value::from_record(r.record.unwrap())?,
                ));
                Ok::<_, Error>(())
            })
            .await
            .unwrap();
        let expected = [
            ("lines:1", 0..2, b"a\r".as_slice(), "a"),
            ("lines:2", 3..3, b"".as_slice(), ""),
            ("lines:3", 4..8, b"last".as_slice(), "last"),
            ("terminated:1", 0..1, b"x".as_slice(), "x"),
        ];
        assert_eq!(rows.len(), expected.len());
        for ((id, range, payload, value), (want_id, want_range, raw, decoded)) in
            rows.into_iter().zip(expected)
        {
            assert_eq!(
                (id.as_str(), range, payload.as_slice(), value),
                (want_id, want_range, raw, Value::from(decoded))
            );
        }
        let result = hits(&col, Query::parse(r"/^a$/").unwrap()).await;
        assert_eq!(result, [("lines:1".into(), b"a\r".to_vec())]);
    }

    #[tokio::test]
    async fn discovery_matches_regular_files_and_case_sensitive_extensions() {
        let dir = Directory::new();
        fs::create_dir(dir.0.join("sub")).unwrap();
        for path in ["a.log", "b.LOG", "sub/child.log", "plain"] {
            fs::write(dir.0.join(path), "ok").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.0.join("sub"), dir.0.join("symlink")).unwrap();
        let loader = RawTextLoader::new(&dir.0).unwrap().extensions(["log"]);
        assert_eq!(
            hits(&build(loader.clone()).await, Query::default())
                .await
                .len(),
            1
        );
        let rows = hits(&build(loader.recursive(true)).await, Query::default()).await;
        assert_eq!(
            rows.iter().map(|r| Path::new(&r.0)).collect::<Vec<_>>(),
            [Path::new("a.log"), Path::new("sub/child.log")]
        );
    }

    #[test]
    fn config_decode_rejects_truncation_invalid_flags_and_unbounded_counts() {
        let dir = Directory::new();
        let loader = RawTextLoader::new(&dir.0)
            .unwrap()
            .extensions(["log", "md"])
            .mode(RawTextMode::Lines)
            .recursive(true)
            .skip_binary(false);
        let mut cfg = Vec::new();
        loader.encode_config(&mut cfg).unwrap();
        assert_eq!(
            loader,
            RawTextLoader::decode_config(dir.0.clone(), &cfg).unwrap()
        );
        for n in 0..cfg.len() {
            assert!(RawTextLoader::decode_config(dir.0.clone(), &cfg[..n]).is_err());
        }
        for offset in [0, 1, 2, 3, 7, 12] {
            let mut bad = cfg.clone();
            bad[offset] = 255;
            assert!(RawTextLoader::decode_config(dir.0.clone(), &bad).is_err());
        }
        cfg.push(0);
        assert!(RawTextLoader::decode_config(dir.0.clone(), &cfg).is_err());
    }

    #[tokio::test]
    async fn reopen_refresh_and_compact_retain_loader_settings_and_records() {
        for use_mmap in [false, true] {
            let dir = Directory::new();
            let src = dir.0.join("src");
            let cache = dir.0.join("cache");
            fs::create_dir_all(src.join("sub")).unwrap();
            fs::write(src.join("sub/log.txt"), "one\ntwo\n").unwrap();
            fs::write(src.join("gone.txt"), "removed").unwrap();
            let loader = RawTextLoader::new(&src)
                .unwrap()
                .recursive(true)
                .extensions(["txt"])
                .mode(RawTextMode::Lines);
            let mut index = FileIndex::new();
            index
                .build_collection("text", loader, Settings::default(), BuildOptions::default())
                .await
                .unwrap();
            index.save(&cache).unwrap();
            let mut index = FileIndex::<RawTextLoader>::open(
                &cache,
                BuildOptions::default(),
                CacheOptions {
                    use_mmap,
                    ..Default::default()
                },
            )
            .unwrap();
            let col = index.collection_mut("text").unwrap();
            assert_eq!(hits(col, Query::default()).await.len(), 3);
            fs::remove_file(src.join("gone.txt")).unwrap();
            fs::write(src.join("sub/log.txt"), "two\nupdated\n").unwrap();
            fs::write(src.join("added.txt"), "new\r\n").unwrap();
            fs::write(src.join("ignored.md"), "ignored").unwrap();
            col.refresh().await.unwrap();
            col.compact(CompactPolicy::default()).await.unwrap();
            let rows = hits(col, Query::parse("SORT BY @record.id").unwrap()).await;
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0], ("added.txt:1".into(), b"new\r".to_vec()));
            assert_eq!(rows[1].1, b"two");
            assert_eq!(rows[2].1, b"updated");
        }
    }
}
