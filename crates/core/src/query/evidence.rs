//! Optional explanations computed on delivered rows.
use super::{
    evidence_spans as spans, plan,
    predicate::Predicate,
    term::{BoundTerm, BoundValue},
};
use crate::{Comparison, Error, Event, Modifier, Path, PathStep, Query, Record, Target, Term};
/// Which kind of query leaf produced a field match.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    Fts,
    Regex,
    Predicate,
    Modifier,
}

/// Half-open UTF-8 byte range `[start, end)` within a matched scalar's decoded text.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
pub struct MatchSpan {
    pub start: usize,
    pub end: usize,
}

/// One concrete field (or metadata target) that satisfied a query leaf on a hit.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Eq, PartialEq)]
pub struct FieldMatch {
    /// Concrete path to the matched scalar (array wildcards and implicit arrays
    /// are resolved to concrete `PathStep::Index(i)` steps).
    #[serde(with = "target_string")]
    pub target: Target,
    /// Zero-based index of the matching leaf term in `Query` source order
    /// (same numbering as `ExplainedTerm.term_index`).
    pub term_index: usize,
    /// Leaf kind that produced this match.
    pub kind: MatchKind,
    /// Optional bounded snippet of the matched scalar text (when text/number).
    /// Spans index this snippet when present, otherwise the original scalar.
    pub value: Option<String>,
    /// Original byte offset of the returned snippet.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub value_start: usize,
    /// Sorted, non-overlapping UTF-8 byte spans inside `value`
    /// (empty for structural/numeric equality).
    pub spans: Vec<MatchSpan>,
}

/// All bounded match evidence collected for one hit.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, Eq, PartialEq)]
pub struct MatchEvidence {
    pub matches: Vec<FieldMatch>,
    /// True when a match, span, or snippet was clipped by an evidence limit.
    pub truncated: bool,
}

/// Bounds controlling evidence collection size per hit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EvidenceOptions {
    pub max_matches: usize,
    pub max_spans_per_match: usize,
    pub max_value_bytes: usize,
}

