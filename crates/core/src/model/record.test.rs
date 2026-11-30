use super::*;
use crate::{
    CaseSensitivity, Collection, Comparison, Literal, Path, Query, Settings, Sort, SortDirection,
    Term,
};
use serde::Serialize;
use std::{convert::Infallible, ptr};

#[derive(Serialize)]
struct Entry<'a> {
    label: &'a str,
    year: i32,
    tags: &'a [&'a str],
}

fn path(key: &str) -> Path {
    Path(vec![PathStep::Key(key.into())])
}

fn query_label(label: &str) -> Query<'_> {
    Query {
        terms: vec![Term::Predicate {
            path: path("label"),
            comparison: Comparison::Eq,
            quantifier: crate::Quantifier::Any,
            operand: crate::Operand::Literal(label.into()),
        }],
        ..Query::default()
    }
}

#[test]
fn serde_adapter_preserves_serializer_and_visitor_errors() {
    struct FailingRow;
    impl Serialize for FailingRow {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("missing row data"))
        }
    }

    assert_eq!(
        FailingRow.read(&mut |_| Ok(())),
        Err(Error::Reader("missing row data".into()))
    );
    assert_eq!(
        42.read(&mut |_| Err(Error::DepthLimit)),
        Err(Error::DepthLimit)
    );
}

#[test]
fn serde_struct_lends_its_original_text_and_returns_the_original_record() {
    let name = String::from("Goethe");
    let rows = [Entry {
        label: &name,
        year: 1808,
        tags: &["ger", "de"],
    }];
    path("label")
        .visit(&rows[0], |value| {
            value.read(&mut |event| {
                let Event::Text(s) = event else {
                    panic!("expected borrowed text")
                };
                assert!(ptr::eq(s, name.as_str()));
                Ok(())
            })
        })
        .unwrap();
    for indexed in [false, true] {
        let tags = Path(vec![PathStep::Key("tags".into()), PathStep::Each]);
        let settings = Settings {
            fields: if indexed {
                vec![path("label"), path("year"), tags.clone()]
            } else {
                vec![]
            },
            auto_fts: indexed,
        };
        let collection = Collection::build(&rows, settings).unwrap();
        let mut query = query_label(&name);
        query.terms.extend([
            Term::Predicate {
                path: path("year"),
                comparison: Comparison::Eq,
                quantifier: crate::Quantifier::Any,
                operand: crate::Operand::Literal(1808.into()),
            },
            Term::Predicate {
                path: tags,
                comparison: Comparison::Eq,
                quantifier: crate::Quantifier::Any,
                operand: crate::Operand::Literal("ger".into()),
            },
            Term::Fts {
                needle: "1808".into(),
                case: CaseSensitivity::Sensitive,
            },
        ]);
        let result = collection
            .execute(&query, |hit| {
                assert!(ptr::eq(hit.record, &rows[0]));
                Ok::<_, Infallible>(())
            })
            .unwrap();
        assert_eq!(result.emitted, 1);
    }
}

/// Example loader over a predecoded byte buffer, without Serde.
struct Line<'a>(&'a str);
impl Record for Line<'_> {
    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
        emit(Event::Object)?;
        emit(Event::Field("label", &self.0))
    }
}

#[test]
fn custom_loader_keeps_long_sort_keys_and_hits_in_the_source() {
    let prefix = "é".repeat(60);
    let labels = [
        format!("{prefix}b"),
        format!("{prefix}a"),
        format!("{prefix}b"),
    ];
    let rows = labels.each_ref().map(|s| Line(s));
    let query = Query {
        sort: Some(Sort {
            path: path("label"),
            direction: SortDirection::Ascending,
        }),
        ..Query::default()
    };
    for fields in [vec![], vec![path("label")]] {
        let collection = Collection::build(
            &rows,
            Settings {
                fields,
                auto_fts: true,
            },
        )
        .unwrap();
        let mut ordinals = Vec::new();
        collection
            .execute(&query, |hit| {
                assert!(ptr::eq(hit.record, &rows[hit.ordinal as usize]));
                ordinals.push(hit.ordinal);
                Ok::<_, ()>(())
            })
            .unwrap();
        assert_eq!(ordinals, [1, 0, 2]);
    }
}

