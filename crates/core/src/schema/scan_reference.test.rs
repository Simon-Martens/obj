//! Original per-rule evaluator retained as an independent test oracle.
use crate::schema::{
    record_eval::{Collector, Validator},
    routes::{Check, Rule},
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
        if r.check == Check::Contains {
            return scan_contains(v, n, value, path, out);
        }
        let mut len = 0u32;
        let mut array = false;
        let mut items = record_eval::Frame::default();
        value.read(&mut |e| {
            match (r.check, e) {
                (Check::Value, e) => {
                    v.check_event_into(e, r.node, path, out)?;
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

fn scan_contains(
    v: &mut Validator<'_>,
    n: &plan::Node,
    value: &dyn Record,
    path: &Path,
    out: &mut Collector,
) -> Result<(), Error> {
    let (min, max) = n.contains_bounds().unwrap();
    let mut matched = 0;
    let mut index = 0u32;
    let mut array = false;
    value.read(&mut |event| {
        match event {
            Event::Array => array = true,
            Event::Element(child) if array => {
                matched += u64::from(v.contains_match(child, n, &mut path.clone().index(index))?);
                if max.is_none() && matched >= min {
                    return Ok(Break(()));
                }
                index = index.checked_add(1).ok_or(Error::InvalidRecordRange)?;
            }
            _ => return Ok(Break(())),
        }
        Ok(Continue(()))
    })?;
    if array {
        record_eval::finish_contains(n, matched, path, out);
    }
    Ok(())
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
