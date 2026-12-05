//! Flat, immutable per-segment field dictionary and reusable direct builder.
//!
//! Sealed `FlatFieldStore` instances pack sorted `ScalarKey` bytes and gap/bitset
//! `Slots` postings into one contiguous little-endian byte buffer with zero `unsafe`.

use std::{borrow::Cow, cmp::Ordering, ops::Bound, sync::Arc};

use crate::{
    Error, Event,
    model::{NumberKey, ScalarKey},
};

use super::{KeyBounds, Posting, Slots};

pub(crate) const TAG_NULL: u8 = 0;
pub(crate) const TAG_BOOL: u8 = 1;
pub(crate) const TAG_NUMBER: u8 = 2;
pub(crate) const TAG_STRING: u8 = 3;
pub(crate) const TAG_EMPTY_ARRAY: u8 = 4;
pub(crate) const TAG_NON_EMPTY_ARRAY: u8 = 5;
pub(crate) const TAG_EMPTY_OBJECT: u8 = 6;
pub(crate) const TAG_NON_EMPTY_OBJECT: u8 = 7;
pub(crate) const TAG_DATE: u8 = 8;
pub(crate) const TAG_TIME: u8 = 9;
pub(crate) const TAG_DATETIME: u8 = 10;
pub(crate) const TAG_IP_V4: u8 = 11;
pub(crate) const TAG_IP_V6: u8 = 12;
pub(crate) const TAG_ID: u8 = 13;
pub(crate) const TAG_URL: u8 = 14;
pub(crate) const TAG_EMAIL: u8 = 15;
pub(crate) const TAG_FILE: u8 = 16;
pub(crate) const TAG_DIRECTORY: u8 = 17;
pub(crate) const TAG_RELATION: u8 = 18;
pub(crate) const RELATION_HEADER_BYTES: usize = 1 + size_of::<u32>();
const _: () = {
    assert!(TAG_IP_V6 < TAG_ID && TAG_ID < TAG_URL && TAG_URL < TAG_EMAIL);
    assert!(TAG_EMAIL < TAG_FILE && TAG_FILE < TAG_DIRECTORY && TAG_DIRECTORY < TAG_RELATION);
    assert!(RELATION_HEADER_BYTES == 5);
};

const NUMBER_HEADER_BYTES: usize = 1 + 1 + size_of::<i64>();

pub(crate) const POSTING_ONE: u8 = 0;
const POSTING_SPARSE: u8 = 1;
const POSTING_DENSE: u8 = 2;

const POSTING_ONE_BYTES: usize = 1 + size_of::<u32>();
const POSTING_DENSE_HEADER_BYTES: usize = 1 + size_of::<u32>();
pub(super) const ENTRY_BYTES: usize = size_of::<(u32, u32, u32)>();

const FWD_SINGLE_BITPACKED: u8 = 0;
const FWD_MULTI_CSR: u8 = 1;
const FWD_SINGLE_HEADER_BYTES: usize = 6;
const FWD_MULTI_HEADER_BYTES: usize = 10;
const _: () = {
    assert!(FWD_SINGLE_HEADER_BYTES == 6 && FWD_MULTI_HEADER_BYTES == 10);
    assert!(TAG_NULL < TAG_BOOL);
    assert!(TAG_BOOL < TAG_NUMBER);
    assert!(TAG_NUMBER < TAG_STRING);
    assert!(TAG_STRING < TAG_EMPTY_ARRAY);
    assert!(TAG_EMPTY_ARRAY < TAG_NON_EMPTY_ARRAY);
    assert!(TAG_NON_EMPTY_ARRAY < TAG_EMPTY_OBJECT);
    assert!(TAG_EMPTY_OBJECT < TAG_NON_EMPTY_OBJECT);
    assert!(TAG_NON_EMPTY_OBJECT < TAG_DATE && TAG_DATE < TAG_TIME && TAG_TIME < TAG_DATETIME);
    assert!(TAG_DATETIME < TAG_IP_V4 && TAG_IP_V4 < TAG_IP_V6);
    assert!(1 + size_of::<i32>() == 5 && 1 + size_of::<u64>() == 9);
    assert!(
        1 + size_of::<i128>() == 17 && 1 + size_of::<u32>() == 5 && 1 + size_of::<u128>() == 17
    );
    assert!(NUMBER_HEADER_BYTES == 10);
    assert!(POSTING_ONE_BYTES == 5);
    assert!(POSTING_DENSE_HEADER_BYTES == 5);
    assert!(ENTRY_BYTES == 12);
    assert!(size_of::<u32>() == 4);
    assert!(size_of::<u64>() == 8);
};

/// Contiguous byte buffer backing an immutable sealed index section,
/// either heap-owned or zero-copy sliced from an immutable `mmap`ped segment file.
#[derive(Clone)]
pub(crate) enum FlatBytes {
    Owned(Arc<[u8]>),
    /// A range borrowing one heap-loaded segment when memory mapping is disabled.
    #[cfg(feature = "file-ingestion")]
    Shared {
        bytes: Arc<Vec<u8>>,
        range: std::ops::Range<usize>,
    },
    #[cfg(feature = "file-ingestion")]
    Mapped {
        map: Arc<memmap2::Mmap>,
        range: std::ops::Range<usize>,
    },
}

impl FlatBytes {
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            #[cfg(feature = "file-ingestion")]
            Self::Shared { bytes, range } => &bytes[range.clone()],
            Self::Owned(bytes) => {
                assert!(bytes.len() <= isize::MAX as usize);
                bytes
            }
            #[cfg(feature = "file-ingestion")]
            Self::Mapped { map, range } => {
                assert!(range.start <= range.end);
                assert!(range.end <= map.len());
                &map[range.clone()]
            }
        }
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[cfg(all(test, feature = "file-ingestion"))]
    pub(crate) fn is_mapped(&self) -> bool {
        matches!(self, Self::Mapped { .. })
    }
}

/// Sealed, immutable sorted field dictionary backed by flat little-endian arrays.
///
/// Layout inside `bytes`:
/// - `key_ends`: `count` little-endian `u32` end offsets into `key_data`
/// - `key_data`: concatenated encoded `ScalarKey` slices
/// - `posting_ends`: `count` little-endian `u32` end offsets into `posting_data`
/// - `posting_data`: concatenated encoded `Slots` slices
/// - `forward`: packed dictionary symbols or CSR offsets and dictionary indices
#[derive(Clone)]
pub(crate) struct FlatFieldStore {
    bytes: FlatBytes,
    count: u32,
    key_ends_start: usize,
    key_data_start: usize,
    posting_ends_start: usize,
    posting_data_start: usize,
    forward_start: usize,
}

/// Bidirectional cursor yielding decoded `(ScalarKey, Slots)` entries from a `FlatFieldStore`.
pub(crate) struct FlatCursor<'store> {
    store: &'store FlatFieldStore,
    lo: usize,
    hi: usize,
}

/// Reusable per-worker staging buffers for one indexed field.
/// Cleared without releasing capacity when each segment seals.
#[derive(Clone, Default)]
pub(crate) struct FlatFieldBuilder {
    /// Concatenated encoded `ScalarKey` bytes for every occurrence in the open segment.
    raw_keys: Vec<u8>,
    /// `(key_start, key_end, slot)` triples sorted and grouped on seal.
    entries: Vec<(u32, u32, u32)>,
}

#[cfg(feature = "file-ingestion")]
pub(super) fn domain_flag(tag: u8) -> u16 {
    use super::field::{
        DOMAIN_DATE, DOMAIN_DATETIME, DOMAIN_DIRECTORY, DOMAIN_EMAIL, DOMAIN_FILE, DOMAIN_ID,
        DOMAIN_IP, DOMAIN_RELATION, DOMAIN_TIME, DOMAIN_URL,
    };
    match tag {
        TAG_DATE => DOMAIN_DATE,
        TAG_TIME => DOMAIN_TIME,
        TAG_DATETIME => DOMAIN_DATETIME,
        TAG_IP_V4 | TAG_IP_V6 => DOMAIN_IP,
        TAG_ID => DOMAIN_ID,
        TAG_URL => DOMAIN_URL,
        TAG_EMAIL => DOMAIN_EMAIL,
        TAG_FILE => DOMAIN_FILE,
        TAG_DIRECTORY => DOMAIN_DIRECTORY,
        TAG_RELATION => DOMAIN_RELATION,
        _ => 0,
    }
}

pub(super) fn key_tag(key: &ScalarKey) -> u8 {
    let tag = match key {
        ScalarKey::Id(_) => TAG_ID,
        ScalarKey::Url(_) => TAG_URL,
        ScalarKey::Email(_) => TAG_EMAIL,
        ScalarKey::File(_) => TAG_FILE,
        ScalarKey::Directory(_) => TAG_DIRECTORY,
        ScalarKey::Relation { .. } => TAG_RELATION,
        ScalarKey::Null => TAG_NULL,
        ScalarKey::Bool(_) => TAG_BOOL,
        ScalarKey::Number(_) => TAG_NUMBER,
        ScalarKey::String(_) => TAG_STRING,
        ScalarKey::EmptyArray => TAG_EMPTY_ARRAY,
        ScalarKey::NonEmptyArray => TAG_NON_EMPTY_ARRAY,
        ScalarKey::EmptyObject => TAG_EMPTY_OBJECT,
        ScalarKey::NonEmptyObject => TAG_NON_EMPTY_OBJECT,
        ScalarKey::Date(_) => TAG_DATE,
        ScalarKey::Time(_) => TAG_TIME,
        ScalarKey::Datetime(_) => TAG_DATETIME,
        ScalarKey::Ip(crate::IpKey::V4(_)) => TAG_IP_V4,
        ScalarKey::Ip(crate::IpKey::V6(_)) => TAG_IP_V6,
    };
    assert!(tag <= TAG_RELATION);
    assert_eq!(tag == TAG_NULL, matches!(key, ScalarKey::Null));
    tag
}

