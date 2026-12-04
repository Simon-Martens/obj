//! Establish certain and possible matches from indexes before requesting source bytes.
use super::{plan::Plan, term::BoundTerm};
use crate::{
    Error, Query, Record, Term, helpers::TextFinder, ingestion::FileHit, model::ScalarKey,
    storage::Slots,
};
use std::{borrow::Cow, sync::Arc};

/// A leaf's posting set in one segment. An absent set requires source verification.
#[derive(Clone)]
pub(crate) enum Evidence {
    Scan,
    Exact(Slots),
    Candidates(Slots),
}

impl Evidence {
    pub(super) fn truth(&self, slot: u32) -> Option<bool> {
        match self {
            Self::Scan => None,
            Self::Exact(set) => Some(set.contains(slot)),
            Self::Candidates(set) => {
                if set.contains(slot) {
                    None
                } else {
                    Some(false)
                }
            }
        }
    }
}

/// In a positive conjunction every previous indexed leaf is a necessary condition.
/// A single field posting can be lent directly to the text index.
fn conjunction_input(terms: &[Evidence]) -> Option<Cow<'_, Slots>> {
    let mut sets = terms.iter().filter_map(|term| match term {
        Evidence::Exact(s) | Evidence::Candidates(s) => Some(s),
        Evidence::Scan => None,
    });
    let mut input = Cow::Borrowed(sets.next()?);
    for s in sets {
        if input.is_empty() {
            break;
        }
        input.to_mut().intersect(s);
    }
    Some(input)
}

/// Per-leaf segment facts obtained by querying the related collections.
#[derive(Default)]
pub(super) struct ResolvedRelations {
    pub(super) selected: Option<Arc<[Slots]>>,
    pub(super) deferred: Option<super::relation_cache::DeferredComparisons>,
    pub(super) scanned: u64,
    pub(super) opened: u64,
    pub(super) tables: Vec<Option<Arc<super::relation::RelationTruthTable>>>,
    pub(super) evidence: Vec<Option<Vec<Evidence>>>,
}

/// Query-wide immutable state owned by the asynchronous scan workers.
pub(crate) struct FileFilter {
    pub(super) tables: Vec<Option<Arc<super::relation::RelationTruthTable>>>,
    selected: Option<Arc<[Slots]>>,
    now: i128,
    pub(super) sort_bounds: crate::storage::SortBounds,
    pub(super) compiled: Arc<[super::collation::CompiledSort]>,
    pub(crate) cancel: crate::CancelToken,
    pub query: Arc<Query<'static>>,
    pub(super) expr: super::plan::FilterExpr,
    evidence: Vec<Vec<Evidence>>,
    pub(super) collection_excluded: bool,
    pub(super) metadata: super::metadata::Metadata,
    finders: Vec<Option<TextFinder>>,
}
impl FileFilter {
    pub(super) fn new_with_relations<L: crate::FileLoader>(
        mut query: Arc<Query<'static>>,
        plan: &Plan<'_>,
        collection: &crate::FileCollection<L>,
        relations: &ResolvedRelations,
        cancel: &crate::CancelToken,
    ) -> Result<Self, Error> {
        cancel.check()?;
        if plan.has_macros {
            // Workers reborrow their query. Replace relative operands with the
            // values already resolved by the plan before sharing it with them.
            let mut leaves = plan.terms.iter().map(|t| t.predicate);
            freeze_operands(&mut Arc::make_mut(&mut query).terms, &mut leaves);
            debug_assert!(leaves.next().is_none());
        }
        let expr = plan.expr.clone();
        let positive_conjunction = expr.is_positive_conjunction();
        let metadata = collection.metadata_context();
        let constants = eval_collection_constants(plan, &metadata)?;
        let collection_excluded = positive_conjunction && constants.contains(&Some(false));
        let evidence = if collection_excluded || relations.selected.is_some() {
            Vec::new()
        } else {
            let ids = eval_record_ids(plan, collection);
            collection
                .segments
                .iter()
                .map(|range| {
                    cancel.check()?;
                    segment_evidence(
                        cancel,
                        plan,
                        collection,
                        *range,
                        positive_conjunction,
                        &metadata,
                        &constants,
                        &ids,
                        relations,
                    )
                })
                .collect::<Result<_, Error>>()?
        };
        let finders = build_finders(plan)?;
        assert!(
            collection_excluded
                || relations.selected.is_some()
                || evidence.len() == collection.segments.len()
        );
        Ok(Self {
            selected: relations.selected.clone(),
            tables: relations.tables.clone(),
            sort_bounds: plan.sort_bounds.clone(),
            compiled: plan.compiled.clone(),
            now: plan.now,
            cancel: cancel.clone(),
            query,
            expr,
            collection_excluded,
            evidence,
            metadata,
            finders,
        })
    }

