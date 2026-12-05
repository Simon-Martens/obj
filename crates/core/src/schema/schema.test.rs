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
        r#"{"type":"array","contains":{"type":"number","unique":true}}"#,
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
        json!({"type":"date","temporal":{"min":"2024-01-01"}}),
        json!({"type":"time","temporal":{"max":"15:30"}}),
        json!({"type":"datetime","temporal":{"exclusive_min":"2024-01-01T00:00:00Z"}}),
        json!({"type":"number","number":{"multiple_of":"0.05"}}),
        json!({"type":"array","contains":{"type":"string"}}),
        json!({"type":"string","content":{"media_type":"application/json"}}),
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
            page.hits
                .iter()
                .map(|h| (h.ordinal, h.validation.clone()))
                .collect::<Vec<_>>()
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

#[test]
fn extension_compile_rules_and_wire_formats() {
    use serde_json::json;
    let compile = |j| serde_json::from_value::<Schema>(j).unwrap().compile();
    for token in ["0", "-5", "abc"] {
        assert!(compile(json!({"type":"number","number":{"multiple_of":token}})).is_err());
    }
    for field in [
        json!({"type":"string","contains":{}}),
        json!({"type":"array","array":{"min_contains":0}}),
        json!({"type":"array","array":{"max_contains":1}}),
        json!({"type":"array","contains":{},"array":{"min_contains":2,"max_contains":1}}),
        json!({"type":"array","contains":{"unique":true}}),
        json!({"type":"string","content":{}}),
        json!({"type":"string","content":{"schema":{}}}),
        json!({"type":"string","content":{"media_type":"text/plain","schema":{}}}),
    ] {
        assert!(compile(field.clone()).is_err(), "{field}");
    }
    for ty in ["integer", "object", "array"] {
        assert!(compile(json!({"type":ty,"content":{"encoding":"hex"}})).is_err());
    }
    let mut field = json!({});
    for _ in 0..SCHEMA_CONTENT_DEPTH_MAX {
        field = json!({"content":{"media_type":"application/json","schema":field}});
        assert!(compile(field.clone()).is_ok());
    }
    assert!(compile(json!({"content":{"media_type":"application/json","schema":field}})).is_err());
    for (enc, media) in [
        ("base64", "text/plain"),
        ("base64url", "application/json"),
        ("hex", "application/octet-stream"),
    ] {
        let schema:Schema=serde_json::from_value(json!({"type":"object","fields":{
            "n":{"number":{"multiple_of":"0.01"}},
            "tags":{"type":"array","array":{"min_contains":0,"max_contains":1},"contains":{"enum":["a"]}},
            "s":{"content":{"encoding":enc,"media_type":media,"schema":if media=="application/json" {Some(json!({"type":"integer","unique":true}))}else{None}}}
        }})).unwrap();
        schema.compile().unwrap();
        assert_eq!(
            schema,
            serde_json::from_value(serde_json::to_value(&schema).unwrap()).unwrap()
        );
    }
}

/// Compare complete annotations and rule failure counts, including when report limits apply.
fn extension_parity(
    rows: &[serde_json::Value],
    field: serde_json::Value,
    opts: SchemaOptions,
    scan: bool,
) -> Vec<ValidationResult> {
    use crate::{Collection, Path, Query, Settings};
    use serde_json::json;
    let schema = serde_json::from_value::<Schema>(json!({"type":"object","fields":{"v":field}}))
        .unwrap()
        .compile()
        .unwrap();
    let mut observations = Vec::new();
    for indexed in [true, false] {
        let settings = if indexed {
            Settings::new().field(Path::field("v"))
        } else {
            Settings::new()
        };
        let col = Collection::build_segmented(rows, settings, 2).unwrap();
        let options = SchemaOptions {
            allow_scan: !indexed || scan,
            ..opts.clone()
        };
        let summary = col.validate(&schema, &options, None).unwrap();
        if indexed && !scan {
            assert_eq!(summary.candidates_scanned, 0);
            if opts.check_values
                && (schema.nodes[1].multiple_of.is_some()
                    || schema.nodes[1].field.content.is_some())
            {
                assert!(
                    summary
                        .by_rule
                        .iter()
                        .any(|r| r.route == ValidationRoute::IndexDictionary)
                );
            }
        }
        let page = col
            .query(&Query::default())
            .schema(&schema, options)
            .collect()
            .unwrap();
        let details = page
            .hits
            .into_iter()
            .map(|h| h.validation.unwrap())
            .collect::<Vec<_>>();
        let counts = summary
            .by_rule
            .iter()
            .map(|r| r.violating_records)
            .collect::<Vec<_>>();
        observations.push((
            summary.checked,
            summary.valid,
            summary.invalid,
            counts,
            details,
        ));
    }
    assert_eq!(observations[0], observations[1]);
    observations.pop().unwrap().4
}

