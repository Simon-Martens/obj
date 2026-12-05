use std::{
    collections::BTreeSet,
    ops::ControlFlow::{Break, Continue},
};

use super::{
    plan::{EnumKey, Node},
    scalar::{RelationLookup, scalar_key},
    syntax::FsStatCache,
    *,
};
use crate::{Error, Event, Path, Record, Value};

/// A collector can stop on the first failure or retain bounded details for delivery.
pub(super) struct Collector {
    pub result: ValidationResult,
    limit: usize,
    bytes: usize,
    short: bool,
}

impl Collector {
    pub fn new(options: &SchemaOptions, short: bool) -> Result<Self, Error> {
        if !(1..=SCHEMA_VIOLATIONS_MAX).contains(&options.max_violations_per_record)
            || options.max_value_bytes > SCHEMA_VALUE_BYTES_MAX
        {
            return Err(Error::InvalidSchema(
                "validation report limits out of range".into(),
            ));
        }
        Ok(Self {
            result: ValidationResult::valid(),
            limit: options.max_violations_per_record,
            bytes: options.max_value_bytes,
            short,
        })
    }
    pub(super) fn push(&mut self, path: &Path, kind: ViolationKind, value: Option<&str>) {
        self.result.valid = false;
        if self.short {
            return;
        }
        if self.result.violations.len() == self.limit {
            self.result.truncated = true;
        } else {
            self.result.violations.push(FieldViolation {
                path: path.clone(),
                kind,
                actual_value: value
                    .filter(|_| self.bytes != 0)
                    .map(|s| preview(s, self.bytes)),
            });
        }
    }
    pub(super) fn done(&self) -> bool {
        self.result.truncated || (self.short && !self.result.valid)
    }
}

fn preview(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.into();
    }
    let suffix = max.min(3);
    let end = s.floor_char_boundary(max - suffix);
    format!("{}{}", &s[..end], &"..."[..suffix])
}

/// Shared execution state holds the compiled tree and the filesystem cache.
pub(super) struct Validator<'a> {
    pub schema: &'a CompiledSchema,
    pub options: &'a SchemaOptions,
    pub fs: &'a mut FsStatCache,
    pub relations: Option<&'a dyn RelationLookup>,
}

/// Object presence and array state belong to a single container instance.
#[derive(Default)]
pub(super) struct Frame {
    seen: BTreeSet<usize>,
    array: bool,
    object: bool,
    len: u64,
    matched: u64,
    keys: BTreeSet<EnumKey>,
    containers: Vec<Value>,
}

