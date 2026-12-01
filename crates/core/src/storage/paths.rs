use crate::{Path, PathStep};

pub(crate) const SEEN_PATHS_MAX: usize = 4096;
const SEEN_CHILDREN_MAX: usize = 128;
const _: () = assert!(SEEN_CHILDREN_MAX > 0 && SEEN_CHILDREN_MAX <= SEEN_PATHS_MAX);

/// Sorted edges amortize allocation across records with the same schema.
#[derive(Clone, Default)]
struct Node {
    children: Vec<(Box<str>, usize)>,
    dynamic: bool,
}

/// A bounded worker-local trie. Node zero denotes the root.
#[derive(Clone, Default)]
pub(crate) struct SeenPathTrie {
    nodes: Vec<Node>,
    dynamic_count: usize,
}

impl SeenPathTrie {
    pub(crate) fn enter(&mut self, parent: usize, key: &str) -> Option<usize> {
        if self.nodes.is_empty() {
            self.nodes.push(Node::default());
        }
        assert!(parent < self.nodes.len());
        let node = &self.nodes[parent];
        if node.dynamic {
            return None;
        }
        match node
            .children
            .binary_search_by(|(name, _)| name.as_ref().cmp(key))
        {
            Ok(i) => Some(node.children[i].1),
            Err(i) => {
                if node.children.len() == SEEN_CHILDREN_MAX {
                    self.nodes[parent].dynamic = true;
                    self.dynamic_count += 1;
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

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn revision(&self) -> usize {
        self.nodes.len() + self.dynamic_count
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        if !other.nodes.is_empty() {
            self.merge_node(0, other, 0);
        }
        assert!(self.nodes.len() <= SEEN_PATHS_MAX + 1);
    }

    fn merge_node(&mut self, parent: usize, other: &Self, i: usize) {
        for (key, next) in &other.nodes[i].children {
            if let Some(id) = self.enter(parent, key) {
                self.merge_node(id, other, *next);
            }
        }
        if other.nodes[i].dynamic && !self.nodes[parent].dynamic {
            self.nodes[parent].dynamic = true;
            self.dynamic_count += 1;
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

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn from_paths(paths: &[Path]) -> Self {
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
        trie
    }
}

#[cfg(test)]
#[path = "paths.test.rs"]
mod tests;