    pub fn bindings(&self) -> Result<Vec<BoundTerm<'_>>, Error> {
        // The plan already bounded the tree. Reborrow predicate literals for this worker
        // and share the compiled automata created when the file query was planned.
        fn visit<'a>(
            term: &'a Term,
            finders: &[Option<TextFinder>],
            out: &mut Vec<BoundTerm<'a>>,
            now: i128,
        ) -> Result<(), Error> {
            match term {
                Term::And(parts) | Term::Or(parts) => {
                    for part in parts {
                        visit(part, finders, out, now)?;
                    }
                }
                Term::Not(inner) => visit(inner, finders, out, now)?,
                Term::FtsRegex { index, .. } => {
                    let regex = finders[out.len()]
                        .as_ref()
                        .and_then(TextFinder::compiled)
                        .expect("planned regex");
                    out.push(BoundTerm::Regex {
                        regex: regex.clone(),
                        index: index.as_deref(),
                    });
                }
                _ => out.push(BoundTerm::bind_with(term, now)?),
            }
            Ok(())
        }
        let mut terms = Vec::with_capacity(self.finders.len());
        for term in &self.query.terms {
            visit(term, &self.finders, &mut terms, self.now)?;
        }
        Ok(terms)
    }

    /// Bind inline-object relation terms once per scan worker.
    pub(crate) fn local_bindings(
        &self,
    ) -> Result<Vec<Option<super::relation::BoundLocal<'_>>>, Error> {
        self.tables
            .iter()
            .map(|table| match table {
                Some(table) => table.bind_local(),
                None => Ok(None),
            })
            .collect()
    }

    /// Evaluate non-column leaves using worker-reused bindings and scratch buffers while the
    /// loader's borrowed record and custom FTS extractors are available.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_column_inputs(
        &self,
        bindings: &[BoundTerm<'_>],
        local_bindings: &[Option<super::relation::BoundLocal<'_>>],
        hit: &FileHit<'_>,
        row: &dyn Record,
        columns: &[bool],
        truth: &mut [Option<bool>],
        scratch: &mut super::TextScratch,
    ) -> Result<Option<bool>, Error> {
        assert_eq!(bindings.len(), columns.len());
        assert_eq!(bindings.len(), truth.len());
        truth.fill(None);
        self.expr.eval_partial(&mut |i| {
            if columns[i] {
                return Ok(None);
            }
            let handle = hit.handle;
            let matched = if let Some(b) = self.evidence[handle.segment][i].truth(handle.slot) {
                b
            } else if let Some(Some(table)) = self.tables.get(i) {
                let local = local_bindings.get(i).and_then(Option::as_ref);
                table.matches_bound(row, local, &mut scratch.fold)?
            } else {
                match &bindings[i] {
                    BoundTerm::Predicate(p) if p.has_metadata() => {
                        self.metadata.matches(p, hit, row, &mut scratch.fold)?
                    }
                    term => term.matches(row, scratch)?,
                }
            };
            truth[i] = Some(matched);
            Ok(Some(matched))
        })
    }

    pub fn bounds(&self, s: usize, count: u32) -> (Slots, Slots) {
        if let Some(selected) = &self.selected {
            return (selected[s].clone(), selected[s].clone());
        }
        self.expr.bounds(&self.evidence[s], count)
    }
}

fn build_finders(plan: &Plan<'_>) -> Result<Vec<Option<TextFinder>>, Error> {
    plan.terms
        .iter()
        .map(|t| match t.predicate {
            BoundTerm::Regex { regex: r, .. } => Ok(Some(TextFinder::regex(r.clone()))),
            BoundTerm::Fts(n) => TextFinder::new(n.literal, n.case).map(Some),
            _ => Ok(None),
        })
        .collect()
}

