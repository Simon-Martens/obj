//! Byte offsets for a shallow record visitor. Payloads stay in the source buffer.
//! Nested objects with non-increasing keys use the general last-key-wins reader.
use crate::{
    record::{DEPTH_MAX, decoded},
    types::{Cursor, TypeTrie},
};
use obj_core::{
    Error, Event, Record, Visitor,
    helpers::{TextFinder, scan_str},
};
use std::{ops::ControlFlow::Break, path::Path};

/// One lexical span. The next sibling index skips a compound value in constant time.
#[derive(Clone, Copy, Default)]
struct Span {
    start: u32,
    end: u32,
    next: u32,
}

/// Per-worker offsets reused across files. No field values or owned records are retained.
#[derive(Default)]
pub(super) struct Spans {
    tokens: Vec<Span>,
    root_keys: Vec<u32>,
}

/// Strict recognizer for common layouts. Unsupported spellings fall back to Sonic.
struct Parser<'a> {
    raw: &'a [u8],
    pos: usize,
    tokens: &'a mut Vec<Span>,
    root_keys: &'a mut Vec<u32>,
}
impl Parser<'_> {
    fn whitespace(&mut self) {
        while self
            .raw
            .get(self.pos)
            .is_some_and(|b| matches!(*b, b' ' | b'\t' | b'\r' | b'\n'))
        {
            self.pos += 1;
        }
    }
    fn take(&mut self, b: u8) -> Option<()> {
        if self.raw.get(self.pos) != Some(&b) {
            return None;
        }
        self.pos += 1;
        Some(())
    }
    fn start(&mut self) -> Option<usize> {
        let at = self.tokens.len();
        // Limit retained per-worker space to 192 KiB of spans, even for dense arrays.
        if at >= 16 * 1024 {
            return None;
        }
        self.tokens.push(Span {
            start: self.pos as u32,
            ..Default::default()
        });
        Some(at)
    }
    fn finish(&mut self, i: usize) {
        self.tokens[i].end = self.pos as u32;
        self.tokens[i].next = self.tokens.len() as u32;
    }
    fn string(&mut self) -> Option<()> {
        self.take(b'"')?;
        loop {
            let rest = &self.raw[self.pos..];
            let n = memchr::memchr2(b'"', b'\\', rest)?;
            if rest[..n].iter().any(|b| *b < 32) {
                return None;
            }
            self.pos += n + 1;
            if rest[n] == b'"' {
                return Some(());
            }
            let esc = *self.raw.get(self.pos)?;
            if !matches!(esc, b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') {
                return None;
            }
            self.pos += 1;
        }
    }
    fn number(&mut self) -> Option<()> {
        if self.raw[self.pos] == b'-' {
            self.pos += 1;
        }
        match *self.raw.get(self.pos)? {
            b'0' => self.pos += 1,
            b'1'..=b'9' => self.digits()?,
            _ => return None,
        }
        if self.raw.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            self.digits()?;
        }
        if matches!(self.raw.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.raw.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            self.digits()?;
        }
        Some(())
    }
    fn digits(&mut self) -> Option<()> {
        let start = self.pos;
        while self.raw.get(self.pos).is_some_and(u8::is_ascii_digit) {
            self.pos += 1;
        }
        (self.pos > start).then_some(())
    }
    fn value(&mut self, depth: usize) -> Option<()> {
        let i = self.start()?;
        match self.raw.get(self.pos)? {
            b'"' => self.string()?,
            b'[' => self.container(depth, false)?,
            b'{' => self.container(depth, true)?,
            b't' if self.raw[self.pos..].starts_with(b"true") => self.pos += 4,
            b'f' if self.raw[self.pos..].starts_with(b"false") => self.pos += 5,
            b'n' if self.raw[self.pos..].starts_with(b"null") => self.pos += 4,
            b'0'..=b'9' | b'-' => self.number()?,
            _ => return None,
        }
        self.finish(i);
        Some(())
    }
    fn key(&mut self, depth: usize, last: Option<usize>) -> Option<usize> {
        let i = self.start()?;
        self.string()?;
        self.finish(i);
        // Keys have no sibling link. Search skips them and object visits step over them.
        self.tokens[i].next = 0;
        let name = self.bytes(i);
        if memchr::memchr(b'\\', name).is_some() {
            return None;
        }
        if depth == 0 {
            self.root_keys.push(i as u32);
        } else if last.is_some_and(|prev| {
            self.bytes(prev)[1..self.bytes(prev).len() - 1] >= name[1..name.len() - 1]
        }) {
            return None;
        }
        self.whitespace();
        self.take(b':')?;
        self.whitespace();
        Some(i)
    }
    fn bytes(&self, i: usize) -> &[u8] {
        let t = self.tokens[i];
        &self.raw[t.start as usize..t.end as usize]
    }
    fn container(&mut self, depth: usize, object: bool) -> Option<()> {
        if depth >= DEPTH_MAX {
            return None;
        }
        self.pos += 1;
        self.whitespace();
        let close = if object { b'}' } else { b']' };
        if self.take(close).is_some() {
            return Some(());
        }
        let mut last = None;
        loop {
            if object {
                last = Some(self.key(depth, last)?);
            }
            self.value(depth + 1)?;
            self.whitespace();
            if self.take(close).is_some() {
                return Some(());
            }
            self.take(b',')?;
            self.whitespace();
        }
    }
}

