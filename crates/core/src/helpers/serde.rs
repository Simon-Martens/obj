//! Adapt Serde's data model to shallow, borrowed visits. Serde owns the
//! lifetime of each field, so references never escape a visitor call.
use std::fmt;
use std::io::{Cursor, Write};
use std::ops::ControlFlow::{self, Break, Continue};

use crate::{Error, Event, Record, Visitor};
use serde::{Serialize, Serializer, ser::*};

/// Keeps the original visitor error while Serde drives the reader.
#[derive(Debug)]
struct AdapterError(Option<Box<Error>>);

const _: () = assert!(size_of::<AdapterError>() == size_of::<usize>());

impl AdapterError {
    // A normal early stop carries no error payload.
    const STOP: Self = Self(None);

    fn message(message: impl Into<String>) -> Self {
        Self::from(Error::Reader(message.into()))
    }
}

type AdapterResult<T = ()> = Result<T, AdapterError>;

impl fmt::Display for AdapterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            None => f.write_str("visitor stopped"),
            Some(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for AdapterError {}

impl serde::ser::Error for AdapterError {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self::message(message.to_string())
    }
}

impl From<Error> for AdapterError {
    #[cold]
    fn from(error: Error) -> Self {
        Self(Some(Box::new(error)))
    }
}

#[inline]
fn send(emit: &mut Visitor<'_>, event: Event<'_>) -> AdapterResult {
    visitor_result(emit(event)?)
}

#[inline]
fn visitor_result(flow: ControlFlow<()>) -> AdapterResult {
    match flow {
        Continue(()) => Ok(()),
        Break(()) => Err(AdapterError::STOP),
    }
}

#[inline]
fn finish_read(result: AdapterResult) -> Result<(), Error> {
    match result {
        Ok(()) | Err(AdapterError(None)) => Ok(()),
        Err(AdapterError(Some(error))) => Err(*error),
    }
}

impl<T: Serialize + ?Sized> Record for T {
    #[inline]
    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
        finish_read(self.serialize(Reader {
            root: self,
            emit,
            variant_body: false,
        }))
    }
}

/// Serde describes enum payloads through multiple callbacks. Replay only the
/// selected variant's body when a consumer descends into that field.
struct Variant<'a, T: ?Sized>(&'a T);

impl<T: Serialize + ?Sized> Record for Variant<'_, T> {
    #[inline]
    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
        finish_read(self.0.serialize(Reader {
            root: self.0,
            emit,
            variant_body: true,
        }))
    }
}

/// Emit the current level. Descendants are serialized only when visited.
struct Reader<'a, 'v, T: ?Sized> {
    root: &'a T,
    emit: &'a mut Visitor<'v>,
    variant_body: bool,
}

/// Map keys and values may arrive separately. serialize_entry borrows both.
struct Compound<'a, 'v> {
    emit: &'a mut Visitor<'v>,
    pending: Option<String>,
    mode: Mode,
}
#[derive(PartialEq, Eq)]
enum Mode {
    Children,
    Skip,
    Decimal,
}

macro_rules! integers {
    ($($method:ident: $ty:ty),*) => {
        $(
            fn $method(self, value: $ty) -> AdapterResult {
                self.number(format_args!("{value}"))
            }
        )*
    };
}

impl<'a, 'v, T: Serialize + ?Sized> Reader<'a, 'v, T> {
    fn compound(self, event: Event<'_>, mode: Mode) -> AdapterResult<Compound<'a, 'v>> {
        send(self.emit, event)?;
        Ok(Compound {
            emit: self.emit,
            pending: None,
            mode,
        })
    }

    fn variant(self, name: &str, body: Event<'_>) -> AdapterResult<Compound<'a, 'v>> {
        if self.variant_body {
            return self.compound(body, Mode::Children);
        }
        send(self.emit, Event::Object)?;
        send(self.emit, Event::Field(name, &Variant(self.root)))?;
        Ok(Compound {
            emit: self.emit,
            pending: None,
            mode: Mode::Skip,
        })
    }

