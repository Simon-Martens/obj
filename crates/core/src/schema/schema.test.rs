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

#[test]
fn standalone_collection_validates_indexed_relation_without_scan() {
    use crate::{Collection, Path, Query, Settings, Value};
    use serde_json::json;
    use std::collections::BTreeMap;

    let row = |val: Value| Value::Object(BTreeMap::from([("author".into(), val)]));
    let rows = [
        row(Value::Relation {
            collection: "people".into(),
            id: "p1".into(),
        }),
        row(Value::Relation {
            collection: "orgs".into(),
            id: "o1".into(),
        }),
        row(Value::String("not-a-relation".into())),
    ];
    let col = Collection::build(&rows, Settings::new().field(Path::field("author"))).unwrap();
    let schema = serde_json::from_value::<Schema>(json!({
        "type": "object",
        "fields": { "author": { "type": { "relation": { "target": "people" } } } }
    }))
    .unwrap()
    .compile()
    .unwrap();
    let opts = SchemaOptions {
        allow_scan: false,
        mode: SchemaMode::InvalidOnly,
        ..Default::default()
    };
    let summary = col.validate(&schema, &opts, None).unwrap();
    assert_eq!((summary.checked, summary.valid, summary.invalid), (3, 1, 2));
    assert_eq!(summary.candidates_scanned, 0);
    assert_eq!(summary.by_rule[0].route, ValidationRoute::IndexDictionary);
    let hits = col
        .query(&Query::default())
        .schema(&schema, opts)
        .collect()
        .unwrap();
    assert_eq!(hits.hits.len(), 2);
    assert!(matches!(
        &hits.hits[0].validation.as_ref().unwrap().violations[0].kind,
        ViolationKind::WrongRelationTarget { expected, actual }
            if expected == "people" && actual == "orgs"
    ));
    assert!(matches!(
        &hits.hits[1].validation.as_ref().unwrap().violations[0].kind,
        ViolationKind::WrongType { .. }
    ));
}

