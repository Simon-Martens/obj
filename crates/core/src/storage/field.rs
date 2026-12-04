use super::{Backend, Cursor, KeyBounds, Prepared, Slots, Store};
use crate::{
    Comparison, Error, PathStep,
    diagnostics::{IndexInventory, ScanReason},
    index::{Index, IndexInfo, IndexTarget},
    model::ScalarKey,
    query::term::{BoundTerm, BoundValue},
};
use std::{
    borrow::Cow,
    collections::BTreeSet,
    ops::Bound::{self, Unbounded},
    sync::Arc,
};

// Separate selected scalar values from scalar elements of selected arrays in a single posting.
pub(super) const ELEMENT_BASE: u32 = crate::segmentation::SEGMENT_RECORDS_MAX;
pub(super) fn posting_slot(slot: u32, element: bool) -> u32 {
    if element { ELEMENT_BASE + slot } else { slot }
}

pub(crate) const DOMAIN_DATE: u8 = 1;
pub(crate) const DOMAIN_TIME: u8 = 2;
pub(crate) const DOMAIN_DATETIME: u8 = 4;
pub(crate) const DOMAIN_IP: u8 = 8;

pub(crate) const DOMAIN_ID: u8 = 16;
pub(crate) const DOMAIN_RELATION: u8 = 32;

/// One worker's field dictionary and its observed ordering capability.
#[derive(Clone)]
pub(crate) struct FieldSegment {
    pub(crate) domain_flags: u8,
    pub(crate) store: Arc<Store<ScalarKey>>,
    pub(super) scalar_order: bool,
    pub(crate) present: Option<Arc<Slots>>,
    pub(crate) count: u32,
    // Set by traversing an array implicitly, explicitly, or at the field itself.
    is_multivalued: bool,
    // A terminal array alone still contributes just one whole value to :length.
    repeated_targets: bool,
    pub(super) direct_strings: bool,
    pub(crate) element_strings: bool,
    pub(crate) relation_targets: Arc<super::relations::RelationTargets>,
    // The element plane contains scalar values from terminal arrays.
    pub(crate) has_terminal_array: bool,
}

/// Snapshot of `FieldSegment` metadata flags for per-file rollback.
#[cfg(feature = "file-ingestion")]
#[derive(Clone, Copy)]
pub(crate) struct FieldSegmentCheckpoint {
    domain_flags: u8,
    scalar_order: bool,
    is_multivalued: bool,
    repeated_targets: bool,
    direct_strings: bool,
    element_strings: bool,
    has_terminal_array: bool,
    had_present: bool,
}

