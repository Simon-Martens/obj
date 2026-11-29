//! Literal substring search over the searchable span selected by the loader.
use crate::{CaseSensitivity, Error, query::text::fold_into};
use memchr::memmem::Finder;

/// Prepared SIMD-dispatched substring finder, shared by all scan batches for a term.
pub struct TextFinder {
    finder: Finder<'static>,
    case: CaseSensitivity,
}
impl TextFinder {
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
            finder: Finder::new(term.as_bytes()).into_owned(),
            case,
        })
    }
}

/// Searches arbitrary bytes for sensitive terms. Insensitive terms use the collection's
/// Unicode folding semantics and require a UTF-8 span. Scratch is retained by the worker.
pub fn scan_bytes(term: &TextFinder, bytes: &[u8], scratch: &mut String) -> Result<bool, Error> {
    let bytes = match term.case {
        CaseSensitivity::Sensitive => bytes,
        CaseSensitivity::Insensitive => {
            fold_into(
                std::str::from_utf8(bytes).map_err(|e| Error::Reader(e.to_string()))?,
                scratch,
            );
            scratch.as_bytes()
        }
    };
    Ok(term.finder.find(bytes).is_some())
}
