use serde_json::Value;
use unicode_casefold::{Locale, UnicodeCaseFold, Variant};

use crate::{index::bigram, model::tree};

use super::{CaseSensitivity, Error};

/// A prepared literal text query. Its folded form is shared by text operations.
pub(crate) struct Needle<'query> {
    literal: &'query str,
    folded: String,
    case: CaseSensitivity,
    grams: Vec<u64>,
}

impl<'query> Needle<'query> {
    pub(crate) fn new(literal: &'query str, case: CaseSensitivity) -> Result<Self, Error> {
        if literal.is_empty() {
            return Err(Error::EmptyNeedle);
        }
        let mut folded = String::new();
        fold_into(literal, &mut folded);
        let grams = bigram::query_keys(&folded);
        Ok(Self {
            literal,
            folded,
            case,
            grams,
        })
    }

    pub(crate) fn grams(&self) -> &[u64] {
        &self.grams
    }

    pub(crate) fn matches(&self, record: &Value, folded: &mut String) -> bool {
        spans(record).any(|span| match self.case {
            CaseSensitivity::Sensitive => span.contains(self.literal),
            CaseSensitivity::Insensitive => {
                fold_into(span, folded);
                folded.contains(&self.folded)
            }
        })
    }
}

pub(crate) fn spans(record: &Value) -> impl Iterator<Item = &str> {
    tree::Values::new(record).filter_map(|value| match value {
        Value::String(text) => Some(text.as_str()),
        Value::Number(number) => Some(number.as_str()),
        _ => None,
    })
}

// Full non-Turkic folding matches the Objekte verifier, including expansions.
fn fold_into(text: &str, output: &mut String) {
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
            scalar
                .case_fold_with(Variant::Full, Locale::NonTurkic)
                .for_each(&mut emit);
            text = &text[scalar.len_utf8()..];
        }
    }
}
