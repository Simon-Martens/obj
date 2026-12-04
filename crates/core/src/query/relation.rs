//! Resolve target predicates before probing the source collection's reverse postings.
use super::{
    file_filter::{Evidence, ResolvedRelations},
    plan,
    predicate::{self, Flatten},
    term::BoundTerm,
};
use crate::{
    CancelToken, Comparison, Error, Event, FileCollection, FileIndex, IndexLoader, IndexTarget,
    Literal, Modifier, Operand, Path, PathStep, Quantifier, Query, Record, Target, Term,
    diagnostics::AccessRoute,
    ingestion::CollectionId,
    storage::{Slots, relations::RelationTargets},
};
use std::{collections::HashSet, sync::Arc};

pub(super) const RELATION_HOP_MAX: usize = 8;
const _: () = assert!(RELATION_HOP_MAX > 0 && RELATION_HOP_MAX <= 16);
const REVERSE_DISQUALIFY_CAP: usize = 1024;

/// The first relation encountered along a traversal; the tail always consumes another key.
struct Hop<'a> {
    prefix: &'a [PathStep],
    tail: &'a [PathStep],
    targets: Vec<CollectionId>,
    field: Option<usize>,
    mixed: bool,
    positional: bool,
}

pub(super) fn keys(steps: &[PathStep]) -> impl Iterator<Item = &str> {
    steps.iter().filter_map(|s| match s {
        PathStep::Key(name) => Some(name.as_str()),
        _ => None,
    })
}

fn positional(steps: &[PathStep]) -> bool {
    steps.iter().any(|s| matches!(s, PathStep::Index(_)))
}

fn split<'a, L: IndexLoader>(
    index: &FileIndex<L>,
    col: &'a FileCollection<L>,
    path: &'a [PathStep],
) -> Option<Hop<'a>> {
    for n in 1..path.len() {
        let (prefix, tail) = path.split_at(n);
        if !matches!(tail[0], PathStep::Key(_)) {
            continue;
        }
        let matches = |p: &Path| keys(&p.0).eq(keys(prefix));
        let mut observed = col.relations().filter(|(p, _)| matches(p));
        let Some((_, first)) = observed.next() else {
            continue;
        };
        let mut targets = first
            .iter()
            .filter_map(|name| index.collection_id(name))
            .collect::<Vec<_>>();
        for (_, other) in observed {
            targets.extend(other.iter().filter_map(|name| index.collection_id(name)));
        }
        targets.sort_unstable();
        targets.dedup();
        let field = col.indexes.iter().position(|idx| {
            let IndexTarget::Field(p) = &idx.info.target else {
                return false;
            };
            let implicit = p.0.iter().all(|s| matches!(s, PathStep::Key(_)));
            idx.info.covered_segments as usize == col.segments.len()
                && matches(p)
                && (implicit || p.0 == prefix)
        });
        let explicit_array = prefix.contains(&PathStep::Each)
            && field.is_some_and(
                |i| matches!(&col.indexes[i].info.target, IndexTarget::Field(p) if p.0 != prefix),
            );
        let mixed = field.map_or_else(
            || {
                !col.settings().auto_fts
                    || col.catalog.seen_paths.len() >= crate::storage::paths::SEEN_PATHS_MAX
                    || col.catalog.seen_paths.iter().any(|p| {
                        let mut rest = keys(&p.0);
                        keys(prefix).all(|key| rest.next() == Some(key)) && rest.next().is_some()
                    })
            },
            |i| col.indexes[i].field_index().unwrap().has_non_empty_object(),
        );
        return Some(Hop {
            prefix,
            tail,
            targets,
            field,
            mixed,
            positional: positional(prefix) || explicit_array,
        });
    }
    None
}

/// Original leaves in exactly the order used by the bound Boolean expression.
fn visit_leaves<'a>(
    terms: &'a [Term<'a>],
    depth: usize,
    visit: &mut impl FnMut(&'a Term<'a>) -> Result<(), Error>,
) -> Result<(), Error> {
    if depth > super::FILTER_DEPTH_MAX {
        return Err(Error::DepthLimit);
    }
    for term in terms {
        match term {
            Term::And(children) | Term::Or(children) => visit_leaves(children, depth + 1, visit)?,
            Term::Not(inner) => visit_leaves(std::slice::from_ref(inner), depth + 1, visit)?,
            term => visit(term)?,
        }
    }
    Ok(())
}

fn query_leaves<'a>(query: &'a Query<'_>) -> Result<Vec<&'a Term<'a>>, Error> {
    let mut leaves = Vec::new();
    visit_leaves(&query.terms, 0, &mut |t| {
        leaves.push(t);
        Ok(())
    })?;
    Ok(leaves)
}

fn operands<'a>(term: &'a Term<'_>) -> (Option<&'a Path>, Option<&'a Path>) {
    match term {
        Term::Predicate { path, operand, .. } | Term::ModifiedPredicate { path, operand, .. } => (
            path.data(),
            match operand {
                Operand::Field(t) => t.data(),
                _ => None,
            },
        ),
        _ => (None, None),
    }
}