impl Default for EvidenceOptions {
    fn default() -> Self {
        Self {
            max_matches: 32,
            max_spans_per_match: 8,
            max_value_bytes: 512,
        }
    }
}
mod target_string {
    use super::Target;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(target: &Target, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(target)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Target, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

fn is_zero(v: &usize) -> bool {
    *v == 0
}

/// Bind query leaves once and retain their original Boolean tree for evidence attribution.
pub(super) struct PreparedEvidence<'a> {
    tree: &'a [Term<'a>],
    pub(super) bound: plan::Bindings<'a>,
    options: EvidenceOptions,
}
/// Sources available while a single page winner is borrowed.
struct Row<'a> {
    #[cfg(feature = "file-ingestion")]
    relations: Option<&'a super::file_filter::ResolvedRelations>,
    data: &'a dyn Record,
    #[cfg(feature = "file-ingestion")]
    file: Option<(
        &'a super::metadata::Metadata,
        &'a crate::ingestion::FileHit<'a>,
    )>,
}
impl PreparedEvidence<'_> {
    pub(super) fn new<'a>(
        q: &'a Query,
        options: EvidenceOptions,
        file: bool,
    ) -> Result<PreparedEvidence<'a>, Error> {
        Ok(PreparedEvidence {
            tree: &q.terms,
            bound: plan::bind_terms(&q.terms, file, plan::clock(q))?,
            options,
        })
    }
    pub(super) fn resident(&self, data: &dyn Record) -> Result<MatchEvidence, Error> {
        self.collect(Row {
            data,
            #[cfg(feature = "file-ingestion")]
            file: None,
            #[cfg(feature = "file-ingestion")]
            relations: None,
        })
    }
    #[cfg(feature = "file-ingestion")]
    pub(super) fn catalog_only(&self) -> bool {
        self.bound
            .terms
            .iter()
            .all(|t| matches!(t,BoundTerm::Predicate(p) if p.catalog_only()))
    }
    #[cfg(feature = "file-ingestion")]
    pub(super) fn file(
        &self,
        data: &dyn Record,
        meta: &super::metadata::Metadata,
        hit: &crate::ingestion::FileHit,
    ) -> Result<MatchEvidence, Error> {
        self.file_with_relations(data, meta, hit, None)
    }

    #[cfg(feature = "file-ingestion")]
    pub(super) fn catalog_with_relations(
        &self,
        relations: &super::file_filter::ResolvedRelations,
    ) -> bool {
        self.bound.terms.iter().enumerate().all(|(i, t)| {
            if let Some(Some(proofs)) = relations.evidence.get(i) {
                proofs
                    .iter()
                    .all(|e| matches!(e, super::file_filter::Evidence::Exact(_)))
            } else {
                matches!(t,BoundTerm::Predicate(p) if p.catalog_only())
            }
        })
    }

    #[cfg(feature = "file-ingestion")]
    pub(super) fn file_with_relations(
        &self,
        data: &dyn Record,
        meta: &super::metadata::Metadata,
        hit: &crate::ingestion::FileHit,
        relations: Option<&super::file_filter::ResolvedRelations>,
    ) -> Result<MatchEvidence, Error> {
        self.collect(Row {
            data,
            relations,
            file: Some((meta, hit)),
        })
    }
    fn collect(&self, row: Row) -> Result<MatchEvidence, Error> {
        let mut collector = Collector {
            out: Default::default(),
            options: self.options,
            scratch: super::TextScratch::default(),
        };
        let mut leaves = self.bound.terms.iter().enumerate();
        let mut matched = true;
        for term in self.tree {
            matched &= collector.eval(term, &row, &mut leaves, matched)?;
        }
        debug_assert!(leaves.next().is_none());
        Ok(if matched {
            collector.out
        } else {
            MatchEvidence::default()
        })
    }
}
/// Tentative matches are rolled back together with their truncation flag on false branches.
struct Collector {
    out: MatchEvidence,
    options: EvidenceOptions,
    scratch: super::TextScratch,
}
impl Collector {
    fn eval<'a>(
        &mut self,
        term: &Term,
        row: &Row,
        leaves: &mut impl Iterator<Item = (usize, &'a BoundTerm<'a>)>,
        collect: bool,
    ) -> Result<bool, Error> {
        let mark = (self.out.matches.len(), self.out.truncated);
        let matched = match term {
            Term::And(ts) => {
                let mut all = true;
                for t in ts {
                    all &= self.eval(t, row, leaves, collect && all)?;
                }
                all
            }
            Term::Or(ts) => {
                let mut any = false;
                for t in ts {
                    any |= self.eval(t, row, leaves, collect)?;
                }
                any
            }
            Term::Not(t) => !self.eval(t, row, leaves, false)?,
            _ => {
                let (index, leaf) = leaves.next().expect("bound leaf in source order");
                self.leaf(leaf, row, index, collect)?
            }
        };
        if !matched {
            self.out.matches.truncate(mark.0);
            self.out.truncated = mark.1;
        }
        Ok(matched)
    }
    #[cfg(feature = "file-ingestion")]
    fn relation_leaf(
        &mut self,
        row: &Row,
        index: usize,
        collect: bool,
    ) -> Result<Option<bool>, Error> {
        let Some(rel) = row.relations else {
            return Ok(None);
        };
        let Some(Some(table)) = rel.tables.get(index) else {
            return Ok(None);
        };
        let handle = row
            .file
            .expect("relation evidence has a file handle")
            .1
            .handle;
        let proofs = rel.evidence[index].as_ref().expect("relation proofs");
        let matched = match proofs[handle.segment].truth(handle.slot) {
            Some(b) => b,
            None => table.matches(row.data, &mut self.scratch.fold)?,
        };
        if collect && matched {
            self.push(
                Target::Data(table.path.clone()),
                index,
                MatchKind::Predicate,
                None,
                Vec::new(),
                false,
            );
        }
        Ok(Some(matched))
    }

    fn leaf(
        &mut self,
        leaf: &BoundTerm,
        row: &Row,
        index: usize,
        collect: bool,
    ) -> Result<bool, Error> {
        #[cfg(feature = "file-ingestion")]
        if let Some(matched) = self.relation_leaf(row, index, collect)? {
            return Ok(matched);
        }
        if let BoundTerm::Predicate(p) = leaf {
            return self.predicate(p, row, index, collect);
        }
        if leaf.fts_index().is_some() {
            return leaf.matches(row.data, &mut self.scratch);
        }
        if !collect || self.out.matches.len() == self.options.max_matches {
            let matched = leaf.matches(row.data, &mut self.scratch)?;
            self.out.truncated |= collect && matched;
            return Ok(matched);
        }
        let mut matched = false;
        walk(
            row.data,
            Selection::All,
            &mut Path::default(),
            &mut |path, _, event| {
                let domain = event.domain_text();
                let s = match event {
                    Event::Text(s)
                    | Event::Id(s)
                    | Event::Relation { id: s, .. }
                    | Event::Number(s) => s,
                    _ => match domain.as_deref() {
                        Some(s) => s,
                        None => return Ok(false),
                    },
                };
                let limit = self.options.max_spans_per_match;
                let (kind, (ranges, more)) = match leaf {
                    BoundTerm::Fts(n) => (MatchKind::Fts, spans::literal(s, n, limit)),
                    BoundTerm::Regex { regex: r, .. } => {
                        (MatchKind::Regex, spans::regex(s, &r.matcher, limit))
                    }
                    _ => unreachable!(),
                };
                if more || !ranges.is_empty() {
                    matched = true;
                    if self.out.matches.len() == self.options.max_matches {
                        self.out.truncated = true;
                        return Ok(true);
                    }

                    self.push(
                        Target::Data(path.clone()),
                        index,
                        kind,
                        Some(s),
                        ranges,
                        more,
                    );
                }
                Ok(false)
            },
        )?;
        Ok(matched)
    }
    fn predicate(
        &mut self,
        p: &Predicate,
        row: &Row,
        index: usize,
        collect: bool,
    ) -> Result<bool, Error> {
        #[cfg(feature = "file-ingestion")]
        let meta = row.file.filter(|_| p.has_metadata());
        #[cfg(feature = "file-ingestion")]
        let matched = if let Some((m, h)) = meta {
            m.matches(p, h, row.data, &mut self.scratch.fold)?
        } else {
            p.matches(row.data, &mut self.scratch.fold)?
        };
        #[cfg(not(feature = "file-ingestion"))]
        let matched = p.matches(row.data, &mut self.scratch.fold)?;
        if !matched || !collect {
            return Ok(matched);
        }
        if self.out.matches.len() == self.options.max_matches {
            self.out.truncated = true;
            return Ok(true);
        }
        #[cfg(feature = "file-ingestion")]
        if let Some((m, h)) = meta
            && let Some(field) = p.left_meta
        {
            if field == crate::MetadataField::RecordTags
                && matches!(p.modifier, None | Some(crate::Modifier::Lower))
                && let Some(value) = p.literal()
                && !matches!(value, super::term::BoundValue::Container(_))
            {
                for tag in h.tags {
                    let event = crate::Event::Text(tag);
                    if super::predicate::literal_event_matches(
                        event,
                        p.comparison,
                        value,
                        &mut self.scratch.fold,
                    )? {
                        if self.out.matches.len() == self.options.max_matches {
                            self.out.truncated = true;
                            break;
                        }
                        self.predicate_match(p, index, Target::Metadata(field), event);
                    }
                }
                return Ok(true);
            }
            let value = m.value(field, h);
            value.read(&mut |event| {
                self.predicate_match(p, index, Target::Metadata(field), event);
                Ok(std::ops::ControlFlow::Break(()))
            })?;
            return Ok(true);
        }
        #[cfg(feature = "file-ingestion")]
        let right = meta.and_then(|(m, h)| p.right_meta.map(|f| m.value(f, h)));
        #[cfg(feature = "file-ingestion")]
        let rhs = right.as_ref().map_or(row.data, |v| v as &dyn Record);
        #[cfg(not(feature = "file-ingestion"))]
        let rhs = row.data;
        self.data_predicate(p, row, rhs, index)
    }
    fn data_predicate(
        &mut self,
        p: &Predicate,
        row: &Row,
        rhs: &dyn Record,
        index: usize,
    ) -> Result<bool, Error> {
        let flatten = match (p.modifier, p.literal()) {
            (Some(Modifier::Exists | Modifier::Length), _)
            | (_, Some(BoundValue::Container(_))) => 0,
            (_, None) => 1,
            _ => usize::MAX,
        };
        let before = self.out.matches.len();
        walk(
            row.data,
            Selection::Field(&p.path.0, flatten),
            &mut Path::default(),
            &mut |path, value, event| {
                if p.occurrence(value, event, path, rhs, &mut self.scratch.fold)? {
                    if self.out.matches.len() == self.options.max_matches {
                        self.out.truncated = true;
                        return Ok(true);
                    }
                    self.predicate_match(p, index, Target::Data(path.clone()), event);
                }
                Ok(false)
            },
        )?;
        if self.out.matches.len() == before
            && matches!(p.modifier, Some(Modifier::Null | Modifier::Exists))
        {
            self.push(
                p.path.clone().into(),
                index,
                MatchKind::Modifier,
                None,
                vec![],
                false,
            );
        }
        Ok(true)
    }
    fn predicate_match(&mut self, p: &Predicate, index: usize, target: Target, event: Event) {
        let kind = if p.modifier.is_some() {
            MatchKind::Modifier
        } else {
            MatchKind::Predicate
        };
        let domain = event.domain_text();
        let text = match event {
            Event::Text(s) | Event::Id(s) | Event::Relation { id: s, .. } | Event::Number(s) => {
                Some(s)
            }
            _ => domain.as_deref(),
        };
        let limit = self.options.max_spans_per_match;
        let (ranges, more) = match (event, p.literal(), p.comparison) {
            (
                Event::Text(s) | Event::Id(s) | Event::Relation { id: s, .. },
                Some(BoundValue::Pattern(p)),
                Comparison::Contains | Comparison::ContainsInsensitive,
            ) => spans::pattern(s, p, limit),
            (
                Event::Text(s) | Event::Id(s) | Event::Relation { id: s, .. },
                Some(BoundValue::Text(_) | BoundValue::Folded(_)) | None,
                Comparison::Eq,
            ) if limit > 0 => (
                vec![MatchSpan {
                    start: 0,
                    end: s.len(),
                }],
                false,
            ),
            (
                Event::Text(_) | Event::Id(_) | Event::Relation { .. },
                Some(BoundValue::Text(_) | BoundValue::Folded(_)) | None,
                Comparison::Eq,
            ) => (vec![], true),
            _ => (vec![], false),
        };
        self.push(target, index, kind, text, ranges, more);
    }
    fn push(
        &mut self,
        target: Target,
        term_index: usize,
        kind: MatchKind,
        text: Option<&str>,
        mut spans: Vec<MatchSpan>,
        more: bool,
    ) {
        if self.out.matches.len() == self.options.max_matches {
            self.out.truncated = true;
            return;
        }
        let (value, value_start, clipped) = text.map_or((None, 0, false), |s| {
            spans::window(s, &mut spans, self.options.max_value_bytes)
        });
        self.out.truncated |= more || clipped;
        self.out.matches.push(FieldMatch {
            target,
            term_index,
            kind,
            value,
            value_start,
            spans,
        });
    }
}
/// Remaining query path and terminal array flattening depth, or all scalar descendants.
#[derive(Clone, Copy)]
enum Selection<'a> {
    All,
    Field(&'a [PathStep], usize),
}
impl Selection<'_> {
    fn element(self, step: &PathStep) -> Option<Self> {
        match self {
            Self::All | Self::Field([PathStep::Key(_), ..], _) => Some(self),
            Self::Field([], 0) => None,
            Self::Field([], n) => Some(Self::Field(&[], n - 1)),
            Self::Field([PathStep::Each, rest @ ..], n) => Some(Self::Field(rest, n)),
            Self::Field([wanted, rest @ ..], n) if wanted == step => Some(Self::Field(rest, n)),
            _ => None,
        }
    }
}

