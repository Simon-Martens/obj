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

const _: () = {
    assert!(MAX_PATTERN_BYTES == 4096);
    assert!(MAX_NESTING > 0);
    assert!(COMPILED_SIZE_LIMIT > 0);
    assert!(DFA_SIZE_LIMIT > 0);
    assert!(EXTRACTION_NODE_LIMIT > 0);
    assert!(EXTRACTION_ALTERNATIVE_LIMIT > 0);
    assert!(EXTRACTION_LITERAL_LIMIT > 0);
    assert!(EXTRACTION_ALTERNATIVE_LIMIT <= EXTRACTION_NODE_LIMIT);
};

/// One verifier and its optional posting condition, shared by every segment and worker.
pub(crate) struct CompiledRegex {
    pub(crate) matcher: Regex,
    pub(crate) condition: Option<RegexCondition>,
    #[cfg(feature = "file-ingestion")]
    pub(crate) raw_rejection_safe: bool,
}

impl CompiledRegex {
    pub(crate) fn new(pattern: &str, flags: RegexFlags) -> Result<Self, Error> {
        if pattern.is_empty() || pattern.len() > MAX_PATTERN_BYTES {
            return Err(Error::InvalidRegex(
                "expected a pattern of 1 to 4096 bytes".into(),
            ));
        }
        assert!(!pattern.is_empty());
        assert!(pattern.len() <= MAX_PATTERN_BYTES);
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
        let condition = RegexCondition::lower(&hir, &mut budget);
        assert!(budget <= EXTRACTION_NODE_LIMIT);
        Ok(Self {
            matcher,
            condition,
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
        assert!(text.len() <= EXTRACTION_LITERAL_LIMIT);
        let mut folded = String::new();
        super::text::fold_into(text, &mut folded);
        let scalars = bigram::query_codepoints(text);
        assert!(!scalars.is_empty());
        Some(Self::Literal {
            grams: bigram::query_keys(&folded),
            scalars,
        })
    }

    fn expansion(hir: &Hir, budget: &mut usize) -> Option<Self> {
        assert!(*budget <= EXTRACTION_NODE_LIMIT);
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
        assert!(!alternatives.is_empty());
        assert!(alternatives.len() <= *budget);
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
                collect_folded_runs(parts, &mut all, budget);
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

/// Extract folded-bigram conditions across runs of literals and single-fold character classes
/// (such as case-insensitive `(?i)goethe`, which lowers to per-letter `[Gg][Oo]...` classes).
fn collect_folded_runs(parts: &[Hir], out: &mut Vec<RegexCondition>, budget: &mut usize) {
    assert!(*budget <= EXTRACTION_NODE_LIMIT);
    let mut run = String::new();
    let mut saw_class = false;
    let flush = |run: &mut String,
                 saw_class: &mut bool,
                 out: &mut Vec<RegexCondition>,
                 budget: &mut usize| {
        if *saw_class && *budget > 0 {
            let grams = bigram::query_keys(run);
            if !grams.is_empty() {
                out.push(RegexCondition::Literal {
                    grams,
                    scalars: Vec::new(),
                });
                *budget -= 1;
            }
        }
        run.clear();
        *saw_class = false;
    };
    for part in parts {
        if run.len() >= EXTRACTION_LITERAL_LIMIT {
            flush(&mut run, &mut saw_class, out, budget);
        }
        match part.kind() {
            HirKind::Literal(lit) if std::str::from_utf8(&lit.0).is_ok() => {
                let text = std::str::from_utf8(&lit.0).expect("validated UTF-8");
                let cap = text.floor_char_boundary(
                    text.len()
                        .min(EXTRACTION_LITERAL_LIMIT.saturating_sub(run.len())),
                );
                super::text::for_each_folded(&text[..cap], |c| run.push(c));
            }
            HirKind::Class(class) => {
                if let Some(folded) = uniform_folded_class(class) {
                    run.push_str(&folded);
                    saw_class = true;
                } else {
                    flush(&mut run, &mut saw_class, out, budget);
                }
            }
            _ => flush(&mut run, &mut saw_class, out, budget),
        }
    }
    flush(&mut run, &mut saw_class, out, budget);
}

/// If every member of `class` folds via Unicode case folding to the same string, return it.
fn uniform_folded_class(class: &regex_syntax::hir::Class) -> Option<String> {
    use regex_syntax::hir::Class;
    const MAX_FOLD_CLASS_CHARS: usize = 8;
    let mut expected: Option<String> = None;
    let mut scratch = String::new();
    let mut count = 0usize;
    match class {
        Class::Unicode(u) => {
            for range in u.iter() {
                for ch in range.start()..=range.end() {
                    count += 1;
                    if count > MAX_FOLD_CLASS_CHARS {
                        return None;
                    }
                    scratch.clear();
                    super::text::fold_scalar(ch, |c| scratch.push(c));
                    if let Some(first) = &expected {
                        if *first != scratch {
                            return None;
                        }
                    } else {
                        expected = Some(scratch.clone());
                    }
                }
            }
        }
        Class::Bytes(b) => {
            for range in b.iter() {
                for byte in range.start()..=range.end() {
                    count += 1;
                    if count > MAX_FOLD_CLASS_CHARS || !byte.is_ascii() {
                        return None;
                    }
                    let lowered = byte.to_ascii_lowercase() as char;
                    if let Some(first) = &expected {
                        if first.as_bytes() != [lowered as u8] {
                            return None;
                        }
                    } else {
                        expected = Some(lowered.to_string());
                    }
                }
            }
        }
    }
    assert!(count <= MAX_FOLD_CLASS_CHARS);
    expected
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
