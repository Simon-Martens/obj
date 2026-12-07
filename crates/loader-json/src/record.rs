//! Lend validated JSON spans directly to the core's shallow record visitor.
use crate::{
    layout::Layout,
    types::{Cursor, TypeTrie},
};
use memchr::{memchr, memchr2_iter};
use obj_core::{Error, Event, Record, Visitor};
use sonic_rs::LazyValue;
use std::{borrow::Cow, path::Path};

pub(super) const DEPTH_MAX: usize = 128;

/// Strip RFC 8259 insignificant whitespace around a borrowed JSON value slice.
#[inline]
pub(super) fn trim_json_ws(raw: &str) -> &str {
    raw.trim_matches([' ', '\t', '\n', '\r'])
}

/// A validated JSON record with borrowed scalar spans and lazy compound values.
pub(super) struct SonicRecord<'a> {
    types: Option<&'a TypeTrie>,
    raw: &'a str,
    path: &'a Path,
    escaped: bool,
    layout: &'a Layout,
    children: Vec<LazyValue<'a>>,
    root: Option<LazyValue<'a>>,
}
impl<'a> SonicRecord<'a> {
    pub(super) fn parse(
        path: &'a Path,
        bytes: &'a [u8],
        layout: &'a mut Layout,
        types: Option<&'a TypeTrie>,
    ) -> Result<Self, Error> {
        let raw = trim_json_ws(std::str::from_utf8(bytes).map_err(|e| invalid(path, e))?);
        let escaped = memchr(b'\\', raw.as_bytes()).is_some();
        if escaped {
            validate_unicode_escapes(raw.as_bytes()).map_err(|e| invalid(path, e))?;
        }
        let mut children = Vec::new();
        let root = if raw.starts_with('{') {
            if !layout.apply(raw, escaped, &mut children) {
                layout.prepare(raw, path, &mut children)?;
            }
            None
        } else {
            Some(sonic_rs::from_str::<LazyValue>(raw).map_err(|e| invalid(path, e))?)
        };
        // A quote-aware depth walk is needed only if the total opening delimiters
        // (including quoted ones) could exceed the limit. The document is valid here.
        if raw.len() > DEPTH_MAX * 2
            && memchr2_iter(b'{', b'[', raw.as_bytes())
                .nth(DEPTH_MAX)
                .is_some()
        {
            check_depth(raw.as_bytes())?;
        }
        Ok(Self {
            types,
            raw,
            path,
            escaped,
            layout,
            root,
            children,
        })
    }
    pub(super) fn is_object(&self) -> bool {
        self.raw.starts_with('{')
    }
    pub(super) fn field_raw(&self, name: &str) -> Option<&'a str> {
        self.layout
            .fields
            .iter()
            .find(|f| f.visible && f.name == name)
            .map(|field| &self.raw[field.current.clone()])
    }
    pub(super) fn child_node<'b>(
        &'b self,
        raw: &'b str,
        lazy: Option<&'b LazyValue<'b>>,
    ) -> Node<'b> {
        Node {
            types: self.types.map(TypeTrie::root),
            raw,
            path: self.path,
            escaped: self.escaped,
            lazy,
        }
    }
    pub(super) fn unescaped_raw(&self) -> Option<&str> {
        (!self.escaped && !self.types.is_some_and(|t| t.has_reformatted)).then_some(self.raw)
    }

    /// Share the already verified top-level members between field predicates and text searches.
    pub(super) fn visit_roots(
        &self,
        mut visit: impl FnMut(Option<&str>, Node<'_>) -> Result<std::ops::ControlFlow<()>, Error>,
    ) -> Result<(), Error> {
        let cursor = self.types.map(TypeTrie::root);
        let root = Node {
            types: cursor,
            raw: self.raw,
            path: self.path,
            escaped: self.escaped,
            lazy: self.root.as_ref(),
        };
        if !self.raw.starts_with('{') {
            let _ = visit(None, root)?;
            return Ok(());
        }
        for field in self.layout.fields.iter().filter(|field| field.visible) {
            let child = cursor.and_then(|c| c.key(&field.name));
            if visit(
                Some(&field.name),
                Node {
                    types: child,
                    raw: &self.raw[field.current.clone()],
                    lazy: field.child.map(|i| &self.children[i]),
                    ..root
                },
            )?
            .is_break()
            {
                break;
            }
        }
        Ok(())
    }
}
impl Record for SonicRecord<'_> {
    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
        if self.raw.starts_with('{') && emit(Event::Object)?.is_break() {
            return Ok(());
        }
        self.visit_roots(|key, node| {
            if let Some(key) = key {
                emit(Event::Field(key, &node))
            } else {
                node.read(emit)?;
                Ok(std::ops::ControlFlow::Continue(()))
            }
        })
    }
}
/// A child borrows one complete value from the already validated input.
#[derive(Clone, Copy)]
pub(super) struct Node<'a> {
    pub(super) types: Option<Cursor<'a>>,
    pub(super) raw: &'a str,
    pub(super) path: &'a Path,
    pub(super) escaped: bool,
    pub(super) lazy: Option<&'a LazyValue<'a>>,
}

