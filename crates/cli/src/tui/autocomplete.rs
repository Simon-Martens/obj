//! Cursor-local filter completions. All ranges use the input's character offsets.
use super::input::Input;
use obj_core::{CaseSensitivity, FacetOrder, FacetRequest, FileCollection, Path, Value};
use obj_loader_json::JsonLoader;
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
        collections: &[&FileCollection<JsonLoader>],
    ) {
        let was_open = self.open();
        *self = Self::default();
        let Some(ctx) = parse_completion_context(input) else {
            return;
        };
        self.range = ctx.range;
        match ctx.kind {
            CompletionKind::Field if explicit || was_open => {
                let mut fields = BTreeMap::<String, bool>::new();
                let prefix: String = ctx.prefix.case_fold().collect();
                for col in collections {
                    for f in col.known_fields() {
                        let name = crate::runner::format_field_path(&f.path);
                        if name.case_fold().collect::<String>().starts_with(&prefix) {
                            *fields.entry(name).or_default() |= f.indexed;
                        }
                    }
                }
                let mut fields = fields.into_iter().collect::<Vec<_>>();
                fields.sort_by_key(|(_, indexed)| !*indexed);
                self.items = fields
                    .into_iter()
                    .map(|(name, idx)| Item {
                        display: name.clone(),
                        insert: name,
                        hint: if idx { "[idx]".into() } else { String::new() },
                    })
                    .collect();
            }
            CompletionKind::Field => {}
            CompletionKind::Value(path) => {
                let mut req = FacetRequest::new(path.clone());
                req.prefix = Some(ctx.prefix);
                req.prefix_case = CaseSensitivity::Insensitive;
                req.limit = 12;
                req.order = FacetOrder::CountDesc;
                let targets = collections.iter().copied().filter(|col| {
                    col.indexes()
                        .any(|i| matches!(&i.target, obj_core::IndexTarget::Field(p) if p == &path))
                });
                if let Ok(page) =
                    crate::runner::collection_facets(targets, &req, &obj_core::CancelToken::none())
                        .await
                {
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
