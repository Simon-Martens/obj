use super::*;
use crate::Settings;
use serde_json::json;
#[test]
fn dictionary_counts_match_across_segments() {
    let rows = [
        json!({"items":[{"v":"Straße"},{"v":["Straße",""]}],"unseen":[{"sub":3}]}),
        json!({"items":[{"v":["straße","Straße"]}]}),
        json!({"items":{"v":null}}),
        json!({"items":{"v":0.5}}),
        json!({"items":{"v":[]}}),
        json!({"items":{"v":{}}}),
    ];
    let path: Path = "items.v".parse().unwrap();
    for size in [3, 20] {
        let mut col = Collection::build_segmented(
            &rows,
            Settings {
                fields: vec![path.clone()],
                auto_fts: true,
                ..Default::default()
            },
            size,
        )
        .unwrap();
        assert!(
            col.known_fields()
                .iter()
                .any(|f| f.path == "unseen.sub".parse().unwrap() && !f.indexed)
        );
        let mut r = FacetRequest::new(path.clone());
        let p = col.facets(&r).unwrap();
        assert_eq!(p.distinct_total, 4);
        assert_eq!(
            p.buckets[0],
            FacetBucket {
                value: "Straße".into(),
                count: 2
            }
        );
        r.prefix = Some("strass".into());
        r.prefix_case = CaseSensitivity::Insensitive;
        assert_eq!(col.facets(&r).unwrap().distinct_total, 2);
        r.prefix = Some("Str".into());
        r.prefix_case = CaseSensitivity::Sensitive;
        assert_eq!(col.facets(&r).unwrap().distinct_total, 1);
        r.prefix = Some(String::new());
        assert_eq!(col.facets(&r).unwrap().distinct_total, 3);
        r.prefix = None;
        r.include_null = true;
        r.order = FacetOrder::KeyAsc;
        let p = col.facets(&r).unwrap();
        assert_eq!(p.distinct_total, 5);
        assert_eq!(p.buckets[0].value, Value::Null);
        r.order = FacetOrder::KeyDesc;
        r.limit = 0;
        assert!(col.facets(&r).unwrap().truncated);
        r.offset = u64::MAX;
        assert!(!col.facets(&r).unwrap().truncated);
        let mut query = Query::parse("unseen.sub = 3 SORT BY items[*]").unwrap();
        query.limit = Some(0);
        query.offset = 100;
        r.query = Some(&query);
        r.offset = 0;
        r.limit = 10;
        assert_eq!(col.facets(&r).unwrap().distinct_total, 2);
        col.indexes[0].info.covered_segments = 0;
        assert!(matches!(col.facets(&r), Err(Error::InvalidPredicate(_))));
        r.path = "missing".parse().unwrap();
        assert!(matches!(col.facets(&r), Err(Error::InvalidPredicate(_))));
    }
}

#[test]
fn relation_prefix_matches_colon_ids_and_qualified_names() {
    let rows = [
        Value::Object(
            [(
                "ref".into(),
                Value::Relation {
                    collection: "books".into(),
                    id: "urn:isbn:123".into(),
                },
            )]
            .into(),
        ),
        Value::Object(
            [(
                "ref".into(),
                Value::Relation {
                    collection: "agents".into(),
                    id: "urn:org:99".into(),
                },
            )]
            .into(),
        ),
        Value::Object([("ref".into(), Value::Id("urn:doc:7".into()))].into()),
        Value::Object([("ref".into(), Value::Url("urn:url:1".into()))].into()),
        Value::Object([("ref".into(), Value::Email("urn:mail@example.org".into()))].into()),
        Value::Object([("ref".into(), Value::File("urn:file.txt".into()))].into()),
        Value::Object([("ref".into(), Value::Directory("urn:dir".into()))].into()),
        Value::Object([("ref".into(), Value::String("urn:plain".into()))].into()),
    ];
    let settings = Settings {
        fields: vec!["ref".parse().unwrap()],
        auto_fts: false,
        ..Default::default()
    };
    let col = Collection::build_segmented(&rows, settings.clone(), 2).unwrap();
    for (prefix, case, expected) in [
        ("urn:", CaseSensitivity::Sensitive, 8),
        ("URN:", CaseSensitivity::Insensitive, 8),
        ("books:urn:", CaseSensitivity::Sensitive, 1),
        ("BOOKS:URN:", CaseSensitivity::Insensitive, 1),
        ("urn:isbn", CaseSensitivity::Sensitive, 1),
        ("urn:url:", CaseSensitivity::Sensitive, 1),
        ("URN:MAIL@", CaseSensitivity::Insensitive, 1),
        ("urn:file", CaseSensitivity::Sensitive, 1),
        ("URN:DIR", CaseSensitivity::Insensitive, 1),
    ] {
        let mut req = FacetRequest::new("ref".parse().unwrap());
        req.prefix = Some(prefix.into());
        req.prefix_case = case;
        assert_eq!(
            col.facets(&req).unwrap().distinct_total,
            expected,
            "prefix={prefix} case={case:?}"
        );
    }
    let page = col
        .facets(&FacetRequest::new("ref".parse().unwrap()))
        .unwrap();
    let values: Vec<_> = page.buckets.iter().map(|b| &b.value).collect();
    assert!(values.contains(&&Value::Url("urn:url:1".into())));
    assert!(values.contains(&&Value::Email("urn:mail@example.org".into())));
    assert!(values.contains(&&Value::File("urn:file.txt".into())));
    assert!(values.contains(&&Value::Directory("urn:dir".into())));
}

