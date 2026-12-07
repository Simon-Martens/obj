//! Distinct scalar dictionaries with per-record counts.
use super::text::fold_into;
use crate::{
    CancelToken, CaseSensitivity, Collection, Error, Path, Query, Value,
    index::Index,
    model::ScalarKey,
    storage::{
        Slots,
        field::{FieldIndex, FieldSegment},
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

/// Structural and semantic value types observed at a field path during ingestion.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct ObservedTypes(u32);

impl ObservedTypes {
    pub const EMPTY: Self = Self(0);
    pub const NULL: Self = Self(1 << 0);
    pub const BOOL: Self = Self(1 << 1);
    pub const NUMBER: Self = Self(1 << 2);
    pub const STRING: Self = Self(1 << 3);
    pub const ARRAY: Self = Self(1 << 4);
    pub const OBJECT: Self = Self(1 << 5);
    pub const DATE: Self = Self(1 << 6);
    pub const TIME: Self = Self(1 << 7);
    pub const DATETIME: Self = Self(1 << 8);
    pub const IP: Self = Self(1 << 9);
    pub const ID: Self = Self(1 << 10);
    pub const URL: Self = Self(1 << 11);
    pub const EMAIL: Self = Self(1 << 12);
    pub const FILE: Self = Self(1 << 13);
    pub const DIRECTORY: Self = Self(1 << 14);
    pub const RELATION: Self = Self(1 << 15);
    pub const ALL_KNOWN_BITS: u32 = (1 << 16) - 1;

    const BIT_NAMES: [(Self, &'static str); 16] = [
        (Self::NULL, "null"),
        (Self::BOOL, "bool"),
        (Self::NUMBER, "number"),
        (Self::STRING, "string"),
        (Self::ARRAY, "array"),
        (Self::OBJECT, "object"),
        (Self::DATE, "date"),
        (Self::TIME, "time"),
        (Self::DATETIME, "datetime"),
        (Self::IP, "ip"),
        (Self::ID, "id"),
        (Self::URL, "url"),
        (Self::EMAIL, "email"),
        (Self::FILE, "file"),
        (Self::DIRECTORY, "directory"),
        (Self::RELATION, "relation"),
    ];

    /// Construct from persisted raw bitmask, rejecting unknown bits.
    pub const fn from_bits(bits: u32) -> Option<Self> {
        if bits & !Self::ALL_KNOWN_BITS != 0 {
            return None;
        }
        Some(Self(bits))
    }

    /// Raw persisted bitmask value.
    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Map a streamed [`Event`](crate::Event) to its observed type bit.
    #[inline]
    pub const fn from_event(event: crate::Event<'_>) -> Self {
        use crate::Event;
        match event {
            Event::Null => Self::NULL,
            Event::Bool(_) => Self::BOOL,
            Event::Number(_) => Self::NUMBER,
            Event::Text(_) => Self::STRING,
            Event::Array | Event::Element(_) => Self::ARRAY,
            Event::Object | Event::Field(_, _) => Self::OBJECT,
            Event::Date(_) => Self::DATE,
            Event::Time(_) => Self::TIME,
            Event::Datetime(_) => Self::DATETIME,
            Event::Ip(_) => Self::IP,
            Event::Id(_) => Self::ID,
            Event::Url(_) => Self::URL,
            Event::Email(_) => Self::EMAIL,
            Event::File(_) => Self::FILE,
            Event::Directory(_) => Self::DIRECTORY,
            Event::Relation { .. } => Self::RELATION,
        }
    }

    /// Return deterministic, bit-ordered names for all observed types.
    pub fn names(self) -> Vec<&'static str> {
        let mut out = Vec::with_capacity(self.0.count_ones() as usize);
        for (bit, name) in Self::BIT_NAMES {
            if self.contains(bit) {
                out.push(name);
            }
        }
        assert_eq!(out.len(), self.0.count_ones() as usize);
        out
    }
}

const _: () = {
    assert!(ObservedTypes::ALL_KNOWN_BITS == 0xFFFF);
    assert!(ObservedTypes::BIT_NAMES.len() == 16);
    let mut union = 0u32;
    let mut i = 0;
    while i < ObservedTypes::BIT_NAMES.len() {
        let bits = ObservedTypes::BIT_NAMES[i].0.bits();
        assert!(bits.count_ones() == 1);
        assert!(union & bits == 0);
        union |= bits;
        i += 1;
    }
    assert!(union == ObservedTypes::ALL_KNOWN_BITS);
};

impl serde::Serialize for ObservedTypes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.count_ones() as usize))?;
        for (bit, name) in Self::BIT_NAMES {
            if self.contains(bit) {
                seq.serialize_element(name)?;
            }
        }
        seq.end()
    }
}

