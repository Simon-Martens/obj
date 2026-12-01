use super::{Error, Sort, collation::CompiledSort};
use crate::{Event, PathStep, Record, Records, model::NumberKey};
use std::{cmp::Ordering, ops::ControlFlow::Continue};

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
    CollatedText(Box<str>),
    Domain(crate::model::ScalarKey),
}
impl Key {
    fn kind(&self) -> u8 {
        match self {
            Self::Null => 0,
            Self::Bool(_) => 1,
            Self::Number(_) => 2,
            Self::Text(_) | Self::CollatedText(_) => 3,
            Self::Domain(_) => 4,
        }
    }
}
/// A bounded sort key and its input-order tie breaker.
struct Rank {
    ordinal: usize,
    keys: Box<[Option<Key>]>,
}
const WINDOW_MAX: usize = 4096;

pub(super) fn validate(sorts: &[Sort]) -> Result<Vec<CompiledSort>, Error> {
    if sorts.iter().any(|sort| {
        sort.path
            .data()
            .is_some_and(|path| path.0.contains(&PathStep::Each))
    }) {
        return Err(Error::WildcardSort);
    }
    CompiledSort::compile_all(sorts)
}

pub(super) fn computed_order<R>(
    cancel: &crate::CancelToken,
    records: Records<'_, R>,
    matches: impl Iterator<Item = usize>,
    sorts: &[Sort],
    compiled: &[CompiledSort],
    types: &super::plan::FieldTypes,
    end: usize,
) -> Result<impl Iterator<Item = Result<usize, Error>>, Error> {
    assert!(end > 0 && !sorts.is_empty());
    let compare = |left: &Rank, right: &Rank| compare(left, right, records, sorts, compiled);
    let mut keys = matches.enumerate().map(|(i, ordinal)| {
        cancel.check_stride(i)?;
        let record = records.view(ordinal);
        let keys = sorts
            .iter()
            .map(|sort| {
                rank_key(
                    ordinal,
                    &record,
                    sort,
                    sort.path
                        .data()
                        .and_then(|p| types.get(p))
                        .copied()
                        .unwrap_or_default(),
                )
            })
            .collect::<Result<_, Error>>()?;
        Ok(Rank { ordinal, keys })
    });
    let mut ranks = if end <= WINDOW_MAX {
        top_ranks(cancel, &mut keys, end, &compare)?
    } else {
        // Repeated passes over all matches cost more than retaining their bounded keys.
        let mut ranks: Vec<_> = keys.collect::<Result<_, _>>()?;
        heapify(cancel, &mut ranks, &compare)?;
        ranks
    };
    assert!(end <= ranks.len());
    for last in (1..ranks.len()).rev() {
        cancel.check_stride(last)?;
        ranks.swap(0, last);
        sift_down(&mut ranks[..last], 0, &compare)?;
    }
    ranks.truncate(end);
    Ok(ranks.into_iter().map(|rank| Ok(rank.ordinal)))
}

fn rank_key(
    ordinal: usize,
    record: &dyn Record,
    sort: &Sort,
    ty: crate::FieldType,
) -> Result<Option<Key>, Error> {
    let mut key = None;
    sort.path
        .data()
        .expect("resident data path")
        .visit(record, |value| {
            value.read(&mut |v| {
                key = Some(match v {
                    Event::Null => Key::Null,
                    Event::Bool(b) => Key::Bool(b),
                    Event::Number(n) => Key::Number(NumberKey::parse(n)?),
                    e if let Some(key) = e.domain_key() => Key::Domain(key),
                    Event::Text(s)
                        if let Some(key) = ty.parse_event(s).and_then(|e| e.domain_key()) =>
                    {
                        Key::Domain(key)
                    }
                    Event::Text(s) if sort.collation.is_some() => Key::CollatedText(s.into()),
                    Event::Text(s) => Key::Text(Prefix::new(s)),
                    _ => {
                        return Err(Error::ContainerSortKey {
                            ordinal: ordinal as u64,
                        });
                    }
                });
                Ok(Continue(()))
            })
        })?;
    Ok(key)
}

fn text(
    record: &dyn Record,
    sort: &Sort,
    mut emit: impl FnMut(&str) -> Result<(), Error>,
) -> Result<(), Error> {
    sort.path
        .data()
        .expect("resident data path")
        .visit(record, |v| {
            v.read(&mut |e| match e {
                Event::Text(text) => {
                    emit(text)?;
                    Ok(Continue(()))
                }
                _ => Err(Error::Reader("inconsistent sort key".into())),
            })
        })
}

fn compare<R>(
    a: &Rank,
    b: &Rank,
    records: Records<'_, R>,
    sorts: &[Sort],
    compiled: &[CompiledSort],
) -> Result<Ordering, Error> {
    assert_eq!(a.keys.len(), sorts.len());
    assert_eq!(b.keys.len(), sorts.len());
    assert_eq!(compiled.len(), sorts.len());
    for (((left, right), sort), cmp) in a.keys.iter().zip(&b.keys).zip(sorts).zip(compiled) {
        let order = match (left, right) {
            (None, Some(_)) => return Ok(Ordering::Greater),
            (Some(_), None) => return Ok(Ordering::Less),
            (None, None) => continue,
            (Some(Key::Domain(x)), Some(Key::Domain(y))) => x.cmp(y),
            (Some(Key::Bool(x)), Some(Key::Bool(y))) => x.cmp(y),
            (Some(Key::Number(x)), Some(Key::Number(y))) => x.cmp(y),
            (Some(Key::CollatedText(x)), Some(Key::CollatedText(y))) => {
                cmp.collation.as_ref().expect("collated key").compare(x, y)
            }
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
        let directed = cmp.direct(order);
        if !directed.is_eq() {
            return Ok(directed);
        }
    }
    Ok(a.ordinal.cmp(&b.ordinal))
}

/// Retain the smallest page prefix in a max heap while validating every key.
fn top_ranks(
    cancel: &crate::CancelToken,
    keys: &mut impl Iterator<Item = Result<Rank, Error>>,
    end: usize,
    compare: &impl Fn(&Rank, &Rank) -> Result<Ordering, Error>,
) -> Result<Vec<Rank>, Error> {
    assert!((1..=WINDOW_MAX).contains(&end));
    let mut ranks = Vec::with_capacity(end);
    for item in keys.take(end) {
        ranks.push(item?);
    }
    assert_eq!(ranks.len(), end);
    heapify(cancel, &mut ranks, compare)?;
    for item in keys {
        let item = item?;
        if compare(&item, &ranks[0])?.is_lt() {
            ranks[0] = item;
            sift_down(&mut ranks, 0, compare)?;
        }
    }
    Ok(ranks)
}

fn heapify(
    cancel: &crate::CancelToken,
    ranks: &mut [Rank],
    compare: &impl Fn(&Rank, &Rank) -> Result<Ordering, Error>,
) -> Result<(), Error> {
    for root in (0..ranks.len() / 2).rev() {
        cancel.check_stride(root)?;
        sift_down(ranks, root, compare)?;
    }
    Ok(())
}

fn sift_down(
    heap: &mut [Rank],
    mut parent: usize,
    compare: &impl Fn(&Rank, &Rank) -> Result<Ordering, Error>,
) -> Result<(), Error> {
    while parent * 2 + 1 < heap.len() {
        let mut child = parent * 2 + 1;
        if child + 1 < heap.len() && compare(&heap[child + 1], &heap[child])?.is_gt() {
            child += 1;
        }
        if !compare(&heap[child], &heap[parent])?.is_gt() {
            break;
        }
        heap.swap(parent, child);
        parent = child;
    }
    Ok(())
}