fn freeze_operands<'a>(
    terms: &mut [Term<'static>],
    leaves: &mut impl Iterator<Item = &'a BoundTerm<'a>>,
) {
    use super::{Operand, term::BoundValue};
    for term in terms {
        match term {
            Term::And(children) | Term::Or(children) => freeze_operands(children, leaves),
            Term::Not(inner) => freeze_operands(std::slice::from_mut(inner.as_mut()), leaves),
            term => {
                let leaf = leaves.next().expect("bound term in source order");
                if let Term::Predicate {
                    operand: Operand::Literal(value),
                    ..
                } = term
                    && matches!(value, crate::Literal::TemporalMacro(_))
                    && let BoundTerm::Predicate(p) = leaf
                {
                    *value = match p.literal().expect("resolved temporal literal") {
                        BoundValue::Datetime(v) => crate::Literal::Datetime(*v),
                        BoundValue::DatePeriod(v) => crate::Literal::DatePeriod(*v),
                        BoundValue::Number(v) => {
                            crate::Literal::Number(v.to_decimal_string().into())
                        }
                        _ => unreachable!("temporal resolution result"),
                    };
                }
            }
        }
    }
}

/// Evaluate `@record.collection` literal predicates once for the entire collection.
fn eval_collection_constants(
    plan: &Plan<'_>,
    metadata: &super::metadata::Metadata,
) -> Result<Vec<Option<bool>>, Error> {
    let mut scratch = String::new();
    plan.terms
        .iter()
        .map(|term| {
            if let BoundTerm::Predicate(p) = term.predicate
                && p.left_meta == Some(crate::MetadataField::RecordCollection)
                && p.literal().is_some()
            {
                p.matches(&metadata.collection(), &mut scratch).map(Some)
            } else {
                Ok(None)
            }
        })
        .collect()
}

/// Resolve exact `@record.id = "..."` predicates via the catalog's ID hash index.
fn eval_record_ids<L: crate::FileLoader>(
    plan: &Plan<'_>,
    collection: &crate::FileCollection<L>,
) -> Vec<Option<std::collections::HashMap<usize, Slots>>> {
    plan.terms
        .iter()
        .map(|term| {
            let BoundTerm::Predicate(p) = term.predicate else {
                return None;
            };
            if p.left_meta != Some(crate::MetadataField::RecordId)
                || p.comparison != crate::Comparison::Eq
            {
                return None;
            }
            let Some(super::term::BoundValue::Text(id)) = p.literal() else {
                return None;
            };
            let mut slots = std::collections::HashMap::<usize, Slots>::new();
            for hit in collection.catalog.metadata(id) {
                slots
                    .entry(hit.handle.segment)
                    .or_default()
                    .insert(hit.handle.slot);
            }
            Some(slots)
        })
        .collect()
}

/// Once a necessary term excludes a segment, every row in that conjunction is decided.
#[allow(clippy::too_many_arguments)]
fn segment_evidence<L: crate::FileLoader>(
    cancel: &crate::CancelToken,
    plan: &Plan<'_>,
    collection: &crate::FileCollection<L>,
    range: crate::segmentation::SegmentRange,
    positive_conjunction: bool,
    metadata: &super::metadata::Metadata,
    constants: &[Option<bool>],
    ids: &[Option<std::collections::HashMap<usize, Slots>>],
    relations: &ResolvedRelations,
) -> Result<Vec<Evidence>, Error> {
    assert_eq!(constants.len(), plan.terms.len());
    assert_eq!(ids.len(), plan.terms.len());
    let mut terms = Vec::with_capacity(plan.terms.len());
    let mut prefix = 0;
    let segment = range.index() as usize;
    let raw = collection.catalog.raw_slots(segment).is_some();
    let mut scratch = String::new();
    for (i, term) in plan.terms.iter().enumerate() {
        cancel.check()?;
        let proof = match term_evidence(
            cancel,
            term,
            collection,
            range,
            raw,
            positive_conjunction,
            metadata,
            constants[i],
            ids[i].as_ref(),
            relations.evidence.get(i).and_then(Option::as_deref),
            (&terms[prefix..], &mut prefix, terms.len()),
            &mut scratch,
        )? {
            Some(ev) => ev,
            None => break,
        };
        if positive_conjunction && matches!(&proof, Evidence::Exact(s) if s.is_empty()) {
            break;
        }
        terms.push(proof);
    }
    terms.resize_with(plan.terms.len(), || Evidence::Exact(Slots::default()));
    Ok(terms)
}