impl FieldSegment {
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn checkpoint(&self) -> FieldSegmentCheckpoint {
        FieldSegmentCheckpoint {
            domain_flags: self.domain_flags,
            scalar_order: self.scalar_order,
            is_multivalued: self.is_multivalued,
            repeated_targets: self.repeated_targets,
            direct_strings: self.direct_strings,
            element_strings: self.element_strings,
            has_terminal_array: self.has_terminal_array,
            had_present: self.present.is_some(),
        }
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn rollback(&mut self, cp: FieldSegmentCheckpoint, start_slot: u32) {
        self.domain_flags = cp.domain_flags;
        self.scalar_order = cp.scalar_order;
        self.is_multivalued = cp.is_multivalued;
        self.repeated_targets = cp.repeated_targets;
        self.direct_strings = cp.direct_strings;
        self.element_strings = cp.element_strings;
        self.has_terminal_array = cp.has_terminal_array;
        if !cp.had_present {
            self.present = None;
        } else if let Some(present) = &mut self.present {
            Arc::get_mut(present)
                .expect("single builder")
                .truncate_from(start_slot);
        }
        self.writable().rollback_slots(start_slot, ELEMENT_BASE);
    }

    /// Append all indexed `ScalarKey`s for `slot` (ascending key order) into `out`.
    pub(crate) fn forward_keys(&self, slot: u32, out: &mut Vec<ScalarKey>) -> Result<(), Error> {
        assert!(slot < self.count);
        if let Store::Flat(store) = self.store.as_ref() {
            store.forward_keys(slot, out);
            return Ok(());
        }
        let element_slot = ELEMENT_BASE + slot;
        for entry in self.store.range((Unbounded, Unbounded))? {
            let entry = entry?;
            if entry.slots.contains(slot)
                || (self.has_terminal_array && entry.slots.contains(element_slot))
            {
                out.push(entry.key.into_owned());
            }
        }
        Ok(())
    }
    /// Resolve indexed values by slot, scanning the dictionary on BTree backends.
    pub(crate) fn forward_value(&self, slot: u32) -> Result<crate::IndexedFieldValue, Error> {
        assert!(slot < self.count);
        if let Store::Flat(store) = self.store.as_ref() {
            return Ok(store.forward_value(slot, &self.relation_targets));
        }
        let mut keys = Vec::new();
        self.forward_keys(slot, &mut keys)?;
        Ok(classify_indexed_keys(&keys, &self.relation_targets))
    }
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn flags_byte(&self) -> u8 {
        u8::from(self.scalar_order)
            | (u8::from(self.is_multivalued) << 1)
            | (u8::from(self.has_terminal_array) << 2)
            | (u8::from(self.present.is_none()) << 3)
            | (u8::from(self.repeated_targets) << 4)
            | (u8::from(self.direct_strings) << 5)
            | (u8::from(self.element_strings) << 6)
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn from_persisted(
        store: super::flat::FlatFieldStore,
        flags: u8,
        domain_flags: u8,
        present: Option<Slots>,
        count: u32,
    ) -> Self {
        Self::from_store(Store::Flat(store), flags, domain_flags, present, count)
    }

    #[cfg(feature = "file-ingestion")]
    pub(super) fn from_store(
        store: Store<ScalarKey>,
        flags: u8,
        domain_flags: u8,
        present: Option<Slots>,
        count: u32,
    ) -> Self {
        assert!(flags < 128);
        assert!(domain_flags < 64);
        let segment = Self {
            domain_flags,
            store: Arc::new(store),
            count,
            repeated_targets: flags & 16 != 0,
            direct_strings: flags & 32 != 0,
            element_strings: flags & 64 != 0,
            relation_targets: Default::default(),
            present: present.map(Arc::new),
            scalar_order: (flags & 1) != 0,
            is_multivalued: (flags & 2) != 0,
            has_terminal_array: (flags & 4) != 0,
        };
        assert_eq!(segment.flags_byte(), flags);
        segment
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn store_ref(&self) -> &Store<ScalarKey> {
        &self.store
    }

    pub(super) fn new(backend: super::DictionaryBackend) -> Self {
        Self {
            domain_flags: 0,
            store: backend.create(),
            repeated_targets: false,
            direct_strings: false,
            element_strings: false,
            relation_targets: Default::default(),
            count: 0,
            present: Some(Arc::new(Slots::default())),
            scalar_order: true,
            is_multivalued: false,
            has_terminal_array: false,
        }
    }

    /// Local integers for the same collection can differ between dictionary segments.
    fn contains_target(&self, i: usize) -> Result<bool, Error> {
        let (lo, hi) = relation_bounds(u32::try_from(i).expect("segment target"));
        if let Store::Flat(store) = self.store.as_ref() {
            return Ok(store.raw_range((lo.as_ref(), hi.as_ref())).next().is_some());
        }
        Ok(self
            .store
            .range((lo.as_ref(), hi.as_ref()))?
            .next()
            .transpose()?
            .is_some())
    }

    pub(super) fn finish_order(&mut self) {
        if self.domain_flags & (DOMAIN_ID | DOMAIN_RELATION) == 0 {
            return;
        }
        self.scalar_order &=
            self.domain_flags.count_ones() == 1 && !self.direct_strings && !self.element_strings;
        if self.scalar_order
            && self.domain_flags == DOMAIN_RELATION
            && self.relation_targets.len() > 1
        {
            self.scalar_order = (0..self.relation_targets.len())
                .filter(|&i| self.contains_target(i).expect("sealed relation field"))
                .take(2)
                .count()
                <= 1;
        }
    }

    pub(super) fn observe_event(&mut self, event: crate::Event<'_>) {
        use crate::Event;
        self.domain_flags |= match event {
            Event::Date(_) => DOMAIN_DATE,
            Event::Time(_) => DOMAIN_TIME,
            Event::Datetime(_) => DOMAIN_DATETIME,
            Event::Ip(_) => DOMAIN_IP,
            Event::Id(_) => DOMAIN_ID,
            Event::Relation { .. } => DOMAIN_RELATION,
            _ => 0,
        };
    }

    // Only sealed dictionaries are shared with snapshots.
    fn writable(&mut self) -> &mut Store<ScalarKey> {
        Arc::get_mut(&mut self.store).expect("open segment has one owner")
    }

    pub(super) fn insert(&mut self, slot: u32, key: ScalarKey) -> Result<(), Error> {
        self.writable().insert(key, slot)?;
        Ok(())
    }

    pub(super) fn mark_present(&mut self, slot: u32) {
        Arc::get_mut(self.present.as_mut().expect("unsealed field"))
            .expect("single builder")
            .insert(slot);
    }

    pub(super) fn finish_presence(&mut self, count: u32) {
        self.count = count;
        if self
            .present
            .as_ref()
            .is_some_and(|s| s.len() == u64::from(count))
        {
            self.present = None;
        }
    }

    pub(super) fn implicit_array(&mut self) {
        self.scalar_order = false;
        self.is_multivalued = true;
        self.repeated_targets = true;
    }

    pub(super) fn mark_container(&mut self, key: &ScalarKey) {
        assert!(key.is_container());
        self.has_terminal_array |= matches!(key, ScalarKey::NonEmptyArray | ScalarKey::EmptyArray);
        self.is_multivalued |= self.has_terminal_array;
        self.scalar_order = false;
    }

    pub(super) fn seal_flat(&mut self, store: super::flat::FlatFieldStore) {
        assert!(matches!(*self.store, Store::Flat(_)));
        self.store = Arc::new(Store::Flat(store));
        assert_eq!(Arc::strong_count(&self.store), 1);
    }

    pub(super) fn container(&mut self, slot: u32, key: ScalarKey) -> Result<(), Error> {
        self.mark_container(&key);
        self.writable().insert(key, slot)?;
        Ok(())
    }

    pub(super) fn scalar(
        &mut self,
        slot: u32,
        event: crate::Event<'_>,
        buffer: &mut String,
    ) -> Result<(), Error> {
        let key = match event {
            crate::Event::Null => ScalarKey::Null,
            crate::Event::Bool(b) => ScalarKey::Bool(b),
            crate::Event::Number(n) => ScalarKey::Number(crate::model::NumberKey::parse(n)?),
            crate::Event::Id(s) => ScalarKey::Id(s.into()),
            crate::Event::Text(s) => {
                if buffer.capacity() > 0 {
                    buffer.clear();
                    buffer.push_str(s);
                    let key = ScalarKey::String(std::mem::take(buffer));
                    let found = self.writable().insert_existing(&key, slot)?;
                    let ScalarKey::String(probe) = key else {
                        unreachable!("probe is a string")
                    };
                    *buffer = probe;
                    if found {
                        return Ok(());
                    }
                }
                // Give the dictionary an exact-sized string and retain the reusable probe.
                if self
                    .writable()
                    .insert(ScalarKey::String(s.to_owned()), slot)?
                {
                    buffer.reserve(s.len().max(16));
                }
                return Ok(());
            }
            v if let Some(key) = v.domain_key() => key,
            _ => unreachable!("expected scalar event"),
        };
        self.writable().insert(key, slot)?;
        Ok(())
    }
}

/// Ordered field postings, one dictionary per covered segment.
#[derive(Clone)]
pub(crate) struct FieldIndex {
    pub(crate) domain_flags: u8,
    stores: Vec<FieldSegment>,
    has_non_empty_object: bool,
    // Sorted, deduplicated target collection names observed across all covered segments.
    relation_targets: Vec<String>,
    scalar_order: bool,
    is_multivalued: bool,
    pub(crate) has_terminal_array: bool,
}

impl FieldIndex {
    /// True when every segment has a single-valued flat forward column (at most one key per slot).
    ///
    /// Rejects multivalued/array fields, legacy BTree stores, and duplicate JSON object keys
    /// whose segment encoded `FWD_MULTI_CSR`.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn is_single_valued_forward(&self) -> bool {
        !self.is_multivalued
            && !self.has_terminal_array
            && self.stores.iter().all(|seg| {
                matches!(seg.store.as_ref(), Store::Flat(store) if store.is_single_valued_forward())
            })
    }

    #[cfg(feature = "file-ingestion")]
    /// Read one single-valued sort key for `(segment, slot)` directly from the forward column.
    ///
    /// Caller must verify `!self.is_multivalued() && !self.has_terminal_array` first so implicit
    /// arrays cannot leak element values as direct sort keys.
    pub(crate) fn forward_sort_key(
        &self,
        segment: usize,
        slot: u32,
        logical_ordinal: u64,
        scratch: &mut Vec<ScalarKey>,
    ) -> Result<Option<ScalarKey>, Error> {
        assert!(!self.is_multivalued);
        assert!(!self.has_terminal_array);
        let seg = self
            .stores
            .get(segment)
            .ok_or_else(|| Error::Storage("missing segment for forward sort key".into()))?;
        scratch.clear();
        seg.forward_keys(slot, scratch)?;
        assert!(scratch.len() <= 1);
        let Some(key) = scratch.pop() else {
            return Ok(None);
        };
        if key.is_container() {
            return Err(Error::ContainerSortKey {
                ordinal: logical_ordinal,
            });
        }
        Ok(Some(match key {
            ScalarKey::Id(id) | ScalarKey::Relation { id, .. } => ScalarKey::String(id),
            other => other,
        }))
    }

    /// Read a single-valued relation target `(collection_name, id)` for `(segment, slot)`.
    ///
    /// Requires a single-valued field without terminal arrays or non-empty inline objects.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn forward_relation_hop<'a>(
        &'a self,
        segment: usize,
        slot: u32,
        scratch: &mut Vec<ScalarKey>,
    ) -> Result<Option<(&'a str, String)>, Error> {
        assert!(!self.is_multivalued);
        assert!(!self.has_terminal_array);
        assert!(!self.has_non_empty_object);
        let seg = self
            .stores
            .get(segment)
            .ok_or_else(|| Error::Storage("missing segment for relation hop".into()))?;
        scratch.clear();
        seg.forward_keys(slot, scratch)?;
        assert!(scratch.len() <= 1);
        match scratch.pop() {
            Some(ScalarKey::Relation { target, id }) => {
                Ok(Some((seg.relation_targets.name(target), id)))
            }
            // Missing or any non-Relation scalar (null, bool, number, string, empty container)
            // produces no hop; `!has_non_empty_object` guarantees no inline object child exists.
            _ => Ok(None),
        }
    }
    /// Read the indexed field value(s) for `(segment, slot)`, or `Ok(None)` if `segment` is uncovered.
    pub(crate) fn forward_value(
        &self,
        segment: usize,
        slot: u32,
    ) -> Result<Option<crate::IndexedFieldValue>, Error> {
        let Some(seg) = self.stores.get(segment) else {
            return Ok(None);
        };
        Ok(Some(seg.forward_value(slot)?))
    }
    pub(crate) fn segments(&self) -> &[FieldSegment] {
        &self.stores
    }
    pub(crate) fn is_multivalued(&self) -> bool {
        self.is_multivalued
    }
    /// Mixed inline objects require evaluating the suffix on the source record too.
    #[cfg_attr(not(feature = "file-ingestion"), allow(dead_code))]
    pub(crate) fn has_non_empty_object(&self) -> bool {
        self.has_non_empty_object
    }

    /// Sorted names of target collections observed in this field's relation postings.
    pub(crate) fn relation_targets(&self) -> &[String] {
        &self.relation_targets
    }
    /// True when any covered segment observed `Event::Id` values at this field.
    pub(crate) fn has_ids(&self) -> bool {
        self.domain_flags & DOMAIN_ID != 0
    }
    pub(super) fn new(segment_count: usize) -> Self {
        Self {
            domain_flags: 0,
            stores: Vec::with_capacity(segment_count),
            relation_targets: Vec::new(),
            has_non_empty_object: false,
            scalar_order: true,
            is_multivalued: false,
            has_terminal_array: false,
        }
    }

    pub(super) fn push(&mut self, segment: FieldSegment) {
        self.domain_flags |= segment.domain_flags;
        self.scalar_order &= segment.scalar_order;
        self.is_multivalued |= segment.is_multivalued;
        self.has_terminal_array |= segment.has_terminal_array;
        self.stores.push(segment);
    }

    pub(super) fn seal(mut self, path: crate::Path, covered_slots: u64) -> Index {
        if self.domain_flags & DOMAIN_RELATION != 0 {
            self.has_non_empty_object =
                self.stores
                    .iter()
                    .any(|segment| match segment.store.as_ref() {
                        Store::Flat(store) => {
                            store.contains_raw(&[super::flat::TAG_NON_EMPTY_OBJECT])
                        }
                        store => store
                            .get(&ScalarKey::NonEmptyObject)
                            .expect("sealed field")
                            .is_some(),
                    });
            let mut names = Vec::new();
            for seg in &self.stores {
                if seg.domain_flags & DOMAIN_RELATION == 0 {
                    continue;
                }
                for (i, name) in seg.relation_targets.names().iter().enumerate() {
                    if seg.contains_target(i).expect("sealed relation field") {
                        names.push(name.to_string());
                    }
                }
            }
            names.sort();
            names.dedup();
            self.relation_targets = names;
        }
        let typed = self.domain_flags & (DOMAIN_ID | DOMAIN_RELATION) != 0;
        let ordered = !typed
            || (self.domain_flags.count_ones() == 1
                && !self
                    .stores
                    .iter()
                    .any(|f| f.direct_strings || f.element_strings)
                && self.relation_targets.len() < 2);
        let info = IndexInfo {
            scalar_order: ordered && self.scalar_order && !path.0.contains(&PathStep::Each),
            target: IndexTarget::Field(path),
            equality: true,
            range: true,
            literal_text: false,
            covered_segments: self.stores.len() as u32,
            covered_slots,
        };
        Index::new(info, Backend::Field(self))
    }

    pub(super) fn prepare<'a>(
        &'a self,
        term: &'a BoundTerm<'a>,
    ) -> Result<Prepared<'a>, ScanReason> {
        let BoundTerm::Predicate(predicate) = term else {
            return Err(ScanReason::UnsupportedComparison);
        };
        let value = predicate
            .literal()
            .ok_or(ScanReason::UnsupportedComparison)?;
        if matches!(value, BoundValue::Relation { .. }) {
            return Err(ScanReason::UnsupportedComparison);
        }
        if let Some(kind) = predicate.modifier {
            use crate::Modifier::*;
            if (kind == Length && self.domain_flags & (DOMAIN_ID | DOMAIN_RELATION) != 0)
                || kind == Lower
                || (kind == Length && self.has_terminal_array && !array_shape_suffices(predicate))
            {
                return Err(ScanReason::UnsupportedComparison);
            }
            return Ok(Prepared::Modifier {
                index: self,
                predicate,
            });
        }
        let repeated = self.is_multivalued || predicate.path.0.contains(&PathStep::Each);
        let universal = predicate.quantifier == crate::Quantifier::All && repeated;
        let comparison = predicate.comparison;
        if let Some(prepared) = self.prepare_domain(value, comparison, universal)? {
            return Ok(prepared);
        }
        if comparison != Comparison::Eq && (universal || !comparison.is_range()) {
            return Err(ScanReason::UnsupportedComparison);
        }
        if universal
            && matches!(value, BoundValue::Container(crate::Literal::Array(v)) if v.is_empty())
        {
            return Ok(Prepared::Modifier {
                index: self,
                predicate,
            });
        }
        let verify = universal
            || match value {
                BoundValue::Container(crate::Literal::Array(items)) => !items.is_empty(),
                BoundValue::Container(crate::Literal::Object(fields)) => !fields.is_empty(),
                _ => false,
            };
        // The dictionary's key representation is only needed on the first actual lookup.
        Ok(Prepared::Field {
            index: self,
            comparison,
            value,
            key: std::sync::OnceLock::new(),
            verify,
        })
    }

    fn prepare_domain<'a>(
        &'a self,
        value: &'a BoundValue<'a>,
        comparison: Comparison,
        universal: bool,
    ) -> Result<Option<Prepared<'a>>, ScanReason> {
        if let BoundValue::Pattern(pattern) = value
            && self.domain_flags & (DOMAIN_ID | DOMAIN_RELATION) != 0
            && self.domain_flags & !(DOMAIN_ID | DOMAIN_RELATION) == 0
            && self
                .stores
                .iter()
                .all(|seg| !seg.direct_strings && !seg.element_strings)
        {
            return Ok(Some(Prepared::TypedPattern {
                index: self,
                comparison,
                pattern,
                universal,
            }));
        }
        if !comparison.is_contains() {
            let ranges = if let BoundValue::Text(s) = value
                && self.domain_flags != 0
            {
                if self.domain_flags & (DOMAIN_ID | DOMAIN_RELATION) != 0 {
                    if self.domain_flags & !(DOMAIN_ID | DOMAIN_RELATION) != 0
                        || self
                            .stores
                            .iter()
                            .any(|seg| seg.direct_strings || seg.element_strings)
                    {
                        return Err(ScanReason::UnsupportedComparison);
                    }
                    return Ok(Some(Prepared::TextDomain {
                        index: self,
                        comparison,
                        value: s,
                        universal,
                    }));
                }
                if self.has_terminal_array || self.stores.iter().any(|seg| seg.direct_strings) {
                    return Err(ScanReason::UnsupportedComparison);
                }
                Some(self.quoted_ranges(s, comparison))
            } else {
                domain_ranges(value, comparison)
            };
            if let Some(ranges) = ranges {
                return Ok(Some(Prepared::Domain {
                    index: self,
                    ranges,
                    universal,
                }));
            }
        }
        Ok(None)
    }

    pub(super) fn lookup<'a>(
        &'a self,
        segment: usize,
        comparison: Comparison,
        value: &BoundValue<'_>,
        key: &std::sync::OnceLock<ScalarKey>,
        input: Option<&Slots>,
    ) -> Result<Option<Cow<'a, Slots>>, Error> {
        self.stores
            .get(segment)
            .map(|store| {
                let key = key.get_or_init(|| posting_key(value));
                if store.has_terminal_array && store.count > 0 {
                    let raw = field_probe(&store.store, comparison, key, None)?;
                    let mut slots =
                        selected_slots(store, &raw, !matches!(value, BoundValue::Container(_)));
                    if let Some(input) = input {
                        slots.intersect(input);
                    }
                    return Ok(Cow::Owned(slots));
                }
                field_probe(&store.store, comparison, key, input)
            })
            .transpose()
    }

    pub(super) fn lookup_pattern(
        &self,
        segment: usize,
        comparison: Comparison,
        pattern: &crate::query::predicate::Pattern,
        universal: bool,
        input: Option<&Slots>,
    ) -> Result<Option<Cow<'_, Slots>>, Error> {
        let Some(seg) = self.stores.get(segment) else {
            return Ok(None);
        };
        if input.is_some_and(Slots::is_empty) {
            return Ok(Some(Cow::Owned(Slots::default())));
        }
        let positive = matches!(
            comparison,
            Comparison::Contains | Comparison::ContainsInsensitive
        );
        let (good, bad) = match seg.store.as_ref() {
            Store::Flat(store) => scan_flat_pattern(store, pattern, positive, universal),
            _ => scan_store_pattern(seg, pattern, positive, universal)?,
        };
        let mut rows = if seg.has_terminal_array {
            selected_slots(seg, &good, true)
        } else {
            good
        };
        if universal {
            let excluded = if seg.has_terminal_array {
                selected_slots(seg, &bad, true)
            } else {
                bad
            };
            rows.subtract(&excluded);
        }
        if let Some(input) = input {
            rows.intersect(input);
        }
        Ok(Some(Cow::Owned(rows)))
    }

    pub(super) fn lookup_text_domain(
        &self,
        segment: usize,
        comparison: Comparison,
        text: &str,
        universal: bool,
        input: Option<&Slots>,
    ) -> Result<Option<Cow<'_, Slots>>, Error> {
        use Bound::{Excluded, Included};
        let Some(seg) = self.stores.get(segment) else {
            return Ok(None);
        };
        let mut ranges = Vec::new();
        let mut add = |exact: ScalarKey, first, last| match comparison {
            Comparison::Eq => ranges.push((Included(exact.clone()), Included(exact))),
            Comparison::Ne => {
                ranges.push((first, Excluded(exact.clone())));
                ranges.push((Excluded(exact), last));
            }
            Comparison::Lt => ranges.push((first, Excluded(exact))),
            Comparison::Le => ranges.push((first, Included(exact))),
            Comparison::Gt => ranges.push((Excluded(exact), last)),
            Comparison::Ge => ranges.push((Included(exact), last)),
            _ => unreachable!("text range comparison"),
        };
        if seg.domain_flags & DOMAIN_ID != 0 {
            add(
                ScalarKey::Id(text.into()),
                Included(ScalarKey::Id(String::new())),
                Excluded(ScalarKey::Relation {
                    target: 0,
                    id: String::new(),
                }),
            );
        }
        if seg.domain_flags & DOMAIN_RELATION != 0 {
            for i in 0..seg.relation_targets.len() {
                let target = u32::try_from(i).expect("interned target");
                let (lo, hi) = relation_bounds(target);
                add(
                    ScalarKey::Relation {
                        target,
                        id: text.into(),
                    },
                    lo,
                    hi,
                );
            }
        }
        self.lookup_domain(segment, &ranges, universal, input)
    }

    /// Each segment resolves the collection before probing its local dictionary.
    pub(crate) fn relation_rows<S: AsRef<str>>(
        &self,
        collection: &str,
        ids: Option<&[S]>,
        cancel: &crate::CancelToken,
    ) -> Result<Vec<Slots>, Error> {
        let mut membership = None;
        let mut probe = Vec::new();
        self.stores
            .iter()
            .map(|seg| {
                cancel.check()?;
                let Some(target) = seg.relation_targets.lookup(collection) else {
                    return Ok(Slots::default());
                };
                let mut rows = Slots::default();
                // For broad joins a dictionary pass visits each encoded posting at most once.
                if let Some(ids) = ids
                    && let Store::Flat(store) = seg.store.as_ref()
                    && !ids.is_empty()
                    && ids.len() >= (store.len() as usize).div_ceil(4)
                {
                    let ids = membership.get_or_insert_with(|| {
                        ids.iter()
                            .map(AsRef::as_ref)
                            .collect::<std::collections::HashSet<&str>>()
                    });
                    return matching_relation_rows(store, target, ids, cancel);
                }
                if let Some(ids) = ids {
                    for (i, id) in ids.iter().enumerate() {
                        cancel.check_stride(i)?;
                        let posting = match seg.store.as_ref() {
                            Store::Flat(store) => {
                                probe.clear();
                                probe.push(super::flat::TAG_RELATION);
                                probe.extend_from_slice(&target.to_be_bytes());
                                probe.extend_from_slice(id.as_ref().as_bytes());
                                store.get_raw(&probe).map(Cow::Owned)
                            }
                            store => store.get(&ScalarKey::Relation {
                                target,
                                id: id.as_ref().into(),
                            })?,
                        };
                        if let Some(slots) = posting {
                            rows.union(&slots);
                        }
                    }
                } else {
                    let (lo, hi) = relation_bounds(target);
                    for (i, posting) in seg.store.range((lo.as_ref(), hi.as_ref()))?.enumerate() {
                        cancel.check_stride(i)?;
                        rows.union(&posting?.slots);
                    }
                }
                if seg.has_terminal_array {
                    Ok(selected_slots(seg, &rows, true))
                } else {
                    Ok(rows)
                }
            })
            .collect()
    }

    fn quoted_ranges(
        &self,
        text: &str,
        comparison: Comparison,
    ) -> Vec<(Bound<ScalarKey>, Bound<ScalarKey>)> {
        use crate::FieldType;
        // Date operands already span both date keys and the corresponding UTC datetimes.
        let calendar_family = if self.domain_flags & DOMAIN_DATETIME != 0 {
            FieldType::Datetime
        } else {
            FieldType::Date
        };
        let mut ranges = Vec::new();
        for (flags, family) in [
            (DOMAIN_DATE | DOMAIN_DATETIME, calendar_family),
            (DOMAIN_TIME, FieldType::Time),
            (DOMAIN_IP, FieldType::Ip),
        ] {
            if self.domain_flags & flags != 0
                && let Some(bound) = BoundValue::quoted_domain(family, text, comparison)
            {
                ranges.extend(domain_ranges(&bound, comparison).expect("parsed a domain operand"));
            }
        }
        ranges
    }

    pub(super) fn lookup_domain<'a>(
        &'a self,
        segment: usize,
        ranges: &[(Bound<ScalarKey>, Bound<ScalarKey>)],
        universal: bool,
        input: Option<&Slots>,
    ) -> Result<Option<Cow<'a, Slots>>, Error> {
        let Some(seg) = self.stores.get(segment) else {
            return Ok(None);
        };
        let mut rows = Slots::default();
        for (lo, hi) in ranges {
            for item in seg.store.range((lo.as_ref(), hi.as_ref()))? {
                rows.union(&item?.slots);
            }
        }
        if seg.has_terminal_array {
            rows = selected_slots(seg, &rows, true);
        }
        if universal && seg.is_multivalued && !rows.is_empty() {
            use std::ops::RangeBounds;
            // A flattened row matches ALL only if it contributed at least one match
            // and no failing leaf. Arrays are traversal markers, objects are leaves.
            for item in seg.store.range((Unbounded, Unbounded))? {
                let item = item?;
                if !matches!(*item.key, ScalarKey::EmptyArray | ScalarKey::NonEmptyArray)
                    && !ranges.iter().any(|range| range.contains(item.key.as_ref()))
                {
                    rows.subtract(&selected_slots(seg, &item.slots, true));
                    if rows.is_empty() {
                        break;
                    }
                }
            }
        }
        if let Some(mask) = input {
            rows.intersect(mask);
        }
        Ok(Some(Cow::Owned(rows)))
    }

    pub(super) fn modified<'a>(
        &'a self,
        segment: usize,
        p: &crate::query::predicate::Predicate<'_>,
    ) -> Result<Option<Cow<'a, Slots>>, Error> {
        use crate::Modifier::*;
        let Some(field) = self.stores.get(segment) else {
            return Ok(None);
        };
        assert!(field.count <= ELEMENT_BASE);
        if field.count == 0 {
            return Ok(Some(Cow::Owned(Slots::default())));
        }
        let slots = match (p.modifier, p.literal()) {
            (Some(kind @ (Exists | Null)), Some(BoundValue::Bool(b))) => {
                let found = if kind == Exists {
                    field
                        .present
                        .as_deref()
                        .map_or_else(|| Cow::Owned(Slots::all(field.count)), Cow::Borrowed)
                } else {
                    let raw = field.store.get(&ScalarKey::Null)?.unwrap_or_default();
                    if field.has_terminal_array {
                        Cow::Owned(selected_slots(field, &raw, true))
                    } else {
                        raw
                    }
                };
                if *b == (p.comparison == Comparison::Eq) {
                    found
                } else {
                    let mut complement = Slots::all(field.count);
                    complement.subtract(&found);
                    Cow::Owned(complement)
                }
            }
            (Some(Length), Some(BoundValue::Number(n))) => Cow::Owned(length_slots(field, p, n)?),
            // Multiple selected containers may disagree. Only direct occurrences count here.
            (None, Some(BoundValue::Container(crate::Literal::Array(v)))) if v.is_empty() => {
                let mut empty = field
                    .store
                    .get(&ScalarKey::EmptyArray)?
                    .unwrap_or_default()
                    .into_owned();
                if field.repeated_targets && !empty.is_empty() {
                    for entry in field.store.range((Unbounded, Unbounded))? {
                        let entry = entry?;
                        if *entry.key != ScalarKey::EmptyArray {
                            empty.subtract(&selected_slots(field, &entry.slots, false));
                            if empty.is_empty() {
                                break;
                            }
                        }
                    }
                }
                Cow::Owned(empty)
            }
            _ => unreachable!("validated indexed modifier"),
        };
        assert!(field.count <= ELEMENT_BASE);
        debug_assert!(slots.iter().all(|slot| slot < field.count));
        Ok(Some(slots))
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn leaf_slots(
        &self,
        segment: usize,
        cancel: &crate::CancelToken,
    ) -> Result<Option<Slots>, Error> {
        let Some(seg) = self.stores.get(segment) else {
            return Ok(None);
        };
        if seg.count == 0 {
            return Ok(Some(Slots::default()));
        }
        if !seg.has_terminal_array {
            return Ok(Some(
                seg.present
                    .as_deref()
                    .cloned()
                    .unwrap_or_else(|| Slots::all(seg.count)),
            ));
        }
        let mut rows = Slots::default();
        for (i, item) in seg.store.range((Unbounded, Unbounded))?.enumerate() {
            cancel.check_stride(i)?;
            let item = item?;
            if !matches!(*item.key, ScalarKey::EmptyArray | ScalarKey::NonEmptyArray) {
                rows.union(&selected_slots(seg, &item.slots, true));
            }
        }
        Ok(Some(rows))
    }

    pub(super) fn ordered_range(
        &self,
        segment: usize,
        bounds: KeyBounds<'_, ScalarKey>,
    ) -> Result<Cursor<'_, ScalarKey>, Error> {
        let store = self
            .stores
            .get(segment)
            .ok_or_else(|| Error::Storage("missing dictionary in covered segment".into()))?;
        Ok(store.store.range(bounds)?)
    }

    /// Derive dictionary bounds for a `Prepared::TextDomain` probe on a pure `Id` index.
    ///
    /// `Relation` keys carry segment-local `target: u32` IDs and must not be bounded globally.
    pub(super) fn text_domain_sort_bounds(
        &self,
        comparison: Comparison,
        text: &str,
        universal: bool,
    ) -> Option<super::SortBounds> {
        if universal || self.domain_flags != DOMAIN_ID {
            return None;
        }
        let exact = ScalarKey::Id(text.into());
        let first = Bound::Included(ScalarKey::Id(String::new()));
        let last = Bound::Excluded(ScalarKey::Relation {
            target: 0,
            id: String::new(),
        });
        let (low, high) = match comparison {
            Comparison::Eq => (Bound::Included(exact.clone()), Bound::Included(exact)),
            Comparison::Lt => (first, Bound::Excluded(exact)),
            Comparison::Le => (first, Bound::Included(exact)),
            Comparison::Gt => (Bound::Excluded(exact), last),
            Comparison::Ge => (Bound::Included(exact), last),
            _ => return None,
        };
        Some(super::SortBounds::from_range(low, high))
    }

    pub(super) fn tally(&self, inventory: &mut IndexInventory) -> Result<(), Error> {
        let mut keys = BTreeSet::new();
        for store in &self.stores {
            for entry in store.store.range((Unbounded, Unbounded))? {
                let entry = entry?;
                inventory.posting_memberships += entry.slots.len();
                inventory.payload_bytes +=
                    field_key_bytes(&entry.key) + entry.slots.payload_bytes();
                keys.insert(entry.key);
            }
        }
        inventory.distinct_keys = keys.len() as u64;
        Ok(())
    }
}