#[test]
fn scoped_forward_facets_match_posting_counts_and_order() {
    let rows: Vec<_> = (0..768)
        .map(|i| {
            let key = Value::String(format!("Prefix{i}").into());
            let rel = Value::Relation {
                collection: if i % 2 == 0 {
                    "books".into()
                } else {
                    "agents".into()
                },
                id: format!("prefix{}", i % 41).into(),
            };
            let value = match i % 5 {
                0 => Value::Null,
                1 => rel,
                2 => Value::Array(vec![key.clone(), key, rel]),
                3 => Value::Object(Default::default()),
                _ => key,
            };
            // Spread every selective query over both segment-local relation dictionaries.
            let rank = (i % 384) * 2 + i / 384;
            let mut fields = std::collections::BTreeMap::from([(
                "n".into(),
                Value::Number(rank.to_string().into()),
            )]);
            if i % 17 != 0 {
                fields.insert("v".into(), value);
            }
            Value::Object(fields)
        })
        .collect();
    let path: Path = "v".parse().unwrap();
    let settings = Settings {
        fields: vec![path.clone(), "n".parse().unwrap()],
        auto_fts: false,
        ..Default::default()
    };
    let flat = Collection::build_segmented(&rows, settings.clone(), 384).unwrap();
    // Single-row segments force posting counts even when the larger segments use forward keys.
    let postings = Collection::build_segmented(&rows, settings, 1).unwrap();
    for hits in [5, 20, 200] {
        let q = Query::parse(&format!("n < {hits}")).unwrap();
        for order in [
            FacetOrder::CountDesc,
            FacetOrder::KeyAsc,
            FacetOrder::KeyDesc,
        ] {
            for include_null in [false, true] {
                for prefix in [None, Some("Pre"), Some("BOOKS:pre")] {
                    for case in [CaseSensitivity::Insensitive, CaseSensitivity::Sensitive] {
                        let mut req = FacetRequest::new(path.clone());
                        req.query = Some(&q);
                        req.order = order;
                        req.include_null = include_null;
                        req.prefix = prefix.map(Into::into);
                        req.prefix_case = case;
                        req.offset = 1;
                        req.limit = 10;
                        assert_eq!(flat.facets(&req).unwrap(), postings.facets(&req).unwrap());
                    }
                }
            }
        }
    }
}

/// Verify KnownField exposes observed scalar/container/domain types, relation targets, and Serialize.
#[test]
fn known_fields_report_observed_types_relations_and_serialize() {
    let rows = [
        Value::Object(
            [
                ("title".into(), Value::String("Faust".into())),
                ("year".into(), Value::Number("1808".into())),
                (
                    "tags".into(),
                    Value::Array(vec![Value::String("drama".into())]),
                ),
                (
                    "author".into(),
                    Value::Relation {
                        collection: "agents".into(),
                        id: "goethe".into(),
                    },
                ),
                ("note".into(), Value::Null),
            ]
            .into(),
        ),
        Value::Object(
            [
                ("title".into(), Value::Null),
                ("note".into(), Value::Bool(true)),
                (
                    "author".into(),
                    Value::Relation {
                        collection: "people".into(),
                        id: "schiller".into(),
                    },
                ),
            ]
            .into(),
        ),
    ];
    let col = Collection::build(
        &rows,
        Settings::new()
            .parse_field("title")
            .unwrap()
            .parse_field("author")
            .unwrap(),
    )
    .unwrap();
    let fields = col.known_fields();
    let find = |name: &str| {
        fields
            .iter()
            .find(|f| f.path.to_string() == name)
            .expect(name)
    };
    assert_eq!(
        find("title").observed_types,
        ObservedTypes::STRING.union(ObservedTypes::NULL)
    );
    assert!(find("title").indexed);
    assert_eq!(find("year").observed_types, ObservedTypes::NUMBER);
    assert!(!find("year").indexed);
    assert_eq!(
        find("tags").observed_types,
        ObservedTypes::ARRAY.union(ObservedTypes::STRING)
    );
    assert!(find("tags").is_multivalued);
    assert_eq!(
        find("note").observed_types,
        ObservedTypes::NULL.union(ObservedTypes::BOOL)
    );
    assert_eq!(find("author").observed_types, ObservedTypes::RELATION);
    assert_eq!(find("author").relation_targets, vec!["agents", "people"]);
    let serialized = serde_json::to_value(&fields).unwrap();
    assert_eq!(serialized[0]["path"], "author");
    assert_eq!(serialized[0]["observed_types"], json!(["relation"]));
}
