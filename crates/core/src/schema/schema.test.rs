use super::*;

#[test]
fn documented_schema_compiles_and_round_trips() {
    let schema: Schema = serde_json::from_str(
        r#"{
  "type": "object",
  "additional_fields": false,
  "fields": {
    "id": { "type": "id", "required": true, "unique": true },
    "title": {
      "type": "string",
      "required": true,
      "string": { "non_empty": true, "max_chars": 200 }
    },
    "year": {
      "type": "integer",
      "required": true,
      "number": { "min": "1400", "max": "2100" }
    },
    "status": {
      "type": "string",
      "required": true,
      "enum": ["draft", "published", "archived"]
    },
    "homepage": { "type": "url", "nullable": true },
    "contact": { "type": "email" },
    "source_file": { "type": "file", "path_check": "exists" },
    "asset_dir": { "type": "directory" },
    "author": { "type": { "relation": { "target": "people" } }, "required": true },
    "tags": {
      "type": "array",
      "array": { "min_items": 1, "unique_items": true },
      "items": { "type": "string", "string": { "non_empty": true } }
    },
    "contributors": {
      "type": "array",
      "items": {
        "type": "object",
        "fields": {
          "name": { "type": "string", "required": true },
          "email": { "type": "email" }
        }
      }
    }
  }
}"#,
    )
    .unwrap();
    let compiled = schema.compile().unwrap();
    assert!(compiled.nodes.len() > 10);
    assert_eq!(
        schema,
        serde_json::from_slice(&serde_json::to_vec(&schema).unwrap()).unwrap()
    );
}

