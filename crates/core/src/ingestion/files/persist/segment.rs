//! Per-segment serialization (`seg_<id>.idx`) and zero-copy `mmap` open.
use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};

use super::{CacheOptions, SEG_FORMAT_VERSION, SEG_HEADER_BYTES, SEG_MAGIC};
use crate::ingestion::files::{
    catalog::Segment,
    mapped_catalog::{MappedRows, ROW_LOC_BYTES, word},
    persist_codec::{Cursor, fnv1a_64, push_u16, push_u32, push_u64},
};
use crate::{
    Error, Settings,
    storage::{
        FieldSegment, SegmentIndexes,
        bigram::BigramIndex,
        flat::{FlatBytes, FlatFieldStore, encode_slots, try_decode_slots},
        packed::Packed,
    },
};

const SEG_FLAG_HAS_RAW_FALLBACK: u32 = 1 << 1;
const SEG_FLAG_HAS_RELATION_TARGETS: u32 = 1 << 2;
const SEG_FLAG_HAS_TAGS: u32 = 1 << 3;
const _: () = assert!(SEG_FLAG_HAS_TAGS == 8);

struct FieldDirEntry {
    domain_flags: u16,
    present: Option<crate::storage::Slots>,
    flags: u8,
    key_count: u32,
    key_data_rel: u32,
    posting_ends_rel: u32,
    posting_data_rel: u32,
    forward_rel: u32,
    blob_offset: u64,
    blob_len: u64,
}

/// Directory entry for one bigram channel inside a `seg_<id>.idx` file.
struct FtsDirEntry {
    key_count: u32,
    dense_bytes: u32,
    blob_offset: u64,
    blob_len: u64,
}

pub(super) fn segment_file_path(cache_dir: &Path, disk_id: u64) -> PathBuf {
    assert!(disk_id > 0);
    cache_dir.join(format!("seg_{disk_id:08}.idx"))
}

fn write_slot_mask(slots: &crate::storage::Slots, out: &mut Vec<u8>) {
    let len_at = out.len();
    push_u32(out, 0);
    if !slots.is_empty() {
        encode_slots(&slots.iter().collect::<Vec<_>>(), out);
        let len = u32::try_from(out.len() - len_at - 4).expect("one segment mask fits u32");
        out[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());
    }
}

fn encode_presence(field: &FieldSegment) -> Vec<u8> {
    let mut bytes = Vec::new();
    if let Some(slots) = &field.present {
        write_slot_mask(slots, &mut bytes);
    }
    bytes
}

fn write_fts_directory(
    channels: &crate::storage::bigram::BigramIndex,
    blob_offset: &mut u64,
    body: &mut Vec<u8>,
) {
    for (keys, width, bytes) in [
        (
            channels.adjacent().len(),
            channels.adjacent().dense_bytes(),
            channels.adjacent().as_raw_bytes(),
        ),
        (
            channels.skip_one().len(),
            channels.skip_one().dense_bytes(),
            channels.skip_one().as_raw_bytes(),
        ),
        (
            channels.codepoints().len(),
            channels.codepoints().dense_bytes(),
            channels.codepoints().as_raw_bytes(),
        ),
    ] {
        let blob_len = bytes.len() as u64;
        push_u32(body, keys);
        push_u32(body, width as u32);
        push_u64(body, *blob_offset);
        push_u64(body, blob_len);
        *blob_offset += blob_len;
    }
}

fn encode_segment_flags(
    segment: &Segment,
    has_fts: bool,
    body: &mut Vec<u8>,
) -> Result<u32, Error> {
    let mut flags = u32::from(has_fts);
    if let Some(raw) = &segment.indexes.raw_fallback {
        assert!(!raw.is_empty());
        write_slot_mask(raw, body);
        flags |= SEG_FLAG_HAS_RAW_FALLBACK;
    }
    let targets = &segment.indexes.relation_targets;
    if !targets.is_empty() {
        flags |= SEG_FLAG_HAS_RELATION_TARGETS;
        push_u32(
            body,
            u32::try_from(targets.len())
                .map_err(|_| Error::Storage("too many segment relation targets".into()))?,
        );
        for name in targets.names() {
            push_u32(
                body,
                u32::try_from(name.len())
                    .map_err(|_| Error::Storage("relation target name exceeds u32".into()))?,
            );
            body.extend_from_slice(name.as_bytes());
        }
    }
    if let Some(tags) = &segment.indexes.tags {
        flags |= SEG_FLAG_HAS_TAGS;
        push_u32(body, super::narrow(tags.directory().len())?);
        for (name, posting) in tags.directory().names().iter().zip(tags.postings()) {
            push_u32(body, super::narrow(name.len())?);
            body.extend_from_slice(name.as_bytes());
            write_slot_mask(posting, body);
        }
    }
    Ok(flags)
}