fn length_slots(
    field: &FieldSegment,
    p: &crate::query::predicate::Predicate<'_>,
    n: &crate::model::NumberKey,
) -> Result<Slots, Error> {
    assert!(field.count <= ELEMENT_BASE);
    assert!(!field.has_terminal_array || array_shape_suffices(p));
    let matches = |len| {
        p.comparison
            .matches_order(crate::model::NumberKey::cmp_u64_with(len, n))
    };
    let check_all = p.quantifier == crate::Quantifier::All && field.repeated_targets;
    let mut good = Slots::default();
    let mut bad = Slots::default();
    let empty = ScalarKey::String(String::new());
    if !check_all && !field.direct_strings {
        if field.has_terminal_array {
            for (key, len) in [(ScalarKey::EmptyArray, 0), (ScalarKey::NonEmptyArray, 1)] {
                if matches(len)
                    && let Some(raw) = field.store.get(&key)?
                {
                    good.union(&raw);
                }
            }
        }
        return Ok(good);
    }
    let zero_only = array_shape_suffices(p) && matches(0) && !matches(1);
    if zero_only {
        if let Some(raw) = field.store.get(&empty)? {
            good = selected_slots(field, &raw, false);
        }
        if field.has_terminal_array
            && let Some(raw) = field.store.get(&ScalarKey::EmptyArray)?
        {
            good.union(&raw);
        }
        if !check_all || good.is_empty() {
            return Ok(good);
        }
    }
    let lower = if check_all {
        Unbounded
    } else {
        Bound::Included(&empty)
    };
    let upper = if field.has_terminal_array || check_all {
        Unbounded
    } else {
        Bound::Excluded(&ScalarKey::EmptyArray)
    };
    for entry in field.store.range((lower, upper))? {
        let entry = entry?;
        let matched = match entry.key.as_ref() {
            ScalarKey::String(s) => matches(s.chars().count() as u64),
            ScalarKey::EmptyArray => matches(0),
            ScalarKey::NonEmptyArray => matches(1),
            _ => false,
        };
        if matched && !zero_only {
            good.union(&selected_slots(field, &entry.slots, false));
        }
        if !matched && check_all {
            bad.union(&selected_slots(field, &entry.slots, false));
        }
    }
    good.subtract(&bad);
    Ok(good)
}

