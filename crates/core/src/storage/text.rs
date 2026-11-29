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

impl bigram::BigramBuilder {
    pub(super) fn add_record(&mut self, slot: u32, row: &dyn crate::Record) -> Result<(), Error> {
        crate::model::record::any_span(row, 0, &mut |span| {
            self.add_span(slot, span);
            false
        })?;
        self.finish_record(slot);
        Ok(())
    }
}
/// Whole-record text postings across the collection's covered segments.
pub(super) struct TextIndex(pub(super) Vec<BigramIndex>);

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
        if needle.folded().chars().nth(1).is_none() {
            return Err(ScanReason::ShortNeedle);
        }
        let grams = OnceLock::new();
        Ok(Prepared {
            lookup: Box::new(move |segment| {
                Ok(self.0.get(segment).map(|store| {
                    store.candidates(grams.get_or_init(|| bigram::query_keys(needle.folded())))
                }))
            }),
            check: Some(Box::new(|row, scratch| needle.matches(row, scratch))),
        })
    }
    fn tally(&self, inventory: &mut IndexInventory) -> Result<(), Error> {
        let mut keys = BTreeSet::new();
        for segment in &self.0 {
            segment.visit(|key, slots| {
                keys.insert(key);
                inventory.posting_memberships += slots.len();
                inventory.payload_bytes += 8 + slots.serialized_bytes();
            });
        }
        inventory.distinct_keys = keys.len() as u64;
        Ok(())
    }
}
