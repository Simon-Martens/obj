//! Route one shallow visit per logical value to every interested index.
#[cfg(feature = "file-ingestion")]
use super::projection::{FieldOp, Projection};
use super::{bigram::BigramBuilder, build::SegmentIndexes};
use crate::{Error, Event, Path, PathStep, Record, Settings, model::ScalarKey};
use std::{collections::HashMap, ops::Range, time::Instant};

/// Each prefix can select a named field, one array slot, or all array elements.
#[derive(Default)]
struct Prefix<'a> {
    names: Vec<(&'a str, usize)>,
    slots: HashMap<u32, usize>,
    each: Option<usize>,
    target: Option<usize>,
    through_key: Vec<usize>,
}

/// Worker-local schema routes and reusable traversal and string buffers.
pub(super) struct Routes<'a> {
    nodes: Vec<Prefix<'a>>,
    active: Vec<usize>,
    buffers: Vec<String>,
}

impl<'a> Routes<'a> {
    pub fn new(settings: &'a Settings) -> Self {
        let mut nodes = vec![Prefix::default()];
        for (field, Path(steps)) in settings.fields.iter().enumerate() {
            let mut i = 0;
            for step in steps {
                let next = nodes.len();
                let node = &mut nodes[i];
                i = match step {
                    PathStep::Key(name) => {
                        node.through_key.push(field);
                        match node
                            .names
                            .binary_search_by_key(&name.as_str(), |&(key, _)| key)
                        {
                            Ok(i) => node.names[i].1,
                            Err(i) => {
                                node.names.insert(i, (name, next));
                                next
                            }
                        }
                    }
                    PathStep::Index(slot) => *node.slots.entry(*slot).or_insert(next),
                    PathStep::Each => *node.each.get_or_insert(next),
                };
                if i == next {
                    nodes.push(Prefix::default());
                }
            }
            nodes[i].target = Some(field);
        }
        Self {
            nodes,
            active: vec![0],
            buffers: vec![String::new(); settings.fields.len()],
        }
    }

    #[cfg(feature = "file-ingestion")]
    pub fn project(
        &mut self,
        batch: &mut SegmentIndexes,
        text: &mut Option<BigramBuilder>,
        row: &dyn Record,
        out: &mut Projection,
    ) -> Result<(), Error> {
        if self.buffers.is_empty() && text.is_none() {
            return Ok(());
        }
        let range = 0..usize::from(!self.buffers.is_empty());
        self.active.truncate(1);
        Walker {
            routes: self,
            batch,
            text,
            measure: false,
            capture: Some(out),
        }
        .visit(row, range, 0)
    }
    pub fn add(
        &mut self,
        batch: &mut SegmentIndexes,
        text: &mut Option<BigramBuilder>,
        record: &dyn Record,
        measure: bool,
    ) -> Result<(), Error> {
        if self.buffers.is_empty() && text.is_none() {
            return Ok(());
        }
        let start = measure.then(Instant::now);
        let before = batch.fts_ns;
        let range = 0..usize::from(!self.buffers.is_empty());
        self.active.truncate(1);
        Walker {
            routes: self,
            batch,
            text,
            measure,
            #[cfg(feature = "file-ingestion")]
            capture: None,
        }
        .visit(record, range, 0)?;
        if let Some(text) = text {
            let stamp = measure.then(Instant::now);
            text.finish_record(batch.count);
            if let Some(t) = stamp {
                batch.fts_ns += t.elapsed().as_nanos();
            }
        }
        if let Some(start) = start {
            batch.field_ns += start
                .elapsed()
                .as_nanos()
                .saturating_sub(batch.fts_ns.saturating_sub(before));
        }
        Ok(())
    }
}

