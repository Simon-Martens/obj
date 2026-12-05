use super::{
    plan::Node,
    scalar::{RelationLookup, check_event},
    syntax::FsStatCache,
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
    node: &Node,
    options: &SchemaOptions,
    fs: &mut FsStatCache,
    relations: Option<&dyn RelationLookup>,
    cancel: &CancelToken,
) -> Result<Slots, Error> {
    let mut failed = Slots::default();
    let store = segment.store.as_flat();
    if scope.is_empty() || store.len() == 0 {
        return Ok(failed);
    }
    if !segment.has_terminal_array && homogeneous_passes(store, node, options) {
        return Ok(failed);
    }
    for (index, (key, posting)) in store.raw_range((Unbounded, Unbounded)).enumerate() {
        cancel.check_stride(index)?;
        let mut direct = selected_slots(segment, &flat::decode_slots(posting), false);
        direct.intersect(scope);
        if direct.is_empty() {
            continue;
        }
        if key_failure(key, segment, node, options, fs, relations)?.is_some() {
            failed.union(&direct);
        }
    }
    Ok(failed)
}

/// Type-only checks classify one representative per wire tag. All keys of a tag are contiguous.
pub(super) fn type_bitmap(
    segment: &FieldSegment,
    scope: &Slots,
    node: &Node,
    options: &SchemaOptions,
    cancel: &CancelToken,
) -> Result<Slots, Error> {
    let store = segment.store.as_flat();
    if scope.is_empty() || homogeneous_passes(store, node, options) {
        return Ok(Slots::default());
    }
    let mut invalid = Slots::default();
    let mut fs = FsStatCache::default();
    let mut start = 0;
    while start < store.len() as usize {
        cancel.check()?;
        let key = store.key_slice(start);
        let tag = key[0];
        let end = store.partition_point(|k| k[0] <= tag);
        debug_assert!(end > start);
        if key_failure(key, segment, node, options, &mut fs, None)?.is_some() {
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
    let high = store.last_key_tag().unwrap();
    if options.check_values
        && (!node.enumeration.is_empty()
            || !node.bounds.is_empty()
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

pub(super) fn key_failure(
    key: &[u8],
    segment: &FieldSegment,
    node: &Node,
    options: &SchemaOptions,
    fs: &mut FsStatCache,
    relations: Option<&dyn RelationLookup>,
) -> Result<Option<ViolationKind>, Error> {
    if node.field.kind == SchemaType::Integer
        && key[0] == flat::TAG_NUMBER
        && !flat::encoded_number_is_integer(key)
    {
        return Ok(Some(ViolationKind::WrongType {
            expected: "integer".into(),
            actual: ActualType::Number,
        }));
    }
    let decoded = flat::decode_key(key);
    let shape = match decoded {
        ScalarKey::NonEmptyObject | ScalarKey::EmptyObject => Some(Event::Object),
        ScalarKey::NonEmptyArray | ScalarKey::EmptyArray => Some(Event::Array),
        _ => None,
    };
    if let Some(shape) = shape {
        let failure = check_event(shape, node, options, fs, relations)?;
        return Ok(failure);
    }
    let mut failure = None;
    scalar_key_to_value(&decoded, &segment.relation_targets).read(&mut |e| {
        failure = check_event(e, node, options, fs, relations)?;
        Ok(Break(()))
    })?;
    Ok(failure)
}

#[cfg(test)]
#[path = "index_eval.test.rs"]
mod tests;
