//! Route-selected obligations on the compiled schema tree.
use super::{
    plan::{EnumKey, Node},
    record_eval::{Collector, Frame, Validator},
    routes::{Check, Rule},
    *,
};
use crate::{Error, Event, Record};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::ControlFlow::{Break, Continue},
};

/// Rule numbers are stable across traversal order, worker count, and segment boundaries.
#[derive(Clone, Debug, Default)]
struct NodeScan {
    required: Option<usize>,
    value: Option<usize>,
    keys: Option<usize>,
    array: Option<usize>,
    items: Option<usize>,
    contains: Option<usize>,
    unique: Option<usize>,
    scan_subtree: bool,
    unique_subtree: bool,
}

/// Only routes requiring the record are represented in this plan.
#[derive(Clone, Debug)]
pub(crate) struct ScanPlan {
    nodes: Vec<NodeScan>,
    pub(crate) rule_count: usize,
    pub(crate) scan_unique_rules: Vec<usize>,
}

impl ScanPlan {
    pub(super) fn build(schema: &CompiledSchema, rules: &[Rule<'_>]) -> Self {
        let mut nodes = vec![NodeScan::default(); schema.nodes.len()];
        let mut scan_unique_rules = Vec::new();
        for (i, r) in rules
            .iter()
            .enumerate()
            .filter(|(_, r)| r.route == ValidationRoute::RecordScan)
        {
            let n = &mut nodes[r.node];
            let slot = match r.check {
                Check::Required => &mut n.required,
                Check::Value => &mut n.value,
                Check::Keys => &mut n.keys,
                Check::Array => &mut n.array,
                Check::Items => &mut n.items,
                Check::Contains => &mut n.contains,
                Check::Unique => {
                    scan_unique_rules.push(i);
                    &mut n.unique
                }
            };
            debug_assert!(slot.is_none());
            *slot = Some(i);
            let mut id = Some(r.node);
            let mut depth = 0;
            while let Some(index) = id {
                if r.check == Check::Unique {
                    nodes[index].unique_subtree = true;
                } else {
                    nodes[index].scan_subtree = true;
                }
                depth += 1;
                debug_assert!(depth <= SCHEMA_DEPTH_MAX + 1);
                id = schema.nodes[index].parent;
            }
        }
        debug_assert_eq!(nodes.len(), schema.nodes.len());
        Self {
            nodes,
            rule_count: rules.len(),
            scan_unique_rules,
        }
    }
}

/// Each active check has an independent limit so the caller can merge in stable rule order.
struct Outputs<'a> {
    details: Option<BTreeMap<usize, Collector>>,
    flags: Option<&'a mut [bool]>,
    failed: bool,
    check: bool,
    unique: Option<&'a mut dyn FnMut(usize, EnumKey)>,
}

impl Outputs<'_> {
    fn check(
        &mut self,
        rule: Option<usize>,
        options: &SchemaOptions,
        f: impl FnOnce(&mut Collector) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let Some(i) = rule.filter(|_| self.check) else {
            return Ok(());
        };
        debug_assert!(self.flags.as_ref().is_none_or(|flags| i < flags.len()));
        if let Some(details) = &mut self.details {
            let mut c = details
                .remove(&i)
                .unwrap_or(Collector::new(options, false)?);
            if !c.done() {
                f(&mut c)?;
            }
            if !c.result.valid {
                details.insert(i, c);
            }
        } else if self.flags.as_ref().is_none_or(|flags| !flags[i]) {
            let mut c = Collector::new(options, true)?;
            f(&mut c)?;
            if !c.result.valid {
                self.failed = true;
                if let Some(flags) = &mut self.flags {
                    flags[i] = true;
                } else {
                    self.check = false;
                }
            }
        }
        debug_assert!(self.check || self.failed);
        Ok(())
    }
}

pub(super) fn eval_bulk<'a>(
    v: &mut Validator<'_>,
    plan: &ScanPlan,
    record: &dyn Record,
    flags: Option<&'a mut [bool]>,
    unique: Option<&'a mut dyn FnMut(usize, EnumKey)>,
) -> Result<bool, Error> {
    debug_assert!(flags.as_ref().is_none_or(|f| f.len() == plan.rule_count));
    let mut out = Outputs {
        flags,
        unique,
        details: None,
        failed: false,
        check: true,
    };
    walk(v, plan, record, 0, &mut out)?;
    debug_assert!(
        !out.failed || out.flags.is_none() || out.flags.as_ref().unwrap().iter().any(|b| *b)
    );
    Ok(out.failed)
}