fn tail_term(
    term: &Term<'_>,
    tail: &[PathStep],
    quant: Quantifier,
) -> Result<Term<'static>, Error> {
    let mut term = term.owned_filter_term(0)?;
    match &mut term {
        Term::Predicate {
            path, quantifier, ..
        }
        | Term::ModifiedPredicate {
            path, quantifier, ..
        } => {
            *path = Target::Data(Path(tail.to_vec()));
            *quantifier = quant;
        }
        _ => unreachable!("only predicates traverse relations"),
    }
    Ok(term)
}

/// True and disqualifying target identities are separate for universal comparisons.
#[derive(Default)]
struct IdMatches {
    pass: HashSet<Box<str>>,
    fail: HashSet<Box<str>>,
}

/// An immutable in-memory predicate used by scan workers and evidence collection.
pub(super) struct RelationTruthTable {
    pub(super) path: Path,
    targets: RelationTargets,
    matches: Vec<IdMatches>,
    local: Option<(Term<'static>, Term<'static>, Term<'static>)>,
    now: i128,
    quant: Quantifier,
    presence: Option<bool>,
}

fn contains_branch(term: &Term) -> bool {
    match term {
        Term::Or(_) | Term::Not(_) => true,
        Term::And(children) => children.iter().any(contains_branch),
        _ => false,
    }
}

fn tail_same_quant(term: &Term, tail: &[PathStep]) -> Result<Term<'static>, Error> {
    match term {
        Term::ModifiedPredicate { quantifier, .. } | Term::Predicate { quantifier, .. } => {
            tail_term(term, tail, *quantifier)
        }
        _ => unreachable!("predicate group"),
    }
}

/// Pre-bound local fallback terms for one worker to evaluate mixed inline objects once.
pub(crate) struct BoundLocal<'a> {
    any: predicate::Predicate<'a>,
    all: predicate::Predicate<'a>,
    nonempty: Vec<predicate::Predicate<'a>>,
}

impl RelationTruthTable {
    fn empty(path: &[PathStep], now: i128) -> Self {
        Self {
            path: Path(path.to_vec()),
            targets: Default::default(),
            matches: Vec::new(),
            local: None,
            now,
            quant: Quantifier::Any,
            presence: None,
        }
    }

    /// Bind inline-object terms once per scan worker instead of once per scanned record.
    pub(super) fn bind_local(&self) -> Result<Option<BoundLocal<'_>>, Error> {
        let Some((any, all, nonempty)) = &self.local else {
            return Ok(None);
        };
        let bind = |t| match BoundTerm::bind_with(t, self.now)? {
            BoundTerm::Predicate(p) => Ok::<_, Error>(p),
            _ => unreachable!("inline relation fallback uses only field predicates"),
        };
        let bound_nonempty = match nonempty {
            Term::Or(terms) => terms.iter().map(bind).collect::<Result<Vec<_>, _>>()?,
            t => vec![bind(t)?],
        };
        Ok(Some(BoundLocal {
            any: bind(any)?,
            all: bind(all)?,
            nonempty: bound_nonempty,
        }))
    }

    pub(super) fn matches(&self, row: &dyn Record, scratch: &mut String) -> Result<bool, Error> {
        let local = self.bind_local()?;
        self.matches_bound(row, local.as_ref(), scratch)
    }

    pub(super) fn matches_bound(
        &self,
        row: &dyn Record,
        local: Option<&BoundLocal<'_>>,
        scratch: &mut String,
    ) -> Result<bool, Error> {
        let mut pass = false;
        let mut fail = false;
        predicate::select(
            row,
            &self.path.0,
            Flatten::Recursive,
            &mut |item, header, _| {
                match header {
                    Some(Event::Relation { collection, id }) => {
                        if let Some(target) = self.targets.lookup(collection) {
                            let found = &self.matches[target as usize];
                            pass |= found.pass.contains(id);
                            fail |= found.fail.contains(id);
                        }
                    }
                    Some(Event::Object) => {
                        if let Some(local) = local {
                            pass |= local.any.matches(item, scratch)?;
                            if self.quant == Quantifier::All && self.presence.is_none() {
                                let mut selected = false;
                                for term in &local.nonempty {
                                    if term.matches(item, scratch)? {
                                        selected = true;
                                        break;
                                    }
                                }
                                fail |= selected && !local.all.matches(item, scratch)?;
                            }
                        }
                    }
                    _ => {}
                }
                Ok(())
            },
        )?;
        Ok(self
            .presence
            .map_or(pass && (self.quant == Quantifier::Any || !fail), |want| {
                pass == want
            }))
    }
}

/// A selected scalar is either null or unequal to null, including objects and mixed types.
fn nonempty(path: &[PathStep], whole: bool) -> Term<'static> {
    let path = Target::Data(Path(path.to_vec()));
    if whole {
        return Term::ModifiedPredicate {
            path,
            modifier: Modifier::Exists,
            comparison: Comparison::Eq,
            quantifier: Quantifier::Any,
            operand: Operand::Literal(Literal::Bool(true)),
        };
    }
    Term::Or(
        [Comparison::Eq, Comparison::Ne]
            .into_iter()
            .map(|comparison| Term::Predicate {
                path: path.clone(),
                comparison,
                quantifier: Quantifier::Any,
                operand: Operand::Literal(Literal::Null),
            })
            .collect(),
    )
}

