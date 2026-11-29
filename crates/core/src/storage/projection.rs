//! Owned index contributions for a single borrowed record before its file commits.
use super::{bigram::BigramBuilder, build::SegmentIndexes};
use crate::{
    Error, Event,
    model::{NumberKey, ScalarKey},
};

pub(super) enum FieldOp {
    Implicit(usize),
    Shape(usize, ScalarKey),
    Scalar(usize, ScalarKey),
}
/// Stages only selected fields and text spans; no parsed document survives the callback.
#[derive(Default)]
pub(crate) struct Projection {
    pub(super) fields: Vec<FieldOp>,
    pub(super) spans: Vec<String>,
}
impl Projection {
    pub(super) fn scalar(&mut self, field: usize, event: Event<'_>) -> Result<(), Error> {
        let key = match event {
            Event::Null => ScalarKey::Null,
            Event::Bool(v) => ScalarKey::Bool(v),
            Event::Number(n) => ScalarKey::Number(NumberKey::parse(n)?),
            Event::Text(s) => ScalarKey::String(s.into()),
            _ => unreachable!("expected scalar"),
        };
        self.fields.push(FieldOp::Scalar(field, key));
        Ok(())
    }
    pub(super) fn apply(
        self,
        batch: &mut SegmentIndexes,
        text: &mut Option<BigramBuilder>,
    ) -> Result<(), Error> {
        for op in self.fields {
            match op {
                FieldOp::Implicit(f) => batch.fields[f].implicit_array(),
                FieldOp::Shape(f, key) => batch.fields[f].container(batch.count, key)?,
                FieldOp::Scalar(f, key) => batch.fields[f].insert(batch.count, key)?,
            }
        }
        if let Some(text) = text {
            for span in self.spans {
                text.add_span(batch.count, &span)
            }
            text.finish_record(batch.count);
        }
        batch.count += 1;
        Ok(())
    }
}
