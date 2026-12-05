use super::*;
use crate::{
    Error, Path, Value,
    model::{NumberKey, ScalarKey},
};
use std::collections::{BTreeMap, BTreeSet};

/// A validated schema with nodes in deterministic preorder. Children refer to node IDs.
#[derive(Clone, Debug)]
pub struct CompiledSchema {
    pub(super) nodes: Vec<Node>,
}

/// A node carries its local constraints only. Descendants are stored once in the node table.
#[derive(Clone, Debug)]
pub(super) struct Node {
    pub path: Path,
    pub field: FieldSchema,
    pub children: BTreeMap<String, usize>,
    pub item: Option<usize>,
    pub bounds: Vec<(Bound, NumberKey)>,
    pub regex: Option<regex::Regex>,
    pub enumeration: BTreeSet<EnumKey>,
    pub strings: BTreeSet<String>,
}

/// Relation dictionary IDs are segment-local, so schema keys use the target name.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum EnumKey {
    Scalar(ScalarKey),
    Relation(String, String),
}

/// Exact decimal comparisons retain open and closed endpoints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Bound {
    Min,
    Max,
    ExclusiveMin,
    ExclusiveMax,
}

impl Bound {
    pub(super) fn accepts(self, actual: &NumberKey, bound: &NumberKey) -> bool {
        match self {
            Self::Min => actual >= bound,
            Self::ExclusiveMin => actual > bound,
            Self::Max => actual <= bound,
            Self::ExclusiveMax => actual < bound,
        }
    }
}

fn invalid(message: &str) -> Error {
    Error::InvalidSchema(message.into())
}

impl Schema {
    /// Check all constraints and precompile numeric bounds, enumerations and regular expressions.
    pub fn compile(&self) -> Result<CompiledSchema, Error> {
        let mut compiled = CompiledSchema { nodes: Vec::new() };
        compiled.add(&self.root, Path::root(), false)?;
        Ok(compiled)
    }
}

impl CompiledSchema {
    fn add(&mut self, field: &FieldSchema, path: Path, inside_items: bool) -> Result<usize, Error> {
        if path.0.len() > SCHEMA_DEPTH_MAX || self.nodes.len() >= SCHEMA_RULES_MAX {
            return Err(invalid("schema exceeds depth or node count limit"));
        }
        check_node(field, inside_items)?;
        let index = self.nodes.len();
        let bounds = number_bounds(field.number.as_ref())?;
        let regex = field
            .string
            .as_ref()
            .and_then(|s| s.pattern.as_deref())
            .map(|pattern| {
                regex::RegexBuilder::new(pattern)
                    .size_limit(1 << 20)
                    .build()
            })
            .transpose()
            .map_err(|error| Error::InvalidSchema(error.to_string()))?;
        let (enumeration, strings) = enum_keys(field.enum_values.as_deref())?;
        self.nodes.push(Node {
            path: path.clone(),
            field: FieldSchema {
                kind: field.kind.clone(),
                required: field.required,
                nullable: field.nullable,
                unique: field.unique,
                string: field.string.clone(),
                array: field.array.clone(),
                additional_fields: field.additional_fields,
                path_check: field.path_check,
                ..FieldSchema::default()
            },
            bounds,
            regex,
            enumeration,
            strings,
            children: BTreeMap::new(),
            item: None,
        });
        for (key, child) in &field.fields {
            let child = self.add(child, path.clone().key(key), inside_items)?;
            self.nodes[index].children.insert(key.clone(), child);
        }
        if let Some(item) = &field.items {
            let child = self.add(item, path.each(), true)?;
            self.nodes[index].item = Some(child);
        }
        Ok(index)
    }
}