pub(crate) fn selected_slots(field: &FieldSegment, raw: &Slots, elements: bool) -> Slots {
    assert!(field.count <= ELEMENT_BASE);
    if !field.has_terminal_array {
        return raw.clone();
    }
    let mut slots = raw.window(0..field.count, 0);
    if elements {
        slots.union(&raw.window(ELEMENT_BASE..ELEMENT_BASE + field.count, 0));
    }
    debug_assert!(slots.iter().all(|slot| slot < field.count));
    slots
}

fn array_shape_suffices(p: &crate::query::predicate::Predicate<'_>) -> bool {
    let Some(BoundValue::Number(n)) = p.literal() else {
        return false;
    };
    let one = crate::model::NumberKey::cmp_u64_with(1, n);
    one.is_gt() || one.is_eq() && matches!(p.comparison, Comparison::Lt | Comparison::Ge)
}

fn scan_flat_pattern(
    store: &super::flat::FlatFieldStore,
    pattern: &crate::query::predicate::Pattern,
    positive: bool,
    universal: bool,
) -> (Slots, Slots) {
    let mut scratch = String::new();
    let mut good = Slots::default();
    let mut bad = Slots::default();
    let start = ScalarKey::Id(String::new());
    let bounds = if universal {
        (Unbounded, Unbounded)
    } else {
        (Bound::Included(&start), Unbounded)
    };
    for (key, posting) in store.raw_range(bounds) {
        let matched = match key[0] {
            super::flat::TAG_ID => {
                let id = std::str::from_utf8(&key[1..]).expect("validated id key");
                pattern.matches(id, &mut scratch) == positive
            }
            super::flat::TAG_RELATION => {
                let id = std::str::from_utf8(&key[super::flat::RELATION_HEADER_BYTES..])
                    .expect("validated relation id");
                pattern.matches(id, &mut scratch) == positive
            }
            super::flat::TAG_EMPTY_ARRAY | super::flat::TAG_NON_EMPTY_ARRAY => continue,
            _ => false,
        };
        if matched {
            good.union(&super::flat::decode_slots(posting));
        } else if universal {
            bad.union(&super::flat::decode_slots(posting));
        }
    }
    (good, bad)
}