/// Fluent query runner bound to one named collection inside a [`FileIndex`].
pub struct IndexQuery<'idx, 'name, L: IndexLoader> {
    index: &'idx FileIndex<L>,
    collection: &'name str,
    query: Arc<Query<'static>>,
    delivery: FileDelivery,
    evidence: Option<crate::EvidenceOptions>,
    raw: Option<crate::RawQueryOptions>,
    cancel: CancelToken,
}

impl<L: IndexLoader> FileIndex<L> {
    /// Start a fluent query execution against this file-backed collection.
    /// Defaults to [`FileDelivery::Locator`].
    pub fn query<'idx, 'name>(
        &'idx self,
        collection: &'name str,
        query: impl Into<Arc<Query<'static>>>,
    ) -> IndexQuery<'idx, 'name, L> {
        IndexQuery {
            index: self,
            collection,
            query: query.into(),
            delivery: FileDelivery::Locator,
            evidence: None,
            raw: None,
            cancel: crate::CancelToken::none(),
        }
    }

    /// Parse a query string and start a fluent query execution against this collection.
    pub fn parse_query<'idx, 'name>(
        &'idx self,
        collection: &'name str,
        input: &str,
    ) -> Result<IndexQuery<'idx, 'name, L>, Error> {
        Ok(self.query(collection, Query::parse(input)?))
    }
}

impl<'idx, L: IndexLoader> IndexQuery<'idx, '_, L> {
    /// Set the number of matching records to skip.
    pub fn offset(mut self, offset: u64) -> Self {
        Arc::make_mut(&mut self.query).offset = offset;
        self
    }

    /// Cap the number of records emitted in the page.
    pub fn limit(mut self, limit: u64) -> Self {
        Arc::make_mut(&mut self.query).limit = Some(limit);
        self
    }

    /// Set or clear the page limit.
    pub fn limit_opt(mut self, limit: Option<u64>) -> Self {
        Arc::make_mut(&mut self.query).limit = limit;
        self
    }

    /// Attach bounded match evidence to each emitted hit.
    pub fn evidence(mut self, options: crate::EvidenceOptions) -> Self {
        self.evidence = Some(options);
        self
    }

    /// Optionally attach match evidence to each emitted hit.
    pub fn evidence_opt(mut self, options: Option<crate::EvidenceOptions>) -> Self {
        self.evidence = options;
        self
    }

    /// Attach a cooperative cancellation token.
    pub fn cancel(mut self, cancel: &crate::CancelToken) -> Self {
        self.cancel = cancel.clone();
        self
    }

    /// Select which payloads to deliver.
    pub fn delivery(mut self, delivery: FileDelivery) -> Self {
        self.delivery = delivery;
        self
    }

    /// Include a separately paginated raw fallback section.
    pub fn raw(self, options: crate::RawQueryOptions) -> Self {
        self.raw_opt(Some(options))
    }

    /// Set or disable raw fallback delivery.
    pub fn raw_opt(mut self, options: Option<crate::RawQueryOptions>) -> Self {
        self.raw = options;
        self
    }

    /// Stream structured and raw hits to fallible callbacks.
    pub async fn try_for_each_with_raw<E>(
        self,
        emit: impl for<'b> FnMut(FileResult<'idx, 'b>) -> Result<(), E>,
        emit_raw: impl for<'b> FnMut(crate::RawFallbackResult<'idx, 'b>) -> Result<(), E>,
    ) -> Result<FileQuerySummary, ExecuteError<E>> {
        self.index
            .execute_sections_inner(
                self.collection,
                self.query,
                self.delivery,
                self.evidence,
                self.raw,
                &self.cancel,
                emit,
                emit_raw,
            )
            .await
    }

    /// Stream structured hits to fallible callbacks.
    pub async fn try_for_each<E>(
        self,
        emit: impl for<'b> FnMut(FileResult<'idx, 'b>) -> Result<(), E>,
    ) -> Result<FileQuerySummary, ExecuteError<E>> {
        self.try_for_each_with_raw(emit, |_| Ok(())).await
    }

    /// Stream structured and raw hits to infallible callbacks.
    pub async fn for_each_with_raw(
        self,
        mut emit: impl for<'b> FnMut(FileResult<'idx, 'b>),
        mut emit_raw: impl for<'b> FnMut(crate::RawFallbackResult<'idx, 'b>),
    ) -> Result<FileQuerySummary, Error> {
        match self
            .try_for_each_with_raw(
                |hit| {
                    emit(hit);
                    Ok::<_, std::convert::Infallible>(())
                },
                |hit| {
                    emit_raw(hit);
                    Ok(())
                },
            )
            .await
        {
            Ok(summary) => Ok(summary),
            Err(ExecuteError::Query(error)) => Err(error),
            Err(ExecuteError::Callback(never)) => match never {},
        }
    }

    /// Stream structured hits to infallible callbacks.
    pub async fn for_each(
        self,
        emit: impl for<'b> FnMut(FileResult<'idx, 'b>),
    ) -> Result<FileQuerySummary, Error> {
        self.for_each_with_raw(emit, |_| {}).await
    }

    /// Collect the requested page with owned payloads.
    pub async fn collect(self) -> Result<crate::FilePage, Error> {
        let mut hits = Vec::new();
        let mut raw = Vec::new();
        let summary = self
            .try_for_each_with_raw(
                |res| {
                    hits.push(crate::OwnedFileResult::from_borrowed(res)?);
                    Ok(())
                },
                |res| {
                    raw.push(crate::OwnedRawFallbackResult::from_borrowed(res));
                    Ok(())
                },
            )
            .await
            .map_err(|err| match err {
                ExecuteError::Query(e) | ExecuteError::Callback(e) => e,
            })?;
        assert_eq!(hits.len() as u64, summary.emitted);
        assert_eq!(raw.len() as u64, summary.raw_emitted);
        Ok(crate::FilePage { summary, hits, raw })
    }

    /// Count all structured matches.
    pub async fn count(self) -> Result<u64, Error> {
        let summary = self
            .delivery(FileDelivery::Locator)
            .limit(0)
            .evidence_opt(None)
            .raw_opt(None)
            .for_each(|_| {})
            .await?;
        assert_eq!(summary.emitted, 0);
        Ok(summary.total)
    }
}

