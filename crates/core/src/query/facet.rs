//! Distinct scalar dictionaries with per-record counts.
use super::text::fold_into;
use crate::{
    CancelToken, CaseSensitivity, Collection, Error, Path, Query, Value,
    index::Index,
    model::ScalarKey,
    storage::{
        Slots, Store,
        field::{FieldIndex, FieldSegment, selected_slots},
        flat,
    },
};
use std::{
    collections::BTreeMap,
    ops::Bound::{Excluded, Included, Unbounded},
};
/// Sort order for returned facet buckets.
#[derive(serde::Deserialize, serde::Serialize, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FacetOrder {
    /// Highest record count first, breaking ties by ascending scalar key.
    #[default]
    CountDesc,
    /// Ascending scalar key order (null < bool < number < string).
    KeyAsc,
    /// Descending scalar key order.
    KeyDesc,
}

/// Parameters for enumerating distinct indexed values and per-value record counts.
#[derive(Clone, Debug)]
pub struct FacetRequest<'a> {
    /// Indexed field path whose posting dictionary is enumerated.
    pub path: Path,
    /// Optional filter query restricting which records are counted.
    /// Sort, offset, and limit fields on `query` are ignored.
    pub query: Option<&'a Query<'a>>,
    /// Optional string prefix filter. When set, only string values are returned.
    pub prefix: Option<String>,
    /// Case sensitivity applied to `prefix` (default: `CaseSensitivity::Sensitive`).
    pub prefix_case: CaseSensitivity,
    /// Include explicit `null` values as a bucket (default: `false`).
    pub include_null: bool,
    /// Ordering applied to returned buckets (default: `FacetOrder::CountDesc`).
    pub order: FacetOrder,
    /// Number of leading buckets to skip after ordering (default: `0`).
    pub offset: u64,
    /// Maximum number of buckets to return (default: `100`; `0` returns counts metadata only).
    pub limit: usize,
}

impl<'a> FacetRequest<'a> {
    /// Construct a default unscoped facet request for `path` (top 100 by count).
    pub fn new(path: Path) -> Self {
        Self {
            path,
            query: None,
            prefix: None,
            prefix_case: CaseSensitivity::Sensitive,
            include_null: false,
            order: FacetOrder::CountDesc,
            offset: 0,
            limit: 100,
        }
    }
}

/// One distinct scalar value and the number of live records containing it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FacetBucket {
    pub value: Value,
    pub count: u64,
}

/// One page of enumerated facet buckets plus exact cardinality metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FacetPage {
    pub buckets: Vec<FacetBucket>,
    /// Total number of distinct matching values with `count > 0` before `offset`/`limit`.
    pub distinct_total: u64,
    /// True when more buckets exist after `offset + buckets.len()`.
    pub truncated: bool,
    /// Number of candidate records verified from source files to resolve `query`
    /// (0 when unscoped or exact-indexed).
    pub scanned_candidates: u64,
}

/// One field path known to a collection (indexed or observed during ingestion).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KnownField {
    /// Canonical dotted field path (arrays collapsed, e.g. `contributors.type`).
    pub path: Path,
    /// True when this path has a covering `FieldIndex` supporting O(log N) queries and `facets()`.
    pub indexed: bool,
    /// True when `indexed && scalar_order` (supports zero-scan indexed sorting).
    pub scalar_order: bool,
    /// True when the field index observed multiple values per record.
    pub is_multivalued: bool,
}

pub(super) fn known(indexes: &[Index], seen: &[Path], segments: usize) -> Vec<KnownField> {
    let mut fields = BTreeMap::new();
    for path in seen {
        fields.insert(
            path,
            KnownField {
                path: path.clone(),
                indexed: false,
                scalar_order: false,
                is_multivalued: false,
            },
        );
    }
    for index in indexes {
        if let Some(path) = index.info.target.field_path() {
            let covered = index.info.covered_segments as usize == segments;
            fields.insert(
                path,
                KnownField {
                    path: path.clone(),
                    indexed: covered,
                    scalar_order: covered && index.info.scalar_order,
                    is_multivalued: index.field_index().unwrap().is_multivalued(),
                },
            );
        }
    }
    fields.into_values().collect()
}
pub(super) fn resolve<'a>(
    indexes: &'a [Index],
    segments: usize,
    path: &Path,
) -> Result<&'a FieldIndex, Error> {
    let index = indexes
        .iter()
        .find(|i| i.info.target.field_path() == Some(path))
        .ok_or(Error::InvalidPredicate("field is not indexed"))?;
    if index.info.covered_segments as usize != segments {
        return Err(Error::InvalidPredicate(
            "field index does not cover all segments",
        ));
    }
    Ok(index
        .field_index()
        .expect("field target uses a field index"))
}

