//! Sorted segment-local memberships shared by field postings and query execution.

/// A singleton needs no allocation. Larger sets use the smaller of sorted IDs and occupied words.
#[derive(Clone, Debug)]
pub(crate) enum Slots {
    One(u32),
    Sparse(Vec<u32>),
    Dense { words: Vec<u64>, members: u64 },
}

impl Default for Slots {
    fn default() -> Self {
        Self::Sparse(Vec::new())
    }
}

fn word_count(last: u32) -> usize {
    (last / 64) as usize + 1
}

fn bit(slot: u32) -> u64 {
    1 << (slot % 64)
}

fn prefers_words(members: u64, nwords: usize) -> bool {
    members > 1 && members >= 2 * nwords as u64
}

/// Clip source membership words and shift them to an arbitrary destination slot alignment.
pub(super) fn window_words(
    range: &std::ops::Range<u32>,
    base: u32,
    len: usize,
    word: impl Fn(usize) -> u64,
    mut emit: impl FnMut(u32, u64),
) {
    assert!(range.start < range.end);
    let mut slot = range.start;
    while slot < range.end && ((slot / 64) as usize) < len {
        let destination = base + (slot - range.start);
        let slot_count = (range.end - slot)
            .min(64 - slot % 64)
            .min(64 - destination % 64);
        let bits = word((slot / 64) as usize) >> (slot % 64) & (u64::MAX >> (64 - slot_count));
        if bits != 0 {
            emit(destination & !63, bits << (destination % 64));
        }
        slot += slot_count;
    }
}

