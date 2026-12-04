use std::collections::{BTreeMap, BTreeSet};

use unicode_casefold::{Locale, UnicodeCaseFold, Variant};

use super::{BigramBuilder, BigramIndex, Gram, Slots, query_keys};
use crate::{FtsBackend, storage::DictionaryBackend};

fn assert_bulk_postings_match(backend: FtsBackend) {
    let mut builder = BigramBuilder::with_backend(backend);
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
        assert_eq!(
            matches!(index, BigramIndex::BTree { .. }),
            backend == FtsBackend::BTree
        );
        index.visit(|key, column| {
            assert!(column.slots().iter().eq(expected.remove(&key).unwrap()));
        });
        assert!(expected.is_empty());
    }
}

#[test]
fn bulk_postings_match_folded_utf8_windows_across_word_boundaries() {
    for backend in [FtsBackend::Packed, FtsBackend::BTree] {
        assert_bulk_postings_match(backend);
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
        let summary = collection.query(&query).for_each(|_| {}).unwrap();
        assert_eq!(summary.total, 5);
        assert_eq!(PREPARATIONS.get(), usize::from(auto_fts));
    }
}

#[test]
fn bounded_batches_merge_overlapping_slots_and_later_words() {
    use super::{BLOCKS_MAX, Channel, PAIR_COUNT};
    let mut channel = Channel::new();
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
        assert!(channel.staged.blocks.len() <= BLOCKS_MAX);
    }
    let postings = channel.staged.finish(words as u32 * 64 + 1);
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

#[test]
fn packed_encodings_and_intersections_match_record_sets() {
    use super::{Column, PackedBuilder, SlotBlock};
    let count: u32 = 20001;
    // Include a multi-byte first gap, slot zero, and a non-word-aligned last slot.
    let sets: Vec<Vec<u32>> = vec![
        (0..count).filter(|n| n % 2 == 0).collect(),
        (0..count).filter(|n| n % 3 == 0).collect(),
        vec![0, 127, 255, 16639, count - 1],
        vec![16639, count - 1],
        vec![655, 12345],
    ];
    let mut builder = PackedBuilder::<u16>::new(count);
    for (key, set) in sets.iter().enumerate() {
        let blocks: Vec<_> = set
            .chunk_by(|a, b| a / 64 == b / 64)
            .map(|group| SlotBlock {
                first_slot: group[0] & !63,
                key: key as u16,
                bits: group.iter().fold(0, |word, s| word | 1 << (s % 64)),
            })
            .collect();
        builder.push(&blocks);
        let mut spilled_builder = PackedBuilder::<u16>::new(count);
        spilled_builder.push_slots(key as u16, &super::Slots::from_sorted(set.iter().copied()));
        let spilled = spilled_builder.seal();
        let spilled_column = spilled.posting(key as u16).unwrap();
        assert!(spilled_column.slots().iter().eq(set.iter().copied()));
        assert_eq!(matches!(spilled_column, Column::Dense(_)), key < 2);
    }
    let packed = builder.seal();
    for (key, set) in sets.iter().enumerate() {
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
}

#[test]
fn packed_encoding_handles_size_ties_and_the_largest_slot() {
    use super::{Column, PackedBuilder, SlotBlock};

    let mut tie = PackedBuilder::<u16>::new(64);
    tie.push(&[SlotBlock {
        key: u16::MAX,
        first_slot: 0,
        bits: 255,
    }]);
    let tie = tie.seal();
    assert!(matches!(tie.posting(u16::MAX), Some(Column::Dense(_))));
    // In a 256-slot segment, 31 members can reach the 32-byte dense cost:
    // the gap from 29 to 255 needs two bytes.
    let mut long_gap = PackedBuilder::<u16>::new(256);
    let blocks = [
        SlotBlock {
            key: 0,
            first_slot: 0,
            bits: (1 << 30) - 1,
        },
        SlotBlock {
            key: 0,
            first_slot: 192,
            bits: 1 << 63,
        },
    ];
    long_gap.push(&blocks);
    let long_gap = long_gap.seal();
    assert!(matches!(long_gap.posting(0), Some(Column::Dense(_))));
    // Wide segment sizes must not require allocating a full dense column for two rare slots.
    let mut wide = PackedBuilder::<u16>::new(u32::MAX);
    wide.push(&[
        SlotBlock {
            key: 0,
            first_slot: 0,
            bits: 1,
        },
        SlotBlock {
            key: 0,
            first_slot: u32::MAX - 63,
            bits: 1 << 62,
        },
    ]);
    let wide = wide.seal();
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
    let mut builder = BigramBuilder::new();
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
            assert!(index.candidates(&[a, b], &[], None).iter().eq(candidates));
        }
    }
}

