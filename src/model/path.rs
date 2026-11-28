use std::slice;

use serde_json::Value;

/// A path is a sequence of literal property names and explicit array steps.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Path(pub Vec<PathStep>);

/// A single traversal step. An array step selects immediate elements in order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PathStep {
    Key(String),
    Each,
}

/// An iterator over the values selected by a path, in source array order.
pub struct Selection<'path, 'record> {
    steps: &'path [PathStep],
    record: Option<&'record Value>,
    arrays: Vec<ArrayFrame<'record>>,
}

/// An unfinished array step. The stack grows with path depth.
struct ArrayFrame<'record> {
    remaining: slice::Iter<'record, Value>,
    next_step: usize,
}

impl Path {
    /// Select the JSON root when the path is empty.
    pub fn select<'path, 'record>(
        &'path self,
        record: &'record Value,
    ) -> Selection<'path, 'record> {
        Selection {
            steps: &self.0,
            record: Some(record),
            arrays: Vec::new(),
        }
    }
}

impl<'record> Iterator for Selection<'_, 'record> {
    type Item = &'record Value;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some((mut value, mut step_index)) = self.next_branch() {
            for step in &self.steps[step_index..] {
                let child = match step {
                    PathStep::Key(key) => value.as_object().and_then(|object| object.get(key)),
                    PathStep::Each => self.enter_array(value, step_index + 1),
                };
                let Some(child) = child else { break };
                value = child;
                step_index += 1;
            }
            if step_index == self.steps.len() {
                return Some(value);
            }
        }
        None
    }
}

impl<'record> Selection<'_, 'record> {
    fn next_branch(&mut self) -> Option<(&'record Value, usize)> {
        if let Some(record) = self.record.take() {
            return Some((record, 0));
        }
        while let Some(frame) = self.arrays.last_mut() {
            debug_assert!(frame.next_step <= self.steps.len());
            if let Some(value) = frame.remaining.next() {
                return Some((value, frame.next_step));
            }
            self.arrays.pop();
        }
        None
    }

    fn enter_array(&mut self, value: &'record Value, next_step: usize) -> Option<&'record Value> {
        let mut remaining = value.as_array()?.iter();
        let first = remaining.next()?;
        if !remaining.as_slice().is_empty() {
            self.arrays.push(ArrayFrame {
                remaining,
                next_step,
            });
        }
        Some(first)
    }
}
