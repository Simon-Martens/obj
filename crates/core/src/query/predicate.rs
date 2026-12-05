//! Schema-free prototype comparisons over borrowed record occurrences.
use super::term::BoundValue;
use crate::{
    CaseSensitivity, Comparison, Error, Event, Literal, Operand, Path, PathStep, Quantifier, Record,
};
use std::ops::ControlFlow::{Break, Continue};

/// Ordered literal fragments of a substring pattern. Only unescaped % is special.
pub(crate) struct Pattern {
    parts: Vec<String>,
    pub(super) case: CaseSensitivity,
}

impl Pattern {
    pub(super) fn new(pattern: &str, case: CaseSensitivity) -> Self {
        let mut parts = Vec::new();
        let mut fragment = String::new();
        let mut chars = pattern.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '%' {
                if !fragment.is_empty() {
                    parts.push(std::mem::take(&mut fragment));
                }
            } else if ch == '\\' && matches!(chars.peek(), Some('%' | '\\')) {
                fragment.push(chars.next().expect("peeked escaped character"));
            } else {
                fragment.push(ch);
            }
        }
        if !fragment.is_empty() {
            parts.push(fragment);
        }
        if case == CaseSensitivity::Insensitive {
            let mut scratch = String::new();
            for part in &mut parts {
                super::text::fold_into(part, &mut scratch);
                std::mem::swap(part, &mut scratch);
            }
        }
        Self { parts, case }
    }

    /// Nonempty literals required in order in any matching string.
    pub(crate) fn parts(&self) -> &[String] {
        debug_assert!(self.parts.iter().all(|part| !part.is_empty()));
        &self.parts
    }

    pub(crate) fn matches(&self, text: &str, scratch: &mut String) -> bool {
        let mut text = match self.case {
            CaseSensitivity::Sensitive => text,
            CaseSensitivity::Insensitive => {
                super::text::fold_into(text, scratch);
                scratch.as_str()
            }
        };
        self.parts.iter().all(|part| {
            if let Some((_, rest)) = text.split_once(part.as_str()) {
                text = rest;
                true
            } else {
                false
            }
        })
    }
}

/// A prepared right-hand literal or a same-record field.
enum Right<'a> {
    Literal(BoundValue<'a>),
    Field {
        path: &'a Path,
        shared: usize,
        wildcards: usize,
    },
}

// Metadata is a scalar record selected at its root.
static ROOT: Path = Path(Vec::new());

/// One filter comparison, prepared once for all segments.
pub(crate) struct Predicate<'a> {
    pub(super) left_meta: Option<crate::MetadataField>,
    pub(super) right_meta: Option<crate::MetadataField>,
    pub(crate) path: &'a Path,
    pub(crate) comparison: Comparison,
    pub(crate) quantifier: Quantifier,
    pub(crate) modifier: Option<crate::Modifier>,
    right: Right<'a>,
}

impl<'a> Predicate<'a> {
    pub(super) fn new(
        target: &'a crate::Target,
        comparison: Comparison,
        quantifier: Quantifier,
        operand: &'a Operand<'_>,
        now: i128,
    ) -> Result<Self, Error> {
        let path = target.data().unwrap_or(&ROOT);
        let left_meta = target.metadata();
        let right_meta = match operand {
            Operand::Field(t) => t.metadata(),
            _ => None,
        };
        let right = match operand {
            Operand::Literal(lit) => Right::Literal(bind_literal(lit, left_meta, comparison, now)?),
            Operand::Field(right) => bind_field_operand(path, right.data().unwrap_or(&ROOT))?,
        };
        Ok(Self {
            left_meta,
            right_meta,
            path,
            comparison,
            quantifier,
            right,
            modifier: None,
        })
    }

