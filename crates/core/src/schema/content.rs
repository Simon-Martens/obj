//! Decode a bounded transport payload before checking its media type and embedded schema.
use super::{
    record_eval::{Collector, Validator},
    *,
};
use crate::{Error, Path};
use std::borrow::Cow;

const SIZE: &str = "decoded content exceeds maximum size";

pub(super) fn decode_content(
    input: &str,
    encoding: ContentEncoding,
) -> Result<Vec<u8>, &'static str> {
    if encoding == ContentEncoding::Hex {
        if input.len() > SCHEMA_CONTENT_BYTES_MAX * 2 {
            return Err(SIZE);
        }
        if !input.len().is_multiple_of(2) {
            return Err("hex length must be even");
        }
        return input
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| {
                let nibble = |b| char::from(b).to_digit(16).ok_or("invalid hex character");
                Ok((nibble(p[0])? * 16 + nibble(p[1])?) as u8)
            })
            .collect();
    }
    let url = encoding == ContentEncoding::Base64url;
    if input.len() > (SCHEMA_CONTENT_BYTES_MAX / 3 + 2) * 4 {
        return Err(SIZE);
    }
    let digits = input.trim_end_matches('=');
    let padding = input.len() - digits.len();
    if !input.len().is_multiple_of(4) && !url {
        return Err("base64 length must be a multiple of 4");
    }
    if padding > 2 || digits.contains('=') || padding != 0 && !input.len().is_multiple_of(4) {
        return Err("invalid base64 padding");
    }
    if digits.len() % 4 == 1 {
        return Err("invalid base64url length");
    }
    let size = digits.len() * 6 / 8;
    if size > SCHEMA_CONTENT_BYTES_MAX {
        return Err(SIZE);
    }
    let mut out = Vec::with_capacity(size);
    let (mut buffer, mut bits) = (0u16, 0);
    for b in digits.bytes() {
        let digit = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' if url => 62,
            b'_' if url => 63,
            b'+' if !url => 62,
            b'/' if !url => 63,
            _ if url => return Err("invalid base64url character"),
            _ => return Err("invalid base64 character"),
        };
        buffer = (buffer << 6) | u16::from(digit);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    if buffer != 0 {
        return Err("non-zero base64 trailing bits");
    }
    Ok(out)
}

pub(super) fn bytes(
    s: &str,
    encoding: Option<ContentEncoding>,
) -> Result<Cow<'_, [u8]>, &'static str> {
    match encoding {
        Some(enc) => decode_content(s, enc).map(Cow::Owned),
        None => Ok(Cow::Borrowed(s.as_bytes())),
    }
}

pub(super) fn check_content(
    v: &mut Validator<'_>,
    node: &plan::Node,
    c: &ContentConstraint,
    s: &str,
    path: &mut Path,
    out: &mut Collector,
) -> Result<(), Error> {
    let bytes = match bytes(s, c.encoding) {
        Ok(bytes) => bytes,
        Err(reason) => {
            out.push(
                path,
                ViolationKind::InvalidContentEncoding {
                    encoding: c.encoding.expect("only decoding can fail"),
                    reason: reason.into(),
                },
                Some(s),
            );
            return Ok(());
        }
    };
    let Some(media_type) = c.media_type else {
        return Ok(());
    };
    let result = if bytes.len() > SCHEMA_CONTENT_BYTES_MAX {
        Err(SIZE)
    } else {
        match media_type {
            ContentMediaType::ApplicationJson => content_json::parse_json_value(&bytes).map(Some),
            ContentMediaType::TextPlain => std::str::from_utf8(&bytes)
                .map(|_| None)
                .map_err(|_| "invalid UTF-8"),
            ContentMediaType::ApplicationOctetStream => Ok(None),
        }
    };
    match result {
        Err(reason) => out.push(
            path,
            ViolationKind::InvalidContentMediaType {
                media_type,
                reason: reason.into(),
            },
            Some(s),
        ),
        Ok(Some(parsed)) => {
            if let Some(id) = node.content_schema {
                v.visit(&parsed, id, path, out)?;
            }
        }
        Ok(None) => {}
    }
    Ok(())
}

#[cfg(test)]
#[path = "content.test.rs"]
mod tests;
