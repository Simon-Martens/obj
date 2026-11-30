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
        for pair in 0..u16::MAX {
            channel.add(pair, 1);
        }
        channel.add(0, 3);
        channel.flush(0);
        let pairs = PAIR_COUNT / 2;
        let words = 2 * BLOCKS_MAX / pairs + 1;
        for word in 1..=words {
            for pair in 0..pairs as u16 {
                channel.add(pair, 1);
            }
            if word == words {
                channel.add(u16::MAX, 1);
            }
            channel.flush(word as u32 * 64);
            assert!(channel.blocks.len() <= BLOCKS_MAX);
        }
        let postings = channel.finish(words as u32 * 64 + 1);
        for pair in 0..=u16::MAX {
            let slots = postings.posting(pair).unwrap().slots();
            let mut expected = if pair == u16::MAX {
                vec![words as u32 * 64]
            } else {
                vec![0]
            };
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

#[test]
fn packed_encodings_and_intersections_match_record_sets() {
    use super::{Column, GramBlock, Packed};
    let count: u32 = 20001;
    // Include a multi-byte first gap, slot zero, and a non-word-aligned last slot.
    let sets: Vec<Vec<u32>> = vec![
        (0..count).filter(|n| n % 2 == 0).collect(),
        (0..count).filter(|n| n % 3 == 0).collect(),
        vec![0, 127, 255, 16639, count - 1],
        vec![16639, count - 1],
        vec![655, 12345],
    ];
    let mut packed = Packed::new(count);
    for (key, set) in sets.iter().enumerate() {
        let blocks: Vec<_> = set
            .chunk_by(|a, b| a / 64 == b / 64)
            .map(|group| GramBlock {
                first_slot: group[0] & !63,
                pair: key as u16,
                bits: group.iter().fold(0, |word, s| word | 1 << (s % 64)),
            })
            .collect();
        packed.push(&blocks);
        let column = packed.posting(key as u16).unwrap();
        assert_eq!(matches!(column, Column::Dense(_)), key < 2);
        assert!(column.slots().iter().eq(set.iter().copied()));
    }
    for a in 0..sets.len() {
        for b in 0..sets.len() {
            for c in 0..sets.len() {
                let mut columns = [a, b, c].map(|i| packed.posting(i as u16).unwrap());
                let expected = sets[a].iter().copied().filter(|x| {
                    sets[b].binary_search(x).is_ok() && sets[c].binary_search(x).is_ok()
                });
                assert!(Column::intersect(&mut columns, None).iter().eq(expected));
            }
        }
    }
    assert!(packed.posting(u16::MAX).is_none());
    let mut tie = Packed::new(64);
    tie.push(&[GramBlock {
        pair: u16::MAX,
        first_slot: 0,
        bits: 255,
    }]);
    assert!(matches!(tie.posting(u16::MAX), Some(Column::Dense(_))));
    // In a 256-slot segment, 31 members can reach the 32-byte dense cost:
    // the gap from 29 to 255 needs two bytes.
    let mut long_gap = Packed::new(256);
    let blocks = [
        GramBlock {
            pair: 0,
            first_slot: 0,
            bits: (1 << 30) - 1,
        },
        GramBlock {
            pair: 0,
            first_slot: 192,
            bits: 1 << 63,
        },
    ];
    long_gap.push(&blocks);
    assert!(matches!(long_gap.posting(0), Some(Column::Dense(_))));
    // Wide segment sizes must not require allocating a full dense column for two rare slots.
    let mut wide = Packed::new(u32::MAX);
    wide.push(&[
        GramBlock {
            pair: 0,
            first_slot: 0,
            bits: 1,
        },
        GramBlock {
            pair: 0,
            first_slot: u32::MAX - 63,
            bits: 1 << 62,
        },
    ]);
    assert!(
        wide.posting(0)
            .unwrap()
            .slots()
            .iter()
            .eq([0, u32::MAX - 1])
    );
}

#[test]
fn generated_gram_queries_match_independent_candidate_sets() {
    let mut builder = BigramBuilder::new(DictionaryBackend::Memory);
    let mut expected = BTreeMap::<Gram, BTreeSet<u32>>::new();
    let mut random = 7u32;
    for slot in 0..1025 {
        let mut bytes = Vec::new();
        for _ in 0..10 {
            random = random.wrapping_mul(1664525).wrapping_add(1013904223);
            bytes.push(b'a' + ((random >> 24) % 12) as u8);
        }
        builder.add_span(slot, std::str::from_utf8(&bytes).unwrap());
        builder.finish_record(slot);
        for pair in bytes.windows(2) {
            expected
                .entry(Gram::Adjacent(u16::from_be_bytes([pair[0], pair[1]])))
                .or_default()
                .insert(slot);
        }
        for pair in bytes.windows(3) {
            expected
                .entry(Gram::SkipOne(u16::from_be_bytes([pair[0], pair[2]])))
                .or_default()
                .insert(slot);
        }
    }
    let index = builder.finish(1025);
    let mut keys: Vec<_> = expected.keys().copied().collect();
    keys.push(Gram::Adjacent(0xffff));
    for (i, &a) in keys.iter().enumerate() {
        for j in [0, 3, 11, 57, keys.len() - 1] {
            let b = keys[(i + j) % keys.len()];
            let candidates = (0..1025).filter(|s| {
                [a, b]
                    .iter()
                    .all(|k| expected.get(k).is_some_and(|set| set.contains(s)))
            });
            assert!(index.candidates(&[a, b], None).iter().eq(candidates));
        }
    }
}

#[test]
fn text_probes_restrict_dense_sparse_and_missing_pairs_to_field_slots() {
    use super::Slots;
    let mut b = BigramBuilder::new(DictionaryBackend::Memory);
    for i in 0..4096 {
        b.add_span(
            i,
            if i % 113 == 0 {
                "common rare"
            } else {
                "common"
            },
        );
        b.finish_record(i);
    }
    let index = b.finish(4096);
    for ids in [
        vec![7, 903],
        vec![0, 113, 114],
        vec![],
        (0..4096).step_by(2).collect(),
    ] {
        let input = Slots::from_sorted(ids.into_iter());
        for text in ["common", "rare", "qq"] {
            let keys = super::query_keys(text);
            let mut expected = index.candidates(&keys, None).into_owned();
            expected.intersect(&input);
            let actual = index.candidates(&keys, Some(&input));
            assert!(actual.iter().eq(expected.iter()));
        }
    }
}