#[allow(clippy::too_many_arguments)]
fn term_evidence<L: crate::FileLoader>(
    cancel: &crate::CancelToken,
    term: &super::plan::PlannedTerm<'_>,
    collection: &crate::FileCollection<L>,
    range: crate::segmentation::SegmentRange,
    raw: bool,
    positive_conjunction: bool,
    metadata: &super::metadata::Metadata,
    constant: Option<bool>,
    ids: Option<&std::collections::HashMap<usize, Slots>>,
    relation: Option<&[Evidence]>,
    (prior, prefix, term_pos): (&[Evidence], &mut usize, usize),
    scratch: &mut String,
) -> Result<Option<Evidence>, Error> {
    let segment = range.index() as usize;
    if let Some(segments) = relation {
        return Ok(Some(segments[segment].clone()));
    }
    let indexed =
        term.access.as_ref().ok().filter(|(index, _)| {
            segment < collection.indexes[*index].info.covered_segments as usize
        });
    Ok(Some(match indexed {
        Some(_) if raw && is_root_data_predicate(term.predicate) => Evidence::Scan,
        Some((_, prepared)) => {
            return indexed_term_evidence(
                prepared,
                segment,
                positive_conjunction,
                prior,
                prefix,
                term_pos,
            );
        }
        _ if let Some(matched) = constant => Evidence::Exact(if matched {
            Slots::all(range.count())
        } else {
            Slots::default()
        }),
        _ if let Some(slots) = ids => {
            Evidence::Exact(slots.get(&segment).cloned().unwrap_or_default())
        }
        _ if let BoundTerm::Predicate(p) = term.predicate
            && p.catalog_only() =>
        {
            catalog_term_evidence(
                cancel,
                p,
                collection,
                range,
                positive_conjunction,
                metadata,
                (prior, prefix, term_pos),
                scratch,
            )?
        }
        _ => Evidence::Scan,
    }))
}

fn is_root_data_predicate(term: &BoundTerm<'_>) -> bool {
    matches!(
        term,
        BoundTerm::Predicate(p) if p.left_meta.is_none() && p.path.0.is_empty()
    )
}

#[allow(clippy::too_many_arguments)]
fn catalog_term_evidence<L: crate::FileLoader>(
    cancel: &crate::CancelToken,
    predicate: &super::predicate::Predicate<'_>,
    collection: &crate::FileCollection<L>,
    range: crate::segmentation::SegmentRange,
    positive_conjunction: bool,
    metadata: &super::metadata::Metadata,
    (prior, prefix, term_pos): (&[Evidence], &mut usize, usize),
    scratch: &mut String,
) -> Result<Evidence, Error> {
    let input = positive_conjunction
        .then(|| conjunction_input(prior))
        .flatten();
    let slots = catalog_predicate_slots(
        cancel,
        predicate,
        collection,
        range,
        metadata,
        input.as_deref(),
        scratch,
    )?;
    if input.is_some() {
        *prefix = term_pos;
    }
    Ok(Evidence::Exact(slots))
}

/// Probe one covered index term; returns `None` when a positive conjunction empties early.
fn indexed_term_evidence(
    prepared: &crate::storage::Prepared<'_>,
    segment: usize,
    positive_conjunction: bool,
    prior: &[Evidence],
    prefix: &mut usize,
    term_pos: usize,
) -> Result<Option<Evidence>, Error> {
    let input = if positive_conjunction && prepared.accepts_input() {
        conjunction_input(prior)
    } else {
        None
    };
    if input.as_deref().is_some_and(Slots::is_empty) {
        return Ok(None);
    }
    let slots = prepared
        .lookup(segment, input.as_deref())?
        .ok_or_else(|| Error::Storage("missing covered segment".into()))?
        .into_owned();
    if positive_conjunction && slots.is_empty() {
        return Ok(None);
    }
    if input.is_some() {
        // This result includes the prefix used as input to the index.
        *prefix = term_pos;
    }
    Ok(Some(if prepared.needs_verify() {
        Evidence::Candidates(slots)
    } else {
        Evidence::Exact(slots)
    }))
}