/// One field path known to a collection (indexed or observed during ingestion).
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct KnownField {
    /// Canonical dotted field path (arrays collapsed, e.g. `contributors.type`).
    pub path: Path,
    /// True when this path has a covering `FieldIndex` supporting O(log N) queries and `facets()`.
    pub indexed: bool,
    /// True when `indexed && scalar_order` (supports zero-scan indexed sorting).
    pub scalar_order: bool,
    /// True when the field index observed multiple values per record.
    pub is_multivalued: bool,
    /// Structural and semantic value types observed at this path across ingested records.
    pub observed_types: ObservedTypes,
    /// Sorted target collection names observed for relation values at this path (empty if none).
    pub relation_targets: Vec<String>,
}

pub(super) fn known(
    indexes: &[Index],
    seen: &[Path],
    seen_types: &[ObservedTypes],
    seen_relations: &[(Path, Vec<String>)],
    segments: usize,
) -> Vec<KnownField> {
    assert_eq!(seen.len(), seen_types.len());
    let mut fields = BTreeMap::new();
    for (path, &observed_types) in seen.iter().zip(seen_types.iter()) {
        fields.insert(
            path,
            KnownField {
                path: path.clone(),
                indexed: false,
                scalar_order: false,
                is_multivalued: observed_types.contains(ObservedTypes::ARRAY),
                observed_types,
                relation_targets: Vec::new(),
            },
        );
    }
    for (path, targets) in seen_relations {
        if let Some(entry) = fields.get_mut(path) {
            entry.relation_targets = targets.clone();
        }
    }
    for index in indexes {
        if let crate::IndexTarget::Field(path) = &index.info.target {
            let covered = index.info.covered_segments as usize == segments;
            let field_idx = index.field_index().expect("field target uses field index");
            let entry = fields.entry(path).or_insert_with(|| KnownField {
                path: path.clone(),
                indexed: false,
                scalar_order: false,
                is_multivalued: false,
                observed_types: ObservedTypes::EMPTY,
                relation_targets: Vec::new(),
            });
            entry.indexed = covered;
            entry.scalar_order = covered && index.info.scalar_order;
            entry.is_multivalued |= field_idx.is_multivalued();
            let targets = field_idx.relation_targets();
            if !targets.is_empty() {
                entry.relation_targets.extend(targets.iter().cloned());
                entry.relation_targets.sort();
                entry.relation_targets.dedup();
            }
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
        .find(|i| matches!(&i.info.target, crate::IndexTarget::Field(p) if p == path))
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

/// Remap a segment-local relation target ID into the field's sorted target ID space.
fn remap_key(mut key: ScalarKey, remap: &[Option<u32>]) -> ScalarKey {
    if let ScalarKey::Relation { ref mut target, .. } = key {
        *target = remap[*target as usize].expect("relation target present in field");
    }
    key
}

/// Compare two facet keys using resolved target collection names when target IDs are not sorted.
fn cmp_facet_key<'a>(
    a: &ScalarKey,
    b: &ScalarKey,
    target_name: &impl Fn(u32) -> &'a str,
) -> std::cmp::Ordering {
    match (a, b) {
        (
            ScalarKey::Relation {
                target: left_target,
                id: left_id,
            },
            ScalarKey::Relation {
                target: right_target,
                id: right_id,
            },
        ) => target_name(*left_target)
            .cmp(target_name(*right_target))
            .then_with(|| left_id.cmp(right_id)),
        _ => a.cmp(b),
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
#[allow(clippy::too_many_arguments)]
fn count_flat_forward_masked(
    store: &flat::FlatFieldStore,
    seg: &FieldSegment,
    remap: &[Option<u32>],
    mask: &Slots,
    req: &FacetRequest,
    filter: &mut PrefixFilter,
    totals: &mut BTreeMap<ScalarKey, u64>,
    cancel: &CancelToken,
) -> Result<(), Error> {
    assert!(!mask.is_empty());
    assert!(store.len() > 0);
    let has_prefix = req.prefix.is_some();
    let mut keys = Vec::new();
    for (i, slot) in mask.iter().enumerate() {
        cancel.check_stride(i)?;
        keys.clear();
        store.forward_keys(slot, &mut keys);
        for key in keys.drain(..) {
            if key.is_container() {
                continue;
            }
            if !req.include_null && matches!(key, ScalarKey::Null) {
                continue;
            }
            if has_prefix {
                let matched = match &key {
                    ScalarKey::String(s)
                    | ScalarKey::Id(s)
                    | ScalarKey::Url(s)
                    | ScalarKey::Email(s)
                    | ScalarKey::File(s)
                    | ScalarKey::Directory(s) => filter.matches_text(s),
                    ScalarKey::Relation { target, id } => {
                        filter.matches_relation(seg.relation_targets.name(*target), id)
                    }
                    _ => false,
                };
                if !matched {
                    continue;
                }
            }
            *totals.entry(remap_key(key, remap)).or_default() += 1;
        }
    }
    Ok(())
}

fn segment_counts(
    seg: &FieldSegment,
    remap: &[Option<u32>],
    scope: SegmentScope<'_>,
    req: &FacetRequest,
    prefix: &mut Prefix,
    totals: &mut BTreeMap<ScalarKey, u64>,
    cancel: &CancelToken,
) -> Result<(), Error> {
    let mask = match scope {
        SegmentScope::All => None,
        SegmentScope::Mask(slots) => Some(slots),
    };
    if seg.count == 0 || mask.is_some_and(Slots::is_empty) {
        return Ok(());
    }
    let store = seg.store.as_flat();
    if let Some(mask) = mask
        && mask.len() <= u64::from(store.len()) / 4
    {
        return count_flat_forward_masked(
            store,
            seg,
            remap,
            mask,
            req,
            &mut prefix.filter,
            totals,
            cancel,
        );
    }
    if req.prefix.is_some() {
        return count_prefixed_segment(seg, remap, mask, prefix, totals, cancel);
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
        count_flat_range(
            store,
            seg,
            remap,
            mask,
            false,
            &mut prefix.filter,
            bounds,
            totals,
            cancel,
        )?;
    }
    Ok(())
}

fn count_prefixed_segment(
    seg: &FieldSegment,
    remap: &[Option<u32>],
    mask: Option<&Slots>,
    prefix: &mut Prefix,
    totals: &mut BTreeMap<ScalarKey, u64>,
    cancel: &CancelToken,
) -> Result<(), Error> {
    let string_bounds = (Included(&prefix.lower), Excluded(&ScalarKey::EmptyArray));
    let filter = &mut prefix.filter;
    let store = seg.store.as_flat();
    count_flat_range(
        store,
        seg,
        remap,
        mask,
        true,
        filter,
        string_bounds,
        totals,
        cancel,
    )?;
    count_flat_typed_prefix(store, seg, remap, mask, filter, totals, cancel)?;
    Ok(())
}

fn add_flat_count(
    key: &[u8],
    posting: &[u8],
    seg: &FieldSegment,
    remap: &[Option<u32>],
    mask: Option<&Slots>,
    totals: &mut BTreeMap<ScalarKey, u64>,
) {
    let count = flat::count_posting_records(posting, seg.count, seg.has_terminal_array, mask);
    if count > 0 {
        *totals
            .entry(remap_key(flat::decode_key(key), remap))
            .or_default() += count;
    }
}

#[allow(clippy::too_many_arguments)]
fn count_flat_range(
    store: &flat::FlatFieldStore,
    seg: &FieldSegment,
    remap: &[Option<u32>],
    mask: Option<&Slots>,
    has_prefix: bool,
    filter: &mut PrefixFilter,
    bounds: (std::ops::Bound<&ScalarKey>, std::ops::Bound<&ScalarKey>),
    totals: &mut BTreeMap<ScalarKey, u64>,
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
        add_flat_count(key, posting, seg, remap, mask, totals);
    }
    Ok(())
}

/// Zero-copy prefix scan over typed string-like and `TAG_RELATION` keys in a flat dictionary.
#[allow(clippy::too_many_arguments)]
fn count_flat_typed_prefix(
    store: &flat::FlatFieldStore,
    seg: &FieldSegment,
    remap: &[Option<u32>],
    mask: Option<&Slots>,
    filter: &mut PrefixFilter,
    totals: &mut BTreeMap<ScalarKey, u64>,
    cancel: &CancelToken,
) -> Result<(), Error> {
    use crate::storage::field::{
        DOMAIN_RELATION, TYPED_TEXT_DOMAIN_FLAGS, relation_bounds, typed_text_bounds,
    };
    let lower_text = filter.sensitive.unwrap_or_default();
    for flag in TYPED_TEXT_DOMAIN_FLAGS {
        if seg.domain_flags & flag == 0 {
            continue;
        }
        let (lo, _, hi) = typed_text_bounds(flag, lower_text).expect("known typed text domain");
        for (i, (key, posting)) in store.raw_range((Included(&lo), hi.as_ref())).enumerate() {
            cancel.check_stride(i)?;
            let s = std::str::from_utf8(&key[1..]).expect("validated typed text key");
            if filter.sensitive.is_some_and(|p| !s.starts_with(p)) {
                break;
            }
            if !filter.matches_text(s) {
                continue;
            }
            add_flat_count(key, posting, seg, remap, mask, totals);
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
                add_flat_count(key, posting, seg, remap, mask, totals);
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
        add_flat_count(key, posting, seg, remap, mask, totals);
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
    let field_targets = field.relation_targets();
    let mut remap = Vec::new();
    for (seg, mask) in field.segments().iter().zip(masks) {
        cancel.check()?;
        remap.clear();
        if !field_targets.is_empty() {
            remap.extend(seg.relation_targets.names().iter().map(|name| {
                field_targets
                    .binary_search_by(|t| t.as_str().cmp(name.as_ref()))
                    .ok()
                    .map(|pos| pos as u32)
            }));
        }
        segment_counts(seg, &remap, mask, req, &mut prefix, &mut totals, cancel)?;
    }
    cancel.check()?;
    let result = page(
        totals,
        req,
        scanned,
        |target| field_targets[target as usize].as_str(),
        true,
    );
    assert!(result.buckets.len() <= req.limit);
    assert!(result.buckets.len() as u64 <= result.distinct_total);
    cancel.check()?;
    Ok(result)
}

fn page<'a>(
    totals: BTreeMap<ScalarKey, u64>,
    req: &FacetRequest,
    scanned_candidates: u64,
    target_name: impl Fn(u32) -> &'a str,
    targets_sorted: bool,
) -> FacetPage {
    let distinct_total = totals.len() as u64;
    let mut entries: Vec<_> = totals.into_iter().collect();
    match req.order {
        FacetOrder::CountDesc => entries.sort_unstable_by(|a, b| {
            b.1.cmp(&a.1).then_with(|| {
                if targets_sorted {
                    a.0.cmp(&b.0)
                } else {
                    cmp_facet_key(&a.0, &b.0, &target_name)
                }
            })
        }),
        FacetOrder::KeyDesc => {
            if targets_sorted {
                entries.reverse();
            } else {
                entries.sort_unstable_by(|a, b| cmp_facet_key(&b.0, &a.0, &target_name));
            }
        }
        FacetOrder::KeyAsc => {
            if !targets_sorted {
                entries.sort_unstable_by(|a, b| cmp_facet_key(&a.0, &b.0, &target_name));
            }
        }
    }
    let buckets: Vec<_> = entries
        .into_iter()
        .skip(req.offset.min(distinct_total) as usize)
        .take(req.limit)
        .map(|(key, count)| {
            let value = match key {
                ScalarKey::Null => Value::Null,
                ScalarKey::Bool(b) => Value::Bool(b),
                ScalarKey::Number(n) => Value::Number(n.to_decimal_string().into()),
                ScalarKey::String(s) => Value::String(s.into()),
                ScalarKey::Date(v) => Value::Date(v),
                ScalarKey::Time(v) => Value::Time(v),
                ScalarKey::Datetime(v) => Value::Datetime(v),
                ScalarKey::Ip(v) => Value::Ip(v),
                ScalarKey::Id(s) => Value::Id(s.into()),
                ScalarKey::Url(s) => Value::Url(s.into()),
                ScalarKey::Email(s) => Value::Email(s.into()),
                ScalarKey::File(s) => Value::File(s.into()),
                ScalarKey::Directory(s) => Value::Directory(s.into()),
                ScalarKey::Relation { target, id } => Value::Relation {
                    collection: target_name(target).to_owned().into(),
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
        let mut totals = BTreeMap::<ScalarKey, u64>::new();
        let mut targets = crate::storage::relations::RelationTargets::default();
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
                    Value::Relation { collection, id } => {
                        if collection.is_empty() {
                            return Err(Error::InvalidPredicate("invalid facet bucket"));
                        }
                        ScalarKey::Relation {
                            target: targets.intern(&collection)?,
                            id: id.into_owned(),
                        }
                    }
                    value => ScalarKey::from_value(&value)?,
                };
                if key.is_container() || bucket.count == 0 {
                    return Err(Error::InvalidPredicate("invalid facet bucket"));
                }
                let count = totals.entry(key).or_default();
                *count = count
                    .checked_add(bucket.count)
                    .ok_or(Error::InvalidPredicate("facet count overflow"))?;
            }
        }
        Ok(page(
            totals,
            req,
            scanned,
            |target| targets.name(target),
            targets.is_empty(),
        ))
    }
}
impl<R> Collection<'_, R> {
    /// Enumerate observed and configured paths in path order.
    pub fn known_fields(&self) -> Vec<KnownField> {
        known(
            &self.indexes,
            &self.seen_paths,
            &self.seen_path_types,
            &self.seen_relations,
            self.segments.len(),
        )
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
