use super::*;
use serde_json::{Value as Json, json};

fn validate(schema: Json, value: Json, options: SchemaOptions) -> ValidationResult {
    let schema = serde_json::from_value::<Schema>(schema)
        .unwrap()
        .compile()
        .unwrap();
    let mut fs = FsStatCache::default();
    let mut out = Collector::new(&options, false).unwrap();
    Validator {
        schema: &schema,
        options: &options,
        fs: &mut fs,
        relations: None,
    }
    .visit(&value, 0, &mut Path::root(), &mut out)
    .unwrap();
    out.result
}

#[test]
fn nested_record_errors_have_concrete_paths() {
    let schema = json!({"type":"array","items":{"type":"object","additional_fields":false,
        "fields":{"email":{"type":"email","required":true}}}});
    let result = validate(
        schema,
        json!([{},{"email":"broken"},{"extra":true}]),
        SchemaOptions::default(),
    );
    assert_eq!(result.violations.len(), 4);
    assert_eq!(
        result.violations[0].path,
        Path::root().index(0).key("email")
    );
    assert_eq!(result.violations[2].kind, ViolationKind::UnexpectedField);
    assert_eq!(result.violations[3].kind, ViolationKind::MissingRequired);
}

#[test]
fn duplicate_container_items_and_truncation() {
    let result = validate(
        json!({"type":"array","array":{"unique_items":true}}),
        json!([{"x":1},{"x":1},"a","a"]),
        SchemaOptions {
            max_violations_per_record: 1,
            ..Default::default()
        },
    );
    assert!(!result.valid && result.truncated);
    assert_eq!(
        result.violations[0].kind,
        ViolationKind::DuplicateArrayItem { index: 1 }
    );
    let result = validate(
        json!({"type":"url"}),
        json!("ééééé"),
        SchemaOptions {
            max_value_bytes: 6,
            ..Default::default()
        },
    );
    assert_eq!(result.violations[0].actual_value.as_deref(), Some("é..."));
}

#[test]
fn strict_syntax_numeric_bounds_and_unicode_lengths() {
    let default = SchemaOptions::default();
    for (schema, value, valid) in [
        (json!({"type":"date"}), json!("2024-02-29"), true),
        (json!({"type":"date"}), json!("not a date"), false),
        (json!({"type":"integer"}), json!(1.25), false),
        (
            json!({"type":"number","number":{"exclusive_max":"1"}}),
            json!(1),
            false,
        ),
        (
            json!({"type":"string","string":{"max_chars":1}}),
            json!("é"),
            true,
        ),
        (json!({"type":"string","enum":["yes"]}), json!("no"), false),
    ] {
        assert_eq!(validate(schema, value, default.clone()).valid, valid);
    }
    let result = validate(
        json!({"type":"date"}),
        json!("2024-02-29"),
        SchemaOptions {
            strict_scalar_tags: true,
            ..default
        },
    );
    assert!(matches!(
        result.violations[0].kind,
        ViolationKind::WrongType { .. }
    ));
}
