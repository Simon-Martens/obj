//! Map matches in a folded string back to ranges in the original UTF-8 scalar.
use super::{
    CaseSensitivity, MatchSpan,
    predicate::Pattern,
    text::{Needle, fold_scalar},
};

/// Searchable text and the source range of each byte produced by case folding.
struct SearchText<'a> {
    text: std::borrow::Cow<'a, str>,
    map: Vec<MatchSpan>,
}
impl<'a> SearchText<'a> {
    fn new(text: &'a str, case: CaseSensitivity) -> Self {
        if case == CaseSensitivity::Sensitive {
            return Self {
                text: text.into(),
                map: Vec::new(),
            };
        }
        if text.is_ascii() {
            return Self {
                text: text.to_ascii_lowercase().into(),
                map: Vec::new(),
            };
        }
        let mut folded = String::new();
        let mut map = Vec::new();
        for (start, c) in text.char_indices() {
            fold_scalar(c, |ch| folded.push(ch));
            map.resize(
                folded.len(),
                MatchSpan {
                    start,
                    end: start + c.len_utf8(),
                },
            );
        }
        Self {
            text: folded.into(),
            map,
        }
    }
    fn span(&self, start: usize, end: usize) -> MatchSpan {
        assert!(start < end && end <= self.text.len());
        if self.map.is_empty() {
            MatchSpan { start, end }
        } else {
            MatchSpan {
                start: self.map[start].start,
                end: self.map[end - 1].end,
            }
        }
    }
}

/// Retain the first distinct ranges and detect an actual omitted match.
fn bounded(iter: impl Iterator<Item = MatchSpan>, limit: usize) -> (Vec<MatchSpan>, bool) {
    let mut out: Vec<MatchSpan> = Vec::new();
    for span in iter {
        if let Some(last) = out.last_mut()
            && span.start < last.end
        {
            last.end = last.end.max(span.end);
            continue;
        }
        if out.len() == limit {
            return (out, true);
        }
        out.push(span);
    }
    (out, false)
}

pub(super) fn literal(text: &str, needle: &Needle, limit: usize) -> (Vec<MatchSpan>, bool) {
    let source = SearchText::new(text, needle.case);
    let search = if needle.case == CaseSensitivity::Sensitive {
        needle.literal
    } else {
        needle.folded()
    };
    bounded(
        source
            .text
            .match_indices(search)
            .map(|(i, s)| source.span(i, i + s.len())),
        limit,
    )
}

pub(super) fn regex(text: &str, re: &regex::Regex, limit: usize) -> (Vec<MatchSpan>, bool) {
    bounded(
        re.find_iter(text).map(|m| MatchSpan {
            start: m.start(),
            end: m.end(),
        }),
        limit,
    )
}

pub(super) fn pattern(text: &str, pattern: &Pattern, limit: usize) -> (Vec<MatchSpan>, bool) {
    let source = SearchText::new(text, pattern.case);
    let mut pos = 0;
    bounded(
        pattern.parts().iter().map(|p| {
            let start = pos
                + source.text[pos..]
                    .find(p)
                    .expect("matched pattern fragment");
            pos = start + p.len();
            source.span(start, pos)
        }),
        limit,
    )
}

pub(super) fn window(
    text: &str,
    spans: &mut Vec<MatchSpan>,
    limit: usize,
) -> (Option<String>, usize, bool) {
    if limit == 0 {
        return (None, 0, false);
    }
    if text.len() <= limit {
        return (Some(text.into()), 0, false);
    }
    let start = spans.first().map_or(0, |s| {
        let lead = limit.saturating_sub(s.end - s.start) / 2;
        text.ceil_char_boundary(s.start.saturating_sub(lead).min(text.len() - limit))
    });
    let end = text.floor_char_boundary((start + limit).min(text.len()));
    assert!(text.is_char_boundary(start) && text.is_char_boundary(end) && start <= end);
    spans.retain_mut(|s| {
        if start <= s.start && s.end <= end {
            s.start -= start;
            s.end -= start;
            true
        } else {
            false
        }
    });
    let slice = &text[start..end];
    debug_assert!(spans.iter().all(|s| s.start <= s.end
        && s.end <= slice.len()
        && slice.is_char_boundary(s.start)
        && slice.is_char_boundary(s.end)));
    (Some(slice.into()), start, true)
}