    pub(super) fn modified(
        target: &'a crate::Target,
        modifier: crate::Modifier,
        mut comparison: Comparison,
        quantifier: Quantifier,
        operand: &'a Operand<'_>,
    ) -> Result<Self, Error> {
        use crate::Modifier::*;
        let path = target.data().unwrap_or(&ROOT);
        let Operand::Literal(lit) = operand else {
            return Err(Error::InvalidPredicate(
                "modifiers require a literal operand",
            ));
        };
        let value = match (modifier, lit) {
            (Exists | Null, Literal::Bool(b))
                if matches!(comparison, Comparison::Eq | Comparison::Ne) =>
            {
                BoundValue::Bool(*b)
            }
            (Length, Literal::Number(n)) if !comparison.is_contains() => {
                BoundValue::Number(crate::model::NumberKey::parse(n)?)
            }
            (Lower, lit)
                if !matches!(lit, Literal::Relation { .. })
                    && let Some(s) = lit.scalar_text() =>
            {
                if comparison.is_contains() {
                    comparison = match comparison {
                        Comparison::Contains | Comparison::ContainsInsensitive => {
                            Comparison::ContainsInsensitive
                        }
                        _ => Comparison::NotContainsInsensitive,
                    };
                    BoundValue::Pattern(Pattern::new(s, CaseSensitivity::Insensitive))
                } else {
                    let mut folded = String::new();
                    super::text::fold_into(s, &mut folded);
                    BoundValue::Folded(folded)
                }
            }
            _ => {
                return Err(Error::InvalidPredicate(
                    "invalid modifier comparison or operand",
                ));
            }
        };
        Ok(Self {
            path,
            comparison,
            quantifier,
            right: Right::Literal(value),
            modifier: Some(modifier),
            left_meta: target.metadata(),
            right_meta: None,
        })
    }

    pub(super) fn has_metadata(&self) -> bool {
        self.left_meta.is_some() || self.right_meta.is_some()
    }

