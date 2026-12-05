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
            if r.check == Check::Unique
                && r.route == ValidationRoute::RecordScan
                && let Some(key) = scan_rule::key_at(
                    record,
                    &self.schema.nodes[r.node].path,
                    self.options.strict_scalar_tags,
                )?
            {
                *self.counts[i].0.entry(key).or_default() += 1;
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
                self.counts[i] = unique::duplicates(
                    r.field.unwrap(),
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
                    let bad = match r.check {
                        Check::Required => index_eval::missing(seg, &parent_scope(r, s, scope)),
                        Check::Array => empty_arrays(seg, scope, &self.schema.nodes[r.node]),
                        Check::Value if r.route == ValidationRoute::IndexBitmap => {
                            index_eval::type_bitmap(
                                seg,
                                scope,
                                &self.schema.nodes[r.node],
                                self.options,
                                cancel,
                            )?
                        }
                        Check::Value => index_eval::dictionary(
                            seg,
                            scope,
                            &self.schema.nodes[r.node],
                            self.options,
                            &mut self.fs,
                            self.relations,
                            cancel,
                        )?,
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
        let key = if r.route == ValidationRoute::RecordScan {
            scan_rule::key_at(
                record.ok_or(Error::InvalidRecordRange)?,
                &n.path,
                self.options.strict_scalar_tags,
            )?
        } else {
            forward_key(
                &r.field.unwrap().segments()[s],
                slot,
                self.options.strict_scalar_tags,
            )
        };
        if let Some(count) = key
            .as_ref()
            .and_then(|k| self.counts[i].0.get(k))
            .filter(|n| **n > 1)
        {
            local.push(
                &n.path,
                ViolationKind::DuplicateValue {
                    occurrences: *count,
                },
                None,
            );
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
            let n = &self.schema.nodes[r.node];
            let mut local = Collector::new(self.options, short)?;
            if r.check == Check::Unique {
                self.report_duplicate(i, s, slot, record, &mut local)?;
            } else if r.route == ValidationRoute::RecordScan {
                let mut v = Validator {
                    schema: self.schema,
                    options: self.options,
                    fs: &mut self.fs,
                    relations: self.relations,
                };
                scan_rule::scan(
                    &mut v,
                    r,
                    record.ok_or(Error::InvalidRecordRange)?,
                    &mut local,
                )?;
            } else {
                indexed_report(
                    r,
                    s,
                    slot,
                    n,
                    self.options,
                    &mut self.fs,
                    self.relations,
                    &mut local,
                )?;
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

#[allow(clippy::too_many_arguments)]
fn indexed_report(
    r: &Rule<'_>,
    s: usize,
    slot: u32,
    n: &plan::Node,
    options: &SchemaOptions,
    fs: &mut FsStatCache,
    relations: Option<&dyn RelationLookup>,
    out: &mut Collector,
) -> Result<(), Error> {
    let seg = &r.field.unwrap().segments()[s];
    if r.check == Check::Required {
        if seg
            .present
            .as_ref()
            .is_some_and(|present| !present.contains(slot))
            && r.parent.is_none_or(|parent| {
                let store = parent.segments()[s].store.as_flat();
                store.contains_key_slot(&ScalarKey::EmptyObject, slot)
                    || store.contains_key_slot(&ScalarKey::NonEmptyObject, slot)
            })
        {
            out.push(&n.path, ViolationKind::MissingRequired, None);
        }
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
            let mut bytes = Vec::new();
            flat::encode_key(&k, &mut bytes);
            if let Some(kind) = index_eval::key_failure(&bytes, seg, n, options, fs, relations)? {
                let val = if k.is_container() {
                    None
                } else {
                    Some(crate::storage::field::scalar_key_to_value(
                        &k,
                        &seg.relation_targets,
                    ))
                };
                out.push(
                    &n.path,
                    kind,
                    val.as_ref().and_then(|v| match v {
                        crate::Value::Number(n) => Some(n.as_ref()),
                        v => v.scalar_text(),
                    }),
                );
            }
        }
    }
    Ok(())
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
