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
    pub parent: Option<usize>,
    pub extract_steps: Vec<ExtractStep>,
    pub direct: bool,
    pub field: FieldSchema,
    pub children: BTreeMap<String, usize>,
    pub item: Option<usize>,
    pub contains: Option<usize>,
    pub content_schema: Option<usize>,
    pub multiple_of: Option<NumberKey>,
    pub temporal_bounds: Vec<(Bound, TemporalKey)>,
    pub bounds: Vec<(Bound, NumberKey)>,
    pub regex: Option<regex::Regex>,
    pub enumeration: BTreeSet<EnumKey>,
    pub strings: BTreeSet<String>,
}

/// Unlike a diagnostic path, an extraction path also crosses decoded content boundaries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ExtractStep {
    Key(String),
    Each,
    Content {
        encoding: Option<ContentEncoding>,
        media_type: ContentMediaType,
    },
}

impl Node {
    pub(super) fn contains_bounds(&self) -> Option<(u64, Option<u64>)> {
        self.contains?;
        let a = self.field.array.as_ref();
        let min = a.and_then(|a| a.min_contains).unwrap_or(1);
        let max = a.and_then(|a| a.max_contains);
        (min != 0 || max.is_some()).then_some((min, max))
    }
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
    pub(super) fn accepts<T: Ord>(self, actual: &T, bound: &T) -> bool {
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
        compiled.add(&self.root, Path::root(), &mut Vec::new(), false, 0, None)?;
        Ok(compiled)
    }
}

impl CompiledSchema {
    fn add(
        &mut self,
        field: &FieldSchema,
        path: Path,
        steps: &mut Vec<ExtractStep>,
        in_contains: bool,
        content_depth: usize,
        parent: Option<usize>,
    ) -> Result<usize, Error> {
        if steps.len() > SCHEMA_DEPTH_MAX || self.nodes.len() >= SCHEMA_RULES_MAX {
            return Err(invalid("schema exceeds depth or node count limit"));
        }
        check_node(field, in_contains)?;
        check_content(field, content_depth)?;
        let index = self.nodes.len();
        self.nodes
            .push(make_node(field, path.clone(), steps, parent)?);
        for (key, child) in &field.fields {
            steps.push(ExtractStep::Key(key.clone()));
            let path = path.clone().key(key);
            let child = self.add(child, path, steps, in_contains, content_depth, Some(index))?;
            steps.pop();
            self.nodes[index].children.insert(key.clone(), child);
        }
        if let Some(item) = &field.items {
            steps.push(ExtractStep::Each);
            self.nodes[index].item = Some(self.add(
                item,
                path.clone().each(),
                steps,
                in_contains,
                content_depth,
                Some(index),
            )?);
            steps.pop();
        }
        if let Some(child) = &field.contains {
            steps.push(ExtractStep::Each);
            self.nodes[index].contains = Some(self.add(
                child,
                path.clone().each(),
                steps,
                true,
                content_depth,
                Some(index),
            )?);
            steps.pop();
        }
        if let Some(c) = &field.content
            && let Some(child) = &c.schema
        {
            steps.push(ExtractStep::Content {
                encoding: c.encoding,
                media_type: c.media_type.expect("compiled JSON content"),
            });
            self.nodes[index].content_schema = Some(self.add(
                child,
                path,
                steps,
                in_contains,
                content_depth + 1,
                Some(index),
            )?);
            steps.pop();
        }
        debug_assert!(parent.is_none_or(|p| p < index));
        Ok(index)
    }
}

fn make_node(
    field: &FieldSchema,
    path: Path,
    steps: &[ExtractStep],
    parent: Option<usize>,
) -> Result<Node, Error> {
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
    Ok(Node {
        path,
        parent,
        direct: steps.iter().all(|s| matches!(s, ExtractStep::Key(_))),
        extract_steps: steps.to_vec(),
        field: FieldSchema {
            kind: field.kind.clone(),
            required: field.required,
            nullable: field.nullable,
            unique: field.unique,
            content: field.content.as_ref().map(|c| ContentConstraint {
                encoding: c.encoding,
                media_type: c.media_type,
                schema: None,
            }),
            string: field.string.clone(),
            array: field.array.clone(),
            additional_fields: field.additional_fields,
            path_check: field.path_check,
            ..FieldSchema::default()
        },
        temporal_bounds: temporal_bounds(field)?,
        bounds,
        regex,
        enumeration,
        strings,
        children: BTreeMap::new(),
        item: None,
        contains: None,
        content_schema: None,
        multiple_of: divisor(field)?,
    })
}

fn divisor(field: &FieldSchema) -> Result<Option<NumberKey>, Error> {
    let Some(token) = field.number.as_ref().and_then(|n| n.multiple_of.as_deref()) else {
        return Ok(None);
    };
    let key = NumberKey::parse(token).map_err(|e| invalid(&e.to_string()))?;
    if key.parts().0 || key.parts().2.is_empty() {
        return Err(invalid("multiple_of must be positive"));
    }
    Ok(Some(key))
}

fn check_content(field: &FieldSchema, depth: usize) -> Result<(), Error> {
    use SchemaType::*;
    let Some(c) = &field.content else {
        return Ok(());
    };
    let types = match &field.kind {
        OneOf(types) => types.as_slice(),
        ty => std::slice::from_ref(ty),
    };
    if !types
        .iter()
        .any(|t| matches!(t, String | Id | Url | Email | File | Directory | Any))
    {
        return Err(invalid("content constraint requires a string-like type"));
    }
    if c.schema.is_none() && c.encoding.is_none() && c.media_type.is_none() {
        return Err(invalid("empty content constraint"));
    }
    if c.schema.is_some() {
        if c.media_type != Some(ContentMediaType::ApplicationJson) {
            return Err(invalid(
                "content.schema requires media_type application/json",
            ));
        }
        if depth >= SCHEMA_CONTENT_DEPTH_MAX {
            return Err(invalid("content.schema exceeds maximum nesting depth"));
        }
    }
    Ok(())
}