fn write_field_directories(
    fields: &[FieldSegment],
    presence: Vec<Vec<u8>>,
    blob_offset: &mut u64,
    body: &mut Vec<u8>,
) {
    assert_eq!(fields.len(), presence.len());
    for (field, present) in fields.iter().zip(presence) {
        let store = field.store_ref().as_flat();
        let (key_count, key_data_rel, posting_ends_rel, posting_data_rel, forward_rel) =
            store.layout();
        let blob_len = store.as_raw_bytes().len() as u64;
        body.push(field.flags_byte());
        push_u16(body, field.domain_flags);
        body.extend(present);
        push_u32(body, key_count);
        push_u32(body, key_data_rel as u32);
        push_u32(body, posting_ends_rel as u32);
        push_u32(body, posting_data_rel as u32);
        push_u32(
            body,
            u32::try_from(forward_rel).expect("field offset exceeds u32"),
        );
        push_u64(body, *blob_offset);
        push_u64(body, blob_len);
        *blob_offset += blob_len;
    }
}

pub(super) fn serialize_segment(segment: &Segment) -> Result<Vec<u8>, Error> {
    let record_count = segment.indexes.count;
    assert_eq!(segment.rows.len(), record_count as usize);
    let fields = segment.indexes.fields_slice();
    let field_count =
        u32::try_from(fields.len()).map_err(|_| Error::Storage("too many fields".into()))?;
    let has_fts = segment.indexes.text_ref().is_some();

    let mut body = vec![0; SEG_HEADER_BYTES];
    encode_segment_rows(&segment.rows, segment.indexes.tags.is_some(), &mut body)?;
    let flags = encode_segment_flags(segment, has_fts, &mut body)?;

    let custom_text = segment.indexes.custom_text_slice();
    assert!(custom_text.len() <= crate::FTS_INDEXES_MAX);
    push_u32(&mut body, super::narrow(custom_text.len())?);
    let text = segment
        .indexes
        .text_ref()
        .into_iter()
        .chain(custom_text.iter().map(Arc::as_ref));
    let presence: Vec<_> = fields.iter().map(encode_presence).collect();
    let field_dir_bytes =
        fields.len() * (3 + 5 * 4 + 8 * 2) + presence.iter().map(Vec::len).sum::<usize>();
    let fts_dir_bytes = (usize::from(has_fts) + custom_text.len()) * 3 * (4 * 2 + 8 * 2);
    let mut blob_offset = (body.len() + field_dir_bytes + fts_dir_bytes) as u64;

    write_field_directories(fields, presence, &mut blob_offset, &mut body);
    for channels in text.clone() {
        write_fts_directory(channels, &mut blob_offset, &mut body);
    }
    let end =
        usize::try_from(blob_offset).map_err(|_| Error::Storage("segment too large".into()))?;
    body.reserve_exact(end - body.len());
    for field in fields {
        body.extend_from_slice(field.store_ref().as_flat().as_raw_bytes());
    }
    for channels in text {
        body.extend_from_slice(channels.adjacent().as_raw_bytes());
        body.extend_from_slice(channels.skip_one().as_raw_bytes());
        body.extend_from_slice(channels.codepoints().as_raw_bytes());
    }
    assert_eq!(body.len(), end);
    let checksum = fnv1a_64(&body[SEG_HEADER_BYTES..]);
    body[..8].copy_from_slice(SEG_MAGIC);
    body[8..12].copy_from_slice(&SEG_FORMAT_VERSION.to_le_bytes());
    body[12..16].copy_from_slice(&record_count.to_le_bytes());
    body[16..20].copy_from_slice(&field_count.to_le_bytes());
    body[20..24].copy_from_slice(&flags.to_le_bytes());
    body[24..32].copy_from_slice(&checksum.to_le_bytes());
    Ok(body)
}

