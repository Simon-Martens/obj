//! Decoding at loader boundaries. Unescaped text borrows the input bytes.
use std::{borrow::Cow, io};

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Deserialize an entire raw JSON document, including into types borrowing its input.
pub fn json_from_slice<'a, T: serde::Deserialize<'a>>(input: &'a [u8]) -> serde_json::Result<T> {
    serde_json::from_slice(input)
}

/// Decode a complete quoted JSON string token.
pub fn json_string(input: &[u8]) -> io::Result<Cow<'_, str>> {
    let body = input
        .strip_prefix(b"\"")
        .and_then(|v| v.strip_suffix(b"\""))
        .ok_or_else(|| invalid("expected quoted JSON string"))?;
    json_unescape(body)
}

/// Decode the UTF-8 contents of a JSON string, without surrounding quotes.
pub fn json_unescape(input: &[u8]) -> io::Result<Cow<'_, str>> {
    let text = std::str::from_utf8(input).map_err(|_| invalid("invalid UTF-8"))?;
    let mut out = String::new();
    let mut start = 0;
    let mut i = 0;
    while i < input.len() {
        match input[i] {
            0..=31 | b'"' => return Err(invalid("unescaped JSON string character")),
            b'\\' => {
                out.push_str(&text[start..i]);
                i += 1;
                let escape = *input
                    .get(i)
                    .ok_or_else(|| invalid("unfinished JSON escape"))?;
                i += 1;
                out.push(match escape {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    b'b' => '\x08',
                    b'f' => '\x0c',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    b'u' => {
                        let high = hex4(input, &mut i)?;
                        let scalar = if (0xd800..=0xdbff).contains(&high) {
                            if !input[i..].starts_with(b"\\u") {
                                return Err(invalid("expected low surrogate"));
                            }
                            i += 2;
                            let low = hex4(input, &mut i)?;
                            if !(0xdc00..=0xdfff).contains(&low) {
                                return Err(invalid("invalid low surrogate"));
                            }
                            0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00)
                        } else {
                            high
                        };
                        char::from_u32(scalar).ok_or_else(|| invalid("invalid Unicode scalar"))?
                    }
                    _ => return Err(invalid("invalid JSON escape")),
                });
                start = i;
            }
            _ => i += 1,
        }
    }
    if start == 0 {
        return Ok(Cow::Borrowed(text));
    }
    out.push_str(&text[start..]);
    Ok(Cow::Owned(out))
}

fn hex4(input: &[u8], i: &mut usize) -> io::Result<u32> {
    let digits = input
        .get(*i..*i + 4)
        .ok_or_else(|| invalid("short Unicode escape"))?;
    if !digits.iter().all(u8::is_ascii_hexdigit) {
        return Err(invalid("invalid hexadecimal digit"));
    }
    *i += 4;
    Ok(
        u32::from_str_radix(std::str::from_utf8(digits).expect("ASCII"), 16)
            .expect("four hex digits"),
    )
}

enum Replacement {
    Named(&'static str),
    Character(char),
}

fn entities<'a>(
    text: &'a str,
    mut decode: impl FnMut(&str) -> io::Result<Option<(usize, Replacement)>>,
) -> io::Result<Cow<'a, str>> {
    let mut out = String::new();
    let mut start = 0;
    let mut cursor = 0;
    while let Some(index) = text[cursor..].find('&') {
        let amp = cursor + index;
        cursor = amp + 1;
        if let Some((len, replacement)) = decode(&text[cursor..])? {
            out.push_str(&text[start..amp]);
            match replacement {
                Replacement::Named(s) => out.push_str(s),
                Replacement::Character(c) => out.push(c),
            }
            cursor += len;
            start = cursor;
        }
    }
    if start == 0 {
        return Ok(Cow::Borrowed(text));
    }
    out.push_str(&text[start..]);
    Ok(Cow::Owned(out))
}

/// Decode the five predefined XML entities and XML 1.0 numeric references.
pub fn xml_text(text: &str) -> io::Result<Cow<'_, str>> {
    entities(text, |tail| {
        let (name, _) = tail
            .split_once(';')
            .ok_or_else(|| invalid("unterminated XML reference"))?;
        let replacement = match name {
            "amp" => Replacement::Character('&'),
            "lt" => Replacement::Character('<'),
            "gt" => Replacement::Character('>'),
            "apos" => Replacement::Character('\''),
            "quot" => Replacement::Character('"'),
            _ => {
                let (digits, radix) = if let Some(s) = name.strip_prefix("#x") {
                    (s, 16)
                } else if let Some(s) = name.strip_prefix('#') {
                    (s, 10)
                } else {
                    return Err(invalid("unknown XML entity"));
                };
                if !digits.bytes().all(|b| {
                    if radix == 16 {
                        b.is_ascii_hexdigit()
                    } else {
                        b.is_ascii_digit()
                    }
                }) {
                    return Err(invalid("invalid XML number"));
                }
                let n = u32::from_str_radix(digits, radix)
                    .map_err(|_| invalid("invalid XML number"))?;
                if !matches!(n,9|10|13|0x20..=0xd7ff|0xe000..=0xfffd|0x10000..=0x10ffff) {
                    return Err(invalid("invalid XML character reference"));
                }
                Replacement::Character(char::from_u32(n).unwrap())
            }
        };
        Ok(Some((name.len() + 1, replacement)))
    })
}

/// Decode HTML character references in text context (including legacy semicolonless names).
pub fn html_text(text: &str) -> Cow<'_, str> {
    html_entities(text, false)
}

/// Decode references in HTML attribute context. A legacy name followed by an
/// ASCII letter, digit, or equals sign requires a semicolon.
pub fn html_attribute(text: &str) -> Cow<'_, str> {
    html_entities(text, true)
}

fn html_entities(text: &str, attribute: bool) -> Cow<'_, str> {
    entities(text, |tail| {
        if let Some(number) = tail.strip_prefix('#') {
            let (digits, radix) = match number.strip_prefix(['x', 'X']) {
                Some(s) => (s, 16),
                None => (number, 10),
            };
            let len = digits
                .bytes()
                .take_while(|b| {
                    if radix == 16 {
                        b.is_ascii_hexdigit()
                    } else {
                        b.is_ascii_digit()
                    }
                })
                .count();
            if len == 0 {
                return Ok(None);
            }
            let used =
                tail.len() - digits.len() + len + usize::from(digits[len..].starts_with(';'));
            let n = u32::from_str_radix(&digits[..len], radix).unwrap_or(u32::MAX);
            let c = match n {
                0 => '\u{fffd}',
                0x80..=0x9f => C1[(n - 0x80) as usize],
                _ => char::from_u32(n).unwrap_or('\u{fffd}'),
            };
            return Ok(Some((used, Replacement::Character(c))));
        }
        let len = tail
            .bytes()
            .take(MAX_NAME)
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b';')
            .count();
        for end in (1..=len).rev() {
            if let Ok(i) = NAMES.binary_search_by_key(&&tail[..end], |entry| entry.0) {
                if attribute
                    && !tail[..end].ends_with(';')
                    && tail
                        .as_bytes()
                        .get(end)
                        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'=')
                {
                    return Ok(None);
                }
                return Ok(Some((end, Replacement::Named(NAMES[i].1))));
            }
        }
        Ok(None)
    })
    .expect("HTML character reference decoding is infallible")
}

include!("html_names.rs");
