use super::*;
use crate::diagnostics::{AccessRoute, SortRoute};

async fn page(
    files: &FileCollection<JsonLoader>,
    filter: &str,
    offset: u64,
    limit: u64,
) -> (Vec<u64>, FileQuerySummary) {
    let mut query = Query::parse(filter).unwrap();
    query.offset = offset;
    query.limit = Some(limit);
    let mut hits = Vec::new();
    let summary = files
        .query(query)
        .delivery(FileDelivery::Locator)
        .for_each(|r| {
            hits.push(r.hit.ordinal);
        })
        .await
        .unwrap();
    (hits, summary)
}

#[test]
fn metadata_selection_uses_catalog_and_preserves_duplicate_handles() {
    runtime().block_on(async {
        let folder = Folder::new();
        let lines = [
            r#"{"id":"a","@record":{"id":"json"}}"#,
            r#"{"id":"a"}"#,
            r#"{"id":"C"}"#,
        ];
        let mut files =
            FileCollection::build(fixture(&folder, &lines), Settings::default(), workers(1))
                .await
                .unwrap()
                .with_name("pages")
                .with_path_root(&folder.0);
        let hit = files.catalog.metadata("a")[0].clone();
        let created = hit.version.created.is_none();
        let len = hit.version.len;
        let end = hit.range.end;
        for (filter, want) in [
            ("@record.id = 'a'".into(), vec![0, 1]),
            ("@record.id !~i 'A'".into(), vec![2]),
            ("@record.collection ~i 'AGE'".into(), vec![0, 1, 2]),
            (
                "@record.ordinal >= 1 && @record.ordinal < 2".into(),
                vec![1],
            ),
            ("@record.byte_start = 0".into(), vec![0]),
            (format!("@record.byte_end <= {end}"), vec![0]),
            (format!("@record.byte_length = {end}"), vec![0]),
            ("@file.size >= 4KB".into(), vec![]),
            (format!("@file.size = {len}"), vec![0, 1, 2]),
            (
                "@file.name ~ 'ow' && @file.path = 'rows'".into(),
                vec![0, 1, 2],
            ),
            (
                "@file.name !~ '001' && @file.name > 'a'".into(),
                vec![0, 1, 2],
            ),
            (
                "@file.modified >= 0 && @file.modified >= '1970-01-01T00:00:00Z'".into(),
                vec![0, 1, 2],
            ),
            (
                "@file.created:null".into(),
                if created { vec![0, 1, 2] } else { vec![] },
            ),
            (
                "@file.created != null".into(),
                if created { vec![] } else { vec![0, 1, 2] },
            ),
            (
                "@record.byte_start < @record.byte_end".into(),
                vec![0, 1, 2],
            ),
            (
                "!(@record.ordinal = 0 || @record.id != 'a')".into(),
                vec![1],
            ),
            ("unknown = 2 && @record.collection = 'other'".into(), vec![]),
        ] {
            let (rows, summary) = page(&files, &filter, 0, 10).await;
            assert_eq!(rows, want, "{filter}");
            assert_eq!(summary.scan_files_opened, 0, "{filter}");
        }
        let query = Query::parse("@record.id = 'a' SORT BY @file.size DESC").unwrap();
        let exp = files.explain(&query).unwrap();
        assert_eq!(exp.terms[0].route, AccessRoute::Metadata);
        assert_eq!(exp.sort, SortRoute::Metadata);
        for (filter, want) in [
            ("id = @record.id", vec![0, 1, 2]),
            ("@record.id = id", vec![0, 1, 2]),
            (r#"["@record"].id = 'json'"#, vec![0]),
        ] {
            assert_eq!(page(&files, filter, 0, 10).await.0, want);
        }
        assert!(files.delete_handle(hit.handle));
        assert_eq!(page(&files, "@record.id = 'a'", 0, 10).await.0, [1]);
    });
}

#[test]
fn metadata_prefix_opens_only_intersecting_ties() {
    runtime().block_on(async {
        let folder = Folder::new();
        let mut loader = JsonLoader {
            path_order: true,
            ..Default::default()
        };
        for (i, id) in ["z", "b", "a", "longer"].iter().enumerate() {
            let path = folder.0.join(format!("{i}.json"));
            let row = format!(r#"{{"id":"{id}"}}"#);
            fs::write(&path, &row).unwrap();
            loader.locations.push((path, 0..row.len() as u64));
        }
        let files = FileCollection::build(loader, Settings::default(), workers(1))
            .await
            .unwrap();
        let filter = "SORT BY @file.size DESC, @record.byte_length DESC, id ASC";
        assert_eq!(
            files.explain(&Query::parse(filter).unwrap()).unwrap().sort,
            SortRoute::MetadataPrefix
        );
        let (rows, s) = page(&files, filter, 0, 1).await;
        assert_eq!(rows, [3]);
        assert_eq!(s.scan_files_opened, 0);
        let (rows, s) = page(&files, filter, 1, 2).await;
        assert_eq!(rows, [2, 1]);
        assert_eq!(s.scan_files_opened, 3);
        let (rows, s) = page(&files, "SORT BY @file.size DESC, @record.id ASC", 1, 2).await;
        assert_eq!(rows, [2, 1]);
        assert_eq!(s.scan_files_opened, 0);
    });
}