    fn number(self, value: fmt::Arguments<'_>) -> AdapterResult {
        // Decimal integers through u128/i128 and shortest round-trip float
        // spellings all fit in this stack buffer.
        let mut bytes = [0; 48];
        let mut out = Cursor::new(&mut bytes[..]);
        out.write_fmt(value).map_err(Error::from)?;
        let len = out.position() as usize;
        send(
            self.emit,
            Event::Number(std::str::from_utf8(&bytes[..len]).expect("number is ASCII")),
        )
    }

    fn float(self, value: impl fmt::Debug, finite: bool) -> AdapterResult {
        if !finite {
            return Err(AdapterError::message("non-finite numeric value"));
        }
        self.number(format_args!("{value:?}"))
    }
}

impl<'a, 'v, T: Serialize + ?Sized> Serializer for Reader<'a, 'v, T> {
    type Ok = ();
    type Error = AdapterError;
    type SerializeSeq = Compound<'a, 'v>;
    type SerializeTuple = Compound<'a, 'v>;
    type SerializeTupleStruct = Compound<'a, 'v>;
    type SerializeTupleVariant = Compound<'a, 'v>;
    type SerializeMap = Compound<'a, 'v>;
    type SerializeStruct = Compound<'a, 'v>;
    type SerializeStructVariant = Compound<'a, 'v>;
    integers!(
        serialize_i8:i8, serialize_i16:i16, serialize_i32:i32, serialize_i64:i64,
        serialize_i128:i128, serialize_u8:u8, serialize_u16:u16, serialize_u32:u32,
        serialize_u64:u64, serialize_u128:u128
    );
    fn serialize_f32(self, v: f32) -> AdapterResult {
        self.float(v, v.is_finite())
    }

    fn serialize_f64(self, v: f64) -> AdapterResult {
        self.float(v, v.is_finite())
    }

    fn serialize_bool(self, v: bool) -> AdapterResult {
        send(self.emit, Event::Bool(v))
    }

    fn serialize_str(self, v: &str) -> AdapterResult {
        send(self.emit, Event::Text(v))
    }

    fn serialize_char(self, v: char) -> AdapterResult {
        self.serialize_str(v.encode_utf8(&mut [0; 4]))
    }

    fn serialize_bytes(self, v: &[u8]) -> AdapterResult {
        send(self.emit, Event::Array)?;
        for byte in v {
            send(self.emit, Event::Element(byte))?;
        }
        Ok(())
    }

    fn serialize_unit(self) -> AdapterResult {
        send(self.emit, Event::Null)
    }

    fn serialize_unit_struct(self, _: &'static str) -> AdapterResult {
        self.serialize_unit()
    }

    fn serialize_none(self) -> AdapterResult {
        self.serialize_unit()
    }

    fn serialize_some<U: Serialize + ?Sized>(self, v: &U) -> AdapterResult {
        v.serialize(Reader {
            root: v,
            emit: self.emit,
            variant_body: false,
        })
    }

    fn serialize_newtype_struct<U: Serialize + ?Sized>(
        self,
        _: &'static str,
        value: &U,
    ) -> AdapterResult {
        self.serialize_some(value)
    }

    fn serialize_unit_variant(self, _: &'static str, _: u32, v: &'static str) -> AdapterResult {
        self.serialize_str(v)
    }