impl<L: IndexLoader> FileIndex<L> {
    /// Execute `query` on collection `name` with `FileDelivery::Record` and stream results
    /// directly to JSON (supporting relation queries and optional match evidence).
    pub async fn export_json<W: std::io::Write>(
        &self,
        name: &str,
        query: impl Into<Arc<Query<'static>>>,
        options: &crate::JsonExportOptions,
        cancel: &crate::CancelToken,
        writer: &mut W,
    ) -> Result<crate::FileQuerySummary, crate::ExecuteError<crate::JsonExportError>> {
        let include_meta = options.include_metadata || options.evidence.is_some();
        let mut stream = crate::JsonStreamWriter::new(writer, options.format, options.relations);
        let summary = self
            .query(name, query)
            .delivery(crate::FileDelivery::Record)
            .evidence_opt(options.evidence)
            .cancel(cancel)
            .try_for_each(|res| stream.write_file_result(Some(name), &res, include_meta))
            .await?;
        stream.finish().map_err(crate::ExecuteError::Callback)?;
        Ok(summary)
    }

    pub(super) fn validate_path(
        &self,
        col: &FileCollection<L>,
        path: &[PathStep],
        depth: usize,
    ) -> Result<bool, Error> {
        let Some(hop) = split(self, col, path) else {
            return Ok(false);
        };
        if depth >= RELATION_HOP_MAX {
            return Err(Error::InvalidPredicate(
                "relation path exceeds maximum hop depth",
            ));
        }
        for &target_id in &hop.targets {
            let target = self.collection_by_id(target_id).expect("loaded target");
            self.validate_path(target, hop.tail, depth + 1)?;
        }
        Ok(true)
    }

    /// Whether a data path traverses a known relation in this snapshot.
    pub fn is_relation_path(&self, name: &str, path: &Path) -> Result<bool, Error> {
        let (col, related) = self.query_source(name)?;
        if related {
            self.validate_path(col, &path.0, 0)
        } else {
            Ok(false)
        }
    }

    fn relation_filters(&self, col: &FileCollection<L>, query: &Query) -> Result<bool, Error> {
        let mut related = false;
        visit_leaves(&query.terms, 0, &mut |term| {
            let (left, right) = operands(term);
            for p in [left, right].into_iter().flatten() {
                related |= self.validate_path(col, &p.0, 0)?;
            }
            Ok(())
        })?;
        Ok(related)
    }

    fn relation_query(&self, col: &FileCollection<L>, query: &Query) -> Result<bool, Error> {
        let mut related = self.relation_filters(col, query)?;
        for sort in &query.sort {
            if let Some(p) = sort.path.data() {
                related |= self.validate_path(col, &p.0, 0)?;
            }
        }
        Ok(related)
    }

    /// Describe source-side access without opening source or target files.
    pub fn explain(
        &self,
        name: &str,
        query: &Query,
    ) -> Result<crate::diagnostics::Explanation, Error> {
        let (col, has_relations) = self.query_source(name)?;
        let mut explanation = col.explain(query)?;
        if !has_relations || !self.relation_query(col, query)? {
            return Ok(explanation);
        }
        let mut terms = explanation.terms.iter_mut();
        visit_leaves(&query.terms, 0, &mut |term| {
            let explained = terms.next().expect("one explanation per bound leaf");
            let (left, right) = operands(term);
            if let Some(hop) = [left, right]
                .into_iter()
                .flatten()
                .find_map(|p| split(self, col, &p.0))
            {
                let cmp = matches!(
                    term,
                    Term::Predicate {
                        operand: Operand::Field(_),
                        ..
                    }
                );
                explained.route = self.describe_hop(col, &hop, term, cmp);
                explained.covered_segments = if explained.route.index().is_some() {
                    col.segments.len() as u32
                } else {
                    0
                };
            }
            Ok(())
        })?;
        if query.sort.iter().any(|s| {
            s.path
                .data()
                .is_some_and(|p| split(self, col, &p.0).is_some())
        }) {
            explanation.sort = crate::diagnostics::SortRoute::Computed;
        }
        Ok(explanation)
    }