#[derive(Serialize)]
enum Variant {
    Unit,
    New(i64),
    Tuple(bool, u32),
    Struct { name: String },
}

#[test]
fn serde_options_enums_maps_and_precise_numbers_have_their_expected_shape() {
    let values = [
        Variant::Unit,
        Variant::New(-9),
        Variant::Tuple(true, 3),
        Variant::Struct {
            name: "field".into(),
        },
    ];
    for value in values {
        let ordinary = serde_json::to_value(&value).unwrap();
        assert_eq!(
            Literal::from_record(&value).unwrap(),
            Literal::from_record(&ordinary).unwrap()
        );
    }
    assert_eq!(
        Literal::from_record(&Option::<u32>::None).unwrap(),
        Literal::Null
    );
    assert_eq!(
        Literal::from_record(&Some(u128::MAX)).unwrap(),
        u128::MAX.into()
    );
    let precise: serde_json::Value = serde_json::from_str("1.234567890123456789e300").unwrap();
    assert_eq!(
        Literal::from_record(&precise).unwrap(),
        Literal::Number("1.234567890123456789e+300".into())
    );
    assert!(Literal::from_record(&f64::NAN).is_err());
}

#[test]
fn deep_visits_return_a_reader_error() {
    let mut value = serde_json::Value::Null;
    for _ in 0..=DEPTH_MAX {
        value = serde_json::Value::Array(vec![value]);
    }
    assert!(matches!(
        Collection::build(&[value], Settings::default()),
        Err(Error::DepthLimit)
    ));
}

#[test]
fn single_threaded_serde_records_can_be_built_and_queried() {
    let rows = [std::cell::Cell::new(1808)];
    let (collection, report) = Collection::build_serial_with_diagnostics(
        &rows,
        Settings {
            fields: vec![Path::default()],
            auto_fts: true,
        },
    )
    .unwrap();
    let query = Query {
        terms: vec![Term::Predicate {
            path: Path::default(),
            comparison: Comparison::Eq,
            quantifier: crate::Quantifier::Any,
            operand: crate::Operand::Literal(1808.into()),
        }],
        ..Query::default()
    };
    assert_eq!(report.workers, 1);
    let summary = collection
        .execute(&query, |hit| {
            assert!(ptr::eq(hit.record, &rows[0]));
            Ok::<_, ()>(())
        })
        .unwrap();
    assert_eq!(summary.total, 1);
}

#[test]
fn an_external_buffer_reader_preserves_original_row_handles() {
    let buffer = String::from("GoetheSchiller");
    let offsets = [0..6, 6..14];
    let read = |range: &std::ops::Range<usize>, emit: &mut Visitor<'_>| {
        emit(Event::Object)?;
        emit(Event::Field("label", &&buffer[range.clone()]))
    };
    let source = crate::Records::with_reader(&offsets, &read);
    let (collection, diagnostics) = Collection::build_with_diagnostics(
        source,
        Settings {
            fields: vec![path("label")],
            auto_fts: true,
        },
    )
    .unwrap();
    let result = collection
        .execute(&query_label("Schiller"), |hit| {
            assert!(std::ptr::eq(hit.record, &offsets[1]));
            Ok::<_, ()>(())
        })
        .unwrap();
    assert_eq!(result.total, 1);
    assert_eq!(diagnostics.records, 2);
}

#[test]
fn serde_map_with_a_dangling_key_reports_a_reader_error() {
    use serde::ser::SerializeMap;

    /// Emits a map key and finishes the map before providing its value.
    struct IncompleteMap;

    impl serde::Serialize for IncompleteMap {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(1))?;
            map.serialize_key("dangling")?;
            map.end()
        }
    }

    assert_eq!(
        crate::Literal::from_record(&IncompleteMap),
        Err(crate::Error::Reader("map key without value".into()))
    );
}
