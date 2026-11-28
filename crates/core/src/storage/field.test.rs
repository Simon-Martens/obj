use crate::{Collection, Error, Path, Settings, model::ScalarKey};
use serde_json::json;
#[test]
fn a_covered_storage_read_error_is_propagated() {
    use std::{borrow::Cow, convert::Infallible, io};

    use crate::{
        Comparison, ExecuteError, Query, Term,
        storage::{Cursor, KeyBounds, Slots, Store},
    };

    /// Simulates a reader error after an index has been built and advertised.
    struct ReadFailure;

    impl Store<ScalarKey> for ReadFailure {
        fn insert(&mut self, _: ScalarKey, _: u32) -> io::Result<()> {
            unreachable!("test store simulates an error from a sealed reader")
        }

        fn get(&self, _: &ScalarKey) -> io::Result<Option<Cow<'_, Slots>>> {
            Err(io::Error::other("failed point read"))
        }

        fn range(&self, _: KeyBounds<'_, ScalarKey>) -> io::Result<Cursor<'_, ScalarKey>> {
            Err(io::Error::other("failed range read"))
        }
    }

    let records = [json!(1)];
    let root = Path::default();
    let settings = Settings {
        fields: vec![root.clone()],
        auto_fts: false,
    };
    let mut collection = Collection::build(&records, settings).unwrap();
    let mut backend = super::FieldIndex::new(1);
    backend.push(super::FieldSegment {
        store: Box::new(ReadFailure),
        scalar_order: true,
        explicit_values_complete: true,
    });
    collection.indexes[0] = backend.seal(root.clone(), 1);
    let query = Query {
        terms: vec![Term::Compare {
            path: root,
            comparison: Comparison::Eq,
            literal: 1.into(),
        }],
        ..Query::default()
    };
    let result = collection.execute(&query, |_| -> Result<(), Infallible> {
        panic!("the reader failed before delivery")
    });
    assert_eq!(
        result,
        Err(ExecuteError::Query(Error::Storage(
            "failed point read".into()
        )))
    );
}