fn scan_store_pattern(
    seg: &FieldSegment,
    pattern: &crate::query::predicate::Pattern,
    positive: bool,
    universal: bool,
) -> Result<(Slots, Slots), Error> {
    let mut scratch = String::new();
    let mut good = Slots::default();
    let mut bad = Slots::default();
    for entry in seg.store.range((Unbounded, Unbounded))? {
        let entry = entry?;
        let matched = match entry.key.as_ref() {
            ScalarKey::Id(id) | ScalarKey::Relation { id, .. } => {
                pattern.matches(id, &mut scratch) == positive
            }
            ScalarKey::EmptyArray | ScalarKey::NonEmptyArray => continue,
            _ => false,
        };
        if matched {
            good.union(&entry.slots);
        } else if universal {
            bad.union(&entry.slots);
        }
    }
    Ok((good, bad))
}

fn matching_relation_rows(
    store: &super::flat::FlatFieldStore,
    target: u32,
    ids: &std::collections::HashSet<&str>,
    cancel: &crate::CancelToken,
) -> Result<Slots, Error> {
    let (lo, hi) = relation_bounds(target);
    let mut rows = Slots::default();
    for (i, (key, posting)) in store.raw_range((lo.as_ref(), hi.as_ref())).enumerate() {
        cancel.check_stride(i)?;
        let id = std::str::from_utf8(&key[super::flat::RELATION_HEADER_BYTES..])
            .expect("validated relation ID");
        if ids.contains(id) {
            super::flat::visit_posting_slots(posting, |slot| {
                rows.insert(if slot >= ELEMENT_BASE {
                    slot - ELEMENT_BASE
                } else {
                    slot
                });
            });
        }
    }
    Ok(rows)
}

