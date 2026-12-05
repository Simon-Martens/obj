use super::plan::EnumKey;
use crate::{
    CancelToken, Error,
    model::ScalarKey,
    storage::{Slots, field::FieldIndex, flat},
};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap},
};

/// Duplicate counts by canonical value. Only duplicated indexed keys survive the merge.
#[derive(Default)]
pub(super) struct Counts(pub BTreeMap<EnumKey, u64>);

pub(super) fn canonical(
    k: ScalarKey,
    targets: &crate::storage::relations::RelationTargets,
    strict: bool,
) -> Option<EnumKey> {
    match k {
        ScalarKey::Relation { target, id } => {
            Some(EnumKey::Relation(targets.name(target).into(), id))
        }
        ScalarKey::Null => None,
        k if k.is_container() => None,
        k => Some(EnumKey::Scalar(if strict { k } else { k.into_sort_key() })),
    }
}

/// Each tag and local relation target forms a run sorted by canonical value.
pub(super) fn duplicates(
    field: &FieldIndex,
    scope: &[Slots],
    strict: bool,
    cancel: &CancelToken,
) -> Result<Counts, Error> {
    if let [seg] = field.segments()
        && (strict || seg.domain_flags & crate::storage::field::DOMAIN_TEXT_TYPED == 0)
    {
        return single_segment(seg, &scope[0], strict, cancel);
    }
    let mut heap = BinaryHeap::new();
    for (segment, s) in field.segments().iter().enumerate() {
        if scope[segment].is_empty() {
            continue;
        }
        let store = s.store.as_flat();
        let mut start = 0;
        while start < store.len() as usize {
            cancel.check()?;
            let first = store.key_slice(start);
            let prefix = if first[0] == flat::TAG_RELATION {
                flat::RELATION_HEADER_BYTES
            } else {
                1
            };
            let mut end = store.len() as usize;
            let mut lo = start + 1;
            while lo < end {
                let mid = lo + (end - lo) / 2;
                if store.key_slice(mid).starts_with(&first[..prefix]) {
                    lo = mid + 1;
                } else {
                    end = mid;
                }
            }
            if let Some(key) = canonical(flat::decode_key(first), &s.relation_targets, strict) {
                heap.push(Reverse((key, segment, start, end)));
            }
            start = end;
        }
    }
    let mut counts = Counts::default();
    let mut total = 0;
    let mut step = 0;
    while let Some(Reverse((key, segment, pos, end))) = heap.pop() {
        cancel.check_stride(step)?;
        step += 1;
        let s = &field.segments()[segment];
        let store = s.store.as_flat();
        total += flat::decode_slots(store.posting_slice(pos)).intersect_len(&scope[segment]);
        if pos + 1 < end {
            let next = canonical(
                flat::decode_key(store.key_slice(pos + 1)),
                &s.relation_targets,
                strict,
            )
            .expect("scalar dictionary run");
            heap.push(Reverse((next, segment, pos + 1, end)));
        }
        if heap.peek().is_none_or(|Reverse((next, ..))| *next != key) {
            if total > 1 {
                counts.0.insert(key, total);
            }
            total = 0;
        }
    }
    Ok(counts)
}

fn single_segment(
    seg: &crate::storage::field::FieldSegment,
    scope: &Slots,
    strict: bool,
    cancel: &CancelToken,
) -> Result<Counts, Error> {
    let mut counts = Counts::default();
    let store = seg.store.as_flat();
    for i in 0..store.len() as usize {
        cancel.check_stride(i)?;
        let posting = store.posting_slice(i);
        if posting[0] == flat::POSTING_ONE {
            continue;
        }
        let n = flat::decode_slots(posting).intersect_len(scope);
        if n > 1
            && let Some(k) = canonical(
                flat::decode_key(store.key_slice(i)),
                &seg.relation_targets,
                strict,
            )
        {
            counts.0.insert(k, n);
        }
    }
    Ok(counts)
}

/// Process each distinct string once per segment. Only postings in the selected scope contribute.
fn visit_hosts(
    seg: &crate::storage::field::FieldSegment,
    scope: &Slots,
    cancel: &CancelToken,
    mut emit: impl FnMut(&crate::Literal<'_>, &Slots) -> Result<(), Error>,
) -> Result<(), Error> {
    use flat::*;
    if scope.is_empty() {
        return Ok(());
    }
    debug_assert!(!seg.has_terminal_array);
    let store = seg.store.as_flat();
    for i in 0..store.len() as usize {
        cancel.check_stride(i)?;
        let key = store.key_slice(i);
        if !matches!(
            key[0],
            TAG_STRING | TAG_ID | TAG_URL | TAG_EMAIL | TAG_FILE | TAG_DIRECTORY
        ) {
            continue;
        }
        let direct = decode_slots(store.posting_slice(i)).intersected_with(scope);
        if !direct.is_empty() {
            let text = std::str::from_utf8(&key[1..]).expect("string dictionary key is UTF-8");
            emit(&crate::Literal::String(text.into()), &direct)?;
        }
    }
    Ok(())
}

pub(super) fn content_duplicates(
    field: &FieldIndex,
    scope: &[Slots],
    steps: &[super::plan::ExtractStep],
    strict: bool,
    cancel: &CancelToken,
) -> Result<Counts, Error> {
    let mut counts = Counts::default();
    for (seg, scope) in field.segments().iter().zip(scope) {
        visit_hosts(seg, scope, cancel, |host, direct| {
            let _ = super::extract::visit(
                host,
                steps,
                strict,
                &mut crate::Path::root(),
                &mut |_, key| {
                    *counts.0.entry(key).or_default() += direct.len();
                    std::ops::ControlFlow::Continue(())
                },
            )?;
            Ok(())
        })?;
    }
    counts.0.retain(|_, n| *n > 1);
    Ok(counts)
}

pub(super) fn content_duplicate_slots(
    seg: &crate::storage::field::FieldSegment,
    scope: &Slots,
    steps: &[super::plan::ExtractStep],
    counts: &Counts,
    strict: bool,
    cancel: &CancelToken,
) -> Result<Slots, Error> {
    use std::ops::ControlFlow::{Break, Continue};
    let mut bad = Slots::default();
    if counts.0.is_empty() {
        return Ok(bad);
    }
    visit_hosts(seg, scope, cancel, |host, direct| {
        let collision = super::extract::visit(
            host,
            steps,
            strict,
            &mut crate::Path::root(),
            &mut |_, key| {
                if counts.0.contains_key(&key) {
                    Break(())
                } else {
                    Continue(())
                }
            },
        )?;
        if collision.is_break() {
            bad.union(direct);
        }
        Ok(())
    })?;
    Ok(bad)
}
