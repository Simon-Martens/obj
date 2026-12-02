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

/// Search bounds and reusable Unicode folding buffer shared by all segments.
struct Prefix<'a> {
    lower: ScalarKey,
    sensitive: Option<&'a str>,
    folded: Option<String>,
    scratch: String,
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
        Self {
            lower: ScalarKey::String(sensitive.unwrap_or_default().into()),
            sensitive,
            folded,
            scratch: String::new(),
        }
    }
    fn matches_fold(s: &str, folded: Option<&str>, scratch: &mut String) -> bool {
        folded.is_none_or(|p| {
            fold_into(s, scratch);
            scratch.starts_with(p)
        })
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
    let Prefix {
        lower,
        sensitive,
        folded,
        scratch,
    } = prefix;
    let low = if req.prefix.is_some() {
        Included(&*lower)
    } else if req.include_null {
        Unbounded
    } else {
        Excluded(&ScalarKey::Null)
    };
    let filter = (*sensitive, folded.as_deref());
    if req.prefix.is_some()
        && seg.domain_flags
            & (crate::storage::field::DOMAIN_ID | crate::storage::field::DOMAIN_RELATION)
            != 0
    {
        count_store_range(
            seg,
            mask,
            filter,
            scratch,
            (Included(&ScalarKey::Id(String::new())), Unbounded),
            totals,
            cancel,
        )?;
    }
    let domain_range = (Excluded(&ScalarKey::NonEmptyObject), Unbounded);
    for bounds in std::iter::once((low, Excluded(&ScalarKey::EmptyArray)))
        .chain(req.prefix.is_none().then_some(domain_range))
    {
        if let Store::Flat(store) = seg.store.as_ref() {
            count_flat_range(
                store,
                seg,
                mask,
                req.prefix.is_some(),
                filter,
                scratch,
                bounds,
                totals,
                cancel,
            )?;
        } else {
            count_store_range(seg, mask, filter, scratch, bounds, totals, cancel)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn count_flat_range(
    store: &flat::FlatFieldStore,
    seg: &FieldSegment,
    mask: Option<&Slots>,
    has_prefix: bool,
    (sensitive, folded): (Option<&str>, Option<&str>),
    scratch: &mut String,
    bounds: (std::ops::Bound<&ScalarKey>, std::ops::Bound<&ScalarKey>),
    totals: &mut BTreeMap<FacetKey, u64>,
    cancel: &CancelToken,
) -> Result<(), Error> {
    for (i, (key, posting)) in store.raw_range(bounds).enumerate() {
        cancel.check_stride(i)?;
        if has_prefix {
            let s = std::str::from_utf8(&key[1..]).expect("validated string key");
            if sensitive.is_some_and(|p| !s.starts_with(p)) {
                break;
            }
            if !Prefix::matches_fold(s, folded, scratch) {
                continue;
            }
        }
        let count = flat::count_posting_records(posting, seg.count, seg.has_terminal_array, mask);
        if count > 0 {
            *totals
                .entry(FacetKey::resolve(flat::decode_key(key), seg))
                .or_default() += count;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn count_store_range(
    seg: &FieldSegment,
    mask: Option<&Slots>,
    (sensitive, folded): (Option<&str>, Option<&str>),
    scratch: &mut String,
    bounds: (std::ops::Bound<&ScalarKey>, std::ops::Bound<&ScalarKey>),
    totals: &mut BTreeMap<FacetKey, u64>,
    cancel: &CancelToken,
) -> Result<(), Error> {
    for (i, posting) in seg.store.range(bounds)?.enumerate() {
        cancel.check_stride(i)?;
        let posting = posting?;
        let prefixed;
        let text = match posting.key.as_ref() {
            ScalarKey::String(s) | ScalarKey::Id(s) => Some(s.as_str()),
            ScalarKey::Relation { target, id }
                if sensitive.or(folded).is_some_and(|p| p.contains(':')) =>
            {
                prefixed = format!("{}:{id}", seg.relation_targets.name(*target));
                Some(prefixed.as_str())
            }
            ScalarKey::Relation { id, .. } => Some(id.as_str()),
            _ => None,
        };
        if let Some(s) = text {
            if sensitive.is_some_and(|p| !s.starts_with(p)) {
                continue;
            }
            if !Prefix::matches_fold(s, folded, scratch) {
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