    fn describe_hop(
        &self,
        col: &FileCollection<L>,
        hop: &Hop,
        term: &Term,
        cmp: bool,
    ) -> AccessRoute {
        let Some(index) = hop.field.filter(|_| !cmp && !hop.mixed) else {
            return AccessRoute::RelationScan;
        };
        let presence = matches!(
            term,
            Term::ModifiedPredicate {
                modifier: Modifier::Exists | Modifier::Null,
                ..
            }
        );
        let negative = matches!(
            term,
            Term::ModifiedPredicate {
                operand: Operand::Literal(Literal::Bool(b)),
                comparison,
                ..
            } if *b != (*comparison == Comparison::Eq)
        );
        if hop.positional && presence && negative {
            return AccessRoute::RelationScan;
        }
        let universal = matches!(
            term,
            Term::Predicate {
                quantifier: Quantifier::All,
                ..
            } | Term::ModifiedPredicate {
                quantifier: Quantifier::All,
                ..
            }
        );
        // Before lookup, the live target count upper-bounds the exclusion dictionary.
        let may_verify = universal
            && !presence
            && col.indexes[index].field_index().unwrap().is_multivalued()
            && hop
                .targets
                .iter()
                .map(|&id| {
                    self.collection_by_id(id)
                        .expect("loaded target")
                        .catalog
                        .len()
                })
                .sum::<usize>()
                > REVERSE_DISQUALIFY_CAP;
        if hop.positional || may_verify {
            AccessRoute::RelationCandidates { index }
        } else {
            AccessRoute::RelationExact { index }
        }
    }

    pub(super) async fn resolve(
        &self,
        col: &FileCollection<L>,
        query: &Query<'static>,
        depth: usize,
        evidence: bool,
        cancel: &CancelToken,
    ) -> Result<ResolvedRelations, Error> {
        let leaves = query_leaves(query)?;
        let mut relations = ResolvedRelations {
            tables: vec![None; leaves.len()],
            evidence: vec![None; leaves.len()],
            ..Default::default()
        };
        let mut columns = Vec::new();
        let positive = !query.terms.iter().any(contains_branch);
        for (i, term) in leaves.iter().enumerate() {
            cancel.check()?;
            if relations.tables[i].is_some() {
                continue;
            }
            let (left, right) = operands(term);
            if matches!(
                term,
                Term::Predicate {
                    operand: Operand::Field(_),
                    ..
                }
            ) && let Some(hop) = [left, right]
                .into_iter()
                .flatten()
                .find_map(|p| split(self, col, &p.0))
            {
                relations.evidence[i] = Some(vec![Evidence::Scan; col.segments.len()]);
                relations.tables[i] = Some(Arc::new(RelationTruthTable::empty(
                    hop.prefix,
                    plan::clock(query),
                )));
                columns.push((i, *term));
                continue;
            }
            if let Some(hop) = left.and_then(|p| split(self, col, &p.0)) {
                if depth >= RELATION_HOP_MAX {
                    return Err(Error::InvalidPredicate(
                        "relation path exceeds maximum hop depth",
                    ));
                }
                let (proof, table) = self
                    .resolve_group(
                        col,
                        hop,
                        i,
                        &leaves,
                        positive,
                        plan::clock(query),
                        depth,
                        cancel,
                        &mut relations,
                    )
                    .await?;
                relations.evidence[i] = Some(proof);
                relations.tables[i] = Some(Arc::new(table));
            }
        }
        if !columns.is_empty() {
            self.compare_columns(col, query, &mut relations, &columns, evidence, cancel)
                .await?;
        }
        Ok(relations)
    }