pub(crate) fn relation_bounds(target: u32) -> (Bound<ScalarKey>, Bound<ScalarKey>) {
    let first = |target| ScalarKey::Relation {
        target,
        id: String::new(),
    };
    (
        Bound::Included(first(target)),
        target
            .checked_add(1)
            .map_or(Unbounded, |next| Bound::Excluded(first(next))),
    )
}

fn posting_key(value: &BoundValue<'_>) -> ScalarKey {
    match value {
        BoundValue::Null => ScalarKey::Null,
        BoundValue::Bool(b) => ScalarKey::Bool(*b),
        BoundValue::Number(n) => ScalarKey::Number(n.clone()),
        BoundValue::Text(s) => ScalarKey::String((*s).into()),
        BoundValue::Container(crate::Literal::Array(items)) => {
            if items.is_empty() {
                ScalarKey::EmptyArray
            } else {
                ScalarKey::NonEmptyArray
            }
        }
        BoundValue::Container(crate::Literal::Object(fields)) => {
            if fields.is_empty() {
                ScalarKey::EmptyObject
            } else {
                ScalarKey::NonEmptyObject
            }
        }
        BoundValue::Date(_)
        | BoundValue::Time(_)
        | BoundValue::Datetime(_)
        | BoundValue::Ip(_)
        | BoundValue::Cidr(_)
        | BoundValue::DatePeriod(_) => unreachable!("prepared domain range"),
        BoundValue::Relation { .. }
        | BoundValue::Folded(_)
        | BoundValue::Pattern(_)
        | BoundValue::Container(_) => {
            unreachable!("bound container must be an array or object")
        }
    }
}

