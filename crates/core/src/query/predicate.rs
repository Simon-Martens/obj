//! Schema-free prototype comparisons over borrowed record occurrences.
use super::term::BoundValue;
use crate::{Comparison, Error, Event, Literal, Operand, Path, PathStep, Quantifier, Record};

/// Ordered literal fragments of a substring pattern. Only unescaped % is special.
pub(crate) struct Pattern(Vec<String>);

impl Pattern {
    pub(super) fn new(pattern: &str) -> Self {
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
        Self(parts)
    }

    pub(super) fn matches(&self, mut text: &str) -> bool {
        self.0.iter().all(|part| {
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

/// One filter comparison, prepared once for all segments.
pub(crate) struct Predicate<'a> {
    pub(crate) path: &'a Path,
    pub(crate) comparison: Comparison,
    pub(crate) quantifier: Quantifier,
    right: Right<'a>,
}

impl<'a> Predicate<'a> {
    pub(super) fn new(
        path: &'a Path,
        comparison: Comparison,
        quantifier: Quantifier,
        operand: &'a Operand<'_>,
    ) -> Result<Self, Error> {
        let right = match operand {
            Operand::Literal(lit) => {
                if comparison.is_range()
                    && !matches!(
                        lit,
                        Literal::Bool(_) | Literal::String(_) | Literal::Number(_)
                    )
                {
                    return Err(Error::InvalidRangeLiteral);
                }
                Right::Literal(BoundValue::new(lit, comparison)?)
            }
            Operand::Field(right) => {
                let scope = |p: &Path| {
                    p.0.iter()
                        .rposition(|s| *s == PathStep::Each)
                        .map_or(0, |i| i + 1)
                };
                let (left, end) = (scope(path), scope(right));
                let shared = if left == 0 || end == 0 {
                    0
                } else if path.0[..left] == right.0[..end] {
                    left
                } else {
                    return Err(ambiguous());
                };
                let wildcards = path.0[..shared]
                    .iter()
                    .filter(|s| **s == PathStep::Each)
                    .count();
                Right::Field {
                    path: right,
                    shared,
                    wildcards,
                }
            }
        };
        Ok(Self {
            path,
            comparison,
            quantifier,
            right,
        })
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

    pub(super) fn matches(&self, row: &dyn Record) -> Result<bool, Error> {
        let mut result = self.quantifier == Quantifier::All;
        let state = match &self.right {
            Right::Literal(value) => {
                let flatten = !matches!(value, BoundValue::Container(_));
                select(row, &self.path.0, flatten, &mut |selected, header, _| {
                    let matched = match value {
                        BoundValue::Container(literal) => {
                            literal.equals(selected)? == (self.comparison == Comparison::Eq)
                        }
                        _ => {
                            event_matches(header.expect("flattened value"), self.comparison, value)?
                        }
                    };
                    self.combine(&mut result, matched);
                    Ok(())
                })?
            }
            Right::Field {
                path,
                shared,
                wildcards,
            } => return self.fields(row, path, *shared, *wildcards),
        };
        Ok(state.present && result && (state.count != 0 || !self.comparison.is_contains()))
    }

    fn fields(
        &self,
        row: &dyn Record,
        right: &Path,
        shared: usize,
        wildcards: usize,
    ) -> Result<bool, Error> {
        // Visit the shared wildcard scope once; pair siblings inside an item,
        // even if an earlier item lacks one of the fields.
        if shared == 0 {
            return self
                .compare_paths(row, &self.path.0, &right.0, false)
                .map(|r| r.unwrap_or(false));
        }
        let mut result = self.quantifier == Quantifier::All;
        let mut pairs = 0;
        let state = select(row, &self.path.0[..shared], false, &mut |item, _, depth| {
            if depth != wildcards {
                return Err(ambiguous());
            }
            if let Some(matched) =
                self.compare_paths(item, &self.path.0[shared..], &right.0[shared..], true)?
            {
                self.combine(&mut result, matched);
                pairs += 1;
            }
            Ok(())
        })?;
        Ok(state.present
            && result
            && (pairs > 0 || state.empty_scope && !self.comparison.is_contains()))
    }

    fn compare_paths(
        &self,
        row: &dyn Record,
        left: &[PathStep],
        right: &[PathStep],
        paired: bool,
    ) -> Result<Option<bool>, Error> {
        let mut result = self.quantifier == Quantifier::All;
        let mut right_selection = None;
        let mut nested_array_pair = false;
        let left_selection = select(row, left, true, &mut |left, left_header, left_scope| {
            let state = select(row, right, true, &mut |right, right_header, right_scope| {
                let left_header = left_header.expect("flattened left field");
                let right_header = right_header.expect("flattened right field");
                if paired && (left_scope > 0 || right_scope > 0) {
                    return Err(ambiguous());
                }
                if left_scope > 0 && right_scope > 0 {
                    // A single nested array on each side is one structural operand per field.
                    if nested_array_pair
                        || !matches!((left_header, right_header), (Event::Array, Event::Array))
                    {
                        return Err(ambiguous());
                    }
                    nested_array_pair = true;
                }
                let matched =
                    compare_fields(left, left_header, right, right_header, self.comparison)?;
                self.combine(&mut result, matched);
                Ok(())
            })?;
            right_selection = Some(state);
            Ok(())
        })?;
        let right_selection = match right_selection {
            Some(state) => state,
            None => select(row, right, true, &mut |_, _, _| Ok(()))?,
        };
        let single_pair =
            nested_array_pair && left_selection.count == 1 && right_selection.count == 1;
        if left_selection.multi && right_selection.multi && !single_pair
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
                && (!self.comparison.is_contains()
                    || left_selection.count > 0 && right_selection.count > 0),
        ))
    }
}

fn ambiguous() -> Error {
    Error::InvalidPredicate(
        "multivalued field operands require a shared explicit [*] scope or fixed indexes",
    )
}

/// Evaluate a scalar predicate directly while its reader-provided span is borrowed.
fn event_matches(
    header: Event<'_>,
    comparison: Comparison,
    value: &BoundValue<'_>,
) -> Result<bool, Error> {
    let order = match (header, value) {
        (Event::Text(text), BoundValue::Pattern(pattern)) => {
            return Ok(pattern.matches(text) == (comparison == Comparison::Contains));
        }
        (Event::Number(number), BoundValue::Number(right)) => {
            crate::model::NumberKey::parse(number)?.cmp(right)
        }
        (Event::Text(text), BoundValue::Text(right)) => text.cmp(right),
        (Event::Bool(boolean), BoundValue::Bool(right)) => boolean.cmp(right),
        (Event::Null, BoundValue::Null) if !comparison.is_range() => std::cmp::Ordering::Equal,
        (_, BoundValue::Null) => return Ok(comparison == Comparison::Ne),
        _ => return Ok(false),
    };
    Ok(!comparison.is_contains() && comparison.matches_order(order))
}

fn compare_fields(
    left: &dyn Record,
    left_header: Event<'_>,
    right: &dyn Record,
    right_header: Event<'_>,
    comparison: Comparison,
) -> Result<bool, Error> {
    if comparison == Comparison::Ne && matches!(left_header, Event::Null) {
        return Ok(!matches!(right_header, Event::Null));
    }
    let value = match right_header {
        Event::Null => BoundValue::Null,
        Event::Bool(value) => BoundValue::Bool(value),
        Event::Number(number) => BoundValue::Number(crate::model::NumberKey::parse(number)?),
        Event::Text(text) if comparison.is_contains() => BoundValue::Pattern(Pattern::new(text)),
        Event::Text(text) => BoundValue::Text(text),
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
    event_matches(left_header, comparison, &value)
}

/// Empty array selections are present, even though they emit no values.
/// A missing field or out-of-range index is absent.
#[derive(Default)]
struct Selection {
    present: bool,
    empty_scope: bool,
    multi: bool,
    count: usize,
}

type Visit<'a> = dyn FnMut(&dyn Record, Option<Event<'_>>, usize) -> Result<(), Error> + 'a;

fn select(
    row: &dyn Record,
    path: &[PathStep],
    flatten: bool,
    emit: &mut Visit<'_>,
) -> Result<Selection, Error> {
    let mut state = Selection::default();
    walk(row, path, flatten, 0, 0, &mut state, emit)?;
    Ok(state)
}

fn walk(
    row: &dyn Record,
    path: &[PathStep],
    flatten: bool,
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
        if flatten {
            return visit_leaf(row, scope, true, state, emit);
        }
        state.count += 1;
        return emit(row, None, scope);
    };
    let mut array = false;
    let mut count = 0;
    row.read(&mut |event| {
        match event {
            Event::Field(key, child) if matches!(step, PathStep::Key(name) if name == key) => {
                walk(child, rest, flatten, depth + 1, scope, state, emit)?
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
                        walk(child, rest, flatten, depth + 1, scope, state, emit)?
                    }
                    _ => {}
                }
                count += 1;
            }
            _ => {}
        }
        Ok(())
    })?;
    if array && count == 0 && !matches!(step, PathStep::Index(_)) {
        state.present = true;
        state.empty_scope = true;
    }
    Ok(())
}

/// Flatten at most one array level. Delay container callbacks until their read has ended,
/// so a structural comparison can visit the same reader's contents.
fn visit_leaf(
    row: &dyn Record,
    scope: usize,
    flatten: bool,
    state: &mut Selection,
    emit: &mut Visit<'_>,
) -> Result<(), Error> {
    let mut container = None;
    let mut seen = false;
    row.read(&mut |event| {
        match event {
            Event::Element(child) if flatten && matches!(container, Some(Event::Array)) => {
                visit_leaf(child, scope + 1, false, state, emit)?;
            }
            _ if seen => {}
            Event::Array => {
                container = Some(Event::Array);
                state.multi |= flatten;
            }
            Event::Object => container = Some(Event::Object),
            Event::Element(_) | Event::Field(_, _) => {}
            scalar => {
                state.count += 1;
                emit(row, Some(scalar), scope)?;
            }
        }
        seen = true;
        Ok(())
    })?;
    if let Some(header) = container
        && !(flatten && matches!(header, Event::Array))
    {
        state.count += 1;
        emit(row, Some(header), scope)?;
    }
    Ok(())
}
