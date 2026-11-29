use std::collections::{BTreeMap, BTreeSet};

use unicode_casefold::{Locale, UnicodeCaseFold, Variant};

use super::{BigramBuilder, SCALAR_BITS, SKIP_ONE};
use crate::storage::DictionaryBackend;

#[test]
fn bulk_postings_match_scalar_windows_across_word_boundaries() {
    for backend in [DictionaryBackend::Memory, DictionaryBackend::Sorted] {
        let mut builder = BigramBuilder::new(backend);
        for count in [0, 1, 63, 64, 65, 3, 127, 128, 129] {
            let mut expected = BTreeMap::<u64, BTreeSet<u32>>::new();
            for slot in 0..count {
                let spans: &[&str] = match slot % 5 {
                    _ if count == 3 => &[],
                    0 => &["aaaAa", "a", "a"],
                    1 => &["Aßİ𐐀", "ﬃ"],
                    2 => &["1808", "08"],
                    3 => &["", "🙂"],
                    _ => &[],
                };
                for span in spans {
                    builder.add_span(slot, span);
                }
                builder.finish_record(slot);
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
            let index = builder.finish(count);
            index.visit(|key, slots| {
                assert!(slots.iter().eq(expected.remove(&key).unwrap()));
            });
            assert!(expected.is_empty());
        }
    }
}

thread_local! {
    pub(super) static PREPARATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn only_indexed_execution_prepares_a_text_probe_once_per_term() {
    use crate::{CaseSensitivity, Collection, Query, Settings, Term};
    let records = vec![serde_json::json!("abc"); 5];
    let query = Query {
        terms: vec![Term::Fts {
            needle: "abc".into(),
            case: CaseSensitivity::Sensitive,
        }],
        ..Query::default()
    };
    for auto_fts in [false, true] {
        let collection = Collection::build_segmented(
            &records,
            Settings {
                auto_fts,
                fields: vec![],
            },
            2,
            DictionaryBackend::Memory,
        )
        .unwrap();
        PREPARATIONS.set(0);
        collection.explain(&query).unwrap();
        assert_eq!(PREPARATIONS.get(), 0);
        let summary = collection.execute(&query, |_| Ok::<_, ()>(())).unwrap();
        assert_eq!(summary.total, 5);
        assert_eq!(PREPARATIONS.get(), usize::from(auto_fts));
    }
}

#[test]
fn bounded_batches_merge_overlapping_slots_and_later_words() {
    use super::{BLOCKS_MAX, Channel, WORDS_MAX};
    for backend in [DictionaryBackend::Memory, DictionaryBackend::Sorted] {
        let mut channel = Channel::new(backend);
        for pair in 0..WORDS_MAX as u64 {
            channel.add(pair, 1, 0);
        }
        channel.add(0, 3, 0);
        channel.flush(0);
        let pairs = WORDS_MAX / 2;
        let words = BLOCKS_MAX / pairs + 1;
        for word in 1..=words {
            for pair in 0..pairs as u64 {
                channel.add(pair, 1, word as u32 * 64);
            }
            channel.flush(word as u32 * 64);
            assert!(channel.blocks.len() <= BLOCKS_MAX);
        }
        let postings = channel.finish();
        for pair in 0..WORDS_MAX as u64 {
            let slots = postings.posting(pair).unwrap();
            let mut expected = vec![0];
            if pair == 0 {
                expected.push(1);
            }
            if pair < pairs as u64 {
                expected.extend((1..=words as u32).map(|word| 64 * word));
            }
            assert!(slots.iter().eq(expected));
        }
    }
}