fn encode_segment_rows(rows: &MappedRows, has_tags: bool, out: &mut Vec<u8>) -> Result<(), Error> {
    assert_eq!(rows.has_tags(), has_tags);
    out.extend_from_slice(rows.raw_section_bytes());
    Ok(())
}

/// Underlying byte source for a segment file being opened (`mmap` or heap-owned `fs::read`).
enum SegmentBacking {
    Mapped(Arc<memmap2::Mmap>),
    Owned(Arc<Vec<u8>>),
}

impl SegmentBacking {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Mapped(map) => map,
            Self::Owned(buf) => buf,
        }
    }

    fn slice_range(&self, offset: u64, len: u64) -> Result<FlatBytes, Error> {
        let start =
            usize::try_from(offset).map_err(|_| Error::Storage("blob offset overflow".into()))?;
        let size = usize::try_from(len).map_err(|_| Error::Storage("blob len overflow".into()))?;
        let end = start
            .checked_add(size)
            .ok_or_else(|| Error::Storage("blob range overflow".into()))?;
        let raw = self.as_slice();
        if end > raw.len() {
            return Err(Error::Storage("segment blob exceeds segment file".into()));
        }
        assert!(start <= end && end <= raw.len());
        match self {
            Self::Mapped(map) => Ok(FlatBytes::Mapped {
                map: map.clone(),
                range: start..end,
            }),
            Self::Owned(buf) => Ok(FlatBytes::Shared {
                bytes: buf.clone(),
                range: start..end,
            }),
        }
    }
}

/// Field and text directories in their persisted schema order.
struct SegmentDirectories {
    fields: Vec<FieldDirEntry>,
    text: Option<[FtsDirEntry; 3]>,
    custom: Vec<[FtsDirEntry; 3]>,
}

fn read_fts_directory(cursor: &mut Cursor<'_>) -> Result<[FtsDirEntry; 3], Error> {
    let mut entry = || -> Result<FtsDirEntry, Error> {
        Ok(FtsDirEntry {
            key_count: cursor.read_u32()?,
            dense_bytes: cursor.read_u32()?,
            blob_offset: cursor.read_u64()?,
            blob_len: cursor.read_u64()?,
        })
    };
    Ok([entry()?, entry()?, entry()?])
}

fn read_segment_directories(
    cursor: &mut Cursor<'_>,
    record_count: u32,
    field_count: usize,
    has_fts: bool,
    custom_count: usize,
) -> Result<SegmentDirectories, Error> {
    let mut field_dirs = Vec::with_capacity(field_count);
    for _ in 0..field_count {
        let flags = cursor.read_u8()?;
        let domain_flags = cursor.read_u16()?;
        if flags > 127 || domain_flags > crate::storage::field::DOMAIN_FLAGS_MAX {
            return Err(Error::Storage("invalid field flags".into()));
        }
        let present = if flags & 8 == 0 {
            let len = cursor.read_u32()? as usize;
            Some(if len == 0 {
                crate::storage::Slots::default()
            } else {
                try_decode_slots(cursor.read_bytes(len)?, record_count)?
            })
        } else {
            None
        };
        field_dirs.push(FieldDirEntry {
            domain_flags,
            flags,
            present,
            key_count: cursor.read_u32()?,
            key_data_rel: cursor.read_u32()?,
            posting_ends_rel: cursor.read_u32()?,
            posting_data_rel: cursor.read_u32()?,
            forward_rel: cursor.read_u32()?,
            blob_offset: cursor.read_u64()?,
            blob_len: cursor.read_u64()?,
        });
    }
    assert!(custom_count <= crate::FTS_INDEXES_MAX);
    let text = has_fts.then(|| read_fts_directory(cursor)).transpose()?;
    let custom = (0..custom_count)
        .map(|_| read_fts_directory(cursor))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(field_dirs.len(), field_count);
    assert_eq!(custom.len(), custom_count);
    Ok(SegmentDirectories {
        fields: field_dirs,
        text,
        custom,
    })
}

