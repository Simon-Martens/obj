use super::{Error, Sort, SortDirection};
use crate::{Event, PathStep, Record, Records, model::NumberKey};
use std::cmp::Ordering;

/// Only a fixed text prefix is retained. Equal long prefixes are compared by
/// visiting both original records while their text spans are live.
struct Prefix {
    bytes: [u8; 32],
    len: usize,
}
impl Prefix {
    fn new(s: &str) -> Self {
        let mut bytes = [0; 32];
        let n = s.len().min(bytes.len());
        bytes[..n].copy_from_slice(&s.as_bytes()[..n]);
        Self {
            bytes,
            len: s.len(),
        }
    }
    fn prefix(&self) -> &[u8] {
        &self.bytes[..self.len.min(self.bytes.len())]
    }
}
/// Present scalar kinds follow the field dictionary order.
enum Key {
    Null,
    Bool(bool),
    Number(NumberKey),
    Text(Prefix),
}
impl Key {
    fn kind(&self) -> u8 {
        match self {
            Self::Null => 0,
            Self::Bool(_) => 1,
            Self::Number(_) => 2,
            Self::Text(_) => 3,
        }
    }
}
/// A bounded sort key and its input-order tie breaker.
struct Rank {
    ordinal: usize,
    key: Option<Key>,
}
const WINDOW_MAX: usize = 4096;

pub(super) fn validate(sort: Option<&Sort>) -> Result<(), Error> {
    match sort {
        Some(sort) if sort.path.0.contains(&PathStep::Each) => Err(Error::WildcardSort),
        _ => Ok(()),
    }
}

pub(super) fn computed_order<'a, R, I: Iterator<Item = usize> + 'a>(
    records: Records<'a, R>,
    matches: impl Fn() -> I + 'a,
    sort: &'a Sort,
    mut remaining: usize,
) -> Result<impl Iterator<Item = Result<usize, Error>> + 'a, Error> {
    let mut ranks = Vec::new();
    let fill = move |ranks: &mut Vec<Rank>, after: Option<&Rank>, size| {
        fill_window(ranks, after, size, records, matches(), sort)
    };
    fill(&mut ranks, None, remaining.min(WINDOW_MAX))?;
    let mut after = None;
    Ok(std::iter::from_fn(move || {
        if remaining == 0 {
            return None;
        }
        if ranks.is_empty()
            && let Err(e) = fill(&mut ranks, after.as_ref(), remaining.min(WINDOW_MAX))
        {
            remaining = 0;
            return Some(Err(e));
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

fn rank(ordinal: usize, record: &dyn Record, sort: &Sort) -> Result<Rank, Error> {
    let mut key = None;
    sort.path.visit(record, |value| {
        value.read(&mut |v| {
            key = Some(match v {
                Event::Null => Key::Null,
                Event::Bool(b) => Key::Bool(b),
                Event::Number(n) => Key::Number(NumberKey::parse(n)?),
                Event::Text(s) => Key::Text(Prefix::new(s)),
                _ => {
                    return Err(Error::ContainerSortKey {
                        ordinal: ordinal as u64,
                    });
                }
            });
            Ok(())
        })
    })?;
    Ok(Rank { ordinal, key })
}

fn text(
    record: &dyn Record,
    sort: &Sort,
    mut emit: impl FnMut(&str) -> Result<(), Error>,
) -> Result<(), Error> {
    sort.path.visit(record, |v| {
        v.read(&mut |e| match e {
            Event::Text(s) => emit(s),
            _ => Err(Error::Reader("inconsistent sort key".into())),
        })
    })
}
fn compare<R>(a: &Rank, b: &Rank, records: Records<'_, R>, sort: &Sort) -> Result<Ordering, Error> {
    let order = match (&a.key, &b.key) {
        (None, Some(_)) => return Ok(Ordering::Greater),
        (Some(_), None) => return Ok(Ordering::Less),
        (None, None) => Ordering::Equal,
        (Some(Key::Bool(x)), Some(Key::Bool(y))) => x.cmp(y),
        (Some(Key::Number(x)), Some(Key::Number(y))) => x.cmp(y),
        (Some(Key::Text(x)), Some(Key::Text(y))) => {
            let mut order = x.prefix().cmp(y.prefix());
            if order.is_eq() {
                if x.len.min(y.len) <= x.bytes.len() {
                    order = x.len.cmp(&y.len);
                } else {
                    text(&records.view(a.ordinal), sort, |left| {
                        text(&records.view(b.ordinal), sort, |right| {
                            order = left.cmp(right);
                            Ok(())
                        })
                    })?;
                }
            }
            order
        }
        (Some(x), Some(y)) => x.kind().cmp(&y.kind()),
    };
    let directed = match sort.direction {
        SortDirection::Ascending => order,
        SortDirection::Descending => order.reverse(),
    };
    Ok(directed.then_with(|| a.ordinal.cmp(&b.ordinal)))
}

/// Keep the next window in a max heap so comparing reader-provided keys can fail.
fn fill_window<R>(
    ranks: &mut Vec<Rank>,
    after: Option<&Rank>,
    size: usize,
    records: Records<'_, R>,
    matches: impl Iterator<Item = usize>,
    sort: &Sort,
) -> Result<(), Error> {
    assert!(ranks.is_empty());
    assert!(size <= WINDOW_MAX);
    let cmp = |a: &Rank, b: &Rank| compare(a, b, records, sort);
    for ordinal in matches {
        let item = rank(ordinal, &records.view(ordinal), sort)?;
        if size == 0 {
            continue;
        }
        if let Some(last) = after
            && !cmp(&item, last)?.is_gt()
        {
            continue;
        }
        if ranks.len() < size {
            ranks.push(item);
            let mut i = ranks.len() - 1;
            while i > 0 {
                let parent = (i - 1) / 2;
                if !cmp(&ranks[i], &ranks[parent])?.is_gt() {
                    break;
                }
                ranks.swap(i, parent);
                i = parent;
            }
        } else if cmp(&item, &ranks[0])?.is_lt() {
            ranks[0] = item;
            sift_down(ranks, &cmp)?;
        }
    }
    for end in (1..ranks.len()).rev() {
        ranks.swap(0, end);
        sift_down(&mut ranks[..end], &cmp)?;
    }
    ranks.reverse();
    Ok(())
}
fn sift_down(
    heap: &mut [Rank],
    cmp: &impl Fn(&Rank, &Rank) -> Result<Ordering, Error>,
) -> Result<(), Error> {
    let mut parent = 0;
    while parent * 2 + 1 < heap.len() {
        let mut child = parent * 2 + 1;
        if child + 1 < heap.len() && cmp(&heap[child + 1], &heap[child])?.is_gt() {
            child += 1;
        }
        if !cmp(&heap[child], &heap[parent])?.is_gt() {
            break;
        }
        heap.swap(parent, child);
        parent = child;
    }
    Ok(())
}
