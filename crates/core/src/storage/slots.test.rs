use super::Slots;
use std::collections::BTreeSet;

fn set(ids: &BTreeSet<u32>) -> Slots {
    let mut set = Slots::default();
    for &id in ids.iter().rev() {
        set.insert(id);
        set.insert(id);
    }
    set
}

#[test]
fn set_operations_preserve_membership_across_representations() {
    let mut samples = vec![
        BTreeSet::new(),
        BTreeSet::from([0]),
        BTreeSet::from([7, 903]),
        BTreeSet::from([63, 64, 65, 127, 128, 4095, u32::MAX]),
        (0..4096).collect(),
        (0..4011).step_by(2).collect(),
    ];
    for step in [3, 5, 17, 32, 127, 255] {
        samples.push((3..4095).step_by(step).collect());
    }
    for a in &samples {
        let left = set(a);
        assert!(left.iter().eq(a.iter().copied()));
        assert_eq!(left.len(), a.len() as u64);
        for b in &samples {
            let right = set(b);
            let mut result = left.clone();
            let intersection = left.intersected_with(&right);
            assert_eq!(left.intersect_len(&right), intersection.len());
            assert!(intersection.iter().eq(a.intersection(b).copied()));
            assert_eq!(intersection.len(), a.intersection(b).count() as u64);
            result.intersect(&right);
            assert_eq!(result.len(), a.intersection(b).count() as u64);
            assert!(result.into_iter().eq(a.intersection(b).copied()));
            let mut result = left.clone();
            result.union(&right);
            assert_eq!(result.len(), a.union(b).count() as u64);
            assert!(result.into_iter().eq(a.union(b).copied()));
            let mut result = left.clone();
            result.subtract(&right);
            assert_eq!(result.len(), a.difference(b).count() as u64);
            assert!(result.into_iter().eq(a.difference(b).copied()));
        }
    }
    let mut dense = Slots::all(4096);
    dense.intersect(&set(&BTreeSet::from([7, 903])));
    assert!(matches!(dense, Slots::Sparse(_)));
    dense.subtract(&Slots::One(7));
    assert!(matches!(dense, Slots::One(903)));
    let mut partial = Slots::all(65);
    partial.insert(u32::MAX);
    assert!(matches!(partial, Slots::Sparse(_)));
    assert!(partial.iter().eq((0..65).chain([u32::MAX])));
}

#[test]
fn appending_at_the_density_boundary_does_not_repack_each_word() {
    let mut posting = Slots::default();
    for slot in (31..4096).step_by(32) {
        posting.insert(slot);
        if slot >= 63 {
            assert!(matches!(posting, Slots::Dense { .. }));
        }
    }
    posting.insert(u32::MAX);
    assert!(matches!(posting, Slots::Sparse(_)));
    assert!(posting.iter().eq((31..4096).step_by(32).chain([u32::MAX])));
}

#[cfg(feature = "file-ingestion")]
#[test]
fn dense_window_matches_naive_rebasing_including_empty_intersections() {
    let source = Slots::from_sorted((0..400).filter(|s| !(90..250).contains(s) && s % 3 != 0));
    assert!(matches!(source, Slots::Dense { .. }));
    let empty = source.window(98..230, 177);
    assert!(empty.is_empty());
    assert!(matches!(empty, Slots::Sparse(ref v) if v.is_empty()));
    for start in [0, 1, 13, 63, 64, 127, 253] {
        for base in [0, 1, 13, 63, 64, 127, 250] {
            let range = start..start + 130;
            let actual = source.window(range.clone(), base);
            assert!(
                actual.iter().eq(source
                    .iter()
                    .filter(|s| range.contains(s))
                    .map(|s| s - start + base))
            );
        }
    }
}
