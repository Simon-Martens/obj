use serde_json::{Value, json};

use super::{NumberError, NumberKey, Path, PathStep, ScalarKey};

#[test]
fn paths_select_literal_keys_and_explicit_array_elements() {
    let record = json!({"a.b": {"name:lower": [[3, 3], [], [null]]}, "a": {"b": 9}});
    let selected = |path: &Path| {
        let mut values = Vec::new();
        path.visit(&record, |v| {
            values.push(crate::Literal::from_record(v)?);
            Ok(())
        })
        .unwrap();
        values
    };
    let literal = |v: &Value| crate::Literal::from_record(v).unwrap();
    assert_eq!(selected(&Path::default()), vec![literal(&record)]);
    let mut path = Path(vec![
        PathStep::Key("a.b".into()),
        PathStep::Key("name:lower".into()),
    ]);
    assert_eq!(selected(&path), vec![literal(&json!([[3, 3], [], [null]]))]);
    path.0.extend([PathStep::Each, PathStep::Each]);
    assert_eq!(
        selected(&path),
        vec![
            literal(&json!(3)),
            literal(&json!(3)),
            literal(&Value::Null)
        ]
    );
    path.0.push(PathStep::Key("absent".into()));
    assert!(selected(&path).is_empty());
    assert!(selected(&Path(vec![PathStep::Each])).is_empty());
}

#[test]
fn scalar_keys_distinguish_empty_and_populated_values() {
    for (value, key) in [
        (json!(null), ScalarKey::Null),
        (json!(""), ScalarKey::String("".into())),
        (json!(" "), ScalarKey::String(" ".into())),
        (json!(false), ScalarKey::Bool(false)),
        (json!([]), ScalarKey::EmptyArray),
        (json!([null]), ScalarKey::NonEmptyArray),
        (json!({}), ScalarKey::EmptyObject),
        (json!({"a": null}), ScalarKey::NonEmptyObject),
    ] {
        assert_eq!(ScalarKey::from_value(&value), Ok(key));
    }
}

#[test]
fn decimal_spellings_share_an_exact_key() {
    for spellings in [
        ["0", "-0", "0e10", "-0.000"],
        ["1", "1.0", "1e0", "10e-1"],
        ["0.001", "1e-3", "0.00100", "100e-5"],
        [
            "9007199254740993",
            "9007199254740993.00",
            "9007199254740993e0",
            "9.007199254740993e15",
        ],
    ] {
        let expected = number_key(spellings[0]).unwrap();
        for spelling in spellings {
            let key = number_key(spelling).unwrap();
            assert_eq!(key, expected);
            assert_eq!(key.cmp(&expected), std::cmp::Ordering::Equal);
        }
    }
}

#[test]
fn exact_numeric_order_covers_fractions_and_large_integers() {
    let keys: Vec<_> = [
        "-1e999",
        "-20",
        "-1.201",
        "-1.2",
        "-1e-1000",
        "0",
        "1e-1000",
        "0.9",
        "1.2",
        "1.20001",
        "18",
        "9007199254740992",
        "9007199254740993",
        "1e999",
    ]
    .into_iter()
    .map(|token| number_key(token).unwrap())
    .collect();
    for (index, key) in keys.iter().enumerate() {
        assert!(keys[index + 1..].iter().all(|larger| key < larger));
    }
}

#[test]
fn decimal_reports_resource_limits_without_approximation() {
    assert_eq!(
        number_key(&"1".repeat(4097)),
        Err(NumberError::CoefficientTooLong)
    );
    assert_eq!(
        number_key("1e9223372036854775808"),
        Err(NumberError::ExponentOutOfRange)
    );
    assert_eq!(
        number_key("0.1e-9223372036854775808"),
        Err(NumberError::ExponentOutOfRange)
    );
    assert!(number_key(&"1".repeat(4096)).is_ok());
}

fn number_key(token: &str) -> Result<NumberKey, NumberError> {
    NumberKey::parse(token)
}