#[test]
fn text_probes_restrict_dense_sparse_and_missing_pairs_to_field_slots() {
    use super::Slots;
    let mut b = BigramBuilder::new();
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
            let mut expected = index.candidates(&keys, &[], None).into_owned();
            expected.intersect(&input);
            let actual = index.candidates(&keys, &[], Some(&input));
            assert!(actual.iter().eq(expected.iter()));
        }
    }
}

fn build_pair(records: &[Vec<String>]) -> (BigramIndex, BigramIndex) {
    let mut packed = BigramBuilder::with_backend(FtsBackend::Packed);
    let mut btree = BigramBuilder::with_backend(FtsBackend::BTree);
    for (slot, spans) in records.iter().enumerate() {
        let slot = slot as u32;
        for span in spans {
            packed.add_span(slot, span);
            btree.add_span(slot, span);
        }
        packed.finish_record(slot);
        btree.finish_record(slot);
    }
    let count = records.len() as u32;
    (packed.finish(count), btree.finish(count))
}

fn fold_needle(raw: &str) -> Vec<Gram> {
    let folded: String = raw
        .case_fold_with(Variant::Full, Locale::NonTurkic)
        .collect();
    query_keys(&folded)
}

#[test]
fn packed_and_btree_match_on_unicode_and_generated_queries() {
    let unicode = [
        "Straße",
        "STRASSE",
        "München 1808",
        "Σς ﬃ",
        "𝄞𐐀🙂",
        "a",
        "",
        "straße café",
    ];
    let mut random = 19u32;
    let mut records: Vec<Vec<String>> = unicode.iter().map(|s| vec![(*s).to_string()]).collect();
    for i in 0..320 {
        let mut bytes = Vec::with_capacity(12);
        for _ in 0..12 {
            random = random.wrapping_mul(1664525).wrapping_add(1013904223);
            bytes.push(b'a' + ((random >> 24) % 10) as u8);
        }
        let mut spans = vec![String::from_utf8(bytes).unwrap()];
        if i % 17 == 0 {
            spans.push("Straße".to_string());
        }
        if i % 29 == 0 {
            spans.push("München".to_string());
        }
        records.push(spans);
    }
    let (packed, btree) = build_pair(&records);
    let needles = [
        "ss", "Straße", "strasse", "STRASSE", "münchen", "σς", "ffi", "𝄞", "🙂", "café", "ab",
        "abc", "abcd", "zzzz",
    ];
    for needle in needles {
        let keys = fold_needle(needle);
        assert!(!keys.is_empty());
        let p = packed.candidates(&keys, &[], None);
        let b = btree.candidates(&keys, &[], None);
        assert!(p.iter().eq(b.iter()), "mismatch for needle {needle}");
        let first = keys[0];
        // Single-gram probes exercise `Cow::Borrowed` on the BTree backend.
        let p_one = packed.candidates(&[first], &[], None);
        let b_one = btree.candidates(&[first], &[], None);
        if !b_one.is_empty() {
            assert!(matches!(b_one, std::borrow::Cow::Borrowed(_)));
        }
        assert!(p_one.iter().eq(b_one.iter()));
        let p_dup = packed.candidates(&[first, first], &[], None);
        let b_dup = btree.candidates(&[first, first], &[], None);
        assert!(p_dup.iter().eq(b_dup.iter()));
    }
}

