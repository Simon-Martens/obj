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
    if !matches!(input, [b'"', .., b'"']) {
        return Err(invalid("expected quoted JSON string"));
    }
    let decoded = if input.contains(&b'\\') {
        json_from_slice::<String>(input).map(Cow::Owned)
    } else {
        json_from_slice::<&str>(input).map(Cow::Borrowed)
    };
    decoded.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Decode the UTF-8 contents of a JSON string, without surrounding quotes.
pub fn json_unescape(input: &[u8]) -> io::Result<Cow<'_, str>> {
    if !input.iter().any(|&b| matches!(b, 0..=31 | b'"' | b'\\')) {
        return std::str::from_utf8(input)
            .map(Cow::Borrowed)
            .map_err(|_| invalid("invalid UTF-8"));
    }
    // serde_json accepts a complete token. Supply the delimiters around the original bytes.
    let quoted = [b"\"".as_slice(), input, b"\""].concat();
    json_from_slice::<String>(&quoted)
        .map(Cow::Owned)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Decode the five predefined XML entities and XML 1.0 numeric references.
pub fn xml_text(text: &str) -> io::Result<Cow<'_, str>> {
    let Some((prefix, tail)) = text.split_once('&') else {
        return Ok(Cow::Borrowed(text));
    };
    let mut out = String::from(prefix);
    for part in tail.split('&') {
        let (name, plain) = part
            .split_once(';')
            .ok_or_else(|| invalid("unterminated XML reference"))?;
        out.push(xml_reference(name)?);
        out.push_str(plain);
    }
    Ok(Cow::Owned(out))
}

fn xml_reference(name: &str) -> io::Result<char> {
    Ok(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "apos" => '\'',
        "quot" => '"',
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
            let n =
                u32::from_str_radix(digits, radix).map_err(|_| invalid("invalid XML number"))?;
            if !matches!(n,9|10|13|0x20..=0xd7ff|0xe000..=0xfffd|0x10000..=0x10ffff) {
                return Err(invalid("invalid XML character reference"));
            }
            char::from_u32(n).unwrap()
        }
    })
}

/// Decode HTML character references in text context.
pub fn html_text(text: &str) -> Cow<'_, str> {
    htmlize::unescape(text)
}

/// Decode references in HTML attribute context. A legacy name followed by an
/// ASCII letter, digit, or equals sign requires a semicolon.
pub fn html_attribute(text: &str) -> Cow<'_, str> {
    htmlize::unescape_attribute(text)
}
