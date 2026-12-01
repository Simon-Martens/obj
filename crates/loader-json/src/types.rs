//! Compile field declarations into shared trie nodes before reading any JSON.
use obj_core::{FieldType, Path, PathStep};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

/// All transitions are owned by the schema, including the resolved wildcard/fixed-index overlaps.
#[derive(Default)]
pub(super) struct TypeTrie {
    nodes: Vec<Node>,
    keys: Vec<(Box<str>, usize)>,
    indices: Vec<(u32, usize)>,
}

/// One prefix references sorted edge slices in the two shared arenas.
struct Node {
    leaf: Option<FieldType>,
    each: Option<usize>,
    keys: Range<usize>,
    indices: Range<usize>,
}

/// Borrowed schema and node ID. A missing child drops the cursor for that entire JSON subtree.
#[derive(Clone, Copy)]
pub(super) struct Cursor<'a>(&'a TypeTrie, usize);

impl TypeTrie {
    pub fn compile(types: &BTreeMap<Path, FieldType>) -> Option<Self> {
        if types.values().all(|ty| *ty == FieldType::Auto) {
            return None;
        }
        let mut trie = Self::default();
        let paths = types
            .iter()
            .filter(|(p, _)| p.0.len() <= crate::record::DEPTH_MAX)
            .map(|(p, ty)| (p.0.as_slice(), *ty))
            .collect::<Vec<_>>();
        let root = trie.compile_node(&paths, &mut BTreeMap::new());
        assert_eq!(root + 1, trie.nodes.len());
        Some(trie)
    }

    pub fn root(&self) -> Cursor<'_> {
        Cursor(self, self.nodes.len() - 1)
    }

    fn compile_node<'a>(&mut self, paths: &[Rule<'a>], memo: &mut NodeCache<'a>) -> usize {
        let signature = paths
            .iter()
            .map(|(p, t)| (*p, *t as u8))
            .collect::<Vec<_>>();
        if let Some(&known) = memo.get(&signature) {
            return known;
        }
        let mut keys = BTreeMap::<&str, Vec<Rule>>::new();
        let mut indices = BTreeSet::new();
        let mut each = Vec::new();
        let mut leaf = None;
        for &(path, ty) in paths {
            match path.split_first() {
                None => leaf = Some(ty),
                Some((PathStep::Key(name), tail)) => keys.entry(name).or_default().push((tail, ty)),
                Some((PathStep::Index(i), _)) => {
                    indices.insert(*i);
                }
                Some((PathStep::Each, tail)) => each.push((tail, ty)),
            }
        }
        let each = (!each.is_empty()).then(|| self.compile_node(&each, memo));
        let keys: Vec<_> = keys
            .into_iter()
            .map(|(k, rules)| (k.into(), self.compile_node(&rules, memo)))
            .collect();
        let indices: Vec<_> = indices
            .into_iter()
            .map(|i| {
                // Path order puts wildcard declarations first. At equal concrete paths the more
                // specific declaration (including Auto) wins, and other descendants are inherited.
                let rules = paths
                    .iter()
                    .filter_map(|(path, ty)| match path.split_first()? {
                        (PathStep::Index(n), tail) if *n == i => Some((tail, *ty)),
                        (PathStep::Each, tail) => Some((tail, *ty)),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                (i, self.compile_node(&rules, memo))
            })
            .collect();
        let node = self.nodes.len();
        self.nodes.push(Node {
            leaf,
            each,
            keys: self.keys.len()..self.keys.len() + keys.len(),
            indices: self.indices.len()..self.indices.len() + indices.len(),
        });
        self.keys.extend(keys);
        self.indices.extend(indices);
        memo.insert(signature, node);
        node
    }
}

type Rule<'a> = (&'a [PathStep], FieldType);
type NodeCache<'a> = BTreeMap<Vec<(&'a [PathStep], u8)>, usize>;

impl<'a> Cursor<'a> {
    pub fn leaf(self) -> Option<FieldType> {
        self.0.nodes[self.1].leaf
    }

    pub fn key(self, key: &str) -> Option<Self> {
        let edges = &self.0.keys[self.0.nodes[self.1].keys.clone()];
        let i = edges
            .binary_search_by(|(name, _)| name.as_ref().cmp(key))
            .ok()?;
        Some(Self(self.0, edges[i].1))
    }

    pub fn index(self, index: usize) -> Option<Self> {
        let node = &self.0.nodes[self.1];
        let edges = &self.0.indices[node.indices.clone()];
        let exact = u32::try_from(index)
            .ok()
            .and_then(|i| edges.binary_search_by_key(&i, |&(n, _)| n).ok())
            .map(|i| edges[i].1);
        exact.or(node.each).map(|child| Self(self.0, child))
    }
}
