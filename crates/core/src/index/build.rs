//! Worker-owned dictionaries for one segment, moved into logical indexes in input order.

use std::time::Instant;

use crate::Records;

use super::{
    Dictionaries, Index,
    bigram::{BigramBuilder, BigramIndex},
};
use crate::{
    Error, Settings,
    diagnostics::BuildDiagnostics,
    model::ScalarKey,
    model::record::any_span,
    storage::{Backend, Store},
};

/// A field posting dictionary and its segment-local scalar ordering capability.
struct FieldSegment {
    store: Box<dyn Store<ScalarKey>>,
    scalar_order: bool,
}

/// Sealed dictionaries in settings order, plus optional worker phase measurements.
pub(crate) struct SegmentIndexes {
    fields: Vec<FieldSegment>,
    text: Option<BigramIndex>,
    count: u32,
    field_ns: u128,
    fts_ns: u128,
    finalization_ns: u128,
}

impl SegmentIndexes {
    pub(crate) fn build<R>(
        records: Records<'_, R>,
        settings: &Settings,
        backend: Backend,
        measure: bool,
    ) -> Result<Self, Error> {
        let mut fields: Vec<_> = settings
            .fields
            .iter()
            .map(|_| FieldSegment {
                store: backend.create(),
                scalar_order: true,
            })
            .collect();
        let mut text = settings.auto_fts.then(|| BigramBuilder::new(backend));
        let (mut field_ns, mut fts_ns) = (0, 0);
        for slot in 0..records.rows.len() {
            let record = records.view(slot);
            let slot = slot as u32;
            if !fields.is_empty() {
                let started = measure.then(Instant::now);
                for (field, path) in fields.iter_mut().zip(&settings.fields) {
                    path.visit(&record, |value| {
                        let key = ScalarKey::from_value(value)?;
                        if matches!(
                            key,
                            ScalarKey::NonEmptyArray
                                | ScalarKey::EmptyArray
                                | ScalarKey::EmptyObject
                                | ScalarKey::NonEmptyObject
                        ) {
                            field.scalar_order = false;
                        }
                        field.store.insert(key, slot)?;
                        Ok(())
                    })?;
                }
                if let Some(started) = started {
                    field_ns += started.elapsed().as_nanos();
                }
            }
            if let Some(text) = &mut text {
                let started = measure.then(Instant::now);
                any_span(&record, 0, &mut |span| {
                    text.add_span(slot, span);
                    false
                })?;
                text.finish_record(slot);
                if let Some(started) = started {
                    fts_ns += started.elapsed().as_nanos();
                }
            }
        }
        let count = records.rows.len() as u32;
        let started = measure.then(Instant::now);
        let text = text.map(|builder| builder.finish(count));
        let finalization_ns = started.map_or(0, |start| start.elapsed().as_nanos());
        Ok(Self {
            fields,
            text,
            count,
            field_ns,
            fts_ns,
            finalization_ns,
        })
    }

    pub(crate) fn append_to(self, indexes: &mut [Index], report: Option<&mut BuildDiagnostics>) {
        let (fields, text) = indexes.split_at_mut(self.fields.len());
        for (index, field) in fields.iter_mut().zip(self.fields) {
            let Dictionaries::Field(stores) = &mut index.data else {
                unreachable!("expected field index")
            };
            stores.push(field.store);
            index.info.scalar_order &= field.scalar_order;
        }
        if let Some(segment) = self.text {
            let [
                Index {
                    data: Dictionaries::Text(stores),
                    ..
                },
            ] = text
            else {
                unreachable!("expected one text index")
            };
            stores.push(segment);
        }
        for index in indexes {
            index.info.covered_segments += 1;
            index.info.covered_slots += u64::from(self.count);
        }
        if let Some(report) = report {
            report.field_ns += self.field_ns;
            report.fts_ns += self.fts_ns;
            report.finalization_ns += self.finalization_ns;
        }
    }
}