    #[allow(clippy::too_many_arguments)]
    async fn resolve_group(
        &self,
        col: &FileCollection<L>,
        hop: Hop<'_>,
        i: usize,
        leaves: &[&Term<'_>],
        positive: bool,
        now: i128,
        depth: usize,
        cancel: &CancelToken,
        relations: &mut ResolvedRelations,
    ) -> Result<(Vec<Evidence>, RelationTruthTable), Error> {
        let term = leaves[i];
        let group = if positive && self.can_group(col, &hop, term) {
            leaves[i + 1..]
                .iter()
                .enumerate()
                .filter_map(|(j, other)| {
                    let p = operands(other).0?;
                    let sibling = split(self, col, &p.0)?;
                    (sibling.prefix == hop.prefix && self.can_group(col, &sibling, other))
                        .then_some((i + 1 + j, *other, sibling.tail))
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };

        if group.is_empty() {
            self.resolve_literal(col, hop, term, now, depth, cancel, relations)
                .await
        } else {
            let mut terms = vec![tail_same_quant(term, hop.tail)?];
            for (j, other, tail) in group {
                terms.push(tail_same_quant(other, tail)?);
                relations.evidence[j] = Some(
                    col.segments
                        .iter()
                        .map(|s| Evidence::Exact(Slots::all(s.count())))
                        .collect(),
                );
                relations.tables[j] = Some(Arc::new(RelationTruthTable::empty(hop.prefix, now)));
            }
            let mut table = RelationTruthTable::empty(hop.prefix, now);
            for &id in &hop.targets {
                let (hits, scanned, opened) = self
                    .target_hits(id, Term::And(terms.clone()), now, depth, cancel)
                    .await?;
                relations.scanned += scanned;
                relations.opened += opened;
                let pass = hit_ids(self.collection_by_id(id).unwrap(), &hits, cancel)?;
                let name = self.collection_name(id).expect("loaded target");
                table.targets.intern(name)?;
                table.matches.push(IdMatches {
                    pass,
                    ..Default::default()
                });
            }
            Ok((source_evidence(col, &hop, &table, cancel)?, table))
        }
    }

    fn can_group(&self, col: &FileCollection<L>, hop: &Hop, term: &Term) -> bool {
        let Some(i) = hop.field else { return false };
        let literal = match term {
            Term::Predicate {
                operand: Operand::Literal(_),
                ..
            } => true,
            Term::ModifiedPredicate {
                operand: Operand::Literal(Literal::Bool(b)),
                comparison,
                modifier: Modifier::Null | Modifier::Exists,
                ..
            } => *b == (*comparison == Comparison::Eq),
            Term::ModifiedPredicate {
                operand: Operand::Literal(_),
                ..
            } => true,
            _ => false,
        };
        literal
            && !hop.mixed
            && hop.prefix.iter().all(|s| matches!(s, PathStep::Key(_)))
            && !col.indexes[i].field_index().unwrap().is_multivalued()
            && hop.targets.iter().all(|&id| {
                !self
                    .collection_by_id(id)
                    .unwrap()
                    .catalog
                    .has_duplicate_ids()
            })
    }

    async fn target_hits(
        &self,
        id: CollectionId,
        term: Term<'static>,
        now: i128,
        depth: usize,
        cancel: &CancelToken,
    ) -> Result<(Vec<super::execute::SegmentHits>, u64, u64), Error> {
        let col = self.collection_by_id(id).expect("loaded target");
        let query = Arc::new(Query {
            terms: vec![term],
            now_utc_ns: Some(now),
            ..Default::default()
        });
        let relations = Box::pin(self.resolve(col, &query, depth + 1, false, cancel)).await?;
        let bound = plan::bind_file(&query)?;
        let (_, filter) = col.plan_bound_query(&query, &bound, &relations, cancel)?;
        let (hits, scan) = col
            .select_live_ordinals_with_relations(filter, true, cancel)
            .await?;
        Ok((
            hits,
            relations.scanned + scan.candidates_scanned,
            relations.opened + scan.files_opened,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn target_selected_hits(
        &self,
        id: CollectionId,
        tail: &[PathStep],
        selected: &Term<'static>,
        whole: bool,
        now: i128,
        depth: usize,
        cancel: &CancelToken,
    ) -> Result<(Vec<super::execute::SegmentHits>, u64, u64), Error> {
        let target = self.collection_by_id(id).expect("loaded target");
        if !whole
            && split(self, target, tail).is_none()
            && let Some(field) = target
                .indexes
                .iter()
                .find(|idx| {
                    idx.info.covered_segments as usize == target.segments.len()
                        && matches!(&idx.info.target, IndexTarget::Field(p) if p.0 == tail)
                })
                .and_then(|idx| idx.field_index())
        {
            let mut hits = Vec::with_capacity(target.segments.len());
            for (seg_idx, &segment) in target.segments.iter().enumerate() {
                cancel.check()?;
                let mut slots = field.leaf_slots(seg_idx, cancel)?.unwrap_or_default();
                slots.subtract(target.catalog.tombstones.segment(seg_idx));
                if let Some(raw) = target.catalog.raw_slots(seg_idx) {
                    slots.subtract(raw);
                }
                hits.push(super::execute::SegmentHits { segment, slots });
            }
            return Ok((hits, 0, 0));
        }
        self.target_hits(id, selected.clone(), now, depth, cancel)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn resolve_literal(
        &self,
        col: &FileCollection<L>,
        hop: Hop<'_>,
        term: &Term<'_>,
        now: i128,
        depth: usize,
        cancel: &CancelToken,
        relations: &mut ResolvedRelations,
    ) -> Result<(Vec<Evidence>, RelationTruthTable), Error> {
        let (mut table, any, all, selected, whole) = prepare_literal(&hop, term, now)?;
        let single = hop
            .field
            .is_some_and(|i| !col.indexes[i].field_index().unwrap().is_multivalued());
        let universal = table.quant == Quantifier::All && table.presence.is_none();
        for &id in &hop.targets {
            let target = self.collection_by_id(id).expect("loaded target");
            let disqualify = universal && (!single || target.catalog.has_duplicate_ids());
            let probe = if universal && !disqualify { &all } else { &any };
            let (pass, scanned, opened) = self
                .target_hits(id, probe.clone(), now, depth, cancel)
                .await?;
            relations.scanned += scanned;
            relations.opened += opened;
            let mut ids = IdMatches {
                pass: hit_ids(target, &pass, cancel)?,
                ..Default::default()
            };
            let skip_disqualify = hop.targets.len() == 1 && !hop.mixed && ids.pass.is_empty();
            if disqualify && !skip_disqualify {
                let (all_hits, all_scanned, all_opened) = self
                    .target_hits(id, all.clone(), now, depth, cancel)
                    .await?;
                let (mut values, val_scanned, val_opened) = self
                    .target_selected_hits(id, hop.tail, &selected, whole, now, depth, cancel)
                    .await?;
                relations.scanned += all_scanned + val_scanned;
                relations.opened += all_opened + val_opened;
                for (n, h) in values.iter_mut().enumerate() {
                    cancel.check_stride(n)?;
                    if let Some(passed) = all_hits.get(n) {
                        h.slots.subtract(&passed.slots);
                    }
                }
                ids.fail = hit_ids(target, &values, cancel)?;
                if single && !hop.mixed && !hop.positional {
                    ids.pass.retain(|id| !ids.fail.contains(id));
                    ids.fail.clear();
                }
            }
            let name = self.collection_name(id).expect("loaded target");
            let slot = table.targets.intern(name)?;
            assert_eq!(slot as usize, table.matches.len());
            table.matches.push(ids);
        }
        table.local = hop.mixed.then_some((any, all, selected));
        let proof = source_evidence(col, &hop, &table, cancel)?;
        Ok((proof, table))
    }
}

type TailTerms = (
    RelationTruthTable,
    Term<'static>,
    Term<'static>,
    Term<'static>,
    bool,
);

fn prepare_literal(hop: &Hop, term: &Term, now: i128) -> Result<TailTerms, Error> {
    let (tail, prefix) = (hop.tail, hop.prefix);
    let BoundTerm::Predicate(pred) = BoundTerm::bind_with(term, now)? else {
        unreachable!()
    };
    let presence = match (pred.modifier, pred.literal()) {
        (Some(Modifier::Exists | Modifier::Null), Some(super::term::BoundValue::Bool(b))) => {
            Some(*b == (pred.comparison == Comparison::Eq))
        }
        _ => None,
    };
    let mut any = tail_term(term, tail, Quantifier::Any)?;
    if presence.is_some()
        && let Term::ModifiedPredicate {
            operand,
            comparison,
            ..
        } = &mut any
    {
        *operand = Operand::Literal(Literal::Bool(true));
        *comparison = Comparison::Eq;
    }
    let all = tail_term(term, tail, Quantifier::All)?;
    let whole = pred.modifier == Some(Modifier::Length)
        || matches!(pred.literal(), Some(super::term::BoundValue::Container(_)));
    let selected = nonempty(tail, whole);
    let table = RelationTruthTable {
        path: Path(prefix.to_vec()),
        targets: Default::default(),
        matches: Vec::new(),
        local: None,
        now,
        quant: pred.quantifier,
        presence,
    };
    Ok((table, any, all, selected, whole))
}

fn hit_ids<L: IndexLoader>(
    col: &FileCollection<L>,
    hits: &[super::execute::SegmentHits],
    cancel: &CancelToken,
) -> Result<HashSet<Box<str>>, Error> {
    let mut ids = HashSet::new();
    for h in hits {
        for (i, s) in h.slots.iter().enumerate() {
            cancel.check_stride(i)?;
            ids.insert(col.catalog.row_id(h.segment.ordinal(s)).into());
        }
    }
    Ok(ids)
}

fn source_evidence<L: IndexLoader>(
    col: &FileCollection<L>,
    hop: &Hop,
    table: &RelationTruthTable,
    cancel: &CancelToken,
) -> Result<Vec<Evidence>, Error> {
    let n = col.segments.len();
    let exact = |s: Vec<Slots>| s.into_iter().map(Evidence::Exact).collect();
    let empty = || vec![Slots::default(); n];
    let Some(index) = hop.field.filter(|_| !hop.mixed) else {
        return Ok(
            if !hop.mixed
                && table.presence != Some(false)
                && table.matches.iter().all(|m| m.pass.is_empty())
            {
                exact(empty())
            } else {
                vec![Evidence::Scan; n]
            },
        );
    };
    let IndexTarget::Field(path) = &col.indexes[index].info.target else {
        unreachable!()
    };
    let fails = table.matches.iter().map(|m| m.fail.len()).sum::<usize>();
    let candidates = hop.positional || fails > REVERSE_DISQUALIFY_CAP;
    if candidates && table.presence == Some(false) {
        return Ok(vec![Evidence::Scan; n]);
    }
    let mut pass = empty();
    let mut fail = if !candidates && fails > 0 {
        empty()
    } else {
        Vec::new()
    };
    for (name, matched) in table.targets.names().iter().zip(&table.matches) {
        union_references(col, path, name, &matched.pass, &mut pass, cancel)?;
        if !fail.is_empty() {
            union_references(col, path, name, &matched.fail, &mut fail, cancel)?;
        }
    }
    if candidates && pass.iter().any(|s| !s.is_empty()) {
        return Ok(pass.into_iter().map(Evidence::Candidates).collect());
    }
    for (i, s) in pass.iter_mut().enumerate() {
        if let Some(excluded) = fail.get(i) {
            s.subtract(excluded);
        }
        if table.presence == Some(false) {
            let mut complement = Slots::all(col.segments[i].count());
            complement.subtract(s);
            *s = complement;
        }
    }
    Ok(exact(pass))
}

fn union_references<L: IndexLoader>(
    col: &FileCollection<L>,
    path: &Path,
    name: &str,
    ids: &HashSet<Box<str>>,
    out: &mut [Slots],
    cancel: &CancelToken,
) -> Result<(), Error> {
    if ids.is_empty() {
        return Ok(());
    }
    let mut sorted = ids.iter().collect::<Vec<_>>();
    sorted.sort_unstable();
    let rows = col.relation_slots_cancellable(path, name, &sorted, cancel)?;
    assert_eq!(out.len(), rows.len());
    for (dest, rows) in out.iter_mut().zip(rows) {
        dest.union(&rows);
    }
    Ok(())
}

use crate::{ExecuteError, FileDelivery, FileQuerySummary, FileResult};
impl<L: IndexLoader> FileIndex<L> {
    #[allow(clippy::too_many_arguments)]
    async fn execute_sections_inner<'a, E>(
        &'a self,
        name: &str,
        mut query: Arc<Query<'static>>,
        delivery: FileDelivery,
        evidence: Option<crate::EvidenceOptions>,
        raw_options: Option<crate::RawQueryOptions>,
        cancel: &crate::CancelToken,
        emit_structured: impl for<'b> FnMut(FileResult<'a, 'b>) -> Result<(), E>,
        emit_raw: impl for<'b> FnMut(crate::RawFallbackResult<'a, 'b>) -> Result<(), E>,
    ) -> Result<FileQuerySummary, ExecuteError<E>> {
        cancel.check()?;
        let (col, has_relations) = self.query_source(name)?;
        if !has_relations || !self.relation_query(col, &query)? {
            return col
                .execute_sections_with_relations(
                    super::files::SectionRequest {
                        query,
                        delivery,
                        evidence,
                        raw: raw_options,
                        cancel,
                    },
                    None,
                    None,
                    emit_structured,
                    emit_raw,
                )
                .await;
        }
        let started = std::time::Instant::now();
        Arc::make_mut(&mut query).now_utc_ns = Some(plan::clock(&query));
        let with_evidence =
            evidence.is_some() || raw_options.as_ref().is_some_and(|r| r.evidence.is_some());
        let mut relations = self.resolve(col, &query, 0, with_evidence, cancel).await?;
        let related_sort = query.sort.iter().any(|s| {
            s.path
                .data()
                .is_some_and(|p| split(self, col, &p.0).is_some())
        });
        let context = super::relation_cache::RelationPageContext {
            index: self,
            source: col,
            sort: related_sort,
        };
        let resolved = started.elapsed().as_nanos();
        let mut summary = col
            .execute_sections_with_relations(
                super::files::SectionRequest {
                    query,
                    delivery,
                    evidence,
                    raw: raw_options,
                    cancel,
                },
                Some(&mut relations),
                Some(&context),
                emit_structured,
                emit_raw,
            )
            .await?;
        summary.elapsed_ns = started.elapsed().as_nanos();
        summary.first_hit_ns = summary.first_hit_ns.map(|n| n + resolved);
        Ok(summary)
    }
}

impl<L: IndexLoader> FileIndex<L> {
    /// Count source facet buckets within a relation-aware filter.
    pub async fn facets_cancellable(
        &self,
        name: &str,
        req: &crate::FacetRequest<'_>,
        cancel: &CancelToken,
    ) -> Result<crate::FacetPage, Error> {
        cancel.check()?;
        let (col, has_relations) = self.query_source(name)?;
        let Some(query) = req.query else {
            return col.facets_cancellable(req, cancel).await;
        };
        if !has_relations || !self.relation_filters(col, query)? {
            return col.facets_cancellable(req, cancel).await;
        }
        let field = super::facet::resolve(&col.indexes, col.segments.len(), &req.path)?;
        let q = Arc::new(Query {
            terms: query
                .terms
                .iter()
                .map(|t| t.owned_filter_term(0))
                .collect::<Result<_, _>>()?,
            now_utc_ns: Some(plan::clock(query)),
            ..Default::default()
        });
        let rel = self.resolve(col, &q, 0, false, cancel).await?;
        let (_, filter) = col.plan_bound_query(&q, &plan::bind_file(&q)?, &rel, cancel)?;
        let (hits, scan) = col
            .select_live_ordinals_with_relations(filter, true, cancel)
            .await?;
        super::facet::enumerate_facets(
            field,
            hits.iter()
                .map(|h| super::facet::SegmentScope::Mask(&h.slots)),
            req,
            cancel,
            scan.candidates_scanned + rel.scanned,
        )
    }
}

#[cfg(test)]
#[path = "relation.test.rs"]
mod tests;