fn encode_number(number: &NumberKey, out: &mut Vec<u8>) {
    let start = out.len();
    let (negative, exponent, coefficient) = number.parts();
    out.push(TAG_NUMBER);
    out.push(u8::from(negative));
    out.extend_from_slice(&exponent.to_le_bytes());
    out.extend_from_slice(coefficient.as_bytes());
    assert_eq!(out[start], TAG_NUMBER);
    assert_eq!(out.len() - start, NUMBER_HEADER_BYTES + coefficient.len());
}

/// Visit every slot in an encoded `FlatFieldStore` posting without allocating `Slots`.
pub(super) fn visit_posting_slots(bytes: &[u8], mut visit: impl FnMut(u32)) {
    assert!(!bytes.is_empty());
    match bytes[0] {
        POSTING_ONE => {
            assert_eq!(bytes.len(), POSTING_ONE_BYTES);
            let slot = u32::from_le_bytes(bytes[1..POSTING_ONE_BYTES].try_into().unwrap());
            visit(slot);
        }
        POSTING_SPARSE => {
            let mut rest = &bytes[1..];
            assert!(!rest.is_empty());
            let mut slot = 0u32;
            let mut first = true;
            while !rest.is_empty() {
                let gap = read_leb128(&mut rest);
                assert!(first || gap > 0);
                slot = slot.checked_add(gap).expect("encoded slot overflow");
                visit(slot);
                first = false;
            }
        }
        POSTING_DENSE => {
            assert!(bytes.len() >= POSTING_DENSE_HEADER_BYTES + size_of::<u64>());
            let payload = &bytes[POSTING_DENSE_HEADER_BYTES..];
            assert_eq!(payload.len() % size_of::<u64>(), 0);
            for (word_index, word_bytes) in payload.as_chunks::<8>().0.iter().enumerate() {
                let word = u64::from_le_bytes(*word_bytes);
                for slot in super::bigram::set_slots(word_index as u32 * 64, word) {
                    visit(slot);
                }
            }
        }
        _ => unreachable!("invalid encoded Slots tag"),
    }
}

/// Visit each slot of an encoded posting that lies in `range`, translated to `base + (slot -
/// range.start)`.
#[cfg(feature = "file-ingestion")]
pub(super) fn window_posting_each(
    bytes: &[u8],
    range: &std::ops::Range<u32>,
    base: u32,
    mut visit: impl FnMut(u32),
) {
    assert!(!bytes.is_empty());
    assert!(range.start < range.end);
    match bytes[0] {
        POSTING_ONE => {
            assert_eq!(bytes.len(), POSTING_ONE_BYTES);
            let slot = u32::from_le_bytes(bytes[1..POSTING_ONE_BYTES].try_into().unwrap());
            if range.contains(&slot) {
                visit(base + (slot - range.start));
            }
        }
        POSTING_SPARSE => {
            let mut rest = &bytes[1..];
            assert!(!rest.is_empty());
            let mut slot = 0u32;
            let mut first = true;
            while !rest.is_empty() {
                let gap = read_leb128(&mut rest);
                assert!(first || gap > 0);
                slot = slot.checked_add(gap).expect("encoded slot overflow");
                if slot >= range.end {
                    break;
                }
                if slot >= range.start {
                    visit(base + (slot - range.start));
                }
                first = false;
            }
        }
        POSTING_DENSE => {
            assert!(bytes.len() >= POSTING_DENSE_HEADER_BYTES + size_of::<u64>());
            let payload = &bytes[POSTING_DENSE_HEADER_BYTES..];
            assert_eq!(payload.len() % size_of::<u64>(), 0);
            let words = payload.as_chunks::<8>().0;
            super::slots::window_words(
                range,
                base,
                words.len(),
                |i| u64::from_le_bytes(words[i]),
                |first, bits| {
                    for dest in super::bigram::set_slots(first, bits) {
                        visit(dest);
                    }
                },
            );
        }
        _ => unreachable!("invalid encoded Slots tag"),
    }
}

/// Encode a `ScalarKey` into its canonical tag-prefixed wire representation.
pub(crate) fn encode_key(key: &ScalarKey, out: &mut Vec<u8>) {
    let start = out.len();
    match key {
        ScalarKey::Null => out.push(TAG_NULL),
        ScalarKey::Bool(value) => {
            out.push(TAG_BOOL);
            out.push(u8::from(*value));
        }
        ScalarKey::Number(number) => encode_number(number, out),
        ScalarKey::Relation { target, id } => {
            out.push(TAG_RELATION);
            out.extend_from_slice(&target.to_be_bytes());
            out.extend_from_slice(id.as_bytes());
        }
        ScalarKey::String(text)
        | ScalarKey::Id(text)
        | ScalarKey::Url(text)
        | ScalarKey::Email(text)
        | ScalarKey::File(text)
        | ScalarKey::Directory(text) => {
            out.push(key_tag(key));
            out.extend_from_slice(text.as_bytes());
        }
        ScalarKey::EmptyArray => out.push(TAG_EMPTY_ARRAY),
        ScalarKey::NonEmptyArray => out.push(TAG_NON_EMPTY_ARRAY),
        ScalarKey::EmptyObject => out.push(TAG_EMPTY_OBJECT),
        ScalarKey::NonEmptyObject => out.push(TAG_NON_EMPTY_OBJECT),
        ScalarKey::Date(v) => {
            out.push(TAG_DATE);
            out.extend_from_slice(&(v.0 ^ i32::MIN).to_be_bytes());
        }
        ScalarKey::Time(v) => {
            out.push(TAG_TIME);
            out.extend_from_slice(&(v.0).to_be_bytes());
        }
        ScalarKey::Datetime(v) => {
            out.push(TAG_DATETIME);
            out.extend_from_slice(&(v.0 ^ i128::MIN).to_be_bytes());
        }
        ScalarKey::Ip(crate::IpKey::V4(v)) => {
            out.push(TAG_IP_V4);
            out.extend_from_slice(&(*v).to_be_bytes());
        }
        ScalarKey::Ip(crate::IpKey::V6(v)) => {
            out.push(TAG_IP_V6);
            out.extend_from_slice(&(*v).to_be_bytes());
        }
    }
    assert!(out.len() > start);
    assert_eq!(out[start], key_tag(key));
}

/// Encode a scalar `Event` directly into wire bytes without allocating a `String`.
pub(crate) fn encode_event(
    event: Event<'_>,
    targets: &mut Arc<super::relations::RelationTargets>,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let start = out.len();
    match event {
        Event::Null => out.push(TAG_NULL),
        Event::Bool(value) => {
            out.push(TAG_BOOL);
            out.push(u8::from(value));
        }
        Event::Number(token) => {
            let number = NumberKey::parse(token)?;
            encode_number(&number, out);
        }
        Event::Relation { collection, id } => {
            let target = Arc::make_mut(targets).intern(collection)?;
            out.push(TAG_RELATION);
            out.extend_from_slice(&target.to_be_bytes());
            out.extend_from_slice(id.as_bytes());
        }
        Event::Text(text)
        | Event::Id(text)
        | Event::Url(text)
        | Event::Email(text)
        | Event::File(text)
        | Event::Directory(text) => {
            let tag = match event {
                Event::Text(_) => TAG_STRING,
                Event::Id(_) => TAG_ID,
                Event::Url(_) => TAG_URL,
                Event::Email(_) => TAG_EMAIL,
                Event::File(_) => TAG_FILE,
                Event::Directory(_) => TAG_DIRECTORY,
                _ => unreachable!(),
            };
            out.push(tag);
            out.extend_from_slice(text.as_bytes());
        }
        v if let Some(key) = v.domain_key() => encode_key(&key, out),
        _ => unreachable!("expected scalar event"),
    }
    assert!(out.len() > start);
    assert!(out[start] <= TAG_STRING || (TAG_DATE..=TAG_RELATION).contains(&out[start]));
    Ok(())
}

/// Read the normalized exponent without decoding the coefficient.
pub(crate) fn encoded_number_is_integer(encoded: &[u8]) -> bool {
    assert!(encoded.len() >= NUMBER_HEADER_BYTES);
    assert_eq!(encoded[0], TAG_NUMBER);
    i64::from_le_bytes(encoded[2..NUMBER_HEADER_BYTES].try_into().unwrap()) >= 0
}

/// Apply an exact schema divisor without materializing another decimal from the dictionary.
pub(crate) fn encoded_number_is_multiple_of(encoded: &[u8], divisor: &NumberKey) -> bool {
    let (_, exponent, digits) = decode_number_parts(encoded);
    divisor.divides_coefficient(exponent, digits)
}

