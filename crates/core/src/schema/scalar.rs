use super::{
    plan::{EnumKey, Node, TemporalKey},
    syntax::*,
    *,
};
use crate::{
    Error, Event,
    model::{NumberKey, ScalarKey},
};

/// Query-time relation resolution uses names because wire target identifiers are segment-local.
pub(crate) trait RelationLookup: Send + Sync {
    #[cfg(feature = "file-ingestion")]
    fn snapshot(&self) -> std::sync::Arc<dyn RelationLookup>;
    fn target_exists(&self, collection: &str, id: &str) -> bool;
}

/// Both record and index adapters send their observed value through the same checks.
fn check_event(
    event: Event<'_>,
    node: &Node,
    temporal: Option<TemporalKey>,
    options: &SchemaOptions,
    fs: &mut FsStatCache,
    relations: Option<&dyn RelationLookup>,
) -> Result<Option<ViolationKind>, Error> {
    if matches!(event, Event::Null) && node.field.nullable {
        return Ok(None);
    }
    let kind = &node.field.kind;
    let types = match kind {
        SchemaType::OneOf(types) => types.as_slice(),
        single => std::slice::from_ref(single),
    };
    let mut failure = None;
    for ty in types {
        if let Some(error) = check_type(
            ty,
            event,
            options,
            fs,
            node.field.path_check,
            relations,
            (!node.temporal_bounds.is_empty()).then_some(temporal.is_some()),
        )? {
            if failure.is_none() || !matches!(error, ViolationKind::WrongType { .. }) {
                failure = Some(error);
            }
        } else {
            return if options.check_values {
                value_constraints(event, node, options, temporal)
            } else {
                Ok(None)
            };
        }
    }
    Ok(failure)
}

impl record_eval::Validator<'_> {
    pub(super) fn check_event_into(
        &mut self,
        e: Event<'_>,
        id: usize,
        path: &crate::Path,
        out: &mut record_eval::Collector,
    ) -> Result<(), Error> {
        let n = &self.schema.nodes[id];
        let temporal = n
            .temporal_bounds
            .first()
            .filter(|_| self.options.check_values)
            .and_then(|(_, key)| key.observe(e));
        if let Some(kind) = check_event(e, n, temporal, self.options, self.fs, self.relations)? {
            // Index keys retain the normalized decimal only. Use its spelling on both routes.
            let preview = if matches!(kind, ViolationKind::TemporalOutOfRange { .. }) {
                temporal.map(|t| t.to_string())
            } else if let Event::Number(token) = e {
                Some(NumberKey::parse(token)?.to_decimal_string())
            } else {
                None
            };
            out.push(path, kind, preview.as_deref().or_else(|| e.text_span()));
        } else if self.options.check_values
            && !matches!(e, Event::Relation { .. })
            && let (Some(c), Some(s)) = (&n.field.content, e.string_text())
        {
            content::check_content(self, n, c, s, &mut path.clone(), out)?;
        }
        Ok(())
    }
}

fn check_type(
    ty: &SchemaType,
    event: Event<'_>,
    options: &SchemaOptions,
    fs: &mut FsStatCache,
    policy: Option<PathCheck>,
    relations: Option<&dyn RelationLookup>,
    temporal_syntax: Option<bool>,
) -> Result<Option<ViolationKind>, Error> {
    use Event as E;
    use SchemaType as S;
    if matches!(event, E::Null) {
        return Ok((ty != &S::Null).then_some(ViolationKind::NullNotAllowed));
    }
    if !type_matches(ty, event, options.strict_scalar_tags)? {
        return Ok(Some(ViolationKind::WrongType {
            expected: type_name(ty).into(),
            actual: actual_type(event),
        }));
    }
    if !options.check_values {
        return Ok(None);
    }
    if let (S::Relation { target }, E::Relation { collection, id }) = (ty, event) {
        if let Some(expected) = target
            && expected != collection
        {
            return Ok(Some(ViolationKind::WrongRelationTarget {
                expected: expected.clone(),
                actual: collection.into(),
            }));
        }
        if options.check_relations && relations.is_some_and(|r| !r.target_exists(collection, id)) {
            return Ok(Some(ViolationKind::DanglingRelation {
                collection: collection.into(),
                id: id.into(),
            }));
        }
    }
    let Some(s) = event.text_span() else {
        return Ok(None);
    };
    if let Err(reason) = syntax_for(ty, s, temporal_syntax) {
        return Ok(Some(ViolationKind::InvalidFormat {
            expected: type_name(ty).into(),
            reason: reason.into(),
        }));
    }
    let exists = policy.map_or(options.check_filesystem, |p| p == PathCheck::Exists);
    Ok(if exists && matches!(ty, S::File | S::Directory) {
        fs.check(s, ty == &S::Directory)
    } else {
        None
    })
}