/// Evaluate a catalog-only metadata predicate over either surviving `input` slots or the segment.
fn catalog_predicate_slots<L: crate::FileLoader>(
    cancel: &crate::CancelToken,
    predicate: &super::predicate::Predicate<'_>,
    collection: &crate::FileCollection<L>,
    range: crate::segmentation::SegmentRange,
    metadata: &super::metadata::Metadata,
    input: Option<&Slots>,
    scratch: &mut String,
) -> Result<Slots, Error> {
    assert!(predicate.catalog_only());
    if predicate.left_meta == Some(crate::MetadataField::RecordRaw)
        && predicate.modifier.is_none()
        && let Some(super::term::BoundValue::Bool(value)) = predicate.literal()
        && matches!(
            predicate.comparison,
            crate::Comparison::Eq | crate::Comparison::Ne
        )
    {
        let mask = collection.catalog.raw_slots(range.index() as usize);
        let want_raw = *value == (predicate.comparison == crate::Comparison::Eq);
        return Ok(if want_raw {
            mask.map_or_else(Slots::default, |slots| {
                input.map_or_else(|| slots.clone(), |i| slots.intersected_with(i))
            })
        } else {
            let mut slots = input.cloned().unwrap_or_else(|| Slots::all(range.count()));
            if let Some(raw) = mask {
                slots.subtract(raw);
            }
            slots
        });
    }
    if predicate.left_meta == Some(crate::MetadataField::RecordTags)
        && predicate.right_meta.is_none()
        && matches!(predicate.modifier, None | Some(crate::Modifier::Lower))
        && let Some(value) = predicate.literal()
        && let Some(mut slots) = eval_record_tag_predicate(
            predicate,
            value,
            collection.catalog.tag_index(range.index() as usize),
            range.count(),
            scratch,
        )?
    {
        if let Some(input) = input {
            slots.intersect(input);
        }
        return Ok(slots);
    }
    let mut slots = Slots::default();
    let mut checked = 0;
    let mut check = |slot: u32| -> Result<(), Error> {
        cancel.check_stride(checked)?;
        checked += 1;
        let hit = collection.catalog.hit(range.ordinal(slot));
        if metadata.matches(predicate, &hit, &crate::Literal::Null, scratch)? {
            slots.insert(slot);
        }
        Ok(())
    };
    if let Some(input) = input {
        for slot in input.iter() {
            check(slot)?;
        }
    } else {
        for slot in 0..range.count() {
            check(slot)?;
        }
    }
    assert!(slots.len() <= u64::from(range.count()));
    Ok(slots)
}

/// Resolve scalar predicates against each distinct name once. Array equality preserves order.
fn eval_record_tag_predicate(
    predicate: &super::predicate::Predicate<'_>,
    value: &super::term::BoundValue<'_>,
    index: Option<&crate::storage::tags::TagIndex>,
    count: u32,
    scratch: &mut String,
) -> Result<Option<Slots>, Error> {
    use super::term::BoundValue;
    use crate::{Comparison, Literal, Quantifier};
    if let BoundValue::Container(lit) = value {
        let empty_array = matches!(lit,Literal::Array(items) if items.is_empty());
        if matches!(lit,Literal::Array(items) if !items.is_empty()) {
            return Ok(None);
        }
        let mut slots = Slots::default();
        if empty_array {
            let tagged = index.map_or_else(Slots::default, |tags| tags.any_tagged());
            match predicate.comparison {
                Comparison::Eq => {
                    slots = Slots::all(count);
                    slots.subtract(&tagged);
                }
                Comparison::Ne => slots = tagged,
                _ => {}
            }
        } else if predicate.comparison == Comparison::Ne {
            slots = Slots::all(count);
        }
        return Ok(Some(slots));
    }
    let Some(index) = index else {
        return Ok(Some(Slots::default()));
    };
    if predicate.comparison == Comparison::Eq
        && predicate.quantifier == Quantifier::Any
        && let BoundValue::Text(tag) = value
    {
        return Ok(Some(index.slots(tag).cloned().unwrap_or_default()));
    }
    let matched = index
        .directory()
        .names()
        .iter()
        .map(|name| {
            super::predicate::literal_event_matches(
                crate::Event::Text(name),
                predicate.comparison,
                value,
                scratch,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut matches = matched.into_iter();
    let mut next = |_: &str| matches.next().unwrap();
    Ok(Some(match predicate.quantifier {
        Quantifier::Any => index.matching(&mut next),
        Quantifier::All => index.all_matching(&mut next),
    }))
}

/// Keys required in this scan pass. Suffix scans receive already verified ordinals.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScanSort {
    None,
    All,
    SuffixOnly(usize),
}

/// All residual predicates and the optional sort for one borrowed candidate.
pub struct ScanQuery<'a> {
    // Worker-owned buffers for loaders using the default decode-and-evaluate path.
    pub(crate) worker_text: Option<&'a mut super::TextScratch>,
    pub(crate) filter: &'a FileFilter,
    pub(crate) bindings: &'a [BoundTerm<'a>],
    pub(crate) local_bindings: &'a [Option<super::relation::BoundLocal<'a>>],
    pub(crate) segment: usize,
    pub(crate) slot: u32,
    pub(crate) sort: ScanSort,
    pub(crate) hit: FileHit<'a>,
}
/// The result of checking a candidate with its optional computed ordering key.
pub struct ScanResult(pub(crate) Option<Result<Box<[Option<ScalarKey>]>, Error>>);