    pub(super) fn catalog_only(&self) -> bool {
        self.left_meta.is_some() && (self.literal().is_some() || self.right_meta.is_some())
    }
    pub(crate) fn literal(&self) -> Option<&BoundValue<'a>> {
        match &self.right {
            Right::Literal(v) => Some(v),
            Right::Field { .. } => None,
        }
    }

    fn combine(&self, result: &mut bool, value: bool) {
        match self.quantifier {
            Quantifier::Any => *result |= value,
            Quantifier::All => *result &= value,
        }
    }

    pub(super) fn matches(&self, row: &dyn Record, folded: &mut String) -> Result<bool, Error> {
        self.matches_rows(row, row, folded)
    }

    pub(super) fn matches_rows(
        &self,
        row: &dyn Record,
        right_row: &dyn Record,
        folded: &mut String,
    ) -> Result<bool, Error> {
        let mut result = self.quantifier == Quantifier::All;
        let state = match &self.right {
            Right::Literal(value) => {
                use crate::Modifier::*;
                match (self.modifier, value) {
                    (Some(kind @ (Exists | Null)), BoundValue::Bool(expected)) => {
                        return self.matches_presence(row, kind, *expected);
                    }
                    (Some(Length), BoundValue::Number(n)) => return self.matches_length(row, n),
                    _ => {}
                }
                let flatten = if matches!(value, BoundValue::Container(_)) {
                    Flatten::None
                } else {
                    Flatten::Recursive
                };
                select(row, &self.path.0, flatten, &mut |selected, header, _| {
                    let matched = match value {
                        BoundValue::Container(literal) => {
                            literal.equals(selected)? == (self.comparison == Comparison::Eq)
                        }
                        _ => literal_event_matches(
                            header.expect("flattened value"),
                            self.comparison,
                            value,
                            folded,
                        )?,
                    };
                    self.combine(&mut result, matched);
                    Ok(())
                })?
            }
            Right::Field {
                path,
                shared,
                wildcards,
            } if *shared == 0 => {
                return self
                    .compare_paths(row, right_row, &self.path.0, &path.0, false, folded)
                    .map(|r| r.unwrap_or(false));
            }
            Right::Field {
                path,
                shared,
                wildcards,
            } => return self.fields(row, path, *shared, *wildcards, folded),
        };
        Ok(state.present && result && state.count != 0)
    }

    /// Recheck a concrete occurrence after the complete quantified predicate succeeded.
    pub(super) fn occurrence(
        &self,
        selected: &dyn Record,
        header: Event<'_>,
        path: &Path,
        right_row: &dyn Record,
        scratch: &mut String,
    ) -> Result<bool, Error> {
        use crate::Modifier::*;
        match &self.right {
            Right::Field {
                path: right,
                shared,
                ..
            } => {
                let prefix = concrete_prefix_len(&self.path.0[..*shared], &path.0);
                let mut rhs = path.0[..prefix].to_vec();
                rhs.extend_from_slice(&right.0[*shared..]);
                Ok(self
                    .compare_paths(selected, right_row, &[], &rhs, false, scratch)?
                    .unwrap_or(false))
            }
            Right::Literal(value) => match (self.modifier, value) {
                (Some(Exists), _) => Ok(true),
                (Some(Null), BoundValue::Bool(b)) => Ok(
                    (matches!(header, Event::Null) == *b) == (self.comparison == Comparison::Eq)
                ),
                (Some(Length), BoundValue::Number(n)) => {
                    length_matches(selected, self.comparison, n)
                }
                (_, BoundValue::Container(lit)) => {
                    Ok(lit.equals(selected)? == (self.comparison == Comparison::Eq))
                }
                _ => literal_event_matches(header, self.comparison, value, scratch),
            },
        }
    }

    fn matches_presence(
        &self,
        row: &dyn Record,
        kind: crate::Modifier,
        expected: bool,
    ) -> Result<bool, Error> {
        use crate::Modifier::*;
        let mut found = false;
        select(
            row,
            &self.path.0,
            if kind == Null {
                Flatten::Recursive
            } else {
                Flatten::None
            },
            &mut |_, header, _| {
                found |= kind == Exists || matches!(header, Some(Event::Null));
                Ok(())
            },
        )?;
        Ok((found == expected) == (self.comparison == Comparison::Eq))
    }

    fn matches_length(&self, row: &dyn Record, n: &crate::model::NumberKey) -> Result<bool, Error> {
        let mut result = self.quantifier == Quantifier::All;
        let state = select(row, &self.path.0, Flatten::None, &mut |selected, _, _| {
            self.combine(&mut result, length_matches(selected, self.comparison, n)?);
            Ok(())
        })?;
        Ok(state.count != 0 && result)
    }

    fn fields(
        &self,
        row: &dyn Record,
        right: &Path,
        shared: usize,
        wildcards: usize,
        folded: &mut String,
    ) -> Result<bool, Error> {
        // Visit the shared wildcard scope once; pair siblings inside an item,
        // even if an earlier item lacks one of the fields.
        let mut result = self.quantifier == Quantifier::All;
        let mut pairs = 0;
        let state = select(
            row,
            &self.path.0[..shared],
            Flatten::None,
            &mut |item, _, depth| {
                if depth != wildcards {
                    return Err(ambiguous());
                }
                if let Some(matched) = self.compare_paths(
                    item,
                    item,
                    &self.path.0[shared..],
                    &right.0[shared..],
                    true,
                    folded,
                )? {
                    self.combine(&mut result, matched);
                    pairs += 1;
                }
                Ok(())
            },
        )?;
        Ok(state.present && result && pairs > 0)
    }

    fn compare_paths(
        &self,
        row: &dyn Record,
        right_row: &dyn Record,
        left: &[PathStep],
        right: &[PathStep],
        paired: bool,
        folded: &mut String,
    ) -> Result<Option<bool>, Error> {
        let mut result = self.quantifier == Quantifier::All;
        let mut right_selection = None;
        let left_selection = select(
            row,
            left,
            Flatten::One,
            &mut |left, left_header, left_scope| {
                let state = select(
                    right_row,
                    right,
                    Flatten::One,
                    &mut |right, right_header, right_scope| {
                        let left_header = left_header.expect("flattened left field");
                        let right_header = right_header.expect("flattened right field");
                        if left_scope > 0 && right_scope > 0
                            || paired && (left_scope > 0 || right_scope > 0)
                        {
                            return Err(ambiguous());
                        }
                        let matched = compare_fields(
                            left,
                            left_header,
                            right,
                            right_header,
                            self.comparison,
                            folded,
                        )?;
                        self.combine(&mut result, matched);
                        Ok(())
                    },
                )?;
                right_selection = Some(state);
                Ok(())
            },
        )?;
        let right_selection = match right_selection {
            Some(state) => state,
            None => select(right_row, right, Flatten::One, &mut |_, _, _| Ok(()))?,
        };
        if left_selection.multi && right_selection.multi
            || paired && (left_selection.multi || right_selection.multi)
        {
            return Err(ambiguous());
        }
        if !left_selection.present && !right_selection.present {
            return Ok(None);
        }
        Ok(Some(
            left_selection.present
                && right_selection.present
                && result
                && left_selection.count > 0
                && right_selection.count > 0,
        ))
    }
}

