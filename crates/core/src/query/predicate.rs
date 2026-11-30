//! Schema-free prototype comparisons over borrowed record occurrences.
use super::term::{BoundValue, selected_matches};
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
                select(row, &self.path.0, flatten, &mut |selected, _| {
                    self.combine(
                        &mut result,
                        selected_matches(selected, self.comparison, value, true)?,
                    );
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
        let state = select(row, &self.path.0[..shared], false, &mut |item, depth| {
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
        let mut rhs = None;
        let lhs = select(row, left, true, &mut |a, left_scope| {
            let state = select(row, right, true, &mut |b, right_scope| {
                if left_scope > 0 && right_scope > 0
                    || paired && (left_scope > 0 || right_scope > 0)
                {
                    return Err(ambiguous());
                }
                self.combine(&mut result, compare_fields(a, b, self.comparison)?);
                Ok(())
            })?;
            rhs = Some(state);
            Ok(())
        })?;
        let rhs = match rhs {
            Some(s) => s,
            None => select(row, right, true, &mut |_, _| Ok(()))?,
        };
        if lhs.multi && rhs.multi || paired && (lhs.multi || rhs.multi) {
            return Err(ambiguous());
        }
        if !lhs.present && !rhs.present {
            return Ok(None);
        }
        Ok(Some(
            lhs.present
                && rhs.present
                && result
                && (!self.comparison.is_contains() || lhs.count > 0 && rhs.count > 0),
        ))
    }
}

fn ambiguous() -> Error {
    Error::InvalidPredicate(
        "multivalued field operands require a shared explicit [*] scope or fixed indexes",
    )
}

fn compare_fields(a: &dyn Record, b: &dyn Record, op: Comparison) -> Result<bool, Error> {
    let mut result = false;
    b.read(&mut |event| {
        let value = match event {
            Event::Null => BoundValue::Null,
            Event::Bool(v) => BoundValue::Bool(v),
            Event::Number(n) => BoundValue::Number(crate::model::NumberKey::parse(n)?),
            Event::Text(s) if op.is_contains() => BoundValue::Pattern(Pattern::new(s)),
            Event::Text(s) => BoundValue::Text(s),
            Event::Array | Event::Object if op == Comparison::Ne => {
                return a.read(&mut |event| {
                    result |= matches!(event, Event::Null);
                    Ok(())
                });
            }
            _ => return Ok(()),
        };
        result = selected_matches(a, op, &value, true)?;
        // Field inequality is symmetric when precisely one field is null.
        if op == Comparison::Ne && !matches!(value, BoundValue::Null) {
            a.read(&mut |e| {
                result |= matches!(e, Event::Null);
                Ok(())
            })?;
        }
        Ok(())
    })?;
    Ok(result)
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
type Visit<'a> = dyn FnMut(&dyn Record, usize) -> Result<(), Error> + 'a;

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
            let mut array = false;
            row.read(&mut |e| {
                match e {
                    Event::Array => {
                        array = true;
                        state.multi = true;
                    }
                    Event::Element(child) => {
                        state.count += 1;
                        emit(child, scope + 1)?;
                    }
                    _ => {}
                }
                Ok(())
            })?;
            if array {
                return Ok(());
            }
        }
        state.count += 1;
        return emit(row, scope);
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
