use super::*;
use crate::{
    CaseSensitivity, Collection, Comparison, Literal, Path, Query, Settings, Sort, SortDirection,
    Term,
};
use serde::Serialize;
use std::{cell::Cell, ptr};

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
            path: path("label").into(),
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
        FailingRow.read(&mut |_| Ok(Continue(()))),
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
                Ok(Break(()))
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
            ..Default::default()
        };
        let collection = Collection::build(&rows, settings).unwrap();
        let mut query = query_label(&name);
        query.terms.extend([
            Term::Predicate {
                path: path("year").into(),
                comparison: Comparison::Eq,
                quantifier: crate::Quantifier::Any,
                operand: crate::Operand::Literal(1808.into()),
            },
            Term::Predicate {
                path: tags.into(),
                comparison: Comparison::Eq,
                quantifier: crate::Quantifier::Any,
                operand: crate::Operand::Literal("ger".into()),
            },
            Term::Fts {
                index: None,
                needle: "1808".into(),
                case: CaseSensitivity::Sensitive,
            },
        ]);
        let result = collection
            .query(&query)
            .for_each(|hit| {
                assert!(ptr::eq(hit.record, &rows[0]));
            })
            .unwrap();
        assert_eq!(result.emitted, 1);
    }
}

/// Example loader over a predecoded byte buffer, without Serde.
struct Line<'a>(&'a str);
impl Record for Line<'_> {
    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
        if emit(Event::Object)?.is_break() {
            return Ok(());
        }
        emit(Event::Field("label", &self.0)).map(|_| ())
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
        sort: vec![Sort {
            collation: None,
            path: path("label").into(),
            direction: SortDirection::Ascending,
        }],
        ..Query::default()
    };
    for fields in [vec![], vec![path("label")]] {
        let collection = Collection::build(
            &rows,
            Settings {
                fields,
                auto_fts: true,
                ..Default::default()
            },
        )
        .unwrap();
        let mut ordinals = Vec::new();
        collection
            .query(&query)
            .for_each(|hit| {
                assert!(ptr::eq(hit.record, &rows[hit.ordinal as usize]));
                ordinals.push(hit.ordinal);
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
            ..Default::default()
        },
    )
    .unwrap();
    let query = Query {
        terms: vec![Term::Predicate {
            path: Path::default().into(),
            comparison: Comparison::Eq,
            quantifier: crate::Quantifier::Any,
            operand: crate::Operand::Literal(1808.into()),
        }],
        ..Query::default()
    };
    assert_eq!(report.workers, 1);
    let summary = collection
        .query(&query)
        .for_each(|hit| {
            assert!(ptr::eq(hit.record, &rows[0]));
        })
        .unwrap();
    assert_eq!(summary.total, 1);
}

#[test]
fn an_external_buffer_reader_preserves_original_row_handles() {
    let buffer = String::from("GoetheSchiller");
    let offsets = [0..6, 6..14];
    let read = |range: &std::ops::Range<usize>, emit: &mut Visitor<'_>| {
        if emit(Event::Object)?.is_break() {
            return Ok(());
        }
        emit(Event::Field("label", &&buffer[range.clone()])).map(|_| ())
    };
    let source = crate::Records::with_reader(&offsets, &read);
    let (collection, diagnostics) = Collection::build_with_diagnostics(
        source,
        Settings {
            fields: vec![path("label")],
            auto_fts: true,
            ..Default::default()
        },
    )
    .unwrap();
    let result = collection
        .query(&query_label("Schiller"))
        .for_each(|hit| {
            assert!(std::ptr::eq(hit.record, &offsets[1]));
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

/// Count shallow events to verify precisely where a consumer returns control to its reader.
pub(crate) struct CountedRecord<'a> {
    record: &'a dyn Record,
    events: Cell<usize>,
}

impl<'a> CountedRecord<'a> {
    pub(crate) fn new(record: &'a dyn Record) -> Self {
        Self {
            record,
            events: Cell::new(0),
        }
    }

    pub(crate) fn as_field<'b>(&'b self, name: &'b str) -> impl Record + 'b {
        /// Exposes the counted child to paths and ingestion through its parent object.
        struct Field<'a>(&'a str, &'a dyn Record);

        impl Record for Field<'_> {
            fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
                if emit(Event::Object)?.is_break() {
                    return Ok(());
                }
                emit(Event::Field(self.0, self.1)).map(|_| ())
            }
        }

        Field(name, self)
    }

    pub(crate) fn events(&self) -> usize {
        self.events.get()
    }
}

