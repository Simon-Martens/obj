use super::{
    plan::EnumKey,
    record_eval::{Collector, Validator},
    routes::{Check, Rule},
    scalar::scalar_key,
    *,
};
use crate::{Error, Event, Path, PathStep, Record};
use std::ops::ControlFlow::{Break, Continue};

/// Follow only literal object edges. Implicit array traversal has different schema semantics.
pub(super) fn at(
    record: &dyn Record,
    steps: &[PathStep],
    emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
) -> Result<(), Error> {
    if steps.len() > SCHEMA_DEPTH_MAX {
        return Err(Error::DepthLimit);
    }
    let Some((PathStep::Key(name), rest)) = steps.split_first() else {
        debug_assert!(steps.is_empty());
        return emit(record);
    };
    record.read(&mut |e| match e {
        Event::Object => Ok(Continue(())),
        Event::Field(k, child) if k == name => {
            at(child, rest, emit)?;
            Ok(Break(()))
        }
        Event::Field(..) => Ok(Continue(())),
        _ => Ok(Break(())),
    })
}

pub(super) fn key_at(
    record: &dyn Record,
    path: &Path,
    strict: bool,
) -> Result<Option<EnumKey>, Error> {
    let mut key = None;
    at(record, &path.0, &mut |v| {
        v.read(&mut |e| {
            let observed = if matches!(e, Event::Null) {
                None
            } else {
                scalar_key(e)?
            };
            key = match observed {
                Some(EnumKey::Scalar(k)) if !strict => Some(EnumKey::Scalar(k.into_sort_key())),
                other => other,
            };
            Ok(Break(()))
        })
    })?;
    Ok(key)
}

pub(super) fn scan(
    v: &mut Validator<'_>,
    r: &Rule<'_>,
    record: &dyn Record,
    out: &mut Collector,
) -> Result<(), Error> {
    let n = &v.schema.nodes[r.node];
    let path = &n.path;
    if r.check == Check::Required {
        return required(record, path, out);
    }
    at(record, &path.0, &mut |value| {
        let mut len = 0u32;
        let mut array = false;
        let mut items = super::record_eval::Frame::default();
        value.read(&mut |e| {
            match (r.check, e) {
                (Check::Value, e) => {
                    if let Some(k) = super::scalar::check_event(e, n, v.options, v.fs, v.relations)?
                    {
                        out.push(path, k, e.text_span());
                    }
                    return Ok(Break(()));
                }
                (Check::Keys, Event::Object) => {}
                (Check::Keys, Event::Field(k, _)) => {
                    if !n.children.contains_key(k) {
                        out.push(&path.clone().key(k), ViolationKind::UnexpectedField, None);
                    }
                }
                (Check::Array | Check::Items, Event::Array) => array = true,
                (Check::Array | Check::Items, Event::Element(child)) if array => {
                    if r.check == Check::Items {
                        v.visit(child, n.item.unwrap(), &mut path.clone().index(len), out)?;
                    } else if n.field.array.as_ref().unwrap().unique_items
                        && items.duplicate(value, child, len)?
                    {
                        out.push(
                            &path.clone().index(len),
                            ViolationKind::DuplicateArrayItem { index: len },
                            None,
                        );
                    }
                    len = len.checked_add(1).ok_or(Error::InvalidRecordRange)?;
                }
                _ => return Ok(Break(())),
            }
            Ok(if out.done() { Break(()) } else { Continue(()) })
        })?;
        if r.check == Check::Array && array && !out.done() {
            let c = n.field.array.as_ref().unwrap();
            let len = u64::from(len);
            if c.min_items.is_some_and(|m| len < m) || c.max_items.is_some_and(|m| len > m) {
                out.push(
                    path,
                    ViolationKind::ArrayLengthOutOfRange {
                        actual_len: len,
                        min: c.min_items,
                        max: c.max_items,
                    },
                    None,
                );
            }
        }
        Ok(())
    })
}

fn required(record: &dyn Record, path: &Path, out: &mut Collector) -> Result<(), Error> {
    let (Some(PathStep::Key(name)), parent) = (path.0.last(), &path.0[..path.0.len() - 1]) else {
        unreachable!("property requirement");
    };
    at(record, parent, &mut |p| {
        let mut required = false;
        p.read(&mut |e| match e {
            Event::Object => {
                required = true;
                Ok(Continue(()))
            }
            Event::Field(k, _) if k == name => {
                required = false;
                Ok(Break(()))
            }
            Event::Field(..) => Ok(Continue(())),
            _ => Ok(Break(())),
        })?;
        if required {
            out.push(path, ViolationKind::MissingRequired, None);
        }
        Ok(())
    })
}
