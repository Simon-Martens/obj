//! Cursor-local filter completions. All ranges use the input's character offsets.
use super::input::Input;
use obj_core::{CaseSensitivity, FacetOrder, FacetRequest, FileCollection, Path, PathStep, Value};
use obj_loader_json::{JsonIndex, JsonLoader};
use std::{collections::BTreeMap, ops::Range};
use unicode_casefold::UnicodeCaseFold;

#[derive(Debug, PartialEq)]
/// Dictionary to search at the editing cursor.
enum CompletionKind {
    Tag,
    Field,
    Value(Path),
}
#[derive(Debug)]
/// Typed prefix and complete token range, including surrounding quotes.
struct Context {
    kind: CompletionKind,
    prefix: String,
    quoted: bool,
    pattern: bool,
    after_connector: bool,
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

/// Scanner result for the clause ending at the cursor.
struct ClauseScan {
    start: usize,
    op: Option<(usize, usize)>,
    after_connector: bool,
}

/// Match an ASCII keyword at `pos` with word boundaries on both sides.
fn match_sort_by_at(s: &str, pos: usize, cursor: usize) -> Option<usize> {
    if pos > 0 {
        let prev = s[..pos].chars().next_back()?;
        if prev.is_alphanumeric() || matches!(prev, '_' | '.') {
            return None;
        }
    }
    let tail = &s[pos..cursor];
    if tail.len() < 4 || !tail.is_char_boundary(4) || !tail[..4].eq_ignore_ascii_case("SORT") {
        return None;
    }
    let after_sort = &tail[4..];
    let ws1 = after_sort.len() - after_sort.trim_start().len();
    if ws1 == 0 {
        return None;
    }
    let by_tail = &after_sort[ws1..];
    if by_tail.len() < 2 || !by_tail.is_char_boundary(2) || !by_tail[..2].eq_ignore_ascii_case("BY")
    {
        return None;
    }
    let after_by = &by_tail[2..];
    let ws2 = after_by.len() - after_by.trim_start().len();
    if ws2 == 0 {
        return None;
    }
    Some(pos + 4 + ws1 + 2 + ws2)
}

/// Locate the current predicate or `SORT BY` clause, ignoring operators inside string literals.
fn scan_clause(s: &str, cursor: usize) -> ClauseScan {
    let mut pos = 0;
    let mut start = 0;
    let mut op = None;
    let mut quote = None;
    let mut escaped = false;
    let mut paren_depth = 0usize;
    let mut in_sort_by = false;
    let mut after_connector = false;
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
        } else if paren_depth == 0
            && !in_sort_by
            && let Some(after_sort_by) = match_sort_by_at(s, pos, cursor)
        {
            pos = after_sort_by;
            start = pos;
            op = None;
            in_sort_by = true;
            after_connector = true;
            continue;
        } else if in_sort_by && ch == ',' {
            pos += 1;
            start = pos;
            op = None;
            after_connector = true;
            continue;
        } else if !in_sort_by && (tail.starts_with("&&") || tail.starts_with("||")) {
            pos += 2;
            start = pos;
            op = None;
            after_connector = true;
            continue;
        } else if ch == '(' {
            paren_depth += 1;
            if !in_sort_by {
                start = pos + 1;
                op = None;
                after_connector = true;
            }
        } else if ch == ')' {
            paren_depth = paren_depth.saturating_sub(1);
        } else if !in_sort_by
            && op.is_none()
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
    ClauseScan {
        start,
        op,
        after_connector,
    }
}

