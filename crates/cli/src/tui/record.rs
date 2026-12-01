//! Structured JSON tree rows, column extraction, and FTS snippet highlighting.

use std::collections::BTreeSet;
use std::str::FromStr;

use obj_core::ingestion::FileHit;
use obj_core::{FileLoader, Path as FieldPath, Value};
use obj_loader_json::JsonLoader;
use unicode_casefold::{Locale, UnicodeCaseFold, Variant};

use crate::output::{compact_scalar, summarize_value};
use crate::runner::OwnedHit;

const MAX_TREE_ROWS: usize = 8_000;
const MAX_TREE_DEPTH: usize = 32;

/// Semantic kind of a leaf JSON value for syntax coloring in preview & detail views.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValueKind {
    String,
    Number,
    Bool,
    Null,
    Container,
}

/// One visible line in the structured JSON record inspector.
#[derive(Clone, Debug)]
pub struct RecordRow {
    pub label: String,
    pub value: String,
    pub kind: ValueKind,
    pub depth: usize,
    pub matched: bool,
    /// `Some((path_key, is_array, folded))` when this row is a collapsible object or array.
    pub branch: Option<(String, bool, bool)>,
}

/// Fold, scroll, and find state for the Record Detail view.
#[derive(Clone, Debug, Default)]
pub struct RecordDetailState {
    pub cursor: usize,
    pub scroll: usize,
    pub raw: bool,
    pub raw_scroll: usize,
    pub find_text: String,
    collapsed_objects: BTreeSet<String>,
    expanded_arrays: BTreeSet<String>,
}

impl RecordDetailState {
    /// Reset selection/scroll/fold state when switching to a different record.
    pub fn reset(&mut self) {
        self.cursor = 0;
        self.scroll = 0;
        self.raw_scroll = 0;
        self.collapsed_objects.clear();
        self.expanded_arrays.clear();
    }

    /// Toggle fold state of a container row (`is_array` defaults to folded; objects default open).
    pub fn toggle_branch(&mut self, key: &str, is_array: bool) {
        let set = if is_array {
            &mut self.expanded_arrays
        } else {
            &mut self.collapsed_objects
        };
        if !set.insert(key.to_owned()) {
            set.remove(key);
        }
    }

    /// Return whether `key` is currently folded.
    pub fn is_folded(&self, key: &str, is_array: bool) -> bool {
        if is_array {
            !self.expanded_arrays.contains(key)
        } else {
            self.collapsed_objects.contains(key)
        }
    }

