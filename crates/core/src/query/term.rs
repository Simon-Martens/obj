use std::cmp::Ordering;

use crate::{Event, Literal, Record};

use crate::{Path, model::NumberKey};

use super::{Comparison, Error, Term, text::Needle};

/// The logical value of a query literal. Decimal comparisons share the same
/// normalization for in-memory scans and backend preparation.
pub(crate) enum BoundValue<'a> {
    Null,
    Bool(bool),
    Number(NumberKey),
    Text(&'a str),
    Pattern(super::predicate::Pattern),
    Container(&'a Literal<'a>),
}

/// A predicate validated once, with its literal prepared for repeated comparison.
pub(crate) enum BoundTerm<'query> {
    Compare {
        path: &'query Path,
        comparison: Comparison,
        value: BoundValue<'query>,
    },
    Predicate(super::predicate::Predicate<'query>),
    Fts(Needle<'query>),
}

impl<'query> BoundTerm<'query> {
    pub(crate) fn bind(term: &'query Term) -> Result<Self, Error> {
        Ok(match term {
            Term::Compare {
                path,
                comparison,
                literal,
            } => {
                if comparison.is_range()
                    && !matches!(literal, Literal::Number(_) | Literal::String(_))
                {
                    return Err(Error::InvalidRangeLiteral);
                }
                let value = BoundValue::new(literal, *comparison)?;
                Self::Compare {
                    path,
                    comparison: *comparison,
                    value,
                }
            }
            Term::And(_) | Term::Or(_) | Term::Not(_) => unreachable!("planner binds leaves"),
            Term::Predicate {
                path,
                comparison,
                quantifier,
                operand,
            } => Self::Predicate(super::predicate::Predicate::new(
                path,
                *comparison,
                *quantifier,
                operand,
            )?),
            Term::Fts { needle, case } => Self::Fts(Needle::new(needle, *case)?),
        })
    }

    pub(crate) fn matches(&self, record: &dyn Record, folded: &mut String) -> Result<bool, Error> {
        match self {
            Self::Compare {
                path,
                comparison,
                value,
            } => {
                let mut found = false;
                path.visit(record, |selected| {
                    if !found {
                        found = selected_matches(selected, *comparison, value, false)?;
                    }
                    Ok(())
                })?;
                Ok(found)
            }
            Self::Predicate(p) => p.matches(record),
            Self::Fts(needle) => needle.matches(record, folded),
        }
    }
}

impl<'a> BoundValue<'a> {
    pub(super) fn new(literal: &'a Literal<'_>, comparison: Comparison) -> Result<Self, Error> {
        if comparison.is_contains() {
            if let Literal::String(s) = literal {
                return Ok(Self::Pattern(super::predicate::Pattern::new(s)));
            }
            return Err(Error::InvalidPredicate(
                "contains requires a string operand",
            ));
        }
        Ok(match literal {
            Literal::Null => BoundValue::Null,
            Literal::Bool(b) => BoundValue::Bool(*b),
            Literal::Number(n) => BoundValue::Number(NumberKey::parse(n)?),
            Literal::String(s) => BoundValue::Text(s),
            Literal::Array(_) | Literal::Object(_) => {
                literal.validate(0)?;
                BoundValue::Container(literal)
            }
        })
    }
}

impl Comparison {
    pub(crate) fn is_contains(self) -> bool {
        matches!(self, Self::Contains | Self::NotContains)
    }

    pub(crate) fn is_range(self) -> bool {
        matches!(self, Self::Lt | Self::Le | Self::Gt | Self::Ge)
    }

    pub(super) fn matches_order(self, order: Ordering) -> bool {
        match self {
            Self::Eq => order.is_eq(),
            Self::Ne => order.is_ne(),
            Self::Lt => order.is_lt(),
            Self::Le => order.is_le(),
            Self::Gt => order.is_gt(),
            Self::Ge => order.is_ge(),
            _ => unreachable!("contains uses pattern matching"),
        }
    }
}

pub(super) fn selected_matches(
    selected: &dyn Record,
    comparison: Comparison,
    value: &BoundValue<'_>,
    prototype: bool,
) -> Result<bool, Error> {
    if let BoundValue::Container(literal) = value {
        return Ok(literal.equals(selected)? == (comparison == Comparison::Eq));
    }
    let mut result =
        comparison == Comparison::Ne && (!prototype || matches!(value, BoundValue::Null));
    selected.read(&mut |event| {
        let order = match (event, value) {
            (Event::Text(text), BoundValue::Pattern(pattern)) => {
                result = pattern.matches(text) == (comparison == Comparison::Contains);
                return Ok(());
            }
            (Event::Number(n), BoundValue::Number(right)) => NumberKey::parse(n)?.cmp(right),
            (Event::Text(s), BoundValue::Text(right)) => s.cmp(right),
            (Event::Null, BoundValue::Null) if !comparison.is_range() => Ordering::Equal,
            (Event::Bool(left), BoundValue::Bool(right)) => left.cmp(right),
            _ => return Ok(()),
        };
        if !comparison.is_contains() {
            result = comparison.matches_order(order);
        }
        Ok(())
    })?;
    Ok(result)
}