#[test]
fn multiple_of_and_contains_parity() {
    use serde_json::json;
    let rows = [
        json!({"v":0.3}),
        json!({"v":0.31}),
        json!({"v":-1}),
        json!({}),
    ];
    let field = json!({"type":"number","number":{"multiple_of":"0.10"}});
    let hits = extension_parity(&rows, field.clone(), Default::default(), false);
    assert_eq!(
        hits[1].violations[0].kind,
        ViolationKind::NumberNotMultipleOf {
            divisor: "0.1".into()
        }
    );
    let skip = SchemaOptions {
        check_values: false,
        ..Default::default()
    };
    assert!(
        extension_parity(&rows, field, skip.clone(), false)
            .iter()
            .all(|h| h.valid)
    );
    let rows = [
        json!({"v":[]}),
        json!({"v":[["a"]]}),
        json!({"v":["a"]}),
        json!({"v":["a","a"]}),
        json!({"v":["a","a","a","a"]}),
    ];
    for (min, max) in [
        (None, None),
        (Some(0), Some(0)),
        (Some(0), Some(2)),
        (Some(2), Some(3)),
        (Some(0), None),
    ] {
        let field = json!({"type":"array","contains":{"type":"string"},"array":{"min_contains":min,"max_contains":max}});
        let hits = extension_parity(
            &rows,
            field.clone(),
            Default::default(),
            min != Some(0) || max.is_some(),
        );
        for (h, matches) in hits.iter().zip([0, 0, 1, 2, 4]) {
            let min = min.unwrap_or(1);
            assert_eq!(h.valid, matches >= min && max.is_none_or(|m| matches <= m));
            if !h.valid {
                assert_eq!(
                    h.violations[0].kind,
                    ViolationKind::ArrayContainsOutOfRange {
                        matched_items: matches,
                        min,
                        max
                    }
                );
            }
        }
        assert!(
            extension_parity(&rows, field, skip.clone(), false)
                .iter()
                .all(|h| h.valid)
        );
    }
    let field = json!({"type":"array","array":{"unique_items":true},"items":{"type":"integer"},"contains":{"type":"object","fields":{"a":{"required":true}}}});
    let rows = [json!({"v":[{"a":1},{"a":1}]}), json!({"v":[{},{}]})];
    let hits = extension_parity(&rows, field, Default::default(), true);
    assert_eq!(hits[0].violations.len(), 3);
    assert_eq!(hits[1].violations.len(), 4);
}

