//! Match the same decoded scalar spans used by the collection's FTS index.
use obj_core::{
    Error,
    helpers::{TextFinder, scan_bytes},
};
use serde_json::Value;

pub(super) fn matches(
    term: &TextFinder,
    value: &Value,
    scratch: &mut String,
) -> Result<bool, Error> {
    match value {
        Value::String(s) => scan_bytes(term, s.as_bytes(), scratch),
        Value::Number(n) => scan_bytes(term, n.as_str().as_bytes(), scratch),
        Value::Array(items) => any(term, items.iter(), scratch),
        Value::Object(object) => any(term, object.values(), scratch),
        Value::Bool(_) | Value::Null => Ok(false),
    }
}

// serde_json enforces its nesting limit while decoding, before this traversal runs.
fn any<'a>(
    term: &TextFinder,
    values: impl Iterator<Item = &'a Value>,
    scratch: &mut String,
) -> Result<bool, Error> {
    for value in values {
        if matches(term, value, scratch)? {
            return Ok(true);
        }
    }
    Ok(false)
}
