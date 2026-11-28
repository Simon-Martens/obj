use std::{iter::Zip, slice};

use serde_json::{Map, Value, map};

use super::{NumberError, NumberKey};

/// Depth-first iteration over borrowed JSON values. Storage grows with depth.
pub(crate) struct Values<'record> {
    root: Option<&'record Value>,
    branches: Vec<Children<'record>>,
}

enum Children<'record> {
    Array(slice::Iter<'record, Value>),
    Object(map::Values<'record>),
}

impl<'record> Values<'record> {
    pub(crate) fn new(root: &'record Value) -> Self {
        Self {
            root: Some(root),
            branches: Vec::new(),
        }
    }

    fn next_value(&mut self) -> Option<&'record Value> {
        if let Some(root) = self.root.take() {
            return Some(root);
        }
        while let Some(children) = self.branches.last_mut() {
            let child = match children {
                Children::Array(children) => children.next(),
                Children::Object(children) => children.next(),
            };
            if child.is_some() {
                return child;
            }
            self.branches.pop();
        }
        None
    }
}

impl<'record> Iterator for Values<'record> {
    type Item = &'record Value;

    fn next(&mut self) -> Option<Self::Item> {
        let value = self.next_value()?;
        match value {
            Value::Array(array) if !array.is_empty() => {
                self.branches.push(Children::Array(array.iter()));
            }
            Value::Object(object) if !object.is_empty() => {
                self.branches.push(Children::Object(object.values()));
            }
            _ => {}
        }
        Some(value)
    }
}

/// A pair of values to compare. A missing right property is a mismatch.
type Pair<'value> = (&'value Value, Option<&'value Value>);

enum Pairs<'value> {
    Array(Zip<slice::Iter<'value, Value>, slice::Iter<'value, Value>>),
    Object(map::Iter<'value>, &'value Map<String, Value>),
}

impl<'value> Pairs<'value> {
    fn next(&mut self) -> Option<Pair<'value>> {
        match self {
            Self::Array(values) => values.next().map(|(left, right)| (left, Some(right))),
            Self::Object(fields, right) => fields.next().map(|(key, left)| (left, right.get(key))),
        }
    }
}

pub(crate) fn equal(left: &Value, right: &Value) -> Result<bool, NumberError> {
    let mut branches = Vec::new();
    let mut pair = Some((left, Some(right)));
    while let Some((left, right)) = pair {
        let Some(right) = right else { return Ok(false) };
        match (left, right) {
            (Value::Array(left), Value::Array(right)) if left.len() == right.len() => {
                branches.push(Pairs::Array(left.iter().zip(right)));
            }
            (Value::Object(left), Value::Object(right)) if left.len() == right.len() => {
                branches.push(Pairs::Object(left.iter(), right));
            }
            (Value::Number(left), Value::Number(right))
                if NumberKey::from_number(left)? == NumberKey::from_number(right)? => {}
            (Value::Null, Value::Null) => {}
            (Value::Bool(left), Value::Bool(right)) if left == right => {}
            (Value::String(left), Value::String(right)) if left == right => {}
            _ => return Ok(false),
        }
        pair = next_pair(&mut branches);
    }
    Ok(true)
}

fn next_pair<'value>(branches: &mut Vec<Pairs<'value>>) -> Option<Pair<'value>> {
    while let Some(branch) = branches.last_mut() {
        if let Some(pair) = branch.next() {
            return Some(pair);
        }
        branches.pop();
    }
    None
}