#[inline]
fn decode_number_parts(encoded: &[u8]) -> (bool, i64, &str) {
    assert!(encoded.len() >= NUMBER_HEADER_BYTES);
    assert_eq!(encoded[0], TAG_NUMBER);
    assert!(encoded[1] <= 1);
    let negative = encoded[1] != 0;
    let exponent_bytes: [u8; 8] = encoded[2..NUMBER_HEADER_BYTES].try_into().unwrap();
    let exponent = i64::from_le_bytes(exponent_bytes);
    let coefficient = std::str::from_utf8(&encoded[NUMBER_HEADER_BYTES..])
        .expect("encoded number coefficient is valid ASCII");
    (negative, exponent, coefficient)
}

/// Compare two encoded `ScalarKey` slices identically to `ScalarKey::cmp` without allocating.
pub(crate) fn cmp_encoded(a: &[u8], b: &[u8]) -> Ordering {
    assert!(!a.is_empty());
    assert!(!b.is_empty());
    let tag_order = a[0].cmp(&b[0]);
    if tag_order.is_ne() {
        return tag_order;
    }
    match a[0] {
        TAG_NULL | TAG_EMPTY_ARRAY | TAG_NON_EMPTY_ARRAY | TAG_EMPTY_OBJECT
        | TAG_NON_EMPTY_OBJECT => {
            assert_eq!(a.len(), 1);
            assert_eq!(b.len(), 1);
            Ordering::Equal
        }
        TAG_BOOL => {
            assert_eq!(a.len(), 2);
            assert_eq!(b.len(), 2);
            assert!(a[1] <= 1);
            assert!(b[1] <= 1);
            a[1].cmp(&b[1])
        }
        TAG_NUMBER => NumberKey::cmp_parts(decode_number_parts(a), decode_number_parts(b)),
        TAG_STRING | TAG_DATE..=TAG_RELATION => a[1..].cmp(&b[1..]),
        _ => unreachable!("invalid encoded ScalarKey tag"),
    }
}

/// Compare an encoded `ScalarKey` slice against a decoded target key without allocating.
pub(crate) fn cmp_encoded_to_key(encoded: &[u8], target: &ScalarKey) -> Ordering {
    assert!(!encoded.is_empty());
    assert!(encoded[0] <= TAG_RELATION);
    let tag_order = encoded[0].cmp(&key_tag(target));
    if tag_order.is_ne() {
        return tag_order;
    }
    match target {
        ScalarKey::Null
        | ScalarKey::EmptyArray
        | ScalarKey::NonEmptyArray
        | ScalarKey::EmptyObject
        | ScalarKey::NonEmptyObject => {
            assert_eq!(encoded.len(), 1);
            Ordering::Equal
        }
        ScalarKey::Bool(value) => {
            assert_eq!(encoded.len(), 2);
            assert!(encoded[1] <= 1);
            (encoded[1] != 0).cmp(value)
        }
        ScalarKey::Number(number) => {
            NumberKey::cmp_parts(decode_number_parts(encoded), number.parts())
        }
        ScalarKey::String(text)
        | ScalarKey::Id(text)
        | ScalarKey::Url(text)
        | ScalarKey::Email(text)
        | ScalarKey::File(text)
        | ScalarKey::Directory(text) => encoded[1..].cmp(text.as_bytes()),
        ScalarKey::Relation { target, id } => encoded[1..RELATION_HEADER_BYTES]
            .cmp(&target.to_be_bytes())
            .then_with(|| encoded[RELATION_HEADER_BYTES..].cmp(id.as_bytes())),
        ScalarKey::Date(v) => encoded[1..].cmp(&(v.0 ^ i32::MIN).to_be_bytes()),
        ScalarKey::Time(v) => encoded[1..].cmp(&(v.0).to_be_bytes()),
        ScalarKey::Datetime(v) => encoded[1..].cmp(&(v.0 ^ i128::MIN).to_be_bytes()),
        ScalarKey::Ip(crate::IpKey::V4(v)) => encoded[1..].cmp(&(*v).to_be_bytes()),
        ScalarKey::Ip(crate::IpKey::V6(v)) => encoded[1..].cmp(&(*v).to_be_bytes()),
    }
}

fn decode_utf8(bytes: &[u8]) -> String {
    std::str::from_utf8(bytes)
        .expect("encoded text key is valid UTF-8")
        .to_owned()
}

/// Decode an encoded `ScalarKey` slice back into an owned `ScalarKey`.
pub(crate) fn decode_key(encoded: &[u8]) -> ScalarKey {
    assert!(!encoded.is_empty());
    assert!(encoded[0] <= TAG_RELATION);
    match encoded[0] {
        TAG_NULL => {
            assert_eq!(encoded.len(), 1);
            ScalarKey::Null
        }
        TAG_BOOL => {
            assert_eq!(encoded.len(), 2);
            assert!(encoded[1] <= 1);
            ScalarKey::Bool(encoded[1] != 0)
        }
        TAG_NUMBER => {
            let (negative, exponent, coefficient) = decode_number_parts(encoded);
            ScalarKey::Number(NumberKey::from_normalized_parts(
                negative,
                exponent,
                coefficient,
            ))
        }
        TAG_DATE => ScalarKey::Date(crate::DateKey(
            i32::from_be_bytes(encoded[1..].try_into().expect("fixed domain key width")) ^ i32::MIN,
        )),
        TAG_TIME => ScalarKey::Time(crate::TimeKey(u64::from_be_bytes(
            encoded[1..].try_into().expect("fixed domain key width"),
        ))),
        TAG_DATETIME => ScalarKey::Datetime(crate::DatetimeKey(
            i128::from_be_bytes(encoded[1..].try_into().expect("fixed domain key width"))
                ^ i128::MIN,
        )),
        TAG_IP_V4 => ScalarKey::Ip(crate::IpKey::V4(u32::from_be_bytes(
            encoded[1..].try_into().expect("fixed domain key width"),
        ))),
        TAG_IP_V6 => ScalarKey::Ip(crate::IpKey::V6(u128::from_be_bytes(
            encoded[1..].try_into().expect("fixed domain key width"),
        ))),
        TAG_ID => ScalarKey::Id(decode_utf8(&encoded[1..])),
        TAG_URL => ScalarKey::Url(decode_utf8(&encoded[1..])),
        TAG_EMAIL => ScalarKey::Email(decode_utf8(&encoded[1..])),
        TAG_FILE => ScalarKey::File(decode_utf8(&encoded[1..])),
        TAG_DIRECTORY => ScalarKey::Directory(decode_utf8(&encoded[1..])),
        TAG_RELATION => ScalarKey::Relation {
            target: u32::from_be_bytes(encoded[1..RELATION_HEADER_BYTES].try_into().unwrap()),
            id: decode_utf8(&encoded[RELATION_HEADER_BYTES..]),
        },
        TAG_STRING => ScalarKey::String(decode_utf8(&encoded[1..])),
        TAG_EMPTY_ARRAY => {
            assert_eq!(encoded.len(), 1);
            ScalarKey::EmptyArray
        }
        TAG_NON_EMPTY_ARRAY => {
            assert_eq!(encoded.len(), 1);
            ScalarKey::NonEmptyArray
        }
        TAG_EMPTY_OBJECT => {
            assert_eq!(encoded.len(), 1);
            ScalarKey::EmptyObject
        }
        TAG_NON_EMPTY_OBJECT => {
            assert_eq!(encoded.len(), 1);
            ScalarKey::NonEmptyObject
        }
        _ => unreachable!("invalid encoded ScalarKey tag"),
    }
}

fn encode_leb128(mut value: u32, out: &mut Vec<u8>) {
    let start = out.len();
    while value >= 128 {
        out.push((value as u8) | 128);
        value >>= 7;
    }
    out.push(value as u8);
    let written = out.len() - start;
    assert!(written >= 1);
    assert!(written <= 5);
}

fn try_encode_sparse(slots: &[u32], dense_bytes: usize, out: &mut Vec<u8>) -> bool {
    assert!(slots.len() > 1);
    assert!(dense_bytes > POSTING_DENSE_HEADER_BYTES);
    // Each gap occupies at least one byte plus the 1-byte sparse tag.
    if 1 + slots.len() >= dense_bytes {
        return false;
    }
    let start = out.len();
    out.push(POSTING_SPARSE);
    let mut previous = 0u32;
    for (index, &slot) in slots.iter().enumerate() {
        assert!(index == 0 || slot > previous);
        encode_leb128(slot - previous, out);
        previous = slot;
        if out.len() - start >= dense_bytes {
            out.truncate(start);
            return false;
        }
    }
    assert!(out.len() - start < dense_bytes);
    true
}

/// Encode a non-empty strictly-increasing slice of slot IDs into wire bytes.
/// Picks sparse LEB128 gaps only when strictly smaller than the dense bitset encoding.
pub(crate) fn encode_slots(slots: &[u32], out: &mut Vec<u8>) {
    assert!(!slots.is_empty());
    let start = out.len();
    if slots.len() == 1 {
        out.push(POSTING_ONE);
        out.extend_from_slice(&slots[0].to_le_bytes());
        assert_eq!(out.len() - start, POSTING_ONE_BYTES);
        return;
    }
    let last_slot = *slots.last().unwrap();
    let dense_words = (last_slot / 64) as usize + 1;
    let dense_bytes = POSTING_DENSE_HEADER_BYTES + dense_words * size_of::<u64>();
    if try_encode_sparse(slots, dense_bytes, out) {
        return;
    }
    out.push(POSTING_DENSE);
    let count = u32::try_from(slots.len()).expect("slot count exceeds u32");
    out.extend_from_slice(&count.to_le_bytes());
    let words_start = out.len();
    out.resize(words_start + dense_words * size_of::<u64>(), 0);
    for (index, &slot) in slots.iter().enumerate() {
        assert!(index == 0 || slot > slots[index - 1]);
        out[words_start + (slot / 8) as usize] |= 1u8 << (slot % 8);
    }
    assert_eq!(out.len() - start, dense_bytes);
}

