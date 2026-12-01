//! Decoding at loader boundaries. Unescaped text borrows the input bytes.
use std::borrow::Cow;
#[cfg(any(feature = "xml-helpers", feature = "json-helpers"))]
use std::io;

#[cfg(any(feature = "xml-helpers", feature = "json-helpers"))]
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Deserialize an entire raw JSON document, including into types borrowing its input.
#[cfg(feature = "json-helpers")]
pub fn json_from_slice<'a, T: serde::Deserialize<'a>>(input: &'a [u8]) -> serde_json::Result<T> {
    serde_json::from_slice(input)
}

/// Decode a complete quoted JSON string token.
///
/// ```
/// use obj_core::helpers::{json_from_slice, json_string};
/// let plain: &str = json_from_slice(br#""ger""#)?;
/// assert_eq!(json_string(br#""g\u0065r""#)?, plain);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[cfg(feature = "json-helpers")]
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
#[cfg(feature = "json-helpers")]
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
#[cfg(feature = "xml-helpers")]
pub fn xml_text(text: &str) -> io::Result<Cow<'_, str>> {
    let Some((prefix, tail)) = text.split_once('&') else {
        return Ok(Cow::Borrowed(text));
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(prefix);
    for part in tail.split('&') {
        let (name, plain) = part
            .split_once(';')
            .ok_or_else(|| invalid("unterminated XML reference"))?;
        if let Some(value) = quick_xml::escape::resolve_xml_entity(name) {
            out.push_str(value);
        } else {
            let ch = quick_xml::events::BytesRef::new(name)
                .resolve_char_ref()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
                .ok_or_else(|| invalid("unknown XML entity"))?;
            // quick-xml checks Unicode scalar validity. XML 1.0 also excludes these scalars.
            if matches!(ch, '\0'..='\u{8}' | '\u{b}'..='\u{c}' | '\u{e}'..='\u{1f}' | '\u{fffe}' | '\u{ffff}')
            {
                return Err(invalid("invalid XML character reference"));
            }
            out.push(ch);
        }
        out.push_str(plain);
    }
    Ok(Cow::Owned(out))
}

/// Decode HTML character references in text context.
///
/// ```
/// use obj_core::helpers::html_text;
/// assert!(matches!(html_text("Goethe"), std::borrow::Cow::Borrowed(_)));
/// assert_eq!(html_text("A &amp; B"), "A & B");
/// ```
#[cfg(feature = "html-helpers")]
pub fn html_text(text: &str) -> Cow<'_, str> {
    htmlize::unescape(text)
}

/// Decode references in HTML attribute context. A legacy name followed by an
/// ASCII letter, digit, or equals sign requires a semicolon.
#[cfg(feature = "html-helpers")]
pub fn html_attribute(text: &str) -> Cow<'_, str> {
    htmlize::unescape_attribute(text)
}

#[cfg(test)]
#[path = "decode.test.rs"]
mod tests;