fn field_probe<'index>(
    store: &'index Store<ScalarKey>,
    comparison: Comparison,
    key: &ScalarKey,
    input: Option<&Slots>,
) -> Result<Cow<'index, Slots>, Error> {
    assert!(comparison == Comparison::Eq || comparison.is_range());
    if comparison == Comparison::Eq {
        return Ok(store
            .get(key)?
            .unwrap_or_else(|| Cow::Owned(Slots::default())));
    }
    if input.is_some_and(Slots::is_empty) {
        return Ok(Cow::Owned(Slots::default()));
    }
    let bounds = range_bounds(key, comparison);
    if let (Store::Flat(flat), Some(Slots::One(target))) = (store, input) {
        let matched = if flat.range_contains(bounds, *target) {
            Slots::One(*target)
        } else {
            Slots::default()
        };
        assert!(matched.len() <= 1);
        return Ok(Cow::Owned(matched));
    }

    let entries = store.range(bounds)?;
    let mut slots = Slots::default();
    match input {
        Some(Slots::One(target)) => {
            for entry in entries {
                if entry?.slots.contains(*target) {
                    return Ok(Cow::Owned(Slots::One(*target)));
                }
            }
        }
        Some(input @ Slots::Sparse(_)) => {
            let target_count = input.len();
            for entry in entries {
                let matched = input.intersected_with(&entry?.slots);
                if !matched.is_empty() {
                    slots.union(&matched);
                    // A multivalued field can repeat a slot across several keys.
                    if slots.len() == target_count {
                        break;
                    }
                }
            }
        }
        Some(Slots::Dense { .. }) | None => {
            for entry in entries {
                slots.union(&entry?.slots);
            }
            if let Some(input) = input {
                slots.intersect(input);
            }
        }
    }
    assert!(input.is_none_or(|mask| slots.len() <= mask.len()));
    Ok(Cow::Owned(slots))
}

/// Derive scalar dictionary bounds for an exact or range `Prepared::Field` probe.
pub(super) fn field_sort_bounds(
    comparison: Comparison,
    value: &BoundValue<'_>,
    key: &std::sync::OnceLock<ScalarKey>,
    verify: bool,
) -> Option<super::SortBounds> {
    if verify {
        return None;
    }
    let key = key.get_or_init(|| posting_key(value));
    if key.is_container() {
        return None;
    }
    if comparison == Comparison::Eq {
        return Some(super::SortBounds::from_range(
            Bound::Included(key.clone()),
            Bound::Included(key.clone()),
        ));
    }
    if comparison.is_range() {
        let (low, high) = range_bounds(key, comparison);
        return Some(super::SortBounds::from_range(low.cloned(), high.cloned()));
    }
    None
}

fn range_bounds(key: &ScalarKey, comparison: Comparison) -> KeyBounds<'_, ScalarKey> {
    use Bound::{Excluded, Included};

    // The enum order puts every number between true and the empty string.
    // The empty string starts its own key range.
    static EMPTY_STRING: ScalarKey = ScalarKey::String(String::new());
    let (first, last) = match key {
        ScalarKey::Bool(_) => (
            Included(&ScalarKey::Bool(false)),
            Included(&ScalarKey::Bool(true)),
        ),
        ScalarKey::Number(_) => (Excluded(&ScalarKey::Bool(true)), Excluded(&EMPTY_STRING)),
        ScalarKey::String(_) => (Included(&EMPTY_STRING), Excluded(&ScalarKey::EmptyArray)),
        _ => unreachable!("range requires an ordered scalar"),
    };
    match comparison {
        Comparison::Lt => (first, Excluded(key)),
        Comparison::Le => (first, Included(key)),
        Comparison::Gt => (Excluded(key), last),
        Comparison::Ge => (Included(key), last),
        _ => unreachable!("range access requires a range comparison"),
    }
}