fn type_matches(ty: &SchemaType, event: Event<'_>, strict: bool) -> Result<bool, Error> {
    use Event as E;
    use SchemaType as S;
    let native = matches!(
        (ty, event),
        (S::Any, _)
            | (S::Array, E::Array)
            | (S::Object, E::Object)
            | (S::String, E::Text(_))
            | (S::Bool, E::Bool(_))
            | (S::Number, E::Number(_))
            | (S::Id, E::Id(_))
            | (S::Url, E::Url(_))
            | (S::Email, E::Email(_))
            | (S::File, E::File(_))
            | (S::Directory, E::Directory(_))
            | (S::Relation { .. }, E::Relation { .. })
            | (S::Date, E::Date(_))
            | (S::Time, E::Time(_))
            | (S::Datetime, E::Datetime(_))
            | (S::Ip, E::Ip(_))
    );
    let permissive = !strict
        && matches!(
            (ty, event),
            (
                S::String,
                E::Id(_) | E::Url(_) | E::Email(_) | E::File(_) | E::Directory(_)
            ) | (
                S::Id
                    | S::Url
                    | S::Email
                    | S::File
                    | S::Directory
                    | S::Date
                    | S::Time
                    | S::Datetime
                    | S::Ip,
                E::Text(_)
            )
        );
    let integer = if let (S::Integer, E::Number(n)) = (ty, event) {
        NumberKey::parse(n)?.is_integer()
    } else {
        false
    };
    Ok(native || permissive || integer)
}

fn syntax_for(ty: &SchemaType, s: &str, temporal_syntax: Option<bool>) -> Result<(), &'static str> {
    use SchemaType::*;
    match ty {
        Url => validate_url(s),
        Email => validate_email(s),
        File | Directory => validate_path_syntax(s, ty == &Directory),
        Date | Time | Datetime if let Some(valid) = temporal_syntax => {
            if valid {
                Ok(())
            } else {
                Err("invalid syntax")
            }
        }
        Date if crate::DateKey::parse(s).is_none() => Err("invalid syntax"),
        Time if crate::TimeKey::parse(s).is_none() => Err("invalid syntax"),
        Datetime if crate::DatetimeKey::parse(s).is_none() => Err("invalid syntax"),
        Ip if crate::IpKey::parse(s).is_none() => Err("invalid syntax"),
        _ => Ok(()),
    }
}

