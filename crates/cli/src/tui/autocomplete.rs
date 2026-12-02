//! Cursor-local filter completions. All ranges use the input's character offsets.
use super::input::Input;
use obj_core::{CaseSensitivity, FacetOrder, FacetRequest, FileCollection, Path, PathStep, Value};
use obj_loader_json::{JsonIndex, JsonLoader};
use std::{collections::BTreeMap, ops::Range};
use unicode_casefold::UnicodeCaseFold;

#[derive(Debug, PartialEq)]
/// Dictionary to search at the editing cursor.
enum CompletionKind {
    Field,
    Value(Path),
}
#[derive(Debug)]
/// Typed prefix and complete token range, including surrounding quotes.
struct Context {
    kind: CompletionKind,
    prefix: String,
    pattern: bool,
    range: Range<usize>,
}
/// A display row and its corresponding query-language insertion.
pub(super) struct Item {
    pub display: String,
    pub insert: String,
    pub hint: String,
}
#[derive(Default)]
/// Popup selection and the range to replace on acceptance.
pub(super) struct AutocompleteState {
    pub items: Vec<Item>,
    pub selected: usize,
    range: Range<usize>,
}

/// Locate the current predicate, ignoring operators inside string literals and bracket keys.
fn find_operator(s: &str, cursor: usize) -> (usize, Option<(usize, usize)>) {
    let mut pos = 0;
    let mut start = 0;
    let mut op = None;
    let mut quote = None;
    let mut escaped = false;
    while pos < cursor {
        let tail = &s[pos..cursor];
        let ch = tail.chars().next().unwrap();
        if escaped {
            escaped = false;
        } else if let Some(q) = quote {
            if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if tail.starts_with("&&") || tail.starts_with("||") {
            pos += 2;
            start = pos;
            op = None;
            continue;
        } else if ch == '(' {
            start = pos + 1;
            op = None;
        } else if op.is_none()
            && let Some(symbol) = [
                "?!~i", "?!~", "?~i", "?!=", "?<=", "?>=", "!~i", "?=", "?~", "?<", "?>", "!~",
                "!=", "~i", "<=", ">=", "=", "~", "<", ">",
            ]
            .iter()
            .find(|x| tail.starts_with(**x))
        {
            op = Some((pos, pos + symbol.len()));
            pos += symbol.len();
            continue;
        }
        pos += ch.len_utf8();
    }
    (start, op)
}
fn parse_completion_context(input: &Input) -> Option<Context> {
    let s = &input.text;
    let cursor = input.byte_at(input.cursor);
    let (start, op) = find_operator(s, cursor);
    let (kind, begin) = match op {
        Some((op_start, end)) => (
            CompletionKind::Value(s[start..op_start].trim().parse().ok()?),
            end,
        ),
        None => (CompletionKind::Field, start),
    };
    let typed = s[begin..cursor].trim_start();
    let begin = cursor - typed.len();
    let mut end = cursor;
    let prefix = if matches!(kind, CompletionKind::Value(_)) && typed.starts_with(['\'', '"']) {
        let q = typed.chars().next()?;
        let mut value = String::new();
        let mut chars = typed[1..].chars();
        while let Some(c) = chars.next() {
            if c == q {
                return None;
            }
            if c == '\\' {
                value.push(match chars.next()? {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    e => e,
                });
            } else {
                value.push(c);
            }
        }
        let mut escape = false;
        for c in s[cursor..].chars() {
            end += c.len_utf8();
            if escape {
                escape = false
            } else if c == '\\' {
                escape = true
            } else if c == q {
                break;
            }
        }
        value
    } else {
        if typed
            .chars()
            .any(|c| c.is_whitespace() || "()&|=<>~!?".contains(c))
        {
            return None;
        }
        end += s[cursor..]
            .find(|c: char| c.is_whitespace() || "()&|=<>~!?".contains(c))
            .unwrap_or(s.len() - cursor);
        typed.to_owned()
    };
    Some(Context {
        kind,
        prefix,
        pattern: op.is_some_and(|(i, op_end)| s[i..op_end].contains('~')),
        range: s[..begin].chars().count()..s[..end].chars().count(),
    })
}

impl AutocompleteState {
    pub fn open(&self) -> bool {
        !self.items.is_empty()
    }

    pub fn accept(&mut self, input: &mut Input) {
        if let Some(item) = self.items.get(self.selected) {
            input.replace(self.range.start, self.range.end, &item.insert);
        }
        *self = Self::default();
    }

    pub fn step(&mut self, down: bool) {
        if down {
            self.selected = (self.selected + 1) % self.items.len();
        } else {
            self.selected = (self.selected + self.items.len() - 1) % self.items.len();
        }
    }

    pub async fn update(
        &mut self,
        input: &Input,
        explicit: bool,
        index: &JsonIndex,
        selected: &[String],
    ) {
        let was_open = self.open();
        *self = Self::default();
        let Some(ctx) = parse_completion_context(input) else {
            return;
        };
        self.range = ctx.range;
        match ctx.kind {
            CompletionKind::Field if explicit || was_open => {
                self.items = field_items(index, selected, &ctx.prefix);
            }
            CompletionKind::Field => {}
            CompletionKind::Value(path) => {
                let mut req = FacetRequest::new(path.clone());
                req.prefix = Some(ctx.prefix);
                req.prefix_case = CaseSensitivity::Insensitive;
                req.limit = 12;
                req.order = FacetOrder::CountDesc;
                let mut targets = std::collections::BTreeSet::new();
                for name in selected {
                    value_targets(index, name, &path, 0, &mut targets);
                }
                let mut pages = Vec::new();
                let local_limit = if targets.len() == 1 {
                    req.limit
                } else {
                    usize::MAX
                };
                for (name, path) in targets {
                    let local = FacetRequest {
                        path,
                        limit: local_limit,
                        ..req.clone()
                    };
                    if let Ok(page) = index
                        .facets_cancellable(&name, &local, &obj_core::CancelToken::none())
                        .await
                    {
                        pages.push(page);
                    }
                }
                if let Ok(page) = obj_core::FacetPage::merge(pages, &req) {
                    self.items = page
                        .buckets
                        .into_iter()
                        .filter_map(|b| {
                            let (Value::String(s) | Value::Id(s) | Value::Relation { id: s, .. }) =
                                b.value
                            else {
                                return None;
                            };
                            let insert = quoted_value(&s, ctx.pattern);
                            Some(Item {
                                display: insert.clone(),
                                insert,
                                hint: format!("({})", b.count),
                            })
                        })
                        .collect();
                }
            }
        }
    }
}

fn path_keys(steps: &[PathStep]) -> impl Iterator<Item = &str> {
    steps.iter().filter_map(|s| match s {
        PathStep::Key(name) => Some(name.as_str()),
        _ => None,
    })
}

fn keys_fold_eq(a: &[PathStep], b: &[PathStep]) -> bool {
    let mut ak = path_keys(a);
    let mut bk = path_keys(b);
    loop {
        match (ak.next(), bk.next()) {
            (Some(x), Some(y)) if x.case_fold().eq(y.case_fold()) => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// Match a typed dotted prefix against a relation path, normalizing `[*]`/`[i]` and key casing.
/// Returns `(formatted_prefix_with_dot, is_positional)`.
fn match_relation_prefix(rest: &str, rel: &Path) -> Option<(String, bool)> {
    for (dot, ch) in rest.char_indices() {
        if ch != '.' {
            continue;
        }
        let Ok(mut parsed) = rest[..dot].parse::<Path>() else {
            continue;
        };
        if !keys_fold_eq(&parsed.0, &rel.0) {
            continue;
        }
        let positional = parsed.0.iter().any(|s| matches!(s, PathStep::Index(_)));
        let mut canonical = path_keys(&rel.0);
        for step in &mut parsed.0 {
            if let PathStep::Key(name) = step {
                *name = canonical.next().expect("key counts matched").to_owned();
            }
        }
        return Some((
            format!("{}.", crate::runner::format_field_path(&parsed)),
            positional,
        ));
    }
    None
}

fn field_items(index: &JsonIndex, selected: &[String], prefix: &str) -> Vec<Item> {
    let mut fields = BTreeMap::new();
    let prefix: String = prefix.case_fold().collect();
    for name in selected {
        if let Some(col) = index.collection(name) {
            complete_fields(
                index,
                col,
                FieldCursor {
                    base: "",
                    target: "",
                    prefix: &prefix,
                    hop_indexed: true,
                    depth: 0,
                },
                &mut fields,
            );
        }
    }
    let mut fields = fields.into_iter().collect::<Vec<_>>();
    fields.sort_by_key(|(_, (indexed, _))| !*indexed);
    fields
        .into_iter()
        .map(|(name, (indexed, target))| {
            let hint = match (indexed, target.is_empty()) {
                (true, true) => "[idx]".into(),
                (false, true) => String::new(),
                (true, false) => format!("[idx rel->{target}]"),
                (false, false) => format!("[rel->{target}]"),
            };
            Item {
                display: name.clone(),
                insert: name,
                hint,
            }
        })
        .collect()
}

struct FieldCursor<'a> {
    base: &'a str,
    target: &'a str,
    prefix: &'a str,
    hop_indexed: bool,
    depth: usize,
}

/// Expand only the branch being typed so cyclic schemas cannot flood the menu.
fn complete_fields(
    index: &JsonIndex,
    col: &FileCollection<JsonLoader>,
    cur: FieldCursor<'_>,
    fields: &mut BTreeMap<String, (bool, String)>,
) {
    for f in col.known_fields() {
        let name = format!("{}{}", cur.base, crate::runner::format_field_path(&f.path));
        if name.case_fold().collect::<String>().starts_with(cur.prefix) {
            let entry = fields.entry(name).or_default();
            entry.0 |= cur.hop_indexed && f.indexed;
            if entry.1.is_empty() {
                entry.1 = cur.target.to_owned();
            }
        }
    }
    let rest = cur
        .prefix
        .strip_prefix(&cur.base.case_fold().collect::<String>());
    for (path, names) in col.relations() {
        let name = format!("{}{}", cur.base, crate::runner::format_field_path(path));
        if name.case_fold().collect::<String>().starts_with(cur.prefix) {
            fields.entry(name).or_default().1 = names.join("|");
        }
        let Some((next_seg, positional)) = rest
            .filter(|_| cur.depth < 2)
            .and_then(|r| match_relation_prefix(r, path))
        else {
            continue;
        };
        let path_indexed = !positional
            && col.indexes().any(|idx| {
                matches!(
                    &idx.target,
                    obj_core::IndexTarget::Field(p) if path_keys(&p.0).eq(path_keys(&path.0))
                )
            });
        let next = format!("{}{next_seg}", cur.base);
        for target in names {
            if let Some(other) = index.collection(target) {
                complete_fields(
                    index,
                    other,
                    FieldCursor {
                        base: &next,
                        target,
                        prefix: cur.prefix,
                        hop_indexed: cur.hop_indexed && path_indexed,
                        depth: cur.depth + 1,
                    },
                    fields,
                );
            }
        }
    }
}

/// Collect distinct dictionaries so repeated edges never multiply a completion count.
fn value_targets(
    index: &JsonIndex,
    name: &str,
    path: &Path,
    depth: usize,
    out: &mut std::collections::BTreeSet<(String, Path)>,
) {
    let Some(col) = index.collection(name) else {
        return;
    };
    for idx in col.indexes() {
        if let obj_core::IndexTarget::Field(p) = &idx.target
            && (p == path
                || (p.0.iter().all(|s| matches!(s, PathStep::Key(_)))
                    && path_keys(&p.0).eq(path_keys(&path.0))))
        {
            out.insert((name.to_owned(), p.clone()));
        }
    }
    if depth == 8 {
        return;
    }
    for n in 1..path.0.len() {
        let (prefix, tail) = path.0.split_at(n);
        if !matches!(tail[0], PathStep::Key(_)) {
            continue;
        }
        let tail_path = Path(tail.to_vec());
        for (rel, names) in col.relations() {
            if path_keys(&rel.0).eq(path_keys(prefix)) {
                for target in names {
                    value_targets(index, target, &tail_path, depth + 1, out);
                }
            }
        }
    }
}

/// Escape a field value according to the filter string and wildcard grammars.
fn quoted_value(s: &str, pattern: bool) -> String {
    let mut result = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => {
                result.push('\\');
                result.push(c);
            }
            '%' if pattern => result.push_str("\\%"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            c => result.push(c),
        }
    }
    result.push('"');
    result
}

#[cfg(test)]
#[path = "autocomplete.test.rs"]
mod tests;
