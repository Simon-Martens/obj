use std::cmp::Ordering;

use serde_json::Value;

use crate::{PathStep, model::NumberKey};

use super::{Error, Sort, SortDirection};

/// A matching ordinal and its one computed sort key.
struct Rank<'record> {
    ordinal: usize,
    key: Option<Key<'record>>,
}

/// Present scalar sort order mirrors ScalarKey. Text borrows resident bytes.
#[derive(Eq, PartialEq, Ord, PartialOrd)]
enum Key<'record> {
    Null,
    Bool(bool),
    Number(NumberKey),
    String(&'record str),
}

const WINDOW_MAX: usize = 4096;

pub(super) fn validate(sort: Option<&Sort>) -> Result<(), Error> {
    match sort {
        Some(sort) if sort.path.0.contains(&PathStep::Each) => Err(Error::WildcardSort),
        _ => Ok(()),
    }
}

/// Select successive windows in total order. Large pages trade repeat passes
/// over resident matches for a fixed upper bound on temporary sort keys.
pub(super) fn computed_order<'a, I: Iterator<Item = usize> + 'a>(
    records: &'a [Value],
    matches: impl Fn() -> I + 'a,
    sort: &'a Sort,
    mut remaining: usize,
) -> Result<impl Iterator<Item = Result<usize, Error>> + 'a, Error> {
    let mut ranks = Vec::new();
    // Validate every matched key before invoking the first callback, even for an empty page.
    fill_window(
        &mut ranks,
        None,
        remaining.min(WINDOW_MAX),
        records,
        matches(),
        sort,
    )?;
    let mut after = None;
    Ok(std::iter::from_fn(move || {
        if remaining == 0 {
            return None;
        }
        if ranks.is_empty()
            && let Err(error) = fill_window(
                &mut ranks,
                after.as_ref(),
                remaining.min(WINDOW_MAX),
                records,
                matches(),
                sort,
            )
        {
            remaining = 0;
            return Some(Err(error));
        }
        let rank = ranks.pop().expect("remaining ordinals have a next rank");
        let ordinal = rank.ordinal;
        if ranks.is_empty() {
            after = Some(rank);
        }
        remaining -= 1;
        Some(Ok(ordinal))
    }))
}

/// Retain the next smallest ranks in two window-sized batches. The final
/// descending order lets the caller pop the next ordinal in constant time.
fn fill_window<'a>(
    ranks: &mut Vec<Rank<'a>>,
    after: Option<&Rank<'a>>,
    size: usize,
    records: &'a [Value],
    matches: impl Iterator<Item = usize>,
    sort: &Sort,
) -> Result<(), Error> {
    assert!(ranks.is_empty());
    assert!(size <= WINDOW_MAX);
    for ordinal in matches {
        let rank = compute_rank(ordinal, &records[ordinal], sort)?;
        if size == 0 || after.is_some_and(|last| rank.compare(last, sort.direction).is_le()) {
            continue;
        }
        ranks.push(rank);
        if ranks.len() == 2 * size {
            ranks.select_nth_unstable_by(size, |a, b| a.compare(b, sort.direction));
            ranks.truncate(size);
        }
    }
    ranks.sort_unstable_by(|a, b| b.compare(a, sort.direction));
    let excess = ranks.len().saturating_sub(size);
    ranks.drain(..excess);
    Ok(())
}

impl Rank<'_> {
    fn compare(&self, other: &Self, direction: SortDirection) -> Ordering {
        compare_keys(self.key.as_ref(), other.key.as_ref(), direction)
            .then_with(|| self.ordinal.cmp(&other.ordinal))
    }
}

fn compute_rank<'a>(ordinal: usize, record: &'a Value, sort: &Sort) -> Result<Rank<'a>, Error> {
    let key = match sort.path.select(record).next() {
        Some(Value::Array(_) | Value::Object(_)) => {
            return Err(Error::ContainerSortKey {
                ordinal: ordinal as u64,
            });
        }
        Some(Value::Null) => Some(Key::Null),
        Some(Value::Bool(value)) => Some(Key::Bool(*value)),
        Some(Value::Number(value)) => Some(Key::Number(NumberKey::from_number(value)?)),
        Some(Value::String(value)) => Some(Key::String(value)),
        None => None,
    };
    Ok(Rank { ordinal, key })
}

fn compare_keys(
    left: Option<&Key<'_>>,
    right: Option<&Key<'_>>,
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
