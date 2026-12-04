use super::*;

#[test]
fn metadata_time_literals_validate_dates_offsets_and_subseconds() {
    for (s, ns) in [
        ("1970-01-01T00:00:00Z", 0),
        ("1970-01-01T01:30:00+01:30", 0),
        ("1969-12-31T23:59:59.999999999Z", -1),
        ("2000-02-29T00:00:00Z", 951782400000000000),
        ("2025-12-31T23:00:00-01:00", 1767225600000000000),
    ] {
        assert_eq!(crate::DatetimeKey::parse(s).unwrap().0, ns);
    }
    for s in [
        "1900-02-29T00:00:00Z",
        "2024-02-30T00:00:00Z",
        "2000-01-01T24:00:00Z",
        "1970-01-01T00:00:00.Z",
        "1970-01-01T00:00:00+00:60",
        "1970-01-01T00:00:00",
    ] {
        assert!(crate::DatetimeKey::parse(s).is_none(), "{s}");
    }
}

#[test]
fn reserved_targets_are_disjoint_from_data_and_require_files() {
    let resident = crate::Collection::build(&[1], crate::Settings::default()).unwrap();
    for q in [
        "#item",
        "@record.tags = []",
        "x = @file.name",
        "@record.id = '1'",
        "SORT BY @file.size",
        "@file.created:null = false",
    ] {
        assert_eq!(
            resident.explain(&Query::parse(q).unwrap()).unwrap_err(),
            Error::InvalidPredicate("metadata fields require a file-backed collection")
        );
    }
    for q in [
        "@file.size.x = 2",
        "@file.name[0] = 2",
        "@collection.name = 1",
        "SORT BY @record.unknown",
    ] {
        assert!(matches!(Query::parse(q), Err(Error::FilterSyntax { .. })));
    }
    for q in [r#"["@file"].size = 1"#, "@root['@record'].id = 2"] {
        assert!(resident.explain(&Query::parse(q).unwrap()).is_ok());
    }
}

#[cfg(feature = "file-ingestion")]
#[test]
fn unavailable_creation_time_and_pre_epoch_modification_use_catalog_semantics() {
    use crate::ingestion::{FileHit, FileVersion, RecordHandle};
    use std::time::{Duration, SystemTime};
    let metadata = metadata::Metadata {
        name: None,
        root: None,
    };
    let hit = FileHit {
        tags: Default::default(),
        is_raw_fallback: false,
        ordinal: 0,
        handle: RecordHandle {
            segment: 0,
            slot: 0,
        },
        id: "id",
        path: std::path::Path::new("example").into(),
        range: 0..1,
        version: FileVersion {
            len: 1,
            created: None,
            modified: SystemTime::UNIX_EPOCH - Duration::from_nanos(1),
        },
    };
    for (q, expected) in [
        ("@file.created = null", true),
        ("@file.created:null != false", true),
        ("@file.name:lower = 'EXAMPLE'", true),
        ("@file.name:length = 7", true),
        ("@file.size:exists = true", true),
        ("@file.size:length = 1", false),
        ("@file.created:null = false", false),
        ("@file.created < 0", false),
        ("@file.modified < 0", true),
        ("@file.modified = '1969-12-31T23:59:59.999999999Z'", true),
    ] {
        let term = parse_filter(q).unwrap();
        let term::BoundTerm::Predicate(p) = term::BoundTerm::bind(&term).unwrap() else {
            unreachable!()
        };
        assert_eq!(
            metadata
                .matches(&p, &hit, &Literal::Null, &mut String::new())
                .unwrap(),
            expected
        );
    }
    assert_eq!(
        metadata.key(MetadataField::FileCreated, &hit).unwrap(),
        None
    );
}

#[cfg(feature = "file-ingestion")]
#[test]
fn integer_metadata_fast_path_matches_exact_decimal_semantics() {
    use crate::ingestion::{FileHit, FileVersion, RecordHandle};
    use crate::model::{NumberKey, ScalarKey};
    use std::time::SystemTime;

    for v in [
        0i128,
        1,
        -1,
        10,
        409_600,
        i128::from(u64::MAX),
        i128::MIN,
        i128::MAX,
    ] {
        assert_eq!(
            NumberKey::from_i128(v),
            NumberKey::parse(&v.to_string()).unwrap(),
            "value {v}"
        );
    }

    let metadata = metadata::Metadata {
        name: None,
        root: None,
    };
    let hit = FileHit {
        tags: Default::default(),
        is_raw_fallback: false,
        ordinal: 7,
        handle: RecordHandle {
            segment: 0,
            slot: 0,
        },
        id: "id",
        path: std::path::Path::new("example").into(),
        range: 10..4106,
        version: FileVersion {
            len: 4096,
            created: None,
            modified: SystemTime::UNIX_EPOCH,
        },
    };
    for (q, expected) in [
        ("@file.size = 4096", true),
        ("@file.size = 4.096e3", true),
        ("@file.size > 4095.5", true),
        ("@file.size < 4096.1", true),
        ("@file.size != null", true),
        ("@file.size = null", false),
        ("@file.size = '4096'", false),
        ("@record.byte_length = 4096", true),
        ("@record.ordinal = 7", true),
    ] {
        let term = parse_filter(q).unwrap();
        let term::BoundTerm::Predicate(p) = term::BoundTerm::bind(&term).unwrap() else {
            unreachable!()
        };
        assert_eq!(
            metadata
                .matches(&p, &hit, &Literal::Null, &mut String::new())
                .unwrap(),
            expected,
            "{q}"
        );
    }
    assert_eq!(
        metadata.key(MetadataField::FileSize, &hit).unwrap(),
        Some(ScalarKey::Number(NumberKey::parse("4096").unwrap()))
    );
    assert_eq!(
        metadata.key(MetadataField::FileModified, &hit).unwrap(),
        Some(ScalarKey::Number(NumberKey::parse("0").unwrap()))
    );
}
