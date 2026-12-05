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

#[test]
fn decimal_normalization_and_max_value_bytes_zero() {
    assert!(
        validate(
            json!({"type": "number", "enum": [1, 2.5]}),
            json!(1.00),
            SchemaOptions::default(),
        )
        .valid
    );
    let dup = validate(
        json!({"type": "array", "array": {"unique_items": true}}),
        json!([1, 1.0]),
        SchemaOptions::default(),
    );
    assert!(!dup.valid);
    assert_eq!(
        dup.violations[0].kind,
        ViolationKind::DuplicateArrayItem { index: 1 }
    );
    let no_preview = validate(
        json!({"type": "email"}),
        json!("bad-email"),
        SchemaOptions {
            max_value_bytes: 0,
            ..Default::default()
        },
    );
    assert!(!no_preview.valid);
    assert_eq!(no_preview.violations[0].actual_value, None);
}

#[test]
fn check_values_false_keeps_structural_and_type_checks() {
    let opts = SchemaOptions {
        check_values: false,
        ..Default::default()
    };
    let schema = json!({
        "type": "object",
        "additional_fields": false,
        "fields": {
            "email": { "type": "email", "required": true },
            "n": { "type": "integer", "number": { "min": "100" } },
            "tags": { "type": "array", "array": { "min_items": 3 } }
        }
    });
    assert!(
        validate(
            schema.clone(),
            json!({"email": "not-an-email", "n": 1, "tags": []}),
            opts.clone(),
        )
        .valid
    );
    let bad = validate(schema, json!({"n": 1.5, "extra": 1}), opts);
    assert!(!bad.valid);
    let kinds: Vec<_> = bad.violations.iter().map(|v| &v.kind).collect();
    assert!(
        kinds
            .iter()
            .any(|k| matches!(k, ViolationKind::WrongType { .. }))
    );
    assert!(
        kinds
            .iter()
            .any(|k| matches!(k, ViolationKind::UnexpectedField))
    );
    assert!(
        kinds
            .iter()
            .any(|k| matches!(k, ViolationKind::MissingRequired))
    );
}

#[test]
fn items_unique_and_contains_fail_independently_inside_content() {
    let schema = json!({"type":"string","content":{"media_type":"application/json","schema":{
        "type":"object","fields":{"v":{"type":"array","array":{"max_contains":1,"unique_items":true},
        "items":{"type":"integer"},"contains":{"type":"string"}}}
    }}});
    let result = validate(
        schema,
        json!(r#"{"v":["a",["a"],"a"]}"#),
        Default::default(),
    );
    assert_eq!(result.violations.len(), 5);
    assert_eq!(
        result.violations.last().unwrap().kind,
        ViolationKind::ArrayContainsOutOfRange {
            matched_items: 2,
            min: 1,
            max: Some(1)
        }
    );
    assert_eq!(result.violations.last().unwrap().path, Path::field("v"));
}

#[test]
fn raw_content_size_ceiling_and_numeric_previews() {
    let too_large = "x".repeat(SCHEMA_CONTENT_BYTES_MAX + 1);
    let result = validate(
        json!({"content":{"media_type":"text/plain"}}),
        json!(too_large),
        SchemaOptions {
            max_value_bytes: 4,
            ..Default::default()
        },
    );
    assert_eq!(result.violations[0].actual_value.as_deref(), Some("x..."));
    assert_eq!(
        result.violations[0].kind,
        ViolationKind::InvalidContentMediaType {
            media_type: ContentMediaType::TextPlain,
            reason: "decoded content exceeds maximum size".into()
        }
    );
    let result = validate(
        json!({"content":{"media_type":"application/json","schema":{"type":"number","number":{"multiple_of":"1"}}}}),
        json!("0.3100"),
        Default::default(),
    );
    assert_eq!(result.violations[0].actual_value.as_deref(), Some("0.31"));
}

#[test]
fn temporal_union_checks_only_applicable_values_and_accepts_inclusive_max() {
    let schema = json!({"type":{"one_of":["date","integer"]},"temporal":{"exclusive_min":"2024-02-29","max":"2024-03-01"}});
    for (input, valid) in [
        (json!(7), true),
        (json!("2024-03-01"), true),
        (json!("2024-02-29"), false),
        (json!("2024-03-02"), false),
        (json!("invalid"), false),
    ] {
        let result = validate(schema.clone(), input.clone(), Default::default());
        assert_eq!(result.valid, valid);
        if input == json!("2024-02-29") {
            assert_eq!(
                result.violations[0].kind,
                ViolationKind::TemporalOutOfRange {
                    constraint: "ExclusiveMin 2024-02-29".into()
                }
            );
        }
    }
    for (ty, limit, observed) in [
        ("time", "12:00:00.000000001", "12:00:00.000000001"),
        (
            "datetime",
            "2024-01-01T00:00:00Z",
            "2023-12-31T17:00:00-07:00",
        ),
    ] {
        for (bound, valid) in [
            ("min", true),
            ("max", true),
            ("exclusive_min", false),
            ("exclusive_max", false),
        ] {
            let result = validate(
                json!({"type":ty,"temporal":{(bound):limit}}),
                json!(observed),
                Default::default(),
            );
            assert_eq!(result.valid, valid);
        }
    }
}
