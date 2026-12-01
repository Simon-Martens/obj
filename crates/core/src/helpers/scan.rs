//! Literal and regex text search over the searchable span selected by the loader.
use crate::{CaseSensitivity, Error, query::text::fold_into};
use memchr::memmem::Finder;

/// Prepared scalar-span matcher shared by all file scan batches for a text term.
pub struct TextFinder {
    matcher: Matcher,
}

/// Literal SIMD or compiled regex verifier wrapped inside [`TextFinder`].
enum Matcher {
    Literal(Box<Finder<'static>>, CaseSensitivity),
    Regex(std::sync::Arc<crate::query::regex::CompiledRegex>),
}

impl TextFinder {
    pub(crate) fn regex(regex: std::sync::Arc<crate::query::regex::CompiledRegex>) -> Self {
        Self {
            matcher: Matcher::Regex(regex),
        }
    }

    pub(crate) fn compiled(&self) -> Option<&std::sync::Arc<crate::query::regex::CompiledRegex>> {
        match &self.matcher {
            Matcher::Regex(r) => Some(r),
            _ => None,
        }
    }

    /// Whether a nonmatching enclosing raw span can rule out all its decoded scalar spans.
    pub fn allows_raw_rejection(&self) -> bool {
        self.compiled().is_none_or(|r| r.raw_rejection_safe)
    }

    pub fn new(term: &str, case: CaseSensitivity) -> Result<Self, Error> {
        if term.is_empty() {
            return Err(Error::EmptyNeedle);
        }
        let mut folded = String::new();
        let term = match case {
            CaseSensitivity::Sensitive => term,
            CaseSensitivity::Insensitive => {
                fold_into(term, &mut folded);
                &folded
            }
        };
        Ok(Self {
            matcher: Matcher::Literal(Box::new(Finder::new(term.as_bytes()).into_owned()), case),
        })
    }
}

/// Searches arbitrary bytes for sensitive terms. Insensitive terms use the collection's
/// Unicode folding semantics and require a UTF-8 span. Scratch is retained by the worker.
pub fn scan_bytes(term: &TextFinder, bytes: &[u8], scratch: &mut String) -> Result<bool, Error> {
    let (finder, case) = match &term.matcher {
        Matcher::Literal(finder, case) => (finder, case),
        Matcher::Regex(r) => {
            return Ok(r
                .matcher
                .is_match(std::str::from_utf8(bytes).map_err(|e| Error::Reader(e.to_string()))?));
        }
    };
    let bytes = match case {
        CaseSensitivity::Sensitive => bytes,
        CaseSensitivity::Insensitive => {
            fold_into(
                std::str::from_utf8(bytes).map_err(|e| Error::Reader(e.to_string()))?,
                scratch,
            );
            scratch.as_bytes()
        }
    };
    Ok(finder.find(bytes).is_some())
}