pub(super) fn eval_detailed(
    v: &mut Validator<'_>,
    plan: &ScanPlan,
    record: &dyn Record,
) -> Result<BTreeMap<usize, Collector>, Error> {
    debug_assert_eq!(plan.nodes.len(), v.schema.nodes.len());
    let mut out = Outputs {
        details: Some(BTreeMap::new()),
        flags: None,
        unique: None,
        failed: false,
        check: true,
    };
    walk(v, plan, record, 0, &mut out)?;
    let details = out.details.unwrap();
    debug_assert!(details.keys().all(|i| *i < plan.rule_count));
    Ok(details)
}

pub(super) fn extract_all_unique(
    v: &mut Validator<'_>,
    plan: &ScanPlan,
    record: &dyn Record,
    emit: &mut dyn FnMut(usize, EnumKey),
) -> Result<(), Error> {
    debug_assert_eq!(plan.nodes.len(), v.schema.nodes.len());
    debug_assert_eq!(
        !plan.scan_unique_rules.is_empty(),
        plan.nodes[0].unique_subtree
    );
    eval_unique_only(v, plan, 0, record, emit)
}

/// Item validation and content validation have their own rule. Follow only projected unique
/// descendants here, even when an earlier non-unique rule already rejected this record.
fn eval_unique_only(
    v: &Validator<'_>,
    plan: &ScanPlan,
    id: usize,
    record: &dyn Record,
    emit: &mut dyn FnMut(usize, EnumKey),
) -> Result<(), Error> {
    debug_assert_eq!(v.schema.nodes.len(), plan.nodes.len());
    if !plan.nodes[id].unique_subtree {
        return Ok(());
    }
    let node = &v.schema.nodes[id];
    record.read(&mut |event| {
        match event {
            Event::Object if !node.children.is_empty() => return Ok(Continue(())),
            Event::Array if node.item.is_some() => return Ok(Continue(())),
            Event::Field(k, child) => {
                if let Some(&next) = node.children.get(k)
                    && plan.nodes[next].unique_subtree
                {
                    debug_assert_eq!(v.schema.nodes[next].parent, Some(id));
                    eval_unique_only(v, plan, next, child, emit)?;
                }
                return Ok(Continue(()));
            }
            Event::Element(child) => {
                if let Some(next) = node.item.filter(|&i| plan.nodes[i].unique_subtree) {
                    debug_assert_eq!(v.schema.nodes[next].parent, Some(id));
                    eval_unique_only(v, plan, next, child, emit)?;
                }
                return Ok(Continue(()));
            }
            e => observe_unique(v, plan, id, e, emit)?,
        }
        Ok(Break(()))
    })
}

/// State local to one object or array, discarded before visiting the next sibling.
#[derive(Default)]
struct Container {
    seen: BTreeSet<usize>,
    object: bool,
    array: bool,
    len: u32,
    matched: u64,
    items: Frame,
}

fn walk(
    v: &mut Validator<'_>,
    plan: &ScanPlan,
    record: &dyn Record,
    id: usize,
    out: &mut Outputs<'_>,
) -> Result<(), Error> {
    debug_assert_eq!(v.schema.nodes.len(), plan.nodes.len());
    let ns = &plan.nodes[id];
    if !(out.check && ns.scan_subtree || out.unique.is_some() && ns.unique_subtree) {
        return Ok(());
    }
    let n = &v.schema.nodes[id];
    let mut state = Container::default();
    record.read(&mut |e| {
        match e {
            Event::Field(k, child) if state.object => {
                if let Some(&next) = n.children.get(k) {
                    if plan.nodes[next].required.is_some() {
                        state.seen.insert(next);
                    }
                    walk(v, plan, child, next, out)?;
                } else {
                    out.check(ns.keys, v.options, |c| {
                        c.push(&n.path.clone().key(k), ViolationKind::UnexpectedField, None);
                        Ok(())
                    })?;
                }
            }
            Event::Element(child) if state.array => {
                element(v, ns, n, record, child, &mut state, out)?;
                if let Some(next) = n.item.filter(|&i| plan.nodes[i].unique_subtree)
                    && let Some(emit) = &mut out.unique
                {
                    eval_unique_only(v, plan, next, child, *emit)?;
                }
            }
            e => {
                state.object = matches!(e, Event::Object) && n.field.kind == SchemaType::Object;
                state.array = matches!(e, Event::Array) && n.field.kind == SchemaType::Array;
                out.check(ns.value, v.options, |c| {
                    v.check_event_into(e, id, &n.path, c)
                })?;
                if let Some(emit) = &mut out.unique {
                    observe_unique(v, plan, id, e, *emit)?;
                }
                if !state.object && !state.array {
                    return Ok(Break(()));
                }
            }
        }
        Ok(if !out.check && out.unique.is_none() {
            Break(())
        } else {
            Continue(())
        })
    })?;
    finish(v.options, plan, n, ns, &state, out)
}