#[test]
fn literal_equality_requires_one_header_before_children() {
    use crate::{Error, Event, Literal, Record, Visitor};

    /// A shallow stream whose events can intentionally violate the reader contract.
    struct Events<'a>(&'a [Event<'a>]);

    impl Record for Events<'_> {
        fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
            for &event in self.0 {
                if emit(event)?.is_break() {
                    break;
                }
            }
            Ok(())
        }
    }

    for literal in [
        Literal::Null,
        false.into(),
        "".into(),
        0.into(),
        Literal::Array(vec![]),
        Literal::Object(Default::default()),
    ] {
        assert_eq!(literal.equals(&Events(&[])), Ok(false));
    }
    let one = Literal::from(1);
    let array = Literal::Array(vec![one.clone()]);
    let object = Literal::Object([("x".into(), one.clone())].into());
    for (literal, events) in [
        (&Literal::Null, vec![Event::Null, Event::Null]),
        (&array, vec![Event::Element(&one)]),
        (&object, vec![Event::Field("x", &one)]),
        (
            &array,
            vec![Event::Array, Event::Array, Event::Element(&one)],
        ),
        (
            &object,
            vec![
                Event::Object,
                Event::Field("x", &one),
                Event::Field("x", &one),
            ],
        ),
    ] {
        assert_eq!(literal.equals(&Events(&events)), Ok(false));
    }
}

#[test]
fn literal_equality_bounds_reader_depth_and_validates_identical_numbers() {
    use crate::{Error, Literal};

    let mut nested = Literal::Null;
    for _ in 0..super::record::DEPTH_MAX {
        nested = Literal::Array(vec![nested]);
    }
    assert_eq!(nested.equals(&nested), Ok(true));
    let too_deep = Literal::Array(vec![nested]);
    assert_eq!(too_deep.equals(&too_deep), Err(Error::DepthLimit));

    let invalid = Literal::Number("1e999999999999999999999".into());
    assert!(invalid.equals(&invalid).is_err());
}

#[test]
fn ordered_scalar_variants_define_the_field_index_range_boundaries() {
    use ScalarKey::*;

    let keys = [
        Null,
        Bool(false),
        Bool(true),
        Number(NumberKey::parse("-1").unwrap()),
        Number(NumberKey::parse("0").unwrap()),
        Number(NumberKey::parse("1").unwrap()),
        String("".into()),
        String("a".into()),
        EmptyArray,
        NonEmptyArray,
        EmptyObject,
        NonEmptyObject,
    ];
    assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
}

#[test]
fn value_serialize_get_compare_and_streaming_extract_preserve_datatypes() {
    use std::cmp::Ordering;

    use crate::{Path, Value, extract_field};
    use serde_json::json;

    let raw = json!({
        "title": "Faust",
        "year": 1808,
        "exact": 123456789012345678901234567890_u128,
        "flag": true,
        "empty": null,
        "tags": ["drama", "classic"],
        "meta": {"city": "Weimar"}
    });
    let val = Value::from_record(&raw).unwrap();
    assert_eq!(
        val.get(&"meta.city".parse::<Path>().unwrap()),
        Some(&Value::from("Weimar"))
    );
    assert_eq!(
        val.get(&"tags[1]".parse::<Path>().unwrap()),
        Some(&Value::from("classic"))
    );
    assert_eq!(
        val.get(&"tags[*]".parse::<Path>().unwrap()),
        Some(&Value::from("drama"))
    );
    assert_eq!(
        extract_field(&raw, &"meta.city".parse::<Path>().unwrap()).unwrap(),
        Some(Value::from("Weimar"))
    );
    assert_eq!(
        extract_field(&raw, &"tags[1]".parse::<Path>().unwrap()).unwrap(),
        Some(Value::from("classic"))
    );

    // Exact decimal serialization round-trip.
    let encoded = serde_json::to_string(&val.as_serializable()).unwrap();
    let decoded: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded["title"], "Faust");
    assert_eq!(decoded["year"], 1808);
    assert_eq!(decoded["flag"], true);
    assert!(decoded["empty"].is_null());

    // Exact numeric ordering and missing/null-last semantics.
    let small = Value::Number("9".into());
    let big = Value::Number("10".into());
    let null = Value::Null;
    assert_eq!(
        Value::compare_scalar(Some(&small), Some(&big), false),
        Ordering::Less
    );
    assert_eq!(
        Value::compare_scalar(Some(&small), Some(&big), true),
        Ordering::Greater
    );
    assert_eq!(
        Value::compare_scalar(Some(&null), Some(&big), false),
        Ordering::Greater
    );
    assert_eq!(
        Value::compare_scalar(Some(&null), Some(&big), true),
        Ordering::Greater
    );
}