fn concrete_prefix_len(template: &[PathStep], concrete: &[PathStep]) -> usize {
    let mut i = 0;
    for step in template {
        match step {
            PathStep::Key(_) => {
                while matches!(concrete.get(i), Some(PathStep::Index(_))) {
                    i += 1;
                }
                debug_assert!(matches!(concrete.get(i), Some(PathStep::Key(_))));
                i += 1;
            }
            PathStep::Each | PathStep::Index(_) => {
                debug_assert!(matches!(concrete.get(i), Some(PathStep::Index(_))));
                i += 1;
            }
        }
    }
    i
}

fn length_matches(
    selected: &dyn Record,
    comparison: Comparison,
    n: &crate::model::NumberKey,
) -> Result<bool, Error> {
    let mut len = None;
    selected.read(&mut |event| {
        match event {
            e if let Some(s) = e.string_text() => len = Some(s.chars().count() as u64),
            Event::Array => {
                len = Some(0);
                return Ok(Continue(()));
            }
            Event::Element(_) => {
                *len.as_mut().expect("array header") += 1;
                return Ok(Continue(()));
            }
            _ => {}
        }
        Ok(Break(()))
    })?;
    Ok(len
        .is_some_and(|len| comparison.matches_order(crate::model::NumberKey::cmp_u64_with(len, n))))
}

fn ambiguous() -> Error {
    Error::InvalidPredicate(
        "multivalued field operands require a shared explicit [*] scope or fixed indexes",
    )
}

