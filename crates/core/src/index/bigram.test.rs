use std::collections::{BTreeMap, BTreeSet};

use unicode_casefold::{Locale, UnicodeCaseFold, Variant};

use super::{BigramBuilder, SCALAR_BITS, SKIP_ONE};
use crate::storage::Backend;

#[test]
fn bulk_postings_match_scalar_windows_across_word_boundaries() {
    for backend in [Backend::Memory, Backend::Sorted] {
        for count in [0, 1, 63, 64, 65, 127, 128, 129] {
            let mut builder = BigramBuilder::default();
            let mut expected = BTreeMap::<u64, BTreeSet<u32>>::new();
            for slot in 0..count {
                let spans: &[&str] = match slot % 5 {
                    0 => &["aaaAa", "a", "a"],
                    1 => &["Aßİ𐐀", "ﬃ"],
                    2 => &["1808", "08"],
                    3 => &["", "🙂"],
                    _ => &[],
                };
                builder.add_record(slot, spans.iter().copied());
                for span in spans {
                    let chars: Vec<_> = span
                        .case_fold_with(Variant::Full, Locale::NonTurkic)
                        .collect();
                    for (width, tag) in [(2, 0), (3, SKIP_ONE)] {
                        for window in chars.windows(width) {
                            let key = tag
                                | (u64::from(window[0]) << SCALAR_BITS)
                                | u64::from(window[width - 1]);
                            expected.entry(key).or_default().insert(slot);
                        }
                    }
                }
            }
            let index = builder.finish(count, backend);
            index.visit(|key, slots| {
                assert!(slots.iter().eq(expected.remove(&key).unwrap()));
            });
            assert!(expected.is_empty());
        }
    }
}
