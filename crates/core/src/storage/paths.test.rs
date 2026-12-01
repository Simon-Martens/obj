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