fn check_node(field: &FieldSchema, in_contains: bool) -> Result<(), Error> {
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
    if (field.array.is_some() || field.items.is_some() || field.contains.is_some())
        && kind != &Array
    {
        return Err(invalid("array constraints require an array"));
    }
    if let Some(a) = &field.array {
        if exceeds(a.min_items, a.max_items) {
            return Err(invalid("inverted array length bounds"));
        }
        if exceeds(a.min_contains, a.max_contains) {
            return Err(invalid("inverted contains bounds"));
        }
        if field.contains.is_none() && (a.min_contains.is_some() || a.max_contains.is_some()) {
            return Err(invalid("min_contains and max_contains require contains"));
        }
    }
    if in_contains && field.unique {
        return Err(invalid(
            "unique constraint is not supported inside contains",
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
    consistent_bounds(&bounds, "contradictory number bounds")?;
    Ok(bounds)
}

fn consistent_bounds<T: Ord>(bounds: &[(Bound, T)], message: &str) -> Result<(), Error> {
    for (lower, l) in bounds {
        if !matches!(lower, Bound::Min | Bound::ExclusiveMin) {
            continue;
        }
        for (upper, u) in bounds {
            if matches!(upper, Bound::Max | Bound::ExclusiveMax)
                && (l > u || (l == u && (*lower != Bound::Min || *upper != Bound::Max)))
            {
                return Err(invalid(message));
            }
        }
    }
    Ok(())
}

/// A temporal endpoint in its native comparison domain. Datetimes are UTC instants.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum TemporalKey {
    Date(crate::DateKey),
    Time(crate::TimeKey),
    Datetime(crate::DatetimeKey),
}

impl std::fmt::Display for TemporalKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Date(d) => d.fmt(f),
            Self::Time(t) => t.fmt(f),
            Self::Datetime(dt) => dt.fmt(f),
        }
    }
}

impl TemporalKey {
    pub(super) fn observe(self, event: crate::Event<'_>) -> Option<Self> {
        use crate::Event;
        match (self, event) {
            (Self::Date(_), Event::Date(v)) => Some(Self::Date(v)),
            (Self::Time(_), Event::Time(v)) => Some(Self::Time(v)),
            (Self::Datetime(_), Event::Datetime(v)) => Some(Self::Datetime(v)),
            (Self::Date(_), Event::Text(s)) => crate::DateKey::parse(s).map(Self::Date),
            (Self::Time(_), Event::Text(s)) => crate::TimeKey::parse(s).map(Self::Time),
            (Self::Datetime(_), Event::Text(s)) => crate::DatetimeKey::parse(s).map(Self::Datetime),
            _ => None,
        }
    }
}

fn temporal_bounds(field: &FieldSchema) -> Result<Vec<(Bound, TemporalKey)>, Error> {
    let Some(c) = &field.temporal else {
        return Ok(Vec::new());
    };
    let types = match &field.kind {
        SchemaType::OneOf(types) => types.as_slice(),
        ty => std::slice::from_ref(ty),
    };
    let mut temporal = types.iter().filter(|ty| {
        matches!(
            ty,
            SchemaType::Date | SchemaType::Time | SchemaType::Datetime
        )
    });
    let (Some(ty), None) = (temporal.next(), temporal.next()) else {
        return Err(invalid(
            "temporal constraints require exactly one temporal type (date, time, or datetime)",
        ));
    };
    let mut bounds = Vec::new();
    for (bound, token) in [
        (Bound::Min, &c.min),
        (Bound::Max, &c.max),
        (Bound::ExclusiveMin, &c.exclusive_min),
        (Bound::ExclusiveMax, &c.exclusive_max),
    ] {
        if let Some(s) = token {
            let key = match ty {
                SchemaType::Date => crate::DateKey::parse(s).map(TemporalKey::Date),
                SchemaType::Time => crate::TimeKey::parse(s).map(TemporalKey::Time),
                SchemaType::Datetime => crate::DatetimeKey::parse(s).map(TemporalKey::Datetime),
                _ => unreachable!("filtered temporal kind"),
            }
            .ok_or_else(|| Error::InvalidSchema(format!("invalid temporal bound {s:?}")))?;
            bounds.push((bound, key));
        }
    }
    consistent_bounds(&bounds, "contradictory temporal bounds")?;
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

#[cfg(feature = "file-ingestion")]
impl CompiledSchema {
    pub(super) fn needs_stat(&self, id: usize, options: &SchemaOptions) -> bool {
        let n = &self.nodes[id];
        let types = match &n.field.kind {
            SchemaType::OneOf(t) => t.as_slice(),
            t => std::slice::from_ref(t),
        };
        let exists = n
            .field
            .path_check
            .map_or(options.check_filesystem, |p| p == PathCheck::Exists);
        if exists
            && types
                .iter()
                .any(|t| matches!(t, SchemaType::File | SchemaType::Directory))
        {
            return true;
        }
        n.children
            .values()
            .copied()
            .chain(n.item)
            .chain(n.contains)
            .chain(n.content_schema)
            .any(|child| self.needs_stat(child, options))
    }
}