impl<'a> ScanQuery<'a> {
    pub fn query(&self) -> &Query<'_> {
        &self.filter.query
    }
    pub fn hit(&self) -> &FileHit<'a> {
        &self.hit
    }

    /// Take the scan worker's reusable text scratch buffers if not already taken.
    /// Loaders overriding [`crate::FileLoader::scan`] can reuse this instead of storing
    /// a separate [`super::TextScratch`] in `Self::Scratch`.
    pub fn take_scratch(&mut self) -> Option<&'a mut super::TextScratch> {
        self.worker_text.take()
    }

    /// Evaluate all remaining conditions on this decoded record and extract a key if it matches.
    pub fn evaluate(
        &self,
        row: &dyn Record,
        scratch: &mut super::TextScratch,
    ) -> Result<ScanResult, Error> {
        self.evaluate_terms(row, |i| self.matches(i, row, scratch))
    }

    /// Verify text against the same decoded record used for field predicates and sorting.
    /// The callback receives the borrowed index name, or `None` for whole-record FTS.
    pub fn evaluate_with_text(
        &self,
        row: &dyn Record,
        scratch: &mut super::TextScratch,
        mut text: impl FnMut(Option<&str>, &TextFinder, &mut super::TextScratch) -> Result<bool, Error>,
    ) -> Result<ScanResult, Error> {
        self.evaluate_terms(row, |i| match &self.filter.finders[i] {
            Some(f) => text(self.bindings[i].fts_index(), f, scratch),
            None => self.matches_non_text(i, row, &mut scratch.fold),
        })
    }
    fn matches(
        &self,
        i: usize,
        row: &dyn Record,
        scratch: &mut super::TextScratch,
    ) -> Result<bool, Error> {
        if self.filter.finders[i].is_some() {
            return self.bindings[i].matches(row, scratch);
        }
        self.matches_non_text(i, row, &mut scratch.fold)
    }

    fn matches_non_text(
        &self,
        i: usize,
        row: &dyn Record,
        scratch: &mut String,
    ) -> Result<bool, Error> {
        assert!(self.filter.finders[i].is_none());
        if let Some(Some(table)) = self.filter.tables.get(i) {
            let local = self.local_bindings.get(i).and_then(Option::as_ref);
            return table.matches_bound(row, local, scratch);
        }
        match &self.bindings[i] {
            BoundTerm::Predicate(p) if p.has_metadata() => {
                self.filter.metadata.matches(p, &self.hit, row, scratch)
            }
            BoundTerm::Predicate(p) => p.matches(row, scratch),
            _ => unreachable!("text terms have a finder"),
        }
    }
    fn evaluate_terms(
        &self,
        row: &dyn Record,
        mut term: impl FnMut(usize) -> Result<bool, Error>,
    ) -> Result<ScanResult, Error> {
        if !matches!(self.sort, ScanSort::SuffixOnly(_)) {
            let matched =
                if let Some(selected) = &self.filter.selected {
                    selected[self.segment].contains(self.slot)
                } else {
                    self.filter.expr.matches(
                        &mut |i| match self.filter.evidence[self.segment][i].truth(self.slot) {
                            Some(yes) => Ok(yes),
                            None => term(i),
                        },
                    )?
                };
            if !matched {
                return Ok(ScanResult(None));
            }
        }
        let sorts = match self.sort {
            ScanSort::None => &[][..],
            ScanSort::All => &self.filter.query.sort,
            ScanSort::SuffixOnly(n) => &self.filter.query.sort[n..],
        };
        // Keep errors until pagination establishes that ordering is required.
        let keys = sorts
            .iter()
            .map(|sort| {
                let mut key = None;
                if let Some(field) = sort.path.metadata() {
                    return self.filter.metadata.key(field, &self.hit);
                }
                sort.path.data().expect("data sort").visit(row, |value| {
                    let scalar = ScalarKey::sort_key(value)?;
                    if scalar.is_container() {
                        return Err(Error::ContainerSortKey {
                            ordinal: self.hit.ordinal,
                        });
                    }
                    key = Some(scalar);
                    Ok(())
                })?;
                Ok(key)
            })
            .collect();
        Ok(ScanResult(Some(keys)))
    }
}
