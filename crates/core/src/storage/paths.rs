use crate::{Path, PathStep};

pub(crate) const SEEN_PATHS_MAX: usize = 4096;
const SEEN_CHILDREN_MAX: usize = 128;
const SEEN_RELATIONS_PER_PATH_MAX: usize = 64;
const _: () = assert!(SEEN_CHILDREN_MAX > 0 && SEEN_CHILDREN_MAX <= SEEN_PATHS_MAX);

/// Sorted edges amortize allocation across records with the same schema.
#[derive(Clone, Default)]
struct Node {
    children: Vec<(Box<str>, usize)>,
    // Sorted target collection names observed at this path, tagged with discovery sequence.
    relations: Vec<(Box<str>, usize)>,
    // Sequence number when this node reached the child cap. Zero means open.
    dynamic: usize,
}

/// A bounded worker-local trie. Node zero denotes the root.
#[derive(Clone, Default)]
pub(crate) struct SeenPathTrie {
    nodes: Vec<Node>,
    dynamic_count: usize,
    relation_count: usize,
}

impl SeenPathTrie {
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
        let relations = &mut self.nodes[node_id].relations;
        match relations.binary_search_by(|(name, _)| name.as_ref().cmp(collection)) {
            Ok(_) => {}
            Err(i) => {
                if relations.len() < SEEN_RELATIONS_PER_PATH_MAX {
                    self.relation_count += 1;
                    relations.insert(i, (collection.into(), self.relation_count));
                }
            }
        }
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn revision(&self) -> usize {
        self.nodes.len() + self.dynamic_count + self.relation_count
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn checkpoint(&self) -> (usize, usize, usize) {
        (self.nodes.len(), self.dynamic_count, self.relation_count)
    }

    /// Discard just the paths and relations learned from a file whose loader eventually failed.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn rollback(&mut self, checkpoint: (usize, usize, usize)) {
        if checkpoint == self.checkpoint() {
            return;
        }
        let (count, dynamic_count, relation_count) = checkpoint;
        let trim_relations = self.relation_count != relation_count;
        self.nodes.truncate(count);
        for node in &mut self.nodes {
            node.children.retain(|(_, child)| *child < count);
            if node.dynamic > dynamic_count {
                node.dynamic = 0;
            }
            if trim_relations {
                node.relations.retain(|(_, seq)| *seq <= relation_count);
            }
        }
        self.dynamic_count = dynamic_count;
        self.relation_count = relation_count;
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        if !other.nodes.is_empty() {
            self.merge_node(0, other, 0);
        }
        assert!(self.nodes.len() <= SEEN_PATHS_MAX + 1);
    }

    fn merge_node(&mut self, parent: usize, other: &Self, i: usize) {
        for (collection, _) in &other.nodes[i].relations {
            self.note_relation(parent, collection);
        }
        for (key, next) in &other.nodes[i].children {
            if let Some(id) = self.enter(parent, key) {
                self.merge_node(id, other, *next);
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
            out.push((
                path.clone(),
                node.relations
                    .iter()
                    .map(|(name, _)| name.to_string())
                    .collect(),
            ));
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