fn bind_literal<'a>(
    lit: &'a Literal<'_>,
    left_meta: Option<crate::MetadataField>,
    comparison: Comparison,
    now: i128,
) -> Result<BoundValue<'a>, Error> {
    use crate::{DatetimeKey, FieldType};
    use BoundValue as B;
    let timestamp = left_meta.is_some_and(|f| {
        matches!(
            f,
            crate::MetadataField::FileModified | crate::MetadataField::FileCreated
        )
    });
    if timestamp && comparison.is_contains() {
        return Err(Error::InvalidPredicate("contains requires a text field"));
    }
    if timestamp && let Literal::String(s) = lit {
        return B::quoted_domain(FieldType::Datetime, s, comparison).ok_or(
            Error::InvalidPredicate("expected a datetime or date literal"),
        );
    }
    if timestamp && let Literal::Number(s) = lit {
        return DatetimeKey::parse_unix_seconds(s)
            .map(B::Datetime)
            .ok_or(Error::InvalidPredicate(
                "expected Unix seconds or a datetime",
            ));
    }
    let value = match lit {
        Literal::TemporalMacro(_) if comparison.is_contains() => {
            return Err(Error::InvalidPredicate(
                "contains requires a string operand",
            ));
        }
        Literal::TemporalMacro(m) => match m.resolve(now)? {
            crate::model::ResolvedTemporal::Instant(v) => B::Datetime(v),
            crate::model::ResolvedTemporal::Period(v) => B::DatePeriod(v),
            crate::model::ResolvedTemporal::Integer(v) => {
                B::Number(crate::model::NumberKey::from_u64(v))
            }
        },
        _ => B::new(lit, comparison)?,
    };
    if timestamp
        && !matches!(
            value,
            B::Date(_) | B::DatePeriod(_) | B::Datetime(_) | B::Null
        )
    {
        return Err(Error::InvalidPredicate(
            "expected Unix seconds or a datetime",
        ));
    }
    if comparison.is_range() && matches!(value, B::Null | B::Container(_)) {
        return Err(Error::InvalidRangeLiteral);
    }
    validate_domain(value, comparison)
}
impl BoundValue<'_> {
    /// Interpret a query string in the observed event family.
    pub(crate) fn quoted_domain(
        ty: crate::FieldType,
        s: &str,
        comparison: Comparison,
    ) -> Option<BoundValue<'static>> {
        use crate::{CidrRange, DateKey, DatePeriod, DatetimeKey, FieldType, IpKey, TimeKey};
        use BoundValue as B;
        match ty {
            FieldType::Date => DateKey::parse(s)
                .map(B::Date)
                .or_else(|| DatePeriod::parse_year_month(s).map(B::DatePeriod)),
            FieldType::Datetime => DatetimeKey::parse(s)
                .map(B::Datetime)
                .or_else(|| Self::quoted_domain(FieldType::Date, s, comparison)),
            FieldType::Time => TimeKey::parse(s).map(B::Time),
            FieldType::Ip => IpKey::parse(s).map(B::Ip).or_else(|| {
                matches!(comparison, Comparison::Eq | Comparison::Ne)
                    .then(|| CidrRange::parse(s).map(B::Cidr))
                    .flatten()
            }),
            FieldType::Auto
            | FieldType::Id
            | FieldType::Url
            | FieldType::Email
            | FieldType::File
            | FieldType::Directory => None,
        }
    }
}

fn validate_domain(v: BoundValue<'_>, c: Comparison) -> Result<BoundValue<'_>, Error> {
    if matches!(v, BoundValue::DatePeriod(p) if p.start > p.end) {
        return Err(Error::InvalidPredicate("invalid date period"));
    }
    if matches!(v, BoundValue::Cidr(p) if crate::CidrRange::new(p.net, p.prefix_len) != Some(p)) {
        return Err(Error::InvalidPredicate("invalid CIDR range"));
    }
    if matches!(v, BoundValue::Cidr(_)) && !matches!(c, Comparison::Eq | Comparison::Ne) {
        return Err(Error::InvalidPredicate("CIDR ranges support only = and !="));
    }
    Ok(v)
}

fn bind_field_operand<'a>(left_path: &Path, right_path: &'a Path) -> Result<Right<'a>, Error> {
    let scope = |p: &Path| {
        p.0.iter()
            .rposition(|s| *s == PathStep::Each)
            .map_or(0, |i| i + 1)
    };
    let (left, end) = (scope(left_path), scope(right_path));
    let shared = if left == 0 || end == 0 {
        0
    } else if left_path.0[..left] == right_path.0[..end] {
        left
    } else {
        return Err(ambiguous());
    };
    let wildcards = left_path.0[..shared]
        .iter()
        .filter(|s| **s == PathStep::Each)
        .count();
    Ok(Right::Field {
        path: right_path,
        shared,
        wildcards,
    })
}

/// Evaluate a scalar predicate directly while its reader-provided span is borrowed.
pub(super) fn literal_event_matches(
    header: Event<'_>,
    comparison: Comparison,
    value: &BoundValue,
    folded: &mut String,
) -> Result<bool, Error> {
    if let BoundValue::Text(text) = value {
        use crate::FieldType;
        let family = match header {
            Event::Date(_) => Some(FieldType::Date),
            Event::Time(_) => Some(FieldType::Time),
            Event::Datetime(_) => Some(FieldType::Datetime),
            Event::Ip(_) => Some(FieldType::Ip),
            _ => None,
        };
        if let Some(family) = family {
            return Ok(BoundValue::quoted_domain(family, text, comparison)
                .and_then(|bound| bound.domain_match(header, comparison))
                .unwrap_or(false));
        }
    }
    event_matches(header, comparison, value, folded)
}