/// Relation target integers only have meaning within their source segment.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum FacetKey {
    Scalar(ScalarKey),
    Relation { collection: String, id: String },
}

impl FacetKey {
    fn resolve(key: ScalarKey, seg: &FieldSegment) -> Self {
        match key {
            ScalarKey::Relation { target, id } => Self::Relation {
                collection: seg.relation_targets.name(target).into(),
                id,
            },
            other => Self::Scalar(other),
        }
    }
}

/// Reusable prefix matcher and Unicode folding buffers shared across all segments.
struct PrefixFilter<'a> {
    sensitive: Option<&'a str>,
    folded: Option<String>,
    scratch: String,
    pair: String,
}

/// Search bounds and prefix matcher shared by all segments.
struct Prefix<'a> {
    lower: ScalarKey,
    lower_id: ScalarKey,
    filter: PrefixFilter<'a>,
}

fn matches_prefixed_sensitive(collection: &str, id: &str, prefix: &str) -> bool {
    if prefix.len() <= collection.len() {
        collection.starts_with(prefix)
    } else {
        prefix
            .strip_prefix(collection)
            .and_then(|rest| rest.strip_prefix(':'))
            .is_some_and(|rest| id.starts_with(rest))
    }
}

impl<'a> Prefix<'a> {
    fn new(req: &'a FacetRequest) -> Self {
        let prefix = req.prefix.as_deref();
        let sensitive = prefix.filter(|_| req.prefix_case == CaseSensitivity::Sensitive);
        let folded = prefix.filter(|_| sensitive.is_none()).map(|p| {
            let mut out = String::new();
            fold_into(p, &mut out);
            out
        });
        let lower_text = sensitive.unwrap_or_default();
        Self {
            lower: ScalarKey::String(lower_text.into()),
            lower_id: ScalarKey::Id(lower_text.into()),
            filter: PrefixFilter {
                sensitive,
                folded,
                scratch: String::new(),
                pair: String::new(),
            },
        }
    }
}

impl PrefixFilter<'_> {
    fn has_prefix(&self) -> bool {
        self.sensitive.is_some() || self.folded.is_some()
    }

    fn matches_text(&mut self, text: &str) -> bool {
        if let Some(p) = self.sensitive {
            text.starts_with(p)
        } else if let Some(fp) = &self.folded {
            fold_into(text, &mut self.scratch);
            self.scratch.starts_with(fp.as_str())
        } else {
            true
        }
    }

    /// Match either the bare relation ID or its `collection:id` display form when `:` is present.
    fn matches_relation(&mut self, collection: &str, id: &str) -> bool {
        if let Some(p) = self.sensitive {
            return id.starts_with(p)
                || (p.contains(':') && matches_prefixed_sensitive(collection, id, p));
        }
        let Some(fp) = &self.folded else {
            return true;
        };
        fold_into(id, &mut self.scratch);
        if self.scratch.starts_with(fp.as_str()) {
            return true;
        }
        if !fp.contains(':') {
            return false;
        }
        self.pair.clear();
        self.pair.push_str(collection);
        self.pair.push(':');
        self.pair.push_str(id);
        fold_into(&self.pair, &mut self.scratch);
        self.scratch.starts_with(fp.as_str())
    }
}
/// Live record slots eligible to contribute to each dictionary bucket.
#[derive(Clone, Copy)]
pub(crate) enum SegmentScope<'a> {
    All,
    Mask(&'a Slots),
}
fn segment_counts(
    seg: &FieldSegment,
    scope: SegmentScope<'_>,
    req: &FacetRequest,
    prefix: &mut Prefix,
    totals: &mut BTreeMap<FacetKey, u64>,
    cancel: &CancelToken,
) -> Result<(), Error> {
    let mask = match scope {
        SegmentScope::All => None,
        SegmentScope::Mask(slots) => Some(slots),
    };
    if seg.count == 0 || mask.is_some_and(Slots::is_empty) {
        return Ok(());
    }
    if req.prefix.is_some() {
        let string_bounds = (Included(&prefix.lower), Excluded(&ScalarKey::EmptyArray));
        let lower_id = &prefix.lower_id;
        let filter = &mut prefix.filter;
        match seg.store.as_ref() {
            Store::Flat(store) => {
                count_flat_range(
                    store,
                    seg,
                    mask,
                    true,
                    filter,
                    string_bounds,
                    totals,
                    cancel,
                )?;
                count_flat_typed_prefix(store, seg, mask, lower_id, filter, totals, cancel)?;
            }
            _ => {
                count_store_range(seg, mask, true, filter, string_bounds, totals, cancel)?;
                count_store_typed_prefix(seg, mask, lower_id, filter, totals, cancel)?;
            }
        }
        return Ok(());
    }
    let low = if req.include_null {
        Unbounded
    } else {
        Excluded(&ScalarKey::Null)
    };
    let ranges = [
        (low, Excluded(&ScalarKey::EmptyArray)),
        (Excluded(&ScalarKey::NonEmptyObject), Unbounded),
    ];
    for bounds in ranges {
        if let Store::Flat(store) = seg.store.as_ref() {
            count_flat_range(
                store,
                seg,
                mask,
                false,
                &mut prefix.filter,
                bounds,
                totals,
                cancel,
            )?;
        } else {
            count_store_range(seg, mask, false, &mut prefix.filter, bounds, totals, cancel)?;
        }
    }
    Ok(())
}

