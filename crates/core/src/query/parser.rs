//! Filter membership grammar. Parsing owns query constants, never record data.
use crate::{
    CaseSensitivity, Error, Literal, Path, PathStep, Query, Sort, SortDirection, Term,
    model::NumberKey,
};

use super::{Comparison, Operand, Quantifier, size_literal::parse_size_literal};

/// Parse a filter into the same tree accepted by Query. A quoted leaf searches
/// all text and numeric spans, with case sensitivity. Precedence is !(), &&, ||.
pub fn parse_filter(input: &str) -> Result<Term<'static>, Error> {
    parse_filter_with(input, |_| None)
}

/// Resolve $name operands to values without interpolating them into filter text.
pub fn parse_filter_with<'a>(
    input: &str,
    parameter: impl Fn(&str) -> Option<Literal<'a>>,
) -> Result<Term<'a>, Error> {
    let mut parser = Parser {
        input,
        pos: 0,
        parameter: &parameter,
    };
    let tree = parser.or(0)?;
    parser.space();
    if !parser.rest().is_empty() {
        return Err(parser.error("unexpected text after filter"));
    }
    // One pair of parentheses can enclose both an And and an Or in the compiled tree.
    if !within_depth(&tree, 0) {
        return Err(parser.error("filter nested too deeply"));
    }
    Ok(tree)
}

/// Parse an optional membership filter followed by an optional `SORT BY <path> [ASC|DESC]` clause.
pub(super) fn parse_query_with<'a>(
    input: &str,
    parameter: impl Fn(&str) -> Option<Literal<'a>>,
) -> Result<Query<'a>, Error> {
    if input.trim().is_empty() {
        return Ok(Query::default());
    }
    let mut parser = Parser {
        input,
        pos: 0,
        parameter: &parameter,
    };
    parser.space();
    let (terms, sort) = if parser.eat_sort_by() {
        (Vec::new(), parser.sort_clauses()?)
    } else {
        let tree = parser.or(0)?;
        if !within_depth(&tree, 0) {
            return Err(parser.error("filter nested too deeply"));
        }
        parser.space();
        let sort = if parser.eat_sort_by() {
            parser.sort_clauses()?
        } else {
            Vec::new()
        };
        (vec![tree], sort)
    };
    parser.space();
    if !parser.rest().is_empty() {
        return Err(parser.error("unexpected text after filter"));
    }
    Ok(Query {
        terms,
        sort,
        ..Query::default()
    })
}

fn within_depth(term: &Term<'_>, depth: usize) -> bool {
    if depth > super::FILTER_DEPTH_MAX {
        return false;
    }
    match term {
        Term::And(terms) | Term::Or(terms) => {
            terms.iter().all(|term| within_depth(term, depth + 1))
        }
        Term::Not(term) => within_depth(term, depth + 1),
        _ => true,
    }
}

