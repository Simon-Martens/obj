use super::{
    plan::Node,
    record_eval::{Collector, Validator},
    *,
};
use crate::{
    CancelToken, Error, Event, Record,
    model::ScalarKey,
    storage::{
        Slots,
        field::{FieldSegment, scalar_key_to_value, selected_slots},
        flat,
    },
};
use std::ops::{Bound::Unbounded, ControlFlow::Break};

/// The caller supplies the records on which the property is required.
pub(super) fn missing(segment: &FieldSegment, scope: &Slots) -> Slots {
    let Some(present) = &segment.present else {
        return Slots::default();
    };
    let mut missing = scope.clone();
    missing.subtract(present);
    missing
}

/// Evaluate distinct direct-plane values once. Scopes already exclude deleted and raw records.
pub(super) fn dictionary(
    segment: &FieldSegment,
    scope: &Slots,
    v: &mut Validator<'_>,
    id: usize,
    cancel: &CancelToken,
) -> Result<Slots, Error> {
    let mut failed = Slots::default();
    let store = segment.store.as_flat();
    if scope.is_empty() || store.len() == 0 {
        return Ok(failed);
    }
    if !segment.has_terminal_array && homogeneous_passes(store, &v.schema.nodes[id], v.options) {
        return Ok(failed);
    }
    for (index, (key, posting)) in store.raw_range((Unbounded, Unbounded)).enumerate() {
        cancel.check_stride(index)?;
        let mut direct = selected_slots(segment, &flat::decode_slots(posting), false);
        direct.intersect(scope);
        if direct.is_empty() {
            continue;
        }
        if key_fails(key, segment, v, id)? {
            failed.union(&direct);
        }
    }
    Ok(failed)
}

/// Type-only checks classify one representative per wire tag. All keys of a tag are contiguous.
pub(super) fn type_bitmap(
    segment: &FieldSegment,
    scope: &Slots,
    v: &mut Validator<'_>,
    id: usize,
    cancel: &CancelToken,
) -> Result<Slots, Error> {
    let store = segment.store.as_flat();
    if scope.is_empty() || homogeneous_passes(store, &v.schema.nodes[id], v.options) {
        return Ok(Slots::default());
    }
    let mut invalid = Slots::default();
    let mut start = 0;
    while start < store.len() as usize {
        cancel.check()?;
        let key = store.key_slice(start);
        let tag = key[0];
        let end = store.partition_point(|k| k[0] <= tag);
        debug_assert!(end > start);
        if key_fails(key, segment, v, id)? {
            for i in start..end {
                cancel.check_stride(i)?;
                let slots = flat::decode_slots(store.posting_slice(i));
                invalid.union(&slots.intersected_with(scope));
            }
        }
        start = end;
    }
    Ok(invalid)
}

fn homogeneous_passes(store: &flat::FlatFieldStore, node: &Node, options: &SchemaOptions) -> bool {
    use flat::*;
    let Some(low) = store.first_key_tag() else {
        return true;
    };
    if options.check_values && !node.temporal_bounds.is_empty() {
        return temporal_endpoints_pass(store, node);
    }
    let high = store.last_key_tag().unwrap();
    if options.check_values
        && (!node.enumeration.is_empty()
            || !node.bounds.is_empty()
            || node.multiple_of.is_some()
            || node.field.content.is_some()
            || node.field.string.is_some()
            || node.field.array.is_some())
    {
        return false;
    }
    match node.field.kind {
        SchemaType::Null => high == TAG_NULL,
        SchemaType::Bool => low == TAG_BOOL && high == low,
        SchemaType::Number => low == TAG_NUMBER && high == low,
        SchemaType::String => low == TAG_STRING && high == low,
        SchemaType::Date => low == TAG_DATE && high == low,
        SchemaType::Time => low == TAG_TIME && high == low,
        SchemaType::Datetime => low == TAG_DATETIME && high == low,
        SchemaType::Ip => low >= TAG_IP_V4 && high <= TAG_IP_V6,
        SchemaType::Object => low >= TAG_EMPTY_OBJECT && high <= TAG_NON_EMPTY_OBJECT,
        _ => false,
    }
}

/// A homogeneous typed segment is ordered by the same keys as the compiled interval.
fn temporal_endpoints_pass(store: &flat::FlatFieldStore, node: &Node) -> bool {
    use plan::TemporalKey;
    if !node.enumeration.is_empty() || node.field.string.is_some() || node.field.content.is_some() {
        return false;
    }
    let tag = match node.temporal_bounds[0].1 {
        TemporalKey::Date(_) => flat::TAG_DATE,
        TemporalKey::Time(_) => flat::TAG_TIME,
        TemporalKey::Datetime(_) => flat::TAG_DATETIME,
    };
    if store.first_key_tag() != Some(tag) || store.last_key_tag() != Some(tag) {
        return false;
    }
    [0, store.len() as usize - 1].into_iter().all(|index| {
        let key = match flat::decode_key(store.key_slice(index)) {
            ScalarKey::Date(d) => TemporalKey::Date(d),
            ScalarKey::Time(t) => TemporalKey::Time(t),
            ScalarKey::Datetime(dt) => TemporalKey::Datetime(dt),
            _ => unreachable!("homogeneous typed temporal dictionary"),
        };
        node.temporal_bounds
            .iter()
            .all(|(bound, limit)| bound.accepts(&key, limit))
    })
}

fn key_fails(
    key: &[u8],
    segment: &FieldSegment,
    v: &mut Validator<'_>,
    id: usize,
) -> Result<bool, Error> {
    let n = &v.schema.nodes[id];
    // Both integer classification and divisibility can read the normalized dictionary key.
    if key[0] == flat::TAG_NUMBER
        && matches!(n.field.kind, SchemaType::Number | SchemaType::Integer)
    {
        if n.field.kind == SchemaType::Integer && !flat::encoded_number_is_integer(key) {
            return Ok(true);
        }
        if n.enumeration.is_empty() && n.bounds.is_empty() {
            return Ok(v.options.check_values
                && n.multiple_of
                    .as_ref()
                    .is_some_and(|divisor| !flat::encoded_number_is_multiple_of(key, divisor)));
        }
    }
    let mut probe = Collector::new(v.options, true)?;
    check_key_into(&flat::decode_key(key), segment, v, id, &mut probe)?;
    Ok(!probe.result.valid)
}

pub(super) fn check_key_into(
    decoded: &ScalarKey,
    segment: &FieldSegment,
    v: &mut Validator<'_>,
    id: usize,
    out: &mut Collector,
) -> Result<(), Error> {
    let path = &mut v.schema.nodes[id].path.clone();
    let shape = match decoded {
        ScalarKey::NonEmptyObject | ScalarKey::EmptyObject => Some(Event::Object),
        ScalarKey::NonEmptyArray | ScalarKey::EmptyArray => Some(Event::Array),
        _ => None,
    };
    if let Some(shape) = shape {
        return v.check_event_into(shape, id, path, out);
    }
    scalar_key_to_value(decoded, &segment.relation_targets).read(&mut |e| {
        v.check_event_into(e, id, path, out)?;
        Ok(Break(()))
    })
}

#[cfg(test)]
#[path = "index_eval.test.rs"]
mod tests;