#[test]
fn packed_and_btree_match_on_empty_segments_and_missing_grams() {
    let empty_records: Vec<Vec<String>> = Vec::new();
    let short_records: Vec<Vec<String>> = vec![vec!["".into()], vec!["x".into()], vec!["y".into()]];
    let normal_records: Vec<Vec<String>> = vec![vec!["Straße".into()], vec!["alpha".into()]];
    let missing_keys = [
        vec![Gram::Adjacent(0xffff)],
        vec![Gram::SkipOne(0xffff)],
        vec![
            Gram::Adjacent(u16::from_be_bytes(*b"st")),
            Gram::SkipOne(0xffff),
        ],
    ];
    let inputs = [
        None,
        Some(Slots::default()),
        Some(Slots::One(0)),
        Some(Slots::from_sorted([0, 1].into_iter())),
    ];
    for records in [&empty_records, &short_records, &normal_records] {
        let (packed, btree) = build_pair(records);
        if records.len() != normal_records.len() {
            let mut visited = 0usize;
            packed.visit(|_, _| visited += 1);
            btree.visit(|_, _| visited += 1);
            assert_eq!(visited, 0);
        }
        for keys in &missing_keys {
            for input in &inputs {
                let p = packed.candidates(keys, &[], input.as_ref());
                let b = btree.candidates(keys, &[], input.as_ref());
                assert!(p.is_empty());
                assert!(b.is_empty());
            }
        }
    }
}

#[test]
fn packed_and_btree_match_with_one_sparse_and_dense_inputs() {
    let records: Vec<Vec<String>> = (0..4096)
        .map(|i| {
            let mut spans = vec!["common".to_string()];
            if i % 7 == 0 {
                spans.push("medium".to_string());
            }
            if i % 113 == 0 {
                spans.push("rare".to_string());
            }
            if i == 777 {
                spans.push("unique".to_string());
            }
            spans
        })
        .collect();
    let (packed, btree) = build_pair(&records);
    let empty = Slots::default();
    let one_hit = Slots::One(777);
    let one_miss = Slots::One(1);
    let sparse_tiny = Slots::from_sorted([0, 777].into_iter());
    let sparse_mid = Slots::from_sorted((0..4096).step_by(199));
    let dense_half = Slots::from_sorted((0..4096).step_by(2));
    let dense_all = Slots::all(4096);
    assert!(matches!(one_hit, Slots::One(_)));
    assert!(matches!(sparse_tiny, Slots::Sparse(_)));
    assert!(matches!(sparse_mid, Slots::Sparse(_)));
    assert!(matches!(dense_half, Slots::Dense { .. }));
    assert!(matches!(dense_all, Slots::Dense { .. }));
    let inputs = [
        &empty,
        &one_hit,
        &one_miss,
        &sparse_tiny,
        &sparse_mid,
        &dense_half,
        &dense_all,
    ];
    for needle in [
        "co",
        "common",
        "medium",
        "rare",
        "unique",
        "common rare",
        "qq",
    ] {
        let keys = fold_needle(needle);
        for input in inputs {
            let p = packed.candidates(&keys, &[], Some(input));
            let b = btree.candidates(&keys, &[], Some(input));
            let mut oracle = packed.candidates(&keys, &[], None).into_owned();
            oracle.intersect(input);
            assert!(p.iter().eq(oracle.iter()));
            assert!(b.iter().eq(oracle.iter()));
        }
    }
}

fn fill_spilled_channel(channel: &mut super::Channel) -> (usize, usize) {
    use super::{BLOCKS_MAX, PAIR_COUNT};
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
        assert!(channel.staged.blocks.len() <= BLOCKS_MAX);
    }
    assert!(channel.staged.postings.is_some());
    (pairs, words)
}

#[test]
fn spilled_channel_btree_matches_packed_and_reuses_buffers() {
    use super::Channel;
    let mut packed_ch = Channel::new();
    let mut btree_ch = Channel::new();
    let (_, words) = fill_spilled_channel(&mut packed_ch);
    let _ = fill_spilled_channel(&mut btree_ch);
    let btree_cap_before = btree_ch.staged.blocks.capacity();
    assert!(btree_cap_before > 0);
    let packed = packed_ch.staged.finish(words as u32 * 64 + 1);
    let btree = btree_ch.staged.finish_btree();
    assert!(btree_ch.staged.blocks.is_empty());
    assert!(btree_ch.staged.blocks.capacity() >= btree_cap_before);
    assert_eq!(btree.len(), usize::from(u16::MAX) + 1);
    for pair in 0..=u16::MAX {
        let p_slots = packed.posting(pair).unwrap().slots();
        let b_slots = btree.get(&pair).unwrap();
        assert!(p_slots.iter().eq(b_slots.iter()));
    }
}

fn trigger_builder_spill(builder: &mut BigramBuilder) -> u32 {
    // Feed both channels through the `BLOCKS_MAX` spill path while keeping `count` word-aligned.
    let (_, words) = fill_spilled_channel(&mut builder.adjacent);
    let (_, skip_words) = fill_spilled_channel(&mut builder.skip_one);
    assert_eq!(words, skip_words);
    let count = (words as u32 + 1) * 64;
    builder.count = count;
    count
}

