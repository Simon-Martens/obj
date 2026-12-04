//! Query-scoped reads for comparisons and ordering that need actual related values.
use super::{
    collation::CompiledSort,
    execute::{self, SegmentHits},
    file_filter::{FileFilter, ResolvedRelations},
};
use crate::{
    CancelToken, Comparison, Error, Event, FileCollection, FileIndex, IndexLoader, Path, PathStep,
    Quantifier, Record, Target, Term, Value,
    ingestion::{
        CollectionId, FileHit,
        scan::{ScanOutput, compare_key_slices},
    },
    model::ScalarKey,
};
use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashMap},
    future::Future,
    ops::ControlFlow::{Break, Continue},
    pin::Pin,
    sync::Arc,
};

const TARGET_CACHE_BYTES_MAX: usize = 64 * 1024 * 1024;
const TOPK_HEAP_MAX: usize = 4096;
const _: () = assert!(TARGET_CACHE_BYTES_MAX >= 1024 * 1024);
const _: () = assert!(TOPK_HEAP_MAX > 0);

/// Decoded targets are keyed by identity within a single immutable index snapshot.
pub(super) struct TargetValueCache<'a, L: IndexLoader> {
    index: &'a FileIndex<L>,
    name_cache: Vec<(Box<str>, Option<CollectionId>)>,
    live_cache: HashMap<CollectionId, HashMap<Box<str>, Arc<[usize]>>>,
    entries: HashMap<(CollectionId, usize), Arc<Value>>,
    bytes: usize,
    pub(super) scanned: u64,
    pub(super) files: u64,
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
            name_cache: Vec::new(),
            live_cache: HashMap::new(),
            entries: HashMap::new(),
            bytes: 0,
            scanned: 0,
            files: 0,
        }
    }

    fn resolve_collection(&mut self, name: &str) -> Option<CollectionId> {
        if let Some((_, id)) = self.name_cache.iter().find(|(n, _)| n.as_ref() == name) {
            return *id;
        }
        let id = self.index.collection_id(name);
        self.name_cache.push((name.into(), id));
        id
    }

    fn live(&mut self, name: &str, id: &str) -> Option<(CollectionId, Arc<[usize]>)> {
        let target = self.resolve_collection(name)?;
        if let Some(cached) = self.live_cache.get(&target).and_then(|m| m.get(id)) {
            return Some((target, cached.clone()));
        }
        let col = self.index.collection_by_id(target)?;
        let mut rows = col.catalog.rows_for_id(id);
        rows.retain(|n| {
            let h = col.catalog.sources.handle(*n);
            !col.catalog.is_raw_fallback(h) && !col.catalog.tombstones.is_deleted(h)
        });
        if rows.len() > 1 {
            rows.sort_unstable_by_key(|n| col.catalog.ordinal(*n));
        }
        let arc: Arc<[usize]> = rows.into();
        let entry_bytes = id.len() + arc.len() * size_of::<usize>() + 64;
        if entry_bytes <= TARGET_CACHE_BYTES_MAX - self.bytes {
            self.live_cache
                .entry(target)
                .or_default()
                .insert(id.into(), arc.clone());
            self.bytes += entry_bytes;
        }
        Some((target, arc))
    }

    fn insert_decoded(&mut self, target: CollectionId, n: usize, v: &Arc<Value>) {
        let bytes = estimate(v) + 64;
        if bytes <= TARGET_CACHE_BYTES_MAX - self.bytes {
            self.entries.insert((target, n), v.clone());
            self.bytes += bytes;
        }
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
        self.scanned += 1;
        self.files += u64::from(!col.catalog.is_inline_ordinal(n));
        self.insert_decoded(target, n, &v);
        Ok(v)
    }

    /// Prefetch uncached target ordinals in parallel per target collection.
    async fn prefetch(
        &mut self,
        by_target: HashMap<CollectionId, Vec<usize>>,
        cancel: &CancelToken,
    ) -> Result<(), Error> {
        for (target, mut ordinals) in by_target {
            ordinals.sort_unstable();
            ordinals.dedup();
            ordinals.retain(|n| !self.entries.contains_key(&(target, *n)));
            if ordinals.is_empty() {
                continue;
            }
            let col = self.index.collection_by_id(target).expect("loaded target");
            let (rows, scanned, opened) = col
                .map_ordinals_parallel(ordinals, cancel, |n, _, row| {
                    Ok(Some((n, Value::from_record(row)?)))
                })
                .await?;
            self.scanned += scanned;
            self.files += opened;
            for (n, v) in rows {
                self.insert_decoded(target, n, &Arc::new(v));
            }
        }
        Ok(())
    }

    /// Outer None requests a decoded read for an uncovered path or a structured value.
    fn forward_terminal_value(
        &self,
        target: CollectionId,
        n: usize,
        steps: &[PathStep],
    ) -> Result<Option<Option<Value>>, Error> {
        let col = self.index.collection_by_id(target).expect("live target");
        if steps.is_empty() || relation_prefix(col, steps).is_some() {
            return Ok(None);
        }
        let Some(field) = col.sort_field_index(&Path(steps.to_vec())) else {
            return Ok(None);
        };
        if field.domain_flags & crate::storage::field::DOMAIN_RELATION != 0 {
            return Ok(None);
        }
        let h = col.catalog.sources.handle(n);
        Ok(match field.forward_value(h.segment, h.slot)? {
            Some(crate::IndexedFieldValue::Missing) => Some(None),
            Some(crate::IndexedFieldValue::Scalar(v)) => Some(Some(v)),
            _ => None,
        })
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
                cancel.check()?;
                if let Some(value) = self.forward_terminal_value(target, first, &steps[i..])? {
                    return Ok(value);
                }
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

/// Reusable query-scoped extractor sharing a bounded target cache across merged page hits.
pub struct FieldExtractor<'a, L: IndexLoader> {
    cache: TargetValueCache<'a, L>,
}

