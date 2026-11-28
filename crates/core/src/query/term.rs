use std::cmp::Ordering;

use crate::{Event, Literal, Record};

use crate::{
    Path,
    model::{NumberKey, ScalarKey},
};

use super::{Comparison, Error, Term, text::Needle};

/// A predicate validated once, with its literal prepared for repeated comparison.
pub(crate) enum BoundTerm<'query> {
    Compare {
        path: &'query Path,
        comparison: Comparison,
        literal: &'query Literal<'query>,
        key: ScalarKey,
    },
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
                let key = ScalarKey::from_value(literal)?;
                if comparison.is_range() {
                    match key {
                        ScalarKey::Number(_) | ScalarKey::String(_) => {}
                        _ => return Err(Error::InvalidRangeLiteral),
                    }
                }
                if matches!(key, ScalarKey::NonEmptyArray | ScalarKey::NonEmptyObject) {
                    literal.validate(0)?;
                }
                Self::Compare {
                    path,
                    comparison: *comparison,
                    literal,
                    key,
                }
            }
            Term::Fts { needle, case } => Self::Fts(Needle::new(needle, *case)?),
        })
    }

    pub(crate) fn matches(&self, record: &dyn Record, folded: &mut String) -> Result<bool, Error> {
        match self {
            Self::Compare {
                path,
                comparison,
                literal,
                key,
            } => {
                let mut found = false;
                path.visit(record, |value| {
                    if !found {
                        found = selected_matches(value, *comparison, literal, key)?;
                    }
                    Ok(())
                })?;
                Ok(found)
            }
            Self::Fts(needle) => needle.matches(record, folded),
        }
    }
}

impl Comparison {
    pub(crate) fn is_range(self) -> bool {
        matches!(self, Self::Lt | Self::Le | Self::Gt | Self::Ge)
    }

    fn matches_order(self, order: Ordering) -> bool {
        match self {
            Self::Eq => order.is_eq(),
            Self::Ne => order.is_ne(),
            Self::Lt => order.is_lt(),
            Self::Le => order.is_le(),
            Self::Gt => order.is_gt(),
            Self::Ge => order.is_ge(),
        }
    }
}

fn selected_matches(
    selected: &dyn Record,
    comparison: Comparison,
    literal: &Literal,
    key: &ScalarKey,
) -> Result<bool, Error> {
    if matches!(
        key,
        ScalarKey::NonEmptyObject
            | ScalarKey::NonEmptyArray
            | ScalarKey::EmptyArray
            | ScalarKey::EmptyObject
    ) {
        return Ok(literal.equals(selected)? == (comparison == Comparison::Eq));
    }
    let mut result = comparison == Comparison::Ne;
    selected.read(&mut |event| {
        let order = match (event, key) {
            (Event::Number(n), ScalarKey::Number(right)) => NumberKey::parse(n)?.cmp(right),
            (Event::Text(s), ScalarKey::String(right)) => s.cmp(right),
            (Event::Null, ScalarKey::Null) => Ordering::Equal,
            (Event::Bool(left), ScalarKey::Bool(right)) => left.cmp(right),
            _ => return Ok(()),
        };
        result = comparison.matches_order(order);
        Ok(())
    })?;
    Ok(result)
}