#[test]
fn bigram_builder_reset_reuses_buffers_across_spilled_segments() {
    for backend in [FtsBackend::Packed, FtsBackend::BTree] {
        let mut builder = BigramBuilder::with_backend(backend);
        let spilled_count = trigger_builder_spill(&mut builder);
        let adj_cap = builder.adjacent.staged.blocks.capacity();
        let skip_cap = builder.skip_one.staged.blocks.capacity();
        assert!(adj_cap > 0);
        assert!(skip_cap > 0);
        let spilled = builder.finish(spilled_count);
        assert!(
            !spilled
                .candidates(&[Gram::Adjacent(0)], &[], None)
                .is_empty()
        );
        assert!(builder.adjacent.staged.blocks.capacity() >= adj_cap);
        assert!(builder.skip_one.staged.blocks.capacity() >= skip_cap);

        // Simulate an aborted mid-segment write, then reset and seal a clean segment.
        builder.reset();
        builder.add_span(0, "aborted_stale");
        builder.finish_record(0);
        builder.reset();
        assert!(builder.adjacent.staged.blocks.capacity() >= adj_cap);
        assert!(builder.skip_one.staged.blocks.capacity() >= skip_cap);

        builder.add_span(0, "Straße");
        builder.finish_record(0);
        builder.add_span(1, "clean");
        builder.finish_record(1);
        let fresh = builder.finish(2);
        assert_eq!(
            matches!(fresh, BigramIndex::BTree { .. }),
            backend == FtsBackend::BTree
        );
        assert!(
            fresh
                .candidates(&fold_needle("aborted_stale"), &[], None)
                .is_empty()
        );
        assert_eq!(
            fresh
                .candidates(&fold_needle("strasse"), &[], None)
                .iter()
                .collect::<Vec<_>>(),
            vec![0]
        );
        assert_eq!(
            fresh
                .candidates(&fold_needle("clean"), &[], None)
                .iter()
                .collect::<Vec<_>>(),
            vec![1]
        );
    }
}

fn empty_text_inventory(segments: u32, slots: u64) -> crate::diagnostics::IndexInventory {
    use crate::{
        diagnostics::IndexInventory,
        index::{IndexInfo, IndexTarget},
    };
    IndexInventory {
        info: IndexInfo {
            target: IndexTarget::WholeRecord,
            equality: false,
            range: false,
            literal_text: true,
            scalar_order: false,
            covered_segments: segments,
            covered_slots: slots,
        },
        distinct_keys: 0,
        posting_memberships: 0,
        payload_bytes: 0,
    }
}

#[test]
fn packed_and_btree_visit_and_tally_parity() {
    use crate::storage::text::TextIndex;
    use std::sync::Arc;

    let seg_inputs: Vec<Vec<Vec<String>>> = vec![
        vec![
            vec!["Straße".into()],
            vec!["München".into()],
            vec!["STRASSE".into()],
        ],
        vec![],
        (0..200)
            .map(|i| {
                vec![if i % 2 == 0 {
                    "common".into()
                } else {
                    format!("row{i}")
                }]
            })
            .collect(),
    ];
    let mut packed_segs = Vec::new();
    let mut btree_segs = Vec::new();
    for records in &seg_inputs {
        let (p, b) = build_pair(records);
        let mut p_map = BTreeMap::new();
        let mut b_map = BTreeMap::new();
        p.visit(|k, col| {
            assert!(col.payload_bytes() > 0);
            p_map.insert(k, (col.members(), col.slots().iter().collect::<Vec<_>>()));
        });
        b.visit(|k, col| {
            assert!(col.payload_bytes() > 0);
            b_map.insert(k, (col.members(), col.slots().iter().collect::<Vec<_>>()));
        });
        assert_eq!(p_map, b_map);
        packed_segs.push(Arc::new(p));
        btree_segs.push(Arc::new(b));
    }
    let mut packed_inv = empty_text_inventory(seg_inputs.len() as u32, 203);
    let mut btree_inv = empty_text_inventory(seg_inputs.len() as u32, 203);
    TextIndex(packed_segs).tally(&mut packed_inv).unwrap();
    TextIndex(btree_segs).tally(&mut btree_inv).unwrap();
    assert_eq!(packed_inv.distinct_keys, btree_inv.distinct_keys);
    assert_eq!(
        packed_inv.posting_memberships,
        btree_inv.posting_memberships
    );
    assert!(packed_inv.distinct_keys > 0);
    assert!(packed_inv.payload_bytes > 0);
    assert!(btree_inv.payload_bytes > 0);
}

