use super::*;

#[test]
fn occurrences_merge_counts_and_intersect_record_locations() {
    let key = EnumKey::Scalar(ScalarKey::Bool(true));
    for left in 1..=2 {
        for right in 1..=2 {
            let mut first = UniqueAccumulator::default();
            let mut second = UniqueAccumulator::default();
            for _ in 0..left {
                first.record(key.clone(), 0, 0);
            }
            for _ in 0..right {
                second.record(key.clone(), 1, 0);
            }
            first.merge(second);
            let (counts, failed) = first.finalize(&[Slots::all(1), Slots::default()]);
            assert_eq!(counts.0[&key], left + right);
            assert!(failed[0].contains(0) && failed[1].is_empty());
        }
    }
    let mut same = UniqueAccumulator::default();
    same.record(key.clone(), 0, 1);
    assert!(matches!(same.0[&key], KeyOccurrences::Once(0, 1)));
    same.record(key.clone(), 0, 1);
    assert!(
        matches!(&same.0[&key], KeyOccurrences::Duplicate { count: 2, slots }
        if slots == &[(0, 1)])
    );
}