fn read_leb128(bytes: &mut &[u8]) -> u32 {
    assert!(!bytes.is_empty());
    let mut gap = 0u32;
    let mut shift = 0u32;
    loop {
        let (&byte, rest) = bytes
            .split_first()
            .expect("truncated LEB128 gap in encoded posting");
        *bytes = rest;
        assert!(shift <= 28);
        gap |= u32::from(byte & 0x7f) << shift;
        if byte < 128 {
            return gap;
        }
        shift += 7;
    }
}

fn decode_sparse_slots(mut payload: &[u8]) -> Slots {
    assert!(!payload.is_empty());
    let mut ids = Vec::new();
    let mut slot = 0u32;
    let mut first = true;
    while !payload.is_empty() {
        let gap = read_leb128(&mut payload);
        assert!(first || gap > 0);
        slot = slot.checked_add(gap).expect("decoded slot overflow");
        ids.push(slot);
        first = false;
    }
    assert!(payload.is_empty());
    assert!(ids.len() > 1);
    Slots::from_sorted(ids.into_iter())
}

fn decode_dense_slots(bytes: &[u8]) -> Slots {
    assert!(bytes.len() >= POSTING_DENSE_HEADER_BYTES + size_of::<u64>());
    let payload = &bytes[POSTING_DENSE_HEADER_BYTES..];
    assert_eq!(payload.len() % size_of::<u64>(), 0);
    let count = u32::from_le_bytes(bytes[1..POSTING_DENSE_HEADER_BYTES].try_into().unwrap());
    assert!(count > 1);
    let words: Vec<u64> = payload
        .as_chunks::<8>()
        .0
        .iter()
        .map(|word| u64::from_le_bytes(*word))
        .collect();
    assert!(words.last().is_some_and(|&word| word != 0));
    let members: u64 = words.iter().map(|word| u64::from(word.count_ones())).sum();
    assert_eq!(members, u64::from(count));
    Slots::Dense { words, members }
}

/// Decode wire-encoded posting bytes into a `Slots` set.
pub(crate) fn decode_slots(bytes: &[u8]) -> Slots {
    assert!(!bytes.is_empty());
    let slots = match bytes[0] {
        POSTING_ONE => {
            assert_eq!(bytes.len(), POSTING_ONE_BYTES);
            let slot = u32::from_le_bytes(bytes[1..POSTING_ONE_BYTES].try_into().unwrap());
            Slots::One(slot)
        }
        POSTING_SPARSE => decode_sparse_slots(&bytes[1..]),
        POSTING_DENSE => decode_dense_slots(bytes),
        _ => unreachable!("invalid encoded Slots tag"),
    };
    assert!(!slots.is_empty());
    slots
}

fn sparse_contains(mut payload: &[u8], target: u32) -> bool {
    assert!(!payload.is_empty());
    let mut slot = 0u32;
    let mut first = true;
    while !payload.is_empty() {
        let gap = read_leb128(&mut payload);
        assert!(first || gap > 0);
        slot = slot.checked_add(gap).expect("decoded slot overflow");
        if slot == target {
            return true;
        }
        if slot > target {
            return false;
        }
        first = false;
    }
    false
}

#[cfg(feature = "file-ingestion")]
fn try_decode_sparse_slots(mut rest: &[u8], limit: u32) -> Result<Slots, Error> {
    if rest.is_empty() {
        return Err(Error::Storage("empty sparse Slots payload".into()));
    }
    let mut slots = Vec::new();
    let mut prev = 0u32;
    let mut first = true;
    while !rest.is_empty() {
        let mut gap = 0u32;
        let mut shift = 0u32;
        loop {
            let Some((&byte, tail)) = rest.split_first() else {
                return Err(Error::Storage("truncated LEB128 gap in Slots".into()));
            };
            rest = tail;
            if shift >= 32 {
                return Err(Error::Storage("overflowing LEB128 gap in Slots".into()));
            }
            gap |= u32::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                break;
            }
            shift += 7;
        }
        let next = prev
            .checked_add(gap)
            .ok_or_else(|| Error::Storage("slot overflow in persisted Slots".into()))?;
        if (!first && next <= prev) || next >= limit {
            return Err(Error::Storage(
                "unsorted or out-of-range persisted slot".into(),
            ));
        }
        slots.push(next);
        prev = next;
        first = false;
    }
    assert!(!slots.is_empty());
    Ok(Slots::from_sorted(slots.into_iter()))
}

/// Checked decoder for persisted `Slots` blobs; returns `Err` instead of panicking on corruption.
#[cfg(feature = "file-ingestion")]
pub(crate) fn try_decode_slots(bytes: &[u8], limit: u32) -> Result<Slots, Error> {
    if bytes.is_empty() {
        return Err(Error::Storage("empty encoded Slots payload".into()));
    }
    match bytes[0] {
        POSTING_ONE => {
            if bytes.len() != POSTING_ONE_BYTES {
                return Err(Error::Storage("corrupt singleton Slots length".into()));
            }
            let slot = u32::from_le_bytes(bytes[1..POSTING_ONE_BYTES].try_into().unwrap());
            if slot >= limit {
                return Err(Error::Storage("persisted slot out of segment range".into()));
            }
            Ok(Slots::One(slot))
        }
        POSTING_SPARSE => try_decode_sparse_slots(&bytes[1..], limit),
        POSTING_DENSE => {
            if bytes.len() < POSTING_DENSE_HEADER_BYTES {
                return Err(Error::Storage("truncated dense Slots header".into()));
            }
            let count =
                u32::from_le_bytes(bytes[1..POSTING_DENSE_HEADER_BYTES].try_into().unwrap());
            let payload = &bytes[POSTING_DENSE_HEADER_BYTES..];
            if !payload.len().is_multiple_of(size_of::<u64>()) || payload.is_empty() {
                return Err(Error::Storage("corrupt dense Slots word payload".into()));
            }
            let words: Vec<u64> = payload
                .as_chunks::<8>()
                .0
                .iter()
                .map(|w| u64::from_le_bytes(*w))
                .collect();
            let slots = Slots::from_words(words);
            if slots.len() != u64::from(count) || slots.iter().any(|s| s >= limit) {
                return Err(Error::Storage("dense Slots count or range mismatch".into()));
            }
            Ok(slots)
        }
        _ => Err(Error::Storage("unknown encoded Slots tag".into())),
    }
}

/// Probe membership in wire-encoded posting bytes without heap allocation.
pub(crate) fn slots_contains(bytes: &[u8], target: u32) -> bool {
    assert!(!bytes.is_empty());
    assert!(bytes[0] <= POSTING_DENSE);
    match bytes[0] {
        POSTING_ONE => {
            assert_eq!(bytes.len(), POSTING_ONE_BYTES);
            u32::from_le_bytes(bytes[1..POSTING_ONE_BYTES].try_into().unwrap()) == target
        }
        POSTING_SPARSE => sparse_contains(&bytes[1..], target),
        POSTING_DENSE => {
            let payload = &bytes[POSTING_DENSE_HEADER_BYTES..];
            assert_eq!(payload.len() % size_of::<u64>(), 0);
            let byte_offset = (target / 64) as usize * size_of::<u64>();
            if byte_offset >= payload.len() {
                return false;
            }
            let word =
                u64::from_le_bytes(payload[byte_offset..byte_offset + 8].try_into().unwrap());
            word & (1u64 << (target % 64)) != 0
        }
        _ => unreachable!("invalid encoded Slots tag"),
    }
}

pub(crate) fn count_posting_records(
    bytes: &[u8],
    count: u32,
    arrays: bool,
    mask: Option<&Slots>,
) -> u64 {
    use super::field::ELEMENT_BASE;
    assert!(!bytes.is_empty() && count <= ELEMENT_BASE);
    if bytes[0] == POSTING_ONE {
        let slot = u32::from_le_bytes(bytes[1..5].try_into().unwrap()) % ELEMENT_BASE;
        return u64::from(mask.is_none_or(|m| m.contains(slot)));
    }
    if arrays {
        let slots = decode_slots(bytes);
        let mut rows = slots.window(0..count, 0);
        rows.union(&slots.window(ELEMENT_BASE..ELEMENT_BASE + count, 0));
        return mask.map_or_else(|| rows.len(), |m| rows.intersect_len(m));
    }
    if bytes[0] == POSTING_DENSE {
        match mask {
            None => return u32::from_le_bytes(bytes[1..5].try_into().unwrap()).into(),
            Some(Slots::Dense { words, .. }) => {
                return bytes[5..]
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .zip(words)
                    .map(|(a, b)| u64::from((u64::from_le_bytes(*a) & b).count_ones()))
                    .sum();
            }
            _ => {}
        }
    }
    let mut total = 0;
    visit_posting_slots(bytes, |s| {
        total += u64::from(mask.is_none_or(|m| m.contains(s)))
    });
    total
}