fn build_mapped_indexes(
    backing: &SegmentBacking,
    record_count: u32,
    dirs: SegmentDirectories,
    targets: Arc<crate::storage::relations::RelationTargets>,
    verify_keys: bool,
) -> Result<SegmentIndexes, Error> {
    let mut fields = Vec::with_capacity(dirs.fields.len());
    for entry in dirs.fields {
        if entry.flags > 127 {
            return Err(Error::Storage("invalid persisted field flags".into()));
        }
        let bytes = backing.slice_range(entry.blob_offset, entry.blob_len)?;
        let store = FlatFieldStore::from_bytes(
            bytes,
            entry.key_count,
            entry.key_data_rel as usize,
            entry.posting_ends_rel as usize,
            entry.posting_data_rel as usize,
            entry.forward_rel as usize,
            record_count,
        )?;
        // Only scan dictionary key pages when checksum verification is opted in so lazy mmap opens
        // do not fault every key page off disk.
        if verify_keys {
            store.validate_typed_keys(&targets)?;
        }
        fields.push(FieldSegment::from_persisted(
            store,
            entry.flags,
            entry.domain_flags,
            entry.present,
            record_count,
        ));
    }
    let load = |dirs| load_bigram_index(backing, dirs, record_count);
    let text = dirs.text.map(load).transpose()?;
    let custom = dirs
        .custom
        .into_iter()
        .map(load)
        .collect::<Result<_, _>>()?;
    for field in &mut fields {
        field.relation_targets = targets.clone();
    }
    let mut indexes = SegmentIndexes::from_persisted(record_count, fields, text, custom);
    indexes.relation_targets = targets;
    assert_eq!(indexes.count, record_count);
    Ok(indexes)
}

fn load_bigram_index(
    backing: &SegmentBacking,
    [adjacent, skip, codepoints]: [FtsDirEntry; 3],
    record_count: u32,
) -> Result<Arc<BigramIndex>, Error> {
    assert!(record_count > 0);
    let expected_dense = record_count.div_ceil(64) as usize * 8;
    assert!(expected_dense > 0);
    let load = |entry: FtsDirEntry| {
        if entry.dense_bytes as usize != expected_dense {
            return Err(Error::Storage("persisted FTS dense_bytes mismatch".into()));
        }
        Ok((
            backing.slice_range(entry.blob_offset, entry.blob_len)?,
            entry.key_count,
        ))
    };
    let (adjacent, adjacent_keys) = load(adjacent)?;
    let (skip, skip_keys) = load(skip)?;
    let (codepoints, codepoint_keys) = load(codepoints)?;
    Ok(Arc::new(BigramIndex::from_packed(
        Packed::from_bytes(adjacent, adjacent_keys, expected_dense)?,
        Packed::from_bytes(skip, skip_keys, expected_dense)?,
        Packed::from_bytes(codepoints, codepoint_keys, expected_dense)?,
    )))
}

fn load_segment_backing(path: &Path, use_mmap: bool) -> Result<SegmentBacking, Error> {
    if use_mmap {
        let file = File::open(path)?;
        if file.metadata()?.len() < SEG_HEADER_BYTES as u64 {
            return Err(Error::Storage("segment file shorter than header".into()));
        }
        // SAFETY: `seg_<id>.idx` files are written via atomic temp-file rename by `obj`
        // and remain immutable for the lifetime of the mapping.
        let map = Arc::new(unsafe { memmap2::MmapOptions::new().map(&file)? });
        assert!(map.len() >= SEG_HEADER_BYTES);
        Ok(SegmentBacking::Mapped(map))
    } else {
        let bytes = fs::read(path)?;
        if bytes.len() < SEG_HEADER_BYTES {
            return Err(Error::Storage("segment file shorter than header".into()));
        }
        assert!(bytes.len() >= SEG_HEADER_BYTES);
        Ok(SegmentBacking::Owned(Arc::new(bytes)))
    }
}

