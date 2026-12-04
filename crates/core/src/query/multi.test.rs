use super::*;
use crate::{BuildOptions, Settings};
use std::path::{Path as FsPath, PathBuf};

#[derive(Clone)]
struct EmptyLoader(PathBuf);

impl FileLoader for EmptyLoader {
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
        _: &[u8],
        _: &mut Self::Scratch,
        _: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        Ok(())
    }
}

impl IndexLoader for EmptyLoader {
    fn source_dir(&self) -> &FsPath {
        &self.0
    }
    fn decode_config(source_dir: PathBuf, _: &[u8]) -> Result<Self, Error> {
        Ok(Self(source_dir))
    }
}

#[tokio::test]
async fn query_many_empty_and_unknown_collections() {
    let mut index = FileIndex::<EmptyLoader>::new();
    let loader = EmptyLoader(PathBuf::from("."));
    let col = FileCollection::build(loader, Settings::new(), BuildOptions::default())
        .await
        .unwrap();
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