/// One traversal drives field postings and the text builder in source order.
struct Walker<'a, 's> {
    routes: &'a mut Routes<'s>,
    batch: &'a mut SegmentIndexes,
    text: &'a mut Option<BigramBuilder>,
    measure: bool,
    #[cfg(feature = "file-ingestion")]
    capture: Option<&'a mut Projection>,
}
impl Walker<'_, '_> {
    fn visit(&mut self, row: &dyn Record, active: Range<usize>, depth: usize) -> Result<(), Error> {
        if depth > crate::model::record::DEPTH_MAX {
            return Err(Error::DepthLimit);
        }
        let mut container = None;
        let mut pos = 0u64;
        row.read(&mut |event| {
            match event {
                Event::Object => container = Some(ScalarKey::EmptyObject),
                Event::Array => {
                    container = Some(ScalarKey::EmptyArray);
                    for i in active.clone() {
                        let prefix = &self.routes.nodes[self.routes.active[i]];
                        for &field in &prefix.through_key {
                            #[cfg(feature = "file-ingestion")]
                            if let Some(out) = &mut self.capture {
                                out.fields.push(FieldOp::Implicit(field));
                                continue;
                            }
                            self.batch.fields[field].implicit_array();
                        }
                    }
                }
                Event::Field(_, child) | Event::Element(child) => {
                    let start = self.routes.active.len();
                    for i in active.clone() {
                        let prefix = &self.routes.nodes[self.routes.active[i]];
                        match event {
                            Event::Field(name, _) => {
                                if let Ok(i) =
                                    prefix.names.binary_search_by_key(&name, |&(key, _)| key)
                                {
                                    self.routes.active.push(prefix.names[i].1);
                                }
                            }
                            _ => {
                                self.routes.active.extend(prefix.each);
                                if let Ok(index) = u32::try_from(pos) {
                                    self.routes.active.extend(prefix.slots.get(&index));
                                }
                            }
                        }
                    }
                    container = Some(if matches!(event, Event::Field(..)) {
                        ScalarKey::NonEmptyObject
                    } else {
                        ScalarKey::NonEmptyArray
                    });
                    pos += 1;
                    let end = self.routes.active.len();
                    if end > start {
                        self.visit(child, start..end, depth + 1)?;
                    } else if let Some(text) = &mut self.text {
                        // No indexed path enters this subtree. Use the text-only walker.
                        let stamp = self.measure.then(Instant::now);
                        crate::model::record::any_span(child, depth + 1, &mut |span| {
                            #[cfg(feature = "file-ingestion")]
                            if let Some(out) = &mut self.capture {
                                out.spans.push(span.to_owned());
                                return false;
                            }
                            text.add_span(self.batch.count, span);
                            false
                        })?;
                        if let Some(t) = stamp {
                            self.batch.fts_ns += t.elapsed().as_nanos();
                        }
                    }
                    self.routes.active.truncate(start);
                }
                scalar => {
                    if let (Some(text), Event::Text(span) | Event::Number(span)) =
                        (&mut self.text, scalar)
                    {
                        let start = self.measure.then(Instant::now);
                        #[cfg(feature = "file-ingestion")]
                        let captured = self.capture.as_mut().is_some_and(|out| {
                            out.spans.push(span.to_owned());
                            true
                        });
                        #[cfg(not(feature = "file-ingestion"))]
                        let captured = false;
                        if !captured {
                            text.add_span(self.batch.count, span);
                        }
                        if let Some(t) = start {
                            self.batch.fts_ns += t.elapsed().as_nanos();
                        }
                    }
                    for i in active.clone() {
                        if let Some(field) = self.routes.nodes[self.routes.active[i]].target {
                            #[cfg(feature = "file-ingestion")]
                            if let Some(out) = &mut self.capture {
                                out.scalar(field, scalar)?;
                                continue;
                            }
                            self.batch.fields[field].scalar(
                                self.batch.count,
                                scalar,
                                &mut self.routes.buffers[field],
                            )?;
                        }
                    }
                }
            }
            Ok(())
        })?;
        if let Some(key) = container {
            for i in active {
                if let Some(field) = self.routes.nodes[self.routes.active[i]].target {
                    #[cfg(feature = "file-ingestion")]
                    if let Some(out) = &mut self.capture {
                        out.fields.push(FieldOp::Shape(field, key.clone()));
                        continue;
                    }
                    self.batch.fields[field].container(self.batch.count, key.clone())?;
                }
            }
        }
        Ok(())
    }
}