fn observe_unique(
    v: &Validator<'_>,
    plan: &ScanPlan,
    id: usize,
    e: Event<'_>,
    emit: &mut dyn FnMut(usize, EnumKey),
) -> Result<(), Error> {
    debug_assert!(id < plan.nodes.len());
    let ns = &plan.nodes[id];
    let n = &v.schema.nodes[id];

    if let Some(rule) = ns.unique
        && !matches!(e, Event::Null)
        && let Some(key) = scalar::scalar_key(e)?
    {
        let key = match key {
            EnumKey::Scalar(k) if !v.options.strict_scalar_tags => {
                EnumKey::Scalar(k.into_sort_key())
            }
            key => key,
        };
        emit(rule, key);
    }
    if let Some(next) = n.content_schema.filter(|&i| plan.nodes[i].unique_subtree)
        && !matches!(e, Event::Relation { .. })
        && let Some(text) = e.string_text()
        && let Ok(bytes) = content::bytes(text, n.field.content.as_ref().unwrap().encoding)
        && let Ok(parsed) = content_json::parse_json_value(&bytes)
    {
        debug_assert_eq!(v.schema.nodes[next].parent, Some(id));
        eval_unique_only(v, plan, next, &parsed, emit)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn element(
    v: &mut Validator<'_>,
    ns: &NodeScan,
    n: &Node,
    array: &dyn Record,
    child: &dyn Record,
    s: &mut Container,
    out: &mut Outputs<'_>,
) -> Result<(), Error> {
    debug_assert!(s.array && s.matched <= u64::from(s.len));
    let index = s.len;
    s.len = s.len.checked_add(1).ok_or(Error::InvalidRecordRange)?;
    out.check(ns.array, v.options, |c| {
        if n.field.array.as_ref().unwrap().unique_items && s.items.duplicate(array, child, index)? {
            c.push(
                &n.path.clone().index(index),
                ViolationKind::DuplicateArrayItem { index },
                None,
            );
        }
        Ok(())
    })?;
    out.check(ns.items, v.options, |c| {
        v.visit(child, n.item.unwrap(), &mut n.path.clone().index(index), c)
    })?;
    if out.check && ns.contains.is_some() {
        let (min, max) = n.contains_bounds().unwrap();
        if max.is_some() || s.matched < min {
            s.matched += u64::from(v.contains_match(child, n, &mut n.path.clone().index(index))?);
        }
    }
    debug_assert!(s.matched <= u64::from(s.len));
    Ok(())
}

fn finish(
    options: &SchemaOptions,
    plan: &ScanPlan,
    n: &Node,
    ns: &NodeScan,
    s: &Container,
    out: &mut Outputs<'_>,
) -> Result<(), Error> {
    debug_assert!(!s.object || !s.array);
    if !out.check {
        return Ok(());
    }
    debug_assert!(s.seen.len() <= n.children.len());
    if s.object {
        for (key, next) in &n.children {
            if !s.seen.contains(next) {
                out.check(plan.nodes[*next].required, options, |c| {
                    c.push(
                        &n.path.clone().key(key),
                        ViolationKind::MissingRequired,
                        None,
                    );
                    Ok(())
                })?;
            }
        }
    }
    if s.array {
        out.check(ns.array, options, |c| {
            let a = n.field.array.as_ref().unwrap();
            let len = u64::from(s.len);
            if a.min_items.is_some_and(|m| len < m) || a.max_items.is_some_and(|m| len > m) {
                c.push(
                    &n.path,
                    ViolationKind::ArrayLengthOutOfRange {
                        actual_len: len,
                        min: a.min_items,
                        max: a.max_items,
                    },
                    None,
                );
            }
            Ok(())
        })?;
        out.check(ns.contains, options, |c| {
            record_eval::finish_contains(n, s.matched, &n.path, c);
            Ok(())
        })?;
    }
    Ok(())
}

/// Worker-local rule counters, failing record locations and duplicate occurrence maps.
pub(crate) struct ScanBatch {
    pub(crate) bad: Vec<(usize, u32)>,
    pub(crate) counts: Vec<u64>,
    flags: Vec<bool>,
    pub(super) unique: Vec<unique::UniqueAccumulator>,
}

impl ScanBatch {
    pub(crate) fn new(plan: &ScanPlan, summary: bool) -> Self {
        debug_assert!(!plan.nodes.is_empty());
        Self {
            bad: Vec::new(),
            counts: vec![0; if summary { plan.rule_count } else { 0 }],
            flags: vec![false; if summary { plan.rule_count } else { 0 }],
            unique: plan
                .scan_unique_rules
                .iter()
                .map(|_| Default::default())
                .collect(),
        }
    }

    pub(super) fn record(
        &mut self,
        plan: &ScanPlan,
        v: &mut Validator<'_>,
        rec: &dyn Record,
        location: (usize, u32),
        checks: bool,
        keys: bool,
    ) -> Result<bool, Error> {
        debug_assert_eq!(self.unique.len(), plan.scan_unique_rules.len());
        let (s, slot) = location;
        let segment = u32::try_from(s).map_err(|_| Error::InvalidRecordRange)?;
        let mut emit = |i, key| {
            let at = plan
                .scan_unique_rules
                .binary_search(&i)
                .expect("planned unique rule");
            self.unique[at].record(key, segment, slot);
        };
        let mut bad = false;
        if checks {
            self.flags.fill(false);
            let flags = (!self.flags.is_empty()).then_some(self.flags.as_mut_slice());
            bad = eval_bulk(v, plan, rec, flags, keys.then_some(&mut emit))?;
            if bad {
                self.bad.push(location);
                for (n, flag) in self.counts.iter_mut().zip(&self.flags) {
                    *n += u64::from(*flag);
                }
            }
        } else if keys {
            extract_all_unique(v, plan, rec, &mut emit)?;
        }
        debug_assert_eq!(self.flags.len(), self.counts.len());
        Ok(bad)
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn merge(&mut self, other: Self) {
        debug_assert_eq!(self.unique.len(), other.unique.len());
        self.bad.extend(other.bad);
        for (sum, n) in self.counts.iter_mut().zip(other.counts) {
            *sum += n;
        }
        for (acc, b) in self.unique.iter_mut().zip(other.unique) {
            acc.merge(b);
        }
        debug_assert_eq!(self.flags.len(), self.counts.len());
    }
}

/// Immutable borrowed-record validation inputs shared by file workers.
#[cfg(feature = "file-ingestion")]
pub(crate) struct WorkerContext {
    pub(crate) schema: std::sync::Arc<CompiledSchema>,
    pub(crate) options: SchemaOptions,
    pub(crate) fs: std::sync::Arc<std::sync::Mutex<syntax::FsStatCache>>,
    pub(crate) plan: Option<std::sync::Arc<ScanPlan>>,
    pub(super) relations: Option<std::sync::Arc<dyn scalar::RelationLookup>>,
}
#[cfg(feature = "file-ingestion")]
impl WorkerContext {
    pub(crate) fn record(
        &self,
        batch: &mut ScanBatch,
        fs: &mut syntax::FsStatCache,
        record: &dyn Record,
        location: (usize, u32),
        checks: bool,
        keys: bool,
    ) -> Result<bool, Error> {
        debug_assert!(self.plan.is_some());
        let mut v = Validator {
            schema: &self.schema,
            options: &self.options,
            fs,
            relations: self.relations.as_deref(),
        };
        batch.record(
            self.plan.as_ref().expect("planned scan"),
            &mut v,
            record,
            location,
            checks,
            keys,
        )
    }
}

#[cfg(test)]
#[path = "scan_plan.test.rs"]
mod tests;