#[test]
fn invalid_schemas_fail_before_execution() {
    for s in [
        r#"{"type":"string","number":{"min":"5"}}"#,
        r#"{"type":"number","number":{"min":"1.0","exclusive_max":"1"}}"#,
        r#"{"type":"string","string":{"pattern":"("}}"#,
        r#"{"type":{"one_of":["string","string"]}}"#,
        r#"{"type":"object","additional_fields":true,"items":{}}"#,
        r#"{"type":"array","items":{"type":"number","unique":true}}"#,
        r#"{"type":{"relation":{"target":""}}}"#,
    ] {
        let schema: Schema = serde_json::from_str(s).unwrap();
        assert!(
            matches!(schema.compile(), Err(crate::Error::InvalidSchema(_))),
            "{s}"
        );
    }
    assert!(serde_json::from_str::<Schema>(r#"{"unknown":true}"#).is_err());
    let schema: Schema = serde_json::from_str(r#"{"type":"relation"}"#).unwrap();
    assert_eq!(schema.root.kind, SchemaType::Relation { target: None });
}

#[test]
fn nested_required_field_needs_parent_shape() {
    use crate::{Collection, IndexedFieldValue, Path, Settings};
    use serde_json::json;

    let rows = [json!({}), json!({"contact": {}})];
    let email = Path::from_keys(["contact", "email"]);
    let parent = Path::field("contact");
    let col = Collection::build(&rows, Settings::new().field(email.clone())).unwrap();
    for ordinal in 0..2 {
        assert_eq!(
            col.indexed_field_value(ordinal, &email).unwrap(),
            Some(IndexedFieldValue::Missing)
        );
        assert_eq!(col.indexed_field_value(ordinal, &parent).unwrap(), None);
    }
}

#[test]
fn nested_required_parent_shape_gates_index_and_scan() {
    use crate::{Collection, Error, Path, Query, Settings};
    use serde_json::json;
    let schema:Schema=serde_json::from_value(json!({"type":"object","fields":{
        "contact":{"type":"object","nullable":true,"fields":{"email":{"type":"string","required":true}}}
    }})).unwrap();
    let schema = schema.compile().unwrap();
    let rows = [
        json!({}),
        json!({"contact":{}}),
        json!({"contact":null}),
        json!({"contact":{"email":"a"}}),
    ];
    let email = Path::from_keys(["contact", "email"]);
    let options = SchemaOptions {
        allow_scan: false,
        ..Default::default()
    };
    let collection = Collection::build(
        &rows,
        Settings::new()
            .field(email.clone())
            .field(Path::field("contact")),
    )
    .unwrap();
    let result = collection.validate(&schema, &options, None).unwrap();
    assert_eq!(
        (result.checked, result.invalid, result.candidates_scanned),
        (4, 1, 0)
    );
    let query = Query::default();
    let hits = collection
        .query(&query)
        .schema(
            &schema,
            SchemaOptions {
                mode: SchemaMode::InvalidOnly,
                ..options.clone()
            },
        )
        .collect()
        .unwrap();
    assert_eq!(hits.hits[0].ordinal, 1);
    assert_eq!(
        hits.hits[0].validation.as_ref().unwrap().violations[0].path,
        email
    );
    let uncovered = Collection::build(&rows, Settings::new().field(email.clone())).unwrap();
    assert!(
        matches!(uncovered.validate(&schema,&options,None),Err(Error::SchemaRequiresScan{path,..}) if path==email)
    );
    let scanned = uncovered
        .validate(&schema, &SchemaOptions::default(), None)
        .unwrap();
    assert_eq!((scanned.invalid, scanned.candidates_scanned), (1, 4));
}

fn generated_rows(next: &mut impl FnMut() -> u32) -> Vec<crate::Value> {
    use crate::Value;
    let values = [
        Value::Null,
        Value::from(true),
        Value::from(1),
        Value::Number("1.25".into()),
        Value::from("a"),
        Value::from("a@b.de"),
        Value::Email("a@b.de".into()),
        Value::Url("https://a.com".into()),
        Value::from("2023-02-29"),
        Value::from("127.0.0.1"),
        Value::Array(vec![]),
        Value::Array(vec![Value::Array(vec![])]),
        Value::Object(Default::default()),
        Value::from("2024-02-29"),
    ];
    let mut rows = Vec::new();
    for _ in 0..150 {
        let mut fields = std::collections::BTreeMap::new();
        if !next().is_multiple_of(6) {
            fields.insert("v".into(), values[next() as usize % values.len()].clone());
        }
        rows.push(Value::Object(fields));
    }
    rows
}

/// A deterministic generator keeps the indexed and unindexed datasets identical across runs.
#[test]
fn randomized_multisegment_schema_parity() {
    use crate::{Collection, Path, Query, Settings, Value};
    use serde_json::json;
    let mut state = 0x9d1c55aau32;
    let mut next = || {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        state >> 16
    };
    let rows = generated_rows(&mut next);
    let indexed =
        Collection::build_segmented(&rows, Settings::new().field(Path::field("v")), 64).unwrap();
    let scanned = Collection::build_segmented(&rows, Settings::new(), 64).unwrap();
    let kinds = [
        json!({"type":"integer"}),
        json!({"type":"number","number":{"min":"1.1"}}),
        json!({"type":"email"}),
        json!({"type":"url"}),
        json!({"type":"date"}),
        json!({"type":"time"}),
        json!({"type":"datetime"}),
        json!({"type":"ip"}),
        json!({"type":"id"}),
        json!({"type":"file"}),
        json!({"type":"directory"}),
        json!({"type":"bool"}),
        json!({"type":"null"}),
        json!({"type":"any"}),
        json!({"type":{"one_of":["string","integer"]}}),
        json!({"type":"string","enum":["a"]}),
        json!({"type":"string","string":{"pattern":"^a","max_chars":4}}),
        json!({"type":"object","additional_fields":false}),
        json!({"type":"array","array":{"min_items":1},"items":{"type":"string"}}),
    ];
    for round in 0..80 {
        let mut child = kinds[(round + next() as usize) % kinds.len()].clone();
        child["required"] = (next() % 2 == 0).into();
        child["nullable"] = (next() % 2 == 0).into();
        child["unique"] = (next() % 4 == 0).into();
        let schema =
            serde_json::from_value::<Schema>(json!({"type":"object","fields":{"v":child}}))
                .unwrap()
                .compile()
                .unwrap();
        let opts = SchemaOptions {
            strict_scalar_tags: next() % 2 == 0,
            check_values: next() % 3 != 0,
            mode: SchemaMode::InvalidOnly,
            ..Default::default()
        };
        let query = Query::default();
        let ordinals = |col: &Collection<'_, Value>| {
            let page = col
                .query(&query)
                .schema(&schema, opts.clone())
                .collect()
                .unwrap();
            page.hits.iter().map(|h| h.ordinal).collect::<Vec<_>>()
        };
        assert_eq!(
            ordinals(&indexed),
            ordinals(&scanned),
            "round {round}: {child}"
        );
        let a = indexed.validate(&schema, &opts, None).unwrap();
        let b = scanned.validate(&schema, &opts, None).unwrap();
        assert_eq!((a.valid, a.invalid), (b.valid, b.invalid));
        assert_eq!(
            a.by_rule
                .iter()
                .map(|r| r.violating_records)
                .collect::<Vec<_>>(),
            b.by_rule
                .iter()
                .map(|r| r.violating_records)
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn required_never_uses_an_ambiguous_parent_index() {
    use crate::{Collection, Path, Settings};
    use serde_json::json;
    let schema = serde_json::from_value::<Schema>(json!({"type":"object","fields":{
        "contact":{"type":"object","fields":{"email":{"type":"string","required":true}}}
    }}))
    .unwrap()
    .compile()
    .unwrap();
    let rows = [json!({"contact":[{}]})];
    let col = Collection::build(
        &rows,
        Settings::new()
            .field(Path::field("contact"))
            .field(Path::from_keys(["contact", "email"])),
    )
    .unwrap();
    let result = col.validate(&schema, &Default::default(), None).unwrap();
    let rule = result
        .by_rule
        .iter()
        .find(|r| r.path == Path::from_keys(["contact", "email"]))
        .unwrap();
    assert_eq!(
        (rule.route, rule.violating_records),
        (ValidationRoute::RecordScan, 0)
    );
    assert_eq!(result.invalid, 1);
}

#[test]
fn schema_compile_limits_and_wire_kinds() {
    use serde_json::json;
    for kind in [
        "any",
        "null",
        "bool",
        "number",
        "integer",
        "string",
        "date",
        "time",
        "datetime",
        "ip",
        "id",
        "url",
        "email",
        "file",
        "directory",
        "relation",
        "object",
        "array",
    ] {
        let schema = serde_json::from_value::<Schema>(json!({"type":kind})).unwrap();
        assert_eq!(
            serde_json::from_value::<Schema>(serde_json::to_value(&schema).unwrap()).unwrap(),
            schema
        );
        assert!(schema.compile().is_ok());
    }
    let mut field = FieldSchema::default();
    for _ in 0..=SCHEMA_DEPTH_MAX {
        field = FieldSchema {
            kind: SchemaType::Array,
            items: Some(Box::new(field)),
            ..Default::default()
        };
    }
    assert!(Schema { root: field }.compile().is_err());
    let mut object = FieldSchema {
        kind: SchemaType::Object,
        ..Default::default()
    };
    for i in 0..SCHEMA_RULES_MAX {
        object.fields.insert(i.to_string(), FieldSchema::default());
    }
    assert!(Schema { root: object }.compile().is_err());
    for schema in [
        json!({"enum":[]}),
        json!({"type":"string","path_check":"exists"}),
        json!({"type":"string","string":{"min_chars":4,"max_chars":2}}),
        json!({"type":"array","array":{"min_items":4,"max_items":2}}),
        json!({"type":{"one_of":[{"one_of":["string","number"]},"null"]}}),
    ] {
        assert!(
            serde_json::from_value::<Schema>(schema)
                .unwrap()
                .compile()
                .is_err()
        );
    }
    let mut s = Schema::default();
    s.root.enum_values = Some(vec![crate::Value::Object(Default::default())]);
    assert!(s.compile().is_err());
    s.root.enum_values = Some(vec![crate::Value::Null; SCHEMA_ENUM_VALUES_MAX + 1]);
    assert!(s.compile().is_err());
}

#[test]
fn strict_keys_require_complete_clean_seen_paths() {
    use crate::{Collection, Path, Settings};
    use serde_json::json;
    let schema =
        serde_json::from_value::<Schema>(json!({"type":"object","additional_fields":false,
        "fields":{"name":{"type":"string"}}}))
        .unwrap()
        .compile()
        .unwrap();
    let options = SchemaOptions {
        allow_scan: false,
        ..Default::default()
    };
    let rows = [json!({"name":"A"})];
    let col = Collection::build(&rows, Settings::new().field(Path::field("name"))).unwrap();
    let summary = col.validate(&schema, &options, None).unwrap();
    assert_eq!((summary.valid, summary.candidates_scanned), (1, 0));
    assert!(
        summary
            .by_rule
            .iter()
            .any(|r| r.route == ValidationRoute::SeenPaths)
    );
    for (row, auto, invalid) in [
        (json!({"name":"A","extra":3}), true, 1),
        (json!({"name":"A"}), false, 0),
    ] {
        let rows = [row];
        let col = Collection::build(
            &rows,
            Settings {
                auto_fts: auto,
                ..Settings::new().field(Path::field("name"))
            },
        )
        .unwrap();
        assert!(matches!(
            col.validate(&schema, &options, None),
            Err(crate::Error::SchemaRequiresScan { .. })
        ));
        let summary = col
            .validate(&schema, &SchemaOptions::default(), None)
            .unwrap();
        assert_eq!((summary.invalid, summary.candidates_scanned), (invalid, 1));
    }
}

#[test]
fn decimal_enum_round_trip_preserves_exact_value() {
    let source = r#"{"type":"number","enum":[12345678901234567890.1234567890123456789]}"#;
    let schema: Schema = serde_json::from_str(source).unwrap();
    let wire = serde_json::to_string(&schema).unwrap();
    assert!(wire.contains("12345678901234567890.1234567890123456789"));
    let decoded: Schema = serde_json::from_str(&wire).unwrap();
    assert_eq!(schema.root.enum_values, decoded.root.enum_values);
}
