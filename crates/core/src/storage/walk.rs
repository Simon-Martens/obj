//! Route one shallow visit per logical value to every interested index.
#[cfg(feature = "file-ingestion")]
use super::projection::{FieldOp, Projection};
use super::{bigram::BigramBuilder, build::SegmentIndexes, flat::FlatFieldBuilder};
use crate::{Error, Event, Path, PathStep, Record, Settings, model::ScalarKey};
use std::{
    collections::HashMap,
    ops::{
        ControlFlow::{Break, Continue},
        Range,
    },
    time::Instant,
};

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

    fn route_child(&mut self, active: Range<usize>, event: Event<'_>, position: u64) {
        for index in active {
            let prefix = &self.nodes[self.active[index]];
            match event {
                Event::Field(name, _) => {
                    if let Ok(index) = prefix.names.binary_search_by_key(&name, |&(key, _)| key) {
                        self.active.push(prefix.names[index].1);
                    }
                }
                Event::Element(_) => {
                    self.active.extend(prefix.each);
                    if let Ok(slot) = u32::try_from(position) {
                        self.active.extend(prefix.slots.get(&slot));
                    }
                }
                _ => unreachable!("only container children have routes"),
            }
        }
    }
    pub fn add(
        &mut self,
        batch: &mut SegmentIndexes,
        field_builders: &mut [FlatFieldBuilder],
        text: &mut Option<BigramBuilder>,
        record: &dyn Record,
        measure: bool,
    ) -> Result<(), Error> {
        assert!(field_builders.is_empty() || field_builders.len() == batch.fields.len());
        assert_eq!(self.buffers.len(), batch.fields.len());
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
            field_builders,
            text,
            measure,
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
    field_builders: &'a mut [FlatFieldBuilder],
    text: &'a mut Option<BigramBuilder>,
    measure: bool,
}

impl Walker<'_, '_> {
    fn visit(&mut self, row: &dyn Record, active: Range<usize>, depth: usize) -> Result<(), Error> {
        if depth > crate::model::record::DEPTH_MAX {
            return Err(Error::DepthLimit);
        }
        let need_children = self.text.is_some()
            || active.clone().any(|index| {
                let prefix = &self.routes.nodes[self.routes.active[index]];
                !prefix.names.is_empty() || !prefix.slots.is_empty() || prefix.each.is_some()
            });
        let mut container = None;
        let mut position = 0u64;
        row.read(&mut |event| {
            match event {
                Event::Array | Event::Object => {
                    container = Some(if matches!(event, Event::Array) {
                        self.mark_implicit_arrays(active.clone());
                        ScalarKey::EmptyArray
                    } else {
                        ScalarKey::EmptyObject
                    });
                    // A whole-container index needs one child to distinguish empty from nonempty.
                    if !need_children
                        && !active.clone().any(|index| {
                            self.routes.nodes[self.routes.active[index]]
                                .target
                                .is_some()
                        })
                    {
                        return Ok(Break(()));
                    }
                }
                Event::Field(_, child) | Event::Element(child) => {
                    container = Some(if matches!(event, Event::Field(..)) {
                        ScalarKey::NonEmptyObject
                    } else {
                        ScalarKey::NonEmptyArray
                    });
                    if !need_children {
                        return Ok(Break(()));
                    }
                    let start = self.routes.active.len();
                    self.routes.route_child(active.clone(), event, position);
                    position += 1;
                    let end = self.routes.active.len();
                    if end > start {
                        self.visit(child, start..end, depth + 1)?;
                    } else {
                        self.index_child_text(child, depth + 1)?;
                    }
                    self.routes.active.truncate(start);
                }
                scalar => {
                    self.index_scalar(active.clone(), scalar)?;
                }
            }
            Ok(Continue(()))
        })?;
        if let Some(key) = container {
            self.index_shape(active, &key)?;
        }
        Ok(())
    }

    fn index_shape(&mut self, active: Range<usize>, key: &ScalarKey) -> Result<(), Error> {
        assert!(
            self.field_builders.is_empty() || self.field_builders.len() == self.batch.fields.len()
        );
        for index in active {
            if let Some(field) = self.routes.nodes[self.routes.active[index]].target {
                assert!(field < self.batch.fields.len());
                if let Some(builder) = self.field_builders.get_mut(field) {
                    self.batch.fields[field].mark_container(key);
                    builder.push_key(self.batch.count, key);
                } else {
                    self.batch.fields[field].container(self.batch.count, key.clone())?;
                }
            }
        }
        Ok(())
    }

    fn mark_implicit_arrays(&mut self, active: Range<usize>) {
        for index in active {
            let prefix = &self.routes.nodes[self.routes.active[index]];
            for &field in &prefix.through_key {
                self.batch.fields[field].implicit_array();
            }
        }
    }

    fn index_child_text(&mut self, child: &dyn Record, depth: usize) -> Result<(), Error> {
        let Some(text) = &mut self.text else {
            return Ok(());
        };
        // No indexed path enters this subtree. Use the text-only walker.
        let start = self.measure.then(Instant::now);
        crate::model::record::any_span(child, depth, &mut |span| {
            text.add_span(self.batch.count, span);
            false
        })?;
        if let Some(start) = start {
            self.batch.fts_ns += start.elapsed().as_nanos();
        }
        Ok(())
    }

