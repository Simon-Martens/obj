use std::cmp::Ordering;

use serde_json::Value;

use crate::{PathStep, model::ScalarKey};

use super::{Error, Sort, SortDirection};

/// A matching ordinal and its one computed sort key.
struct Rank<'record> {
    ordinal: usize,
    key: Option<ScalarKey<'record>>,
}

pub(super) fn validate(sort: Option<&Sort>) -> Result<(), Error> {
    match sort {
        Some(sort) if sort.path.0.contains(&PathStep::Each) => Err(Error::WildcardSort),
        _ => Ok(()),
    }
}

pub(super) fn computed_order(
    records: &[Value],
    matches: impl Iterator<Item = usize>,
    sort: &Sort,
) -> Result<impl Iterator<Item = usize>, Error> {
    let mut ranks = matches
        .map(|ordinal| compute_rank(ordinal, &records[ordinal], sort))
        .collect::<Result<Vec<_>, _>>()?;
    ranks.sort_unstable_by(|left, right| {
        compare_keys(left.key.as_ref(), right.key.as_ref(), sort.direction)
            .then_with(|| left.ordinal.cmp(&right.ordinal))
    });
    Ok(ranks.into_iter().map(|rank| rank.ordinal))
}

fn compute_rank<'record>(
    ordinal: usize,
    record: &'record Value,
    sort: &Sort,
) -> Result<Rank<'record>, Error> {
    let key = match sort.path.select(record).next() {
        Some(Value::Array(_) | Value::Object(_)) => {
            return Err(Error::ContainerSortKey {
                ordinal: ordinal as u64,
            });
        }
        Some(value) => Some(ScalarKey::from_value(value)?),
        None => None,
    };
    Ok(Rank { ordinal, key })
}

fn compare_keys(
    left: Option<&ScalarKey<'_>>,
    right: Option<&ScalarKey<'_>>,
    direction: SortDirection,
) -> Ordering {
    match (left, right) {
        (Some(left), Some(right)) => match direction {
            SortDirection::Ascending => left.cmp(right),
            SortDirection::Descending => right.cmp(left),
        },
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}