impl FlatFieldStore {
    pub(crate) fn raw_range(
        &self,
        bounds: KeyBounds<'_, ScalarKey>,
    ) -> impl Iterator<Item = (&[u8], &[u8])> + use<'_> {
        let (lo, hi) = self.resolve_bounds(bounds);
        (lo..hi).map(|i| (self.key_slice(i), self.posting_slice(i)))
    }

    /// Visit every `(encoded_key, encoded_posting)` entry in key order without decoding or
    /// allocating.
    #[cfg(feature = "file-ingestion")]
    pub(super) fn visit_raw<'a>(&'a self, mut visit: impl FnMut(&'a [u8], &'a [u8])) {
        for index in 0..self.count as usize {
            visit(self.key_slice(index), self.posting_slice(index));
        }
    }

    /// Create an empty sealed flat dictionary.
    pub(crate) fn empty() -> Self {
        let store = Self {
            bytes: FlatBytes::Owned(Arc::from([])),
            count: 0,
            key_ends_start: 0,
            key_data_start: 0,
            posting_ends_start: 0,
            posting_data_start: 0,
            forward_start: 0,
        };
        assert_eq!(store.count, 0);
        assert!(store.bytes.as_slice().is_empty());
        store
    }

    pub(crate) fn len(&self) -> u32 {
        assert!(self.key_ends_start <= self.key_data_start);
        assert!(self.posting_ends_start <= self.posting_data_start);
        self.count
    }

    pub(crate) fn as_raw_bytes(&self) -> &[u8] {
        let slice = self.bytes.as_slice();
        assert!(self.posting_data_start <= slice.len());
        assert_eq!(self.count == 0, slice.is_empty());
        slice
    }

    /// Dictionary count and section starts, in wire order.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn layout(&self) -> (u32, usize, usize, usize, usize) {
        assert_eq!(self.key_ends_start, 0);
        assert!(
            self.posting_data_start <= self.forward_start && self.forward_start <= self.bytes.len()
        );
        (
            self.count,
            self.key_data_start,
            self.posting_ends_start,
            self.posting_data_start,
            self.forward_start,
        )
    }

    #[cfg(all(test, feature = "file-ingestion"))]
    pub(crate) fn is_mapped(&self) -> bool {
        self.bytes.is_mapped()
    }

    /// Reconstruct a validated `FlatFieldStore` over owned or `mmap`ped bytes without copying.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn from_bytes(
        bytes: FlatBytes,
        count: u32,
        key_data_start: usize,
        posting_ends_start: usize,
        posting_data_start: usize,
        forward_start: usize,
        record_count: u32,
    ) -> Result<Self, Error> {
        let slice = bytes.as_slice();
        if count == 0 {
            if !slice.is_empty()
                || key_data_start != 0
                || posting_ends_start != 0
                || forward_start != 0
                || posting_data_start != 0
            {
                return Err(Error::Storage("corrupt empty flat field store".into()));
            }
            return Ok(Self {
                bytes,
                count: 0,
                key_ends_start: 0,
                key_data_start: 0,
                posting_ends_start: 0,
                posting_data_start: 0,
                forward_start: 0,
            });
        }
        let ends_bytes = (count as usize)
            .checked_mul(size_of::<u32>())
            .ok_or_else(|| Error::Storage("flat field key count overflow".into()))?;
        let expected_posting_data = posting_ends_start
            .checked_add(ends_bytes)
            .ok_or_else(|| Error::Storage("flat field posting offset overflow".into()))?;
        if key_data_start != ends_bytes
            || key_data_start >= posting_ends_start
            || posting_data_start != expected_posting_data
            || posting_data_start >= forward_start
            || forward_start >= slice.len()
        {
            return Err(Error::Storage(
                "flat field store offsets out of bounds".into(),
            ));
        }
        let last = (count as usize - 1) * size_of::<u32>();
        let last_key_end = Self::u32_at(slice, last);
        let last_posting_end = Self::u32_at(slice, posting_ends_start + last);
        if last_key_end != posting_ends_start - key_data_start
            || last_posting_end != forward_start - posting_data_start
        {
            return Err(Error::Storage(
                "flat field store section lengths mismatch".into(),
            ));
        }
        validate_forward_header(&slice[forward_start..], record_count, count)?;
        Ok(Self {
            bytes,
            count,
            key_ends_start: 0,
            key_data_start,
            posting_ends_start,
            posting_data_start,
            forward_start,
        })
    }

    /// Check every persisted key payload so tampered flags cannot hide invalid IDs or targets.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn validate_typed_keys(
        &self,
        targets: &super::relations::RelationTargets,
    ) -> Result<(), Error> {
        let bytes = self.bytes.as_slice();
        let data = &bytes[self.key_data_start..self.posting_ends_start];
        let mut start = 0;
        for i in 0..self.count as usize {
            let end = Self::u32_at(bytes, i * 4);
            let key = data
                .get(start..end)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| Error::Storage("invalid typed key offsets".into()))?;
            let text = match key[0] {
                TAG_ID | TAG_URL | TAG_EMAIL | TAG_FILE | TAG_DIRECTORY => Some(&key[1..]),
                TAG_RELATION => {
                    let target = key
                        .get(1..RELATION_HEADER_BYTES)
                        .ok_or_else(|| Error::Storage("short relation key".into()))?;
                    if u32::from_be_bytes(target.try_into().unwrap()) as usize >= targets.len() {
                        return Err(Error::Storage("unknown segment relation target".into()));
                    }
                    Some(&key[RELATION_HEADER_BYTES..])
                }
                _ => None,
            };
            if text.is_some_and(|s| std::str::from_utf8(s).is_err()) {
                return Err(Error::Storage("invalid identifier UTF-8".into()));
            }
            start = end;
        }
        assert_eq!(start, data.len());
        self.validate_forward()
    }

    fn u32_at(buf: &[u8], offset: usize) -> usize {
        assert!(offset <= buf.len());
        assert!(buf.len() - offset >= size_of::<u32>());
        let raw: [u8; 4] = buf[offset..offset + 4].try_into().unwrap();
        u32::from_le_bytes(raw) as usize
    }

    /// Lowest wire tag present in this segment dictionary.
    pub(crate) fn first_key_tag(&self) -> Option<u8> {
        (self.count > 0).then(|| self.key_slice(0)[0])
    }

    /// Highest wire tag present in this segment dictionary.
    pub(crate) fn last_key_tag(&self) -> Option<u8> {
        self.count
            .checked_sub(1)
            .map(|i| self.key_slice(i as usize)[0])
    }

    pub(crate) fn key_slice(&self, index: usize) -> &[u8] {
        assert!(index < self.count as usize);
        let buf = self.bytes.as_slice();
        let start = if index == 0 {
            0
        } else {
            Self::u32_at(buf, self.key_ends_start + (index - 1) * size_of::<u32>())
        };
        let end = Self::u32_at(buf, self.key_ends_start + index * size_of::<u32>());
        assert!(start < end);
        &buf[self.key_data_start + start..self.key_data_start + end]
    }

    pub(crate) fn posting_slice(&self, index: usize) -> &[u8] {
        assert!(index < self.count as usize);
        let buf = self.bytes.as_slice();
        let start = if index == 0 {
            0
        } else {
            Self::u32_at(
                buf,
                self.posting_ends_start + (index - 1) * size_of::<u32>(),
            )
        };
        let end = Self::u32_at(buf, self.posting_ends_start + index * size_of::<u32>());
        assert!(start < end);
        &buf[self.posting_data_start + start..self.posting_data_start + end]
    }

    pub(crate) fn partition_point(&self, mut pred: impl FnMut(&[u8]) -> bool) -> usize {
        let count = self.count as usize;
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if pred(self.key_slice(mid)) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        assert!(lo <= count);
        assert_eq!(lo, hi);
        lo
    }

    fn resolve_bounds(&self, (low, high): KeyBounds<'_, ScalarKey>) -> (usize, usize) {
        let start = match low {
            Bound::Unbounded => 0,
            Bound::Included(bound) => {
                self.partition_point(|key| cmp_encoded_to_key(key, bound).is_lt())
            }
            Bound::Excluded(bound) => {
                self.partition_point(|key| cmp_encoded_to_key(key, bound).is_le())
            }
        };
        let end = match high {
            Bound::Unbounded => self.count as usize,
            Bound::Included(bound) => {
                self.partition_point(|key| cmp_encoded_to_key(key, bound).is_le())
            }
            Bound::Excluded(bound) => {
                self.partition_point(|key| cmp_encoded_to_key(key, bound).is_lt())
            }
        };
        let end = end.max(start);
        assert!(start <= end);
        assert!(end <= self.count as usize);
        (start, end)
    }

    /// Binary search for `target` without allocating; decode only the matched posting.
    pub(crate) fn get(&self, target: &ScalarKey) -> Option<Slots> {
        let index = self.find_key(|key| cmp_encoded_to_key(key, target))?;
        Some(self.posting(index))
    }

    pub(crate) fn contains_key_slot(&self, key: &ScalarKey, slot: u32) -> bool {
        self.find_key(|bytes| cmp_encoded_to_key(bytes, key))
            .is_some_and(|index| slots_contains(self.posting_slice(index), slot))
    }

    /// Probe with a reusable encoded key shared across relation IDs and segments.
    pub(crate) fn get_raw(&self, encoded: &[u8]) -> Option<Slots> {
        let index = self.find_key(|key| cmp_encoded(key, encoded))?;
        Some(self.posting(index))
    }

    pub(crate) fn contains_raw(&self, encoded: &[u8]) -> bool {
        self.find_key(|key| cmp_encoded(key, encoded)).is_some()
    }

    fn posting(&self, index: usize) -> Slots {
        let slots = decode_slots(self.posting_slice(index));
        assert!(!slots.is_empty());
        slots
    }

    fn find_key(&self, compare: impl Fn(&[u8]) -> Ordering) -> Option<usize> {
        let count = self.count as usize;
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match compare(self.key_slice(mid)) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Some(mid),
            }
        }
        assert!(lo <= count);
        assert_eq!(lo, hi);
        None
    }

    /// Open a bidirectional cursor over all keys matching `bounds`.
    pub(crate) fn range(&self, bounds: KeyBounds<'_, ScalarKey>) -> FlatCursor<'_> {
        let (lo, hi) = self.resolve_bounds(bounds);
        assert!(lo <= hi);
        assert!(hi <= self.count as usize);
        FlatCursor {
            store: self,
            lo,
            hi,
        }
    }

    /// Check whether `target` appears in any posting within `bounds` without allocating.
    pub(crate) fn range_contains(&self, bounds: KeyBounds<'_, ScalarKey>, target: u32) -> bool {
        let (lo, hi) = self.resolve_bounds(bounds);
        assert!(lo <= hi);
        assert!(hi <= self.count as usize);
        for index in lo..hi {
            if slots_contains(self.posting_slice(index), target) {
                return true;
            }
        }
        false
    }
}