fn add_flat_count(
    key: &[u8],
    posting: &[u8],
    seg: &FieldSegment,
    mask: Option<&Slots>,
    totals: &mut BTreeMap<FacetKey, u64>,
) {
    let count = flat::count_posting_records(posting, seg.count, seg.has_terminal_array, mask);
    if count > 0 {
        *totals
            .entry(FacetKey::resolve(flat::decode_key(key), seg))
            .or_default() += count;
    }
}

#[allow(clippy::too_many_arguments)]
fn count_flat_range(
    store: &flat::FlatFieldStore,
    seg: &FieldSegment,
    mask: Option<&Slots>,
    has_prefix: bool,
    filter: &mut PrefixFilter,
    bounds: (std::ops::Bound<&ScalarKey>, std::ops::Bound<&ScalarKey>),
    totals: &mut BTreeMap<FacetKey, u64>,
    cancel: &CancelToken,
) -> Result<(), Error> {
    for (i, (key, posting)) in store.raw_range(bounds).enumerate() {
        cancel.check_stride(i)?;
        if has_prefix {
            let s = std::str::from_utf8(&key[1..]).expect("validated string key");
            if filter.sensitive.is_some_and(|p| !s.starts_with(p)) {
                break;
            }
            if !filter.matches_text(s) {
                continue;
            }
        }
        add_flat_count(key, posting, seg, mask, totals);
    }
    Ok(())
}

/// Zero-copy prefix scan over `TAG_ID` and `TAG_RELATION` keys in a flat dictionary.
fn count_flat_typed_prefix(
    store: &flat::FlatFieldStore,
    seg: &FieldSegment,
    mask: Option<&Slots>,
    lower_id: &ScalarKey,
    filter: &mut PrefixFilter,
    totals: &mut BTreeMap<FacetKey, u64>,
    cancel: &CancelToken,
) -> Result<(), Error> {
    use crate::storage::field::{DOMAIN_ID, DOMAIN_RELATION, relation_bounds};
    if seg.domain_flags & DOMAIN_ID != 0 {
        let hi = ScalarKey::Relation {
            target: 0,
            id: String::new(),
        };
        let bounds = (Included(lower_id), Excluded(&hi));
        for (i, (key, posting)) in store.raw_range(bounds).enumerate() {
            cancel.check_stride(i)?;
            let s = std::str::from_utf8(&key[1..]).expect("validated id key");
            if filter.sensitive.is_some_and(|p| !s.starts_with(p)) {
                break;
            }
            if !filter.matches_text(s) {
                continue;
            }
            add_flat_count(key, posting, seg, mask, totals);
        }
    }
    if seg.domain_flags & DOMAIN_RELATION == 0 {
        return Ok(());
    }
    if let Some(p) = filter.sensitive
        && !p.contains(':')
    {
        for target_idx in 0..seg.relation_targets.len() {
            let target = u32::try_from(target_idx).expect("interned target");
            let lo = ScalarKey::Relation {
                target,
                id: p.into(),
            };
            let (_, hi) = relation_bounds(target);
            for (i, (key, posting)) in store.raw_range((Included(&lo), hi.as_ref())).enumerate() {
                cancel.check_stride(i)?;
                let id = std::str::from_utf8(&key[5..]).expect("validated relation id");
                if !id.starts_with(p) {
                    break;
                }
                add_flat_count(key, posting, seg, mask, totals);
            }
        }
        return Ok(());
    }
    let start = ScalarKey::Relation {
        target: 0,
        id: String::new(),
    };
    for (i, (key, posting)) in store.raw_range((Included(&start), Unbounded)).enumerate() {
        cancel.check_stride(i)?;
        let target = u32::from_be_bytes(key[1..5].try_into().expect("relation target bytes"));
        let id = std::str::from_utf8(&key[5..]).expect("validated relation id");
        if !filter.matches_relation(seg.relation_targets.name(target), id) {
            continue;
        }
        add_flat_count(key, posting, seg, mask, totals);
    }
    Ok(())
}

