use super::*;

#[test]
fn partial_reclamation_leaves_every_prior_candidate_intact() {
    const KIB: usize = 1024;
    let capacity = RetainBudget {
        bytes: 256 * KIB,
        maps: 0,
    };
    let mut retainer = Retainer::new(RetainStrategy::InputOrder { top_k: 10 }, capacity);
    let offer = |retainer: &mut Retainer, ordinal, size_kib| {
        let bytes = size_kib * KIB;
        retainer.retain_ranked(
            ordinal,
            10,
            RetainRank::InputOrder { logical: ordinal },
            RetainBudget { bytes, maps: 0 },
            || {
                assert_ne!(ordinal, 4, "an unaffordable candidate must never be copied");
                RetainedEntry::Owned(vec![0; bytes].into_boxed_slice())
            },
        );
    };
    for ordinal in [1, 2, 5] {
        offer(&mut retainer, ordinal, 80);
    }
    offer(&mut retainer, 4, 150);
    assert_eq!(retainer.free.bytes, 16 * KIB);
    assert_eq!(retainer.heap.len(), 3);
    assert_eq!(retainer.retained.len(), 3);
    assert!(retainer.retained.get(4).is_none());
    assert!(retainer.retained.get(5).is_some());
    assert!(retainer.heap.iter().any(|entry| entry.physical == 5));

    offer(&mut retainer, 0, 150);
    assert_eq!(retainer.free.bytes, 26 * KIB);
    assert_eq!(retainer.heap.len(), 2);
    assert_eq!(retainer.retained.len(), 2);
    assert!(retainer.retained.get(0).is_some());
    assert!(retainer.retained.get(1).is_some());
    assert!(retainer.retained.get(2).is_none());
    assert!(retainer.retained.get(5).is_none());
}
