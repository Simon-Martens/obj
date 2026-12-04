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

    /// Return `true` when failing to match an enclosing raw span guarantees that no decoded
    /// scalar span inside it can match (used by loaders to skip full decoding on literal terms).
    pub fn allows_raw_rejection(&self) -> bool {
        self.compiled().is_none_or(|r| r.raw_rejection_safe)
    }

    /// Compile a literal substring finder with the requested [`CaseSensitivity`].
    ///
    /// Returns [`Error::EmptyNeedle`] if `term` is empty.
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
    match case {
        CaseSensitivity::Sensitive => Ok(finder.find(bytes).is_some()),
        CaseSensitivity::Insensitive => {
            let text = std::str::from_utf8(bytes).map_err(|e| Error::Reader(e.to_string()))?;
            Ok(insensitive(finder, text, scratch))
        }
    }
}

/// Verify one custom named FTS index on `record` against a prepared [`TextFinder`].
///
/// Calls [`Record::read_fts`](crate::Record::read_fts) with `index`, passing the reusable
/// formatting buffer from `scratch`, and checks each emitted span with [`scan_str`] using
/// `scratch`'s folding buffer. Stops early on the first matching span with zero per-record heap
/// allocations.
///
/// Typical use inside a custom [`FileLoader::scan`](crate::FileLoader::scan) override:
///
/// ```
/// use obj_core::{CaseSensitivity, Error, Event, FtsSink, Record, TextScratch, Visitor};
/// use obj_core::helpers::{TextFinder, scan_fts};
///
/// struct Doc<'a>(&'a str);
///
/// impl Record for Doc<'_> {
///     fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
///         let _ = emit(Event::Text(self.0))?;
///         Ok(())
///     }
///
///     fn read_fts(&self, index: &str, sink: &mut FtsSink<'_>) -> Result<(), Error> {
///         if index == "lower" {
///             let buf = sink.buffer();
///             buf.push_str(&self.0.to_ascii_lowercase());
///             let _ = sink.emit_buffer()?;
///         }
///         Ok(())
///     }
/// }
///
/// let doc = Doc("Hello-World");
/// let finder = TextFinder::new("hello", CaseSensitivity::Sensitive)?;
/// let mut scratch = TextScratch::default();
/// assert!(scan_fts(&doc, "lower", &finder, &mut scratch)?);
/// # Ok::<(), Error>(())
/// ```
pub fn scan_fts(
    record: &dyn crate::Record,
    index: &str,
    finder: &TextFinder,
    scratch: &mut crate::TextScratch,
) -> Result<bool, Error> {
    assert!(!index.is_empty());
    assert!(crate::is_valid_fts_index_name(index));
    let (fold, format) = scratch.split_mut();
    crate::query::text::custom_span(record, index, format, |span| scan_str(finder, span, fold))
}

/// Search validated UTF-8 without revalidating each JSON token.
pub fn scan_str(term: &TextFinder, text: &str, scratch: &mut String) -> bool {
    match &term.matcher {
        Matcher::Literal(finder, CaseSensitivity::Insensitive) => {
            insensitive(finder, text, scratch)
        }
        Matcher::Literal(finder, CaseSensitivity::Sensitive) => {
            finder.find(text.as_bytes()).is_some()
        }
        Matcher::Regex(r) => r.matcher.is_match(text),
    }
}

// These letters can only begin a folded match at the corresponding ASCII letter.
// An exhaustive test checks the invariant against the project's Unicode folding tables.
fn ascii_anchor(byte: u8) -> bool {
    b"bcdegmopqruvxz".contains(&byte)
}

fn insensitive(finder: &Finder<'_>, text: &str, scratch: &mut String) -> bool {
    let needle = finder.needle();
    // Bound the candidate comparison cost for long, repetitive inputs.
    if needle.len() > 64 || !needle.is_ascii() || !ascii_anchor(needle[0]) {
        fold_into(text, scratch);
        return finder.find(scratch.as_bytes()).is_some();
    }
    let bytes = text.as_bytes();
    for at in memchr::memchr2_iter(needle[0], needle[0].to_ascii_uppercase(), bytes) {
        let suffix = &bytes[at..];
        let head = &suffix[..suffix.len().min(needle.len())];
        if head.eq_ignore_ascii_case(needle) {
            return true;
        }
        if !head.is_ascii() {
            // Every input scalar contributes at least one folded scalar. A match with N
            // ASCII output bytes can therefore consume at most 4*N source bytes.
            let end = text.floor_char_boundary(
                at.saturating_add(needle.len().saturating_mul(4))
                    .min(text.len()),
            );
            fold_into(&text[at..end], scratch);
            if scratch.as_bytes().starts_with(needle) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
#[path = "scan.test.rs"]
mod tests;