    /// Build flattened visible rows for `value`, highlighting matches against `needle`.
    pub fn build_rows(&self, value: &Value, needle: &str, case_sensitive: bool) -> Vec<RecordRow> {
        let mut rows = Vec::new();
        let needle_folded = (!needle.is_empty() && !case_sensitive).then(|| fold_text(needle));
        match value {
            Value::Object(map) => {
                for (k, v) in map {
                    walk_value(
                        self,
                        &mut rows,
                        k,
                        k,
                        v,
                        0,
                        needle,
                        needle_folded.as_deref(),
                    );
                }
            }
            _ => walk_value(
                self,
                &mut rows,
                "$value",
                "$value",
                value,
                0,
                needle,
                needle_folded.as_deref(),
            ),
        }
        rows
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_value(
    state: &RecordDetailState,
    rows: &mut Vec<RecordRow>,
    label: &str,
    path_key: &str,
    value: &Value,
    depth: usize,
    needle: &str,
    needle_folded: Option<&str>,
) {
    if rows.len() >= MAX_TREE_ROWS || depth > MAX_TREE_DEPTH {
        return;
    }
    match value {
        Value::Object(map) => {
            let folded = !map.is_empty() && state.is_folded(path_key, false);
            rows.push(RecordRow {
                label: label.to_owned(),
                value: format!("{{{} keys}}", map.len()),
                kind: ValueKind::Container,
                depth,
                matched: false,
                branch: (!map.is_empty()).then(|| (path_key.to_owned(), false, folded)),
            });
            if !folded {
                for (k, v) in map {
                    let child_key = format!("{path_key}.{k}");
                    walk_value(
                        state,
                        rows,
                        k,
                        &child_key,
                        v,
                        depth + 1,
                        needle,
                        needle_folded,
                    );
                }
            }
        }
        Value::Array(items) => {
            let folded = !items.is_empty() && state.is_folded(path_key, true);
            let preview = if items.is_empty() {
                "[]".to_owned()
            } else if folded {
                let scalar_preview = compact_scalar(value);
                let generic = format!("[{} items]", items.len());
                if scalar_preview == generic {
                    generic
                } else {
                    format!("[{}]  {scalar_preview}", items.len())
                }
            } else {
                format!("[{} items]", items.len())
            };
            rows.push(RecordRow {
                label: label.to_owned(),
                value: preview,
                kind: ValueKind::Container,
                depth,
                matched: !needle.is_empty()
                    && text_matches(&compact_scalar(value), needle, needle_folded),
                branch: (!items.is_empty()).then(|| (path_key.to_owned(), true, folded)),
            });
            if !folded {
                for (idx, item) in items.iter().enumerate() {
                    let child_label = format!("[{idx}]");
                    let child_key = format!("{path_key}[{idx}]");
                    walk_value(
                        state,
                        rows,
                        &child_label,
                        &child_key,
                        item,
                        depth + 1,
                        needle,
                        needle_folded,
                    );
                }
            }
        }
        scalar => {
            let text = compact_scalar(scalar);
            let kind = match scalar {
                Value::String(_) => ValueKind::String,
                Value::Number(_) => ValueKind::Number,
                Value::Bool(_) => ValueKind::Bool,
                Value::Null => ValueKind::Null,
                _ => ValueKind::Container,
            };
            let matched = !needle.is_empty() && text_matches(&text, needle, needle_folded);
            rows.push(RecordRow {
                label: label.to_owned(),
                value: text,
                kind,
                depth,
                matched,
                branch: None,
            });
        }
    }
}

/// Full Unicode case-folding matching `obj-core`'s insensitive FTS semantics.
pub fn fold_text(text: &str) -> String {
    text.case_fold_with(Variant::Full, Locale::NonTurkic)
        .collect()
}

/// Check whether `haystack` contains `needle` (using pre-folded `needle_folded` when insensitive).
pub fn text_matches(haystack: &str, needle: &str, needle_folded: Option<&str>) -> bool {
    if needle.is_empty() {
        return false;
    }
    match needle_folded {
        Some(folded) => fold_text(haystack).contains(folded),
        None => haystack.contains(needle),
    }
}

/// Find the byte range `(start, end)` of the first match of `needle` inside `haystack`.
pub fn find_match_span(
    haystack: &str,
    needle: &str,
    case_sensitive: bool,
) -> Option<(usize, usize)> {
    if needle.is_empty() || haystack.is_empty() {
        return None;
    }
    if case_sensitive {
        let start = haystack.find(needle)?;
        return Some((start, start + needle.len()));
    }
    let folded_needle = fold_text(needle);
    if folded_needle.is_empty() {
        return None;
    }
    // Map each folded byte back to the originating char's byte span in `haystack`.
    let mut folded = String::with_capacity(haystack.len());
    let mut map: Vec<(usize, usize)> = Vec::with_capacity(haystack.len());
    for (byte_idx, ch) in haystack.char_indices() {
        let ch_end = byte_idx + ch.len_utf8();
        let before = folded.len();
        for fch in ch
            .to_string()
            .case_fold_with(Variant::Full, Locale::NonTurkic)
        {
            folded.push(fch);
        }
        for _ in before..folded.len() {
            map.push((byte_idx, ch_end));
        }
    }
    let pos = folded.find(&folded_needle)?;
    let start = map[pos].0;
    let end = map[pos + folded_needle.len() - 1].1;
    assert!(start <= end && end <= haystack.len());
    Some((start, end))
}

/// Return the hit's structured `Value` (directly in `Record` mode, or decoded via
/// `FileLoader::decode` when raw `Bytes` were delivered or a file was opened from `View::Files`).
pub fn decode_hit_value(hit: &OwnedHit) -> Option<Value> {
    if let Some(val) = &hit.value {
        return Some(val.clone());
    }
    let bytes = hit.payload.as_deref()?;
    let loader = JsonLoader::new(hit.path.parent().unwrap_or(hit.path.as_path()))
        .or_else(|_| JsonLoader::new("."))
        .ok()?;
    let file_hit = FileHit {
        id: &hit.id,
        handle: hit.handle,
        ordinal: hit.ordinal,
        path: &hit.path,
        range: hit.range.clone(),
        version: hit.version,
    };
    let mut scratch = String::new();
    let mut out = None;
    loader
        .decode(file_hit, bytes, &mut scratch, &mut |record| {
            out = Some(Value::from_record(record)?);
            Ok(())
        })
        .ok()?;
    out
}

/// Extract a compact display cell for `field_label` from a structured value.
pub fn column_cell(parsed: Option<&Value>, field_label: &str) -> String {
    let Some(val) = parsed else {
        return String::new();
    };
    let Ok(path) = FieldPath::from_str(field_label) else {
        return String::new();
    };
    val.get(&path).map(compact_scalar).unwrap_or_default()
}

/// Build a single-line summary snippet for `hit`, centering on the matched FTS text
/// so the match stays visible within `target_width` terminal columns.
pub fn hit_snippet(
    hit: &OwnedHit,
    parsed: Option<&Value>,
    fts_needle: &str,
    case_sensitive: bool,
    target_width: usize,
) -> String {
    let Some(val) = parsed else {
        return hit.path.display().to_string();
    };
    if !fts_needle.is_empty()
        && let Some((field, text, span)) =
            find_matching_string_field(val, fts_needle, case_sensitive)
    {
        let cleaned = text.replace(['\n', '\r', '\t'], " ");
        let short_field = if field.chars().count() > 14 {
            let mut s: String = field.chars().take(13).collect();
            s.push('…');
            s
        } else {
            field
        };
        let prefix_len = if short_field.is_empty() {
            0
        } else {
            short_field.chars().count() + 2
        };
        let avail = target_width.saturating_sub(prefix_len).max(16);
        let match_chars = cleaned[span.0..span.1].chars().count();
        let before = avail.saturating_sub(match_chars) / 3;
        let window = center_window(&cleaned, span.0, before, avail);
        return if short_field.is_empty() {
            window
        } else {
            format!("{short_field}: {window}")
        };
    }
    summarize_value(val)
}

fn find_matching_string_field(
    value: &Value,
    needle: &str,
    case_sensitive: bool,
) -> Option<(String, String, (usize, usize))> {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if let Value::String(s) = v
                    && let Some(span) = find_match_span(s, needle, case_sensitive)
                {
                    return Some((k.clone(), s.as_ref().to_owned(), span));
                }
            }
            for (k, v) in map {
                if let Some((sub, text, span)) =
                    find_matching_string_field(v, needle, case_sensitive)
                {
                    let label = if sub.is_empty() {
                        k.clone()
                    } else {
                        format!("{k}.{sub}")
                    };
                    return Some((label, text, span));
                }
            }
            None
        }
        Value::Array(items) => {
            for item in items {
                if let Some(found) = find_matching_string_field(item, needle, case_sensitive) {
                    return Some(found);
                }
            }
            None
        }
        Value::String(s) => find_match_span(s, needle, case_sensitive)
            .map(|span| (String::new(), s.as_ref().to_owned(), span)),
        Value::Number(n) => find_match_span(n, needle, case_sensitive)
            .map(|span| (String::new(), n.as_ref().to_owned(), span)),
        _ => None,
    }
}

fn center_window(text: &str, match_byte: usize, before_chars: usize, max_chars: usize) -> String {
    let char_pos = text[..match_byte.min(text.len())].chars().count();
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return text.to_owned();
    }
    let start_char = char_pos.saturating_sub(before_chars);
    let mut out = String::new();
    if start_char > 0 {
        out.push('…');
    }
    for ch in text.chars().skip(start_char).take(max_chars) {
        out.push(ch);
    }
    if start_char + max_chars < total_chars {
        out.push('…');
    }
    out
}

/// Format a byte count into a clean human-readable string (`412 B`, `14.2 KiB`, `382.3 MiB`).
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MIB {
        format!("{:.1} KiB", b / KIB)
    } else if b < GIB {
        format!("{:.1} MiB", b / MIB)
    } else {
        format!("{:.2} GiB", b / GIB)
    }
}

#[cfg(test)]
#[path = "record.test.rs"]
mod tests;
