use super::{plan::Node, *};
use crate::{Error, IndexTarget, Path, PathStep, index::Index, storage::field::FieldIndex};

/// Operation attached to a deterministic schema node and its coverage proof.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Check {
    Required,
    Value,
    Keys,
    Array,
    Items,
    Contains,
    Unique,
}

/// Field and parent references always cover every segment of the collection.
pub(super) struct Rule<'a> {
    pub node: usize,
    pub check: Check,
    pub route: ValidationRoute,
    pub field: Option<&'a FieldIndex>,
    pub content_host_len: Option<usize>,
    pub parent: Option<&'a FieldIndex>,
}

/// Collection-specific inputs used to prove an index route.
pub(crate) struct Coverage<'a> {
    pub indexes: &'a [Index],
    pub segments: usize,
    pub complete_paths: Option<&'a [Path]>,
    pub relations: bool,
}

impl<'a> Coverage<'a> {
    fn field(&self, path: &[PathStep]) -> Option<&'a FieldIndex> {
        self.indexes
            .iter()
            .find(|idx| {
                idx.info.covered_segments as usize == self.segments
                    && matches!(&idx.info.target,IndexTarget::Field(p) if p.0 == path)
            })
            .and_then(Index::field_index)
            .filter(|f| !f.has_repeated_targets())
    }

    pub(super) fn plan(
        &self,
        schema: &CompiledSchema,
        options: &SchemaOptions,
    ) -> Result<Vec<Rule<'a>>, Error> {
        let mut rules = Vec::new();
        for (id, node) in schema.nodes.iter().enumerate() {
            if node.direct {
                self.plan_node(id, node, options, &mut rules);
            } else if options.check_values && node.field.unique {
                rules.push(self.nested_unique(id, node));
            }
        }
        if !options.allow_scan {
            Self::require_coverage(schema, &rules)?;
        }
        Ok(rules)
    }

    fn nested_unique(&self, id: usize, n: &Node) -> Rule<'a> {
        use plan::ExtractStep;
        let prefix = n
            .extract_steps
            .iter()
            .take_while(|s| matches!(s, ExtractStep::Key(_)))
            .count();
        let host = matches!(
            n.extract_steps.get(prefix),
            Some(ExtractStep::Content { .. })
        )
        .then(|| self.field(&n.path.0[..prefix]))
        .flatten()
        .filter(|f| !f.has_terminal_array);
        Rule {
            node: id,
            check: Check::Unique,
            route: route(host.is_some(), ValidationRoute::IndexUniqueness),
            field: host,
            parent: None,
            content_host_len: host.map(|_| prefix),
        }
    }

    fn plan_node(
        &self,
        id: usize,
        node: &Node,
        options: &SchemaOptions,
        rules: &mut Vec<Rule<'a>>,
    ) {
        let path = &node.path.0;
        let field = self.field(path);
        let parent = path
            .split_last()
            .filter(|(_, p)| !p.is_empty())
            .and_then(|(_, p)| self.field(p))
            .filter(|f| !f.has_terminal_array);
        let mut add = |check, route| {
            rules.push(Rule {
                node: id,
                check,
                route,
                field,
                parent,
                content_host_len: None,
            })
        };
        if node.field.required && !path.is_empty() {
            let covered = field.is_some() && (path.len() == 1 || parent.is_some());
            add(
                Check::Required,
                route(covered, ValidationRoute::IndexBitmap),
            );
        }
        if !(path.is_empty() && node.field.kind == SchemaType::Object) {
            add(Check::Value, self.value_route(node, field, options));
        }
        if !node.field.additional_fields {
            let proven = self.seen_paths_allow_only(path, node);
            add(Check::Keys, route(proven, ValidationRoute::SeenPaths));
        }
        if let Some(array) = &node.field.array
            && options.check_values
        {
            let simple = array.min_items.unwrap_or(0) <= 1
                && array.max_items.is_none()
                && !array.unique_items;
            add(
                Check::Array,
                route(field.is_some() && simple, ValidationRoute::IndexBitmap),
            );
        }
        if options.check_values && node.contains_bounds().is_some() {
            add(Check::Contains, ValidationRoute::RecordScan);
        }
        if node.item.is_some() {
            add(Check::Items, ValidationRoute::RecordScan);
        }
        if node.field.unique && options.check_values {
            add(
                Check::Unique,
                route(
                    field.is_some_and(|f| !f.has_terminal_array),
                    ValidationRoute::IndexUniqueness,
                ),
            );
        }
    }

    fn seen_paths_allow_only(&self, path: &[PathStep], node: &Node) -> bool {
        self.complete_paths.is_some_and(|paths| {
            paths.iter().all(|p| {
                !p.0.starts_with(path)
                    || p.0.get(path.len()).is_none_or(|step| {
                        matches!(step, PathStep::Key(name) if node.children.contains_key(name))
                    })
            })
        })
    }

    fn require_coverage(schema: &CompiledSchema, rules: &[Rule<'_>]) -> Result<(), Error> {
        let scans = || {
            rules
                .iter()
                .filter(|r| r.route == ValidationRoute::RecordScan)
        };
        if let Some(r) = scans()
            .find(|r| r.check == Check::Required)
            .or_else(|| scans().next())
        {
            return Err(Error::SchemaRequiresScan {
                path: schema.nodes[r.node].path.clone(),
                reason: if r.check == Check::Required
                    && schema.nodes[r.node].path.0.len() >= 2
                    && r.parent.is_none()
                {
                    "nested required field needs a covering parent object-shape index"
                } else {
                    "schema rule requires record access"
                },
            });
        }
        Ok(())
    }
    fn value_route(&self, n: &Node, f: Option<&FieldIndex>, o: &SchemaOptions) -> ValidationRoute {
        use SchemaType::*;
        use ValidationRoute::*;
        if f.is_none() || n.field.kind == Object && f.is_some_and(|f| f.has_terminal_array) {
            return RecordScan;
        }
        let types = match &n.field.kind {
            OneOf(types) => types.as_slice(),
            ty => std::slice::from_ref(ty),
        };
        if self.relations
            && o.check_values
            && o.check_relations
            && types.iter().any(|ty| matches!(ty, Relation { .. }))
        {
            return IndexRelation;
        }
        if matches!(n.field.kind, Integer | OneOf(_))
            || o.check_values
                && (!n.enumeration.is_empty()
                    || !n.bounds.is_empty()
                    || !n.temporal_bounds.is_empty()
                    || n.multiple_of.is_some()
                    || n.field.content.is_some()
                    || n.field.string.is_some()
                    || matches!(
                        n.field.kind,
                        Url | Email | File | Directory | Relation { .. }
                    )
                    || !o.strict_scalar_tags && matches!(n.field.kind, Date | Time | Datetime | Ip))
        {
            IndexDictionary
        } else {
            IndexBitmap
        }
    }
}
fn route(proven: bool, index: ValidationRoute) -> ValidationRoute {
    if proven {
        index
    } else {
        ValidationRoute::RecordScan
    }
}
