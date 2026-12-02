use super::*;
use crate::{Error, Event, Record, Visitor};

/// Custom shallow reader lending events in their original order.
struct Events<'a>(&'a [Event<'a>]);
impl Record for Events<'_> {
    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
        for &e in self.0 {
            if emit(e)?.is_break() {
                break;
            }
        }
        Ok(())
    }
}
#[test]
fn record_json_encodes_all_scalar_domain_and_container_events() {
    let text = "\"\\\u{8}\u{c}\n\r\t\0\u{1f}München🎭";
    let items = [
        Event::Null,
        Event::Bool(true),
        Event::Bool(false),
        Event::Number("-0"),
        Event::Number("1.20"),
        Event::Number("1e500"),
        Event::Number("1234567890123456789012345678901234567890"),
        Event::Text(text),
        Event::Date(crate::DateKey(0)),
        Event::Time(crate::TimeKey(0)),
        Event::Datetime(crate::DatetimeKey(0)),
        Event::Ip(crate::IpKey::V4(1)),
        Event::Ip(crate::IpKey::V6(1)),
        Event::Id("rec-42"),
        Event::Relation {
            collection: "authors",
            id: "a1",
        },
        Event::Array,
        Event::Object,
    ];
    let leaves: Vec<_> = items
        .iter()
        .map(|e| Events(std::slice::from_ref(e)))
        .collect();
    let mut array = vec![Event::Array];
    array.extend(leaves.iter().map(|v| Event::Element(v)));
    let record = Events(&array);
    let s = record_to_json_string(&record).unwrap();
    let json: serde_json::Value = serde_json::from_str(&s).unwrap();
    assert_eq!(json[7], text);
    assert!(s.contains("-0,1.20,1e500,1234567890123456789012345678901234567890"));
    assert!(s.contains(r#"{"collection":"authors","id":"a1"}"#));
    let opts = JsonOptions {
        relations: RelationJsonMode::IdString,
        ..Default::default()
    };
    assert!(
        record_to_json_string_with(&record, &opts)
            .unwrap()
            .contains(r#""a1",[],{}"#)
    );
    let value = crate::Value::from_record(&record).unwrap();
    assert_eq!(
        serde_json::to_value(SerializableRecord(&record)).unwrap(),
        serde_json::to_value(value.as_serializable()).unwrap()
    );
}
#[test]
fn record_json_preserves_source_object_key_order() {
    let rec = Events(&[
        Event::Object,
        Event::Field("z", &1),
        Event::Field("a", &2),
        Event::Field("m", &3),
    ]);
    let expected = r#"{"z":1,"a":2,"m":3}"#;
    assert_eq!(record_to_json_string(&rec).unwrap(), expected);
    assert_eq!(
        serde_json::to_string(&SerializableRecord(&rec)).unwrap(),
        expected
    );
}
#[test]
fn record_json_pretty_indentation_matches_serde_json() {
    let relation = Events(&[Event::Relation {
        collection: "authors",
        id: "a1",
    }]);
    let nested = serde_json::json!({"a":[{},[],[1,2]]});
    let obj = Events(&[
        Event::Object,
        Event::Field("z", &nested),
        Event::Field("a", &relation),
    ]);
    assert_eq!(
        record_to_json_string_pretty(&obj).unwrap(),
        serde_json::to_string_pretty(&SerializableRecord(&obj)).unwrap()
    );
}
/// Generates a deeply nested array one shallow record at a time.
struct Depth(usize);
impl Record for Depth {
    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
        if self.0 == 0 {
            let _ = emit(Event::Null)?;
        } else if emit(Event::Array)?.is_continue() {
            let _ = emit(Event::Element(&Depth(self.0 - 1)))?;
        }
        Ok(())
    }
}
#[test]
fn record_json_rejects_invalid_numbers_depth_and_malformed_sequences() {
    for n in [
        "", "-", "+1", "01", "-01", ".5", "1.", "1e", "1e+", "NaN", "Infinity", "1 2", "1,2",
    ] {
        assert!(matches!(
            record_to_json_string(&Events(&[Event::Number(n)])),
            Err(Error::Number(crate::NumberError::InvalidToken))
        ));
    }
    for n in ["0", "-0", "0.0", "1e0", "1E+5", "-42.05e-3"] {
        assert_eq!(
            record_to_json_string(&Events(&[Event::Number(n)])).unwrap(),
            n
        );
    }
    for events in [
        &[][..],
        &[Event::Element(&1)],
        &[Event::Field("x", &1)],
        &[Event::Array, Event::Field("x", &1)],
        &[Event::Object, Event::Element(&1)],
        &[Event::Null, Event::Null],
    ] {
        assert!(matches!(
            record_to_json_string(&Events(events)),
            Err(Error::Reader(_))
        ));
        assert!(serde_json::to_string(&SerializableRecord(&Events(events))).is_err());
    }
    assert!(matches!(
        record_to_json_string(&Depth(129)),
        Err(Error::DepthLimit)
    ));
    assert!(serde_json::to_string(&SerializableRecord(&Depth(129))).is_err());
}

#[test]
fn record_json_preserves_broken_pipe_and_stops_early() {
    use std::{cell::Cell, io};
    /// A closed destination.
    struct Closed;
    impl io::Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    /// Reports how many siblings were visited after the first write.
    struct Count(Cell<usize>);
    impl Record for Count {
        fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
            if emit(Event::Array)?.is_continue() {
                for _ in 0..10 {
                    self.0.set(self.0.get() + 1);
                    if emit(Event::Element(&1))?.is_break() {
                        break;
                    }
                }
            }
            Ok(())
        }
    }
    let rec = Count(Cell::new(0));
    assert!(matches!(write_record_json(&rec,&mut Closed),
        Err(JsonExportError::Io(e)) if e.kind()==io::ErrorKind::BrokenPipe));
    assert_eq!(rec.0.get(), 0);
}
