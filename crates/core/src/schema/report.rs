use super::{
    record_eval::{Collector, Validator},
    routes::{Check, Rule},
    scalar::RelationLookup,
    syntax::FsStatCache,
    unique::{self, Counts},
    *,
};
use crate::{
    CancelToken, Error, Record,
    model::ScalarKey,
    storage::{Slots, field::FieldSegment, flat},
};

/// Compiled coverage, distinct-value counts, and per-rule invalid bitmaps for one execution.
pub(crate) struct Execution<'a> {
    schema: &'a CompiledSchema,
    pub options: &'a SchemaOptions,
    rules: Vec<Rule<'a>>,
    fs: FsStatCache,
    relations: Option<&'a dyn RelationLookup>,
    counts: Vec<Counts>,
    failed: Vec<Vec<Slots>>,
    pub summary: SchemaSummary,
}

impl<'a> Execution<'a> {
    pub fn new(
        schema: &'a CompiledSchema,
        options: &'a SchemaOptions,
        coverage: Coverage<'a>,
        base: Option<&std::path::Path>,
        relations: Option<&'a dyn RelationLookup>,
    ) -> Result<Self, Error> {
        Collector::new(options, false)?;
        let rules = coverage.plan(schema, options)?;
        let counts = rules.iter().map(|_| Counts::default()).collect();
        let by_rule = rules
            .iter()
            .map(|r| RuleSummary {
                path: schema.nodes[r.node].path.clone(),
                route: r.route,
                violating_records: 0,
            })
            .collect();
        let fs = FsStatCache::new(
            options
                .fs_base_dir
                .clone()
                .or_else(|| base.map(ToOwned::to_owned)),
        );
        Ok(Self {
            schema,
            options,
            rules,
            fs,
            relations,
            counts,
            failed: Vec::new(),
            summary: SchemaSummary {
                by_rule,
                ..Default::default()
            },
        })
    }
    pub fn needs_scan(&self) -> bool {
        self.rules
            .iter()
            .any(|r| r.route == ValidationRoute::RecordScan)
    }
    pub fn scan_unique(&self) -> bool {
        self.rules
            .iter()
            .any(|r| r.check == Check::Unique && r.route == ValidationRoute::RecordScan)
    }
    pub fn has_unique(&self) -> bool {
        self.rules.iter().any(|r| r.check == Check::Unique)
    }
    pub fn count_record(&mut self, record: &dyn Record) -> Result<(), Error> {
        for (i, r) in self.rules.iter().enumerate() {
            if r.check == Check::Unique && r.route == ValidationRoute::RecordScan {
                let _ = extract::visit(
                    record,
                    &self.schema.nodes[r.node].extract_steps,
                    self.options.strict_scalar_tags,
                    &mut crate::Path::root(),
                    &mut |_, key| {
                        *self.counts[i].0.entry(key).or_default() += 1;
                        std::ops::ControlFlow::Continue(())
                    },
                )?;
            }
        }
        Ok(())
    }
    pub fn prepare(
        &mut self,
        scope: &[Slots],
        unique_scope: &[Slots],
        bulk: bool,
        cancel: &CancelToken,
    ) -> Result<(), Error> {
        for (i, r) in self.rules.iter().enumerate() {
            cancel.check()?;
            if r.route == ValidationRoute::IndexUniqueness {
                self.counts[i] = indexed_counts(
                    r,
                    &self.schema.nodes[r.node],
                    unique_scope,
                    self.options.strict_scalar_tags,
                    cancel,
                )?;
            }
            let mut failed = Vec::new();
            if bulk
                && r.route != ValidationRoute::RecordScan
                && r.route != ValidationRoute::SeenPaths
            {
                for (s, scope) in scope.iter().enumerate() {
                    let seg = &r.field.unwrap().segments()[s];
                    let mut v = Validator {
                        schema: self.schema,
                        options: self.options,
                        fs: &mut self.fs,
                        relations: self.relations,
                    };
                    let bad = match r.check {
                        Check::Required => index_eval::missing(seg, &parent_scope(r, s, scope)),
                        Check::Array => empty_arrays(seg, scope, &self.schema.nodes[r.node]),
                        Check::Value if r.route == ValidationRoute::IndexBitmap => {
                            index_eval::type_bitmap(seg, scope, &mut v, r.node, cancel)?
                        }
                        Check::Value => index_eval::dictionary(seg, scope, &mut v, r.node, cancel)?,
                        Check::Unique if let Some(prefix) = r.content_host_len => {
                            unique::content_duplicate_slots(
                                seg,
                                scope,
                                &self.schema.nodes[r.node].extract_steps[prefix..],
                                &self.counts[i],
                                self.options.strict_scalar_tags,
                                cancel,
                            )?
                        }
                        Check::Unique => duplicate_slots(
                            seg,
                            scope,
                            &self.counts[i],
                            self.options.strict_scalar_tags,
                            cancel,
                        )?,
                        _ => unreachable!(),
                    };
                    failed.push(bad);
                }
            }
            self.failed.push(failed);
        }
        Ok(())
    }
    pub fn indexed_invalid(&self, segment: usize) -> Slots {
        let mut bad = Slots::default();
        for r in &self.failed {
            if let Some(mask) = r.get(segment) {
                bad.union(mask);
            }
        }
        bad
    }
    fn report_duplicate(
        &self,
        i: usize,
        s: usize,
        slot: u32,
        record: Option<&dyn Record>,
        local: &mut Collector,
    ) -> Result<(), Error> {
        let r = &self.rules[i];
        let n = &self.schema.nodes[r.node];
        let strict = self.options.strict_scalar_tags;
        let mut emit = |path: &crate::Path, key: plan::EnumKey| {
            if let Some(&occurrences) = self.counts[i].0.get(&key).filter(|n| **n > 1) {
                let value = duplicate_actual_value(&key);
                local.push(
                    path,
                    ViolationKind::DuplicateValue { occurrences },
                    value.as_deref(),
                );
            }
            if local.done() {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        };
        if r.route == ValidationRoute::RecordScan {
            let _ = extract::visit(
                record.ok_or(Error::InvalidRecordRange)?,
                &n.extract_steps,
                strict,
                &mut crate::Path::root(),
                &mut emit,
            )?;
        } else {
            let seg = &r.field.unwrap().segments()[s];
            if let Some(prefix) = r.content_host_len {
                let mut keys = Vec::new();
                seg.store.as_flat().forward_keys(slot, &mut keys);
                if let Some(
                    ScalarKey::String(text)
                    | ScalarKey::Id(text)
                    | ScalarKey::Email(text)
                    | ScalarKey::Url(text)
                    | ScalarKey::File(text)
                    | ScalarKey::Directory(text),
                ) = keys.pop()
                {
                    let host = crate::Value::String(text.into());
                    let mut path = crate::Path(n.path.0[..prefix].to_vec());
                    let _ = extract::visit(
                        &host,
                        &n.extract_steps[prefix..],
                        strict,
                        &mut path,
                        &mut emit,
                    )?;
                }
            } else if let Some(key) = forward_key(seg, slot, strict) {
                let _ = emit(&n.path, key);
            }
        }
        Ok(())
    }
    pub fn inspect(
        &mut self,
        s: usize,
        slot: u32,
        record: Option<&dyn Record>,
        summary: bool,
        short: bool,
    ) -> Result<ValidationResult, Error> {
        let mut out = Collector::new(self.options, short)?;
        for (i, r) in self.rules.iter().enumerate() {
            if r.route == ValidationRoute::SeenPaths
                || self.failed[i].get(s).is_some_and(|m| !m.contains(slot))
            {
                continue;
            }
            let mut local = Collector::new(self.options, short)?;
            if r.check == Check::Unique {
                self.report_duplicate(i, s, slot, record, &mut local)?;
            } else {
                let mut v = Validator {
                    schema: self.schema,
                    options: self.options,
                    fs: &mut self.fs,
                    relations: self.relations,
                };
                if r.route == ValidationRoute::RecordScan {
                    scan_rule::scan(
                        &mut v,
                        r,
                        record.ok_or(Error::InvalidRecordRange)?,
                        &mut local,
                    )?;
                } else {
                    indexed_report(r, s, slot, &mut v, &mut local)?;
                }
            }
            if !local.result.valid {
                if summary {
                    self.summary.by_rule[i].violating_records += 1;
                }
                for v in local.result.violations {
                    out.push(&v.path, v.kind, v.actual_value.as_deref());
                }
                out.result.truncated |= local.result.truncated;
                if !summary && out.done() {
                    break;
                }
            }
        }
        if summary {
            self.summary.checked += 1;
            self.summary.valid += u64::from(out.result.valid);
            self.summary.invalid += u64::from(!out.result.valid);
            self.summary.fs_stats_performed = self.fs.stats_performed;
        }
        Ok(out.result)
    }
}

fn parent_scope(r: &Rule<'_>, s: usize, scope: &Slots) -> Slots {
    let Some(parent) = r.parent else {
        return scope.clone();
    };
    let store = parent.segments()[s].store.as_flat();
    let mut objects = store.get(&ScalarKey::EmptyObject).unwrap_or_default();
    if let Some(nonempty) = store.get(&ScalarKey::NonEmptyObject) {
        objects.union(&nonempty);
    }
    objects.intersect(scope);
    objects
}

fn empty_arrays(seg: &FieldSegment, scope: &Slots, n: &plan::Node) -> Slots {
    let mut slots = Slots::default();
    if n.field.array.as_ref().unwrap().min_items == Some(1) {
        slots = seg
            .store
            .as_flat()
            .get(&ScalarKey::EmptyArray)
            .unwrap_or_default();
        slots.intersect(scope);
    }
    slots
}
fn indexed_counts(
    r: &Rule<'_>,
    n: &plan::Node,
    scope: &[Slots],
    strict: bool,
    cancel: &CancelToken,
) -> Result<Counts, Error> {
    let field = r.field.unwrap();
    if let Some(prefix) = r.content_host_len {
        unique::content_duplicates(field, scope, &n.extract_steps[prefix..], strict, cancel)
    } else {
        unique::duplicates(field, scope, strict, cancel)
    }
}
fn duplicate_slots(
    seg: &FieldSegment,
    scope: &Slots,
    counts: &Counts,
    strict: bool,
    cancel: &CancelToken,
) -> Result<Slots, Error> {
    let mut bad = Slots::default();
    let store = seg.store.as_flat();
    for i in 0..store.len() as usize {
        cancel.check_stride(i)?;
        if unique::canonical(
            flat::decode_key(store.key_slice(i)),
            &seg.relation_targets,
            strict,
        )
        .is_some_and(|k| counts.0.contains_key(&k))
        {
            bad.union(&flat::decode_slots(store.posting_slice(i)).intersected_with(scope));
        }
    }
    Ok(bad)
}

fn forward_key(seg: &FieldSegment, slot: u32, strict: bool) -> Option<plan::EnumKey> {
    let mut keys = Vec::new();
    seg.store.as_flat().forward_keys(slot, &mut keys);
    keys.pop()
        .and_then(|k| unique::canonical(k, &seg.relation_targets, strict))
}

fn duplicate_actual_value(key: &plan::EnumKey) -> Option<String> {
    match key {
        plan::EnumKey::Relation(collection, id) => Some(format!("{collection}:{id}")),
        plan::EnumKey::Scalar(scalar) => match scalar {
            ScalarKey::Bool(v) => Some(v.to_string()),
            ScalarKey::Number(n) => Some(n.to_decimal_string()),
            ScalarKey::String(s)
            | ScalarKey::Id(s)
            | ScalarKey::Url(s)
            | ScalarKey::Email(s)
            | ScalarKey::File(s)
            | ScalarKey::Directory(s) => Some(s.clone()),
            ScalarKey::Date(v) => Some(v.to_string()),
            ScalarKey::Time(v) => Some(v.to_string()),
            ScalarKey::Datetime(v) => Some(v.to_string()),
            ScalarKey::Ip(v) => Some(v.to_string()),
            _ => None,
        },
    }
}

fn indexed_report(
    r: &Rule<'_>,
    s: usize,
    slot: u32,
    v: &mut Validator<'_>,
    out: &mut Collector,
) -> Result<(), Error> {
    let seg = &r.field.unwrap().segments()[s];
    let n = &v.schema.nodes[r.node];
    if r.check == Check::Required {
        report_missing_required(r, seg, s, slot, n, out);
        return Ok(());
    }
    let store = seg.store.as_flat();
    let mut keys = Vec::new();
    if seg.has_terminal_array && store.contains_key_slot(&ScalarKey::NonEmptyArray, slot) {
        keys.push(ScalarKey::NonEmptyArray);
    } else {
        store.forward_keys(slot, &mut keys);
    }
    for k in keys {
        if r.check == Check::Array {
            if k == ScalarKey::EmptyArray && n.field.array.as_ref().unwrap().min_items == Some(1) {
                out.push(
                    &n.path,
                    ViolationKind::ArrayLengthOutOfRange {
                        actual_len: 0,
                        min: Some(1),
                        max: None,
                    },
                    None,
                );
            }
        } else {
            index_eval::check_key_into(&k, seg, v, r.node, out)?;
        }
    }
    Ok(())
}

fn report_missing_required(
    r: &Rule<'_>,
    seg: &FieldSegment,
    s: usize,
    slot: u32,
    n: &plan::Node,
    out: &mut Collector,
) {
    let missing = seg
        .present
        .as_ref()
        .is_some_and(|present| !present.contains(slot));
    let parent_is_object = r.parent.is_none_or(|parent| {
        let store = parent.segments()[s].store.as_flat();
        store.contains_key_slot(&ScalarKey::EmptyObject, slot)
            || store.contains_key_slot(&ScalarKey::NonEmptyObject, slot)
    });
    if missing && parent_is_object {
        out.push(&n.path, ViolationKind::MissingRequired, None);
    }
}

impl Execution<'_> {
    pub fn summarize_segment(&mut self, segment: usize, scope: &Slots, bad: &Slots) {
        self.summary.checked += scope.len();
        self.summary.invalid += bad.len();
        self.summary.valid += scope.len() - bad.len();
        self.summary.fs_stats_performed = self.fs.stats_performed;
        for (i, failed) in self.failed.iter().enumerate() {
            if let Some(mask) = failed.get(segment) {
                self.summary.by_rule[i].violating_records += mask.len();
            }
        }
    }
}
