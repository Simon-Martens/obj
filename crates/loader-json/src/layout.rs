//! Reuse validated member names and punctuation across consecutive root objects.
use crate::record::invalid;
use memchr::{memchr, memchr2};
use obj_core::Error;
use serde::Deserialize;
use sonic_rs::LazyValue;
use std::path::Path;

/// Reusable layout of the last root object a worker visited.
#[derive(Default)]
pub(super) struct Layout {
    pub(super) fields: Vec<Field>,
    end: Option<String>,
}
/// Literal punctuation and a decoded key shared between consecutive records of the same shape.
pub(super) struct Field {
    prefix: String,
    pub(super) name: String,
    pub(super) current: std::ops::Range<usize>,
    pub(super) visible: bool,
    pub(super) child: Option<usize>,
}

impl Layout {
    pub(super) fn prepare<'a>(
        &mut self,
        raw: &'a str,
        path: &Path,
        children: &mut Vec<LazyValue<'a>>,
    ) -> Result<(), Error> {
        // Publish the new suffix only after validating every member and trailing byte.
        self.end = None;
        children.clear();
        self.fields.clear();
        let mut cursor = 0;
        for entry in sonic_rs::to_object_iter(raw) {
            let (key, value) = entry.map_err(|e| invalid(path, e))?;
            let token = crate::record::trim_json_ws(value.as_raw_str());
            let start = token.as_ptr() as usize - raw.as_ptr() as usize;
            let end = start + token.len();
            self.fields.push(Field {
                prefix: raw[cursor..start].to_owned(),
                name: key.into_owned(),
                current: start..end,
                visible: true,
                child: keep_container(value, children),
            });
            cursor = end;
        }
        let tail = if self.fields.is_empty() {
            &raw[1..]
        } else {
            &raw[cursor..]
        };
        if tail.trim_start_matches([' ', '\t', '\n', '\r']) != "}" {
            return Err(invalid(path, "trailing input after JSON object"));
        }
        // Only a new layout needs a duplicate check. Sort positions to keep last-key-wins
        // linearithmic even for wide objects and avoid reordering the physical fields.
        let mut positions: Vec<_> = (0..self.fields.len()).collect();
        positions.sort_by(|&a, &b| self.fields[a].name.cmp(&self.fields[b].name));
        for pair in positions.windows(2) {
            if self.fields[pair[0]].name == self.fields[pair[1]].name {
                self.fields[pair[0]].visible = false;
            }
        }
        self.end = Some(raw[cursor..].to_owned());
        Ok(())
    }
    /// Reuse validated JSON punctuation only when it matches byte-for-byte. The
    /// common subset has unescaped strings, integers, literals and simple arrays.
    pub(super) fn apply<'a>(
        &mut self,
        raw: &'a str,
        escaped: bool,
        children: &mut Vec<LazyValue<'a>>,
    ) -> bool {
        let Some(end) = &self.end else {
            return false;
        };
        let mut pos = 0;
        for field in &mut self.fields {
            let Some(value) = raw[pos..].strip_prefix(field.prefix.as_str()) else {
                return false;
            };
            pos = raw.len() - value.len();
            let count = children.len();
            let Some(len) = simple_value_len(value, escaped, children) else {
                return false;
            };
            field.child = (children.len() > count).then_some(count);
            field.current = pos..pos + len;
            pos += len;
        }
        raw[pos..] == *end
    }
}

fn keep_container<'a>(value: LazyValue<'a>, children: &mut Vec<LazyValue<'a>>) -> Option<usize> {
    let raw = crate::record::trim_json_ws(value.as_raw_str());
    if matches!(raw.as_bytes()[0], b'{' | b'[') && raw.len() > 2 {
        let index = children.len();
        children.push(value);
        Some(index)
    } else {
        None
    }
}

// Exact punctuation from a validated layout delimits the scalar tokens. Delegate
// complex values to the strict sonic deserializer, which consumes one JSON value.
fn simple_value_len<'a>(
    value: &'a str,
    escaped: bool,
    children: &mut Vec<LazyValue<'a>>,
) -> Option<usize> {
    let bytes = value.as_bytes();
    match bytes.first()? {
        byte if byte.is_ascii_whitespace() => return None,
        b'"' => {
            let end = 1 + if escaped {
                memchr2(b'"', b'\\', &bytes[1..])?
            } else {
                memchr(b'"', &bytes[1..])?
            };
            if bytes[end] == b'"' {
                return bytes[1..end].iter().all(|b| *b >= 0x20).then_some(end + 1);
            }
        }
        b'n' => return value.starts_with("null").then_some(4),
        b't' => return value.starts_with("true").then_some(4),
        b'f' => return value.starts_with("false").then_some(5),
        b'0' => return Some(1),
        b'1'..=b'9' => {
            return Some(1 + bytes[1..].iter().take_while(|b| b.is_ascii_digit()).count());
        }
        b'[' if bytes.get(1) == Some(&b']') => return Some(2),
        b'{' if bytes.get(1) == Some(&b'}') => return Some(2),
        _ => {}
    }
    let mut de = sonic_rs::Deserializer::from_str(value);
    let value = LazyValue::deserialize(&mut de).ok()?;
    let len = crate::record::trim_json_ws(value.as_raw_str()).len();
    keep_container(value, children);
    Some(len)
}
