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