impl<'a, L: IndexLoader> FieldExtractor<'a, L> {
    /// Extract a sort/display field through loaded relations, reusing cached targets.
    pub fn extract<'b>(
        &'b mut self,
        collection: &str,
        record: &dyn Record,
        path: &'b Path,
        cancel: &'b CancelToken,
    ) -> impl Future<Output = Result<Option<Value>, Error>> + Send + 'b {
        let prepared = self
            .cache
            .index
            .is_relation_path(collection, path)
            .and_then(|related| {
                if related {
                    Ok((Value::from_record(record).map(Some)?, true))
                } else {
                    Ok((crate::extract_field(record, path)?, false))
                }
            });
        async move {
            match prepared? {
                (Some(row), true) => self.cache.extract(&row, &path.0, 0, cancel).await,
                (value, _) => Ok(value),
            }
        }
    }

    /// Resolve the remaining path from a projected relation without retaining its source record.
    pub async fn resolve_projected(
        &mut self,
        relation: &Value,
        tail: &[PathStep],
        cancel: &CancelToken,
    ) -> Result<Option<Value>, Error> {
        cancel.check()?;
        self.cache.extract(relation, tail, 0, cancel).await
    }

    pub fn candidates_scanned(&self) -> u64 {
        self.cache.scanned
    }

    pub fn files_opened(&self) -> u64 {
        self.cache.files
    }
}

impl<L: IndexLoader> FileIndex<L> {
    /// Create a reusable extractor sharing a bounded target cache across multiple records.
    pub fn field_extractor(&self) -> FieldExtractor<'_, L> {
        FieldExtractor {
            cache: TargetValueCache::new(self),
        }
    }

    /// Extract a sort field through loaded relations, resolving duplicate IDs in input order.
    pub fn extract_field<'a>(
        &'a self,
        collection: &str,
        record: &dyn Record,
        path: &'a Path,
    ) -> impl Future<Output = Result<Option<Value>, Error>> + Send + 'a {
        self.extract_field_cancellable(collection, record, path, CancelToken::none())
    }

    /// Cancellable single-record relation field extraction.
    pub fn extract_field_cancellable<'a>(
        &'a self,
        collection: &str,
        record: &dyn Record,
        path: &'a Path,
        cancel: CancelToken,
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
                        .extract(&row, &path.0, 0, &cancel)
                        .await
                }
                (value, _) => Ok(value),
            }
        }
    }
}

/// One extracted sort-key cell before target resolution, avoiding full-record DOM allocation.
enum SortCell {
    Ready(Option<ScalarKey>),
    Hop {
        collection: Box<str>,
        id: Box<str>,
        tail_start: usize,
    },
}

/// Walk `steps` on a borrowed record without allocating a full `Value` DOM.
fn extract_sort_cell(
    row: &dyn Record,
    steps: &[PathStep],
    offset: usize,
    ordinal: u64,
) -> Result<SortCell, Error> {
    if offset == steps.len() {
        let scalar = ScalarKey::sort_key(row)?;
        if scalar.is_container() {
            return Err(Error::ContainerSortKey { ordinal });
        }
        return Ok(SortCell::Ready(Some(scalar)));
    }
    let step = &steps[offset];
    let mut result = SortCell::Ready(None);
    let mut index = 0u64;
    row.read(&mut |event| {
        match (event, step) {
            (Event::Relation { collection, id }, _) => {
                result = SortCell::Hop {
                    collection: collection.into(),
                    id: id.into(),
                    tail_start: offset,
                };
                return Ok(Break(()));
            }
            (Event::Field(name, child), PathStep::Key(key)) if name == key => {
                result = extract_sort_cell(child, steps, offset + 1, ordinal)?;
                return Ok(Break(()));
            }
            (Event::Array, PathStep::Key(_)) => return Ok(Break(())),
            (Event::Element(child), PathStep::Index(i)) => {
                if index == u64::from(*i) {
                    result = extract_sort_cell(child, steps, offset + 1, ordinal)?;
                    return Ok(Break(()));
                }
                index += 1;
            }
            (_, PathStep::Each) => return Err(Error::WildcardSort),
            _ => {}
        }
        Ok(Continue(()))
    })?;
    Ok(result)
}