fn parse_completion_context(input: &Input) -> Option<Context> {
    let s = &input.text;
    let cursor = input.byte_at(input.cursor);
    let scan = scan_clause(s, cursor);
    let (kind, begin) = match scan.op {
        Some((op_start, end)) => (
            CompletionKind::Value(s[scan.start..op_start].trim().parse().ok()?),
            end,
        ),
        None => (CompletionKind::Field, scan.start),
    };
    let typed = s[begin..cursor].trim_start();
    let begin = cursor - typed.len();
    let mut end = cursor;
    let (kind, typed) = if matches!(kind, CompletionKind::Field)
        && let Some(prefix) = typed.strip_prefix('#')
    {
        (CompletionKind::Tag, prefix)
    } else {
        (kind, typed)
    };
    let quoted = matches!(kind, CompletionKind::Value(_) | CompletionKind::Tag)
        && typed.starts_with(['\'', '"']);
    let prefix = if quoted {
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
            .any(|c| c.is_whitespace() || "()&|=<>~!?,".contains(c))
        {
            return None;
        }
        end += s[cursor..]
            .find(|c: char| c.is_whitespace() || "()&|=<>~!?,".contains(c))
            .unwrap_or(s.len() - cursor);
        typed.to_owned()
    };
    Some(Context {
        kind,
        prefix,
        quoted,
        pattern: scan
            .op
            .is_some_and(|(i, op_end)| s[i..op_end].contains('~')),
        after_connector: scan.after_connector,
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
        *self = Self::default();
        let Some(ctx) = parse_completion_context(input) else {
            return;
        };
        self.range = ctx.range;
        match ctx.kind {
            CompletionKind::Field if explicit || !ctx.prefix.is_empty() || ctx.after_connector => {
                self.items = field_items(index, selected, &ctx.prefix);
            }
            CompletionKind::Field => {}
            CompletionKind::Tag => {
                let names: Vec<_> = selected.iter().map(String::as_str).collect();
                let prefix: String = ctx.prefix.case_fold().collect();
                self.items = index
                    .tag_counts_sync(Some(&names))
                    .into_iter()
                    .filter(|(tag, _)| tag.case_fold().collect::<String>().starts_with(&prefix))
                    .take(12)
                    .map(|(tag, count)| {
                        let insert = format_tag_token(&tag);
                        Item {
                            display: insert.clone(),
                            insert,
                            hint: format!("({count})"),
                        }
                    })
                    .collect();
            }
            CompletionKind::Value(path) => {
                let mut targets = std::collections::BTreeSet::new();
                for name in selected {
                    value_targets(index, name, &path, 0, &mut targets);
                }
                if targets.is_empty() {
                    return;
                }
                // `FacetRequest::prefix` restricts results to string/id/relation keys, so skip it
                // whenever the typed prefix can match numbers, booleans, null, or temporal/IP keys.
                let use_server_prefix =
                    ctx.quoted || ctx.pattern || !could_be_non_string(&ctx.prefix);
                let client_filter = !use_server_prefix && !ctx.prefix.is_empty();
                let mut req = FacetRequest::new(path.clone());
                req.prefix = use_server_prefix.then(|| ctx.prefix.clone());
                req.prefix_case = CaseSensitivity::Insensitive;
                req.include_null = !ctx.quoted && !ctx.pattern;
                req.limit = 12;
                req.order = FacetOrder::CountDesc;
                let mut pages = Vec::new();
                let local_limit = if targets.len() == 1 && !client_filter {
                    req.limit
                } else {
                    usize::MAX
                };
                for (name, target_path) in targets {
                    let local = FacetRequest {
                        path: target_path,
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
                let merge_req = if client_filter {
                    FacetRequest {
                        limit: usize::MAX,
                        ..req.clone()
                    }
                } else {
                    req.clone()
                };
                if let Ok(page) = obj_core::FacetPage::merge(pages, &merge_req) {
                    let folded_prefix: String = ctx.prefix.case_fold().collect();
                    self.items = page
                        .buckets
                        .into_iter()
                        .filter_map(|b| {
                            value_item(
                                b.value,
                                b.count,
                                ctx.quoted,
                                ctx.pattern,
                                client_filter.then_some(folded_prefix.as_str()),
                            )
                        })
                        .take(req.limit)
                        .collect();
                }
            }
        }
    }
}

/// True when an unquoted prefix can match a non-string scalar literal (number, bool, null, date, time, IP).
fn could_be_non_string(prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    if prefix.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '-' | '+' | ':'))
        || prefix.contains(':')
    {
        return true;
    }
    let folded: String = prefix.case_fold().collect();
    "true".starts_with(&folded) || "false".starts_with(&folded) || "null".starts_with(&folded)
}

/// Convert one indexed facet bucket into a query-valid completion item, optionally filtering by prefix.
fn value_item(
    value: Value,
    count: u64,
    quoted: bool,
    pattern: bool,
    folded_prefix: Option<&str>,
) -> Option<Item> {
    let (match_text, insert) = match value {
        Value::String(s)
        | Value::Id(s)
        | Value::Url(s)
        | Value::Email(s)
        | Value::File(s)
        | Value::Directory(s)
        | Value::Relation { id: s, .. } => {
            let insert = quoted_value(&s, pattern);
            (s.into_owned(), insert)
        }
        Value::Number(n) if !quoted && !pattern => {
            let text = n.into_owned();
            (text.clone(), text)
        }
        Value::Bool(b) if !quoted && !pattern => {
            let text = if b { "true" } else { "false" }.to_owned();
            (text.clone(), text)
        }
        Value::Null if !quoted && !pattern => ("null".to_owned(), "null".to_owned()),
        Value::Date(d) if !quoted && !pattern => {
            let text = d.format();
            (text.clone(), text)
        }
        Value::Time(t) if !quoted && !pattern => {
            let text = t.format();
            (text.clone(), text)
        }
        Value::Datetime(dt) if !quoted && !pattern => {
            let text = dt.format();
            (text.clone(), text)
        }
        Value::Ip(ip) if !quoted && !pattern => {
            let text = ip.format();
            (text.clone(), text)
        }
        _ => return None,
    };
    if let Some(prefix) = folded_prefix
        && !match_text
            .case_fold()
            .collect::<String>()
            .starts_with(prefix)
    {
        return None;
    }
    Some(Item {
        display: insert.clone(),
        insert,
        hint: format!("({count})"),
    })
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
    if prefix.starts_with('@') {
        return [
            "@record.tags",
            "@record.id",
            "@record.collection",
            "@record.raw",
            "@record.ordinal",
            "@record.byte_start",
            "@record.byte_end",
            "@record.byte_length",
            "@file.path",
            "@file.name",
            "@file.size",
            "@file.created",
            "@file.modified",
        ]
        .into_iter()
        .filter(|name| name.starts_with(prefix))
        .map(|name| Item {
            display: name.into(),
            insert: name.into(),
            hint: String::new(),
        })
        .collect();
    }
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
    // Rank prefix matches ahead of substring matches, and indexed fields ahead of unindexed ones.
    fields.sort_by_key(|(_, (is_prefix, indexed, _))| (!*is_prefix, !*indexed));
    fields
        .into_iter()
        .map(|(name, (_, indexed, target))| {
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

/// Traversal state while collecting field completions across direct and relation paths.
struct FieldCursor<'a> {
    base: &'a str,
    target: &'a str,
    prefix: &'a str,
    hop_indexed: bool,
    depth: usize,
}

/// Match a formatted field path against a case-folded query prefix: `Some(true)` for prefix,
/// `Some(false)` for substring, `None` for no match.
fn match_field_name(name: &str, folded_prefix: &str) -> Option<bool> {
    let folded: String = name.case_fold().collect();
    if folded.starts_with(folded_prefix) {
        Some(true)
    } else if !folded_prefix.is_empty() && folded.contains(folded_prefix) {
        Some(false)
    } else {
        None
    }
}

/// Expand only the branch being typed so cyclic schemas cannot flood the menu.
fn complete_fields(
    index: &JsonIndex,
    col: &FileCollection<JsonLoader>,
    cur: FieldCursor<'_>,
    fields: &mut BTreeMap<String, (bool, bool, String)>,
) {
    for f in col.known_fields() {
        let name = format!("{}{}", cur.base, crate::runner::format_field_path(&f.path));
        if let Some(is_prefix) = match_field_name(&name, cur.prefix) {
            let entry = fields.entry(name).or_default();
            entry.0 |= is_prefix;
            entry.1 |= cur.hop_indexed && f.indexed;
            if entry.2.is_empty() {
                entry.2 = cur.target.to_owned();
            }
        }
    }
    let rest = cur
        .prefix
        .strip_prefix(&cur.base.case_fold().collect::<String>());
    for (path, names) in col.relations() {
        let name = format!("{}{}", cur.base, crate::runner::format_field_path(path));
        if let Some(is_prefix) = match_field_name(&name, cur.prefix) {
            let entry = fields.entry(name).or_default();
            entry.0 |= is_prefix;
            entry.2 = names.join("|");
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
                || (p
                    .0
                    .iter()
                    .all(|s| matches!(s, PathStep::Key(_) | PathStep::Each))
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

/// Format a record tag in query `#tag` / `#"..."` syntax.
pub(super) fn format_tag_token(tag: &str) -> String {
    let quote = tag
        .chars()
        .any(|ch| ch.is_whitespace() || "()&|=<>~!?,'\"#".contains(ch));
    if quote {
        format!("#{}", quoted_value(tag, false))
    } else {
        format!("#{tag}")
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
