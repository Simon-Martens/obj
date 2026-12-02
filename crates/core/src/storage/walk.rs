//! Route one shallow visit per logical value to every interested index.
use super::paths::SeenPathTrie;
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
    // True when `target` is reached strictly by `PathStep::Key` steps (matches `Location::path`).
    key_only_target: bool,
    through_key: Vec<usize>,
    through_each: Vec<usize>,
}

/// Implicit descent follows only key edges. Terminal-array descent emits only scalar elements.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Direct,
    Keys,
    Elements,
}

/// Worker-local schema routes and reusable traversal buffers.
pub(super) struct Routes<'a> {
    pub(super) discover: bool,
    nodes: Vec<Prefix<'a>>,
    active: Vec<(usize, Mode)>,
    field_count: usize,
}

impl<'a> Routes<'a> {
    pub fn new(settings: &'a Settings) -> Self {
        let mut nodes = vec![Prefix::default()];
        for (field, Path(steps)) in settings.fields.iter().enumerate() {
            let mut node_index = 0;
            for step in steps {
                let next = nodes.len();
                let node = &mut nodes[node_index];
                node_index = match step {
                    PathStep::Key(name) => {
                        debug_assert!(node.through_key.last().is_none_or(|&prior| prior < field));
                        node.through_key.push(field);
                        match node
                            .names
                            .binary_search_by_key(&name.as_str(), |&(key, _)| key)
                        {
                            Ok(position) => node.names[position].1,
                            Err(position) => {
                                assert!(position <= node.names.len());
                                node.names.insert(position, (name, next));
                                next
                            }
                        }
                    }
                    PathStep::Index(slot) => *node.slots.entry(*slot).or_insert(next),
                    PathStep::Each => {
                        node.through_each.push(field);
                        *node.each.get_or_insert(next)
                    }
                };
                assert!(node_index <= next);
                if node_index == next {
                    nodes.push(Prefix::default());
                }
            }
            assert!(node_index < nodes.len());
            debug_assert!(nodes[node_index].target.is_none());
            nodes[node_index].target = Some(field);
            nodes[node_index].key_only_target =
                steps.iter().all(|step| matches!(step, PathStep::Key(_)));
        }
        assert!(!nodes.is_empty());
        Self {
            nodes,
            discover: true,
            active: vec![(0, Mode::Direct)],
            field_count: settings.fields.len(),
        }
    }

    fn implicit_arrays(&self, active: Range<usize>, sink: &mut impl VisitSink) {
        assert!(active.end <= self.active.len());
        for index in active {
            let (node, mode) = self.active[index];
            if mode == Mode::Elements {
                continue;
            }
            if mode == Mode::Direct {
                for &field in &self.nodes[node].through_each {
                    sink.implicit(field);
                }
            }
            for &field in &self.nodes[node].through_key {
                assert!(field < self.field_count);
                sink.implicit(field);
            }
        }
    }

    fn has_children(&self, active: Range<usize>) -> bool {
        assert!(active.end <= self.active.len());
        self.active[active].iter().any(|&(node, mode)| {
            assert!(node < self.nodes.len());
            let prefix = &self.nodes[node];
            mode != Mode::Elements
                && (!prefix.names.is_empty()
                    || mode == Mode::Direct && (!prefix.slots.is_empty() || prefix.each.is_some()))
        })
    }

