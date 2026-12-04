use super::{
    Backend, Prepared, Slots,
    bigram::{self, BigramIndex},
};
use crate::query::regex::RegexCondition;
use crate::{
    CaseSensitivity, Comparison, Error,
    diagnostics::{IndexInventory, ScanReason},
    index::{Index, IndexInfo, IndexTarget},
    query::{
        term::{BoundTerm, BoundValue},
        text::Needle,
    },
};
use std::{borrow::Cow, collections::BTreeSet, sync::OnceLock};

/// Posting keys prepared once and shared by segment lookups.
pub(crate) struct TextProbe {
    grams: Vec<bigram::Gram>,
    codepoints: Vec<u32>,
}

/// Required text from a full-text search or a field predicate.
pub(crate) enum TextSource<'a> {
    Regex(&'a RegexCondition),
    Fts(&'a Needle<'a>),
    FoldedText(&'a str),
    ExactText(&'a str),
    Pattern(&'a [String]),
    FoldedPattern(&'a [String]),
}

impl TextSource<'_> {
    fn probe(&self) -> TextProbe {
        match self {
            Self::Regex(_) => unreachable!("regex has a prepared condition tree"),
            Self::Fts(needle) => {
                let sensitive = needle.case == CaseSensitivity::Sensitive;
                let single = sensitive && needle.literal.chars().nth(1).is_none();
                TextProbe {
                    grams: if single {
                        Vec::new()
                    } else {
                        bigram::query_keys(needle.folded())
                    },
                    codepoints: if sensitive {
                        bigram::query_codepoints(needle.literal)
                    } else {
                        Vec::new()
                    },
                }
            }
            Self::FoldedText(text) => TextProbe {
                grams: bigram::query_keys(text),
                codepoints: Vec::new(),
            },
            Self::ExactText(text) => TextProbe::from_fragments(std::iter::once(*text)),
            Self::FoldedPattern(parts) => {
                let mut grams: Vec<_> = parts
                    .iter()
                    .filter(|p| p.len() >= 2)
                    .flat_map(|p| bigram::query_keys(p))
                    .collect();
                grams.sort_unstable();
                grams.dedup();
                assert!(!grams.is_empty());
                TextProbe {
                    grams,
                    codepoints: Vec::new(),
                }
            }
            Self::Pattern(parts) => TextProbe::from_fragments(parts.iter().map(String::as_str)),
        }
    }
}

impl TextProbe {
    fn from_fragments<'a>(parts: impl Iterator<Item = &'a str>) -> Self {
        let mut grams = Vec::new();
        let mut codepoints = Vec::new();
        for part in parts {
            assert!(!part.is_empty());
            // Restart the pair walker at each wildcard. Bytes across a gap need not be adjacent.
            bigram::folded_pairs(part, |gram| grams.push(gram));
            codepoints.extend(part.chars().map(u32::from));
        }
        grams.sort_unstable();
        grams.dedup();
        codepoints.sort_unstable();
        codepoints.dedup();
        assert!(!codepoints.is_empty());
        Self { grams, codepoints }
    }
}

/// Whole-record text postings across the collection's covered segments.
#[derive(Clone)]
pub(crate) struct TextIndex(pub(super) Vec<std::sync::Arc<BigramIndex>>);

impl TextIndex {
    pub(super) fn seal(self, covered_slots: u64) -> Index {
        self.seal_target(IndexTarget::WholeRecord, covered_slots)
    }

    pub(super) fn seal_target(self, target: IndexTarget, covered_slots: u64) -> Index {
        assert!(matches!(
            target,
            IndexTarget::Fts(_) | IndexTarget::WholeRecord
        ));
        let info = IndexInfo {
            target,
            equality: false,
            range: false,
            literal_text: true,
            scalar_order: false,
            covered_segments: self.0.len() as u32,
            covered_slots,
        };
        Index::new(info, Backend::Text(self))
    }

    pub(super) fn prepare<'a>(
        &'a self,
        term: &'a BoundTerm<'a>,
    ) -> Result<Prepared<'a>, ScanReason> {
        let (source, verify) = match term {
            BoundTerm::Regex { regex, .. } => (
                TextSource::Regex(
                    regex
                        .condition
                        .as_ref()
                        .ok_or(ScanReason::UnsupportedComparison)?,
                ),
                true,
            ),
            BoundTerm::Fts(needle) => {
                let exact = needle.case == CaseSensitivity::Sensitive
                    && needle.literal.chars().nth(1).is_none();
                if !exact && needle.folded().len() < 2 {
                    return Err(ScanReason::ShortNeedle);
                }
                (TextSource::Fts(needle), !exact)
            }
            BoundTerm::Predicate(p) => {
                let source = match (p.comparison, p.literal()) {
                    (Comparison::Eq, Some(BoundValue::Folded(text))) if text.len() >= 2 => {
                        TextSource::FoldedText(text)
                    }
                    // Domain-shaped query strings may match native values with a different
                    // spelling, such as a CIDR prefix or a calendar month.
                    (Comparison::Eq, Some(BoundValue::Text(text)))
                        if !text.is_empty()
                            && [
                                crate::FieldType::Datetime,
                                crate::FieldType::Time,
                                crate::FieldType::Ip,
                            ]
                            .into_iter()
                            .all(|family| {
                                BoundValue::quoted_domain(family, text, p.comparison).is_none()
                            }) =>
                    {
                        TextSource::ExactText(text)
                    }
                    (Comparison::ContainsInsensitive, Some(BoundValue::Pattern(pattern)))
                        if pattern.parts().iter().any(|part| part.len() >= 2) =>
                    {
                        TextSource::FoldedPattern(pattern.parts())
                    }
                    (Comparison::Contains, Some(BoundValue::Pattern(pattern)))
                        if !pattern.parts().is_empty() =>
                    {
                        TextSource::Pattern(pattern.parts())
                    }
                    _ => return Err(ScanReason::UnsupportedComparison),
                };
                // A whole-record posting cannot prove which field contains a fragment.
                (source, true)
            }
        };
        Ok(Prepared::Text {
            index: self,
            source,
            probe: OnceLock::new(),
            verify,
        })
    }

    pub(super) fn lookup<'a>(
        &'a self,
        segment: usize,
        source: &TextSource<'_>,
        probe: &OnceLock<TextProbe>,
        input: Option<&Slots>,
    ) -> Result<Option<Cow<'a, Slots>>, Error> {
        Ok(self.0.get(segment).map(|store| {
            if let TextSource::Regex(cond) = source {
                return regex_candidates(store, cond, input);
            }
            let probe = probe.get_or_init(|| source.probe());
            store.candidates(&probe.grams, &probe.codepoints, input)
        }))
    }

    pub(super) fn tally(&self, inventory: &mut IndexInventory) -> Result<(), Error> {
        assert_eq!(inventory.distinct_keys, 0);
        let mut keys = BTreeSet::new();
        let mut scalars = BTreeSet::new();
        for segment in &self.0 {
            segment.visit(|key, column| {
                keys.insert(key);
                inventory.posting_memberships += column.members();
                inventory.payload_bytes += size_of::<u16>() as u64 + column.length() as u64;
            });
            segment.visit_codepoints(|key, column| {
                scalars.insert(key);
                inventory.posting_memberships += column.members();
                inventory.payload_bytes += size_of::<u32>() as u64 + column.length() as u64;
            });
        }
        inventory.distinct_keys = (keys.len() + scalars.len()) as u64;
        assert!(inventory.posting_memberships >= inventory.distinct_keys);
        assert!(
            inventory.payload_bytes
                >= (keys.len() * size_of::<u16>() + scalars.len() * size_of::<u32>()) as u64
        );
        Ok(())
    }
}

fn regex_candidates<'a>(
    store: &'a BigramIndex,
    condition: &RegexCondition,
    input: Option<&Slots>,
) -> Cow<'a, Slots> {
    match condition {
        RegexCondition::Literal { grams, scalars } => store.candidates(grams, scalars, input),
        RegexCondition::SkipGram(gram) => store.candidates(std::slice::from_ref(gram), &[], input),
        RegexCondition::All(parts) => {
            let (first, rest) = parts.split_first().expect("nonempty conjunction");
            let mut rows = regex_candidates(store, first, input);
            for part in rest {
                if rows.is_empty() {
                    break;
                }
                rows = regex_candidates(store, part, Some(&rows));
            }
            rows
        }
        RegexCondition::Any(parts) => {
            let mut rows = Slots::default();
            for part in parts {
                rows.union(&regex_candidates(store, part, input));
            }
            Cow::Owned(rows)
        }
    }
}
