//! Compile field declarations into shared trie nodes before reading any JSON.
use obj_core::{FieldType, Path, PathStep};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

/// All transitions are owned by the schema, including the resolved wildcard/fixed-index overlaps.
#[derive(Default)]
pub(super) struct TypeTrie {
    pub(super) has_reformatted: bool,
    collections: Vec<Box<str>>,
    nodes: Vec<Node>,
    keys: Vec<(Box<str>, usize)>,
    indices: Vec<(u32, usize)>,
}

/// Resolved scalar rule. Relation indices refer to the owning schema.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum LeafType {
    Field(FieldType),
    Relation(u32),
}

/// One prefix references sorted edge slices in the two shared arenas.
struct Node {
    leaf: Option<LeafType>,
    each: Option<usize>,
    keys: Range<usize>,
    indices: Range<usize>,
}

/// Borrowed schema and node ID. A missing child drops the cursor for that entire JSON subtree.
#[derive(Clone, Copy)]
pub(super) struct Cursor<'a>(&'a TypeTrie, usize);

impl TypeTrie {
    pub fn compile(
        types: &BTreeMap<Path, FieldType>,
        relations: &BTreeMap<Path, String>,
    ) -> Option<Self> {
        if relations.is_empty() && types.values().all(|ty| *ty == FieldType::Auto) {
            return None;
        }
        let mut trie = Self {
            has_reformatted: types.values().any(|ty| {
                !matches!(
                    ty,
                    FieldType::Auto
                        | FieldType::Id
                        | FieldType::Url
                        | FieldType::Email
                        | FieldType::File
                        | FieldType::Directory
                )
            }),
            ..Default::default()
        };
        let mut rules = types
            .iter()
            .map(|(p, ty)| (p, LeafType::Field(*ty)))
            .collect::<BTreeMap<_, _>>();
        for (path, collection) in relations {
            let index = trie
                .collections
                .iter()
                .position(|name| name.as_ref() == collection)
                .unwrap_or_else(|| {
                    trie.collections.push(collection.as_str().into());
                    trie.collections.len() - 1
                });
            rules.insert(
                path,
                LeafType::Relation(u32::try_from(index).expect("schema target count")),
            );
        }
        let paths = rules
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
        let signature = paths.to_vec();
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

type Rule<'a> = (&'a [PathStep], LeafType);
type NodeCache<'a> = BTreeMap<Vec<Rule<'a>>, usize>;

impl<'a> Cursor<'a> {
    pub(super) fn string_event(self, text: &'a str) -> obj_core::Event<'a> {
        match self.0.nodes[self.1].leaf {
            Some(LeafType::Field(ty)) => {
                ty.parse_event(text).unwrap_or(obj_core::Event::Text(text))
            }
            Some(LeafType::Relation(i)) => obj_core::Event::Relation {
                collection: &self.0.collections[i as usize],
                id: text,
            },
            None => obj_core::Event::Text(text),
        }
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
