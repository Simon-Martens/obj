//! Owned index contributions for a single borrowed record before its file commits.
use super::{bigram::BigramBuilder, build::SegmentIndexes, flat::FlatFieldBuilder};
use crate::{
    Error, Event,
    model::{NumberKey, ScalarKey},
};

/// Deferred field index update emitted during record projection.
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
        field_builders: &mut [FlatFieldBuilder],
        text: &mut Option<BigramBuilder>,
    ) -> Result<(), Error> {
        assert!(field_builders.is_empty() || field_builders.len() == batch.fields.len());
        let before_count = batch.count;
        for op in self.fields {
            match op {
                FieldOp::Implicit(f) => batch.fields[f].implicit_array(),
                FieldOp::Shape(f, key) => {
                    if let Some(builder) = field_builders.get_mut(f) {
                        batch.fields[f].mark_container(&key);
                        builder.push_key(batch.count, &key);
                    } else {
                        batch.fields[f].container(batch.count, key)?;
                    }
                }
                FieldOp::Scalar(f, key) => {
                    if let Some(builder) = field_builders.get_mut(f) {
                        builder.push_key(batch.count, &key);
                    } else {
                        batch.fields[f].insert(batch.count, key)?;
                    }
                }
            }
        }
        if let Some(text) = text {
            for span in self.spans {
                text.add_span(batch.count, &span)
            }
            text.finish_record(batch.count);
        }
        batch.count += 1;
        assert_eq!(batch.count, before_count + 1);
        Ok(())
    }
}
