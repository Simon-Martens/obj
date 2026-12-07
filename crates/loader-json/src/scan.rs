//! Search only decoded string and number values, with an escape-aware raw rejection.
use crate::record::{Node, SonicRecord, decoded, invalid};
use memchr::{memchr, memmem};
use obj_core::{
    Error,
    helpers::{TextFinder, scan_str},
};
use std::{collections::BTreeSet, ops::ControlFlow};

pub(super) fn matches(
    term: &TextFinder,
    row: &SonicRecord<'_>,
    scratch: &mut String,
) -> Result<bool, Error> {
    if term.allows_raw_rejection()
        && let Some(raw) = row.unescaped_raw()
        && !scan_str(term, raw, scratch)
    {
        return Ok(false);
    }
    let mut matched = false;
    row.visit_roots(|_, node| {
        matched = contains(term, node, scratch)?;
        Ok(if matched {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        })
    })?;
    Ok(matched)
}

fn contains(term: &TextFinder, node: Node<'_>, scratch: &mut String) -> Result<bool, Error> {
    match node.raw.as_bytes()[0] {
        b'"' => {
            let text = decoded(node.raw, node.path, node.escaped)?;
            if node.types.is_some()
                && let Some(canonical) = node.string_event(&text).domain_text()
            {
                return Ok(scan_str(term, &canonical, scratch));
            }
            Ok(scan_str(term, &text, scratch))
        }
        b'0'..=b'9' | b'-' => Ok(scan_str(term, node.raw, scratch)),
        b'[' => {
            if let Some(lazy) = node.lazy {
                for (i, value) in lazy.clone().into_array_iter().unwrap().enumerate() {
                    let value = value.map_err(|e| invalid(node.path, e))?;
                    let child = node.types.and_then(|c| c.index(i));
                    if contains(
                        term,
                        Node {
                            types: child,
                            raw: crate::record::trim_json_ws(value.as_raw_str()),
                            lazy: Some(&value),
                            ..node
                        },
                        scratch,
                    )? {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
        b'{' => object_contains(term, node, scratch),
        _ => Ok(false),
    }
}

fn object_contains(term: &TextFinder, node: Node<'_>, scratch: &mut String) -> Result<bool, Error> {
    let Some(lazy) = node.lazy else {
        return Ok(false);
    };
    let mut candidates = BTreeSet::new();
    for field in lazy.clone().into_object_iter().unwrap() {
        let (key, value) = field.map_err(|e| invalid(node.path, e))?;
        let raw = crate::record::trim_json_ws(value.as_raw_str());
        let child = node.types.and_then(|c| c.key(&key));
        if contains(
            term,
            Node {
                types: child,
                raw,
                lazy: Some(&value),
                ..node
            },
            scratch,
        )? {
            // A later duplicate can shadow this hit. If its spelling cannot occur in
            // the remaining bytes, stop immediately. Escaped names require decoded comparison.
            let end = raw.as_ptr() as usize - node.raw.as_ptr() as usize + raw.len();
            let suffix = &node.raw.as_bytes()[end..];
            if (!node.escaped || memchr(b'\\', suffix).is_none())
                && memmem::find(suffix, key.as_bytes()).is_none()
            {
                return Ok(true);
            }
            candidates.insert(key);
        } else if !candidates.is_empty() {
            candidates.remove(&key);
        }
    }
    Ok(!candidates.is_empty())
}
