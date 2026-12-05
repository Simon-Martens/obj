//! Strict JSON reader for bounded embedded documents. Numeric tokens retain their original text.
use super::{SCHEMA_CONTENT_BYTES_MAX, SCHEMA_DEPTH_MAX};
use crate::{Value, model::NumberKey};
use std::collections::BTreeMap;

type Parse<T> = Result<T, &'static str>;

pub(super) fn parse_json_value(bytes: &[u8]) -> Parse<Value> {
    if bytes.len() > SCHEMA_CONTENT_BYTES_MAX {
        return Err("decoded content exceeds maximum size");
    }
    let mut reader = Reader(std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8")?);
    let value = reader.value(0)?;
    reader.whitespace();
    if !reader.0.is_empty() {
        return Err("trailing characters after JSON value");
    }
    Ok(value)
}

/// Each successful read advances the remaining UTF-8 slice.
struct Reader<'a>(&'a str);

impl Reader<'_> {
    fn whitespace(&mut self) {
        self.0 = self.0.trim_start_matches([' ', '\n', '\r', '\t']);
    }

    fn take(&mut self, token: &str) -> bool {
        if let Some(rest) = self.0.strip_prefix(token) {
            self.0 = rest;
            return true;
        }
        false
    }

    fn value(&mut self, depth: usize) -> Parse<Value> {
        self.whitespace();
        if self.take("null") {
            return Ok(Value::Null);
        }
        if self.take("true") {
            return Ok(Value::Bool(true));
        }
        if self.take("false") {
            return Ok(Value::Bool(false));
        }
        if self.take("\"") {
            return Ok(Value::String(self.string()?.into()));
        }
        if self.take("[") {
            return self.container(depth, false);
        }
        if self.take("{") {
            return self.container(depth, true);
        }
        let end = self
            .0
            .bytes()
            .take_while(|b| matches!(b, b'0'..=b'9' | b'-' | b'+' | b'e' | b'E' | b'.'))
            .count();
        let (token, rest) = self.0.split_at(end);
        NumberKey::parse(token).map_err(|_| "invalid JSON number")?;
        self.0 = rest;
        Ok(Value::Number(token.to_owned().into()))
    }

    fn container(&mut self, depth: usize, object: bool) -> Parse<Value> {
        if depth >= SCHEMA_DEPTH_MAX {
            return Err("JSON nesting depth exceeded");
        }
        let mut fields = BTreeMap::new();
        let mut elements = Vec::new();
        let end = if object { "}" } else { "]" };
        self.whitespace();
        if !self.take(end) {
            loop {
                if object {
                    if !self.take("\"") {
                        return Err("expected JSON object key");
                    }
                    let name = self.string()?;
                    self.whitespace();
                    if !self.take(":") {
                        return Err("expected colon");
                    }
                    fields.insert(name, self.value(depth + 1)?);
                } else {
                    elements.push(self.value(depth + 1)?);
                }
                self.whitespace();
                if self.take(end) {
                    break;
                }
                if !self.take(",") {
                    return Err("expected comma");
                }
                self.whitespace();
            }
        }
        Ok(if object {
            Value::Object(fields)
        } else {
            Value::Array(elements)
        })
    }

    fn character(&mut self) -> Parse<char> {
        let c = self.0.chars().next().ok_or("unterminated JSON string")?;
        self.0 = &self.0[c.len_utf8()..];
        Ok(c)
    }

    fn string(&mut self) -> Parse<String> {
        let mut out = String::new();
        loop {
            let c = match self.character()? {
                '"' => return Ok(out),
                '\0'..='\x1f' => return Err("unescaped control character in JSON string"),
                '\\' => match self.character()? {
                    'b' => '\x08',
                    'f' => '\x0c',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    c @ ('"' | '/' | '\\') => c,
                    'u' => self.unicode()?,
                    _ => return Err("invalid JSON escape"),
                },
                c => c,
            };
            out.push(c);
        }
    }

    fn hex_quad(&mut self) -> Parse<u32> {
        let mut n = 0;
        for _ in 0..4 {
            n = n * 16
                + self
                    .character()?
                    .to_digit(16)
                    .ok_or("invalid Unicode escape")?;
        }
        Ok(n)
    }

    fn unicode(&mut self) -> Parse<char> {
        const INVALID: &str = "invalid UTF-16 surrogate in JSON string";
        let mut n = self.hex_quad()?;
        if (0xd800..=0xdbff).contains(&n) {
            if !self.take("\\u") {
                return Err(INVALID);
            }
            let low = self.hex_quad().map_err(|_| INVALID)?;
            if !(0xdc00..=0xdfff).contains(&low) {
                return Err(INVALID);
            }
            n = 0x10000 + ((n - 0xd800) << 10) + low - 0xdc00;
        }
        char::from_u32(n).ok_or(INVALID)
    }
}