fn event_matches(
    header: Event<'_>,
    comparison: Comparison,
    value: &BoundValue<'_>,
    folded: &mut String,
) -> Result<bool, Error> {
    if let Some(result) = value.domain_match(header, comparison) {
        return Ok(result);
    }
    if let BoundValue::Relation { collection, id } = value {
        if let Event::Relation {
            collection: other, ..
        } = header
            && other != *collection
        {
            return Ok(comparison == Comparison::Ne);
        }
        let bound = if comparison.is_contains() {
            BoundValue::Pattern(Pattern::new(id, comparison.contains_case()))
        } else {
            BoundValue::Text(id)
        };
        return event_matches(header, comparison, &bound, folded);
    }
    let header = match header.string_text() {
        Some(text) => Event::Text(text),
        None => header,
    };
    let order = match (header, value) {
        (Event::Text(text), BoundValue::Pattern(pattern)) => {
            return Ok(pattern.matches(text, folded)
                == matches!(
                    comparison,
                    Comparison::Contains | Comparison::ContainsInsensitive
                ));
        }
        (Event::Number(number), BoundValue::Number(right)) => {
            crate::model::NumberKey::parse(number)?.cmp(right)
        }
        (Event::Text(text), BoundValue::Folded(right)) => {
            super::text::fold_into(text, folded);
            folded.as_str().cmp(right)
        }
        (Event::Text(text), BoundValue::Text(right)) => text.cmp(right),
        (Event::Bool(boolean), BoundValue::Bool(right)) => boolean.cmp(right),
        (Event::Null, BoundValue::Null) if !comparison.is_range() => std::cmp::Ordering::Equal,
        (_, BoundValue::Null) => return Ok(comparison == Comparison::Ne),
        _ => return Ok(false),
    };
    Ok(!comparison.is_contains() && comparison.matches_order(order))
}

pub(super) fn compare_fields(
    left: &dyn Record,
    left_header: Event<'_>,
    right: &dyn Record,
    right_header: Event<'_>,
    comparison: Comparison,
    folded: &mut String,
) -> Result<bool, Error> {
    if comparison == Comparison::Ne && matches!(left_header, Event::Null) {
        return Ok(!matches!(right_header, Event::Null));
    }
    let value = match right_header {
        Event::Date(v) => BoundValue::Date(v),
        Event::Time(v) => BoundValue::Time(v),
        Event::Datetime(v) => BoundValue::Datetime(v),
        Event::Ip(v) => BoundValue::Ip(v),
        Event::Null => BoundValue::Null,
        Event::Bool(value) => BoundValue::Bool(value),
        Event::Number(number) => BoundValue::Number(crate::model::NumberKey::parse(number)?),
        Event::Relation { collection, id } => BoundValue::Relation { collection, id },
        Event::Id(text)
        | Event::Url(text)
        | Event::Email(text)
        | Event::File(text)
        | Event::Directory(text)
        | Event::Text(text)
            if comparison.is_contains() =>
        {
            BoundValue::Pattern(Pattern::new(text, comparison.contains_case()))
        }
        Event::Id(text)
        | Event::Url(text)
        | Event::Email(text)
        | Event::File(text)
        | Event::Directory(text)
        | Event::Text(text) => BoundValue::Text(text),
        Event::Array | Event::Object => {
            let comparable = matches!(
                (left_header, right_header),
                (Event::Array, Event::Array) | (Event::Object, Event::Object)
            );
            if comparable && matches!(comparison, Comparison::Eq | Comparison::Ne) {
                let equal = Literal::from_record(right)?.equals(left)?;
                return Ok(equal == (comparison == Comparison::Eq));
            }
            return Ok(false);
        }
        _ => unreachable!("selection emits value headers"),
    };
    event_matches(left_header, comparison, &value, folded)
}

/// Empty array selections are present, even though they emit no values.
/// A missing field or out-of-range index is absent.
#[derive(Default)]
pub(super) struct Selection {
    present: bool,
    multi: bool,
    count: usize,
}

