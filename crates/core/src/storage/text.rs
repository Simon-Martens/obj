use super::{
    Backend, Prepared, Slots,
    bigram::{self, BigramIndex},
};
use crate::{
    CaseSensitivity, Error,
    diagnostics::{IndexInventory, ScanReason},
    index::{Index, IndexInfo, IndexTarget},
    query::{term::BoundTerm, text::Needle},
};
use std::{borrow::Cow, collections::BTreeSet, sync::OnceLock};

/// Posting keys prepared once and shared by segment lookups.
pub(crate) struct TextProbe {
    grams: Vec<bigram::Gram>,
    codepoints: Vec<u32>,
}

/// Whole-record text postings across the collection's covered segments.
#[derive(Clone)]
pub(crate) struct TextIndex(pub(super) Vec<std::sync::Arc<BigramIndex>>);

impl TextIndex {
    pub(super) fn seal(self, covered_slots: u64) -> Index {
        let info = IndexInfo {
            target: IndexTarget::WholeRecord,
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
        let BoundTerm::Fts(needle) = term else {
            return Err(ScanReason::UnsupportedComparison);
        };
        let exact =
            needle.case == CaseSensitivity::Sensitive && needle.literal.chars().nth(1).is_none();
        if !exact && needle.folded().len() < 2 {
            return Err(ScanReason::ShortNeedle);
        }
        Ok(Prepared::Text {
            index: self,
            needle,
            probe: OnceLock::new(),
            verify: !exact,
        })
    }

    pub(super) fn lookup<'a>(
        &'a self,
        segment: usize,
        needle: &Needle<'_>,
        probe: &OnceLock<TextProbe>,
        input: Option<&Slots>,
    ) -> Result<Option<Cow<'a, Slots>>, Error> {
        Ok(self.0.get(segment).map(|store| {
            let probe = probe.get_or_init(|| {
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
            });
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
                inventory.payload_bytes += size_of::<u16>() as u64 + column.payload_bytes();
            });
            segment.visit_codepoints(|key, column| {
                scalars.insert(key);
                inventory.posting_memberships += column.members();
                inventory.payload_bytes += size_of::<u32>() as u64 + column.payload_bytes();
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