impl Spans {
    pub fn parse<'a>(
        &'a mut self,
        bytes: &'a [u8],
        path: &'a Path,
        types: Option<&'a TypeTrie>,
    ) -> Option<Row<'a>> {
        // Keep per-worker scratch bounded and use the shallow reader for small rows.
        if !(512..=1024 * 1024).contains(&bytes.len()) {
            return None;
        }
        let raw = std::str::from_utf8(bytes).ok()?;
        self.tokens.clear();
        self.root_keys.clear();
        let mut parser = Parser {
            raw: bytes,
            pos: 0,
            tokens: &mut self.tokens,
            root_keys: &mut self.root_keys,
        };
        parser.whitespace();
        parser.value(0)?;
        parser.whitespace();
        if parser.pos != bytes.len() {
            return None;
        }
        let tokens = &self.tokens;
        let key = |i: u32| {
            let t = tokens[i as usize];
            &bytes[t.start as usize..t.end as usize]
        };
        self.root_keys.sort_unstable_by(|a, b| key(*a).cmp(key(*b)));
        if self.root_keys.windows(2).any(|p| key(p[0]) == key(p[1])) {
            return None;
        }
        Some(Row {
            tokens,
            raw,
            path,
            types: types.map(TypeTrie::root),
            reformatted: types.is_some_and(|t| t.has_reformatted),
            i: 0,
        })
    }
}

/// A view over one token. Child values borrow the same bytes and index.
#[derive(Clone, Copy)]
pub(super) struct Row<'a> {
    tokens: &'a [Span],
    raw: &'a str,
    path: &'a Path,
    types: Option<Cursor<'a>>,
    reformatted: bool,
    i: usize,
}
impl<'a> Row<'a> {
    fn text(&self, i: usize) -> &'a str {
        let t = self.tokens[i];
        &self.raw[t.start as usize..t.end as usize]
    }
    pub fn matches(&self, f: &TextFinder, scratch: &mut String) -> Result<bool, Error> {
        if !self.reformatted {
            // ID and relation spans search the original text. Without a domain conversion
            // we can visit the scalar slices directly, skipping keys and container markers.
            for span in self.tokens.iter().filter(|s| s.next != 0) {
                let token = &self.raw[span.start as usize..span.end as usize];
                let found = match token.as_bytes()[0] {
                    b'"' => scan_str(f, &decoded(token, self.path, true)?, scratch),
                    b'0'..=b'9' | b'-' => scan_str(f, token, scratch),
                    _ => false,
                };
                if found {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        let mut hit = false;
        let _ = walk(self, f, scratch, &mut hit)?;
        Ok(hit)
    }
}
fn scalar_match(e: Event<'_>, f: &TextFinder, scratch: &mut String) -> bool {
    if let Some(span) = e.text_span() {
        scan_str(f, span, scratch)
    } else {
        e.domain_text().is_some_and(|t| scan_str(f, &t, scratch))
    }
}
fn walk(
    child: &dyn Record,
    f: &TextFinder,
    scratch: &mut String,
    hit: &mut bool,
) -> Result<std::ops::ControlFlow<()>, Error> {
    child.read(&mut |event| match event {
        Event::Field(_, r) | Event::Element(r) => walk(r, f, scratch, hit),
        e => {
            *hit = scalar_match(e, f, scratch);
            Ok(if *hit {
                Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            })
        }
    })?;
    Ok(if *hit {
        Break(())
    } else {
        std::ops::ControlFlow::Continue(())
    })
}
impl Record for Row<'_> {
    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
        let text = self.text(self.i);
        let c = text.as_bytes()[0];
        let object = c == b'{';
        if object || c == b'[' {
            if emit(if object { Event::Object } else { Event::Array })?.is_break() {
                return Ok(());
            }
            let mut i = self.i + 1;
            let mut ordinal = 0;
            while i < self.tokens[self.i].next as usize {
                let (key, types) = if object {
                    let token = self.text(i);
                    let key = &token[1..token.len() - 1];
                    i += 1;
                    (Some(key), self.types.and_then(|t| t.key(key)))
                } else {
                    (None, self.types.and_then(|t| t.index(ordinal)))
                };
                let child = Row { i, types, ..*self };
                let flow = match key {
                    Some(k) => emit(Event::Field(k, &child))?,
                    None => emit(Event::Element(&child))?,
                };
                if flow.is_break() {
                    break;
                }
                i = self.tokens[i].next as usize;
                ordinal += 1;
            }
        } else {
            let string;
            let event = match c {
                b'n' => Event::Null,
                b't' | b'f' => Event::Bool(c == b't'),
                b'"' => {
                    string = decoded(text, self.path, true)?;
                    self.types
                        .map_or(Event::Text(&string), |t| t.string_event(&string))
                }
                _ => Event::Number(text),
            };
            let _ = emit(event)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "spans.test.rs"]
mod tests;
