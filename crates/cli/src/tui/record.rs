//! Structured JSON tree rows, column extraction, and FTS snippet highlighting.

use obj_core::{MatchEvidence, MatchSpan, PathStep, Target};
use std::collections::{BTreeMap, BTreeSet};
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
    Domain,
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
    pub highlight_spans: Vec<MatchSpan>,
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

    /// Build visible rows with query evidence or an explicit inspector find override.
    pub fn build_rows(
        &self,
        value: &Value,
        evidence: Option<&MatchEvidence>,
        find: &str,
        case: bool,
    ) -> Vec<RecordRow> {
        let mut fields = BTreeMap::<&FieldPath, Vec<MatchSpan>>::new();
        for m in evidence.into_iter().flat_map(|e| &e.matches) {
            if let Target::Data(path) = &m.target {
                fields
                    .entry(path)
                    .or_default()
                    .extend(m.spans.iter().map(|s| MatchSpan {
                        start: s.start + m.value_start,
                        end: s.end + m.value_start,
                    }));
            }
        }
        let mut tree = Tree {
            state: self,
            fields,
            find,
            case,
            rows: Vec::new(),
        };
        let mut path = FieldPath::default();
        if let Value::Object(map) = value
            && !tree.fields.contains_key(&path)
        {
            for (key, v) in map {
                tree.child(&mut path, PathStep::Key(key.clone()), key, v, 0);
            }
        } else {
            tree.walk(&mut path, "$value", value, 0);
        }
        tree.rows
    }
}
/// Concrete paths distinguish identically named leaves and keys containing punctuation.
struct Tree<'a> {
    state: &'a RecordDetailState,
    fields: BTreeMap<&'a FieldPath, Vec<MatchSpan>>,
    find: &'a str,
    case: bool,
    rows: Vec<RecordRow>,
}
impl Tree<'_> {
    fn child(
        &mut self,
        path: &mut FieldPath,
        step: PathStep,
        label: &str,
        value: &Value,
        depth: usize,
    ) {
        path.0.push(step);
        self.walk(path, label, value, depth);
        path.0.pop();
    }
    fn cell(value: &Value, folded: bool) -> (ValueKind, String) {
        match value {
            Value::Object(m) => (ValueKind::Container, format!("{{{} keys}}", m.len())),
            Value::Array(a) => {
                let generic = format!("[{} items]", a.len());
                let preview = compact_scalar(value);
                (
                    ValueKind::Container,
                    if a.is_empty() {
                        "[]".into()
                    } else if folded && preview != generic {
                        format!("[{}]  {preview}", a.len())
                    } else {
                        generic
                    },
                )
            }
            Value::Date(_)
            | Value::Time(_)
            | Value::Datetime(_)
            | Value::Ip(_)
            | Value::Cidr(_)
            | Value::DatePeriod(_)
            | Value::TemporalMacro(_) => (ValueKind::Domain, compact_scalar(value)),
            Value::String(_)
            | Value::Id(_)
            | Value::Url(_)
            | Value::Email(_)
            | Value::File(_)
            | Value::Directory(_)
            | Value::Relation { .. } => (ValueKind::String, compact_scalar(value)),
            Value::Number(_) => (ValueKind::Number, compact_scalar(value)),
            Value::Null => (ValueKind::Null, "null".into()),
            Value::Bool(b) => (ValueKind::Bool, b.to_string()),
        }
    }
    fn walk(&mut self, path: &mut FieldPath, label: &str, value: &Value, depth: usize) {
        if self.rows.len() >= MAX_TREE_ROWS || depth > MAX_TREE_DEPTH {
            return;
        }
        let branch = match value {
            Value::Object(m) if !m.is_empty() => Some(false),
            Value::Array(a) if !a.is_empty() => Some(true),
            _ => None,
        }
        .map(|array| {
            let key = path.to_string();
            let folded = self.state.is_folded(&key, array);
            (key, array, folded)
        });
        let folded = branch.as_ref().is_some_and(|b| b.2);
        let (kind, text) = Self::cell(value, folded);
        let (matched, mut ranges) = if self.find.is_empty() {
            (
                self.fields.contains_key(path),
                self.fields.get(path).cloned().unwrap_or_default(),
            )
        } else {
            let m = find_match_span(&text, self.find, self.case);
            (
                m.is_some(),
                m.into_iter()
                    .map(|(start, end)| MatchSpan { start, end })
                    .collect(),
            )
        };
        ranges.sort_by_key(|s| (s.start, s.end));
        self.rows.push(RecordRow {
            label: label.into(),
            value: text,
            kind,
            depth,
            matched,
            highlight_spans: ranges,
            branch,
        });
        if folded {
            return;
        }
        match value {
            Value::Object(m) => {
                for (k, v) in m {
                    self.child(path, PathStep::Key(k.clone()), k, v, depth + 1);
                    if self.rows.len() == MAX_TREE_ROWS {
                        break;
                    }
                }
            }
            Value::Array(a) => {
                for (i, v) in a.iter().enumerate() {
                    self.child(
                        path,
                        PathStep::Index(i as u32),
                        &format!("[{i}]"),
                        v,
                        depth + 1,
                    );
                    if self.rows.len() == MAX_TREE_ROWS {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
}

/// Full Unicode case-folding matching `obj-core`'s insensitive FTS semantics.
pub fn fold_text(text: &str) -> String {
    text.case_fold_with(Variant::Full, Locale::NonTurkic)
        .collect()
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

/// Decode raw hit bytes for the preview and detail views.
pub fn decode_hit_value(hit: &OwnedHit) -> Option<Value> {
    debug_assert!(hit.value.is_none());
    let bytes = hit.payload.as_deref()?;
    let loader = JsonLoader::new(hit.path.parent().unwrap_or(hit.path.as_path()))
        .or_else(|_| JsonLoader::new("."))
        .ok()?;
    let file_hit = FileHit {
        tags: obj_core::RecordTags::from_strings(&hit.tags),
        is_raw_fallback: false,
        id: &hit.id,
        handle: hit.handle,
        ordinal: hit.ordinal,
        path: std::borrow::Cow::Borrowed(&hit.path),
        range: hit.range.clone(),
        version: hit.version,
    };
    let mut scratch = Default::default();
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

/// A visible single-line snippet with ranges relative to its prefixed display text.
pub fn hit_snippet(
    hit: &OwnedHit,
    parsed: Option<&Value>,
    width: usize,
) -> (String, Vec<MatchSpan>) {
    let matched = hit
        .evidence
        .as_ref()
        .and_then(|e| e.matches.iter().find_map(|m| Some((m, m.value.as_ref()?))));
    let Some((m, value)) = matched else {
        return (
            parsed
                .map(summarize_value)
                .unwrap_or_else(|| hit.path.display().to_string()),
            Vec::new(),
        );
    };
    let label = m.target.to_string();
    let mut out = format!(
        "{}: ",
        label
            .chars()
            .take(width.saturating_sub(6).min(18))
            .collect::<String>()
    );
    let available = width.saturating_sub(out.chars().count()).max(1);
    let at = m.spans.first().map_or(0, |s| s.start);
    let start = if value.chars().count() <= available {
        0
    } else {
        value[..at]
            .char_indices()
            .rev()
            .nth(available / 4)
            .map_or(0, |(i, _)| i)
    };
    if start != 0 {
        out.push('…');
    }
    let offset = out.len();
    let end = start
        + value[start..]
            .char_indices()
            .nth(available)
            .map_or(value.len() - start, |(i, _)| i);
    out.push_str(&value[start..end].replace(['\n', '\r', '\t'], " "));
    if end < value.len() {
        out.push('…');
    }
    let ranges = m
        .spans
        .iter()
        .filter_map(|s| {
            let a = s.start.max(start);
            let b = s.end.min(end);
            (a <= b).then(|| MatchSpan {
                start: offset + (a - start),
                end: offset + (b - start),
            })
        })
        .collect();
    (out, ranges)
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
