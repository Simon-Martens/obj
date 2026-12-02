//! Query-scoped reads for comparisons and ordering that need actual related values.
use super::{
    execute::{self, SegmentHits},
    file_filter::FileFilter,
};
use crate::{
    CancelToken, Error, FileIndex, IndexLoader, Path, PathStep, Record, Value,
    ingestion::{
        CollectionId,
        scan::{ScanOutput, compare_key_slices},
    },
    model::ScalarKey,
};
use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc};

const TARGET_CACHE_BYTES_MAX: usize = 64 * 1024 * 1024;
const _: () = assert!(TARGET_CACHE_BYTES_MAX >= 1024 * 1024);

/// Decoded targets are keyed by identity within a single immutable index snapshot.
pub(super) struct TargetValueCache<'a, L: IndexLoader> {
    index: &'a FileIndex<L>,
    entries: HashMap<(CollectionId, usize), Arc<Value>>,
    bytes: usize,
    files: u64,
}

fn estimate(v: &Value) -> usize {
    let base = size_of::<Value>();
    base + match v {
        Value::Array(a) => a.iter().map(estimate).sum(),
        Value::Object(o) => o.iter().map(|(k, v)| k.capacity() + estimate(v) + 64).sum(),
        Value::String(s) | Value::Id(s) | Value::Number(s) => s.len(),
        Value::Relation { collection, id } => collection.len() + id.len(),
        _ => 0,
    }
}

impl<'a, L: IndexLoader> TargetValueCache<'a, L> {
    pub(super) fn new(index: &'a FileIndex<L>) -> Self {
        Self {
            index,
            entries: HashMap::new(),
            bytes: 0,
            files: 0,
        }
    }

    fn live(&self, name: &str, id: &str) -> Option<(CollectionId, Vec<usize>)> {
        let target = self.index.collection_id(name)?;
        let col = self.index.collection_by_id(target)?;
        let mut rows = col.catalog.rows_for_id(id);
        rows.retain(|n| {
            let h = col.catalog.sources.handle(*n);
            !col.catalog.is_raw_fallback(h) && !col.catalog.tombstones.is_deleted(h)
        });
        rows.sort_unstable_by_key(|n| col.catalog.hit(*n).ordinal);
        Some((target, rows))
    }

    async fn load(
        &mut self,
        target: CollectionId,
        n: usize,
        cancel: &CancelToken,
    ) -> Result<Arc<Value>, Error> {
        cancel.check()?;
        if let Some(v) = self.entries.get(&(target, n)) {
            return Ok(v.clone());
        }
        let col = self.index.collection_by_id(target).expect("loaded target");
        let v = Arc::new(col.load_value(col.catalog.sources.handle(n)).await?);
        self.files += u64::from(!col.catalog.is_inline_ordinal(n));
        let bytes = estimate(&v) + 64;
        if bytes <= TARGET_CACHE_BYTES_MAX - self.bytes {
            self.entries.insert((target, n), v.clone());
            self.bytes += bytes;
        }
        Ok(v)
    }

    async fn extract(
        &mut self,
        v: &Value,
        steps: &[PathStep],
        depth: usize,
        cancel: &CancelToken,
    ) -> Result<Option<Value>, Error> {
        let mut cur = v;
        for (i, step) in steps.iter().enumerate() {
            if let Value::Relation { collection, id } = cur {
                check_depth(depth)?;
                let Some((target, rows)) = self.live(collection, id) else {
                    return Ok(None);
                };
                let Some(&first) = rows.first() else {
                    return Ok(None);
                };
                let next = self.load(target, first, cancel).await?;
                return Box::pin(self.extract(&next, &steps[i..], depth + 1, cancel)).await;
            }
            let next = match (cur, step) {
                (Value::Object(o), PathStep::Key(k)) => o.get(k),
                (Value::Array(a), PathStep::Index(n)) => a.get(*n as usize),
                (_, PathStep::Each) => return Err(Error::WildcardSort),
                _ => None,
            };
            let Some(next) = next else { return Ok(None) };
            cur = next;
        }
        Ok(Some(cur.clone()))
    }
}

