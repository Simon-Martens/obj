use super::{
    IndexBackend, Prepared,
    bigram::{self, BigramIndex},
};
use crate::{
    Error,
    diagnostics::{IndexInventory, ScanReason},
    index::{Index, IndexInfo, IndexTarget},
    query::term::BoundTerm,
};
use std::{collections::BTreeSet, sync::OnceLock};

/// Whole-record text postings across the collection's covered segments.
pub(super) struct TextIndex(pub(super) Vec<std::sync::Arc<BigramIndex>>);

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
        Index::new(info, self)
    }
}

impl IndexBackend for TextIndex {
    fn prepare<'a>(&'a self, term: &'a BoundTerm<'_>) -> Result<Prepared<'a>, ScanReason> {
        let BoundTerm::Fts(needle) = term else {
            return Err(ScanReason::UnsupportedComparison);
        };
        if needle.folded().len() < 2 {
            return Err(ScanReason::ShortNeedle);
        }
        let grams = OnceLock::new();
        Ok(Prepared {
            lookup: Box::new(move |segment, input| {
                Ok(self.0.get(segment).map(|store| {
                    store.candidates(
                        grams.get_or_init(|| bigram::query_keys(needle.folded())),
                        input,
                    )
                }))
            }),
            check: Some(Box::new(|row, scratch| needle.matches(row, scratch))),
        })
    }

    fn tally(&self, inventory: &mut IndexInventory) -> Result<(), Error> {
        let mut keys = BTreeSet::new();
        for segment in &self.0 {
            segment.visit(|key, column| {
                keys.insert(key);
                inventory.posting_memberships += column.members();
                inventory.payload_bytes += size_of::<u16>() as u64 + column.length() as u64;
            });
        }
        inventory.distinct_keys = keys.len() as u64;
        Ok(())
    }
}