fn value_constraints(
    e: Event<'_>,
    n: &Node,
    opts: &SchemaOptions,
    temporal: Option<TemporalKey>,
) -> Result<Option<ViolationKind>, Error> {
    if !n.enumeration.is_empty() {
        let permissive = !opts.strict_scalar_tags
            && !matches!(e, Event::Relation { .. })
            && e.string_text().is_some_and(|s| n.strings.contains(s));
        if !permissive && !scalar_key(e)?.is_some_and(|k| n.enumeration.contains(&k)) {
            return Ok(Some(ViolationKind::NotInEnum));
        }
    }
    if let Event::Number(token) = e
        && (!n.bounds.is_empty() || n.multiple_of.is_some())
    {
        let number = NumberKey::parse(token)?;
        for (bound, value) in &n.bounds {
            if !bound.accepts(&number, value) {
                return Ok(Some(ViolationKind::NumberOutOfRange {
                    constraint: format!("{bound:?} {}", value.to_decimal_string()),
                }));
            }
        }
        if let Some(divisor) = &n.multiple_of
            && !number.is_multiple_of(divisor)
        {
            return Ok(Some(ViolationKind::NumberNotMultipleOf {
                divisor: divisor.to_decimal_string(),
            }));
        }
    }
    if let Some(actual) = temporal
        && let Some((bound, limit)) = n
            .temporal_bounds
            .iter()
            .find(|(b, l)| !b.accepts(&actual, l))
    {
        return Ok(Some(ViolationKind::TemporalOutOfRange {
            constraint: format!("{bound:?} {limit}"),
        }));
    }
    if let (Some(s), Some(c)) = (e.string_text(), &n.field.string) {
        let len = s.chars().count() as u64;
        let min = if c.non_empty {
            Some(c.min_chars.unwrap_or(0).max(1))
        } else {
            c.min_chars
        };
        if min.is_some_and(|v| len < v) || c.max_chars.is_some_and(|v| len > v) {
            return Ok(Some(ViolationKind::StringLengthOutOfRange {
                actual_chars: len,
                min,
                max: c.max_chars,
            }));
        }
        if n.regex.as_ref().is_some_and(|r| !r.is_match(s)) {
            return Ok(Some(ViolationKind::PatternMismatch {
                pattern: c.pattern.clone().unwrap(),
            }));
        }
    }
    Ok(None)
}

pub(super) fn scalar_key(event: Event<'_>) -> Result<Option<EnumKey>, Error> {
    use Event::*;
    let k = match event {
        Null => ScalarKey::Null,
        Bool(v) => ScalarKey::Bool(v),
        Number(v) => ScalarKey::Number(NumberKey::parse(v)?),
        Text(v) => ScalarKey::String(v.into()),
        Id(v) => ScalarKey::Id(v.into()),
        Url(v) => ScalarKey::Url(v.into()),
        Email(v) => ScalarKey::Email(v.into()),
        File(v) => ScalarKey::File(v.into()),
        Directory(v) => ScalarKey::Directory(v.into()),
        Relation { collection, id } => {
            return Ok(Some(EnumKey::Relation(collection.into(), id.into())));
        }
        v => match v.domain_key() {
            Some(k) => k,
            None => return Ok(None),
        },
    };
    Ok(Some(EnumKey::Scalar(k)))
}

fn actual_type(event: Event<'_>) -> ActualType {
    use Event::*;
    match event {
        Null => ActualType::Null,
        Bool(_) => ActualType::Bool,
        Number(_) => ActualType::Number,
        Text(_) => ActualType::String,
        Id(_) => ActualType::Id,
        Url(_) => ActualType::Url,
        Email(_) => ActualType::Email,
        File(_) => ActualType::File,
        Directory(_) => ActualType::Directory,
        Relation { .. } => ActualType::Relation,
        Array => ActualType::Array,
        Object => ActualType::Object,
        Date(_) => ActualType::Date,
        Time(_) => ActualType::Time,
        Datetime(_) => ActualType::Datetime,
        Ip(_) => ActualType::Ip,
        Element(_) | Field(..) => unreachable!("expected a value event"),
    }
}

fn type_name(kind: &SchemaType) -> &'static str {
    use SchemaType::*;
    match kind {
        Any => "any",
        Null => "null",
        Bool => "bool",
        Number => "number",
        Integer => "integer",
        String => "string",
        Date => "date",
        Time => "time",
        Datetime => "datetime",
        Ip => "ip",
        Id => "id",
        Url => "url",
        Email => "email",
        File => "file",
        Directory => "directory",
        Relation { .. } => "relation",
        Object => "object",
        Array => "array",
        OneOf(_) => "one_of",
    }
}