/// Heap entry ordered so the worst admitted rank sits at the top for bounded top-k selection.
struct TopEntry {
    keys: Box<[Option<ScalarKey>]>,
    logical: u64,
    physical: usize,
    compiled: Arc<[CompiledSort]>,
}

impl Ord for TopEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_key_slices(&self.keys, &other.keys, &self.compiled)
            .then_with(|| self.logical.cmp(&other.logical))
    }
}

impl PartialOrd for TopEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for TopEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for TopEntry {}

/// Relation-aware ordering is available only on a multi-collection snapshot.
pub(super) struct RelationPageContext<'a, L: IndexLoader> {
    pub(super) index: &'a FileIndex<L>,
    pub(super) sort: bool,
    pub(super) source: &'a FileCollection<L>,
}

type OrderedPage = Result<(u64, Vec<usize>), Error>;
pub(super) trait RelationPage: Sync {
    fn orders(&self) -> bool;
    fn complete_evidence<'a>(
        &'a self,
        relations: &'a mut ResolvedRelations,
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
        relations: &'a mut ResolvedRelations,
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
                if hit.is_raw_fallback || !deferred.certain[h.segment].contains(h.slot) {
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
            relations.scanned += cache.scanned;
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

/// First proper path prefix that can cross a relation on this collection.
fn relation_prefix<L: crate::FileLoader>(
    col: &FileCollection<L>,
    path: &[PathStep],
) -> Option<usize> {
    (1..path.len()).find(|&len| {
        let prefix = &path[..len];
        // Relation discovery folds array selectors when recording observed paths.
        col.relations()
            .any(|(p, _)| super::relation::keys(&p.0).eq(super::relation::keys(prefix)))
    })
}

/// Distinct scalar ranks shared across segment-local relation dictionaries.
#[derive(Default)]
struct RelationGroups<'a> {
    by_relation: HashMap<Option<(&'a str, &'a str)>, usize>,
    keys: std::collections::BTreeMap<Option<ScalarKey>, usize>,
    rows: Vec<Vec<usize>>,
}
impl<'a> RelationGroups<'a> {
    fn resolve<L: IndexLoader>(
        &mut self,
        relation: Option<(&'a str, &'a str)>,
        cache: &mut TargetValueCache<'_, L>,
        tail: &[PathStep],
        ordinal: impl FnOnce() -> u64,
        scratch: &mut Vec<ScalarKey>,
    ) -> Result<Option<usize>, Error> {
        if let Some(group) = self.by_relation.get(&relation) {
            return Ok(Some(*group));
        }
        let key = if let Some((name, id)) = relation
            && let Some((target, rows)) = cache.live(name, id)
            && let Some(&first) = rows.first()
        {
            let Some(key) =
                try_forward_target_sort_key(cache, target, first, tail, ordinal(), scratch)?
            else {
                return Ok(None);
            };
            key
        } else {
            None
        };
        let group = self.intern(key);
        self.by_relation.insert(relation, group);
        Ok(Some(group))
    }

    fn intern(&mut self, key: Option<ScalarKey>) -> usize {
        *self.keys.entry(key).or_insert_with(|| {
            self.rows.push(Vec::new());
            self.rows.len() - 1
        })
    }