fn field_key_bytes(key: &ScalarKey) -> u64 {
    // Count one byte for the variant and the logical bytes of its payload.
    1 + match key {
        ScalarKey::Bool(_) => 1,
        ScalarKey::Number(number) => number.payload_bytes(),
        ScalarKey::String(text) | ScalarKey::Id(text) => text.len() as u64,
        ScalarKey::Relation { id, .. } => 4 + id.len() as u64,
        ScalarKey::Date(_) | ScalarKey::Ip(crate::IpKey::V4(_)) => 4,
        ScalarKey::Time(_) => 8,
        ScalarKey::Datetime(_) | ScalarKey::Ip(crate::IpKey::V6(_)) => 16,
        _ => 0,
    }
}

#[cfg(test)]
#[path = "field.test.rs"]
mod tests;

/// Intersect interval semantics with the key family so adjacent tags cannot leak into a range.
fn domain_ranges(
    value: &BoundValue,
    c: Comparison,
) -> Option<Vec<(Bound<ScalarKey>, Bound<ScalarKey>)>> {
    use crate::{DateKey, DatePeriod, DatetimeKey, IpKey, TimeKey};
    use ScalarKey as K;
    let mut ranges = Vec::new();
    let mut add = |lo, hi, min, max| append_domain_range(&mut ranges, c, lo, hi, min, max);
    match value {
        BoundValue::Date(_) | BoundValue::DatePeriod(_) => {
            let p = match value {
                BoundValue::Date(d) => DatePeriod { start: *d, end: *d },
                BoundValue::DatePeriod(p) => *p,
                _ => unreachable!(),
            };
            add(
                K::Date(p.start),
                K::Date(p.end),
                K::Date(DateKey(i32::MIN)),
                K::Date(DateKey(i32::MAX)),
            );
            let (lo, hi) = p.utc_ns_bounds();
            add(
                K::Datetime(DatetimeKey(lo)),
                K::Datetime(DatetimeKey(hi)),
                K::Datetime(DatetimeKey(i128::MIN)),
                K::Datetime(DatetimeKey(i128::MAX)),
            );
        }
        BoundValue::Datetime(v) => add(
            K::Datetime(*v),
            K::Datetime(*v),
            K::Datetime(DatetimeKey(i128::MIN)),
            K::Datetime(DatetimeKey(i128::MAX)),
        ),
        BoundValue::Time(v) => add(
            K::Time(*v),
            K::Time(*v),
            K::Time(TimeKey(0)),
            K::Time(TimeKey(u64::MAX)),
        ),
        BoundValue::Ip(ip) => add(
            K::Ip(*ip),
            K::Ip(*ip),
            K::Ip(IpKey::V4(0)),
            K::Ip(IpKey::V6(u128::MAX)),
        ),
        BoundValue::Cidr(v) => {
            let (lo, hi) = v.bounds();
            let (min, max) = if lo.is_v4() {
                (IpKey::V4(0), IpKey::V4(u32::MAX))
            } else {
                (IpKey::V6(0), IpKey::V6(u128::MAX))
            };
            add(K::Ip(lo), K::Ip(hi), K::Ip(min), K::Ip(max))
        }
        _ => return None,
    }
    Some(ranges)
}

fn append_domain_range(
    ranges: &mut Vec<(Bound<ScalarKey>, Bound<ScalarKey>)>,
    c: Comparison,
    low: ScalarKey,
    high: ScalarKey,
    min: ScalarKey,
    max: ScalarKey,
) {
    use Bound::{Excluded, Included};
    if c == Comparison::Ne {
        ranges.push((Included(min), Excluded(low)));
        ranges.push((Excluded(high), Included(max)));
        return;
    }
    ranges.push(match c {
        Comparison::Eq => (Included(low), Included(high)),
        Comparison::Lt => (Included(min), Excluded(low)),
        Comparison::Le => (Included(min), Included(high)),
        Comparison::Gt => (Excluded(high), Included(max)),
        Comparison::Ge => (Included(low), Included(max)),
        _ => unreachable!("prepared comparison"),
    })
}

/// Convert one record's deduplicated sorted `ScalarKey`s into an [`crate::IndexedFieldValue`].
pub(crate) fn classify_indexed_keys(
    keys: &[ScalarKey],
    targets: &super::relations::RelationTargets,
) -> crate::IndexedFieldValue {
    use crate::IndexedFieldValue;
    if keys.is_empty() {
        return IndexedFieldValue::Missing;
    }
    if keys.iter().any(|k| matches!(k, ScalarKey::NonEmptyObject)) {
        return IndexedFieldValue::Container;
    }
    if keys.iter().any(|k| matches!(k, ScalarKey::NonEmptyArray)) {
        let values: Vec<_> = keys
            .iter()
            .filter(|k| !matches!(k, ScalarKey::NonEmptyArray))
            .map(|k| scalar_key_to_value(k, targets))
            .collect();
        return if values.is_empty() {
            IndexedFieldValue::Container
        } else {
            IndexedFieldValue::Multiple(values)
        };
    }
    if keys.len() == 1 {
        return IndexedFieldValue::Scalar(scalar_key_to_value(&keys[0], targets));
    }
    IndexedFieldValue::Multiple(
        keys.iter()
            .map(|k| scalar_key_to_value(k, targets))
            .collect(),
    )
}

pub(crate) fn scalar_key_to_value(
    key: &ScalarKey,
    targets: &super::relations::RelationTargets,
) -> crate::Value {
    use crate::Value;
    match key {
        ScalarKey::Null => Value::Null,
        ScalarKey::Bool(v) => Value::Bool(*v),
        ScalarKey::Number(n) => Value::Number(n.to_decimal_string().into()),
        ScalarKey::String(s) => Value::String(s.clone().into()),
        ScalarKey::EmptyArray => Value::Array(Vec::new()),
        ScalarKey::EmptyObject => Value::Object(std::collections::BTreeMap::new()),
        ScalarKey::Date(v) => Value::Date(*v),
        ScalarKey::Time(v) => Value::Time(*v),
        ScalarKey::Datetime(v) => Value::Datetime(*v),
        ScalarKey::Ip(v) => Value::Ip(*v),
        ScalarKey::Id(s) => Value::Id(s.clone().into()),
        ScalarKey::Relation { target, id } => Value::Relation {
            collection: targets.name(*target).to_owned().into(),
            id: id.clone().into(),
        },
        ScalarKey::NonEmptyArray | ScalarKey::NonEmptyObject => {
            unreachable!("non-empty containers must be handled before scalar conversion")
        }
    }
}