    fn serialize_newtype_variant<U: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        k: &'static str,
        v: &U,
    ) -> AdapterResult {
        send(self.emit, Event::Object)?;
        send(self.emit, Event::Field(k, &v))
    }

    fn serialize_seq(self, _: Option<usize>) -> AdapterResult<Self::SerializeSeq> {
        self.compound(Event::Array, Mode::Children)
    }

    fn serialize_tuple(self, _: usize) -> AdapterResult<Self::SerializeTuple> {
        self.serialize_seq(None)
    }

    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> AdapterResult<Self::SerializeTupleStruct> {
        self.serialize_seq(None)
    }

    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        k: &'static str,
        _: usize,
    ) -> AdapterResult<Self::SerializeTupleVariant> {
        self.variant(k, Event::Array)
    }

    fn serialize_map(self, _: Option<usize>) -> AdapterResult<Self::SerializeMap> {
        self.compound(Event::Object, Mode::Children)
    }

    fn serialize_struct(
        self,
        name: &'static str,
        _: usize,
    ) -> AdapterResult<Self::SerializeStruct> {
        if name == "$serde_json::private::Number" {
            return Ok(Compound {
                emit: self.emit,
                pending: None,
                mode: Mode::Decimal,
            });
        }
        self.serialize_map(None)
    }

    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        k: &'static str,
        _: usize,
    ) -> AdapterResult<Self::SerializeStructVariant> {
        self.variant(k, Event::Object)
    }
}

macro_rules! sequence {
    ($trait:ident, $method:ident) => {
        impl $trait for Compound<'_, '_> {
            type Ok = ();
            type Error = AdapterError;
            fn $method<T: Serialize + ?Sized>(&mut self, v: &T) -> AdapterResult {
                if self.mode == Mode::Children {
                    send(self.emit, Event::Element(&v))?;
                }
                Ok(())
            }
            fn end(self) -> AdapterResult {
                Ok(())
            }
        }
    };
}
sequence!(SerializeSeq, serialize_element);
sequence!(SerializeTuple, serialize_element);
sequence!(SerializeTupleStruct, serialize_field);
sequence!(SerializeTupleVariant, serialize_field);

#[inline]
fn map_key<T: Serialize + ?Sized>(
    key: &T,
    mut emit: impl FnMut(&str) -> Result<ControlFlow<()>, Error>,
) -> AdapterResult {
    let mut flow = Continue(());
    key.read(&mut |event| {
        let name = match event {
            Event::Text(text) | Event::Number(text) => text,
            Event::Bool(true) => "true",
            Event::Bool(false) => "false",
            _ => {
                return Err(Error::Reader(
                    "map key must be scalar text, boolean or number".into(),
                ));
            }
        };
        flow = emit(name)?;
        Ok(Continue(()))
    })?;
    visitor_result(flow)
}

impl SerializeMap for Compound<'_, '_> {
    type Ok = ();
    type Error = AdapterError;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> AdapterResult {
        map_key(key, |name| {
            self.pending = Some(name.to_owned());
            Ok(Continue(()))
        })
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, v: &T) -> AdapterResult {
        let k = self
            .pending
            .take()
            .ok_or_else(|| AdapterError::message("map value without key"))?;
        send(self.emit, Event::Field(&k, &v))
    }

    fn serialize_entry<K: Serialize + ?Sized, V: Serialize + ?Sized>(
        &mut self,
        k: &K,
        v: &V,
    ) -> AdapterResult {
        map_key(k, |name| (self.emit)(Event::Field(name, &v)))
    }

    fn end(self) -> AdapterResult {
        if self.pending.is_some() {
            return Err(AdapterError::message("map key without value"));
        }
        Ok(())
    }
}

impl SerializeStruct for Compound<'_, '_> {
    type Ok = ();
    type Error = AdapterError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, k: &'static str, v: &T) -> AdapterResult {
        if self.mode == Mode::Decimal {
            let mut flow = Continue(());
            v.read(&mut |event| {
                let Event::Text(number) = event else {
                    return Err(Error::Reader("invalid decimal token".into()));
                };
                flow = (self.emit)(Event::Number(number))?;
                Ok(Continue(()))
            })?;
            return visitor_result(flow);
        }
        send(self.emit, Event::Field(k, &v))
    }

    fn end(self) -> AdapterResult {
        Ok(())
    }
}

impl SerializeStructVariant for Compound<'_, '_> {
    type Ok = ();
    type Error = AdapterError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, k: &'static str, v: &T) -> AdapterResult {
        if self.mode == Mode::Children {
            send(self.emit, Event::Field(k, &v))?;
        }
        Ok(())
    }

    fn end(self) -> AdapterResult {
        Ok(())
    }
}