type Visit<'a> = dyn FnMut(&dyn Record, Option<Event<'_>>, usize) -> Result<(), Error> + 'a;

/// How array elements are flattened while traversing a path for a predicate.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Flatten {
    None,
    One,
    Recursive,
}

pub(super) fn select(
    row: &dyn Record,
    path: &[PathStep],
    flatten: Flatten,
    emit: &mut Visit<'_>,
) -> Result<Selection, Error> {
    let mut state = Selection::default();
    walk(row, path, flatten, 0, 0, &mut state, emit)?;
    Ok(state)
}

fn walk(
    row: &dyn Record,
    path: &[PathStep],
    flatten: Flatten,
    depth: usize,
    scope: usize,
    state: &mut Selection,
    emit: &mut Visit<'_>,
) -> Result<(), Error> {
    if depth > crate::model::record::DEPTH_MAX {
        return Err(Error::DepthLimit);
    }
    let Some((step, rest)) = path.split_first() else {
        state.present = true;
        if flatten != Flatten::None {
            return visit_leaf(row, scope, depth, flatten, state, emit);
        }
        state.count += 1;
        return emit(row, None, scope);
    };
    let mut array = false;
    let mut count = 0;
    row.read(&mut |event| {
        match event {
            Event::Field(key, child) if matches!(step, PathStep::Key(name) if name == key) => {
                walk(child, rest, flatten, depth + 1, scope, state, emit)?;
                return Ok(Break(()));
            }
            Event::Object if matches!(step, PathStep::Index(_) | PathStep::Each) => {
                return Ok(Break(()));
            }
            Event::Array => {
                array = true;
                state.multi |= !matches!(step, PathStep::Index(_));
            }
            Event::Element(child) => {
                match step {
                    PathStep::Key(_) => {
                        walk(child, path, flatten, depth + 1, scope + 1, state, emit)?
                    }
                    PathStep::Each => {
                        walk(child, rest, flatten, depth + 1, scope + 1, state, emit)?
                    }
                    PathStep::Index(i) if u64::from(*i) == count => {
                        walk(child, rest, flatten, depth + 1, scope, state, emit)?;
                        return Ok(Break(()));
                    }
                    _ => {}
                }
                count += 1;
            }
            _ => {}
        }
        Ok(Continue(()))
    })?;
    if array && count == 0 && !matches!(step, PathStep::Index(_)) {
        state.present = true;
    }
    Ok(())
}

/// Flatten terminal arrays recursively. Delay container callbacks until their read has ended,
/// so a structural comparison can visit the same reader's contents.
fn visit_leaf(
    row: &dyn Record,
    scope: usize,
    depth: usize,
    flatten: Flatten,
    state: &mut Selection,
    emit: &mut Visit<'_>,
) -> Result<(), Error> {
    if depth > crate::model::record::DEPTH_MAX {
        return Err(Error::DepthLimit);
    }
    let mut container = None;
    row.read(&mut |event| match event {
        Event::Element(child) if matches!(container, Some(Event::Array)) => {
            visit_leaf(
                child,
                scope + 1,
                depth + 1,
                if flatten == Flatten::One {
                    Flatten::None
                } else {
                    flatten
                },
                state,
                emit,
            )?;
            Ok(Continue(()))
        }
        Event::Array if flatten != Flatten::None => {
            container = Some(Event::Array);
            state.multi = true;
            Ok(Continue(()))
        }

        header @ (Event::Array | Event::Object) => {
            container = Some(if matches!(header, Event::Array) {
                Event::Array
            } else {
                Event::Object
            });
            Ok(Break(()))
        }
        Event::Element(_) | Event::Field(_, _) => Ok(Continue(())),
        scalar => {
            state.count += 1;
            emit(row, Some(scalar), scope)?;
            Ok(Continue(()))
        }
    })?;
    if let Some(header) = container
        && (flatten == Flatten::None || !matches!(header, Event::Array))
    {
        state.count += 1;
        emit(row, Some(header), scope)?;
    }
    Ok(())
}