type Occurrence<'a> = dyn FnMut(&Path, &dyn Record, Event) -> Result<bool, Error> + 'a;

fn walk(
    row: &dyn Record,
    sel: Selection,
    path: &mut Path,
    visit: &mut Occurrence,
) -> Result<bool, Error> {
    use std::ops::ControlFlow::{Break, Continue};
    if path.0.len() > crate::model::record::DEPTH_MAX {
        return Err(Error::DepthLimit);
    }
    let mut index = 0u32;
    let mut container = None;
    let mut stop = false;
    row.read(&mut |event| {
        let child = match (event, sel) {
            (Event::Field(k, v), Selection::All) => Some((v, PathStep::Key(k.into()), sel)),
            (Event::Field(k, v), Selection::Field([PathStep::Key(want), rest @ ..], n))
                if want == k =>
            {
                Some((v, PathStep::Key(k.into()), Selection::Field(rest, n)))
            }
            (Event::Element(v), _) => {
                let step = PathStep::Index(index);
                index = index.checked_add(1).ok_or(Error::InvalidRecordRange)?;
                let sub = sel.element(&step);
                sub.map(|sub| (v, step, sub))
            }
            (header @ (Event::Array | Event::Object), Selection::Field([], n))
                if n == 0 || matches!(header, Event::Object) =>
            {
                container = Some(if matches!(header, Event::Object) {
                    Event::Object
                } else {
                    Event::Array
                });
                return Ok(Break(()));
            }
            (
                Event::Null
                | Event::Bool(_)
                | Event::Text(_)
                | Event::Id(_)
                | Event::Relation { .. }
                | Event::Number(_)
                | Event::Date(_)
                | Event::Time(_)
                | Event::Datetime(_)
                | Event::Ip(_),
                Selection::All | Selection::Field([], _),
            ) => {
                stop = visit(path, row, event)?;
                None
            }
            _ => None,
        };
        if let Some((child, step, sub)) = child {
            path.0.push(step);
            stop = walk(child, sub, path, visit)?;
            path.0.pop();
        }
        Ok(if stop { Break(()) } else { Continue(()) })
    })?;
    if let Some(header) = container {
        stop = visit(path, row, header)?;
    }
    Ok(stop)
}

#[cfg(test)]
#[path = "evidence.test.rs"]
mod tests;