#[test]
fn bracket_key_display_round_trips_every_control_and_unicode() {
    let controls: String = ('\0'..='\u{1f}').collect();
    for key in ["", "\"\\", "a.b", "two words", "a/🙂", &controls] {
        let path = Path(vec![PathStep::Key(key.into())]);
        let displayed = path.to_string();
        assert_eq!(
            displayed,
            format!("[{}]", serde_json::to_string(key).unwrap())
        );
        assert_eq!(displayed.parse::<Path>().unwrap(), path);
    }
}

#[test]
fn serializable_numbers_use_native_serde_numbers_or_string_fallback() {
    for number in [
        "-7".to_owned(),
        u64::MAX.to_string(),
        i128::MIN.to_string(),
        u128::MAX.to_string(),
        "123.25".to_owned(),
    ] {
        let value = crate::Literal::Number(number.as_str().into());
        assert_eq!(
            serde_json::to_string(&value.as_serializable()).unwrap(),
            number
        );
    }
    let huge = crate::Value::Number("1e500".into());
    assert_eq!(
        serde_json::to_value(huge.as_serializable()).unwrap(),
        "1e500"
    );
}

#[test]
fn path_and_settings_ergonomic_builders() {
    let literal = Path(vec![PathStep::Key("@context".into())]);
    assert_eq!(Path::root(), Path(vec![]));
    assert_eq!(Path::field("@context"), literal);
    let nested = Path(vec![PathStep::Key("a".into()), PathStep::Key("b".into())]);
    assert_eq!(Path::from_keys(["a", "b"]), nested);
    let array = Path(vec![
        PathStep::Key("a".into()),
        PathStep::Each,
        PathStep::Key("b".into()),
        PathStep::Index(0),
    ]);
    assert_eq!(Path::parse("a[*].b[0]").unwrap(), array);
    assert_eq!(Path::root().key("a").each().key("b").index(0), array);
    let settings = crate::Settings::new()
        .field(literal.clone())
        .parse_field("a.b")
        .unwrap()
        .parse_fields(["a.b", "a[*].b[0]"])
        .unwrap()
        .auto_fts(false);
    assert_eq!(
        settings.fields,
        [literal.clone(), nested.clone(), array.clone()]
    );
    assert!(!settings.auto_fts);
    let from_iter =
        crate::Settings::with_fields([literal.clone(), nested.clone(), literal.clone()]);
    assert_eq!(from_iter.fields, [literal, nested]);
    assert!(from_iter.auto_fts);
}

#[test]
fn named_fts_settings_validate_bounds_and_preserve_order() {
    use crate::{Collection, Error, Settings};
    let defaults: Settings = serde_json::from_str("{}").unwrap();
    assert_eq!(defaults, Settings::default());
    let mut settings = defaults;
    for name in ["a", "title_norm", "meta-2", "_internal", "a"] {
        settings = settings.fts_index(name);
    }
    assert_eq!(
        settings.fts_indexes,
        ["a", "title_norm", "meta-2", "_internal"]
    );
    let rows = [true];
    for version in [String::new(), "v1".into(), "λ📚".repeat(256)] {
        let versioned = settings.clone().loader_version(&version);
        assert_eq!(versioned.loader_version, version);
        assert!(Collection::build(&rows, versioned).is_ok());
    }
    for name in [
        "",
        &"x".repeat(65),
        "1abc",
        "-abc",
        "a.b",
        "a:b",
        "a/b",
        "a b",
        "ö",
    ] {
        let result = Collection::build(&rows, Settings::new().fts_index(name));
        assert_eq!(result.err(), Some(Error::InvalidFtsIndex(name.into())));
    }
    assert!(Collection::build(&rows, Settings::new().fts_index("x".repeat(64))).is_ok());
    let mut duplicate = settings;
    duplicate.fts_indexes.push("a".into());
    assert_eq!(
        Collection::build(&rows, duplicate).err(),
        Some(Error::DuplicateFtsIndex("a".into()))
    );
    let full = (0..32).fold(Settings::new(), |s, i| s.fts_index(format!("idx{i}")));
    assert!(Collection::build(&rows, full.clone()).is_ok());
    assert!(matches!(
        Collection::build(&rows, full.fts_index("more")),
        Err(Error::InvalidFtsIndex(_))
    ));
}
