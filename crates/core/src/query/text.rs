use crate::Record;
use unicode_casefold::{Locale, UnicodeCaseFold, Variant};

use crate::model::record::any_span;

use super::{CaseSensitivity, Error};

/// Reusable per-worker buffers for Unicode case folding and custom FTS formatting.
#[derive(Default, Debug)]
pub struct TextScratch {
    pub(crate) fold: String,
    pub(crate) format: String,
}

impl TextScratch {
    /// Reusable buffer for Unicode case folding.
    pub fn fold_mut(&mut self) -> &mut String {
        &mut self.fold
    }

    /// Reusable buffer for formatting derived custom FTS spans.
    pub fn format_mut(&mut self) -> &mut String {
        &mut self.format
    }

    /// Borrow the folding and formatting buffers simultaneously.
    pub fn split_mut(&mut self) -> (&mut String, &mut String) {
        (&mut self.fold, &mut self.format)
    }
}

/// Match a record's selected spans, honoring the extractor's early-exit contract.
pub(crate) fn custom_span(
    record: &dyn Record,
    index: &str,
    format: &mut String,
    mut check: impl FnMut(&str) -> bool,
) -> Result<bool, Error> {
    assert!(!index.is_empty());
    assert!(crate::is_valid_fts_index_name(index));
    let mut found = false;
    let mut emit = |span: &str| {
        found |= check(span);
        Ok(if found {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        })
    };
    record.read_fts(index, &mut crate::FtsSink::new(format, &mut emit))?;
    Ok(found)
}

/// A prepared literal text query. Its folded form is shared by text operations.
pub(crate) struct Needle<'query> {
    pub(crate) index: Option<&'query str>,
    pub(crate) literal: &'query str,
    folded: std::sync::OnceLock<String>,
    pub(crate) case: CaseSensitivity,
}

impl<'query> Needle<'query> {
    pub(crate) fn new(
        literal: &'query str,
        case: CaseSensitivity,
        index: Option<&'query str>,
    ) -> Result<Self, Error> {
        if literal.is_empty() {
            return Err(Error::EmptyNeedle);
        }
        Ok(Self {
            literal,
            index,
            folded: std::sync::OnceLock::new(),
            case,
        })
    }

    pub(crate) fn folded(&self) -> &str {
        self.folded.get_or_init(|| {
            let mut text = String::new();
            fold_into(self.literal, &mut text);
            text
        })
    }

    pub(crate) fn matches(
        &self,
        record: &dyn Record,
        scratch: &mut TextScratch,
    ) -> Result<bool, Error> {
        let folded = &mut scratch.fold;
        let mut check = |span: &str| match self.case {
            CaseSensitivity::Sensitive => span.contains(self.literal),
            CaseSensitivity::Insensitive => {
                fold_into(span, folded);
                folded.contains(self.folded())
            }
        };
        match self.index {
            None => any_span(record, 0, &mut check),
            Some(name) => custom_span(record, name, &mut scratch.format, check),
        }
    }
}

// Full non-Turkic folding matches the Objekte verifier, including expansions.
pub(crate) fn fold_into(text: &str, output: &mut String) {
    output.clear();
    if text.is_ascii() {
        output.push_str(text);
        output.make_ascii_lowercase();
    } else {
        for_each_folded(text, |scalar| output.push(scalar));
    }
}

/// Fold ASCII bytes directly, even in mixed text. Non-ASCII scalars can expand.
pub(crate) fn for_each_folded(mut text: &str, mut emit: impl FnMut(char)) {
    while let Some(&byte) = text.as_bytes().first() {
        if byte.is_ascii() {
            emit(char::from(byte.to_ascii_lowercase()));
            text = &text[1..];
        } else {
            let scalar = text.chars().next().expect("nonempty UTF-8 span");
            fold_scalar(scalar, &mut emit);
            text = &text[scalar.len_utf8()..];
        }
    }
}

pub(crate) fn fold_scalar(scalar: char, emit: impl FnMut(char)) {
    scalar
        .case_fold_with(Variant::Full, Locale::NonTurkic)
        .for_each(emit);
}
