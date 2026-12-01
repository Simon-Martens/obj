//! Bounded regular expressions and necessary posting conditions over individual scalar spans.
use crate::{
    Error, RegexFlags,
    storage::bigram::{self, Gram},
};
use regex::{Regex, RegexBuilder};
use regex_syntax::{
    ParserBuilder,
    hir::{Hir, HirKind, literal::Extractor},
};

pub(super) const MAX_PATTERN_BYTES: usize = 4096;
const MAX_NESTING: u32 = 128;
const COMPILED_SIZE_LIMIT: usize = 8 * 1024 * 1024;
const DFA_SIZE_LIMIT: usize = 2 * 1024 * 1024;
const EXTRACTION_NODE_LIMIT: usize = 64;
const EXTRACTION_ALTERNATIVE_LIMIT: usize = 16;
const EXTRACTION_LITERAL_LIMIT: usize = 256;

/// One verifier and its optional posting condition, shared by every segment and worker.
pub(crate) struct CompiledRegex {
    pub(crate) matcher: Regex,
    pub(crate) condition: Option<RegexCondition>,
    #[cfg(feature = "file-ingestion")]
    pub(crate) raw_rejection_safe: bool,
}

impl CompiledRegex {
    pub(super) fn new(pattern: &str, flags: RegexFlags) -> Result<Self, Error> {
        if pattern.is_empty() || pattern.len() > MAX_PATTERN_BYTES {
            return Err(Error::InvalidRegex(
                "expected a pattern of 1 to 4096 bytes".into(),
            ));
        }
        let hir = ParserBuilder::new()
            .unicode(true)
            .nest_limit(MAX_NESTING)
            .case_insensitive(flags.case_insensitive)
            .multi_line(flags.multi_line)
            .dot_matches_new_line(flags.dot_matches_new_line)
            .build()
            .parse(pattern)
            .map_err(|e| Error::InvalidRegex(e.to_string()))?;
        let matcher = RegexBuilder::new(pattern)
            .unicode(true)
            .nest_limit(MAX_NESTING)
            .case_insensitive(flags.case_insensitive)
            .multi_line(flags.multi_line)
            .dot_matches_new_line(flags.dot_matches_new_line)
            .size_limit(COMPILED_SIZE_LIMIT)
            .dfa_size_limit(DFA_SIZE_LIMIT)
            .build()
            .map_err(|e| Error::InvalidRegex(e.to_string()))?;
        let mut budget = EXTRACTION_NODE_LIMIT;
        Ok(Self {
            matcher,
            condition: RegexCondition::lower(&hir, &mut budget),
            // Both anchors and word boundaries depend on the surrounding scalar context.
            #[cfg(feature = "file-ingestion")]
            raw_rejection_safe: hir.properties().look_set().is_empty(),
        })
    }
}

/// Every true match satisfies this bitmap expression. All candidates still require verification.
pub(crate) enum RegexCondition {
    Literal { grams: Vec<Gram>, scalars: Vec<u32> },
    SkipGram(Gram),
    All(Vec<Self>),
    Any(Vec<Self>),
}

impl RegexCondition {
    fn literal(bytes: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?;
        // A prefix of a required literal remains necessary. Truncate only at a UTF-8 boundary.
        let text = &text[..text.floor_char_boundary(text.len().min(EXTRACTION_LITERAL_LIMIT))];
        if text.is_empty() {
            return None;
        }
        let mut folded = String::new();
        super::text::fold_into(text, &mut folded);
        Some(Self::Literal {
            grams: bigram::query_keys(&folded),
            scalars: bigram::query_codepoints(text),
        })
    }

    fn expansion(hir: &Hir, budget: &mut usize) -> Option<Self> {
        let seq = Extractor::new()
            .limit_class(EXTRACTION_ALTERNATIVE_LIMIT)
            .limit_total(EXTRACTION_ALTERNATIVE_LIMIT)
            .limit_literal_len(EXTRACTION_LITERAL_LIMIT)
            .limit_repeat(EXTRACTION_ALTERNATIVE_LIMIT)
            .extract(hir);
        let literals = seq.literals()?;
        if !seq.is_exact()
            || literals.is_empty()
            || literals.len() > EXTRACTION_ALTERNATIVE_LIMIT
            || literals.len() > *budget
        {
            return None;
        }
        let alternatives = literals
            .iter()
            .map(|lit| Self::literal(lit.as_bytes()))
            .collect::<Option<Vec<_>>>()?;
        *budget -= alternatives.len();
        Some(Self::Any(alternatives))
    }

    fn lower(hir: &Hir, budget: &mut usize) -> Option<Self> {
        *budget = budget.checked_sub(1)?;
        match hir.kind() {
            HirKind::Empty | HirKind::Look(_) => None,
            HirKind::Literal(l) => Self::literal(&l.0),
            HirKind::Class(_) => Self::expansion(hir, budget),
            HirKind::Capture(cap) => Self::lower(&cap.sub, budget),
            HirKind::Repetition(rep) if rep.min > 0 => Self::lower(&rep.sub, budget),
            HirKind::Repetition(_) => None,
            HirKind::Alternation(parts) => {
                if parts.len() > EXTRACTION_ALTERNATIVE_LIMIT {
                    return None;
                }
                // Dropping an unrestricted branch would exclude genuine matches.
                Some(Self::Any(
                    parts
                        .iter()
                        .map(|part| Self::lower(part, budget))
                        .collect::<Option<_>>()?,
                ))
            }
            HirKind::Concat(parts) => {
                if let Some(cond) = Self::expansion(hir, budget) {
                    return Some(cond);
                }
                let mut all = Vec::new();
                for (i, part) in parts.iter().enumerate() {
                    if *budget == 0 {
                        break;
                    }
                    if let Some(cond) = Self::lower(part, budget) {
                        all.push(cond);
                    }
                    if *budget > 0
                        && let Some([left, middle, right]) = parts.get(i..i + 3)
                        && let Some(gram) = skip_gram(left, middle, right)
                    {
                        all.push(Self::SkipGram(gram));
                        *budget -= 1;
                    }
                }
                (!all.is_empty()).then_some(Self::All(all))
            }
        }
    }
}

fn skip_gram(left: &Hir, middle: &Hir, right: &Hir) -> Option<Gram> {
    let (HirKind::Literal(l), HirKind::Class(_), HirKind::Literal(r)) =
        (left.kind(), middle.kind(), right.kind())
    else {
        return None;
    };
    // A Unicode dot may consume a multibyte scalar; only ASCII classes guarantee one folded byte.
    if middle.properties().maximum_len() != Some(1) {
        return None;
    }
    let (a, b) = (*l.0.last()?, *r.0.first()?);
    (a.is_ascii() && b.is_ascii()).then(|| {
        Gram::SkipOne(u16::from_be_bytes([
            a.to_ascii_lowercase(),
            b.to_ascii_lowercase(),
        ]))
    })
}

#[cfg(test)]
#[path = "regex.test.rs"]
mod tests;