fn read_segment_targets(
    cursor: &mut Cursor<'_>,
    flags: u32,
) -> Result<crate::storage::relations::RelationTargets, Error> {
    let mut targets = crate::storage::relations::RelationTargets::default();
    if flags & SEG_FLAG_HAS_RELATION_TARGETS != 0 {
        let count = cursor.read_u32()?;
        if count == 0 {
            return Err(Error::Storage("empty segment target table".into()));
        }
        for i in 0..count {
            let name = cursor.read_str()?;
            if name.is_empty() || targets.intern(&name)? != i {
                return Err(Error::Storage("invalid segment target table".into()));
            }
        }
    }
    Ok(targets)
}

fn slice_segment_rows(
    cursor: &mut Cursor<'_>,
    backing: &SegmentBacking,
    count: u32,
    has_tags: bool,
) -> Result<FlatBytes, Error> {
    let id_len = u64::from(cursor.read_u32()?);
    let mut len = 4 + id_len + u64::from(count) * 24;
    let invalid = || Error::Storage("segment row catalog overflow".into());
    cursor.read_bytes(usize::try_from(len - 4).map_err(|_| invalid())?)?;
    if has_tags {
        let refs = cursor.read_u32()?;
        let extra = (u64::from(count) + 1 + u64::from(refs)) * 4;
        cursor.read_bytes(usize::try_from(extra).map_err(|_| invalid())?)?;
        len += 4 + extra;
    }
    backing.slice_range(SEG_HEADER_BYTES as u64, len)
}

fn read_segment_tags(
    cursor: &mut Cursor<'_>,
    flags: u32,
    count: u32,
) -> Result<Option<Arc<crate::storage::tags::TagIndex>>, Error> {
    if flags & SEG_FLAG_HAS_TAGS == 0 {
        return Ok(None);
    }
    let invalid = || Error::Storage("invalid segment tag index".into());
    let size = cursor.read_u32()?;
    if size == 0 || size as usize > crate::TAGS_PER_SEGMENT_MAX {
        return Err(invalid());
    }
    let mut directory = crate::storage::tags::TagDirectory::default();
    let mut postings = Vec::new();
    for id in 0..size {
        let name = cursor.read_str()?;
        if !crate::is_valid_tag(&name) || directory.intern(&name)? != id {
            return Err(invalid());
        }
        let len = cursor.read_u32()? as usize;
        let posting = try_decode_slots(cursor.read_bytes(len)?, count)?;
        if posting.is_empty() {
            return Err(invalid());
        }
        postings.push(posting);
    }
    Ok(Some(Arc::new(crate::storage::tags::TagIndex::from_parts(
        directory, postings,
    ))))
}

/// Validate the segment header before taking slices from its backing.
fn read_segment_header(
    cursor: &mut Cursor<'_>,
    raw: &[u8],
    expected_count: u32,
    settings: &Settings,
    verify_checksum: bool,
) -> Result<(u32, u32, u32), Error> {
    if cursor.read_bytes(8)? != SEG_MAGIC || cursor.read_u32()? != SEG_FORMAT_VERSION {
        return Err(Error::Storage("invalid segment magic or version".into()));
    }
    let record_count = cursor.read_u32()?;
    let field_count = cursor.read_u32()?;
    let flags = cursor.read_u32()?;
    let stored_checksum = cursor.read_u64()?;
    let has_fts = (flags & 1) != 0;
    if record_count != expected_count
        || record_count == 0
        || flags
            & !(1 | SEG_FLAG_HAS_RAW_FALLBACK | SEG_FLAG_HAS_RELATION_TARGETS | SEG_FLAG_HAS_TAGS)
            != 0
        || field_count as usize != settings.fields.len()
        || has_fts != settings.auto_fts
    {
        return Err(Error::Storage("segment header mismatch".into()));
    }
    if verify_checksum && fnv1a_64(&raw[SEG_HEADER_BYTES..]) != stored_checksum {
        return Err(Error::Storage("segment checksum mismatch".into()));
    }
    assert_eq!(record_count, expected_count);
    assert_eq!(field_count as usize, settings.fields.len());
    Ok((record_count, field_count, flags))
}

