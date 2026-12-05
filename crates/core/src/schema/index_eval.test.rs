use super::*;
use crate::{Collection, Path, Settings};
use serde_json::json;

#[test]
fn dictionary_intersects_direct_postings_with_query_scope() {
    let rows = [
        json!({"v":1}),
        json!({"v":1.5}),
        json!({"v":[1]}),
        json!({}),
    ];
    let col = Collection::build(&rows, Settings::new().field(Path::field("v"))).unwrap();
    let field = col.indexes.iter().find_map(|i| i.field_index()).unwrap();
    let seg = &field.segments()[0];
    let schema = serde_json::from_value::<Schema>(json!({"type":"integer"}))
        .unwrap()
        .compile()
        .unwrap();
    let cancel = CancelToken::none();
    let scope = Slots::all(4);
    let failed = dictionary(
        seg,
        &scope,
        &mut Validator {
            schema: &schema,
            options: &SchemaOptions::default(),
            fs: &mut syntax::FsStatCache::default(),
            relations: None,
        },
        0,
        &cancel,
    )
    .unwrap();
    assert_eq!(failed.iter().collect::<Vec<_>>(), [1, 2]);
    assert_eq!(missing(seg, &scope).iter().collect::<Vec<_>>(), [3]);
}

#[test]
fn temporal_endpoint_proof_requires_homogeneous_in_range_values() {
    use crate::{DateKey, Value};
    let date = |s| Value::Date(DateKey::parse(s).unwrap());
    for (values, temporal, extra, proven) in [
        (
            vec![date("1969-12-31"), date("2024-01-02")],
            json!({"min":"1969-12-31","max":"2024-01-02"}),
            json!({}),
            true,
        ),
        (
            vec![date("1969-12-31"), date("2024-01-02")],
            json!({"exclusive_min":"1969-12-31"}),
            json!({}),
            false,
        ),
        (
            vec![date("2024-01-01"), date("2024-01-02")],
            json!({"exclusive_max":"2024-01-02"}),
            json!({}),
            false,
        ),
        (
            vec![date("2024-01-01"), Value::from("2024-01-01")],
            json!({"min":"1900-01-01"}),
            json!({}),
            false,
        ),
        (
            vec![Value::from("2024-01-01")],
            json!({"min":"1900-01-01"}),
            json!({}),
            false,
        ),
        (
            vec![date("2024-01-01")],
            json!({"min":"1900-01-01"}),
            json!({"enum":["other"]}),
            false,
        ),
    ] {
        let rows = values
            .into_iter()
            .map(|v| Value::Object([("v".into(), v)].into()))
            .collect::<Vec<_>>();
        let col = Collection::build(&rows, Settings::new().field(Path::field("v"))).unwrap();
        let seg = &col
            .indexes
            .iter()
            .find_map(|i| i.field_index())
            .unwrap()
            .segments()[0];
        let mut field = extra;
        field["type"] = json!("date");
        field["temporal"] = temporal;
        let schema = serde_json::from_value::<Schema>(field)
            .unwrap()
            .compile()
            .unwrap();
        assert_eq!(
            homogeneous_passes(
                seg.store.as_flat(),
                &schema.nodes[0],
                &SchemaOptions::default()
            ),
            proven
        );
    }
}
