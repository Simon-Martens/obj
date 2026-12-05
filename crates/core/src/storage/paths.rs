use super::relations::RelationTargets;
use crate::{Path, PathStep};

pub(crate) const SEEN_PATHS_MAX: usize = 4096;
const SEEN_CHILDREN_MAX: usize = 128;
const SEEN_RELATIONS_PER_PATH_MAX: usize = 64;
const _: () = assert!(SEEN_CHILDREN_MAX > 0 && SEEN_CHILDREN_MAX <= SEEN_PATHS_MAX);

/// Sorted edges amortize allocation across records with the same schema.
#[derive(Clone, Default)]
struct Node {
    children: Vec<(Box<str>, usize)>,
    // Sorted interned target collection IDs observed at this path, tagged with discovery sequence.
    relations: Vec<(u32, usize)>,
    // Sequence number when this node reached the child cap. Zero means open.
    dynamic: usize,
}

/// Snapshot of trie counters for rolling back paths and relations from a failed file.
#[cfg(feature = "file-ingestion")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SeenCheckpoint {
    nodes: usize,
    dynamic: usize,
    relations: usize,
    targets: usize,
    capped: bool,
}

/// A bounded worker-local trie. Node zero denotes the root.
#[derive(Clone, Default)]
pub(crate) struct SeenPathTrie {
    nodes: Vec<Node>,
    relation_targets: RelationTargets,
    dynamic_count: usize,
    relation_count: usize,
    capped: bool,
}

impl SeenPathTrie {
    /// Only a complete trie proves that an unlisted child name never occurred.
    pub(crate) fn is_complete(&self) -> bool {
        !self.capped && self.dynamic_count == 0
    }

    pub(crate) fn enter(&mut self, parent: usize, key: &str) -> Option<usize> {
        if self.nodes.is_empty() {
            self.nodes.push(Node::default());
        }
        assert!(parent < self.nodes.len());
        let node = &self.nodes[parent];
        if node.dynamic != 0 {
            return None;
        }
        match node
            .children
            .binary_search_by(|(name, _)| name.as_ref().cmp(key))
        {
            Ok(i) => Some(node.children[i].1),
            Err(i) => {
                if node.children.len() == SEEN_CHILDREN_MAX {
                    self.dynamic_count += 1;
                    self.nodes[parent].dynamic = self.dynamic_count;
                    return None;
                }
                if self.nodes.len() > SEEN_PATHS_MAX {
                    self.capped = true;
                    return None;
                }
                let id = self.nodes.len();
                self.nodes[parent].children.insert(i, (key.into(), id));
                self.nodes.push(Node::default());
                assert!(self.nodes.len() <= SEEN_PATHS_MAX + 1);
                Some(id)
            }
        }
    }

    /// Record that a relation targeting `collection` was observed at `node_id`.
    pub(crate) fn note_relation(&mut self, node_id: usize, collection: &str) {
        assert!(!collection.is_empty());
        if node_id == 0 && self.nodes.is_empty() {
            self.nodes.push(Node::default());
        }
        assert!(node_id < self.nodes.len());
        if let Some(target) = self.relation_targets.lookup(collection) {
            self.note_relation_id(node_id, target);
            return;
        }
        if self.nodes[node_id].relations.len() >= SEEN_RELATIONS_PER_PATH_MAX {
            return;
        }
        let target = self
            .relation_targets
            .intern(collection)
            .expect("seen relation target count fits u32");
        self.relation_count += 1;
        let relations = &mut self.nodes[node_id].relations;
        debug_assert!(relations.last().is_none_or(|(last, _)| *last < target));
        relations.push((target, self.relation_count));
    }