impl<'store> FlatCursor<'store> {
    /// Decode keys only for intersecting postings. Sparse query hits can probe encoded postings
    /// directly.
    pub(super) fn next_matching(
        &mut self,
        reverse: bool,
        hits: &Slots,
    ) -> Option<(Cow<'store, ScalarKey>, Slots)> {
        while self.lo < self.hi {
            let index = if reverse {
                self.hi -= 1;
                self.hi
            } else {
                let index = self.lo;
                self.lo += 1;
                index
            };
            let bytes = self.store.posting_slice(index);
            let slots = if bytes[0] == POSTING_ONE {
                let slot = u32::from_le_bytes(bytes[1..].try_into().unwrap());
                if !hits.contains(slot) {
                    continue;
                }
                Slots::One(slot)
            } else if let Slots::One(slot) = hits {
                if !slots_contains(bytes, *slot) {
                    continue;
                }
                Slots::One(*slot)
            } else if bytes[0] == POSTING_SPARSE && matches!(hits, Slots::Sparse(_)) {
                // Both streams are ordered. Decode each gap once and stop at the last hit.
                let mut gaps = &bytes[1..];
                let mut slot = read_leb128(&mut gaps);
                let mut matched = Vec::new();
                for hit in hits.iter() {
                    while slot < hit && !gaps.is_empty() {
                        slot += read_leb128(&mut gaps);
                    }
                    if slot == hit {
                        matched.push(hit);
                    }
                    if gaps.is_empty() && slot <= hit {
                        break;
                    }
                }
                Slots::from_sorted(matched.into_iter())
            } else if bytes[0] == POSTING_DENSE && hits.len() <= 8 {
                Slots::from_sorted(hits.iter().filter(|&slot| slots_contains(bytes, slot)))
            } else {
                hits.intersected_with(&decode_slots(bytes))
            };
            if !slots.is_empty() {
                return Some((Cow::Owned(decode_key(self.store.key_slice(index))), slots));
            }
        }
        None
    }

    fn decode_entry(&self, index: usize) -> Posting<'store> {
        assert!(index < self.store.count as usize);
        let key = decode_key(self.store.key_slice(index));
        let slots = decode_slots(self.store.posting_slice(index));
        assert!(!slots.is_empty());
        Posting {
            key: Cow::Owned(key),
            slots: Cow::Owned(slots),
        }
    }
}

impl<'store> Iterator for FlatCursor<'store> {
    type Item = Posting<'store>;

    fn next(&mut self) -> Option<Self::Item> {
        assert!(self.lo <= self.hi);
        assert!(self.hi <= self.store.count as usize);
        if self.lo == self.hi {
            return None;
        }
        let index = self.lo;
        self.lo += 1;
        Some(self.decode_entry(index))
    }
}

impl DoubleEndedIterator for FlatCursor<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        assert!(self.lo <= self.hi);
        assert!(self.hi <= self.store.count as usize);
        if self.lo == self.hi {
            return None;
        }
        self.hi -= 1;
        Some(self.decode_entry(self.hi))
    }
}

/// Snapshot of `FlatFieldBuilder` buffer lengths for per-file rollback.
#[cfg(feature = "file-ingestion")]
#[derive(Clone, Copy)]
pub(crate) struct FlatFieldCheckpoint {
    raw_keys_len: usize,
    entries_len: usize,
}

impl FlatFieldBuilder {
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn checkpoint(&self) -> FlatFieldCheckpoint {
        FlatFieldCheckpoint {
            raw_keys_len: self.raw_keys.len(),
            entries_len: self.entries.len(),
        }
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn rollback(&mut self, cp: FlatFieldCheckpoint) {
        assert!(cp.raw_keys_len <= self.raw_keys.len());
        assert!(cp.entries_len <= self.entries.len());
        self.raw_keys.truncate(cp.raw_keys_len);
        self.entries.truncate(cp.entries_len);
    }

    /// Clear staged occurrences while keeping allocated capacities warm for the next segment.
    pub(crate) fn reset(&mut self) {
        self.raw_keys.clear();
        self.entries.clear();
        assert!(self.raw_keys.is_empty());
        assert!(self.entries.is_empty());
    }

    /// Bytes currently staged across encoded keys and entry triples.
    pub(crate) fn staging_bytes(&self) -> usize {
        let entries_bytes = self
            .entries
            .len()
            .checked_mul(ENTRY_BYTES)
            .expect("staging entry byte count overflow");
        let total = self
            .raw_keys
            .len()
            .checked_add(entries_bytes)
            .expect("staging byte count overflow");
        assert!(total >= self.raw_keys.len());
        assert!(total >= entries_bytes);
        total
    }

    fn record_entry(&mut self, start: usize, slot: u32) {
        let end = self.raw_keys.len();
        assert!(start < end);
        let start_u32 = u32::try_from(start).expect("segment field keys exceed u32");
        let end_u32 = u32::try_from(end).expect("segment field keys exceed u32");
        self.entries.push((start_u32, end_u32, slot));
        assert!(start_u32 < end_u32);
    }

    /// Encode a scalar event directly into staging storage for `slot`.
    pub(crate) fn push_event(
        &mut self,
        slot: u32,
        event: Event<'_>,
        targets: &mut Arc<super::relations::RelationTargets>,
    ) -> Result<(), Error> {
        let start = self.raw_keys.len();
        if let Err(error) = encode_event(event, targets, &mut self.raw_keys) {
            self.raw_keys.truncate(start);
            assert_eq!(self.raw_keys.len(), start);
            return Err(error);
        }
        self.record_entry(start, slot);
        assert!(!self.entries.is_empty());
        Ok(())
    }

    /// Encode an already-materialized `ScalarKey` into staging storage for `slot`.
    pub(crate) fn push_key(&mut self, slot: u32, key: &ScalarKey) {
        let start = self.raw_keys.len();
        encode_key(key, &mut self.raw_keys);
        self.record_entry(start, slot);
        assert!(!self.entries.is_empty());
        assert!(self.raw_keys.len() > start);
    }

    fn collect_groups(
        &self,
        key_ends: &mut Vec<u32>,
        key_data: &mut Vec<u8>,
        posting_ends: &mut Vec<u32>,
        posting_data: &mut Vec<u8>,
    ) {
        assert!(!self.entries.is_empty());
        let mut group_slots = Vec::new();
        let mut i = 0usize;
        while i < self.entries.len() {
            let (first_start, first_end, first_slot) = self.entries[i];
            let group_key = &self.raw_keys[first_start as usize..first_end as usize];
            group_slots.clear();
            group_slots.push(first_slot);
            i += 1;
            while i < self.entries.len() {
                let (start, end, slot) = self.entries[i];
                let candidate = &self.raw_keys[start as usize..end as usize];
                if group_key != candidate {
                    debug_assert!(cmp_encoded(group_key, candidate).is_lt());
                    break;
                }
                debug_assert!(cmp_encoded(group_key, candidate).is_eq());
                // Deduplicate repeated (key, slot) occurrences from multivalued fields.
                let last_slot = *group_slots.last().unwrap();
                if last_slot != slot {
                    assert!(last_slot < slot);
                    group_slots.push(slot);
                }
                i += 1;
            }
            key_data.extend_from_slice(group_key);
            key_ends.push(u32::try_from(key_data.len()).expect("flat key data exceeds u32"));
            encode_slots(&group_slots, posting_data);
            posting_ends
                .push(u32::try_from(posting_data.len()).expect("flat posting data exceeds u32"));
        }
        assert_eq!(key_ends.len(), posting_ends.len());
    }

    pub(super) fn pack_sections(
        key_ends: &[u32],
        key_data: &[u8],
        posting_ends: &[u32],
        posting_data: &[u8],
        record_count: u32,
    ) -> FlatFieldStore {
        assert_eq!(key_ends.len(), posting_ends.len());
        assert!(!key_ends.is_empty());
        let count = u32::try_from(key_ends.len()).expect("flat store key count exceeds u32");
        let ends_bytes = std::mem::size_of_val(key_ends);
        let key_ends_start = 0usize;
        let key_data_start = key_ends_start + ends_bytes;
        let posting_ends_start = key_data_start + key_data.len();
        let posting_data_start = posting_ends_start + ends_bytes;
        let forward = build_forward_section(posting_ends, posting_data, record_count);
        let forward_start = posting_data_start + posting_data.len();
        let total_bytes = forward_start + forward.len();

        let mut buf = Vec::with_capacity(total_bytes);
        for &end in key_ends {
            buf.extend_from_slice(&end.to_le_bytes());
        }
        buf.extend_from_slice(key_data);
        for &end in posting_ends {
            buf.extend_from_slice(&end.to_le_bytes());
        }
        buf.extend_from_slice(posting_data);

        assert_eq!(buf.len(), forward_start);
        buf.extend_from_slice(&forward);
        assert_eq!(buf.len(), total_bytes);
        FlatFieldStore {
            bytes: FlatBytes::Owned(Arc::from(buf)),
            count,
            key_ends_start,
            key_data_start,
            posting_ends_start,
            posting_data_start,
            forward_start,
        }
    }

    /// Sort staged entries, deduplicate `(key, slot)` pairs, seal a `FlatFieldStore`, and reset.
    pub(crate) fn finish(&mut self, record_count: u32) -> FlatFieldStore {
        if self.entries.is_empty() {
            self.reset();
            assert_eq!(self.staging_bytes(), 0);
            return FlatFieldStore::empty();
        }
        let raw_keys = &self.raw_keys;
        let compare_keys = |a: &(u32, u32, u32), b: &(u32, u32, u32)| {
            cmp_encoded(
                &raw_keys[a.0 as usize..a.1 as usize],
                &raw_keys[b.0 as usize..b.1 as usize],
            )
        };
        // Input-order slots are already sorted within each equal key. A stable key-only
        // sort preserves that order while exploiting low-cardinality field dictionaries.
        if self.entries.is_sorted_by_key(|e| e.2) {
            self.entries.sort_by(compare_keys);
        } else {
            self.entries
                .sort_unstable_by(|a, b| compare_keys(a, b).then_with(|| a.2.cmp(&b.2)));
        }

        let mut key_ends = Vec::new();
        let mut key_data = Vec::new();
        let mut posting_ends = Vec::new();
        let mut posting_data = Vec::new();
        self.collect_groups(
            &mut key_ends,
            &mut key_data,
            &mut posting_ends,
            &mut posting_data,
        );
        let distinct_keys = u32::try_from(key_ends.len()).expect("distinct keys exceed u32");
        let store = Self::pack_sections(
            &key_ends,
            &key_data,
            &posting_ends,
            &posting_data,
            record_count,
        );
        self.reset();

        assert_eq!(store.len(), distinct_keys);
        assert!(!store.as_raw_bytes().is_empty());
        assert_eq!(self.staging_bytes(), 0);
        store
    }

    #[cfg(test)]
    pub(crate) fn capacities(&self) -> (usize, usize) {
        assert!(self.raw_keys.len() <= self.raw_keys.capacity());
        assert!(self.entries.len() <= self.entries.capacity());
        (self.raw_keys.capacity(), self.entries.capacity())
    }
}

#[cfg(test)]
#[path = "flat.test.rs"]
mod tests;

/// Direct and element postings for the same key describe one forward membership.
fn forward_doc_slot(raw_slot: u32) -> usize {
    let base = super::field::ELEMENT_BASE;
    if raw_slot >= base {
        (raw_slot - base) as usize
    } else {
        raw_slot as usize
    }
}

fn posting_slice_in<'a>(posting_ends: &[u32], posting_data: &'a [u8], index: usize) -> &'a [u8] {
    assert!(index < posting_ends.len());
    let start = if index == 0 {
        0
    } else {
        posting_ends[index - 1] as usize
    };
    let end = posting_ends[index] as usize;
    assert!(start < end && end <= posting_data.len());
    &posting_data[start..end]
}