impl Record for CountedRecord<'_> {
    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
        self.record.read(&mut |event| {
            self.events.set(self.events.get() + 1);
            emit(event)
        })
    }
}

#[test]
fn selecting_a_unique_field_or_fixed_index_stops_its_container() {
    let object = serde_json::json!({"a":1,"b":2,"c":3});
    let array = [1, 2, 3];
    for (record, path) in [
        (&object as &dyn Record, path("a")),
        (&array, Path(vec![PathStep::Index(0)])),
    ] {
        let counted = CountedRecord::new(record);
        let mut selected = Vec::new();
        path.visit(&counted, |child| {
            selected.push(Literal::from_record(child)?);
            Ok(())
        })
        .unwrap();
        assert_eq!(selected, [1.into()]);
        assert_eq!(counted.events(), 2);
    }
}

#[test]
fn first_matching_span_stops_the_sequence_and_its_enclosing_map() {
    use crate::query::text::Needle;

    let needle = Needle::new("needle", CaseSensitivity::Sensitive, None).unwrap();
    let array = ["needle", "later"];
    let counted_array = CountedRecord::new(&array);
    let row = counted_array.as_field("a");
    assert!(
        needle
            .matches(&row, &mut crate::TextScratch::default())
            .unwrap()
    );
    assert_eq!(counted_array.events(), 2);

    let map = serde_json::json!({"a": ["needle"], "b": ["later"]});
    let counted_map = CountedRecord::new(&map);
    assert!(
        needle
            .matches(&counted_map, &mut crate::TextScratch::default())
            .unwrap()
    );
    assert_eq!(counted_map.events(), 2);
}

#[test]
fn literal_mismatch_and_nonempty_shape_stop_after_first_child() {
    use crate::model::ScalarKey;

    let array = Literal::Array(vec![1.into(); 100]);
    let object = Literal::Object([("a".into(), 1.into()), ("b".into(), 2.into())].into());
    for (record, mismatch, shape) in [
        (
            &array,
            Literal::Array(vec![2.into(); 100]),
            ScalarKey::NonEmptyArray,
        ),
        (
            &object,
            Literal::Object([("a".into(), 2.into())].into()),
            ScalarKey::NonEmptyObject,
        ),
    ] {
        let counted = CountedRecord::new(record);
        assert_eq!(mismatch.equals(&counted), Ok(false));
        assert_eq!(counted.events(), 2);
        assert_eq!(ScalarKey::from_value(&counted), Ok(shape));
        assert_eq!(counted.events(), 4);
    }
}

#[test]
fn serde_maps_and_sequences_stop_at_the_requested_event() {
    let sequence: Vec<_> = (0..16).collect();
    let map: std::collections::BTreeMap<_, _> = (0..16).map(|number| (number, number)).collect();
    for record in [&sequence as &dyn Record, &map] {
        for stop_after in [1, 2, 6] {
            let counted = CountedRecord::new(record);
            counted
                .read(&mut |_| {
                    Ok(if counted.events() == stop_after {
                        Break(())
                    } else {
                        Continue(())
                    })
                })
                .unwrap();
            assert_eq!(counted.events(), stop_after);
        }
    }
}

#[test]
fn stopping_a_decimal_ends_its_serializer_and_allows_the_parent_to_continue() {
    use serde::ser::SerializeStruct;

    /// A decimal wrapper that must stop before the serializer attempts another field.
    struct Decimal;

    impl Serialize for Decimal {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut fields = serializer.serialize_struct("$serde_json::private::Number", 1)?;
            fields.serialize_field("$serde_json::private::Number", "1.5")?;
            Err(serde::ser::Error::custom("continued past decimal"))
        }
    }

    let mut decimals = 0;
    [Some(Decimal), Some(Decimal)]
        .read(&mut |event| {
            if let Event::Element(child) = event {
                child.read(&mut |event| {
                    assert!(matches!(event, Event::Number("1.5")));
                    decimals += 1;
                    Ok(Break(()))
                })?;
            }
            Ok(Continue(()))
        })
        .unwrap();
    assert_eq!(decimals, 2);
}

#[test]
fn stopping_an_enum_body_is_local_to_its_borrowed_child() {
    let mut children = 0;
    Variant::Tuple(true, 42)
        .read(&mut |event| {
            if let Event::Field("Tuple", child) = event {
                let counted = CountedRecord::new(child);
                counted.read(&mut |_| Ok(Break(())))?;
                assert_eq!(counted.events(), 1);
                children += 1;
            }
            Ok(Continue(()))
        })
        .unwrap();
    assert_eq!(children, 1);
}
