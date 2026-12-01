//! Schema-free prototype comparisons over borrowed record occurrences.
use super::term::BoundValue;
use crate::{
    CaseSensitivity, Comparison, Error, Event, Literal, Operand, Path, PathStep, Quantifier, Record,
};
use std::ops::ControlFlow::{Break, Continue};

/// Ordered literal fragments of a substring pattern. Only unescaped % is special.
pub(crate) struct Pattern {
    parts: Vec<String>,
    case: CaseSensitivity,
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

    pub(super) fn matches(&self, text: &str, scratch: &mut String) -> bool {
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

/// One filter comparison, prepared once for all segments.
pub(crate) struct Predicate<'a> {
    pub(super) left_meta: Option<crate::MetadataField>,
    pub(super) right_meta: Option<crate::MetadataField>,
    pub(crate) path: &'a Path,
    pub(crate) comparison: Comparison,
    pub(crate) quantifier: Quantifier,
    right: Right<'a>,
}

impl<'a> Predicate<'a> {
    pub(super) fn new(
        target: &'a crate::Target,
        comparison: Comparison,
        quantifier: Quantifier,
        operand: &'a Operand<'_>,
    ) -> Result<Self, Error> {
        // Metadata values are scalar records selected at their root.
        static ROOT: Path = Path(Vec::new());
        let path = target.data().unwrap_or(&ROOT);
        let left_meta = target.metadata();
        let right_meta = match operand {
            Operand::Field(t) => t.metadata(),
            _ => None,
        };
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
                #[cfg(feature = "file-ingestion")]
                let bound = if left_meta.is_some_and(|field| field.is_timestamp())
                    && !matches!(lit, Literal::Null)
                {
                    if comparison.is_contains() {
                        return Err(Error::InvalidPredicate("contains requires a text field"));
                    }
                    BoundValue::Timestamp(super::timestamp::literal(lit)?)
                } else {
                    BoundValue::new(lit, comparison)?
                };
                #[cfg(not(feature = "file-ingestion"))]
                let bound = BoundValue::new(lit, comparison)?;
                Right::Literal(bound)
            }
            Operand::Field(right) => {
                let right = right.data().unwrap_or(&ROOT);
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
            left_meta,
            right_meta,
            path,
            comparison,
            quantifier,
            right,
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
                let flatten = !matches!(value, BoundValue::Container(_));
                select(row, &self.path.0, flatten, &mut |selected, header, _| {
                    let matched = match value {
                        BoundValue::Container(literal) => {
                            literal.equals(selected)? == (self.comparison == Comparison::Eq)
                        }
                        _ => event_matches(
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
        let state = select(row, &self.path.0[..shared], false, &mut |item, _, depth| {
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
        })?;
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
        let left_selection = select(row, left, true, &mut |left, left_header, left_scope| {
            let state = select(
                right_row,
                right,
                true,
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
        })?;
        let right_selection = match right_selection {
            Some(state) => state,
            None => select(right_row, right, true, &mut |_, _, _| Ok(()))?,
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
    folded: &mut String,
) -> Result<bool, Error> {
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
    folded: &mut String,
) -> Result<bool, Error> {
    if comparison == Comparison::Ne && matches!(left_header, Event::Null) {
        return Ok(!matches!(right_header, Event::Null));
    }
    let value = match right_header {
        Event::Null => BoundValue::Null,
        Event::Bool(value) => BoundValue::Bool(value),
        Event::Number(number) => BoundValue::Number(crate::model::NumberKey::parse(number)?),
        Event::Text(text) if comparison.is_contains() => {
            BoundValue::Pattern(Pattern::new(text, comparison.contains_case()))
        }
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
    event_matches(left_header, comparison, &value, folded)
}

/// Empty array selections are present, even though they emit no values.
/// A missing field or out-of-range index is absent.
#[derive(Default)]
struct Selection {
    present: bool,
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
    row.read(&mut |event| match event {
        Event::Element(child) if flatten && matches!(container, Some(Event::Array)) => {
            visit_leaf(child, scope + 1, false, state, emit)?;
            Ok(Continue(()))
        }
        Event::Array if flatten => {
            container = Some(Event::Array);
            state.multi = true;
            Ok(Continue(()))
        }
        Event::Array => {
            container = Some(Event::Array);
            Ok(Break(()))
        }
        Event::Object => {
            container = Some(Event::Object);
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
        && !(flatten && matches!(header, Event::Array))
    {
        state.count += 1;
        emit(row, Some(header), scope)?;
    }
    Ok(())
}