#[test]
fn duplicate_value_reports_actual_value_across_segments_and_scopes() {
    use crate::{Collection, Path, Query, Settings, Value};
    use serde_json::json;
    use std::collections::BTreeMap;

    let row = |tag: &str, code: Value| {
        Value::Object(BTreeMap::from([
            ("tag".into(), Value::String(tag.to_owned().into())),
            ("code".into(), code),
        ]))
    };
    let rows = [
        row("a", Value::Number("1".into())),
        row("b", Value::Number("1.00".into())),
        row("a", Value::String("dup".into())),
        row("a", Value::String("dup".into())),
        row("a", Value::Null),
        row("a", Value::Null),
    ];
    let schema = serde_json::from_value::<Schema>(json!({
        "type": "object",
        "fields": { "code": { "type": "any", "nullable": true, "unique": true } }
    }))
    .unwrap()
    .compile()
    .unwrap();
    let indexed = Collection::build_segmented(
        &rows,
        Settings::new()
            .field(Path::field("tag"))
            .field(Path::field("code")),
        2,
    )
    .unwrap();
    let scanned = Collection::build_segmented(&rows, Settings::new(), 2).unwrap();
    let query = Query::parse(r#"tag = "a""#).unwrap();
    for (scope, expected_invalid) in [
        (UniquenessScope::Collection, 3usize),
        (UniquenessScope::QueryScope, 2usize),
    ] {
        let opts = SchemaOptions {
            mode: SchemaMode::InvalidOnly,
            uniqueness_scope: scope,
            ..Default::default()
        };
        let a = indexed
            .query(&query)
            .schema(&schema, opts.clone())
            .collect()
            .unwrap();
        let b = scanned
            .query(&query)
            .schema(&schema, opts)
            .collect()
            .unwrap();
        assert_eq!(a.hits.len(), expected_invalid);
        assert_eq!(
            a.hits.iter().map(|h| h.ordinal).collect::<Vec<_>>(),
            b.hits.iter().map(|h| h.ordinal).collect::<Vec<_>>()
        );
        for (ha, hb) in a.hits.iter().zip(&b.hits) {
            assert_eq!(ha.validation, hb.validation);
            let v = &ha.validation.as_ref().unwrap().violations[0];
            assert!(matches!(
                v.kind,
                ViolationKind::DuplicateValue { occurrences: 2 }
            ));
            assert!(v.actual_value.is_some());
        }
    }
}

#[test]
fn resident_query_modes_pagination_evidence_and_diagnostics() {
    use crate::{Collection, EvidenceOptions, Path, Query, Settings};
    use serde_json::json;

    let rows = [
        json!({"name": "a", "n": 10}),
        json!({"name": "b", "n": 1}),
        json!({"name": "c", "n": 20}),
        json!({"name": "d", "n": 2}),
        json!({"name": "e", "n": 30}),
    ];
    let col = Collection::build(
        &rows,
        Settings::new()
            .field(Path::field("name"))
            .field(Path::field("n")),
    )
    .unwrap();
    let schema = serde_json::from_value::<Schema>(json!({
        "type": "object",
        "fields": { "n": { "type": "integer", "number": { "min": "10" } } }
    }))
    .unwrap()
    .compile()
    .unwrap();
    let q = Query::parse("SORT BY n DESC").unwrap();
    let valid_page = col
        .query(&q)
        .offset(1)
        .limit(1)
        .schema(
            &schema,
            SchemaOptions {
                mode: SchemaMode::ValidOnly,
                allow_scan: false,
                ..Default::default()
            },
        )
        .collect()
        .unwrap();
    assert_eq!(valid_page.summary.total, 3);
    assert_eq!(valid_page.hits.len(), 1);
    assert_eq!(valid_page.hits[0].ordinal, 2);
    assert!(valid_page.hits[0].validation.as_ref().unwrap().valid);

    let mut annotated = Vec::new();
    let q_ev = Query::parse("n >= 1").unwrap();
    let summary = col
        .query(&q_ev)
        .schema(
            &schema,
            SchemaOptions {
                mode: SchemaMode::Annotate,
                allow_scan: false,
                ..Default::default()
            },
        )
        .evidence(EvidenceOptions::default())
        .for_each(|hit| {
            annotated.push((
                hit.ordinal,
                hit.validation.unwrap().valid,
                hit.evidence.is_some(),
            ));
        })
        .unwrap();
    assert_eq!(summary.total, 5);
    assert_eq!(annotated.iter().filter(|(_, v, _)| !v).count(), 2);
    assert!(annotated.iter().all(|(_, _, ev)| *ev));

    let mut diag_hits = 0usize;
    let diag = col
        .query(&q_ev)
        .schema(
            &schema,
            SchemaOptions {
                mode: SchemaMode::InvalidOnly,
                allow_scan: false,
                ..Default::default()
            },
        )
        .diagnostics(|_| {
            diag_hits += 1;
        })
        .unwrap();
    assert_eq!((diag.summary.total, diag_hits), (2, 2));
}

#[test]
fn deep_nested_required_and_array_min_items_fast_path() {
    use crate::{Collection, Path, Settings};
    use serde_json::json;

    let schema = serde_json::from_value::<Schema>(json!({
        "type": "object",
        "fields": {
            "a": {
                "type": "object",
                "fields": {
                    "b": {
                        "type": "object",
                        "nullable": true,
                        "fields": { "c": { "type": "string", "required": true } }
                    }
                }
            },
            "tags": { "type": "array", "array": { "min_items": 1 } }
        }
    }))
    .unwrap()
    .compile()
    .unwrap();
    let rows = [
        json!({"tags": ["ok"]}),
        json!({"a": {}, "tags": ["ok"]}),
        json!({"a": {"b": null}, "tags": ["ok"]}),
        json!({"a": {"b": {}}, "tags": ["ok"]}),
        json!({"a": {"b": {"c": "hi"}}, "tags": []}),
    ];
    let indexed = Collection::build(
        &rows,
        Settings::new()
            .field(Path::field("a"))
            .field(Path::from_keys(["a", "b"]))
            .field(Path::from_keys(["a", "b", "c"]))
            .field(Path::field("tags")),
    )
    .unwrap();
    let scanned = Collection::build(&rows, Settings::new()).unwrap();
    let opts = SchemaOptions {
        allow_scan: false,
        ..Default::default()
    };
    let a = indexed.validate(&schema, &opts, None).unwrap();
    let b = scanned
        .validate(&schema, &SchemaOptions::default(), None)
        .unwrap();
    assert_eq!(
        (a.checked, a.valid, a.invalid, a.candidates_scanned),
        (5, 3, 2, 0)
    );
    assert_eq!((a.valid, a.invalid), (b.valid, b.invalid));
    assert!(a.by_rule.iter().any(|r| {
        r.path == Path::field("tags")
            && r.route == ValidationRoute::IndexBitmap
            && r.violating_records == 1
    }));
}

#[test]
fn filesystem_policy_overrides_and_stat_deduplication() {
    use crate::{Collection, Path, Settings};
    use serde_json::json;

    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let abs_cargo = manifest_dir.join("Cargo.toml").display().to_string();
    let rows = [
        json!({"f": "Cargo.toml", "d": "src", "abs": abs_cargo}),
        json!({"f": "Cargo.toml", "d": "Cargo.toml", "abs": abs_cargo}),
        json!({"f": "does-not-exist.txt", "d": "src", "abs": abs_cargo}),
    ];
    let col = Collection::build(
        &rows,
        Settings::new()
            .field(Path::field("f"))
            .field(Path::field("d"))
            .field(Path::field("abs")),
    )
    .unwrap();
    let schema = serde_json::from_value::<Schema>(json!({
        "type": "object",
        "fields": {
            "f": { "type": "file", "path_check": "exists" },
            "d": { "type": "directory", "path_check": "syntax_only" },
            "abs": { "type": "file", "path_check": "exists" }
        }
    }))
    .unwrap()
    .compile()
    .unwrap();
    let opts = SchemaOptions {
        allow_scan: false,
        check_filesystem: true,
        fs_base_dir: Some(manifest_dir),
        ..Default::default()
    };
    let summary = col.validate(&schema, &opts, None).unwrap();
    assert_eq!((summary.checked, summary.valid, summary.invalid), (3, 2, 1));
    assert_eq!(summary.candidates_scanned, 0);
    // "Cargo.toml", "does-not-exist.txt", and abs_cargo are only stat'd once each;
    // "d" has path_check: syntax_only so it performs zero stats.
    assert_eq!(summary.fs_stats_performed, 3);
}

#[test]
fn schema_options_bounds_and_check_values_false() {
    use crate::{Collection, Path, Settings};
    use serde_json::json;

    let schema = serde_json::from_value::<Schema>(json!({
        "type": "object",
        "fields": {
            "email": { "type": "email", "required": true, "unique": true },
            "n": { "type": "integer", "number": { "min": "10" }, "enum": [10, 20] }
        }
    }))
    .unwrap()
    .compile()
    .unwrap();
    let rows = [
        json!({"email": "not-an-email", "n": 5}),
        json!({"email": "not-an-email", "n": 1.5}),
        json!({"n": 10}),
    ];
    let col = Collection::build(
        &rows,
        Settings::new()
            .field(Path::field("email"))
            .field(Path::field("n")),
    )
    .unwrap();
    for bad_opts in [
        SchemaOptions {
            max_violations_per_record: 0,
            ..Default::default()
        },
        SchemaOptions {
            max_violations_per_record: SCHEMA_VIOLATIONS_MAX + 1,
            ..Default::default()
        },
        SchemaOptions {
            max_value_bytes: SCHEMA_VALUE_BYTES_MAX + 1,
            ..Default::default()
        },
    ] {
        assert!(matches!(
            col.validate(&schema, &bad_opts, None),
            Err(crate::Error::InvalidSchema(_))
        ));
    }
    let type_only = SchemaOptions {
        check_values: false,
        allow_scan: false,
        ..Default::default()
    };
    let summary = col.validate(&schema, &type_only, None).unwrap();
    // Row 0 passes (string accepted for email when check_values=false, 5 is integer).
    // Row 1 fails (1.5 is not integer). Row 2 fails (missing required email).
    assert_eq!((summary.checked, summary.valid, summary.invalid), (3, 1, 2));
}