    fn page(
        self,
        catalog: &crate::FileCatalog,
        filter: &FileFilter,
        start: usize,
        count: usize,
    ) -> Result<Vec<usize>, Error> {
        let mut ordered: Vec<_> = self.keys.into_iter().collect();
        ordered.sort_unstable_by(|a, b| {
            crate::ingestion::scan::compare_keys(a.0.as_ref(), b.0.as_ref(), &filter.compiled[0])
        });
        let mut skip = start;
        let mut page = Vec::with_capacity(count);
        for (_, group) in ordered {
            filter.cancel.check()?;
            let rows = &self.rows[group];
            if skip >= rows.len() {
                skip -= rows.len();
                continue;
            }
            let take = (count - page.len()).min(rows.len() - skip);
            if catalog.is_monotonic() {
                page.extend_from_slice(&rows[skip..skip + take]);
            } else {
                page.extend(super::merge::select_logical_page(
                    rows.iter().copied(),
                    rows.len(),
                    skip,
                    take,
                    |p| catalog.ordinal(p),
                ));
            }
            if page.len() == count {
                break;
            }
            skip = 0;
        }
        assert_eq!(page.len(), count);
        Ok(page)
    }
}

/// How one sort term is extracted from the source collection without opening source files.
enum SourceSortPlan<'a> {
    Metadata(crate::MetadataField),
    LocalField(&'a crate::storage::field::FieldIndex),
    RelationHop {
        field: &'a crate::storage::field::FieldIndex,
        tail_start: usize,
    },
}

impl<L: IndexLoader> RelationPageContext<'_, L> {
    fn plan_forward_source_sorts(&self, sorts: &[crate::Sort]) -> Option<Vec<SourceSortPlan<'_>>> {
        let mut plans = Vec::with_capacity(sorts.len());
        for sort in sorts {
            match &sort.path {
                Target::Metadata(field) => plans.push(SourceSortPlan::Metadata(*field)),
                Target::Data(path) => {
                    if path.0.contains(&PathStep::Each) {
                        return None;
                    }
                    if let Some(len) = relation_prefix(self.source, &path.0) {
                        let field = self
                            .source
                            .pure_relation_field(&Path(path.0[..len].to_vec()))?;
                        plans.push(SourceSortPlan::RelationHop {
                            field,
                            tail_start: len,
                        });
                    } else {
                        plans.push(SourceSortPlan::LocalField(
                            self.source.sort_field_index(path)?,
                        ));
                    }
                }
            }
        }
        Some(plans)
    }
    async fn rank(
        &self,
        filter: &FileFilter,
        hits: &[SegmentHits],
        scan: &mut ScanOutput,
    ) -> OrderedPage {
        let total = hits.iter().map(|h| h.slots.len()).sum::<u64>();
        let start = filter.query.offset.min(total) as usize;
        let count = filter
            .query
            .limit
            .unwrap_or(total)
            .min(total - start as u64) as usize;
        if count == 0 {
            return Ok((total, Vec::new()));
        }
        if let Some(page) = self.grouped_relation_page(filter, hits, start, count)? {
            return Ok((total, page));
        }
        let ordinals = execute::input_order(hits).collect::<Vec<_>>();
        let (rows, src_scanned, src_opened) = self.source_sort_rows(filter, ordinals).await?;
        scan.candidates_scanned += src_scanned;
        scan.files_opened += src_opened;

        let mut cache = TargetValueCache::new(self.index);
        self.prefetch_sort_targets(&filter.query.sort, &rows, &mut cache, &filter.cancel)
            .await?;
        let page = self
            .select_top_page(filter, rows, &mut cache, start, count)
            .await?;
        scan.candidates_scanned += cache.scanned;
        scan.files_opened += cache.files;
        Ok((total, page))
    }

    /// Rows sharing a source relation symbol resolve to one key in this immutable snapshot.
    /// Rank distinct keys once and order only the tie groups intersecting the requested page.
    fn grouped_relation_page(
        &self,
        filter: &FileFilter,
        hits: &[SegmentHits],
        start: usize,
        count: usize,
    ) -> Result<Option<Vec<usize>>, Error> {
        let [sort] = filter.query.sort.as_slice() else {
            return Ok(None);
        };
        if sort.collation.is_some() {
            return Ok(None);
        }
        let Some(plans) = self.plan_forward_source_sorts(&filter.query.sort) else {
            return Ok(None);
        };
        let [SourceSortPlan::RelationHop { field, tail_start }] = plans.as_slice() else {
            return Ok(None);
        };
        let tail = &sort.path.data().expect("planned relation sort").0[*tail_start..];
        let mut cache = TargetValueCache::new(self.index);
        let mut groups = RelationGroups::default();
        let mut scratch = Vec::new();
        for hit in hits {
            filter.cancel.check()?;
            if hit.slots.is_empty() {
                continue;
            }
            let segment = hit.segment.index() as usize;
            let store = field.segments()[segment].store_ref().as_flat();
            let mut symbols = vec![None; store.len() as usize + 1];
            for (i, slot) in hit.slots.iter().enumerate() {
                filter.cancel.check_stride(i)?;
                let n = hit.segment.ordinal(slot);
                let symbol = store.forward_symbol(slot);
                let entry = &mut symbols[symbol as usize];
                let group = if let Some(group) = *entry {
                    group
                } else {
                    let relation = store.symbol_relation(symbol).map(|(target, id)| {
                        (field.segments()[segment].relation_targets.name(target), id)
                    });
                    let Some(group) = groups.resolve(
                        relation,
                        &mut cache,
                        tail,
                        || self.source.catalog.ordinal(n) as u64,
                        &mut scratch,
                    )?
                    else {
                        return Ok(None);
                    };
                    *entry = Some(group);
                    group
                };
                groups.rows[group].push(n);
            }
        }
        Ok(Some(groups.page(
            &self.source.catalog,
            filter,
            start,
            count,
        )?))
    }

    async fn source_sort_rows(
        &self,
        filter: &FileFilter,
        ordinals: Vec<usize>,
    ) -> Result<(Vec<(usize, u64, Vec<SortCell>)>, u64, u64), Error> {
        if let Some(plans) = self.plan_forward_source_sorts(&filter.query.sort) {
            let mut rows = Vec::with_capacity(ordinals.len());
            let mut scratch = Vec::new();
            for (i, n) in ordinals.into_iter().enumerate() {
                filter.cancel.check_stride(i)?;
                let hit = self.source.catalog.hit(n);
                let h = hit.handle;
                let mut cells = Vec::with_capacity(plans.len());
                for plan in &plans {
                    let cell = match plan {
                        SourceSortPlan::Metadata(f) => {
                            SortCell::Ready(filter.metadata.key(*f, &hit)?)
                        }
                        SourceSortPlan::LocalField(f) => SortCell::Ready(f.forward_sort_key(
                            h.segment,
                            h.slot,
                            hit.ordinal,
                            &mut scratch,
                        )?),
                        SourceSortPlan::RelationHop { field, tail_start } => {
                            match field.forward_relation_hop(h.segment, h.slot, &mut scratch)? {
                                Some((collection, id)) => SortCell::Hop {
                                    collection: collection.into(),
                                    id: id.into(),
                                    tail_start: *tail_start,
                                },
                                None => SortCell::Ready(None),
                            }
                        }
                    };
                    cells.push(cell);
                }
                rows.push((n, hit.ordinal, cells));
            }
            return Ok((rows, 0, 0));
        }
        let query = filter.query.clone();
        let meta_name = filter.metadata.name.clone();
        let meta_root = filter.metadata.root.clone();
        self.source
            .map_ordinals_parallel(ordinals, &filter.cancel, move |n, hit, row| {
                let meta = super::metadata::Metadata {
                    name: meta_name.clone(),
                    root: meta_root.clone(),
                };
                let mut cells = Vec::with_capacity(query.sort.len());
                for sort in &query.sort {
                    let cell = match &sort.path {
                        Target::Metadata(f) => SortCell::Ready(meta.key(*f, hit)?),
                        Target::Data(p) => extract_sort_cell(row, &p.0, 0, hit.ordinal)?,
                    };
                    cells.push(cell);
                }
                Ok(Some((n, hit.ordinal, cells)))
            })
            .await
    }

    async fn prefetch_sort_targets(
        &self,
        sorts: &[crate::Sort],
        rows: &[(usize, u64, Vec<SortCell>)],
        cache: &mut TargetValueCache<'_, L>,
        cancel: &CancelToken,
    ) -> Result<(), Error> {
        let mut by_target: HashMap<CollectionId, Vec<usize>> = HashMap::new();
        for (i, (_, _, cells)) in rows.iter().enumerate() {
            cancel.check_stride(i)?;
            for (sort, cell) in sorts.iter().zip(cells) {
                if let SortCell::Hop {
                    collection,
                    id,
                    tail_start,
                } = cell
                    && let Some((target, live)) = cache.live(collection, id)
                    && let Some(&first) = live.first()
                {
                    let steps = &sort.path.data().expect("relation data path").0[*tail_start..];
                    let col = self.index.collection_by_id(target).expect("live target");
                    let covered = match relation_prefix(col, steps) {
                        Some(len) => col
                            .pure_relation_field(&Path(steps[..len].to_vec()))
                            .is_some(),
                        None => col.sort_field_index(&Path(steps.to_vec())).is_some(),
                    };
                    if covered {
                        continue;
                    }
                    by_target.entry(target).or_default().push(first);
                }
            }
        }
        cache.prefetch(by_target, cancel).await
    }

    async fn select_top_page(
        &self,
        filter: &FileFilter,
        rows: Vec<(usize, u64, Vec<SortCell>)>,
        cache: &mut TargetValueCache<'_, L>,
        start: usize,
        count: usize,
    ) -> Result<Vec<usize>, Error> {
        let end = start + count;
        let use_heap = end <= TOPK_HEAP_MAX;
        let mut heap = BinaryHeap::with_capacity(if use_heap { end + 1 } else { 0 });
        let mut all = Vec::with_capacity(if use_heap { 0 } else { rows.len() });
        for (idx, (physical, logical, cells)) in rows.into_iter().enumerate() {
            filter.cancel.check_stride(idx)?;
            let keys =
                resolve_sort_cells(cells, &filter.query.sort, logical, cache, &filter.cancel)
                    .await?;
            let entry = TopEntry {
                keys,
                logical,
                physical,
                compiled: filter.compiled.clone(),
            };
            if use_heap {
                if heap.len() < end {
                    heap.push(entry);
                } else if entry < *heap.peek().expect("nonempty heap") {
                    heap.pop();
                    heap.push(entry);
                }
            } else {
                all.push(entry);
            }
        }
        filter.cancel.check()?;
        let mut winners = if use_heap { heap.into_vec() } else { all };
        winners.sort_unstable();
        Ok(winners
            .into_iter()
            .skip(start)
            .take(count)
            .map(|e| e.physical)
            .collect())
    }
}