fn single_forward_bits(key_count: u32) -> u8 {
    assert!(key_count > 0);
    if key_count < (1 << 1) {
        1
    } else if key_count < (1 << 2) {
        2
    } else if key_count < (1 << 4) {
        4
    } else if key_count < (1 << 8) {
        8
    } else if key_count < (1 << 16) {
        16
    } else {
        32
    }
}

fn multi_forward_width(key_count: u32) -> u8 {
    assert!(key_count > 0);
    if key_count <= (1 << 8) {
        1
    } else if key_count <= (1 << 16) {
        2
    } else {
        4
    }
}

fn write_packed(packed: &mut [u8], slot: usize, bits: u8, symbol: u32) {
    match bits {
        1 => {
            assert!(symbol <= 1);
            let shift = slot & 7;
            packed[slot >> 3] = (packed[slot >> 3] & !(1u8 << shift)) | ((symbol as u8) << shift);
        }
        2 => {
            assert!(symbol <= 3);
            let shift = (slot & 3) * 2;
            packed[slot >> 2] =
                (packed[slot >> 2] & !(0b11u8 << shift)) | ((symbol as u8) << shift);
        }
        4 => {
            assert!(symbol <= 15);
            let shift = (slot & 1) * 4;
            packed[slot >> 1] =
                (packed[slot >> 1] & !(0x0Fu8 << shift)) | ((symbol as u8) << shift);
        }
        8 => {
            assert!(symbol <= u8::MAX as u32);
            packed[slot] = symbol as u8;
        }
        16 => {
            assert!(symbol <= u16::MAX as u32);
            let off = slot * 2;
            packed[off..off + 2].copy_from_slice(&(symbol as u16).to_le_bytes());
        }
        32 => {
            let off = slot * 4;
            packed[off..off + 4].copy_from_slice(&symbol.to_le_bytes());
        }
        _ => unreachable!("invalid forward bit width"),
    }
}

fn read_packed(packed: &[u8], slot: usize, bits: u8) -> u32 {
    match bits {
        1 => u32::from((packed[slot >> 3] >> (slot & 7)) & 1),
        2 => u32::from((packed[slot >> 2] >> ((slot & 3) * 2)) & 0b11),
        4 => u32::from((packed[slot >> 1] >> ((slot & 1) * 4)) & 0x0F),
        8 => u32::from(packed[slot]),
        16 => {
            let off = slot * 2;
            u32::from(u16::from_le_bytes(packed[off..off + 2].try_into().unwrap()))
        }
        32 => {
            let off = slot * 4;
            u32::from_le_bytes(packed[off..off + 4].try_into().unwrap())
        }
        _ => unreachable!("invalid forward bit width"),
    }
}

fn write_csr_value(values: &mut [u8], pos: usize, width: u8, key_idx: u32) {
    match width {
        1 => values[pos] = u8::try_from(key_idx).expect("u8 key index"),
        2 => {
            let off = pos * 2;
            let v = u16::try_from(key_idx).expect("u16 key index");
            values[off..off + 2].copy_from_slice(&v.to_le_bytes());
        }
        4 => {
            let off = pos * 4;
            values[off..off + 4].copy_from_slice(&key_idx.to_le_bytes());
        }
        _ => unreachable!("invalid CSR value width"),
    }
}

fn read_csr_value(values: &[u8], pos: usize, width: u8) -> u32 {
    match width {
        1 => u32::from(values[pos]),
        2 => {
            let off = pos * 2;
            u32::from(u16::from_le_bytes(values[off..off + 2].try_into().unwrap()))
        }
        4 => {
            let off = pos * 4;
            u32::from_le_bytes(values[off..off + 4].try_into().unwrap())
        }
        _ => unreachable!("invalid CSR value width"),
    }
}
fn build_forward_section(posting_ends: &[u32], posting_data: &[u8], record_count: u32) -> Vec<u8> {
    assert!(!posting_ends.is_empty());
    assert!(record_count > 0);
    let key_count = u32::try_from(posting_ends.len()).expect("key count exceeds u32");
    let n = record_count as usize;
    let mut counts = vec![0u32; n];
    // A key can occur on both posting planes for the same document.
    let mut last_seen = vec![u32::MAX; n];
    for key_idx in 0..key_count {
        let posting = posting_slice_in(posting_ends, posting_data, key_idx as usize);
        visit_posting_slots(posting, |raw_slot| {
            let doc = forward_doc_slot(raw_slot);
            assert!(doc < n);
            if last_seen[doc] != key_idx {
                last_seen[doc] = key_idx;
                counts[doc] += 1;
            }
        });
    }
    let max_per_slot = counts.iter().copied().max().unwrap_or(0);
    assert!(max_per_slot > 0);
    if max_per_slot == 1 {
        encode_single_forward(posting_ends, posting_data, record_count, key_count)
    } else {
        encode_multi_forward(posting_ends, posting_data, &counts, record_count, key_count)
    }
}

