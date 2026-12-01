use crate::Record;
use unicode_casefold::{Locale, UnicodeCaseFold, Variant};

use crate::model::record::any_span;

use super::{CaseSensitivity, Error};

/// A prepared literal text query. Its folded form is shared by text operations.
pub(crate) struct Needle<'query> {
    pub(crate) literal: &'query str,
    folded: std::sync::OnceLock<String>,
    pub(crate) case: CaseSensitivity,
}

impl<'query> Needle<'query> {
    pub(crate) fn new(literal: &'query str, case: CaseSensitivity) -> Result<Self, Error> {
        if literal.is_empty() {
            return Err(Error::EmptyNeedle);
        }
        Ok(Self {
            literal,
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

    pub(crate) fn matches(&self, record: &dyn Record, folded: &mut String) -> Result<bool, Error> {
        any_span(record, 0, &mut |span| match self.case {
            CaseSensitivity::Sensitive => span.contains(self.literal),
            CaseSensitivity::Insensitive => {
                fold_into(span, folded);
                folded.contains(self.folded())
            }
        })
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
