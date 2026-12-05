//! Direct zero-DOM `serde::Serialize` adapter for borrowed [`Record`](crate::Record)s.

use std::ops::ControlFlow::{Break, Continue};

use serde::ser::{Error as SerError, Serialize, SerializeMap, SerializeSeq, Serializer};

use crate::{Error, Event, Record, model};

/// Borrowed Serde adapter that streams a [`Record`] directly.
///
/// Mirrors [`SerializableValue`](crate::SerializableValue) scalar and relation encoding while
/// preserving source field order and avoiding intermediate DOM allocations.
#[derive(Clone, Copy)]
pub struct SerializableRecord<'a>(pub &'a dyn Record);

impl Serialize for SerializableRecord<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SerializableRecordAt {
            record: self.0,
            depth: 0,
        }
        .serialize(serializer)
    }
}

/// Depth-tracked internal serializer so nested records respect `DEPTH_MAX`.
struct SerializableRecordAt<'a> {
    record: &'a dyn Record,
    depth: usize,
}

/// Container or scalar result owned by the active serializer.
enum SerState<S: Serializer> {
    Init(S),
    Seq(S::SerializeSeq),
    Map(S::SerializeMap),
    Done(Result<S::Ok, S::Error>),
    /// Transient placeholder while moving `Serializer` out of `Init`.
    Transition,
}

fn initial<S: Serializer>(s: S, event: Event<'_>) -> Result<SerState<S>, S::Error> {
    let scalar = match event {
        Event::Array => return s.serialize_seq(None).map(SerState::Seq),
        Event::Object => return s.serialize_map(None).map(SerState::Map),
        Event::Null => s.serialize_unit(),
        Event::Bool(v) => s.serialize_bool(v),
        Event::Number(n) => {
            if !super::json::is_valid_json_number(n) {
                return Err(S::Error::custom("invalid number"));
            }
            model::serialize_number(n, s)
        }
        Event::Text(t)
        | Event::Id(t)
        | Event::Url(t)
        | Event::Email(t)
        | Event::File(t)
        | Event::Directory(t) => s.serialize_str(t),
        Event::Relation { collection, id } => {
            let mut map = s.serialize_map(Some(2))?;
            map.serialize_entry("collection", collection)?;
            map.serialize_entry("id", id)?;
            map.end()
        }
        Event::Field(..) | Event::Element(_) => return Err(S::Error::custom("unexpected child")),
        Event::Date(_) | Event::Time(_) | Event::Datetime(_) | Event::Ip(_) => {
            s.serialize_str(&event.domain_text().expect("domain event"))
        }
    };
    scalar.map(|ok| SerState::Done(Ok(ok)))
}
impl Serialize for SerializableRecordAt<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.depth > model::record::DEPTH_MAX {
            return Err(S::Error::custom(Error::DepthLimit));
        }
        let mut state = SerState::Init(serializer);
        let read = self.record.read(&mut |event| {
            let next = match std::mem::replace(&mut state, SerState::Transition) {
                SerState::Init(s) => initial(s, event),
                SerState::Map(mut map) => match event {
                    Event::Field(key, record) => map
                        .serialize_entry(
                            key,
                            &SerializableRecordAt {
                                record,
                                depth: self.depth + 1,
                            },
                        )
                        .map(|()| SerState::Map(map)),
                    _ => Err(S::Error::custom("unexpected event inside object")),
                },
                SerState::Seq(mut seq) => match event {
                    Event::Element(record) => seq
                        .serialize_element(&SerializableRecordAt {
                            record,
                            depth: self.depth + 1,
                        })
                        .map(|()| SerState::Seq(seq)),
                    _ => Err(S::Error::custom("unexpected event inside array")),
                },
                _ => Err(S::Error::custom("unexpected trailing record event")),
            };
            match next {
                Ok(next) => {
                    state = next;
                    Ok(Continue(()))
                }
                Err(err) => {
                    state = SerState::Done(Err(err));
                    Ok(Break(()))
                }
            }
        });
        if let SerState::Done(Err(err)) = state {
            return Err(err);
        }
        read.map_err(S::Error::custom)?;
        match state {
            SerState::Done(result) => result,
            SerState::Map(map) => map.end(),
            SerState::Seq(seq) => seq.end(),
            _ => Err(S::Error::custom("missing record value")),
        }
    }
}
