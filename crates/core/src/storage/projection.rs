//! Owned index contributions for a single borrowed record before its file commits.
use super::{
    bigram::BigramBuilder, build::SegmentIndexes, flat::FlatFieldBuilder,
    relations::SharedRelationTargets,
};
use crate::{
    Error, Event,
    model::{NumberKey, ScalarKey},
};

/// Deferred field index update emitted during record projection.
pub(super) enum FieldOp {
    Implicit(usize),
    Shape(usize, ScalarKey, bool),
    Scalar(usize, ScalarKey, bool),
}

/// Contiguous UTF-8 bytes and span boundaries keep text projection to two growable buffers.
/// Empty spans cannot contribute a codepoint or bigram.
#[derive(Default)]
pub(super) struct TextSpans {
    text: String,
    ends: Vec<usize>,
}
impl TextSpans {
    pub(super) fn push(&mut self, span: &str) {
        if !span.is_empty() {
            self.text.push_str(span);
            self.ends.push(self.text.len());
        }
    }
    pub(super) fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }
    fn iter(&self) -> impl Iterator<Item = &str> {
        self.ends.iter().scan(0, |start, &end| {
            let span = &self.text[*start..end];
            *start = end;
            Some(span)
        })
    }
}
/// Stages only selected fields and text spans; no parsed document survives the callback.
#[derive(Default)]
pub(crate) struct Projection {
    pub(super) raw: bool,
    pub(super) fields: Vec<FieldOp>,
    pub(super) spans: TextSpans,
    text_word: Option<std::sync::Arc<super::ProjectedTextWord>>,
    word_range: std::ops::Range<u8>,
}

impl Projection {
    // Short runs cost less to apply directly, and each prepared mask fits in one word.
    pub(crate) const TEXT_WORD_ROWS: std::ops::RangeInclusive<usize> = 8..=u64::BITS as usize;

    /// Scan worker-local spans once before the destination segment slots are assigned.
    pub(crate) fn prepare_text_word<R>(
        scratch: &mut super::TextWordScratch,
        records: &mut [(R, Self, usize)],
    ) -> std::sync::Arc<super::ProjectedTextWord> {
        assert!(!records.is_empty());
        assert!(records.len() <= u64::BITS as usize);
        for (slot, (_, row, _)) in records.iter_mut().enumerate() {
            assert!(row.text_word.is_none());
            for span in std::mem::take(&mut row.spans).iter() {
                scratch.add(slot, span);
            }
        }
        std::sync::Arc::new(scratch.take_word())
    }

    /// Attach to the first row so the builder can apply the head and carry the trailing bits.
    pub(crate) fn attach_text_window(
        &mut self,
        word: &std::sync::Arc<super::ProjectedTextWord>,
        start: u8,
        end: u8,
    ) {
        assert!(self.spans.is_empty());
        assert!(self.text_word.is_none());
        assert!(start < end);
        assert!(u32::from(end) <= u64::BITS);
        self.text_word = Some(word.clone());
        self.word_range = start..end;
    }

    pub(super) fn scalar(
        &mut self,
        field: usize,
        event: Event<'_>,
        element: bool,
    ) -> Result<(), Error> {
        let key = match event {
            Event::Id(id) => ScalarKey::Id(id.into()),
            Event::Relation { .. } => unreachable!("relations are interned by ProjectSink"),
            Event::Null => ScalarKey::Null,
            Event::Bool(value) => ScalarKey::Bool(value),
            Event::Number(number) => ScalarKey::Number(NumberKey::parse(number)?),
            Event::Text(text) => ScalarKey::String(text.into()),
            v if let Some(key) = v.domain_key() => key,
            _ => unreachable!("expected scalar"),
        };
        self.fields.push(FieldOp::Scalar(field, key, element));
        Ok(())
    }

    fn apply_fields(
        ops: Vec<FieldOp>,
        batch: &mut SegmentIndexes,
        field_builders: &mut [FlatFieldBuilder],
        shared_targets: &SharedRelationTargets,
        target_remap: &mut Vec<Option<u32>>,
    ) -> Result<(), Error> {
        for op in ops {
            match op {
                FieldOp::Implicit(field) => batch.fields[field].implicit_array(),
                FieldOp::Shape(field, key, element) => {
                    let slot = super::field::posting_slot(batch.count, element);
                    if !element {
                        batch.fields[field].mark_present(batch.count);
                    }
                    if let Some(builder) = field_builders.get_mut(field) {
                        batch.fields[field].mark_container(&key);
                        builder.push_key(slot, &key);
                    } else {
                        batch.fields[field].container(slot, key)?;
                    }
                }
                FieldOp::Scalar(field, mut key, element) => {
                    if let ScalarKey::Relation { ref mut target, .. } = key {
                        let idx = *target as usize;
                        let local = if let Some(&Some(local)) = target_remap.get(idx) {
                            local
                        } else {
                            if target_remap.len() <= idx {
                                target_remap.resize(idx + 1, None);
                            }
                            let local = shared_targets.with_name(*target, |name| {
                                std::sync::Arc::make_mut(&mut batch.relation_targets).intern(name)
                            })?;
                            target_remap[idx] = Some(local);
                            local
                        };
                        *target = local;
                    }
                    batch.fields[field].observe_key(&key);
                    batch.fields[field].element_strings |=
                        element && matches!(key, ScalarKey::String(_));
                    if !element {
                        batch.fields[field].mark_present(batch.count);
                        batch.fields[field].direct_strings |= matches!(key, ScalarKey::String(_));
                    }
                    let slot = super::field::posting_slot(batch.count, element);
                    if let Some(builder) = field_builders.get_mut(field) {
                        builder.push_key(slot, &key);
                    } else {
                        batch.fields[field].insert(slot, key)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn apply(
        self,
        batch: &mut SegmentIndexes,
        field_builders: &mut [FlatFieldBuilder],
        text: &mut Option<BigramBuilder>,
        shared_targets: &SharedRelationTargets,
        target_remap: &mut Vec<Option<u32>>,
    ) -> Result<(), Error> {
        assert!(field_builders.is_empty() || field_builders.len() == batch.fields.len());
        assert!(self.text_word.is_none() || text.is_some());
        assert!(self.text_word.is_none() || self.spans.is_empty());
        let before_count = batch.count;
        if self.raw {
            std::sync::Arc::make_mut(batch.raw_fallback.get_or_insert_with(Default::default))
                .insert(before_count);
        }
        Self::apply_fields(
            self.fields,
            batch,
            field_builders,
            shared_targets,
            target_remap,
        )?;
        if let Some(text) = text {
            if let Some(word) = self.text_word {
                text.add_word(
                    batch.count,
                    word,
                    self.word_range.start,
                    self.word_range.end,
                );
            }
            for span in self.spans.iter() {
                text.add_span(batch.count, span)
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
                FieldOp::Shape(_, key, _) | FieldOp::Scalar(_, key, _) => {
                    total = total
                        .checked_add(encoded_key_len(key) + ENTRY_BYTES)
                        .expect("projection flat staging byte count overflow");
                }
            }
        }
        total
    }
}
