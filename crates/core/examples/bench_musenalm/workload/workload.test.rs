use std::collections::HashSet;

use super::{cases, quick_cases};

#[test]
fn quick_has_one_hundred_unique_cases_and_retains_the_full_workload() {
    let quick = quick_cases();
    let full = cases();
    assert_eq!(quick.len(), 100);
    assert_eq!(full.len(), 16);
    assert_eq!(
        quick
            .iter()
            .map(|case| case.name)
            .collect::<HashSet<_>>()
            .len(),
        100
    );
    for (quick, full) in quick.iter().zip(&full) {
        assert_eq!(quick.name, full.name);
        assert_eq!(quick.collection, full.collection);
        assert_eq!(quick.query, full.query);
    }
}
