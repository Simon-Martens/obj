use super::RelationTargets;

#[test]
fn interned_targets_are_dense_and_stable() {
    let mut targets = RelationTargets::default();
    assert!(targets.is_empty());
    assert_eq!(targets.lookup("places"), None);
    assert_eq!(targets.intern("places").unwrap(), 0);
    assert_eq!(targets.intern("agents").unwrap(), 1);
    assert_eq!(targets.intern("places").unwrap(), 0);
    assert_eq!(targets.name(1), "agents");
    assert_eq!(targets.lookup("places"), Some(0));
    assert_eq!(targets.len(), 2);
}