    fn targets(&self, active: Range<usize>) -> impl Iterator<Item = (usize, Mode)> + '_ {
        assert!(active.end <= self.active.len());
        self.active[active].iter().filter_map(|&(node, mode)| {
            assert!(node < self.nodes.len());
            let target = self.nodes[node].target;
            debug_assert!(target.is_none_or(|field| field < self.field_count));
            target
                .filter(|_| mode != Mode::Keys)
                .map(|field| (field, mode))
        })
    }

    fn has_key_only_target(&self, active: Range<usize>) -> bool {
        assert!(active.end <= self.active.len());
        self.active[active].iter().any(|&(node, mode)| {
            assert!(node < self.nodes.len());
            mode != Mode::Keys && self.nodes[node].key_only_target
        })
    }

    fn route_child(&mut self, active: Range<usize>, event: Event<'_>, position: u64) {
        assert!(active.start <= active.end);
        assert!(active.end <= self.active.len());
        for index in active {
            let (node, mode) = self.active[index];
            let prefix = &self.nodes[node];
            match event {
                Event::Field(name, _) => {
                    if mode != Mode::Elements
                        && let Ok(index) = prefix.names.binary_search_by_key(&name, |&(key, _)| key)
                    {
                        assert!(prefix.names[index].1 < self.nodes.len());
                        self.active.push((prefix.names[index].1, Mode::Direct));
                    }
                }
                Event::Element(_) => {
                    debug_assert!(prefix.each.is_none_or(|node| node < self.nodes.len()));
                    if mode != Mode::Keys && prefix.target.is_some() {
                        self.active.push((node, Mode::Elements));
                    }
                    if mode != Mode::Elements && !prefix.names.is_empty() {
                        self.active.push((node, Mode::Keys));
                    }
                    if mode != Mode::Direct {
                        continue;
                    }
                    self.active
                        .extend(prefix.each.map(|node| (node, Mode::Direct)));
                    if let Ok(slot) = u32::try_from(position) {
                        self.active
                            .extend(prefix.slots.get(&slot).map(|&node| (node, Mode::Direct)));
                    }
                }
                _ => unreachable!("only container children have routes"),
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add(
        &mut self,
        batch: &mut SegmentIndexes,
        buffers: &mut [String],
        field_builders: &mut [FlatFieldBuilder],
        text: &mut Option<BigramBuilder>,
        record: &dyn Record,
        measure: bool,
        backend: super::DictionaryBackend,
    ) -> Result<(), Error> {
        assert!(field_builders.is_empty() || field_builders.len() == batch.fields.len());
        assert_eq!(self.field_count, batch.fields.len());
        assert_eq!(field_builders.len() + buffers.len(), self.field_count);
        assert_eq!(self.active.first(), Some(&(0, Mode::Direct)));

        let start = measure.then(Instant::now);
        let before = batch.fts_ns;
        let range = 0..usize::from(self.field_count != 0);
        self.active.truncate(1);
        let mut sink = IndexSink {
            discover: self.discover,
            backend,
            buffers,
            batch,
            field_builders,
            text,
            measure,
        };
        let root = sink.needs_text().then_some(0);
        visit_record(self, &mut sink, record, range, root, 0, Location::default())?;
        assert_eq!(self.active.len(), 1);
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

/// Borrow traversal keys until a native identifier requires an owned posting path.
#[derive(Clone, Copy, Default)]
struct Location<'a> {
    parent: Option<&'a Location<'a>>,
    key: Option<&'a str>,
    element: bool,
    repeated: bool,
}

impl<'a> Location<'a> {
    fn child(&'a self, event: Event<'a>) -> Self {
        Self {
            parent: Some(self),
            key: match event {
                Event::Field(k, _) => Some(k),
                _ => None,
            },
            element: matches!(event, Event::Element(_)),
            repeated: self.element || self.repeated,
        }
    }

    fn path(self) -> Path {
        let mut keys = Vec::new();
        let mut loc = Some(&self);
        while let Some(node) = loc {
            if let Some(key) = node.key {
                keys.push(PathStep::Key(key.into()));
            }
            loc = node.parent;
        }
        keys.reverse();
        Path(keys)
    }
}

trait VisitSink {
    fn paths(&mut self) -> &mut SeenPathTrie;
    fn needs_text(&self) -> bool;
    fn discover(&self) -> bool;
    fn dynamic(&mut self, loc: Location<'_>, event: Event<'_>) -> Result<(), Error>;

    fn implicit(&mut self, field: usize);

    fn scalar_text(&mut self, scalar: Event<'_>);

    fn scalar(&mut self, field: usize, scalar: Event<'_>, element: bool) -> Result<(), Error>;

    fn shape(&mut self, field: usize, key: &ScalarKey, element: bool) -> Result<(), Error>;
}

fn visit_record<S: VisitSink>(
    routes: &mut Routes<'_>,
    sink: &mut S,
    row: &dyn Record,
    active: Range<usize>,
    node: Option<usize>,
    depth: usize,
    loc: Location<'_>,
) -> Result<(), Error> {
    assert!(active.start <= active.end);
    assert!(active.end <= routes.active.len());
    if depth > crate::model::record::DEPTH_MAX {
        return Err(Error::DepthLimit);
    }
    let mut need_children =
        sink.discover() || sink.needs_text() || routes.has_children(active.clone());
    let mut container = None;
    let mut position = 0u64;
    row.read(&mut |event| {
        match event {
            Event::Array | Event::Object => {
                container = Some(if matches!(event, Event::Array) {
                    need_children |= routes.targets(active.clone()).next().is_some();
                    routes.implicit_arrays(active.clone(), sink);
                    ScalarKey::EmptyArray
                } else {
                    ScalarKey::EmptyObject
                });
                // A whole-container index needs one child to distinguish empty from nonempty.
                if !need_children && routes.targets(active.clone()).next().is_none() {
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
                visit_child(
                    routes,
                    sink,
                    active.clone(),
                    (event, child),
                    (node, loc),
                    depth,
                    position,
                )?;
                position += 1;
            }
            scalar => {
                if sink.discover()
                    && matches!(scalar, Event::Id(_) | Event::Relation { .. })
                    && !routes.has_key_only_target(active.clone())
                {
                    sink.dynamic(loc, scalar)?;
                }
                visit_scalar(routes, sink, active.clone(), scalar)?;
            }
        }
        Ok(Continue(()))
    })?;
    if let Some(key) = container {
        emit_container_shape(routes, sink, active, &key)?;
    }
    Ok(())
}

fn emit_container_shape<S: VisitSink>(
    routes: &Routes<'_>,
    sink: &mut S,
    active: Range<usize>,
    key: &ScalarKey,
) -> Result<(), Error> {
    assert!(key.is_container());
    // Object elements participate in scalar comparisons; nested arrays are flattened.
    let object = matches!(key, ScalarKey::EmptyObject | ScalarKey::NonEmptyObject);
    for (field, mode) in routes.targets(active) {
        if object || mode == Mode::Direct {
            sink.shape(field, key, mode == Mode::Elements)?;
        }
    }
    Ok(())
}

fn visit_child<S: VisitSink>(
    routes: &mut Routes<'_>,
    sink: &mut S,
    active: Range<usize>,
    (event, child): (Event<'_>, &dyn Record),
    (node, loc): (Option<usize>, Location<'_>),
    depth: usize,
    position: u64,
) -> Result<(), Error> {
    let next = match event {
        Event::Field(k, _) => node.and_then(|id| sink.paths().enter(id, k)),
        _ => node,
    };
    let start = routes.active.len();
    routes.route_child(active.clone(), event, position);
    let end = routes.active.len();
    let child_loc = if sink.discover() {
        loc.child(event)
    } else {
        Location::default()
    };
    if end > start {
        visit_record(routes, sink, child, start..end, next, depth + 1, child_loc)?;
    } else {
        if sink.discover() {
            walk_text_and_paths(child, next, depth + 1, child_loc, sink)?;
        }
    }
    routes.active.truncate(start);
    Ok(())
}

fn visit_scalar<S: VisitSink>(
    routes: &Routes<'_>,
    sink: &mut S,
    active: Range<usize>,
    scalar: Event<'_>,
) -> Result<(), Error> {
    if sink.needs_text()
        && let Some(s) = scalar.domain_text()
    {
        sink.scalar_text(Event::Text(&s));
    } else {
        sink.scalar_text(scalar);
    }
    for (field, mode) in routes.targets(active) {
        sink.scalar(field, scalar, mode == Mode::Elements)?;
    }
    Ok(())
}

/// Write routed memberships directly into the active segment.
struct IndexSink<'a> {
    discover: bool,
    backend: super::DictionaryBackend,
    buffers: &'a mut [String],
    batch: &'a mut SegmentIndexes,
    field_builders: &'a mut [FlatFieldBuilder],
    text: &'a mut Option<BigramBuilder>,
    measure: bool,
}

impl VisitSink for IndexSink<'_> {
    fn discover(&self) -> bool {
        self.discover
    }
    fn dynamic(&mut self, loc: Location<'_>, event: Event<'_>) -> Result<(), Error> {
        let _ = self.batch.dynamic_scalar(
            loc.path(),
            event,
            loc.element,
            loc.repeated,
            self.backend,
        )?;
        Ok(())
    }
    fn paths(&mut self) -> &mut SeenPathTrie {
        &mut self.batch.seen
    }
    fn needs_text(&self) -> bool {
        self.text.is_some()
    }

    fn implicit(&mut self, field: usize) {
        assert!(field < self.batch.fields.len());
        self.batch.fields[field].implicit_array();
    }

    fn shape(&mut self, field: usize, key: &ScalarKey, element: bool) -> Result<(), Error> {
        assert!(field < self.batch.fields.len());
        debug_assert!(matches!(
            key,
            ScalarKey::EmptyArray
                | ScalarKey::EmptyObject
                | ScalarKey::NonEmptyArray
                | ScalarKey::NonEmptyObject
        ));
        let slot = super::field::posting_slot(self.batch.count, element);
        if !element {
            self.batch.fields[field].mark_present(self.batch.count);
        }
        if let Some(builder) = self.field_builders.get_mut(field) {
            self.batch.fields[field].mark_container(key);
            builder.push_key(slot, key);
        } else {
            assert!(self.field_builders.is_empty());
            self.batch.fields[field].container(slot, key.clone())?;
        }
        Ok(())
    }

    fn scalar(&mut self, field: usize, scalar: Event<'_>, element: bool) -> Result<(), Error> {
        assert!(field < self.batch.fields.len());
        if !element {
            self.batch.fields[field].mark_present(self.batch.count);
        }
        let slot = super::field::posting_slot(self.batch.count, element);
        self.batch.fields[field].observe_event(scalar);
        self.batch.fields[field].direct_strings |= !element && matches!(scalar, Event::Text(_));
        self.batch.fields[field].element_strings |= element && matches!(scalar, Event::Text(_));
        if let Some(builder) = self.field_builders.get_mut(field) {
            builder.push_event(slot, scalar, &mut self.batch.relation_targets)
        } else if let Event::Relation { collection, id } = scalar {
            let target =
                std::sync::Arc::make_mut(&mut self.batch.relation_targets).intern(collection)?;
            self.batch.fields[field].insert(
                slot,
                ScalarKey::Relation {
                    target,
                    id: id.into(),
                },
            )
        } else {
            assert!(self.field_builders.is_empty());
            assert_eq!(self.buffers.len(), self.batch.fields.len());
            self.batch.fields[field].scalar(slot, scalar, &mut self.buffers[field])
        }
    }

    fn scalar_text(&mut self, scalar: Event<'_>) {
        if let (
            Some(text),
            Event::Text(span)
            | Event::Id(span)
            | Event::Relation { id: span, .. }
            | Event::Number(span),
        ) = (&mut self.text, scalar)
        {
            let start = self.measure.then(Instant::now);
            text.add_span(self.batch.count, span);
            if let Some(start) = start {
                self.batch.fts_ns += start.elapsed().as_nanos();
            }
        }
    }
}

/// Lightweight per-worker record projector with no segment index or bigram buffers.
#[cfg(feature = "file-ingestion")]
pub(crate) struct Projector<'a> {
    pub(crate) seen: SeenPathTrie,
    routes: Routes<'a>,
    auto_fts: bool,
    discover: bool,
    // Intern relation target collection names once per worker to avoid per-record allocations.
    collections: std::collections::HashSet<std::sync::Arc<str>>,
}

#[cfg(feature = "file-ingestion")]
impl<'a> Projector<'a> {
    pub(crate) fn new(settings: &'a Settings) -> Self {
        Self {
            seen: Default::default(),
            routes: Routes::new(settings),
            auto_fts: settings.auto_fts,
            discover: settings.auto_fts,
            collections: Default::default(),
        }
    }

    pub(crate) fn with_discovery(mut self, discover: bool) -> Self {
        self.discover |= discover;
        self
    }

    fn project_raw_text(&self, row: &dyn Record) -> Result<Projection, Error> {
        let mut out = Projection::default();
        out.raw = true;
        if self.auto_fts {
            row.read(&mut |event| {
                if let Event::Text(s) = event {
                    out.spans.push(s);
                }
                Ok(Break(()))
            })?;
        }
        Ok(out)
    }

    pub(crate) fn project(&mut self, row: &dyn Record) -> Result<Projection, Error> {
        assert_eq!(self.routes.active.first(), Some(&(0, Mode::Direct)));
        if row.is_raw_fallback() {
            return self.project_raw_text(row);
        }
        let mut out = Projection::default();
        if self.routes.field_count == 0 && !self.discover {
            assert_eq!(self.routes.nodes.len(), 1);
            return Ok(out);
        }
        debug_assert!(
            self.routes.nodes.len() > 1
                || self.routes.nodes[0].target.is_some()
                || self.routes.field_count == 0
        );
        let range = 0..usize::from(self.routes.field_count != 0);
        self.routes.active.truncate(1);
        let mut sink = ProjectSink {
            discover: self.discover,
            auto_fts: self.auto_fts,
            out: &mut out,
            seen: &mut self.seen,
            collections: &mut self.collections,
        };
        visit_record(
            &mut self.routes,
            &mut sink,
            row,
            range,
            self.auto_fts.then_some(0),
            0,
            Location::default(),
        )?;
        assert_eq!(self.routes.active.len(), 1);
        assert!(self.auto_fts || out.spans.is_empty());
        Ok(out)
    }
}

/// Stage field and text contributions until this file has been validated.
#[cfg(feature = "file-ingestion")]
struct ProjectSink<'a> {
    discover: bool,
    seen: &'a mut SeenPathTrie,
    auto_fts: bool,
    out: &'a mut Projection,
    collections: &'a mut std::collections::HashSet<std::sync::Arc<str>>,
}

#[cfg(feature = "file-ingestion")]
impl ProjectSink<'_> {
    fn intern_collection(&mut self, name: &str) -> std::sync::Arc<str> {
        if let Some(existing) = self.collections.get(name) {
            return existing.clone();
        }
        let interned: std::sync::Arc<str> = std::sync::Arc::from(name);
        self.collections.insert(interned.clone());
        interned
    }
}

#[cfg(feature = "file-ingestion")]
impl VisitSink for ProjectSink<'_> {
    fn discover(&self) -> bool {
        self.discover
    }
    fn dynamic(&mut self, loc: Location<'_>, event: Event<'_>) -> Result<(), Error> {
        let (collection, id) = match event {
            Event::Id(id) => (None, id),
            Event::Relation { collection, id } => (Some(self.intern_collection(collection)), id),
            _ => unreachable!("typed dynamic posting"),
        };
        self.out.fields.push(FieldOp::Dynamic(Box::new(
            super::projection::DynamicScalar {
                path: loc.path(),
                collection,
                id: id.into(),
                element: loc.element,
                repeated: loc.repeated,
            },
        )));
        Ok(())
    }
    fn paths(&mut self) -> &mut SeenPathTrie {
        self.seen
    }
    fn needs_text(&self) -> bool {
        self.auto_fts
    }

    fn implicit(&mut self, field: usize) {
        self.out.fields.push(FieldOp::Implicit(field));
    }

    fn shape(&mut self, field: usize, key: &ScalarKey, element: bool) -> Result<(), Error> {
        debug_assert!(matches!(
            key,
            ScalarKey::EmptyArray
                | ScalarKey::EmptyObject
                | ScalarKey::NonEmptyArray
                | ScalarKey::NonEmptyObject
        ));
        self.out
            .fields
            .push(FieldOp::Shape(field, key.clone(), element));
        Ok(())
    }

    fn scalar(&mut self, field: usize, scalar: Event<'_>, element: bool) -> Result<(), Error> {
        if let Event::Relation { collection, id } = scalar {
            let collection = self.intern_collection(collection);
            self.out
                .fields
                .push(FieldOp::Relation(field, collection, id.into(), element));
            return Ok(());
        }
        self.out.scalar(field, scalar, element)
    }

    fn scalar_text(&mut self, scalar: Event<'_>) {
        if self.auto_fts
            && let Event::Text(span)
            | Event::Id(span)
            | Event::Relation { id: span, .. }
            | Event::Number(span) = scalar
        {
            self.out.spans.push(span);
        }
    }
}

/// Discover keys and feed the text index in the same visit to an unindexed subtree.
fn walk_text_and_paths(
    row: &dyn Record,
    node: Option<usize>,
    depth: usize,
    loc: Location<'_>,
    sink: &mut impl VisitSink,
) -> Result<(), Error> {
    if depth > crate::model::record::DEPTH_MAX {
        return Err(Error::DepthLimit);
    }
    row.read(&mut |event| {
        match event {
            Event::Field(k, child) => {
                let next = node.and_then(|id| sink.paths().enter(id, k));
                walk_text_and_paths(child, next, depth + 1, loc.child(event), sink)?;
            }
            Event::Element(child) => {
                walk_text_and_paths(child, node, depth + 1, loc.child(event), sink)?
            }
            Event::Id(_) | Event::Relation { .. } => {
                sink.dynamic(loc, event)?;
                sink.scalar_text(event);
            }
            Event::Text(_) | Event::Number(_) => sink.scalar_text(event),
            e if sink.needs_text()
                && let Some(text) = e.domain_text() =>
            {
                sink.scalar_text(Event::Text(&text))
            }
            _ => {}
        }
        Ok(Continue(()))
    })
}