    fn index_scalar(&mut self, active: Range<usize>, scalar: Event<'_>) -> Result<(), Error> {
        assert!(
            self.field_builders.is_empty() || self.field_builders.len() == self.batch.fields.len()
        );
        if let (Some(text), Event::Text(span) | Event::Number(span)) = (&mut self.text, scalar) {
            let start = self.measure.then(Instant::now);
            text.add_span(self.batch.count, span);
            if let Some(start) = start {
                self.batch.fts_ns += start.elapsed().as_nanos();
            }
        }
        for index in active {
            if let Some(field) = self.routes.nodes[self.routes.active[index]].target {
                assert!(field < self.batch.fields.len());
                if let Some(builder) = self.field_builders.get_mut(field) {
                    builder.push_event(self.batch.count, scalar)?;
                } else {
                    self.batch.fields[field].scalar(
                        self.batch.count,
                        scalar,
                        &mut self.routes.buffers[field],
                    )?;
                }
            }
        }
        Ok(())
    }
}

/// Lightweight per-worker record projector with no segment index or bigram buffers.
#[cfg(feature = "file-ingestion")]
pub(crate) struct Projector<'a> {
    routes: Routes<'a>,
    auto_fts: bool,
}

#[cfg(feature = "file-ingestion")]
impl<'a> Projector<'a> {
    pub(crate) fn new(settings: &'a Settings) -> Self {
        Self {
            routes: Routes::new(settings),
            auto_fts: settings.auto_fts,
        }
    }

    pub(crate) fn project(&mut self, row: &dyn Record) -> Result<Projection, Error> {
        let mut out = Projection::default();
        if self.routes.buffers.is_empty() && !self.auto_fts {
            return Ok(out);
        }
        let range = 0..usize::from(!self.routes.buffers.is_empty());
        self.routes.active.truncate(1);
        ProjectWalker {
            routes: &mut self.routes,
            auto_fts: self.auto_fts,
            out: &mut out,
        }
        .visit(row, range, 0)?;
        Ok(out)
    }
}
/// Routes selected fields and text spans into a file transaction before any index is allocated.
#[cfg(feature = "file-ingestion")]
struct ProjectWalker<'a, 's> {
    routes: &'a mut Routes<'s>,
    auto_fts: bool,
    out: &'a mut Projection,
}
#[cfg(feature = "file-ingestion")]
impl ProjectWalker<'_, '_> {
    fn visit(&mut self, row: &dyn Record, active: Range<usize>, depth: usize) -> Result<(), Error> {
        if depth > crate::model::record::DEPTH_MAX {
            return Err(Error::DepthLimit);
        }
        let need_children = self.auto_fts
            || active.clone().any(|index| {
                let prefix = &self.routes.nodes[self.routes.active[index]];
                !prefix.names.is_empty() || !prefix.slots.is_empty() || prefix.each.is_some()
            });
        let mut container = None;
        let mut position = 0u64;
        row.read(&mut |event| {
            match event {
                Event::Array | Event::Object => {
                    container = Some(if matches!(event, Event::Array) {
                        self.mark_implicit_arrays(active.clone());
                        ScalarKey::EmptyArray
                    } else {
                        ScalarKey::EmptyObject
                    });
                    // A whole-container index needs one child to distinguish empty from nonempty.
                    if !need_children
                        && !active.clone().any(|index| {
                            self.routes.nodes[self.routes.active[index]]
                                .target
                                .is_some()
                        })
                    {
                        return Ok(Break(()));
                    }
                }
                Event::Field(_, child) | Event::Element(child) => {
                    container = Some(if matches!(event, Event::Field(..)) {
                        ScalarKey::NonEmptyObject
                    } else {
                        ScalarKey::NonEmptyArray
                    });
                    if !need_children {
                        return Ok(Break(()));
                    }
                    let start = self.routes.active.len();
                    self.routes.route_child(active.clone(), event, position);
                    position += 1;
                    let end = self.routes.active.len();
                    if end > start {
                        self.visit(child, start..end, depth + 1)?;
                    } else {
                        self.index_child_text(child, depth + 1)?;
                    }
                    self.routes.active.truncate(start);
                }
                scalar => {
                    self.index_scalar(active.clone(), scalar)?;
                }
            }
            Ok(Continue(()))
        })?;
        if let Some(key) = container {
            for i in active {
                if let Some(f) = self.routes.nodes[self.routes.active[i]].target {
                    assert!(f < self.routes.buffers.len());
                    self.out.fields.push(FieldOp::Shape(f, key.clone()));
                }
            }
        }
        Ok(())
    }

    fn mark_implicit_arrays(&mut self, active: Range<usize>) {
        for i in active {
            for &field in &self.routes.nodes[self.routes.active[i]].through_key {
                self.out.fields.push(FieldOp::Implicit(field));
            }
        }
    }
    fn index_child_text(&mut self, child: &dyn Record, depth: usize) -> Result<(), Error> {
        if self.auto_fts {
            crate::model::record::any_span(child, depth, &mut |span| {
                self.out.spans.push(span.to_owned());
                false
            })?;
        }
        Ok(())
    }
    fn index_scalar(&mut self, active: Range<usize>, scalar: Event<'_>) -> Result<(), Error> {
        if self.auto_fts
            && let Event::Text(span) | Event::Number(span) = scalar
        {
            self.out.spans.push(span.to_owned());
        }
        for i in active {
            if let Some(field) = self.routes.nodes[self.routes.active[i]].target {
                self.out.scalar(field, scalar)?;
            }
        }
        Ok(())
    }
}
