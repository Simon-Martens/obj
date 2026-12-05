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