#[test]
fn embedded_content_parity_paths_and_limits() {
    use serde_json::json;
    let inner = json!({"type":"object","additional_fields":false,"fields":{
        "sub":{"required":true},"file":{"type":"file","path_check":"exists"},
        "nested":{"type":"string","content":{"media_type":"application/json","schema":{"type":"array","items":{"type":"integer"}}}}
    }});
    let field = json!({"type":{"one_of":["string","integer"]},"content":{"media_type":"application/json","schema":inner}});
    let rows = [
        json!({"v":r#"{"extra":1,"file":"absent-file-231744","nested":"[\"abcdef\"]"}"#}),
        json!({"v":9}),
        json!({"v":"{}"}),
        json!({"v":"["}),
    ];
    let hits = extension_parity(&rows, field.clone(), Default::default(), false);
    let paths = hits[0]
        .violations
        .iter()
        .map(|v| v.path.to_string())
        .collect::<Vec<_>>();
    for path in ["v.extra", "v.file", "v.nested[0]", "v.sub"] {
        assert!(paths.iter().any(|s| s == path), "{paths:?}");
    }
    let hits = extension_parity(
        &rows,
        field.clone(),
        SchemaOptions {
            max_violations_per_record: 1,
            max_value_bytes: 3,
            ..Default::default()
        },
        false,
    );
    assert!(hits[0].truncated);
    assert!(
        extension_parity(
            &rows,
            field,
            SchemaOptions {
                check_values: false,
                ..Default::default()
            },
            false
        )
        .iter()
        .all(|h| h.valid)
    );
    for (encoding, token) in [("base64", "e30="), ("base64url", "e30"), ("hex", "7B7D")] {
        let field =
            json!({"content":{"encoding":encoding,"media_type":"application/json","schema":inner}});
        let rows = [json!({"v":token}), json!({"v":"!"})];
        let hits = extension_parity(&rows, field, Default::default(), false);
        assert_eq!(hits[0].violations[0].path.to_string(), "v.sub");
        assert!(matches!(
            hits[1].violations[0].kind,
            ViolationKind::InvalidContentEncoding { .. }
        ));
    }
    for (encoding, token) in [("base64", "/w=="), ("hex", "ff")] {
        for (media, valid) in [("text/plain", false), ("application/octet-stream", true)] {
            let field = json!({"content":{"encoding":encoding,"media_type":media}});
            assert_eq!(
                extension_parity(&[json!({"v":token})], field, Default::default(), false)[0].valid,
                valid
            );
        }
    }
}

#[test]
fn nested_unique_counts_each_scalar_occurrence_in_scope() {
    use crate::{Collection, Path, Query, Settings};
    use serde_json::json;
    let field = json!({"type":"array","items":{"type":"object","fields":{
        "email":{"type":"string","unique":true,"nullable":true},
        "groups":{"type":"array","items":{"type":"object","fields":{"id":{"type":"number","unique":true}}}}
    }}});
    let rows = [
        json!({"keep":true,"v":[{"email":"a","groups":[{"id":1},{"id":1.0}]},{"email":"a"},{"email":"b"}]}),
        json!({"keep":false,"v":[{"email":"b","groups":[{"id":1}]},{"email":null},{}]}),
    ];
    let hits = extension_parity(&rows, field.clone(), Default::default(), true);
    let details = |v: &ValidationResult| {
        v.violations
            .iter()
            .map(|f| {
                let ViolationKind::DuplicateValue { occurrences } = f.kind else {
                    panic!("{:?}", f.kind)
                };
                (
                    f.path.to_string(),
                    f.actual_value.clone().unwrap(),
                    occurrences,
                )
            })
            .collect::<Vec<_>>()
    };
    let first = details(&hits[0]);
    for (path, value, count) in [
        ("v[0].email", "a", 2),
        ("v[1].email", "a", 2),
        ("v[2].email", "b", 2),
        ("v[0].groups[0].id", "1", 3),
        ("v[0].groups[1].id", "1", 3),
    ] {
        assert!(first.contains(&(path.into(), value.into(), count)));
    }
    assert_eq!(first.len(), 5);
    assert_eq!(hits[1].violations.len(), 2);
    let col = Collection::build(&rows, Settings::new().field(Path::field("v"))).unwrap();
    let schema = serde_json::from_value::<Schema>(json!({"type":"object","fields":{"v":field}}))
        .unwrap()
        .compile()
        .unwrap();
    let q = Query::parse("keep = true").unwrap();
    for (scope, expected) in [
        (UniquenessScope::Collection, 5),
        (UniquenessScope::QueryScope, 4),
    ] {
        let opts = SchemaOptions {
            uniqueness_scope: scope,
            ..Default::default()
        };
        let result = col
            .query(&q)
            .schema(&schema, opts.clone())
            .collect()
            .unwrap();
        assert_eq!(
            result.hits[0].validation.as_ref().unwrap().violations.len(),
            expected
        );
        let summary = col.validate(&schema, &opts, Some(&q)).unwrap();
        assert_eq!(
            summary
                .by_rule
                .iter()
                .filter(|r| r.violating_records == 1)
                .count(),
            2
        );
    }
    let scalar = json!({"type":"array","items":{"unique":true,"nullable":true}});
    let hits = extension_parity(
        &[json!({"v":[1,1.0,null,{},[]]})],
        scalar,
        Default::default(),
        true,
    );
    assert_eq!(hits[0].violations.len(), 2);
}

#[test]
fn embedded_unique_uses_weighted_host_postings_and_concrete_paths() {
    use crate::{Collection, Path, Query, Settings};
    use serde_json::json;
    let inner = json!({"type":"object","fields":{
        "jti":{"unique":true},
        "items":{"type":"array","items":{"type":"object","fields":{"id":{"unique":true}}}},
        "nested":{"content":{"media_type":"application/json","schema":{"unique":true}}}
    }});
    let payload = r#"{"jti":"a","items":[{"id":2},{"id":2.0}],"nested":"3"}"#;
    let field = json!({"content":{"media_type":"application/json","schema":inner}});
    let rows = [
        json!({"v":payload,"keep":true}),
        json!({"v":payload,"keep":false}),
        json!({"v":"{"}),
        json!({"v":{"jti":"a"}}),
        json!({"v":r#"{"jti":"a"}"#}),
    ];
    let hits = extension_parity(&rows, field.clone(), Default::default(), false);
    for h in &hits[..2] {
        assert_eq!(h.violations.len(), 4);
        for (path, count) in [
            ("v.jti", 3),
            ("v.items[0].id", 4),
            ("v.items[1].id", 4),
            ("v.nested", 2),
        ] {
            assert!(h.violations.iter().any(|f| f.path.to_string() == path
                && f.kind == ViolationKind::DuplicateValue { occurrences: count }));
        }
    }
    let schema = serde_json::from_value::<Schema>(json!({"type":"object","fields":{"v":field}}))
        .unwrap()
        .compile()
        .unwrap();
    let query = Query::parse("keep = true").unwrap();
    for indexed in [true, false] {
        let settings = if indexed {
            Settings::new().field(Path::field("v"))
        } else {
            Settings::new()
        };
        let col = Collection::build_segmented(&rows, settings, 2).unwrap();
        let opts = SchemaOptions {
            allow_scan: !indexed,
            uniqueness_scope: UniquenessScope::QueryScope,
            ..Default::default()
        };
        let summary = col.validate(&schema, &opts, Some(&query)).unwrap();
        assert_eq!(summary.invalid, 1);
        assert!(
            summary
                .by_rule
                .iter()
                .any(|r| r.path.to_string() == "v.items[*].id"
                    && r.violating_records == 1
                    && r.route
                        == if indexed {
                            ValidationRoute::IndexUniqueness
                        } else {
                            ValidationRoute::RecordScan
                        }),
            "{summary:?}"
        );
        let result = col.query(&query).schema(&schema, opts).collect().unwrap();
        let violations = &result.hits[0].validation.as_ref().unwrap().violations;
        assert_eq!(violations.len(), 2);
        assert!(
            violations
                .iter()
                .all(|v| v.kind == ViolationKind::DuplicateValue { occurrences: 2 })
        );
    }
    let encoded = json!({"content":{"encoding":"base64url","media_type":"application/json","schema":{"unique":true}}});
    let hits = extension_parity(
        &[
            json!({"v":"MQ"}),
            json!({"v":"MS4w"}),
            json!({"v":"!"}),
            json!({"v":"_w"}),
        ],
        encoded,
        Default::default(),
        false,
    );
    assert!(matches!(
        hits[0].violations[0].kind,
        ViolationKind::DuplicateValue { occurrences: 2 }
    ));
    assert!(matches!(
        hits[2].violations[0].kind,
        ViolationKind::InvalidContentEncoding { .. }
    ));
    assert!(matches!(
        hits[3].violations[0].kind,
        ViolationKind::InvalidContentMediaType { .. }
    ));
}

#[test]
fn nested_unique_preserves_strict_scalar_tags_and_contains_boundary() {
    use crate::{Collection, Query, Settings, Value};
    use serde_json::json;
    let compile = |root| serde_json::from_value::<Schema>(root).unwrap().compile();
    for field in [
        json!({"type":"array","items":{"unique":true}}),
        json!({"type":"string","content":{"media_type":"application/json","schema":{"unique":true}}}),
    ] {
        assert!(compile(json!({"type":"array","contains":field})).is_err());
    }
    let schema =
        compile(json!({"type":"object","fields":{"v":{"type":"array","items":{"unique":true}}}}))
            .unwrap();
    let rows = [Value::Object(
        [(
            "v".into(),
            Value::Array(vec![Value::Id("a".into()), Value::String("a".into())]),
        )]
        .into(),
    )];
    let col = Collection::build(&rows, Settings::new()).unwrap();
    for strict in [true, false] {
        let options = SchemaOptions {
            strict_scalar_tags: strict,
            ..Default::default()
        };
        let result = col
            .query(&Query::default())
            .schema(&schema, options)
            .collect()
            .unwrap();
        let hit = result.hits[0].validation.as_ref().unwrap();
        assert_eq!(hit.valid, strict);
        assert_eq!(hit.violations.len(), if strict { 0 } else { 2 });
    }
}

#[test]
fn temporal_schema_compilation_and_round_trip() {
    use serde_json::json;
    let compile = |root| serde_json::from_value::<Schema>(root).unwrap().compile();
    for ty in [
        json!("string"),
        json!("integer"),
        json!("number"),
        json!("any"),
        json!("object"),
        json!("array"),
        json!({"one_of":["date","datetime"]}),
        json!({"one_of":["date","time"]}),
    ] {
        assert!(
            matches!(compile(json!({"type":ty,"temporal":{}})), Err(crate::Error::InvalidSchema(s)) if s=="temporal constraints require exactly one temporal type (date, time, or datetime)")
        );
    }
    for (ty, s) in [
        ("date", "2024-02-30"),
        ("time", "25:00:00"),
        ("datetime", "not-a-datetime"),
        ("date", "2024-01-01T00:00:00Z"),
        ("time", "2024-01-01"),
        ("datetime", "@now"),
    ] {
        assert!(
            matches!(compile(json!({"type":ty,"temporal":{"min":s}})),Err(crate::Error::InvalidSchema(reason)) if reason==format!("invalid temporal bound {s:?}"))
        );
    }
    for (ty, bounds) in [
        ("date", json!({"min":"2024-05-01","max":"2024-04-30"})),
        (
            "date",
            json!({"min":"2024-05-01","exclusive_max":"2024-05-01"}),
        ),
        ("time", json!({"exclusive_min":"12:00:00","max":"12:00:00"})),
        (
            "datetime",
            json!({"min":"2024-01-01T02:00:00+02:00","exclusive_max":"2024-01-01T00:00:00Z"}),
        ),
    ] {
        assert!(
            matches!(compile(json!({"type":ty,"temporal":bounds})), Err(crate::Error::InvalidSchema(s)) if s=="contradictory temporal bounds")
        );
    }
    for (ty, s) in [
        (json!("date"), "2024-05-01"),
        (json!("time"), "12:00:00"),
        (json!("datetime"), "2024-01-01T00:00:00Z"),
        (json!({"one_of":["date","integer"]}), "2024-01-01"),
        (
            json!({"one_of":["datetime","null"]}),
            "2024-01-01T02:00:00+02:00",
        ),
    ] {
        for bounds in [json!({}), json!({"min":s,"max":s})] {
            let schema =
                serde_json::from_value::<Schema>(json!({"type":ty,"temporal":bounds})).unwrap();
            schema.compile().unwrap();
            let wire = serde_json::to_value(&schema).unwrap();
            assert_eq!(wire["temporal"], bounds);
            assert_eq!(schema, serde_json::from_value(wire).unwrap());
        }
    }
}

#[test]
fn temporal_bounds_index_scan_parity_and_canonical_previews() {
    use crate::{Collection, DateKey, DatetimeKey, Path, Query, Settings, TimeKey, Value};
    use serde_json::json;
    for (ty, tokens, min, max, canonical) in [
        (
            "date",
            ["2024-02-28", "2024-02-29", "2024-03-01", "2024-03-02"],
            "2024-02-29",
            "2024-03-02",
            "2024-03-02",
        ),
        (
            "time",
            ["11:59", "12:00", "12:00:00.000000001", "12:00:00.000000002"],
            "12:00",
            "12:00:00.000000002",
            "12:00:00.000000002",
        ),
        (
            "datetime",
            [
                "2023-12-31T16:59:59-07:00",
                "2024-01-01T05:30:00+05:30",
                "2023-12-31T17:00:01-07:00",
                "2024-01-01T05:30:02+05:30",
            ],
            "2024-01-01T00:00:00Z",
            "2024-01-01T00:00:02Z",
            "2024-01-01T00:00:02Z",
        ),
    ] {
        let schema=serde_json::from_value::<Schema>(json!({"type":"object","fields":{"v":{"type":ty,"required":true,"temporal":{"min":min,"exclusive_max":max}}}})).unwrap().compile().unwrap();
        let mut permissive = None;
        for typed in [true, false] {
            let mut rows = tokens
                .iter()
                .map(|&s| {
                    let v = match (typed, ty) {
                        (false, _) => Value::from(s),
                        (true, "date") => Value::Date(DateKey::parse(s).unwrap()),
                        (true, "time") => Value::Time(TimeKey::parse(s).unwrap()),
                        _ => Value::Datetime(DatetimeKey::parse(s).unwrap()),
                    };
                    Value::Object([("v".into(), v)].into())
                })
                .collect::<Vec<_>>();
            rows.push(Value::Object(Default::default()));
            let indexed =
                Collection::build_segmented(&rows, Settings::new().field(Path::field("v")), 2)
                    .unwrap();
            let scanned = Collection::build_segmented(&rows, Settings::new(), 2).unwrap();
            for (strict, check, bytes) in [
                (false, true, 256),
                (true, true, 256),
                (false, false, 0),
                (true, false, 256),
                (false, true, 5),
            ] {
                let opts = SchemaOptions {
                    check_values: check,
                    strict_scalar_tags: strict,
                    max_value_bytes: bytes,
                    ..Default::default()
                };
                let options = SchemaOptions {
                    allow_scan: false,
                    ..opts.clone()
                };
                let a = indexed.validate(&schema, &options, None).unwrap();
                let b = scanned.validate(&schema, &opts, None).unwrap();
                assert_eq!(
                    (a.checked, a.valid, a.invalid),
                    (b.checked, b.valid, b.invalid)
                );
                assert_eq!(a.candidates_scanned, 0);
                assert_eq!(
                    a.invalid,
                    if !typed && strict {
                        5
                    } else if check {
                        3
                    } else {
                        1
                    }
                );
                if check {
                    assert!(
                        a.by_rule
                            .iter()
                            .any(|r| r.route == ValidationRoute::IndexDictionary)
                    );
                }
                for (ra, rb) in a.by_rule.iter().zip(&b.by_rule) {
                    assert_eq!(
                        (&ra.path, ra.violating_records),
                        (&rb.path, rb.violating_records)
                    );
                }
                let q = Query::default();
                let page = indexed
                    .query(&q)
                    .schema(&schema, options)
                    .collect()
                    .unwrap();
                let reference = scanned.query(&q).schema(&schema, opts).collect().unwrap();
                let results = page
                    .hits
                    .iter()
                    .map(|h| h.validation.clone().unwrap())
                    .collect::<Vec<_>>();
                assert_eq!(
                    results,
                    reference
                        .hits
                        .iter()
                        .map(|h| h.validation.clone().unwrap())
                        .collect::<Vec<_>>()
                );
                if !strict && check && bytes == 256 {
                    let v = &results[3].violations[0];
                    assert_eq!(v.actual_value.as_deref(), Some(canonical));
                    assert_eq!(
                        v.kind,
                        ViolationKind::TemporalOutOfRange {
                            constraint: format!("ExclusiveMax {canonical}")
                        }
                    );
                    if let Some(first) = &permissive {
                        assert_eq!(first, &results);
                    }
                    permissive = Some(results);
                }
            }
        }
    }
}