fn read_fallback_mask(
    cursor: &mut Cursor<'_>,
    count: u32,
    flags: u32,
) -> Result<Option<Arc<crate::storage::Slots>>, Error> {
    assert!(count > 0);
    if flags & SEG_FLAG_HAS_RAW_FALLBACK == 0 {
        return Ok(None);
    }
    let len = cursor.read_u32()? as usize;
    let mask = try_decode_slots(cursor.read_bytes(len)?, count)?;
    if mask.is_empty() {
        return Err(Error::Storage("empty raw fallback mask".into()));
    }
    debug_assert!(mask.len() <= count as u64);
    Ok(Some(Arc::new(mask)))
}

pub(super) fn open_mapped_segment(
    path: &Path,
    disk_id: u64,
    expected_count: u32,
    settings: &Settings,
    file_count: usize,
    cache_options: CacheOptions,
) -> Result<Arc<Segment>, Error> {
    let backing = load_segment_backing(path, cache_options.use_mmap)?;
    let raw = backing.as_slice();
    let mut cursor = Cursor::new(raw, 0);
    let (record_count, field_count, flags) = read_segment_header(
        &mut cursor,
        raw,
        expected_count,
        settings,
        cache_options.verify_segment_checksums,
    )?;
    let disk_identity = Some((
        raw.len() as u64,
        raw[..SEG_HEADER_BYTES].try_into().unwrap(),
    ));
    let section = slice_segment_rows(
        &mut cursor,
        &backing,
        record_count,
        flags & SEG_FLAG_HAS_TAGS != 0,
    )?;
    let raw = read_fallback_mask(&mut cursor, record_count, flags)?;
    let targets = read_segment_targets(&mut cursor, flags)?;
    let tags = read_segment_tags(&mut cursor, flags, record_count)?;
    let rows = MappedRows::from_bytes(
        section,
        record_count,
        cache_options.verify_segment_checksums,
        file_count,
        tags.as_ref().map(|t| t.directory().len() as u32),
    )?;
    let custom_count = cursor.read_u32()? as usize;
    if custom_count != settings.fts_indexes.len() {
        return Err(Error::Storage("segment custom FTS count mismatch".into()));
    }
    let dirs = read_segment_directories(
        &mut cursor,
        record_count,
        field_count as usize,
        flags & 1 != 0,
        custom_count,
    )?;
    let mut indexes = build_mapped_indexes(
        &backing,
        record_count,
        dirs,
        Arc::new(targets),
        cache_options.verify_segment_checksums,
    )?;
    indexes.tags = tags;
    indexes.raw_fallback = raw;
    assert_eq!(rows.len(), indexes.count as usize);
    Ok(Arc::new(Segment {
        disk_identity,
        disk_id,
        rows,
        indexes,
    }))
}

pub(super) fn open_segment_rows_only(
    path: &Path,
    expected_count: u32,
) -> Result<crate::ingestion::files::mapped_catalog::MappedRows, Error> {
    let mut file = File::open(path)?;
    let mut header = [0u8; SEG_HEADER_BYTES + 4];
    file.read_exact(&mut header)?;
    if &header[..8] != SEG_MAGIC
        || word(&header, 8) != SEG_FORMAT_VERSION
        || word(&header, 12) != expected_count
    {
        return Err(Error::Storage("invalid spilled segment header".into()));
    }
    let id_bytes_len = word(&header, SEG_HEADER_BYTES) as usize;
    let section_len = (expected_count as usize)
        .checked_mul(4 + ROW_LOC_BYTES)
        .and_then(|n| n.checked_add(4))
        .and_then(|n| n.checked_add(id_bytes_len))
        .ok_or_else(|| Error::Storage("spilled row section overflow".into()))?;
    if section_len as u64
        > file
            .metadata()?
            .len()
            .saturating_sub(SEG_HEADER_BYTES as u64)
    {
        return Err(Error::Storage("truncated spilled row catalog".into()));
    }
    let mut buf = vec![0u8; section_len];
    buf[..4].copy_from_slice(&header[SEG_HEADER_BYTES..]);
    file.read_exact(&mut buf[4..])?;
    crate::ingestion::files::mapped_catalog::MappedRows::from_bytes(
        FlatBytes::Owned(buf.into()),
        expected_count,
        false,
        usize::MAX,
        None,
    )
}