fn check_depth(depth: usize) -> Result<(), Error> {
    if depth >= super::relation::RELATION_HOP_MAX {
        Err(Error::InvalidPredicate(
            "relation path exceeds maximum hop depth",
        ))
    } else {
        Ok(())
    }
}

impl<L: IndexLoader> FileIndex<L> {
    /// Extract a sort field through loaded relations, resolving duplicate IDs in input order.
    pub fn extract_field<'a>(
        &'a self,
        collection: &str,
        record: &dyn Record,
        path: &'a Path,
    ) -> impl Future<Output = Result<Option<Value>, Error>> + Send + 'a {
        let prepared = self.is_relation_path(collection, path).and_then(|related| {
            if related {
                Ok((Value::from_record(record).map(Some)?, true))
            } else {
                Ok((crate::extract_field(record, path)?, false))
            }
        });
        async move {
            match prepared? {
                (Some(row), true) => {
                    TargetValueCache::new(self)
                        .extract(&row, &path.0, 0, &CancelToken::none())
                        .await
                }
                (value, _) => Ok(value),
            }
        }
    }
}

/// Relation-aware ordering is available only on a multi-collection snapshot.
pub(super) struct RelationPageContext<'a, L: IndexLoader> {
    pub(super) index: &'a FileIndex<L>,
    pub(super) sort: bool,
    pub(super) source: &'a crate::FileCollection<L>,
}

type OrderedPage = Result<(u64, Vec<usize>), Error>;
pub(super) trait RelationPage: Sync {
    fn orders(&self) -> bool;
    fn complete_evidence<'a>(
        &'a self,
        relations: &'a mut super::file_filter::ResolvedRelations,
        page: &'a [usize],
        cancel: &'a CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>>;

    fn page<'a>(
        &'a self,
        filter: &'a FileFilter,
        hits: &'a [SegmentHits],
        scan: &'a mut ScanOutput,
    ) -> Pin<Box<dyn Future<Output = OrderedPage> + Send + 'a>>;
}

impl<L: IndexLoader> RelationPage for RelationPageContext<'_, L> {
    fn orders(&self) -> bool {
        self.sort
    }
    fn complete_evidence<'a>(
        &'a self,
        relations: &'a mut super::file_filter::ResolvedRelations,
        page: &'a [usize],
        cancel: &'a CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        Box::pin(async move {
            let Some(deferred) = relations.deferred.take() else {
                return Ok(());
            };
            let mut cache = TargetValueCache::new(self.index);
            for &n in page {
                let hit = self.source.catalog.hit(n);
                let h = hit.handle;
                if !deferred.certain[h.segment].contains(h.slot) {
                    continue;
                }
                cancel.check()?;
                let row = self.source.load_value(h).await?;
                relations.scanned += 1;
                relations.opened += u64::from(!self.source.catalog.is_inline_ordinal(n));
                for (i, t) in &deferred.terms {
                    if cache.compare(self.source, &hit, &row, t, cancel).await? {
                        insert_proof(relations, *i, h);
                    }
                }
            }
            relations.opened += cache.files;
            Ok(())
        })
    }

    fn page<'a>(
        &'a self,
        filter: &'a FileFilter,
        hits: &'a [SegmentHits],
        scan: &'a mut ScanOutput,
    ) -> Pin<Box<dyn Future<Output = OrderedPage> + Send + 'a>> {
        Box::pin(self.rank(filter, hits, scan))
    }
}

