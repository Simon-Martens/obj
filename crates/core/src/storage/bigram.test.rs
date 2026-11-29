use std::collections::{BTreeMap, BTreeSet};

use unicode_casefold::{Locale, UnicodeCaseFold, Variant};

use super::{BigramBuilder, Gram};
use crate::storage::DictionaryBackend;

#[test]
fn bulk_postings_match_folded_utf8_windows_across_word_boundaries() {
    for backend in [DictionaryBackend::Memory, DictionaryBackend::Sorted] {
        let mut builder = BigramBuilder::new(backend);
        for count in [0, 1, 63, 64, 65, 3, 127, 128, 129] {
            let mut expected = BTreeMap::<Gram, BTreeSet<u32>>::new();
            for slot in 0..count {
                let spans: &[&str] = match slot % 5 {
                    _ if count == 3 => &[],
                    0 => &["aaaAa", "a", "a", "Σς", "𝄞", "\u{10ffff}", "\0ß"],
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
                    let folded: String = span
                        .case_fold_with(Variant::Full, Locale::NonTurkic)
                        .collect();
                    for width in [2, 3] {
                        for window in folded.as_bytes().windows(width) {
                            let pair = u16::from_be_bytes([window[0], window[width - 1]]);
                            let key = if width == 2 {
                                Gram::Adjacent(pair)
                            } else {
                                Gram::SkipOne(pair)
                            };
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
    use super::{BLOCKS_MAX, Channel, PAIR_COUNT};
    for backend in [DictionaryBackend::Memory, DictionaryBackend::Sorted] {
        let mut channel = Channel::new(backend);
        for pair in 0..=u16::MAX {
            channel.add(pair, 1);
        }
        channel.add(0, 3);
        channel.flush(0);
        let pairs = PAIR_COUNT / 2;
        let words = BLOCKS_MAX / pairs + 1;
        for word in 1..=words {
            for pair in 0..pairs as u16 {
                channel.add(pair, 1);
            }
            channel.flush(word as u32 * 64);
            assert!(channel.blocks.len() <= BLOCKS_MAX);
        }
        let postings = channel.finish();
        for pair in 0..=u16::MAX {
            let slots = postings.posting(pair).unwrap();
            let mut expected = vec![0];
            if pair == 0 {
                expected.push(1);
            }
            if usize::from(pair) < pairs {
                expected.extend((1..=words as u32).map(|word| 64 * word));
            }
            assert!(slots.iter().eq(expected));
        }
    }
}
