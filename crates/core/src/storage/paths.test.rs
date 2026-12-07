use super::*;
#[test]
fn caps_survive_merging_workers() {
    let mut trie = SeenPathTrie::default();
    let map = trie.enter(0, "map").unwrap();
    for i in 0..500 {
        trie.enter(map, &i.to_string());
    }
    assert!(trie.enter(map, "0").is_none());
    assert_eq!(trie.to_paths().len(), 1 + SEEN_CHILDREN_MAX);
    let mut other = SeenPathTrie::default();
    other.merge(&trie);
    assert_eq!(other.to_paths(), trie.to_paths());
    for i in 0..100 {
        let mut worker = SeenPathTrie::default();
        let parent = worker.enter(0, &i.to_string()).unwrap();
        for j in 0..100 {
            worker.enter(parent, &j.to_string());
        }
        other.merge(&worker);
    }
    assert_eq!(other.to_paths().len(), SEEN_PATHS_MAX);
}

#[test]
fn relations_merge_deduplicate_and_rollback_cleanly() {
    let mut trie = SeenPathTrie::default();
    let entry = trie.enter(0, "entry").unwrap();
    trie.note_relation(entry, "entries");
    trie.note_relation(entry, "entries");
    assert_eq!(
        trie.to_relations(),
        vec![("entry".parse().unwrap(), vec!["entries".into()])]
    );

    #[cfg(feature = "file-ingestion")]
    {
        let cp = trie.checkpoint();
        trie.note_relation(entry, "ghost");
        let extra = trie.enter(0, "extra").unwrap();
        trie.note_relation(extra, "places");
        assert_eq!(trie.to_relations().len(), 2);
        trie.rollback(cp);
        assert_eq!(
            trie.to_relations(),
            vec![("entry".parse().unwrap(), vec!["entries".into()])]
        );
        assert_eq!(trie.to_paths(), vec!["entry".parse().unwrap()]);
    }

    let mut worker = SeenPathTrie::default();
    let w_entry = worker.enter(0, "entry").unwrap();
    worker.note_relation(w_entry, "agents");
    worker.note_relation(0, "roots");
    trie.merge(&worker);
    assert_eq!(
        trie.to_relations(),
        vec![
            (Path::default(), vec!["roots".into()]),
            (
                "entry".parse().unwrap(),
                vec!["agents".into(), "entries".into()]
            ),
        ]
    );
}

#[test]
fn completeness_survives_node_cap_and_merge() {
    let mut trie = SeenPathTrie::default();
    for i in 0..32 {
        let parent = trie.enter(0, &i.to_string()).unwrap();
        for j in 0..127 {
            trie.enter(parent, &j.to_string()).unwrap();
        }
    }
    assert!(trie.is_complete());
    #[cfg(feature = "file-ingestion")]
    let checkpoint = trie.checkpoint();
    assert!(trie.enter(0, "overflow").is_none());
    assert!(!trie.is_complete());
    let mut merged = SeenPathTrie::default();
    merged.merge(&trie);
    assert!(!merged.is_complete());
    #[cfg(feature = "file-ingestion")]
    {
        trie.rollback(checkpoint);
        assert!(trie.is_complete());
    }
}

/// Verify ObservedTypes bitmask tracking, failed-file rollback, worker merge, and bit validation.
#[test]
fn observed_types_record_rollback_and_merge_cleanly() {
    assert!(ObservedTypes::from_bits(ObservedTypes::ALL_KNOWN_BITS).is_some());
    assert!(ObservedTypes::from_bits(1 << 16).is_none());

    let mut trie = SeenPathTrie::default();
    let title = trie.enter(0, "title").unwrap();
    trie.note_type(title, ObservedTypes::STRING);
    trie.note_type(title, ObservedTypes::STRING);

    #[cfg(feature = "file-ingestion")]
    {
        let cp = trie.checkpoint();
        trie.note_type(title, ObservedTypes::NUMBER);
        let temp = trie.enter(0, "temp").unwrap();
        trie.note_type(temp, ObservedTypes::BOOL);
        trie.rollback(cp);
        let (paths, types) = trie.to_paths_and_types();
        assert_eq!(paths, vec!["title".parse().unwrap()]);
        assert_eq!(types, vec![ObservedTypes::STRING]);
    }

    let mut worker = SeenPathTrie::default();
    let w_title = worker.enter(0, "title").unwrap();
    worker.note_type(w_title, ObservedTypes::NULL);
    let w_tags = worker.enter(0, "tags").unwrap();
    worker.note_type(w_tags, ObservedTypes::ARRAY.union(ObservedTypes::STRING));
    trie.merge(&worker);

    let (paths, types) = trie.to_paths_and_types();
    assert_eq!(
        paths,
        vec!["tags".parse().unwrap(), "title".parse().unwrap()]
    );
    assert_eq!(types[0], ObservedTypes::ARRAY.union(ObservedTypes::STRING));
    assert_eq!(types[1], ObservedTypes::STRING.union(ObservedTypes::NULL));
}