#[test]
fn exact_scalar_postings_cover_single_spans_across_words_and_builder_reuse() {
    let spans = ["a", "A", "ü", "Ü", "ß", "Ω", "中", "🎉"];
    for backend in [super::FtsBackend::Packed, super::FtsBackend::BTree] {
        let mut builder = super::BigramBuilder::with_backend(backend);
        builder.add_span(0, "stale🦀");
        builder.reset();
        for slot in 0..193 {
            builder.add_span(slot, spans[slot as usize % spans.len()]);
            builder.finish_record(slot);
        }
        let index = builder.finish(193);
        for (i, span) in spans.iter().enumerate() {
            let key = super::query_codepoints(span);
            assert!(
                index
                    .candidates(&[], &key, None)
                    .iter()
                    .eq((i as u32..193).step_by(spans.len()))
            );
        }
        for absent in ["🦀", "s", "S"] {
            assert!(
                index
                    .candidates(&[], &super::query_codepoints(absent), None)
                    .is_empty()
            );
        }
    }
}

#[test]
fn scalar_postings_merge_spilled_words_before_sealing() {
    let count = super::BLOCKS_MAX / 2 + 1;
    let mut channel = super::CodepointChannel::new();
    for word in 0..2 {
        // Supplementary plane keys exercise the wide-key spill path without surrogate gaps.
        for key in 0x10000..0x10000 + count as u32 {
            channel.add(char::from_u32(key).unwrap(), 1);
        }
        channel.flush(word * 64);
    }
    assert!(channel.staged.postings.is_some());
    let packed = channel.staged.finish(65);
    for key in [0x10000, 0x10000 + count as u32 - 1] {
        assert!(packed.posting(key).unwrap().slots().iter().eq([0, 64]));
    }
}

#[cfg(feature = "file-ingestion")]
#[test]
fn bigram_builder_rollback_same_word_cross_word_and_post_publish() {
    fn postings(index: &BigramIndex) -> (BTreeMap<Gram, Vec<u32>>, BTreeMap<u32, Vec<u32>>) {
        let mut pairs = BTreeMap::new();
        let mut scalars = BTreeMap::new();
        index.visit(|key, column| {
            pairs.insert(key, column.slots().iter().collect());
        });
        index.visit_codepoints(|key, column| {
            scalars.insert(key, column.slots().iter().collect());
        });
        (pairs, scalars)
    }

    for backend in [FtsBackend::Packed, FtsBackend::BTree] {
        for (prefix, discarded, extra, spill) in [
            (10, 15, 5, false),
            (60, 20, 10, false),
            (64, 70, 5, false),
            (60, 132, 10, true),
        ] {
            let mut actual = BigramBuilder::with_backend(backend);
            let mut clean = BigramBuilder::with_backend(backend);
            for builder in [&mut actual, &mut clean] {
                for slot in 0..prefix {
                    builder.add_span(slot, "prefix Σ雪");
                    builder.finish_record(slot);
                }
            }
            let cp = actual.checkpoint();
            for slot in prefix..prefix + discarded {
                actual.add_span(slot, "rolled back 🦀");
                if spill && slot % 64 == 63 {
                    for key in 0..=u16::MAX {
                        actual.adjacent.add(key, 1 << 63);
                        actual.skip_one.add(key, 1 << 63);
                        actual.codepoints.add_raw(u32::from(key) + 65536, 1 << 63);
                    }
                }
                actual.finish_record(slot);
            }
            if spill {
                assert!(actual.adjacent.staged.postings.is_some());
                assert!(actual.skip_one.staged.postings.is_some());
                assert!(actual.codepoints.staged.postings.is_some());
            }
            actual.rollback(cp);
            for builder in [&mut actual, &mut clean] {
                for slot in prefix..prefix + extra {
                    builder.add_span(slot, "final ß");
                    builder.finish_record(slot);
                }
            }
            let n = prefix + extra;
            assert_eq!(postings(&actual.finish(n)), postings(&clean.finish(n)));
        }
    }
}
