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
    text_window: Option<(std::sync::Arc<super::ProjectedTextWord>, u8, u8)>,
}
impl Projection {
    pub(crate) fn prepare_text_word<R>(
        scratch: &mut super::TextWordScratch,
        records: &mut [(R, Self, usize)],
    ) -> std::sync::Arc<super::ProjectedTextWord> {
        assert!(records.len() <= u64::BITS as usize);
        for (slot, (_, row, _)) in records.iter_mut().enumerate() {
            for span in std::mem::take(&mut row.spans) {
                scratch.add(slot, &span);
            }
        }
        std::sync::Arc::new(scratch.take_word())
    }
    pub(crate) fn attach_text_window(
        &mut self,
        word: &std::sync::Arc<super::ProjectedTextWord>,
        start: u8,
        end: u8,
    ) {
        assert!(self.spans.is_empty() && self.text_window.is_none() && start < end);
        self.text_window = Some((word.clone(), start, end));
    }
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
            if let Some((word, start, end)) = self.text_window {
                text.add_word(batch.count, &word, start, end);
            }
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

use super::flat::{ENTRY_BYTES, encoded_key_len};
use crate::FieldBackend;

impl Projection {
    /// Exact increase in `SegmentBuilder::staging_bytes()` when this projection is applied.
    pub(crate) fn flat_bytes(&self, backend: FieldBackend) -> usize {
        if backend != FieldBackend::Flat {
            return 0;
        }
        let mut total = 0usize;
        for op in &self.fields {
            match op {
                FieldOp::Implicit(_) => {}
                FieldOp::Shape(_, key) | FieldOp::Scalar(_, key) => {
                    total = total
                        .checked_add(encoded_key_len(key) + ENTRY_BYTES)
                        .expect("projection flat staging byte count overflow");
                }
            }
        }
        total
    }
}