fn check_node(field: &FieldSchema, inside_items: bool) -> Result<(), Error> {
    use SchemaType::*;
    let kind = &field.kind;
    let types = match kind {
        OneOf(types) => {
            if types.len() < 2 || types.len() > SCHEMA_RULES_MAX {
                return Err(invalid("invalid number of one_of alternatives"));
            }
            for (i, ty) in types.iter().enumerate() {
                if matches!(ty, Any | OneOf(_)) || types[..i].contains(ty) {
                    return Err(invalid("invalid or duplicate one_of alternative"));
                }
            }
            types.as_slice()
        }
        single => std::slice::from_ref(single),
    };
    if types
        .iter()
        .any(|ty| matches!(ty, Relation { target: Some(s) } if s.is_empty()))
    {
        return Err(invalid("empty relation target"));
    }
    if field.number.is_some() && !types.iter().any(|t| matches!(t, Number | Integer | Any)) {
        return Err(invalid("number constraints require a numeric type"));
    }
    if let Some(s) = &field.string
        && (!types
            .iter()
            .any(|t| matches!(t, String | Id | Url | Email | File | Directory | Any))
            || exceeds(s.min_chars, s.max_chars))
    {
        return Err(invalid(
            "incompatible string constraint or inverted character bounds",
        ));
    }
    if field.path_check.is_some() && !types.iter().any(|t| matches!(t, File | Directory)) {
        return Err(invalid("path_check requires a file or directory"));
    }
    if (!field.fields.is_empty() || !field.additional_fields) && kind != &Object {
        return Err(invalid("object constraints require an object"));
    }
    if (field.array.is_some() || field.items.is_some()) && kind != &Array {
        return Err(invalid("array constraints require an array"));
    }
    if field
        .array
        .as_ref()
        .is_some_and(|a| exceeds(a.min_items, a.max_items))
    {
        return Err(invalid("inverted array length bounds"));
    }
    if inside_items && field.unique {
        return Err(invalid(
            "unique constraint is not supported inside array items; use array.unique_items instead",
        ));
    }
    Ok(())
}

fn exceeds(min: Option<u64>, max: Option<u64>) -> bool {
    min.zip(max).is_some_and(|(lo, hi)| lo > hi)
}

fn number_bounds(number: Option<&NumberConstraint>) -> Result<Vec<(Bound, NumberKey)>, Error> {
    let Some(n) = number else {
        return Ok(Vec::new());
    };
    let mut bounds = Vec::new();
    for (kind, token) in [
        (Bound::Min, &n.min),
        (Bound::Max, &n.max),
        (Bound::ExclusiveMin, &n.exclusive_min),
        (Bound::ExclusiveMax, &n.exclusive_max),
    ] {
        if let Some(token) = token {
            let bound = NumberKey::parse(token).map_err(|e| Error::InvalidSchema(e.to_string()))?;
            bounds.push((kind, bound));
        }
    }
    for (lower, l) in &bounds {
        if !matches!(lower, Bound::Min | Bound::ExclusiveMin) {
            continue;
        }
        for (upper, u) in &bounds {
            if matches!(upper, Bound::Max | Bound::ExclusiveMax)
                && (l > u || (l == u && (*lower != Bound::Min || *upper != Bound::Max)))
            {
                return Err(invalid("contradictory number bounds"));
            }
        }
    }
    Ok(bounds)
}

fn enum_keys(values: Option<&[Value]>) -> Result<(BTreeSet<EnumKey>, BTreeSet<String>), Error> {
    let mut keys = BTreeSet::new();
    let mut strings = BTreeSet::new();
    if let Some(values) = values {
        if values.is_empty() || values.len() > SCHEMA_ENUM_VALUES_MAX {
            return Err(invalid("invalid enumeration size"));
        }
        for v in values {
            match v {
                Value::Array(_) | Value::Object(_) => return Err(invalid("enum requires scalars")),
                Value::Relation { collection, id } => {
                    keys.insert(EnumKey::Relation(collection.to_string(), id.to_string()));
                }
                v => {
                    let k = ScalarKey::from_value(v)
                        .map_err(|e| Error::InvalidSchema(e.to_string()))?;
                    if let ScalarKey::String(s) = k.clone().into_sort_key() {
                        strings.insert(s);
                    }
                    keys.insert(EnumKey::Scalar(k));
                }
            }
        }
    }
    Ok((keys, strings))
}
