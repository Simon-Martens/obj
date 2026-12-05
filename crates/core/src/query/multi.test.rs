use super::*;
use crate::{BuildOptions, Settings};
use std::path::{Path as FsPath, PathBuf};

#[derive(Clone)]
struct MemoryJsonLoader(PathBuf);

impl FileLoader for MemoryJsonLoader {
    type Scratch = ();
    async fn discover(&self, _: crate::ingestion::Discovery) -> Result<(), Error> {
        Ok(())
    }
    async fn records(
        &self,
        _: crate::ingestion::FileInput<'_>,
        _: &mut Self::Scratch,
        _: impl FnMut(std::ops::Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        Ok(())
    }
    fn decode(
        &self,
        _: FileHit<'_>,
        bytes: &[u8],
        _: &mut Self::Scratch,
        emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let value: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|err| Error::Reader(err.to_string()))?;
        emit(&value)
    }
}

impl IndexLoader for MemoryJsonLoader {
    fn source_dir(&self) -> &FsPath {
        &self.0
    }
    fn decode_config(source_dir: PathBuf, _: &[u8]) -> Result<Self, Error> {
        Ok(Self(source_dir))
    }
}

async fn make_collection(
    settings: Settings,
    rows: &[(&str, &str)],
) -> FileCollection<MemoryJsonLoader> {
    let mut col = FileCollection::build(
        MemoryJsonLoader(PathBuf::from(".")),
        settings,
        BuildOptions::default(),
    )
    .await
    .unwrap();
    for &(id, json) in rows {
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        col.add_record(id, json.as_bytes().to_vec(), &[], &value)
            .unwrap();
    }
    col
}

#[tokio::test]
async fn query_many_empty_and_unknown_collections() {
    let mut index = FileIndex::<MemoryJsonLoader>::new();
    let col = make_collection(Settings::new(), &[]).await;
    index.insert_collection("empty", col);

    let summary = index
        .query_many(&[], Query::default())
        .for_each(|_| panic!("no hits expected"))
        .await
        .unwrap();
    assert_eq!(summary.total, 0);
    assert!(summary.complete);

    let err = index
        .query_many(&["missing"], Query::default())
        .count()
        .await
        .unwrap_err();
    assert!(matches!(err, Error::InvalidPredicate(_)));
}

#[tokio::test]
async fn query_many_unsorted_sorted_count_and_secondary_container_tie_handling() {
    let settings = Settings::new().parse_fields(["rank", "extra"]).unwrap();
    let a = make_collection(
        settings.clone(),
        &[
            ("a1", r#"{"rank": 1, "extra": {"nested": true}}"#),
            ("a2", r#"{"rank": 3, "extra": "gamma"}"#),
        ],
    )
    .await;
    let b = make_collection(
        settings,
        &[
            ("b1", r#"{"rank": 2, "extra": "beta"}"#),
            ("b2", r#"{"rank": 4}"#),
        ],
    )
    .await;
    let mut index = FileIndex::new();
    index.insert_collection("a", a);
    index.insert_collection("b", b);

    // 1. count() across multiple collections.
    assert_eq!(
        index
            .query_many(&["a", "b"], Query::default())
            .count()
            .await
            .unwrap(),
        4
    );

    // 2. Unsorted pagination spanning collection boundary.
    let mut page = Vec::new();
    let summary = index
        .query_many(&["a", "b"], Query::default())
        .offset(1)
        .limit(2)
        .for_each(|r| page.push((r.collection.to_owned(), r.result.hit.id.to_owned())))
        .await
        .unwrap();
    assert_eq!(summary.total, 4);
    assert_eq!(summary.emitted, 2);
    assert_eq!(
        page,
        vec![("a".into(), "a2".into()), ("b".into(), "b1".into())]
    );

    // 3. Sorted merge with indexed secondary container key: NO tie on primary key -> must succeed.
    let mut sorted = Vec::new();
    let summary = index
        .parse_query_many(&["a", "b"], "SORT BY rank ASC, extra ASC")
        .unwrap()
        .for_each(|r| sorted.push((r.collection.to_owned(), r.result.hit.id.to_owned())))
        .await
        .unwrap();
    assert_eq!(summary.total, 4);
    assert_eq!(summary.candidates_scanned, 0);
    assert_eq!(
        sorted,
        vec![
            ("a".into(), "a1".into()),
            ("b".into(), "b1".into()),
            ("a".into(), "a2".into()),
            ("b".into(), "b2".into()),
        ]
    );

    // 4. Introduce a cross-collection primary-key tie on rank=1 where a1 has an object in `extra`.
    // Secondary container key MUST now be rejected with ContainerSortKey.
    let tie_b = make_collection(
        Settings::new().parse_fields(["rank", "extra"]).unwrap(),
        &[("b_tie", r#"{"rank": 1, "extra": "alpha"}"#)],
    )
    .await;
    index.insert_collection("b_tie", tie_b);
    let err = index
        .parse_query_many(&["a", "b_tie"], "SORT BY rank ASC, extra ASC")
        .unwrap()
        .for_each(|_| {})
        .await
        .unwrap_err();
    assert!(matches!(err, Error::ContainerSortKey { .. }), "{err:?}");
}
