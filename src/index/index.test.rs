use serde_json::{Number, json};

use crate::{
    Collection, Error, NumberError, Path, PathStep, Settings, model::ScalarKey, storage::Backend,
};

fn tags() -> Path {
    Path(vec![PathStep::Key("tag".into()), PathStep::Each])
}

#[test]
fn segments_share_slots_and_cover_records_even_with_missing_fields() {
    let records = [
        json!({"tag":["ger","ger"]}),
        json!({}),
        json!({"tag":["ger"]}),
    ];
    let settings = Settings {
        auto_fts: false,
        fields: vec![tags(), Path::default()],
    };
    for backend in [Backend::Memory, Backend::Sorted] {
        let empty = Collection::build_segmented(&[], settings.clone(), 2, backend).unwrap();
        assert!(empty.segments.is_empty());
        assert!(empty.indexes().all(|index| index.covered_segments == 0));

        let collection =
            Collection::build_segmented(&records, settings.clone(), 2, backend).unwrap();
        assert_eq!(collection.segments[0].ordinals(), 0..2);
        assert_eq!(collection.segments[1].ordinals(), 2..3);
        assert_eq!(collection.segments[1].count(), 1);
        assert!(
            collection
                .indexes()
                .all(|index| index.covered_segments == 2)
        );
        assert!(collection.indexes().all(|index| index.covered_slots == 3));
        assert!(collection.indexes().all(|index| !index.scalar_order));

        let key = ScalarKey::String("ger".to_owned());
        let super::Dictionaries::Field(postings) = &collection.indexes[0].data else {
            panic!("expected a field dictionary");
        };
        for segment in postings {
            assert!(segment.get(&key).unwrap().unwrap().iter().eq([0]));
        }
    }
}

#[test]
fn build_rejects_duplicate_fields_and_out_of_range_numeric_keys() {
    let settings = Settings {
        auto_fts: false,
        fields: vec![tags(), tags()],
    };
    assert!(
        matches!(Collection::build(&[], settings), Err(Error::DuplicateField(path)) if path == tags())
    );

    let number = "1e9223372036854775808".parse::<Number>().unwrap();
    let records = [json!({"tag": [number]})];
    let settings = Settings {
        auto_fts: false,
        fields: vec![tags()],
    };
    assert!(matches!(
        Collection::build(&records, settings),
        Err(Error::Number(NumberError::ExponentOutOfRange))
    ));
}