/// Byte cursor at a UTF-8 boundary. Nesting is bounded for parsed and typed requests.
struct Parser<'s, 'a> {
    input: &'s str,
    pos: usize,
    parameter: &'s dyn Fn(&str) -> Option<Literal<'a>>,
}
impl<'a> Parser<'_, 'a> {
    fn rest(&self) -> &str {
        &self.input[self.pos..]
    }

    fn error(&self, message: impl Into<String>) -> Error {
        Error::FilterSyntax {
            offset: self.pos,
            message: message.into(),
        }
    }

    fn space(&mut self) {
        loop {
            self.pos += self.rest().len() - self.rest().trim_start().len();
            if !self.rest().starts_with("//") {
                break;
            }
            self.pos += self.rest().find('\n').unwrap_or(self.rest().len());
        }
    }

    fn eat(&mut self, token: &str) -> bool {
        if self.rest().starts_with(token) {
            self.pos += token.len();
            true
        } else {
            false
        }
    }

    /// Match an ASCII keyword case-insensitively at a word boundary.
    fn eat_keyword(&mut self, keyword: &str) -> bool {
        let rest = self.rest();
        if rest.len() < keyword.len()
            || !rest.is_char_boundary(keyword.len())
            || !rest[..keyword.len()].eq_ignore_ascii_case(keyword)
        {
            return false;
        }
        let after = rest[keyword.len()..].chars().next();
        if after.is_some_and(|ch| ch.is_alphanumeric() || ch == '_' || ch == '.') {
            return false;
        }
        self.pos += keyword.len();
        true
    }

    /// Consume `SORT BY` at top level, rewinding if `sort` is a field name (e.g. `sort = 1`).
    fn eat_sort_by(&mut self) -> bool {
        let saved = self.pos;
        if !self.eat_keyword("SORT") {
            return false;
        }
        let after_sort = self.pos;
        self.space();
        if self.pos == after_sort || !self.eat_keyword("BY") {
            self.pos = saved;
            return false;
        }
        self.space();
        true
    }

    fn sort_clauses(&mut self) -> Result<Vec<Sort>, Error> {
        let mut sorts = vec![self.sort_clause()?];
        while self.eat(",") {
            self.space();
            sorts.push(self.sort_clause()?);
        }
        Ok(sorts)
    }

    /// Parse `<path> [COLLATE "locale"] [ASC|DESC]` after `SORT BY` has been consumed.
    fn sort_clause(&mut self) -> Result<Sort, Error> {
        let path = self.target()?;
        self.space();
        let collation = if self.eat_keyword("COLLATE") {
            self.space();
            let spec = self.string(false)?;
            self.space();
            Some(super::SortCollation::parse(&spec).map_err(|e| self.error(e.to_string()))?)
        } else {
            None
        };
        let direction = if self.eat_keyword("ASC") {
            SortDirection::Ascending
        } else if self.eat_keyword("DESC") {
            SortDirection::Descending
        } else {
            SortDirection::Ascending
        };
        self.space();
        Ok(Sort {
            path,
            direction,
            collation,
        })
    }

    fn require(&mut self, token: &str) -> Result<(), Error> {
        self.eat(token)
            .then_some(())
            .ok_or_else(|| self.error(format!("expected {token}")))
    }

    fn or(&mut self, depth: usize) -> Result<Term<'a>, Error> {
        let first = self.and(depth)?;
        if !self.eat("||") {
            return Ok(first);
        }
        let mut terms = vec![first];
        loop {
            terms.push(self.and(depth)?);
            if !self.eat("||") {
                return Ok(Term::Or(terms));
            }
        }
    }

    fn and(&mut self, depth: usize) -> Result<Term<'a>, Error> {
        let first = self.atom(depth)?;
        self.space();
        if !self.eat("&&") {
            return Ok(first);
        }
        let mut terms = vec![first];
        loop {
            terms.push(self.atom(depth)?);
            self.space();
            if !self.eat("&&") {
                return Ok(Term::And(terms));
            }
        }
    }

    fn atom(&mut self, depth: usize) -> Result<Term<'a>, Error> {
        if depth > super::FILTER_DEPTH_MAX {
            return Err(self.error("filter nested too deeply"));
        }
        self.space();
        let negate = self.eat("!");
        self.space();
        if self.eat("(") {
            let inner = self.or(depth + 1)?;
            self.require(")")?;
            return Ok(if negate {
                Term::Not(Box::new(inner))
            } else {
                inner
            });
        }
        if negate {
            return Err(self.error("expected ( after !"));
        }
        if self.eat("/") {
            return self.regex(None);
        }
        if self.rest().starts_with(['"', '\'']) {
            return self.fts_leaf(None);
        }
        if let Some(term) = self.try_named_fts()? {
            return Ok(term);
        }
        if self.eat("#") {
            return self.tag_leaf();
        }
        let path = self.target()?;
        self.space();
        let mut modifier = self.parse_modifier()?;
        self.space();
        // A bare metadata :null is the original shorthand for equality to null.
        if path.metadata().is_some()
            && modifier == Some(super::Modifier::Null)
            && !self.rest().starts_with(['?', '=', '!', '<', '>', '~'])
        {
            return Ok(Term::Predicate {
                path,
                comparison: Comparison::Eq,
                quantifier: Quantifier::All,
                operand: Operand::Literal(Literal::Null),
            });
        }
        let quantifier = if self.eat("?") {
            Quantifier::Any
        } else {
            Quantifier::All
        };
        let comparison = if path.metadata() == Some(crate::MetadataField::RecordTags)
            && modifier.is_none()
            && self.eat_word_op("=i")
        {
            modifier = Some(super::Modifier::Lower);
            Comparison::Eq
        } else {
            self.comparison_operator()?
        };
        self.space();
        let operand = if path.metadata() == Some(crate::MetadataField::RecordTags)
            && self.rest().starts_with('[')
        {
            self.tag_array_operand(comparison.is_contains())?
        } else {
            self.operand(comparison.is_contains())?
        };
        Ok(match modifier {
            Some(modifier) => Term::ModifiedPredicate {
                path,
                modifier,
                comparison,
                quantifier,
                operand,
            },
            None => Term::Predicate {
                path,
                comparison,
                quantifier,
                operand,
            },
        })
    }

    /// A tag list is ordered. Preserve ordinary field paths with a bracketed first step.
    fn tag_array_operand(&mut self, pattern: bool) -> Result<Operand<'a>, Error> {
        let start = self.pos;
        self.require("[")?;
        self.space();
        let mut items = Vec::new();
        if !self.eat("]") {
            loop {
                if !self.rest().starts_with(['"', '\'']) {
                    self.pos = start;
                    return self.operand(pattern);
                }
                items.push(Literal::String(self.string(false)?.into()));
                self.space();
                if self.eat("]") {
                    break;
                }
                self.require(",")?;
                self.space();
            }
        }
        if self.rest().starts_with(['.', '[']) {
            self.pos = start;
            return self.operand(pattern);
        }
        Ok(Operand::Literal(Literal::Array(items)))
    }

    fn tag_leaf(&mut self) -> Result<Term<'a>, Error> {
        let tag = if self.rest().starts_with(['"', '\'']) {
            let value = self.string(false)?;
            if !crate::is_valid_tag(&value) {
                return Err(self.error("invalid tag name"));
            }
            value
        } else {
            let start = self.pos;
            while let Some(ch) = self.rest().chars().next() {
                if ch.is_whitespace() || "()&|=<>~!?,'\"#".contains(ch) {
                    break;
                }
                self.pos += ch.len_utf8();
            }
            let raw = &self.input[start..self.pos];
            if !crate::is_valid_tag(raw) {
                return Err(self.error("expected valid tag name after #"));
            }
            raw.to_owned()
        };
        Ok(Term::Predicate {
            path: crate::Target::Metadata(crate::MetadataField::RecordTags),
            comparison: Comparison::Eq,
            quantifier: Quantifier::Any,
            operand: Operand::Literal(Literal::String(tag.into())),
        })
    }
    fn try_named_fts(&mut self) -> Result<Option<Term<'a>>, Error> {
        let name = self.word();
        let Some(after) = self
            .rest()
            .get(name.len()..)
            .and_then(|s| s.strip_prefix(':'))
        else {
            return Ok(None);
        };
        let is_quote = after.starts_with(['"', '\'']);
        let is_regex = after.starts_with('/');
        if !is_quote && !is_regex {
            return Ok(None);
        }
        if !crate::is_valid_fts_index_name(name) {
            return Err(self.error("invalid FTS index name"));
        }
        let index = Some(name.to_owned());
        self.pos += name.len() + 1; // Consume `<name>:`.
        if is_quote {
            return self.fts_leaf(index).map(Some);
        }
        assert!(self.eat("/"));
        self.regex(index).map(Some)
    }

    fn fts_leaf(&mut self, index: Option<String>) -> Result<Term<'a>, Error> {
        let needle = self.string(false)?;
        if needle.is_empty() {
            return Err(Error::EmptyNeedle);
        }
        let case = if self.eat(":") {
            if !self.eat_keyword("insensitive") && !self.eat_keyword("i") {
                return Err(self.error("expected :i or :insensitive"));
            }
            CaseSensitivity::Insensitive
        } else {
            CaseSensitivity::Sensitive
        };
        Ok(Term::Fts {
            needle,
            case,
            index,
        })
    }

    fn parse_modifier(&mut self) -> Result<Option<super::Modifier>, Error> {
        if !self.eat(":") {
            return Ok(None);
        }
        use super::Modifier::*;
        [
            ("exists", Exists),
            ("null", Null),
            ("length", Length),
            ("lower", Lower),
        ]
        .into_iter()
        .find(|(name, _)| self.eat_keyword(name))
        .map(|(_, modifier)| Some(modifier))
        .ok_or_else(|| self.error("unknown query modifier"))
    }

    fn comparison_operator(&mut self) -> Result<Comparison, Error> {
        use Comparison::*;
        if self.eat_word_op("!~i") {
            return Ok(NotContainsInsensitive);
        }
        if self.eat_word_op("~i") {
            return Ok(ContainsInsensitive);
        }
        [
            ("!=", Ne),
            ("!~", NotContains),
            ("<=", Le),
            (">=", Ge),
            ("=", Eq),
            ("<", Lt),
            (">", Gt),
            ("~", Contains),
        ]
        .into_iter()
        .find_map(|(token, op)| self.eat(token).then_some(op))
        .ok_or_else(|| self.error("expected comparison operator"))
    }

    /// Consume escaped delimiters in pairs so a doubled backslash stays a regex escape.
    fn regex(&mut self, index: Option<String>) -> Result<Term<'a>, Error> {
        let mut pattern = String::new();
        loop {
            let ch = self
                .rest()
                .chars()
                .next()
                .ok_or_else(|| self.error("unterminated regex"))?;
            self.pos += ch.len_utf8();
            match ch {
                '/' => break,
                '\\' => {
                    let next = self
                        .rest()
                        .chars()
                        .next()
                        .ok_or_else(|| self.error("unterminated regex escape"))?;
                    self.pos += next.len_utf8();
                    if next != '/' {
                        pattern.push(ch);
                    }
                    pattern.push(next);
                }
                _ => pattern.push(ch),
            }
            if pattern.len() > super::regex::MAX_PATTERN_BYTES {
                return Err(self.error("regex exceeds 4096 bytes"));
            }
        }
        let mut flags = super::RegexFlags::default();
        while let Some(flag) = self
            .rest()
            .as_bytes()
            .first()
            .filter(|b| b.is_ascii_alphabetic())
        {
            match flag {
                b'i' => flags.case_insensitive = true,
                b'm' => flags.multi_line = true,
                b's' => flags.dot_matches_new_line = true,
                _ => return Err(self.error("unknown regex flag")),
            }
            self.pos += 1;
        }
        Ok(Term::FtsRegex {
            pattern,
            flags,
            index,
        })
    }

    fn eat_word_op(&mut self, token: &str) -> bool {
        let Some(after) = self.rest().strip_prefix(token) else {
            return false;
        };
        // An adjacent RHS path beginning with i belongs to the case-sensitive operator.
        if after
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '.'))
        {
            return false;
        }
        self.pos += token.len();
        true
    }

    fn word(&self) -> &str {
        let rest = self.rest();
        let end = rest
            .find(|c: char| c.is_whitespace() || ":(),!<>=~?&|[]'\"{}".contains(c))
            .unwrap_or(rest.len());
        let word = &rest[..end];
        word.split_once("//").map_or(word, |(prefix, _)| prefix)
    }

    fn try_temporal_macro(&mut self) -> Result<Option<crate::TemporalMacro>, Error> {
        if let Some(raw) = self.rest().strip_prefix('@') {
            let len = raw
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
                .unwrap_or(raw.len());
            if let Some(anchor) = crate::TemporalAnchor::parse(&raw[..len]) {
                self.pos += len + 1;
                self.space();
                let mut offset = 0i128;
                while self.rest().starts_with(['+', '-']) {
                    let negative = self.eat("-");
                    if !negative {
                        self.require("+")?;
                    }
                    self.space();
                    let word = self
                        .rest()
                        .split(|c: char| !c.is_ascii_alphanumeric())
                        .next()
                        .unwrap_or("");
                    let d = crate::model::parse_duration_ns(word)
                        .ok_or_else(|| self.error("invalid duration"))?;
                    offset = offset
                        .checked_add(if negative { -d } else { d })
                        .ok_or_else(|| self.error("duration overflow"))?;
                    self.pos += word.len();
                    self.space();
                }
                return Ok(Some(crate::TemporalMacro {
                    anchor,
                    offset_ns: offset,
                }));
            }
        }
        Ok(None)
    }

    fn try_domain_literal(&mut self) -> Result<Option<Literal<'a>>, Error> {
        let rest = self.rest();
        if !rest
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_hexdigit() || *b == b':')
        {
            return Ok(None);
        }
        let token = rest
            .split(|c: char| c.is_whitespace() || "(),!<>=~?&|[]'\"{}".contains(c))
            .next()
            .unwrap_or("");
        let token = token.split_once("//").map_or(token, |(s, _)| s);
        let v = if token.contains('/') {
            crate::CidrRange::parse(token).map(Literal::Cidr)
        } else if token.as_bytes().get(4) == Some(&b'-') {
            crate::DatetimeKey::parse(token)
                .map(Literal::Datetime)
                .or_else(|| crate::DateKey::parse(token).map(Literal::Date))
                .or_else(|| crate::DatePeriod::parse_year_month(token).map(Literal::DatePeriod))
        } else if token.contains(':') || token.bytes().filter(|b| *b == b'.').count() == 3 {
            crate::TimeKey::parse(token)
                .map(Literal::Time)
                .or_else(|| crate::IpKey::parse(token).map(Literal::Ip))
        } else {
            None
        };
        if v.is_some() {
            self.pos += token.len();
        } else if token
            .get(..4)
            .is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit()))
            && token.as_bytes().get(4) == Some(&b'-')
            || token.contains('/')
                && (token.contains(':') || token.starts_with(|c: char| c.is_ascii_digit()))
        {
            return Err(self.error("invalid temporal or IP literal"));
        }
        Ok(v)
    }
    fn operand(&mut self, pattern: bool) -> Result<Operand<'a>, Error> {
        if let Some(v) = self.try_temporal_macro()? {
            return Ok(Operand::Literal(Literal::TemporalMacro(v)));
        }
        if let Some(v) = self.try_domain_literal()? {
            return Ok(Operand::Literal(v));
        }
        if self.rest().starts_with(['"', '\'']) {
            return Ok(Operand::Literal(self.string(pattern)?.into()));
        }
        if self
            .rest()
            .strip_prefix('[')
            .is_some_and(|tail| tail.trim_start().starts_with(']'))
        {
            self.eat("[");
            self.space();
            self.require("]")?;
            return Ok(Operand::Literal(Literal::Array(Vec::new())));
        }
        let word = self.word();
        if self.rest()[word.len()..].starts_with('[') {
            return self.target().map(Operand::Field);
        }
        let literal = match word {
            "true" => Literal::Bool(true),
            "false" => Literal::Bool(false),
            "null" => Literal::Null,
            _ if word.starts_with('$') => {
                let name = &word[1..];
                if !name.starts_with(|c: char| c == '_' || c.is_alphabetic())
                    || !name.chars().all(|c| c == '_' || c.is_alphanumeric())
                {
                    return Err(self.error("invalid parameter name"));
                }
                (self.parameter)(name)
                    .ok_or_else(|| self.error(format!("unbound parameter ${name}")))?
            }
            _ if word.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '-' | '+')) => {
                if let Some(bytes) = parse_size_literal(word).map_err(|e| self.error(e))? {
                    bytes.into()
                } else {
                    NumberKey::parse(word).map_err(|e| self.error(e.to_string()))?;
                    Literal::Number(word.to_owned().into())
                }
            }
            _ => return self.target().map(Operand::Field),
        };
        self.pos += word.len();
        Ok(Operand::Literal(literal))
    }

    fn string(&mut self, pattern: bool) -> Result<String, Error> {
        let quote = self.rest().as_bytes()[0] as char;
        self.pos += 1;
        let mut text = String::new();
        while let Some(ch) = self.rest().chars().next() {
            self.pos += ch.len_utf8();
            if ch == quote {
                return Ok(text);
            }
            if ch != '\\' {
                text.push(ch);
                continue;
            }
            let escaped = self
                .rest()
                .chars()
                .next()
                .ok_or_else(|| self.error("unfinished escape"))?;
            self.pos += escaped.len_utf8();
            let decoded = match escaped {
                '\\' | '%' if pattern => {
                    // Preserve pattern escapes until the wildcard matcher splits its fragments.
                    text.push('\\');
                    escaped
                }
                '\\' | '"' | '\'' => escaped,
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                _ => return Err(self.error("unknown string escape")),
            };
            text.push(decoded);
        }
        Err(self.error("unterminated string"))
    }
    // Double-quoted bracket keys support Unicode escapes, including surrogate
    // pairs. Single-quoted bracket keys only escape a quote or a backslash.
    fn quoted_key(&mut self) -> Result<String, Error> {
        let start = self.pos;
        let quote = self.rest().as_bytes()[0] as char;
        self.pos += 1;
        let mut escaped = false;
        for ch in self.input[self.pos..].chars() {
            self.pos += ch.len_utf8();
            if escaped {
                if quote == '\'' && !matches!(ch, '\'' | '\\') {
                    return Err(self.error("invalid quoted key escape"));
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == quote {
                let token = &self.input[start..self.pos];
                if quote == '"' {
                    return unescape_double_quoted_key(&token[1..token.len() - 1])
                        .map_err(|e| self.error(e));
                }
                let mut chars = token[1..token.len() - 1].chars();
                let mut key = String::new();
                while let Some(ch) = chars.next() {
                    key.push(if ch == '\\' {
                        chars.next().expect("validated escape")
                    } else {
                        ch
                    });
                }
                return Ok(key);
            }
        }
        Err(self.error("unterminated quoted key"))
    }

    fn target(&mut self) -> Result<crate::Target, Error> {
        use crate::{MetadataField::*, Target};
        let word = self.word();
        if !word.starts_with('@') || word.starts_with("@root") {
            return self.path().map(Target::Data);
        }
        let field = match word {
            "@record.tags" => RecordTags,
            "@record.raw" => RecordRaw,
            "@record.id" => RecordId,
            "@record.collection" => RecordCollection,
            "@record.ordinal" => RecordOrdinal,
            "@record.byte_start" => RecordByteStart,
            "@record.byte_end" => RecordByteEnd,
            "@record.byte_length" => RecordByteLength,
            "@file.path" => FilePath,
            "@file.name" => FileName,
            "@file.size" => FileSize,
            "@file.modified" => FileModified,
            "@file.created" => FileCreated,
            _ => return Err(self.error("unknown metadata field")),
        };
        self.pos += word.len();
        Ok(Target::Metadata(field))
    }

    fn path(&mut self) -> Result<Path, Error> {
        let mut steps = Vec::new();
        if self.rest().starts_with('@') {
            if !self.eat("@root") || (!self.rest().starts_with('.') && !self.word().is_empty()) {
                return Err(self.error("expected record path"));
            }
        } else if !self.rest().starts_with('[') {
            steps.push(self.key()?);
        } else if !self.rest().starts_with("[\"") && !self.rest().starts_with("['") {
            return Err(self.error("root array selector requires @root"));
        }
        loop {
            if self.eat(".") && !self.rest().starts_with("[\"") && !self.rest().starts_with("['") {
                steps.push(self.key()?);
            } else if self.eat("[") {
                let step = if self.rest().starts_with(['"', '\'']) {
                    PathStep::Key(self.quoted_key()?)
                } else if self.eat("*") {
                    PathStep::Each
                } else {
                    let end = self
                        .rest()
                        .find(|c: char| !c.is_ascii_digit())
                        .unwrap_or(self.rest().len());
                    let index = self.rest()[..end]
                        .parse()
                        .map_err(|_| self.error("invalid array index"))?;
                    self.pos += end;
                    PathStep::Index(index)
                };
                self.require("]")?;
                steps.push(step);
            } else {
                break;
            }
            if steps.len() > crate::model::record::DEPTH_MAX {
                return Err(Error::DepthLimit);
            }
        }
        Ok(Path(steps))
    }

    fn key(&mut self) -> Result<PathStep, Error> {
        let key = self.word().split('.').next().unwrap_or("");
        if key.is_empty() || key.starts_with(['$', '@']) {
            return Err(self.error("expected field name"));
        }
        let step = PathStep::Key(key.into());
        self.pos += key.len();
        Ok(step)
    }
}

impl std::str::FromStr for Path {
    type Err = Error;

    /// Parse a standalone index path using the filter language's property and array selectors.
    fn from_str(input: &str) -> Result<Self, Error> {
        let mut parser = Parser {
            input,
            pos: 0,
            parameter: &|_| None,
        };
        parser.space();
        let path = parser.path()?;
        parser.space();
        if !parser.rest().is_empty() {
            return Err(parser.error("unexpected text after path"));
        }
        Ok(path)
    }
}

impl std::str::FromStr for crate::Target {
    type Err = Error;

    /// Parse a standalone query target using the filter language's property and array selectors.
    fn from_str(input: &str) -> Result<Self, Error> {
        let mut parser = Parser {
            input,
            pos: 0,
            parameter: &|_| None,
        };
        parser.space();
        let path = parser.target()?;
        parser.space();
        if !parser.rest().is_empty() {
            return Err(parser.error("unexpected text after path"));
        }
        Ok(path)
    }
}

/// Decode a double-quoted bracket key after its enclosing quotes have been consumed.
fn unescape_double_quoted_key(inner: &str) -> Result<String, &'static str> {
    let mut chars = inner.chars();
    let mut key = String::with_capacity(inner.len());
    while let Some(ch) = chars.next() {
        let decoded = match ch {
            '\0'..='\u{1f}' => return Err("unescaped control character in quoted key"),
            '\\' => match chars.next() {
                Some(escaped @ ('"' | '\\' | '/')) => escaped,
                Some('b') => '\u{08}',
                Some('f') => '\u{0c}',
                Some('n') => '\n',
                Some('r') => '\r',
                Some('t') => '\t',
                Some('u') => {
                    let first = parse_hex4(&mut chars)?;
                    let code = if (0xd800..=0xdbff).contains(&first) {
                        if chars.next() != Some('\\') || chars.next() != Some('u') {
                            return Err("missing low surrogate");
                        }
                        let low = parse_hex4(&mut chars)?;
                        if !(0xdc00..=0xdfff).contains(&low) {
                            return Err("expected low surrogate");
                        }
                        0x10000 + ((first - 0xd800) << 10) + (low - 0xdc00)
                    } else {
                        first
                    };
                    char::from_u32(code).ok_or("unpaired surrogate")?
                }
                _ => return Err("invalid quoted key escape"),
            },
            _ => ch,
        };
        key.push(decoded);
    }
    Ok(key)
}

fn parse_hex4(chars: &mut std::str::Chars<'_>) -> Result<u32, &'static str> {
    let mut unit = 0;
    for _ in 0..4 {
        let digit = chars
            .next()
            .and_then(|ch| ch.to_digit(16))
            .ok_or("invalid Unicode escape")?;
        unit = (unit << 4) | digit;
    }
    debug_assert!(unit <= u32::from(u16::MAX));
    Ok(unit)
}
