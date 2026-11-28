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
        let mut grams: Vec<_> = bigram::keys(folded.chars()).collect();
        grams.sort_unstable();
        grams.dedup();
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
        output.extend(folded_chars(text));
    }
}

/// Full non-Turkic Unicode folding shared by construction and verification.
pub(crate) fn folded_chars(text: &str) -> impl Iterator<Item = char> + '_ {
    text.case_fold_with(Variant::Full, Locale::NonTurkic)
}
