//! Borrowed schema cursors over an immutable trie of exact object keys and array selectors.
use obj_core::{FieldType, Path, PathStep};
use std::collections::BTreeMap;

/// One type-schema prefix. Overlapping fixed and wildcard declarations share their stored paths.
#[derive(Default)]
pub(super) struct TypeTrie {
    leaf: Option<FieldType>,
    keys: BTreeMap<String, TypeTrie>,
    indices: BTreeMap<u32, TypeTrie>,
    each: Option<Box<TypeTrie>>,
}

impl TypeTrie {
    pub fn compile(types: &BTreeMap<Path, FieldType>) -> Option<Self> {
        if types.values().all(|ty| *ty == FieldType::Auto) {
            return None;
        }
        let mut root = Self::default();
        for (path, ty) in types {
            let mut node = &mut root;
            for step in &path.0 {
                node = match step {
                    PathStep::Key(name) => node.keys.entry(name.clone()).or_default(),
                    PathStep::Index(i) => node.indices.entry(*i).or_default(),
                    PathStep::Each => node.each.get_or_insert_with(Default::default),
                };
            }
            node.leaf = Some(*ty);
        }
        Some(root)
    }
}

/// A concrete step in the current record, borrowed only during a shallow visit.
#[derive(Clone, Copy)]
pub(super) enum Step<'a> {
    Key(&'a str),
    Index(usize),
}

impl Step<'_> {
    fn visit(self, node: &TypeTrie, emit: &mut dyn FnMut(&TypeTrie) -> bool) -> bool {
        match self {
            Self::Key(k) => node.keys.get(k).is_some_and(emit),
            Self::Index(i) => {
                let exact = u32::try_from(i).ok().and_then(|i| node.indices.get(&i));
                exact.is_some_and(&mut *emit) || node.each.as_deref().is_some_and(emit)
            }
        }
    }
}

/// Most paths borrow one schema node. Only overlapping selectors need to revisit alternatives.
#[derive(Clone, Copy)]
pub(super) enum Cursor<'a> {
    One(&'a TypeTrie),
    Overlap(&'a Cursor<'a>, Step<'a>),
}

impl<'a> Cursor<'a> {
    pub fn child(&'a self, step: Step<'a>) -> Option<Self> {
        if let Self::One(node) = *self {
            return match step {
                Step::Key(k) => node.keys.get(k).map(Self::One),
                Step::Index(i) => {
                    let exact = u32::try_from(i).ok().and_then(|i| node.indices.get(&i));
                    match (exact, node.each.as_deref()) {
                        (Some(_), Some(_)) => Some(Self::Overlap(self, step)),
                        (a, b) => a.or(b).map(Self::One),
                    }
                }
            };
        }
        let child = Self::Overlap(self, step);
        child.visit(&mut |_| true).then_some(child)
    }

    fn visit(&self, emit: &mut dyn FnMut(&TypeTrie) -> bool) -> bool {
        match *self {
            Self::One(node) => emit(node),
            Self::Overlap(parent, step) => parent.visit(&mut |n| step.visit(n, emit)),
        }
    }

    pub fn leaf(&self) -> Option<FieldType> {
        if let Self::One(node) = self {
            return node.leaf;
        }
        // Visit concrete indices before wildcards. An explicit Auto leaf shadows an inherited type.
        let mut found = None;
        self.visit(&mut |node| {
            found = node.leaf;
            found.is_some()
        });
        found
    }
}