/// Resolve a relation hop chain purely via target forward columns when every hop and the
/// terminal field are covered. Returns `Ok(None)` to fall back to `cache.load()`.
fn try_forward_target_sort_key<L: IndexLoader>(
    cache: &mut TargetValueCache<'_, L>,
    mut target: CollectionId,
    mut physical: usize,
    mut steps: &[PathStep],
    ordinal: u64,
    scratch: &mut Vec<ScalarKey>,
) -> Result<Option<Option<ScalarKey>>, Error> {
    let mut depth = 1usize;
    loop {
        let Some(col) = cache.index.collection_by_id(target) else {
            return Ok(Some(None));
        };
        let handle = col.catalog.sources.handle(physical);
        let tail = Path(steps.to_vec());
        let hop = relation_prefix(col, steps);
        if hop.is_none()
            && let Some(field) = col.sort_field_index(&tail)
        {
            let key = field.forward_sort_key(handle.segment, handle.slot, ordinal, scratch)?;
            return Ok(Some(key));
        }
        let Some(hop_len) = hop else {
            return Ok(None);
        };
        let Some(field) = col.pure_relation_field(&Path(steps[..hop_len].to_vec())) else {
            return Ok(None);
        };
        check_depth(depth)?;
        let Some((next_col_name, next_id)) =
            field.forward_relation_hop(handle.segment, handle.slot, scratch)?
        else {
            return Ok(Some(None));
        };
        let Some((next_target, live)) = cache.live(next_col_name, &next_id) else {
            return Ok(Some(None));
        };
        let Some(&next_first) = live.first() else {
            return Ok(Some(None));
        };
        target = next_target;
        physical = next_first;
        steps = &steps[hop_len..];
        depth += 1;
    }
}

