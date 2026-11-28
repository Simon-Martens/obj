use std::cmp::Ordering;

use serde_json::Value;

use crate::{
    Path,
    model::{NumberKey, ScalarKey, tree},
};

use super::{Comparison, Error, Term, text::Needle};

/// A predicate validated once, with its literal prepared for repeated comparison.
pub(crate) enum BoundTerm<'query> {
    Compare {
        path: &'query Path,
        comparison: Comparison,
        literal: &'query Value,
        key: ScalarKey<'query>,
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
                    validate_numbers(literal)?;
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

    pub(crate) fn matches(&self, record: &Value, folded: &mut String) -> Result<bool, Error> {
        match self {
            Self::Compare {
                path,
                comparison,
                literal,
                key,
            } => {
                for selected in path.select(record) {
                    if selected_matches(selected, *comparison, literal, key)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Self::Fts(needle) => Ok(needle.matches(record, folded)),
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
    selected: &Value,
    comparison: Comparison,
    literal: &Value,
    key: &ScalarKey<'_>,
) -> Result<bool, Error> {
    let order = match (selected, key) {
        (Value::Number(left), ScalarKey::Number(right)) => NumberKey::from_number(left)?.cmp(right),
        (Value::String(left), ScalarKey::String(right)) => left.as_str().cmp(right),
        _ if comparison.is_range() => return Ok(false),
        _ => {
            let selected_key = ScalarKey::from_value(selected)?;
            if &selected_key != key {
                return Ok(comparison == Comparison::Ne);
            }
            if matches!(key, ScalarKey::NonEmptyArray | ScalarKey::NonEmptyObject) {
                return Ok(tree::equal(selected, literal)? == (comparison == Comparison::Eq));
            }
            Ordering::Equal
        }
    };
    Ok(comparison.matches_order(order))
}

fn validate_numbers(literal: &Value) -> Result<(), Error> {
    for value in tree::Values::new(literal) {
        if let Value::Number(number) = value {
            NumberKey::from_number(number)?;
        }
    }
    Ok(())
}