impl Slots {
    /// Remove all slots `>= start_slot`, keeping slots in `0..start_slot`.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn truncate_from(&mut self, start_slot: u32) {
        *self = if start_slot == 0 {
            Self::default()
        } else {
            self.window(0..start_slot, 0)
        };
    }

    /// Count slots present in both sets without allocating a temporary `Slots`.
    pub(crate) fn intersect_len(&self, other: &Self) -> u64 {
        match (self, other) {
            (Self::One(a), b) => u64::from(b.contains(*a)),
            (a, Self::One(b)) => u64::from(a.contains(*b)),
            (Self::Sparse(a), Self::Sparse(b)) => {
                let (mut i, mut j, mut n) = (0, 0, 0);
                while i < a.len() && j < b.len() {
                    match a[i].cmp(&b[j]) {
                        std::cmp::Ordering::Less => i += 1,
                        std::cmp::Ordering::Greater => j += 1,
                        std::cmp::Ordering::Equal => {
                            n += 1;
                            i += 1;
                            j += 1;
                        }
                    }
                }
                n
            }
            (Self::Sparse(s), Self::Dense { words, .. })
            | (Self::Dense { words, .. }, Self::Sparse(s)) => s
                .iter()
                .filter(|&&slot| {
                    words
                        .get(slot as usize / 64)
                        .is_some_and(|word| word & (1 << (slot % 64)) != 0)
                })
                .count() as u64,
            (Self::Dense { words: a, .. }, Self::Dense { words: b, .. }) => a
                .iter()
                .zip(b.iter())
                .map(|(x, y)| u64::from((x & y).count_ones()))
                .sum(),
        }
    }
    /// Clip to the source interval and translate its first slot to the destination base.
    pub(super) fn window(&self, range: std::ops::Range<u32>, base: u32) -> Self {
        assert!(range.start < range.end);
        match self {
            Self::One(slot) => {
                if range.contains(slot) {
                    Self::One(base + (*slot - range.start))
                } else {
                    Self::default()
                }
            }
            Self::Sparse(ids) => {
                let start = ids.partition_point(|&slot| slot < range.start);
                let end = ids.partition_point(|&slot| slot < range.end);
                Self::from_sorted(
                    ids[start..end]
                        .iter()
                        .map(|&slot| base + (slot - range.start)),
                )
            }
            Self::Dense { words, .. } => {
                let capacity = word_count(base + (range.end - range.start) - 1);
                let mut out = Vec::new();
                window_words(
                    &range,
                    base,
                    words.len(),
                    |index| words[index],
                    |first, bits| {
                        if out.is_empty() {
                            out.resize(capacity, 0);
                        }
                        out[(first / 64) as usize] |= bits;
                    },
                );
                assert!(out.is_empty() || out.len() == capacity);
                if out.is_empty() {
                    Self::default()
                } else {
                    Self::from_words(out)
                }
            }
        }
    }

    pub(crate) fn from_sorted(slots: impl Iterator<Item = u32>) -> Self {
        Self::from_ids(slots.collect())
    }

    fn from_ids(mut ids: Vec<u32>) -> Self {
        match ids.as_slice() {
            [] => Self::default(),
            [slot] => Self::One(*slot),
            _ => {
                let members = ids.len() as u64;
                let size = word_count(*ids.last().unwrap());
                if !prefers_words(members, size) {
                    if ids.capacity() / 4 > ids.len() {
                        ids.shrink_to_fit();
                    }
                    return Self::Sparse(ids);
                }
                let mut words = vec![0; size];
                for s in ids {
                    words[(s / 64) as usize] |= bit(s);
                }
                Self::Dense { words, members }
            }
        }
    }

    pub(super) fn from_words(mut words: Vec<u64>) -> Self {
        let members = words.iter().map(|w| u64::from(w.count_ones())).sum();
        Self::trim_words(&mut words);
        let set = Self::Dense { words, members };
        set.compact()
    }

    fn trim_words(words: &mut Vec<u64>) {
        while words.last() == Some(&0) {
            words.pop();
        }
    }

    fn compact(self) -> Self {
        match self {
            Self::Dense { ref words, members } if !prefers_words(members, words.len()) => {
                Self::from_ids(self.iter().collect())
            }
            Self::Sparse(ids) => Self::from_ids(ids),
            _ => self,
        }
    }

    pub(crate) fn all(count: u32) -> Self {
        if count == 0 {
            return Self::default();
        }
        if count == 1 {
            return Self::One(0);
        }
        let mut words = vec![u64::MAX; word_count(count - 1)];
        if !count.is_multiple_of(64) {
            *words.last_mut().unwrap() = bit(count) - 1;
        }
        Self::Dense {
            words,
            members: u64::from(count),
        }
    }

    pub(crate) fn len(&self) -> u64 {
        match self {
            Self::One(_) => 1,
            Self::Sparse(s) => s.len() as u64,
            Self::Dense { members, .. } => *members,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn contains(&self, s: u32) -> bool {
        match self {
            Self::One(x) => s == *x,
            Self::Sparse(v) => v.binary_search(&s).is_ok(),
            Self::Dense { words, .. } => words
                .get((s / 64) as usize)
                .is_some_and(|w| w & bit(s) != 0),
        }
    }

    /// Logical bytes occupied by slot IDs or bitmap words, excluding spare capacity.
    pub(crate) fn payload_bytes(&self) -> u64 {
        match self {
            Self::One(_) => size_of::<u32>() as u64,
            Self::Sparse(ids) => size_of_val(ids.as_slice()) as u64,
            Self::Dense { words, .. } => size_of_val(words.as_slice()) as u64,
        }
    }

    pub(crate) fn insert(&mut self, s: u32) {
        match self {
            Self::Sparse(ids) if ids.is_empty() => *self = Self::One(s),
            Self::One(x) => {
                if *x != s {
                    *self = Self::from_ids(vec![s.min(*x), s.max(*x)]);
                }
            }
            Self::Sparse(ids) => {
                if ids.last().is_none_or(|&last| last < s) {
                    ids.push(s);
                } else if let Err(i) = ids.binary_search(&s) {
                    ids.insert(i, s);
                } else {
                    return;
                }
                if ids.len() == 1
                    || prefers_words(ids.len() as u64, word_count(*ids.last().unwrap()))
                {
                    *self = Self::from_ids(std::mem::take(ids));
                }
            }
            Self::Dense { words, members } => {
                let size = word_count(s);
                if size > words.len() {
                    // Leave room for another word before switching back. At one ID per
                    // 32 slots, a strict byte crossover would repack twice every 64 inserts.
                    // An isolated high ID still stays sparse.
                    if size as u64 > *members + 1 {
                        *self = Self::Sparse(self.iter().chain([s]).collect());
                        return;
                    }
                    words.resize(size, 0);
                }
                let w = &mut words[size - 1];
                if *w & bit(s) == 0 {
                    *w |= bit(s);
                    *members += 1;
                }
            }
        }
    }

    /// Compute a new posting without allocating for disjoint sparse inputs.
    pub(crate) fn intersected_with(&self, other: &Self) -> Self {
        let (smaller, larger) = if self.len() <= other.len() {
            (self, other)
        } else {
            (other, self)
        };
        match smaller {
            Self::One(slot) if larger.contains(*slot) => Self::One(*slot),
            Self::One(_) => Self::default(),
            Self::Sparse(ids) => {
                Self::from_sorted(ids.iter().copied().filter(|&slot| larger.contains(slot)))
            }
            Self::Dense { .. } => {
                let mut result = smaller.clone();
                result.intersect(larger);
                result
            }
        }
    }

    pub(crate) fn intersect(&mut self, other: &Self) {
        if let Self::One(slot) = *self {
            if !other.contains(slot) {
                *self = Self::default();
            }
            return;
        }
        match other {
            Self::One(s) => {
                *self = if self.contains(*s) {
                    Self::One(*s)
                } else {
                    Self::default()
                }
            }
            Self::Sparse(v) => self.intersect_sparse(v.iter().copied()),
            Self::Dense { words, .. } => self.intersect_words(words.len(), |i| words[i]),
        }
    }

    /// Merge an ordered ID stream, including gap-coded postings, with this running result.
    pub(super) fn intersect_sparse(&mut self, ids: impl Iterator<Item = u32>) {
        match self {
            Self::Sparse(v) => {
                let mut ids = ids.peekable();
                v.retain(|slot| {
                    while ids.next_if(|s| s < slot).is_some() {}
                    ids.peek() == Some(slot)
                });
                *self = std::mem::take(self).compact();
            }
            Self::One(slot) => {
                if ids.take_while(|s| s <= slot).last() != Some(*slot) {
                    *self = Self::default();
                }
            }
            Self::Dense { .. } => {
                *self = Self::from_sorted(ids.filter(|&slot| self.contains(slot)))
            }
        }
    }

    /// Sparse inputs probe individual bits. Dense inputs intersect whole words.
    pub(super) fn intersect_words(&mut self, size: usize, word: impl Fn(usize) -> u64) {
        let contains = |s: u32| {
            let i = (s / 64) as usize;
            i < size && word(i) & bit(s) != 0
        };
        match self {
            Self::One(s) => {
                if !contains(*s) {
                    *self = Self::default();
                }
            }
            Self::Sparse(v) => {
                v.retain(|&s| contains(s));
                *self = std::mem::take(self).compact();
            }
            Self::Dense { words, members } => {
                words.truncate(size);
                *members = 0;
                for (i, w) in words.iter_mut().enumerate() {
                    *w &= word(i);
                    *members += u64::from(w.count_ones());
                }
                Self::trim_words(words);
                *self = std::mem::take(self).compact();
            }
        }
    }

    pub(crate) fn union(&mut self, other: &Self) {
        if other.is_empty() {
            return;
        }
        if self.is_empty() {
            self.clone_from(other);
            return;
        }
        match (&mut *self, other) {
            (Self::Dense { words, members }, Self::Dense { words: b, .. }) => {
                words.resize(words.len().max(b.len()), 0);
                for (a, b) in words.iter_mut().zip(b) {
                    *members += u64::from((b & !*a).count_ones());
                    *a |= b;
                }
            }
            (_, Self::Dense { .. }) => {
                let mut set = other.clone();
                for s in self.iter() {
                    set.insert(s);
                }
                *self = set;
            }
            (Self::Sparse(a), Self::Sparse(b)) => {
                let mut left = a.iter().copied().peekable();
                let mut merged = Vec::with_capacity(a.len() + b.len());
                for &s in b {
                    while let Some(x) = left.next_if(|x| *x < s) {
                        merged.push(x);
                    }
                    left.next_if_eq(&s);
                    merged.push(s);
                }
                merged.extend(left);
                *self = Self::from_ids(merged);
            }
            _ => {
                for s in other.iter() {
                    self.insert(s)
                }
            }
        }
    }

    pub(crate) fn subtract(&mut self, other: &Self) {
        if other.is_empty() {
            return;
        }
        match self {
            Self::One(s) => {
                if other.contains(*s) {
                    *self = Self::default();
                }
            }
            Self::Sparse(v) => {
                v.retain(|s| !other.contains(*s));
                *self = std::mem::take(self).compact();
            }
            Self::Dense { words, members } => {
                if let Self::Dense { words: b, .. } = other {
                    for (a, b) in words.iter_mut().zip(b) {
                        *members -= u64::from((*a & b).count_ones());
                        *a &= !b;
                    }
                } else {
                    for s in other.iter() {
                        if let Some(w) = words.get_mut((s / 64) as usize)
                            && *w & bit(s) != 0
                        {
                            *w &= !bit(s);
                            *members -= 1;
                        }
                    }
                }
                Self::trim_words(words);
                *self = std::mem::take(self).compact();
            }
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        let (ids, words): (&[u32], &[u64]) = match self {
            Self::One(s) => (std::slice::from_ref(s), &[]),
            Self::Sparse(v) => (v, &[]),
            Self::Dense { words, .. } => (&[], words),
        };
        ids.iter().copied().chain(
            words
                .iter()
                .enumerate()
                .flat_map(|(i, &w)| super::bigram::set_slots(i as u32 * 64, w)),
        )
    }

    pub(crate) fn into_iter(self) -> SlotIter {
        match self {
            Self::One(s) => SlotIter::One(Some(s)),
            Self::Sparse(v) => SlotIter::Sparse(v.into_iter()),
            Self::Dense { words, .. } => SlotIter::Dense {
                words: words.into_iter().enumerate(),
                first: 0,
                bits: 0,
            },
        }
    }
}

/// Owning page cursor over an exact set; dense words are expanded only as consumed.
pub(crate) enum SlotIter {
    One(Option<u32>),
    Sparse(std::vec::IntoIter<u32>),
    Dense {
        words: std::iter::Enumerate<std::vec::IntoIter<u64>>,
        first: u32,
        bits: u64,
    },
}

impl Iterator for SlotIter {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        match self {
            Self::One(s) => s.take(),
            Self::Sparse(v) => v.next(),
            Self::Dense { words, first, bits } => {
                while *bits == 0 {
                    let (i, w) = words.next()?;
                    *first = i as u32 * 64;
                    *bits = w;
                }
                let s = *first + bits.trailing_zeros();
                *bits &= *bits - 1;
                Some(s)
            }
        }
    }
}

#[cfg(test)]
#[path = "slots.test.rs"]
mod tests;