impl Validator<'_> {
    pub fn visit(
        &mut self,
        record: &dyn Record,
        id: usize,
        path: &mut Path,
        out: &mut Collector,
    ) -> Result<(), Error> {
        if path.0.len() > SCHEMA_DEPTH_MAX {
            return Err(Error::DepthLimit);
        }
        let node = &self.schema.nodes[id];
        let mut frame = Frame::default();
        record.read(&mut |event| {
            match event {
                Event::Field(k, child) if frame.object => {
                    path.0.push(crate::PathStep::Key(k.into()));
                    if let Some(&next) = node.children.get(k) {
                        frame.seen.insert(next);
                        self.visit(child, next, path, out)?;
                    } else if !node.field.additional_fields {
                        out.push(path, ViolationKind::UnexpectedField, None);
                    }
                    path.0.pop();
                }
                Event::Element(child) if frame.array => {
                    self.element(record, child, node, &mut frame, path, out)?;
                }
                Event::Field(..) | Event::Element(_) => {}
                v => {
                    let before = out.result.violations.len();
                    self.check_event_into(v, id, path, out)?;
                    if out.result.violations.len() != before || out.done() {
                        return Ok(Break(()));
                    }
                    frame.array = matches!(v, Event::Array) && node.field.kind == SchemaType::Array;
                    frame.object =
                        matches!(v, Event::Object) && node.field.kind == SchemaType::Object;
                    if !frame.array && !frame.object {
                        return Ok(Break(()));
                    }
                }
            }
            Ok(if out.done() { Break(()) } else { Continue(()) })
        })?;
        if !out.done() {
            self.finish(node, &frame, path, out);
        }
        Ok(())
    }

    fn element(
        &mut self,
        array: &dyn Record,
        child: &dyn Record,
        node: &Node,
        frame: &mut Frame,
        path: &mut Path,
        out: &mut Collector,
    ) -> Result<(), Error> {
        let index = u32::try_from(frame.len).map_err(|_| Error::InvalidRecordRange)?;
        frame.len += 1;
        path.0.push(crate::PathStep::Index(index));
        if self.options.check_values
            && node.field.array.as_ref().is_some_and(|c| c.unique_items)
            && frame.duplicate(array, child, index)?
        {
            out.push(path, ViolationKind::DuplicateArrayItem { index }, None);
        }
        if let Some(item) = node.item
            && !out.done()
        {
            self.visit(child, item, path, out)?;
        }
        if self.options.check_values && !out.done() && node.contains_bounds().is_some() {
            frame.matched += u64::from(self.contains_match(child, node, path)?);
        }
        path.0.pop();
        Ok(())
    }

    pub(super) fn contains_match(
        &mut self,
        child: &dyn Record,
        node: &Node,
        path: &mut Path,
    ) -> Result<bool, Error> {
        let mut probe = Collector::new(self.options, true)?;
        self.visit(
            child,
            node.contains.expect("compiled contains"),
            path,
            &mut probe,
        )?;
        Ok(probe.result.valid)
    }

    fn finish(&self, node: &Node, frame: &Frame, path: &Path, out: &mut Collector) {
        if frame.object {
            for (key, id) in &node.children {
                if self.schema.nodes[*id].field.required && !frame.seen.contains(id) {
                    out.push(&path.clone().key(key), ViolationKind::MissingRequired, None);
                    if out.done() {
                        break;
                    }
                }
            }
        }
        if self.options.check_values
            && frame.array
            && let Some(c) = &node.field.array
            && (c.min_items.is_some_and(|v| frame.len < v)
                || c.max_items.is_some_and(|v| frame.len > v))
        {
            out.push(
                path,
                ViolationKind::ArrayLengthOutOfRange {
                    actual_len: frame.len,
                    min: c.min_items,
                    max: c.max_items,
                },
                None,
            );
        }
        if self.options.check_values && frame.array && !out.done() {
            finish_contains(node, frame.matched, path, out);
        }
    }
}

pub(super) fn finish_contains(node: &Node, matched: u64, path: &Path, out: &mut Collector) {
    if let Some((min, max)) = node.contains_bounds()
        && (matched < min || max.is_some_and(|m| matched > m))
    {
        out.push(
            path,
            ViolationKind::ArrayContainsOutOfRange {
                matched_items: matched,
                min,
                max,
            },
            None,
        );
    }
}

impl Frame {
    pub(super) fn duplicate(
        &mut self,
        array: &dyn Record,
        child: &dyn Record,
        index: u32,
    ) -> Result<bool, Error> {
        let mut scalar = None;
        child.read(&mut |v| {
            scalar = scalar_key(v)?;
            Ok(Break(()))
        })?;
        if let Some(key) = scalar {
            return Ok(!self.keys.insert(key));
        }
        let value = Value::from_record(child)?;
        for prior in &self.containers {
            if prior.equals(child)? {
                return Ok(true);
            }
        }
        if self.containers.len() < 1024 {
            self.containers.push(value);
            return Ok(false);
        }
        // Once the bounded container cache fills, replay prior siblings for an exact comparison.
        let mut pos = 0;
        let mut matched = false;
        array.read(&mut |event| {
            if let Event::Element(previous) = event {
                if pos == index {
                    return Ok(Break(()));
                }
                pos += 1;
                matched = value.equals(previous)?;
                if matched {
                    return Ok(Break(()));
                }
            }
            Ok(Continue(()))
        })?;
        Ok(matched)
    }
}

#[cfg(test)]
#[path = "record_eval.test.rs"]
mod tests;