fn encode_single_forward(
    posting_ends: &[u32],
    posting_data: &[u8],
    record_count: u32,
    key_count: u32,
) -> Vec<u8> {
    assert!(record_count > 0);
    assert!(key_count > 0);
    let bits = single_forward_bits(key_count);
    let payload_len = (record_count as usize)
        .checked_mul(bits as usize)
        .expect("forward bit length overflow")
        .div_ceil(8);
    let mut out = vec![0u8; FWD_SINGLE_HEADER_BYTES + payload_len];
    out[0] = FWD_SINGLE_BITPACKED;
    out[1] = bits;
    out[2..6].copy_from_slice(&record_count.to_le_bytes());
    let packed = &mut out[FWD_SINGLE_HEADER_BYTES..];
    for key_idx in 0..key_count {
        let symbol = key_idx.checked_add(1).expect("forward symbol overflow");
        let posting = posting_slice_in(posting_ends, posting_data, key_idx as usize);
        visit_posting_slots(posting, |raw_slot| {
            let doc = forward_doc_slot(raw_slot);
            assert!(doc < record_count as usize);
            write_packed(packed, doc, bits, symbol);
        });
    }
    assert_eq!(out.len(), FWD_SINGLE_HEADER_BYTES + payload_len);
    out
}

fn encode_multi_forward(
    posting_ends: &[u32],
    posting_data: &[u8],
    counts: &[u32],
    record_count: u32,
    key_count: u32,
) -> Vec<u8> {
    let n = record_count as usize;
    assert_eq!(counts.len(), n);
    let mut offsets = Vec::with_capacity(n + 1);
    let mut total = 0u32;
    offsets.push(0);
    for &c in counts {
        total = total.checked_add(c).expect("forward CSR values exceed u32");
        offsets.push(total);
    }
    let width = multi_forward_width(key_count);
    let offsets_bytes = (n + 1) * size_of::<u32>();
    let values_bytes = (total as usize)
        .checked_mul(width as usize)
        .expect("forward CSR byte length overflow");
    let mut out = vec![0u8; FWD_MULTI_HEADER_BYTES + offsets_bytes + values_bytes];
    out[0] = FWD_MULTI_CSR;
    out[1] = width;
    out[2..6].copy_from_slice(&record_count.to_le_bytes());
    out[6..10].copy_from_slice(&total.to_le_bytes());
    for (i, &off) in offsets.iter().enumerate() {
        let pos = FWD_MULTI_HEADER_BYTES + i * 4;
        out[pos..pos + 4].copy_from_slice(&off.to_le_bytes());
    }
    let values = &mut out[FWD_MULTI_HEADER_BYTES + offsets_bytes..];
    let mut cursor = offsets[..n].to_vec();
    // A key can occur on both posting planes for the same document.
    let mut last_seen = vec![u32::MAX; n];
    for key_idx in 0..key_count {
        let posting = posting_slice_in(posting_ends, posting_data, key_idx as usize);
        visit_posting_slots(posting, |raw_slot| {
            let doc = forward_doc_slot(raw_slot);
            if last_seen[doc] == key_idx {
                return;
            }
            last_seen[doc] = key_idx;
            let pos = cursor[doc] as usize;
            cursor[doc] += 1;
            write_csr_value(values, pos, width, key_idx);
        });
    }
    for s in 0..n {
        assert_eq!(cursor[s], offsets[s + 1]);
    }
    out
}
impl FlatFieldStore {
    /// True when every record slot holds at most one indexed dictionary key.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn is_single_valued_forward(&self) -> bool {
        self.count == 0 || self.bytes.as_slice()[self.forward_start] == FWD_SINGLE_BITPACKED
    }

    /// Dictionary symbol for a single-valued column, including zero for missing.
    pub(crate) fn forward_symbol(&self, slot: u32) -> u32 {
        if self.count == 0 {
            return 0;
        }
        let fwd = &self.bytes.as_slice()[self.forward_start..];
        assert_eq!(fwd[0], FWD_SINGLE_BITPACKED);
        assert!((slot as usize) < Self::u32_at(fwd, 2));
        read_packed(&fwd[FWD_SINGLE_HEADER_BYTES..], slot as usize, fwd[1])
    }
    /// Borrow the target and ID of a packed relation without allocating a decoded key.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn symbol_relation(&self, symbol: u32) -> Option<(u32, &str)> {
        let index = symbol.checked_sub(1)?;
        let key = self.key_slice(index as usize);
        if key[0] != TAG_RELATION {
            return None;
        }
        Some((
            u32::from_be_bytes(key[1..RELATION_HEADER_BYTES].try_into().unwrap()),
            std::str::from_utf8(&key[RELATION_HEADER_BYTES..]).expect("valid relation ID"),
        ))
    }

    /// Read the single or multiple indexed dictionary keys for `slot` in `O(1)` time.
    pub(crate) fn forward_value(
        &self,
        slot: u32,
        targets: &super::relations::RelationTargets,
    ) -> crate::IndexedFieldValue {
        if self.count == 0 {
            return crate::IndexedFieldValue::Missing;
        }
        let fwd = &self.bytes.as_slice()[self.forward_start..];
        match fwd[0] {
            FWD_SINGLE_BITPACKED => {
                let sym = self.forward_symbol(slot);
                if sym == 0 {
                    return crate::IndexedFieldValue::Missing;
                }
                let key = decode_key(self.key_slice((sym - 1) as usize));
                if matches!(key, ScalarKey::NonEmptyArray | ScalarKey::NonEmptyObject) {
                    crate::IndexedFieldValue::Container
                } else {
                    crate::IndexedFieldValue::Scalar(super::field::scalar_key_to_value(
                        &key, targets,
                    ))
                }
            }
            FWD_MULTI_CSR => {
                let mut keys = Vec::new();
                self.forward_keys(slot, &mut keys);
                super::field::classify_indexed_keys(&keys, targets)
            }
            _ => unreachable!("validated forward column encoding"),
        }
    }

    /// Append all decoded `ScalarKey`s indexed for `slot` (in ascending key order) into `out`.
    pub(crate) fn forward_keys(&self, slot: u32, out: &mut Vec<ScalarKey>) {
        if self.count == 0 {
            return;
        }
        let fwd = &self.bytes.as_slice()[self.forward_start..];
        match fwd[0] {
            FWD_SINGLE_BITPACKED => {
                let sym = self.forward_symbol(slot);
                if sym > 0 {
                    out.push(decode_key(self.key_slice((sym - 1) as usize)));
                }
            }
            FWD_MULTI_CSR => {
                let width = fwd[1];
                let record_count = Self::u32_at(fwd, 2);
                let total = Self::u32_at(fwd, 6);
                assert!((slot as usize) < record_count);
                let off_base = FWD_MULTI_HEADER_BYTES;
                let start = Self::u32_at(fwd, off_base + slot as usize * 4);
                let end = Self::u32_at(fwd, off_base + (slot as usize + 1) * 4);
                assert!(start <= end && end <= total);
                let values = &fwd[off_base + (record_count + 1) * 4..];
                for pos in start..end {
                    let key_idx = read_csr_value(values, pos, width);
                    assert!(key_idx < self.count);
                    out.push(decode_key(self.key_slice(key_idx as usize)));
                }
            }
            _ => unreachable!("validated forward column encoding"),
        }
    }
}

/// Check section boundaries without walking the payload during a lazy open.
#[cfg(feature = "file-ingestion")]
fn validate_forward_header(fwd: &[u8], records: u32, keys: u32) -> Result<(), Error> {
    let bad = || Error::Storage("invalid forward column header".into());
    if records == 0 || fwd.len() < 6 || FlatFieldStore::u32_at(fwd, 2) != records as usize {
        return Err(bad());
    }
    let width = fwd[1];
    let rows = u64::from(records);
    let len = match fwd[0] {
        FWD_SINGLE_BITPACKED
            if matches!(width, 1 | 2 | 4 | 8 | 16 | 32)
                && keys != u32::MAX
                && u64::from(keys) < (1u64 << width) =>
        {
            6 + (rows * u64::from(width)).div_ceil(8)
        }
        FWD_MULTI_CSR
            if matches!(width, 1 | 2 | 4)
                && fwd.len() >= 10
                && u64::from(keys) <= (1u64 << (8 * width)) =>
        {
            let total = FlatFieldStore::u32_at(fwd, 6);
            let end = 10 + (rows + 1) * 4;
            if end > fwd.len() as u64
                || FlatFieldStore::u32_at(fwd, 10) != 0
                || FlatFieldStore::u32_at(fwd, end as usize - 4) != total
            {
                return Err(bad());
            }
            end + total as u64 * u64::from(width)
        }
        _ => return Err(bad()),
    };
    if len != fwd.len() as u64 {
        return Err(bad());
    }
    Ok(())
}

impl FlatFieldStore {
    #[cfg(feature = "file-ingestion")]
    fn validate_forward(&self) -> Result<(), Error> {
        if self.count == 0 {
            return Ok(());
        }
        let fwd = &self.bytes.as_slice()[self.forward_start..];
        let rows = Self::u32_at(fwd, 2);
        let width = fwd[1];
        let valid = if fwd[0] == FWD_SINGLE_BITPACKED {
            (0..rows).all(|s| read_packed(&fwd[6..], s, width) <= self.count)
        } else {
            let total = Self::u32_at(fwd, 6);
            let vals = &fwd[10 + (rows + 1) * 4..];
            (0..rows).all(|s| Self::u32_at(fwd, 10 + s * 4) <= Self::u32_at(fwd, 14 + s * 4))
                && (0..total).all(|i| read_csr_value(vals, i, width) < self.count)
        };
        if !valid {
            return Err(Error::Storage("invalid forward column entry".into()));
        }
        Ok(())
    }
}