impl<L: IndexLoader> RelationPageContext<'_, L> {
    async fn rank(
        &self,
        filter: &FileFilter,
        hits: &[SegmentHits],
        scan: &mut ScanOutput,
    ) -> OrderedPage {
        let total = hits.iter().map(|h| h.slots.len()).sum::<u64>();
        let start = filter.query.offset.min(total);
        let count = filter.query.limit.unwrap_or(total).min(total - start);
        if count == 0 {
            return Ok((total, Vec::new()));
        }
        let mut cache = TargetValueCache::new(self.index);
        let mut ranks = Vec::with_capacity(total as usize);
        for n in execute::input_order(hits) {
            filter.cancel.check()?;
            let hit = self.source.catalog.hit(n);
            let row = self.source.load_value(hit.handle).await?;
            scan.files_opened += u64::from(!self.source.catalog.is_inline_ordinal(n));
            let mut keys = Vec::with_capacity(filter.query.sort.len());
            for sort in &filter.query.sort {
                let key = match &sort.path {
                    crate::Target::Metadata(f) => filter.metadata.key(*f, &hit)?,
                    crate::Target::Data(p) => cache
                        .extract(&row, &p.0, 0, &filter.cancel)
                        .await?
                        .map(|v| ScalarKey::sort_key(&v))
                        .transpose()?,
                };
                if key.as_ref().is_some_and(ScalarKey::is_container) {
                    return Err(Error::ContainerSortKey {
                        ordinal: hit.ordinal,
                    });
                }
                keys.push(key);
            }
            ranks.push((keys, hit.ordinal, n));
        }
        scan.files_opened += cache.files;
        ranks.sort_unstable_by(|a, b| {
            compare_key_slices(&a.0, &b.0, &filter.compiled).then(a.1.cmp(&b.1))
        });
        filter.cancel.check()?;
        Ok((
            total,
            ranks
                .into_iter()
                .skip(start as usize)
                .take(count as usize)
                .map(|r| r.2)
                .collect(),
        ))
    }
}