    fn note_relation_id(&mut self, node_id: usize, target: u32) {
        if node_id == 0 && self.nodes.is_empty() {
            self.nodes.push(Node::default());
        }
        assert!(node_id < self.nodes.len());
        assert!((target as usize) < self.relation_targets.len());
        let relations = &mut self.nodes[node_id].relations;
        match relations.binary_search_by(|(id, _)| id.cmp(&target)) {
            Ok(_) => {}
            Err(i) => {
                if relations.len() < SEEN_RELATIONS_PER_PATH_MAX {
                    self.relation_count += 1;
                    relations.insert(i, (target, self.relation_count));
                }
            }
        }
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn revision(&self) -> usize {
        self.nodes.len() + self.dynamic_count + self.relation_count + usize::from(self.capped)
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn checkpoint(&self) -> SeenCheckpoint {
        SeenCheckpoint {
            nodes: self.nodes.len(),
            dynamic: self.dynamic_count,
            relations: self.relation_count,
            targets: self.relation_targets.len(),
            capped: self.capped,
        }
    }

    /// Discard just the paths and relations learned from a file whose loader eventually failed.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn rollback(&mut self, checkpoint: SeenCheckpoint) {
        if checkpoint == self.checkpoint() {
            return;
        }
        self.capped = checkpoint.capped;
        let trim_relations = self.relation_count != checkpoint.relations;
        self.nodes.truncate(checkpoint.nodes);
        for node in &mut self.nodes {
            node.children.retain(|(_, child)| *child < checkpoint.nodes);
            if node.dynamic > checkpoint.dynamic {
                node.dynamic = 0;
            }
            if trim_relations {
                node.relations
                    .retain(|(_, seq)| *seq <= checkpoint.relations);
            }
        }
        self.relation_targets.truncate(checkpoint.targets);
        self.dynamic_count = checkpoint.dynamic;
        self.relation_count = checkpoint.relations;
        debug_assert!(self.nodes.iter().all(|n| {
            n.relations
                .iter()
                .all(|(id, _)| (*id as usize) < self.relation_targets.len())
        }));
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        self.capped |= other.capped;
        if !other.nodes.is_empty() {
            let remap: Vec<u32> = other
                .relation_targets
                .names()
                .iter()
                .map(|name| {
                    self.relation_targets
                        .intern(name)
                        .expect("merged seen relation target count fits u32")
                })
                .collect();
            self.merge_node(0, other, 0, &remap);
        }
        assert!(self.nodes.len() <= SEEN_PATHS_MAX + 1);
    }

    fn merge_node(&mut self, parent: usize, other: &Self, i: usize, remap: &[u32]) {
        for &(target, _) in &other.nodes[i].relations {
            self.note_relation_id(parent, remap[target as usize]);
        }
        for (key, next) in &other.nodes[i].children {
            if let Some(id) = self.enter(parent, key) {
                self.merge_node(id, other, *next, remap);
            }
        }
        if other.nodes[i].dynamic != 0 && self.nodes[parent].dynamic == 0 {
            self.dynamic_count += 1;
            self.nodes[parent].dynamic = self.dynamic_count;
        }
    }

    pub(crate) fn to_paths(&self) -> Vec<Path> {
        let count = self.nodes.len().saturating_sub(1);
        let mut out = Vec::with_capacity(count);
        if !self.nodes.is_empty() {
            self.collect(0, &mut Path::default(), &mut out);
        }
        debug_assert_eq!(out.len(), count);
        out
    }

    fn collect(&self, id: usize, path: &mut Path, out: &mut Vec<Path>) {
        for (name, child) in &self.nodes[id].children {
            path.0.push(PathStep::Key(name.to_string()));
            out.push(path.clone());
            self.collect(*child, path, out);
            path.0.pop();
        }
    }

    /// Return sorted `(path, sorted_target_collections)` for every path that observed a relation.
    pub(crate) fn to_relations(&self) -> Vec<(Path, Vec<String>)> {
        let mut out = Vec::new();
        if !self.nodes.is_empty() {
            self.collect_relations(0, &mut Path::default(), &mut out);
        }
        out
    }

    fn collect_relations(&self, id: usize, path: &mut Path, out: &mut Vec<(Path, Vec<String>)>) {
        let node = &self.nodes[id];
        if !node.relations.is_empty() {
            let mut names: Vec<String> = node
                .relations
                .iter()
                .map(|(target, _)| self.relation_targets.name(*target).to_owned())
                .collect();
            names.sort();
            out.push((path.clone(), names));
        }
        for (name, child) in &node.children {
            path.0.push(PathStep::Key(name.to_string()));
            self.collect_relations(*child, path, out);
            path.0.pop();
        }
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn from_paths_and_relations(
        paths: &[Path],
        relations: &[(Path, Vec<String>)],
    ) -> Self {
        let mut trie = Self::default();
        for path in paths {
            let mut id = 0;
            for step in &path.0 {
                let PathStep::Key(name) = step else { break };
                let Some(child) = trie.enter(id, name) else {
                    break;
                };
                id = child;
            }
        }
        for (path, targets) in relations {
            let mut id = 0;
            let mut valid = true;
            for step in &path.0 {
                let PathStep::Key(name) = step else {
                    valid = false;
                    break;
                };
                let Some(child) = trie.enter(id, name) else {
                    valid = false;
                    break;
                };
                id = child;
            }
            if valid {
                for target in targets {
                    if !target.is_empty() {
                        trie.note_relation(id, target);
                    }
                }
            }
        }
        trie
    }
}

#[cfg(test)]
#[path = "paths.test.rs"]
mod tests;
