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
        assert_eq!(ScalarKey::from_value(&value, &mut String::new()), Ok(key));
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