impl<L: IndexLoader> TargetValueCache<'_, L> {
    async fn values(
        &mut self,
        v: &Value,
        steps: &[PathStep],
        depth: usize,
        cancel: &CancelToken,
        out: &mut Vec<Value>,
    ) -> Result<(), Error> {
        cancel.check()?;
        let Some((step, rest)) = steps.split_first() else {
            if let Value::Array(a) = v {
                out.extend(a.iter().cloned())
            } else {
                out.push(v.clone())
            }
            return Ok(());
        };
        match (v, step) {
            (Value::Relation { collection, id }, _) => {
                check_depth(depth)?;
                if let Some((target, rows)) = self.live(collection, id) {
                    for n in rows {
                        let row = self.load(target, n, cancel).await?;
                        Box::pin(self.values(&row, steps, depth + 1, cancel, out)).await?;
                    }
                }
            }
            (Value::Object(o), PathStep::Key(k)) => {
                if let Some(item) = o.get(k) {
                    Box::pin(self.values(item, rest, depth, cancel, out)).await?;
                }
            }
            (Value::Array(a), PathStep::Index(i)) => {
                if let Some(item) = a.get(*i as usize) {
                    Box::pin(self.values(item, rest, depth, cancel, out)).await?;
                }
            }
            (Value::Array(a), s) => {
                let next = if matches!(s, PathStep::Each) {
                    rest
                } else {
                    steps
                };
                for item in a {
                    Box::pin(self.values(item, next, depth, cancel, out)).await?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn operand(
        &mut self,
        col: &crate::FileCollection<L>,
        hit: &crate::ingestion::FileHit<'_>,
        row: &Value,
        target: &crate::Target,
        cancel: &CancelToken,
    ) -> Result<Vec<Value>, Error> {
        match target {
            crate::Target::Metadata(f) => Ok(vec![col.metadata_value(*f, hit)?]),
            crate::Target::Data(p) => {
                let mut out = Vec::new();
                self.values(row, &p.0, 0, cancel, &mut out).await?;
                Ok(out)
            }
        }
    }

    async fn compare(
        &mut self,
        col: &crate::FileCollection<L>,
        hit: &crate::ingestion::FileHit<'_>,
        row: &Value,
        term: &crate::Term<'_>,
        cancel: &CancelToken,
    ) -> Result<bool, Error> {
        let crate::Term::Predicate {
            path,
            comparison,
            quantifier,
            operand: crate::Operand::Field(rhs),
        } = term
        else {
            unreachable!("relation field comparison")
        };
        let left = self.operand(col, hit, row, path, cancel).await?;
        let right = self.operand(col, hit, row, rhs, cancel).await?;
        let universal = *quantifier == crate::Quantifier::All;
        let mut scratch = String::new();
        for a in &left {
            for (i, b) in right.iter().enumerate() {
                cancel.check_stride(i)?;
                if compare_pair(a, b, *comparison, &mut scratch)? != universal {
                    return Ok(!universal);
                }
            }
        }
        Ok(universal && !left.is_empty() && !right.is_empty())
    }
}

fn compare_pair(
    a: &Value,
    b: &Value,
    op: crate::Comparison,
    scratch: &mut String,
) -> Result<bool, Error> {
    use std::ops::ControlFlow::Break;
    let mut matched = false;
    a.read(&mut |ha| {
        b.read(&mut |hb| {
            matched = super::predicate::compare_fields(a, ha, b, hb, op, scratch)?;
            Ok(Break(()))
        })?;
        Ok(Break(()))
    })?;
    Ok(matched)
}

impl<L: IndexLoader> FileIndex<L> {
    /// Only unresolved source slots require async comparisons. Their proofs can then be
    /// shared by selection workers and page evidence without reading a target again.
    pub(super) async fn compare_columns(
        &self,
        col: &crate::FileCollection<L>,
        q: &crate::Query<'static>,
        relations: &mut super::file_filter::ResolvedRelations,
        terms: &[(usize, &crate::Term<'_>)],
        evidence: bool,
        cancel: &CancelToken,
    ) -> Result<(), Error> {
        use super::file_filter::Evidence;
        let q = Arc::new(q.clone());
        let bound = super::plan::bind_file(&q)?;
        let (_, filter) = col.plan_bound_query(&q, &bound, relations, cancel)?;
        let bindings = filter.bindings()?;
        let (certain, pending) = col.collect_segment_bounds(&filter)?;
        if evidence {
            relations.deferred = Some(DeferredComparisons {
                certain: certain.iter().map(|h| h.slots.clone()).collect(),
                terms: terms
                    .iter()
                    .map(|(i, t)| Ok((*i, t.owned_filter_term(0)?)))
                    .collect::<Result<_, Error>>()?,
            });
        }
        let mut selected = certain.into_iter().map(|h| h.slots).collect::<Vec<_>>();
        let mut truth = vec![None; bound.terms.len()];
        let mut scratch = String::new();
        for (i, _) in terms {
            relations.evidence[*i] = Some(
                col.segments
                    .iter()
                    .map(|_| Evidence::Exact(Default::default()))
                    .collect(),
            );
        }
        let mut cache = TargetValueCache::new(self);
        for n in pending {
            cancel.check()?;
            let hit = col.catalog.hit(n);
            let row = col.load_value(hit.handle).await?;
            relations.scanned += 1;
            relations.opened += u64::from(!col.catalog.is_inline_ordinal(n));
            for (i, term) in terms {
                let matched =
                    !hit.is_raw_fallback && cache.compare(col, &hit, &row, term, cancel).await?;
                truth[*i] = Some(matched);
                if matched {
                    insert_proof(relations, *i, hit.handle);
                }
            }
            let handle = hit.handle;
            let scan = super::file_filter::ScanQuery {
                filter: &filter,
                bindings: &bindings,
                segment: handle.segment,
                slot: handle.slot,
                sort: super::file_filter::ScanSort::None,
                hit,
            };
            if scan.matches_with_columns(&row, &truth, &mut scratch)? {
                selected[handle.segment].insert(handle.slot);
            }
        }
        relations.selected = Some(selected.into());
        relations.opened += cache.files;
        Ok(())
    }
}

/// Certain OR winners need their comparison truth only when the page requests evidence.
pub(super) struct DeferredComparisons {
    certain: Vec<crate::storage::Slots>,
    terms: Vec<(usize, crate::Term<'static>)>,
}

fn insert_proof(
    relations: &mut super::file_filter::ResolvedRelations,
    i: usize,
    h: crate::ingestion::RecordHandle,
) {
    let segments = relations.evidence[i].as_mut().expect("column proof");
    let super::file_filter::Evidence::Exact(slots) = &mut segments[h.segment] else {
        unreachable!()
    };
    slots.insert(h.slot);
}