pub(super) fn decoded<'a>(
    token: &'a str,
    path: &Path,
    escaped: bool,
) -> Result<Cow<'a, str>, Error> {
    if escaped && memchr(b'\\', token.as_bytes()).is_some() {
        sonic_rs::from_str::<String>(token)
            .map(Cow::Owned)
            .map_err(|e| invalid(path, e))
    } else {
        Ok(Cow::Borrowed(&token[1..token.len() - 1]))
    }
}

// Nested object slots are short lived. Stable order within identical names retains
// the last value, including names with equivalent Unicode escape spellings.
fn object(
    value: &LazyValue,
    path: &Path,
    escaped: bool,
    types: Option<Cursor<'_>>,
    emit: &mut Visitor<'_>,
) -> Result<(), Error> {
    let mut fields = value
        .clone()
        .into_object_iter()
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| invalid(path, e))?;
    fields.sort_by(|a, b| a.0.cmp(&b.0));
    for group in fields.chunk_by(|a, b| a.0 == b.0) {
        let (key, value) = group.last().unwrap();
        let child = types.and_then(|c| c.key(key));
        if emit(Event::Field(
            key,
            &Node {
                types: child,
                path,
                raw: trim_json_ws(value.as_raw_str()),
                lazy: Some(value),
                escaped,
            },
        ))?
        .is_break()
        {
            break;
        }
    }
    Ok(())
}

impl Node<'_> {
    pub(super) fn string_event<'s>(&'s self, text: &'s str) -> Event<'s> {
        self.types
            .map(|cursor| cursor.string_event(text))
            .unwrap_or(Event::Text(text))
    }
}
impl Record for Node<'_> {
    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
        let raw = trim_json_ws(self.raw);
        assert!(!raw.is_empty());
        match raw.as_bytes()[0] {
            b'n' => {
                let _ = emit(Event::Null)?;
            }
            b't' | b'f' => {
                let _ = emit(Event::Bool(raw.as_bytes()[0] == b't'))?;
            }
            b'"' => {
                let text = decoded(raw, self.path, self.escaped)?;
                let _ = emit(self.string_event(&text))?;
            }
            b'{' => {
                if emit(Event::Object)?.is_continue()
                    && let Some(lazy) = self.lazy
                {
                    object(lazy, self.path, self.escaped, self.types, emit)?;
                }
            }
            b'[' => {
                if emit(Event::Array)?.is_continue()
                    && let Some(lazy) = self.lazy
                {
                    for (i, value) in lazy.clone().into_array_iter().unwrap().enumerate() {
                        let value = value.map_err(|e| invalid(self.path, e))?;
                        let child = self.types.and_then(|c| c.index(i));
                        if emit(Event::Element(&Node {
                            types: child,
                            raw: trim_json_ws(value.as_raw_str()),
                            lazy: Some(&value),
                            ..*self
                        }))?
                        .is_break()
                        {
                            break;
                        }
                    }
                }
            }
            _ => {
                let _ = emit(Event::Number(raw))?;
            }
        }
        Ok(())
    }
}
pub(super) fn invalid(path: &Path, error: impl std::fmt::Display) -> Error {
    Error::Reader(format!("{}: {error}", path.display()))
}

// The lazy parser checks escape boundaries but skips the four digits of Unicode escapes.
fn validate_unicode_escapes(mut raw: &[u8]) -> Result<(), &'static str> {
    fn unit(raw: &[u8]) -> Option<u16> {
        let digits = std::str::from_utf8(raw.get(..4)?).ok()?;
        if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u16::from_str_radix(digits, 16).ok()
    }
    while let Some(pos) = memchr(b'\\', raw) {
        raw = &raw[pos + 1..];
        if raw.first() != Some(&b'u') {
            raw = raw.get(1..).ok_or("incomplete escape")?;
            continue;
        }
        let first = unit(&raw[1..]).ok_or("invalid Unicode escape")?;
        raw = &raw[5..];
        if (0xd800..=0xdbff).contains(&first) {
            let low = raw
                .strip_prefix(b"\\u")
                .and_then(unit)
                .ok_or("missing low surrogate")?;
            if !(0xdc00..=0xdfff).contains(&low) {
                return Err("invalid low surrogate");
            }
            raw = &raw[6..];
        } else if (0xdc00..=0xdfff).contains(&first) {
            return Err("unexpected low surrogate");
        }
    }
    Ok(())
}

fn check_depth(raw: &[u8]) -> Result<(), Error> {
    let (mut depth, mut quoted, mut escaped) = (0usize, false, false);
    for &byte in raw {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' if quoted => escaped = true,
            b'"' => quoted = !quoted,
            b'{' | b'[' if !quoted => {
                depth += 1;
                if depth > DEPTH_MAX {
                    return Err(Error::DepthLimit);
                }
            }
            b'}' | b']' if !quoted => depth -= 1,
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "record.test.rs"]
mod tests;