async fn resolve_sort_cells<L: IndexLoader>(
    cells: Vec<SortCell>,
    sorts: &[crate::Sort],
    ordinal: u64,
    cache: &mut TargetValueCache<'_, L>,
    cancel: &CancelToken,
) -> Result<Box<[Option<ScalarKey>]>, Error> {
    let mut keys = Vec::with_capacity(cells.len());
    for (cell, sort) in cells.into_iter().zip(sorts) {
        let key = match cell {
            SortCell::Ready(k) => k,
            SortCell::Hop {
                collection,
                id,
                tail_start,
            } => {
                check_depth(0)?;
                let Target::Data(path) = &sort.path else {
                    unreachable!("hop came from data sort")
                };
                match cache.live(&collection, &id) {
                    Some((target, live)) if let Some(&first) = live.first() => {
                        if let Some(key) = try_forward_target_sort_key(
                            cache,
                            target,
                            first,
                            &path.0[tail_start..],
                            ordinal,
                            &mut Vec::new(),
                        )? {
                            key
                        } else {
                            let target_val = cache.load(target, first, cancel).await?;
                            let extracted = cache
                                .extract(&target_val, &path.0[tail_start..], 1, cancel)
                                .await?;
                            let scalar = extracted.map(|v| ScalarKey::sort_key(&v)).transpose()?;
                            if scalar.as_ref().is_some_and(ScalarKey::is_container) {
                                return Err(Error::ContainerSortKey { ordinal });
                            }
                            scalar
                        }
                    }
                    _ => None,
                }
            }
        };
        keys.push(key);
    }
    Ok(keys.into_boxed_slice())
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
                for item in a {
                    Box::pin(self.values(item, &[], depth, cancel, out)).await?;
                }
            } else {
                out.push(v.clone());
            }
            return Ok(());
        };
        match (v, step) {
            (Value::Relation { collection, id }, _) => {
                check_depth(depth)?;
                if let Some((target, rows)) = self.live(collection, id) {
                    for &n in rows.iter() {
                        cancel.check()?;
                        if let Some(value) = self.forward_terminal_value(target, n, steps)? {
                            out.extend(value);
                            continue;
                        }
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

    /// Collect scoped sub-records at a shared explicit `[*]` prefix before pairing siblings.
    async fn scoped_items(
        &mut self,
        v: &Value,
        steps: &[PathStep],
        depth: usize,
        cancel: &CancelToken,
        out: &mut Vec<Value>,
    ) -> Result<(), Error> {
        cancel.check()?;
        let Some((step, rest)) = steps.split_first() else {
            out.push(v.clone());
            return Ok(());
        };
        match (v, step) {
            (Value::Relation { collection, id }, _) => {
                check_depth(depth)?;
                if let Some((target, rows)) = self.live(collection, id) {
                    for &n in rows.iter() {
                        let row = self.load(target, n, cancel).await?;
                        Box::pin(self.scoped_items(&row, steps, depth + 1, cancel, out)).await?;
                    }
                }
            }
            (Value::Object(o), PathStep::Key(k)) => {
                if let Some(item) = o.get(k) {
                    Box::pin(self.scoped_items(item, rest, depth, cancel, out)).await?;
                }
            }
            (Value::Array(a), PathStep::Index(i)) => {
                if let Some(item) = a.get(*i as usize) {
                    Box::pin(self.scoped_items(item, rest, depth, cancel, out)).await?;
                }
            }
            (Value::Array(a), PathStep::Each) => {
                for item in a {
                    Box::pin(self.scoped_items(item, rest, depth, cancel, out)).await?;
                }
            }
            (Value::Array(a), PathStep::Key(_)) => {
                for item in a {
                    Box::pin(self.scoped_items(item, steps, depth, cancel, out)).await?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn operand(
        &mut self,
        col: &FileCollection<L>,
        hit: &FileHit<'_>,
        row: &Value,
        target: &Target,
        cancel: &CancelToken,
    ) -> Result<Vec<Value>, Error> {
        match target {
            Target::Metadata(f) => Ok(vec![col.metadata_value(*f, hit)?]),
            Target::Data(p) => {
                let mut out = Vec::new();
                self.values(row, &p.0, 0, cancel, &mut out).await?;
                Ok(out)
            }
        }
    }

    async fn compare_slices(
        &mut self,
        left: &[Value],
        right: &[Value],
        comparison: Comparison,
        quantifier: Quantifier,
        cancel: &CancelToken,
        scratch: &mut String,
    ) -> Result<bool, Error> {
        let universal = quantifier == Quantifier::All;
        for a in left {
            for (i, b) in right.iter().enumerate() {
                cancel.check_stride(i)?;
                if compare_pair(a, b, comparison, scratch)? != universal {
                    return Ok(!universal);
                }
            }
        }
        Ok(universal && !left.is_empty() && !right.is_empty())
    }

    async fn compare(
        &mut self,
        col: &FileCollection<L>,
        hit: &FileHit<'_>,
        row: &Value,
        term: &Term<'_>,
        cancel: &CancelToken,
    ) -> Result<bool, Error> {
        let Term::Predicate {
            path,
            comparison,
            quantifier,
            operand: crate::Operand::Field(rhs),
        } = term
        else {
            unreachable!("relation field comparison")
        };
        let mut scratch = String::new();
        if let (Target::Data(lp), Target::Data(rp)) = (path, rhs) {
            let shared = shared_wildcard_prefix(&lp.0, &rp.0)?;
            if shared > 0 {
                return self
                    .compare_scoped(
                        row,
                        &lp.0,
                        &rp.0,
                        shared,
                        *comparison,
                        *quantifier,
                        cancel,
                        &mut scratch,
                    )
                    .await;
            }
        }
        let left = self.operand(col, hit, row, path, cancel).await?;
        let right = self.operand(col, hit, row, rhs, cancel).await?;
        self.compare_slices(
            &left,
            &right,
            *comparison,
            *quantifier,
            cancel,
            &mut scratch,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn compare_scoped(
        &mut self,
        row: &Value,
        lp: &[PathStep],
        rp: &[PathStep],
        shared: usize,
        comparison: Comparison,
        quantifier: Quantifier,
        cancel: &CancelToken,
        scratch: &mut String,
    ) -> Result<bool, Error> {
        let mut items = Vec::new();
        self.scoped_items(row, &lp[..shared], 0, cancel, &mut items)
            .await?;
        let universal = quantifier == Quantifier::All;
        let mut pairs = 0usize;
        for item in &items {
            let mut left = Vec::new();
            let mut right = Vec::new();
            self.values(item, &lp[shared..], 0, cancel, &mut left)
                .await?;
            self.values(item, &rp[shared..], 0, cancel, &mut right)
                .await?;
            if left.is_empty() || right.is_empty() {
                continue;
            }
            pairs += 1;
            let matched = self
                .compare_slices(&left, &right, comparison, quantifier, cancel, scratch)
                .await?;
            if matched != universal {
                return Ok(!universal);
            }
        }
        Ok(universal && pairs > 0)
    }
}

fn shared_wildcard_prefix(left: &[PathStep], right: &[PathStep]) -> Result<usize, Error> {
    let scope = |steps: &[PathStep]| {
        steps
            .iter()
            .rposition(|s| *s == PathStep::Each)
            .map_or(0, |i| i + 1)
    };
    let (l, r) = (scope(left), scope(right));
    if l == 0 || r == 0 {
        Ok(0)
    } else if left[..l] == right[..r] {
        Ok(l)
    } else {
        Err(Error::InvalidPredicate(
            "multivalued field operands require a shared explicit [*] scope or fixed indexes",
        ))
    }
}

fn compare_pair(a: &Value, b: &Value, op: Comparison, scratch: &mut String) -> Result<bool, Error> {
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

/// Classification of one pending source ordinal after evaluating cheaper non-column terms.
enum PendingOutcome {
    Certain(usize),
    NeedsCompare(usize, Value),
}

impl<L: IndexLoader> FileIndex<L> {
    /// Filter pending records in parallel on cheaper local/relation terms before loading targets
    /// for cross-relation `Operand::Field` comparisons.
    pub(super) async fn compare_columns(
        &self,
        col: &FileCollection<L>,
        q: &crate::Query<'static>,
        relations: &mut ResolvedRelations,
        terms: &[(usize, &Term<'_>)],
        evidence: bool,
        cancel: &CancelToken,
    ) -> Result<(), Error> {
        use super::file_filter::Evidence;
        let q = Arc::new(q.clone());
        let bound = super::plan::bind_file(&q)?;
        let (_, filter) = col.plan_bound_query(&q, &bound, relations, cancel)?;
        let (certain, pending) = col.collect_segment_bounds(&filter)?;
        let mut deferred_certain = certain.iter().map(|h| h.slots.clone()).collect::<Vec<_>>();
        let mut selected = certain.into_iter().map(|h| h.slots).collect::<Vec<_>>();
        let mut is_column = vec![false; bound.terms.len()];
        for &(i, _) in terms {
            is_column[i] = true;
            relations.evidence[i] = Some(
                col.segments
                    .iter()
                    .map(|_| Evidence::Exact(Default::default()))
                    .collect(),
            );
        }
        let (outcomes, src_scanned, src_opened) =
            filter_pending_non_columns(col, &filter, pending, is_column, cancel).await?;
        relations.scanned += src_scanned;
        relations.opened += src_opened;

        let mut cache = TargetValueCache::new(self);
        self.evaluate_column_outcomes(
            col,
            &filter,
            relations,
            terms,
            outcomes,
            &mut selected,
            evidence.then_some(&mut deferred_certain),
            &mut cache,
            cancel,
        )
        .await?;
        if evidence {
            relations.deferred = Some(DeferredComparisons {
                certain: deferred_certain,
                terms: terms
                    .iter()
                    .map(|(i, t)| Ok((*i, t.owned_filter_term(0)?)))
                    .collect::<Result<_, Error>>()?,
            });
        }
        relations.selected = Some(selected.into());
        relations.scanned += cache.scanned;
        relations.opened += cache.files;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn evaluate_column_outcomes(
        &self,
        col: &FileCollection<L>,
        filter: &FileFilter,
        relations: &mut ResolvedRelations,
        terms: &[(usize, &Term<'_>)],
        outcomes: Vec<PendingOutcome>,
        selected: &mut [crate::storage::Slots],
        mut deferred_certain: Option<&mut Vec<crate::storage::Slots>>,
        cache: &mut TargetValueCache<'_, L>,
        cancel: &CancelToken,
    ) -> Result<(), Error> {
        let bindings = filter.bindings()?;
        let local_bindings = filter.local_bindings()?;
        let mut truth = vec![None; bindings.len()];
        let mut scratch = super::TextScratch::default();
        for outcome in outcomes {
            match outcome {
                PendingOutcome::Certain(n) => {
                    let h = col.catalog.sources.handle(n);
                    selected[h.segment].insert(h.slot);
                    if let Some(deferred) = deferred_certain.as_deref_mut() {
                        deferred[h.segment].insert(h.slot);
                    }
                }
                PendingOutcome::NeedsCompare(n, row) => {
                    cancel.check()?;
                    let hit = col.catalog.hit(n);
                    for (i, term) in terms {
                        let matched = !hit.is_raw_fallback
                            && cache.compare(col, &hit, &row, term, cancel).await?;
                        truth[*i] = Some(matched);
                        if matched {
                            insert_proof(relations, *i, hit.handle);
                        }
                    }
                    let handle = hit.handle;
                    let scan = super::file_filter::ScanQuery {
                        worker_text: None,
                        filter,
                        bindings: &bindings,
                        local_bindings: &local_bindings,
                        segment: handle.segment,
                        slot: handle.slot,
                        sort: super::file_filter::ScanSort::None,
                        hit,
                    };
                    if scan.matches_with_columns(&row, &truth, &mut scratch)? {
                        selected[handle.segment].insert(handle.slot);
                    }
                }
            }
        }
        Ok(())
    }
}

async fn filter_pending_non_columns<L: IndexLoader>(
    col: &FileCollection<L>,
    filter: &Arc<FileFilter>,
    pending: Vec<usize>,
    is_column: Vec<bool>,
    cancel: &CancelToken,
) -> Result<(Vec<PendingOutcome>, u64, u64), Error> {
    let is_column = Arc::new(is_column);
    let filter_ref = filter.clone();
    col.map_ordinals_parallel(pending, cancel, move |n, hit, row| {
        let bindings = filter_ref.bindings()?;
        let local_bindings = filter_ref.local_bindings()?;
        let mut scratch = super::TextScratch::default();
        let scan = super::file_filter::ScanQuery {
            worker_text: None,
            filter: &filter_ref,
            bindings: &bindings,
            local_bindings: &local_bindings,
            segment: hit.handle.segment,
            slot: hit.handle.slot,
            sort: super::file_filter::ScanSort::None,
            hit: hit.clone(),
        };
        match scan.matches_non_columns(row, &is_column, &mut scratch)? {
            Some(false) => Ok(None),
            Some(true) => Ok(Some(PendingOutcome::Certain(n))),
            None => Ok(Some(PendingOutcome::NeedsCompare(
                n,
                Value::from_record(row)?,
            ))),
        }
    })
    .await
}

/// Certain OR winners need their comparison truth only when the page requests evidence.
pub(super) struct DeferredComparisons {
    certain: Vec<crate::storage::Slots>,
    terms: Vec<(usize, Term<'static>)>,
}

fn insert_proof(relations: &mut ResolvedRelations, i: usize, h: crate::ingestion::RecordHandle) {
    let segments = relations.evidence[i].as_mut().expect("column proof");
    let super::file_filter::Evidence::Exact(slots) = &mut segments[h.segment] else {
        unreachable!()
    };
    slots.insert(h.slot);
}