fn count_store_typed_prefix(
    seg: &FieldSegment,
    mask: Option<&Slots>,
    lower_id: &ScalarKey,
    filter: &mut PrefixFilter,
    totals: &mut BTreeMap<FacetKey, u64>,
    cancel: &CancelToken,
) -> Result<(), Error> {
    use crate::storage::field::{DOMAIN_ID, DOMAIN_RELATION, relation_bounds};
    if seg.domain_flags & DOMAIN_ID != 0 {
        let hi = ScalarKey::Relation {
            target: 0,
            id: String::new(),
        };
        let bounds = (Included(lower_id), Excluded(&hi));
        count_store_range(seg, mask, true, filter, bounds, totals, cancel)?;
    }
    if seg.domain_flags & DOMAIN_RELATION == 0 {
        return Ok(());
    }
    if let Some(p) = filter.sensitive
        && !p.contains(':')
    {
        for target_idx in 0..seg.relation_targets.len() {
            let target = u32::try_from(target_idx).expect("interned target");
            let lo = ScalarKey::Relation {
                target,
                id: p.into(),
            };
            let (_, hi) = relation_bounds(target);
            count_store_range(
                seg,
                mask,
                true,
                filter,
                (Included(&lo), hi.as_ref()),
                totals,
                cancel,
            )?;
        }
    } else {
        let start = ScalarKey::Relation {
            target: 0,
            id: String::new(),
        };
        count_store_range(
            seg,
            mask,
            false,
            filter,
            (Included(&start), Unbounded),
            totals,
            cancel,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn count_store_range(
    seg: &FieldSegment,
    mask: Option<&Slots>,
    stop_on_mismatch: bool,
    filter: &mut PrefixFilter,
    bounds: (std::ops::Bound<&ScalarKey>, std::ops::Bound<&ScalarKey>),
    totals: &mut BTreeMap<FacetKey, u64>,
    cancel: &CancelToken,
) -> Result<(), Error> {
    for (i, posting) in seg.store.range(bounds)?.enumerate() {
        cancel.check_stride(i)?;
        let posting = posting?;
        if filter.has_prefix() {
            let matched = match posting.key.as_ref() {
                ScalarKey::String(s) | ScalarKey::Id(s) => {
                    if stop_on_mismatch && filter.sensitive.is_some_and(|p| !s.starts_with(p)) {
                        break;
                    }
                    filter.matches_text(s)
                }
                ScalarKey::Relation { target, id } => {
                    if stop_on_mismatch && filter.sensitive.is_some_and(|p| !id.starts_with(p)) {
                        break;
                    }
                    filter.matches_relation(seg.relation_targets.name(*target), id)
                }
                _ => true,
            };
            if !matched {
                continue;
            }
        }
        let collapsed;
        let rows = if seg.has_terminal_array {
            collapsed = selected_slots(seg, &posting.slots, true);
            &collapsed
        } else {
            posting.slots.as_ref()
        };
        let count = mask.map_or_else(|| rows.len(), |m| rows.intersect_len(m));
        if count > 0 {
            *totals
                .entry(FacetKey::resolve(posting.key.into_owned(), seg))
                .or_default() += count;
        }
    }
    Ok(())
}
#[cfg(feature = "file-ingestion")]
pub(super) struct FacetScanner<'a> {
    req: &'a FacetRequest<'a>,
    filter: PrefixFilter<'a>,
    totals: BTreeMap<FacetKey, u64>,
    record_seen: std::collections::BTreeSet<FacetKey>,
}

#[cfg(feature = "file-ingestion")]
impl<'a> FacetScanner<'a> {
    pub(super) fn new(req: &'a FacetRequest<'a>) -> Self {
        Self {
            req,
            filter: Prefix::new(req).filter,
            totals: BTreeMap::new(),
            record_seen: std::collections::BTreeSet::new(),
        }
    }

    pub(super) fn add_record(&mut self, record: &dyn crate::Record) -> Result<(), Error> {
        self.record_seen.clear();
        let steps = self.req.path.0.as_slice();
        self.visit(steps, record, 0)?;
        while let Some(key) = self.record_seen.pop_first() {
            *self.totals.entry(key).or_default() += 1;
        }
        Ok(())
    }

    pub(super) fn finish(self, scanned: u64) -> FacetPage {
        let result = page(self.totals, self.req, scanned);
        assert!(result.buckets.len() <= self.req.limit);
        assert!(result.buckets.len() as u64 <= result.distinct_total);
        result
    }

    fn record_scalar(&mut self, event: crate::Event<'_>) -> Result<(), Error> {
        use crate::{Event, model::NumberKey};
        if !self.req.include_null && matches!(event, Event::Null) {
            return Ok(());
        }
        if self.filter.has_prefix() {
            let matched = match event {
                Event::Text(s) | Event::Id(s) => self.filter.matches_text(s),
                Event::Relation { collection, id } => self.filter.matches_relation(collection, id),
                _ => false,
            };
            if !matched {
                return Ok(());
            }
        }
        let key = match event {
            Event::Relation { collection, id } => FacetKey::Relation {
                collection: collection.into(),
                id: id.into(),
            },
            Event::Id(s) => FacetKey::Scalar(ScalarKey::Id(s.into())),
            Event::Text(s) => FacetKey::Scalar(ScalarKey::String(s.into())),
            Event::Null => FacetKey::Scalar(ScalarKey::Null),
            Event::Bool(b) => FacetKey::Scalar(ScalarKey::Bool(b)),
            Event::Number(n) => FacetKey::Scalar(ScalarKey::Number(NumberKey::parse(n)?)),
            e if let Some(k) = e.domain_key() => FacetKey::Scalar(k),
            _ => return Ok(()),
        };
        self.record_seen.insert(key);
        Ok(())
    }

    fn visit(
        &mut self,
        steps: &[crate::PathStep],
        row: &dyn crate::Record,
        depth: usize,
    ) -> Result<(), Error> {
        use crate::{Event, PathStep};
        use std::ops::ControlFlow::{Break, Continue};
        if depth > crate::model::record::DEPTH_MAX {
            return Err(Error::DepthLimit);
        }
        let mut position = 0u64;
        row.read(&mut |event| {
            let Some((step, rest)) = steps.split_first() else {
                match event {
                    Event::Element(child) => self.visit(&[], child, depth + 1)?,
                    Event::Object | Event::Field(..) | Event::Array => {}
                    scalar => self.record_scalar(scalar)?,
                }
                return Ok(Continue(()));
            };
            match (step, event) {
                (PathStep::Key(name), Event::Field(k, child)) if k == name => {
                    self.visit(rest, child, depth + 1)?;
                }
                (PathStep::Key(_), Event::Element(child)) => {
                    self.visit(steps, child, depth + 1)?;
                }
                (PathStep::Each, Event::Element(child)) => {
                    self.visit(rest, child, depth + 1)?;
                }
                (PathStep::Index(target), Event::Element(child)) => {
                    let matched = position == u64::from(*target);
                    position += 1;
                    if matched {
                        self.visit(rest, child, depth + 1)?;
                        return Ok(Break(()));
                    }
                }
                (PathStep::Each | PathStep::Index(_), Event::Object) => return Ok(Break(())),
                _ => {}
            }
            Ok(Continue(()))
        })
    }
}

pub(super) fn enumerate_facets<'a>(
    field: &FieldIndex,
    masks: impl IntoIterator<Item = SegmentScope<'a>>,
    req: &FacetRequest,
    cancel: &CancelToken,
    scanned: u64,
) -> Result<FacetPage, Error> {
    let mut totals = BTreeMap::new();
    let mut prefix = Prefix::new(req);
    for (seg, mask) in field.segments().iter().zip(masks) {
        cancel.check()?;
        segment_counts(seg, mask, req, &mut prefix, &mut totals, cancel)?;
    }
    cancel.check()?;
    let result = page(totals, req, scanned);
    assert!(result.buckets.len() <= req.limit);
    assert!(result.buckets.len() as u64 <= result.distinct_total);
    cancel.check()?;
    Ok(result)
}

fn page(totals: BTreeMap<FacetKey, u64>, req: &FacetRequest, scanned_candidates: u64) -> FacetPage {
    let distinct_total = totals.len() as u64;
    let mut entries: Vec<_> = totals.into_iter().collect();
    match req.order {
        FacetOrder::CountDesc => {
            entries.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)))
        }
        FacetOrder::KeyDesc => entries.reverse(),
        FacetOrder::KeyAsc => {}
    }
    let buckets: Vec<_> = entries
        .into_iter()
        .skip(req.offset.min(distinct_total) as usize)
        .take(req.limit)
        .map(|(key, count)| {
            let value = match key {
                FacetKey::Scalar(ScalarKey::Null) => Value::Null,
                FacetKey::Scalar(ScalarKey::Bool(b)) => Value::Bool(b),
                FacetKey::Scalar(ScalarKey::Number(n)) => {
                    Value::Number(n.to_decimal_string().into())
                }
                FacetKey::Scalar(ScalarKey::String(s)) => Value::String(s.into()),
                FacetKey::Scalar(ScalarKey::Date(v)) => Value::Date(v),
                FacetKey::Scalar(ScalarKey::Time(v)) => Value::Time(v),
                FacetKey::Scalar(ScalarKey::Datetime(v)) => Value::Datetime(v),
                FacetKey::Scalar(ScalarKey::Ip(v)) => Value::Ip(v),
                FacetKey::Scalar(ScalarKey::Id(s)) => Value::Id(s.into()),
                FacetKey::Relation { collection, id } => Value::Relation {
                    collection: collection.into(),
                    id: id.into(),
                },
                _ => unreachable!("facet bounds exclude containers"),
            };
            FacetBucket { value, count }
        })
        .collect();
    FacetPage {
        truncated: req.offset.saturating_add(buckets.len() as u64) < distinct_total,
        buckets,
        distinct_total,
        scanned_candidates,
    }
}
#[cfg(feature = "file-ingestion")]
impl FacetPage {
    /// Combine complete collection dictionaries, then apply global ordering and pagination.
    pub fn merge(pages: impl IntoIterator<Item = Self>, req: &FacetRequest) -> Result<Self, Error> {
        let mut totals = BTreeMap::<FacetKey, u64>::new();
        let mut scanned = 0u64;
        for page in pages {
            if page.distinct_total != page.buckets.len() as u64 {
                return Err(Error::InvalidPredicate(
                    "facet merge requires complete pages",
                ));
            }
            scanned = scanned
                .checked_add(page.scanned_candidates)
                .ok_or(Error::InvalidPredicate("facet scan count overflow"))?;
            for bucket in page.buckets {
                let key = match bucket.value {
                    Value::Relation { collection, id } => FacetKey::Relation {
                        collection: collection.into_owned(),
                        id: id.into_owned(),
                    },
                    value => FacetKey::Scalar(ScalarKey::from_value(&value)?),
                };
                if matches!(&key, FacetKey::Scalar(s) if s.is_container()) || bucket.count == 0 {
                    return Err(Error::InvalidPredicate("invalid facet bucket"));
                }
                let count = totals.entry(key).or_default();
                *count = count
                    .checked_add(bucket.count)
                    .ok_or(Error::InvalidPredicate("facet count overflow"))?;
            }
        }
        Ok(page(totals, req, scanned))
    }
}
impl<R> Collection<'_, R> {
    /// Enumerate observed and configured paths in path order.
    pub fn known_fields(&self) -> Vec<KnownField> {
        known(&self.indexes, &self.seen_paths, self.segments.len())
    }
    /// Enumerate scalar values from a covering field index.
    pub fn facets(&self, req: &FacetRequest) -> Result<FacetPage, Error> {
        self.facets_cancellable(req, &CancelToken::none())
    }
    /// Enumerate scalar values with cooperative cancellation.
    pub fn facets_cancellable(
        &self,
        req: &FacetRequest,
        cancel: &CancelToken,
    ) -> Result<FacetPage, Error> {
        cancel.check()?;
        let field = resolve(&self.indexes, self.segments.len(), &req.path)?;
        if let Some(q) = req.query {
            let terms = super::plan::bind_terms(&q.terms, false, super::plan::clock(q))?;
            let plan = self.plan(&Query::default(), &terms)?;
            let hits = self.select(cancel, &plan, None)?;
            enumerate_facets(
                field,
                hits.iter().map(|h| SegmentScope::Mask(&h.slots)),
                req,
                cancel,
                0,
            )
        } else {
            enumerate_facets(field, std::iter::repeat(SegmentScope::All), req, cancel, 0)
        }
    }
}

#[cfg(test)]
#[path = "facet.test.rs"]
mod tests;
