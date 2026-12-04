//! On-disk segment persistence (`seg_<id>.idx`, `tombstones.bin`, `manifest.bin`) and zero-copy `mmap` open.
use std::{
    collections::{HashMap, HashSet},
    fmt,
    fs::{self, File},
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, RwLock},
    time::SystemTime,
};

use super::{
    BuildState, FailedFile, FileCatalog, FileCollection, FileLoader,
    catalog::{FileTable, Routes, Row, Segment, Sources},
    mapped_catalog::*,
    persist_codec::{
        Cursor, bytes_to_path, decode_failure_kind, decode_system_time, decode_version,
        encode_failure_kind, encode_system_time, encode_version, fnv1a_64, path_as_bytes, push_i64,
        push_u16, push_u32, push_u64, schema_hash, sync_dir, write_atomic,
    },
    relpath::{
        compute_relative_from_normalized, normalize_absolute, resolve_relative_from_normalized,
    },
    tombstones::Tombstones,
};
use crate::{
    BuildOptions, Error, Settings, segmentation,
    storage::{
        FieldSegment, SegmentIndexes,
        bigram::{BigramIndex, Gram},
        flat::{FlatBytes, FlatFieldStore, encode_slots, try_decode_slots},
        packed::Packed,
    },
};

const SEG_MAGIC: &[u8; 8] = b"OBJSEG01";
const TOMB_MAGIC: &[u8; 8] = b"OBJTMB01";
const MANIFEST_MAGIC: &[u8; 8] = b"OBJMNF01";
const TOMB_FORMAT_VERSION: u32 = 1;
const SEG_FORMAT_VERSION: u32 = 10;
const SEG_FLAG_HAS_RAW_FALLBACK: u32 = 1 << 1;
const SEG_FLAG_HAS_TAGS: u32 = 1 << 3;
const _: () = assert!(SEG_FLAG_HAS_TAGS == 8);
const SEG_FLAG_HAS_RELATION_TARGETS: u32 = 1 << 2;
const MANIFEST_FORMAT_VERSION: u32 = 13;
const MANIFEST_FLAG_INDEX_FAILED_RAW: u32 = 1 << 3;
/// Header flag bit indicating paths are relative to the collection's `source_dir` (set by `FileIndex`).
const MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR: u32 = 1 << 2;

const MANIFEST_SCHEMA_FLAG_MASK: u32 = 3 | MANIFEST_FLAG_INDEX_FAILED_RAW;
const MANIFEST_KNOWN_FLAG_MASK: u32 = MANIFEST_SCHEMA_FLAG_MASK
    | MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR
    | MANIFEST_FLAG_IS_MONOTONIC
    | MANIFEST_FLAG_HAS_DUPLICATE_IDS;
const SEG_HEADER_BYTES: usize = 32;
const TOMB_HEADER_BYTES: usize = 24;
const MANIFEST_HEADER_BYTES: usize = 128;

const FILE_STATUS_UNPLACED: u8 = 0;
const FILE_STATUS_INDEXED: u8 = 1;
const FILE_STATUS_FAILED: u8 = 2;
const FILE_STATUS_INLINE: u8 = 3;
const FILE_STATUS_FAILED_RAW: u8 = 4;

const _: () = {
    assert!(SEG_HEADER_BYTES == 32);
    assert!(TOMB_HEADER_BYTES == 24);
    assert!(MANIFEST_HEADER_BYTES == 128);
    assert!(TOMB_FORMAT_VERSION == 1);
    assert!(SEG_FORMAT_VERSION == 10);
    assert!(MANIFEST_FORMAT_VERSION == 13);
    assert!(MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR == 4);
};

/// Why opening a persisted index or collection failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OpenError {
    MissingCache,
    IncompatibleVersion,
    SchemaChanged,
    InvalidSettings(String),
    CorruptCache(String),
    Io(String),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCache => write!(f, "persisted cache not found"),
            Self::IncompatibleVersion => write!(f, "incompatible persisted format version"),
            Self::SchemaChanged => write!(
                f,
                "persisted index schema does not match the loader or settings"
            ),
            Self::InvalidSettings(msg) => write!(f, "invalid index settings: {msg}"),
            Self::CorruptCache(msg) => write!(f, "corrupt persisted cache: {msg}"),
            Self::Io(msg) => write!(f, "persisted cache I/O error: {msg}"),
        }
    }
}

impl std::error::Error for OpenError {}

/// Persistence options for [`FileCollection::open`] and [`super::FileIndex::open`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CacheOptions {
    /// Verify full FNV-1a checksums across all segment data blobs on open (touches all pages).
    pub verify_segment_checksums: bool,
    /// Memory-map immutable `seg_*.idx` files via zero-copy `mmap` (`true` by default).
    /// Set `false` to read segment files into owned heap buffers without calling `mmap`.
    pub use_mmap: bool,
}

impl Default for CacheOptions {
    fn default() -> Self {
        Self {
            verify_segment_checksums: false,
            use_mmap: true,
        }
    }
}

/// Parsed `manifest.bin` contents before mapping segments and loading tombstones.
struct ParsedManifest {
    seen_paths: Arc<[crate::Path]>,
    seen_relations: Arc<[(crate::Path, Vec<String>)]>,
    saved_at: SystemTime,
    revision: u64,
    next_segment_id: u64,
    collection_uid: u64,
    segments: Vec<(u64, u32)>,
    files: FileTable,
    failures: Vec<FailedFile>,
}

/// Directory entry for one field inside a `seg_<id>.idx` file.
struct FieldDirEntry {
    domain_flags: u8,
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

fn segment_file_path(cache_dir: &Path, disk_id: u64) -> PathBuf {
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
        push_u32(body, narrow(tags.directory().len())?);
        for (name, posting) in tags.directory().names().iter().zip(tags.postings()) {
            push_u32(body, narrow(name.len())?);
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
        body.push(field.domain_flags);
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

fn serialize_segment(segment: &Segment) -> Result<Vec<u8>, Error> {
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
    push_u32(&mut body, narrow(custom_text.len())?);
    let text = segment
        .indexes
        .text_ref()
        .into_iter()
        .chain(custom_text.iter().map(Arc::as_ref));
    let presence: Vec<_> = fields.iter().map(encode_presence).collect();
    let field_dir_bytes =
        fields.len() * (2 + 5 * 4 + 8 * 2) + presence.iter().map(Vec::len).sum::<usize>();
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

fn encode_segment_rows(rows: &SegmentRows, has_tags: bool, out: &mut Vec<u8>) -> Result<(), Error> {
    match rows {
        SegmentRows::Owned(rows) => encode_row_catalog(rows, has_tags, out),
        SegmentRows::Mapped(rows) => {
            assert_eq!(rows.has_tags(), has_tags);
            out.extend_from_slice(rows.raw_section_bytes());
            Ok(())
        }
    }
}

fn encode_row_catalog(rows: &[Row], has_tags: bool, out: &mut Vec<u8>) -> Result<(), Error> {
    let length_offset = out.len();
    let mut id_bytes = 0u32;
    push_u32(out, 0);
    for row in rows {
        id_bytes = id_bytes
            .checked_add(narrow(row.id.len())?)
            .ok_or_else(|| Error::Storage("segment row IDs exceed u32".into()))?;
        push_u32(out, id_bytes);
    }
    out[length_offset..length_offset + 4].copy_from_slice(&id_bytes.to_le_bytes());
    out.reserve(id_bytes as usize + rows.len() * ROW_LOC_BYTES);
    for row in rows {
        out.extend_from_slice(row.id.as_bytes());
    }
    for row in rows {
        let file_id = u32::try_from(row.loc.file)
            .map_err(|_| Error::Storage("file ID exceeds u32".into()))?;
        push_u32(out, file_id);
        push_u64(out, row.loc.start);
        push_u64(out, row.loc.end);
    }
    if has_tags {
        let start = out.len();
        push_u32(out, 0);
        let mut total = 0u32;
        push_u32(out, 0);
        for row in rows {
            total = total
                .checked_add(narrow(row.tags.len())?)
                .ok_or_else(|| Error::Storage("too many segment tag references".into()))?;
            push_u32(out, total);
        }
        out[start..start + 4].copy_from_slice(&total.to_le_bytes());
        for row in rows {
            for &id in &row.tags {
                push_u32(out, id);
            }
        }
    }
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
        let domain_flags = cursor.read_u8()?;
        if flags > 127 || domain_flags > 63 {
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
fn open_mapped_segment(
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
    if cache_options.verify_segment_checksums
        && fnv1a_64(&raw[SEG_HEADER_BYTES..]) != stored_checksum
    {
        return Err(Error::Storage("segment checksum mismatch".into()));
    }
    let section = slice_segment_rows(
        &mut cursor,
        &backing,
        record_count,
        flags & SEG_FLAG_HAS_TAGS != 0,
    )?;
    let raw = if flags & SEG_FLAG_HAS_RAW_FALLBACK != 0 {
        let len = cursor.read_u32()? as usize;
        let mask = try_decode_slots(cursor.read_bytes(len)?, record_count)?;
        if mask.is_empty() {
            return Err(Error::Storage("empty raw fallback mask".into()));
        }
        Some(Arc::new(mask))
    } else {
        None
    };
    let targets = read_segment_targets(&mut cursor, flags)?;
    let tags = read_segment_tags(&mut cursor, flags, record_count)?;
    let rows = SegmentRows::Mapped(MappedRows::from_bytes(
        section,
        record_count,
        cache_options.verify_segment_checksums,
        file_count,
        tags.as_ref().map(|t| t.directory().len() as u32),
    )?);
    let custom_count = cursor.read_u32()? as usize;
    if custom_count != settings.fts_indexes.len() {
        return Err(Error::Storage("segment custom FTS count mismatch".into()));
    }
    let dirs = read_segment_directories(
        &mut cursor,
        record_count,
        field_count as usize,
        has_fts,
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
        disk_id,
        rows,
        indexes,
    }))
}

fn serialize_tombstones(tombstones: &Tombstones) -> Result<Vec<u8>, Error> {
    let segment_count = u32::try_from(tombstones.segment_count())
        .map_err(|_| Error::Storage("segment count exceeds u32".into()))?;
    let mut body = Vec::new();
    let mut removed: Vec<u32> = tombstones
        .removed_files()
        .iter()
        .map(|&id| u32::try_from(id).map_err(|_| Error::Storage("file ID exceeds u32".into())))
        .collect::<Result<Vec<_>, _>>()?;
    removed.sort_unstable();
    push_u32(&mut body, removed.len() as u32);
    for id in removed {
        push_u32(&mut body, id);
    }
    let mut slots_buf = Vec::new();
    let mut encoded = Vec::new();
    for mask in tombstones.per_segment() {
        if mask.is_empty() {
            push_u32(&mut body, 0);
            continue;
        }
        slots_buf.clear();
        slots_buf.extend(mask.iter());
        encoded.clear();
        encode_slots(&slots_buf, &mut encoded);
        push_u32(&mut body, encoded.len() as u32);
        body.extend_from_slice(&encoded);
    }
    let checksum = fnv1a_64(&body);
    let mut out = Vec::with_capacity(TOMB_HEADER_BYTES + body.len());
    out.extend_from_slice(TOMB_MAGIC);
    push_u32(&mut out, TOMB_FORMAT_VERSION);
    push_u32(&mut out, segment_count);
    push_u64(&mut out, checksum);
    assert_eq!(out.len(), TOMB_HEADER_BYTES);
    out.extend_from_slice(&body);
    Ok(out)
}

fn load_tombstones(
    path: &Path,
    segment_counts: &[u32],
    file_count: usize,
) -> Result<Tombstones, Error> {
    let bytes = fs::read(path)?;
    if bytes.len() < TOMB_HEADER_BYTES {
        return Err(Error::Storage("tombstones.bin shorter than header".into()));
    }
    let mut cursor = Cursor::new(&bytes, 0);
    if cursor.read_bytes(8)? != TOMB_MAGIC || cursor.read_u32()? != TOMB_FORMAT_VERSION {
        return Err(Error::Storage("invalid tombstones magic or version".into()));
    }
    let seg_count = cursor.read_u32()? as usize;
    let stored_checksum = cursor.read_u64()?;
    if seg_count != segment_counts.len() || fnv1a_64(&bytes[TOMB_HEADER_BYTES..]) != stored_checksum
    {
        return Err(Error::Storage(
            "tombstones count or checksum mismatch".into(),
        ));
    }
    let removed_len = cursor.read_u32()? as usize;
    let mut removed_files = HashSet::with_capacity(removed_len);
    for _ in 0..removed_len {
        let id = cursor.read_u32()? as usize;
        if id >= file_count {
            return Err(Error::Storage("removed file ID out of bounds".into()));
        }
        removed_files.insert(id);
    }
    let mut per_segment = Vec::with_capacity(seg_count);
    for &limit in segment_counts {
        let encoded_len = cursor.read_u32()? as usize;
        if encoded_len == 0 {
            per_segment.push(crate::storage::Slots::default());
        } else {
            let slice = cursor.read_bytes(encoded_len)?;
            per_segment.push(try_decode_slots(slice, limit)?);
        }
    }
    if cursor.remaining() != 0 {
        return Err(Error::Storage("trailing bytes in tombstones.bin".into()));
    }
    assert_eq!(per_segment.len(), segment_counts.len());
    Ok(Tombstones::from_persisted(per_segment, removed_files))
}

/// Section buffers for the fixed-width manifest catalog, in on-disk order.
#[derive(Default)]
struct CatalogWriter {
    files: Vec<u8>,
    paths: Vec<u8>,
    aux: Vec<u8>,
    path_index: Vec<(u64, u32)>,
    id_index: Vec<(u64, u32)>,
    order_files: Vec<u8>,
    order_bases: Vec<u8>,
    relative_parent: Option<(PathBuf, Vec<u8>)>,
    flags: u32,
}

fn narrow(n: usize) -> Result<u32, Error> {
    u32::try_from(n).map_err(|_| Error::Storage("manifest section exceeds u32".into()))
}

fn merge_sorted_pairs(
    base: impl Iterator<Item = (u64, u32)>,
    delta: &[(u64, u32)],
    out: &mut Vec<(u64, u32)>,
) {
    let mut di = 0;
    for b in base {
        while di < delta.len() && delta[di] < b {
            out.push(delta[di]);
            di += 1;
        }
        out.push(b);
    }
    out.extend_from_slice(&delta[di..]);
}

impl CatalogWriter {
    fn byte_len(&self) -> usize {
        self.files.len()
            + self.paths.len()
            + self.aux.len()
            + (self.path_index.len() + self.id_index.len()) * 12
            + self.order_files.len()
            + self.order_bases.len()
    }

    fn copy_matching_base(
        &mut self,
        catalog: &FileCatalog,
        base: &MappedCatalog,
        base_norm: &Path,
    ) -> Result<(), Error> {
        let table = &catalog.sources.files;
        self.files.extend_from_slice(base.raw_files_slice());
        self.paths.extend_from_slice(base.raw_paths_slice());
        self.aux.extend_from_slice(base.raw_aux_slice());
        for (id, version) in table.version_overrides() {
            let entry: &mut [u8; FILE_ENTRY_BYTES] = (&mut self.files
                [id * FILE_ENTRY_BYTES..(id + 1) * FILE_ENTRY_BYTES])
                .try_into()
                .unwrap();
            entry[1] &= !(FILE_FLAG_HAS_VERSION | FILE_FLAG_HAS_CREATED);
            entry[24..56].fill(0);
            encode_entry_version(entry, Some(version));
        }
        for id in base.failure_ids() {
            if catalog.tombstones.is_file_removed(id) {
                let status = &mut self.files[id * FILE_ENTRY_BYTES];
                if *status == FILE_STATUS_FAILED_RAW {
                    *status = FILE_STATUS_INDEXED;
                } else if *status == FILE_STATUS_FAILED {
                    *status = FILE_STATUS_UNPLACED;
                }
            }
        }
        let delta_start = self.path_index.len();
        for id in base.file_count()..table.len() {
            self.add_file(
                table,
                catalog.source_revision,
                catalog.tombstones.is_file_removed(id),
                id,
                base_norm,
            )?;
        }
        let mut delta_paths = self.path_index.split_off(delta_start);
        delta_paths.sort_unstable();
        self.path_index = Vec::with_capacity(base.file_count() + delta_paths.len());
        merge_sorted_pairs(
            base.path_index_entries()
                .filter(|&(_, id)| !catalog.tombstones.is_file_removed(id as usize)),
            &delta_paths,
            &mut self.path_index,
        );
        Ok(())
    }

    fn build_id_index(&mut self, catalog: &FileCatalog) -> Result<(), Error> {
        if let Some(base) = catalog.sources.files.base() {
            let base_rows = base.id_index_len();
            let mut delta = Vec::with_capacity(catalog.physical_len().saturating_sub(base_rows));
            for (chunk, range) in catalog.sources.chunks.iter().zip(&catalog.sources.ranges) {
                let seg_start = range.ordinals().start;
                if range.ordinals().end <= base_rows {
                    continue;
                }
                let start_slot = base_rows.saturating_sub(seg_start) as u32;
                for slot in start_slot..chunk.indexes.count {
                    let physical = seg_start + slot as usize;
                    delta.push((fnv1a_64(chunk.rows.id(slot).as_bytes()), narrow(physical)?));
                }
            }
            delta.sort_unstable();
            self.id_index = Vec::with_capacity(catalog.physical_len());
            merge_sorted_pairs(base.id_index_entries(), &delta, &mut self.id_index);
            if base.has_duplicate_ids() || catalog.has_duplicate_ids() {
                self.flags |= MANIFEST_FLAG_HAS_DUPLICATE_IDS;
            }
            return Ok(());
        }
        let mut physical = 0;
        self.id_index.reserve(catalog.physical_len());
        for chunk in &catalog.sources.chunks {
            for slot in 0..chunk.indexes.count {
                self.id_index
                    .push((fnv1a_64(chunk.rows.id(slot).as_bytes()), narrow(physical)?));
                physical += 1;
            }
        }
        self.id_index.sort_unstable();
        for group in self.id_index.chunk_by(|a, b| a.0 == b.0) {
            if group.len() > 1 {
                let mut seen = HashSet::new();
                if group
                    .iter()
                    .any(|&(_, n)| !seen.insert(catalog.row_id(n as usize)))
                {
                    self.flags |= MANIFEST_FLAG_HAS_DUPLICATE_IDS;
                    break;
                }
            }
        }
        Ok(())
    }

    fn add_path(
        &mut self,
        table: &FileTable,
        removed: bool,
        id: usize,
        base_norm: &Path,
    ) -> Result<(), Error> {
        let inline = table.is_inline(id);
        let start = self.paths.len();
        if let Some(raw) = table.raw_relative_path_if_matching_base(id, base_norm) {
            self.paths.extend_from_slice(raw);
        } else {
            let path = table.file_path(id);
            if inline {
                self.paths.extend_from_slice(path_as_bytes(&path)?);
            } else {
                self.append_relative_path(base_norm, &path)?;
            }
        }
        if !inline && !removed {
            self.path_index
                .push((fnv1a_64(&self.paths[start..]), narrow(id)?));
        }
        Ok(())
    }
    fn append_relative_path(&mut self, base_norm: &Path, path: &Path) -> Result<(), Error> {
        let parent = path.parent();
        let name = path.file_name().map(Path::new);
        if let (Some((previous, prefix)), Some(parent), Some(name)) =
            (&self.relative_parent, parent, name)
            && previous.as_os_str() == parent.as_os_str()
        {
            self.paths.extend_from_slice(prefix);
            self.paths.extend_from_slice(path_as_bytes(name)?);
            return Ok(());
        }
        let rel = super::relpath::relative_path_cow(base_norm, path)?;
        let bytes = path_as_bytes(&rel)?;
        self.paths.extend_from_slice(bytes);
        // An ancestor of the base can shorten to ".." instead of ending in its filename.
        if let (Some(parent), Some(name)) = (parent, name)
            && parent.is_absolute()
            && (parent == base_norm || !base_norm.starts_with(parent))
            && !super::relpath::needs_lexical_cleanup(parent)
            && let Some(prefix) = bytes.strip_suffix(path_as_bytes(name)?)
        {
            self.relative_parent = Some((parent.to_owned(), prefix.to_owned()));
        } else {
            self.relative_parent = None;
        }
        Ok(())
    }

    fn add_file(
        &mut self,
        table: &FileTable,
        revision: u64,
        removed: bool,
        id: usize,
        base_norm: &Path,
    ) -> Result<(), Error> {
        let inline = table.is_inline(id);
        self.add_path(table, removed, id, base_norm)?;
        let placement = table.placement(id, revision);
        let failed = !removed && table.failure(id, revision).is_some();
        let status = match (inline, failed, placement.is_some()) {
            (true, _, true) => FILE_STATUS_INLINE,
            (_, true, true) => FILE_STATUS_FAILED_RAW,
            (_, false, true) => FILE_STATUS_INDEXED,
            (_, true, false) => FILE_STATUS_FAILED,
            _ => FILE_STATUS_UNPLACED,
        };
        let mut entry = [0; FILE_ENTRY_BYTES];
        entry[0] = status;
        entry[4..8].copy_from_slice(&narrow(self.paths.len())?.to_le_bytes());
        if let Some(p) = placement {
            entry[1] |= FILE_FLAG_HAS_PLACEMENT;
            entry[8..16].copy_from_slice(&(p.first as u64).to_le_bytes());
            entry[16..20].copy_from_slice(&narrow(p.count)?.to_le_bytes());
            if !matches!(p.range_order, RangeOrderRef::Identity) {
                entry[1] |= FILE_FLAG_HAS_RANGE_ORDER;
                entry[20..24].copy_from_slice(&narrow(self.aux.len())?.to_le_bytes());
                for i in 0..p.count {
                    push_u32(&mut self.aux, narrow(p.range_order.get(i))?);
                }
            }
        }
        if let Some(bytes) = table.inline_bytes(id) {
            if entry[1] & FILE_FLAG_HAS_RANGE_ORDER == 0 {
                entry[20..24].copy_from_slice(&narrow(self.aux.len())?.to_le_bytes());
            }
            entry[1] |= FILE_FLAG_IS_INLINE;
            push_u32(&mut self.aux, narrow(bytes.len())?);
            self.aux.extend_from_slice(&bytes);
        }
        narrow(self.aux.len())?;
        encode_entry_version(&mut entry, table.version(id));
        if let Some(hash) = table.content_hash(id) {
            entry[1] |= FILE_FLAG_HAS_CONTENT_HASH;
            entry[56..64].copy_from_slice(&hash.to_le_bytes());
        }
        self.files.extend_from_slice(&entry);
        Ok(())
    }

    fn build(catalog: &FileCatalog, base_norm: &Path) -> Result<Self, Error> {
        let file_count = catalog.sources.files.len();
        let matching_base = catalog
            .sources
            .files
            .base()
            .filter(|b| b.base_norm() == base_norm);
        let path_cap = matching_base.map_or(file_count * 24, |b| {
            b.raw_paths_slice().len() + (file_count - b.file_count()) * 32
        });
        let mut writer = Self {
            files: Vec::with_capacity(file_count * FILE_ENTRY_BYTES),
            paths: Vec::with_capacity(path_cap),
            ..Self::default()
        };
        if let Some(base) = matching_base {
            writer.copy_matching_base(catalog, base, base_norm)?;
        } else {
            writer.path_index.reserve(file_count);
            for id in 0..file_count {
                writer.add_file(
                    &catalog.sources.files,
                    catalog.source_revision,
                    catalog.tombstones.is_file_removed(id),
                    id,
                    base_norm,
                )?;
            }
            writer.path_index.sort_unstable();
        }
        writer.build_id_index(catalog)?;
        writer.encode_order(catalog)?;
        Ok(writer)
    }
    fn encode_order(&mut self, catalog: &FileCatalog) -> Result<(), Error> {
        if let Some(base) = catalog.unchanged_base() {
            if base.is_monotonic() {
                self.flags |= MANIFEST_FLAG_IS_MONOTONIC;
            } else {
                self.order_files.reserve(base.order_files_len() * 4);
                self.order_bases.reserve(base.file_count() * 8);
                for k in 0..base.order_files_len() {
                    push_u32(&mut self.order_files, narrow(base.order_file(k))?);
                }
                for f in 0..base.file_count() {
                    push_u64(&mut self.order_bases, base.order_base(f) as u64);
                }
            }
            return Ok(());
        }
        self.encode_order_from(
            &catalog.sources.files,
            catalog.source_revision,
            catalog.order(),
            catalog.physical_len(),
        )
    }

    fn encode_order_from(
        &mut self,
        files: &FileTable,
        source_revision: u64,
        order: &super::catalog::FileOrder,
        physical_len: usize,
    ) -> Result<(), Error> {
        let mut placed = 0;
        let mut identity = order.is_monotonic;
        for &f in &order.files {
            let p = files.placement(f, source_revision).unwrap();
            identity &= p.count == 0 || p.first == order.bases[f];
            placed += p.count;
        }
        if identity && placed == physical_len {
            self.flags |= MANIFEST_FLAG_IS_MONOTONIC;
        } else {
            self.order_files.reserve(order.files.len() * 4);
            self.order_bases.reserve(order.bases.len() * 8);
            for &f in &order.files {
                push_u32(&mut self.order_files, narrow(f)?);
            }
            for &b in &order.bases {
                push_u64(&mut self.order_bases, b as u64);
            }
        }
        Ok(())
    }
    fn append(self, out: &mut Vec<u8>) {
        out.extend(self.files);
        out.extend(self.paths);
        out.extend(self.aux);
        for entries in [self.path_index, self.id_index] {
            for (hash, id) in entries {
                push_u64(out, hash);
                push_u32(out, id);
            }
        }
        out.extend(self.order_files);
        out.extend(self.order_bases);
    }
}

fn encode_entry_version(entry: &mut [u8; FILE_ENTRY_BYTES], version: Option<super::FileVersion>) {
    if let Some(v) = version {
        entry[1] |= FILE_FLAG_HAS_VERSION;
        entry[24..32].copy_from_slice(&v.len.to_le_bytes());
        let (secs, nanos) = encode_system_time(v.modified);
        entry[32..40].copy_from_slice(&secs.to_le_bytes());
        entry[40..44].copy_from_slice(&nanos.to_le_bytes());
        if let Some(created) = v.created {
            entry[1] |= FILE_FLAG_HAS_CREATED;
            let (secs, nanos) = encode_system_time(created);
            entry[44..48].copy_from_slice(&nanos.to_le_bytes());
            entry[48..56].copy_from_slice(&secs.to_le_bytes());
        }
    }
}

fn encode_failed_files_with_lookup(
    failures: &[FailedFile],
    base_norm: &Path,
    lookup: impl Fn(&Path) -> Option<usize>,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    assert!(base_norm.is_absolute());
    push_u32(out, failures.len() as u32);
    for f in failures {
        let id = lookup(&f.path).ok_or_else(|| Error::Storage("missing failure file".into()))?;
        push_u32(out, narrow(id)?);
        let rel = compute_relative_from_normalized(base_norm, &f.path)?;
        let path_raw = path_as_bytes(&rel)?;
        push_u32(out, path_raw.len() as u32);
        out.extend_from_slice(path_raw);
        encode_version(f.version, out);
        out.push(encode_failure_kind(f.kind));
        push_u32(out, f.message.len() as u32);
        out.extend_from_slice(f.message.as_bytes());
        match f.grams() {
            None => out.push(0),
            Some(grams) => {
                out.push(1);
                push_u32(out, grams.len() as u32);
                for &gram in grams {
                    match gram {
                        Gram::Adjacent(pair) => {
                            out.push(0);
                            push_u16(out, pair);
                        }
                        Gram::SkipOne(pair) => {
                            out.push(1);
                            push_u16(out, pair);
                        }
                    }
                }
            }
        }
    }
    assert!(out.len() >= 4);
    Ok(())
}

/// The manifest header identifies both core indexing policy and loader-defined event types.
struct ManifestSchema {
    flags: u32,
    hash: u64,
}

impl ManifestSchema {
    fn new<L: FileLoader>(loader: &L, settings: &Settings, ordered: bool, fallback: bool) -> Self {
        let flags = u32::from(ordered)
            | (u32::from(settings.auto_fts) << 1)
            | (u32::from(fallback) * MANIFEST_FLAG_INDEX_FAILED_RAW);
        Self {
            flags,
            hash: schema_hash(loader, settings, ordered, fallback),
        }
    }
}

fn serialize_manifest(
    loader_version: &str,
    schema: ManifestSchema,
    catalog: &FileCatalog,
    failures: &[FailedFile],
    saved_at: SystemTime,
    base_norm: &Path,
    relative_to_source_dir: bool,
) -> Result<Vec<u8>, Error> {
    let mut meta = Vec::new();
    push_u64(&mut meta, catalog.next_segment_id);
    push_u32(&mut meta, narrow(catalog.sources.chunks.len())?);
    for seg in &catalog.sources.chunks {
        push_u64(&mut meta, seg.disk_id);
        push_u32(&mut meta, seg.indexes.count);
    }
    encode_failed_files_with_lookup(failures, base_norm, |p| catalog.lookup_path(p), &mut meta)?;
    super::persist_codec::encode_settings_fields(&catalog.seen_paths, &mut meta)?;
    super::persist_codec::encode_seen_relations(&catalog.seen_relations, &mut meta)?;
    super::persist_codec::encode_str(loader_version, &mut meta)?;
    let writer = CatalogWriter::build(catalog, base_norm)?;
    assemble_manifest_bytes(
        ManifestHeaderInputs {
            schema,
            saved_at,
            relative_to_source_dir,
            file_count: catalog.sources.files.len(),
            collection_uid: catalog.collection_uid,
            revision: catalog.revision,
        },
        meta,
        writer,
    )
}

/// Identity and layout metadata shared by heap and streaming manifest writers.
struct ManifestHeaderInputs {
    schema: ManifestSchema,
    saved_at: SystemTime,
    relative_to_source_dir: bool,
    file_count: usize,
    collection_uid: u64,
    revision: u64,
}

fn assemble_manifest_bytes(
    inputs: ManifestHeaderInputs,
    meta: Vec<u8>,
    writer: CatalogWriter,
) -> Result<Vec<u8>, Error> {
    let ManifestHeaderInputs {
        schema,
        saved_at,
        relative_to_source_dir,
        file_count,
        collection_uid,
        revision,
    } = inputs;
    let flags = schema.flags
        | writer.flags
        | if relative_to_source_dir {
            MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR
        } else {
            0
        };
    let (secs, nanos) = encode_system_time(saved_at);
    let offset = (MANIFEST_HEADER_BYTES + meta.len()).next_multiple_of(8);
    let mut out = Vec::with_capacity(offset + writer.byte_len());
    out.extend_from_slice(MANIFEST_MAGIC);
    push_u32(&mut out, MANIFEST_FORMAT_VERSION);
    push_u32(&mut out, flags);
    push_u64(&mut out, schema.hash);
    push_i64(&mut out, secs);
    push_u32(&mut out, nanos);
    push_u32(&mut out, narrow(file_count)?);
    push_u64(&mut out, fnv1a_64(&meta));
    push_u64(&mut out, 0);
    for len in [
        MANIFEST_HEADER_BYTES,
        meta.len(),
        offset,
        writer.paths.len(),
        writer.aux.len(),
    ] {
        push_u64(&mut out, len as u64);
    }
    for count in [
        writer.path_index.len(),
        writer.id_index.len(),
        writer.order_files.len() / 4,
        writer.order_bases.len() / 8,
    ] {
        push_u32(&mut out, narrow(count)?);
    }
    push_u64(&mut out, collection_uid);
    push_u64(&mut out, revision);
    assert_eq!(out.len(), MANIFEST_HEADER_BYTES);
    out.extend(meta);
    out.resize(offset, 0);
    writer.append(&mut out);
    let checksum = fnv1a_64(&out[offset..]);
    out[48..56].copy_from_slice(&checksum.to_le_bytes());
    Ok(out)
}

fn decode_failed_files(
    file_count: usize,
    map: &mut HashMap<usize, FailedFile>,
    cursor: &mut Cursor<'_>,
    base_norm: &Path,
) -> Result<Vec<FailedFile>, Error> {
    assert!(base_norm.is_absolute());
    let count = cursor.read_u32()? as usize;
    if count > file_count || count > cursor.remaining() / 15 {
        return Err(Error::Storage("invalid failure count".into()));
    }
    let mut failures = Vec::with_capacity(count);
    for _ in 0..count {
        let id = cursor.read_u32()? as usize;
        if id >= file_count || map.contains_key(&id) {
            return Err(Error::Storage("invalid failure file ID".into()));
        }
        let path_len = cursor.read_u32()? as usize;
        let raw_path = cursor.read_bytes(path_len)?;
        let path = resolve_relative_from_normalized(base_norm, bytes_to_path(raw_path)?);
        let version = decode_version(cursor)?;
        let kind = decode_failure_kind(cursor.read_u8()?)?;
        let message: Arc<str> = cursor.read_str()?.into();
        let grams = match cursor.read_u8()? {
            0 => None,
            1 => {
                let gram_count = cursor.read_u32()? as usize;
                if gram_count > cursor.remaining() / 3 {
                    return Err(Error::Storage("truncated failure grams".into()));
                }
                let mut list = Vec::with_capacity(gram_count);
                for _ in 0..gram_count {
                    let tag = cursor.read_u8()?;
                    let pair = cursor.read_u16()?;
                    list.push(match tag {
                        0 => Gram::Adjacent(pair),
                        1 => Gram::SkipOne(pair),
                        _ => return Err(Error::Storage("invalid Gram tag in manifest".into())),
                    });
                }
                Some(Arc::from(list))
            }
            _ => return Err(Error::Storage("invalid grams flag in manifest".into())),
        };
        failures.push(FailedFile::from_persisted(
            path, version, kind, message, grams,
        ));
        map.insert(id, failures.last().unwrap().clone());
    }
    assert_eq!(failures.len(), count);
    Ok(failures)
}

fn corrupt(error: Error) -> OpenError {
    OpenError::CorruptCache(error.to_string())
}

fn load_manifest_backing(path: &Path, use_mmap: bool) -> Result<FlatBytes, OpenError> {
    let mut file = File::open(path).map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            OpenError::MissingCache
        } else {
            OpenError::Io(e.to_string())
        }
    })?;
    let len = file
        .metadata()
        .map_err(|e| OpenError::Io(e.to_string()))?
        .len();
    if len < 12 {
        return Err(OpenError::CorruptCache("truncated manifest".into()));
    }
    if use_mmap {
        // SAFETY: manifest.bin is published by atomic rename and the mapped inode stays immutable.
        let map = Arc::new(
            unsafe { memmap2::MmapOptions::new().map(&file) }
                .map_err(|e| OpenError::Io(e.to_string()))?,
        );
        Ok(FlatBytes::Mapped {
            range: 0..map.len(),
            map,
        })
    } else {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|e| OpenError::Io(e.to_string()))?;
        Ok(FlatBytes::Owned(bytes.into()))
    }
}

fn validate_manifest_header(
    schema: ManifestSchema,
    raw: &[u8],
    relative: bool,
) -> Result<SystemTime, OpenError> {
    if raw.get(..8) != Some(MANIFEST_MAGIC) {
        return Err(OpenError::CorruptCache("invalid manifest magic".into()));
    }
    if word(raw, 8) != MANIFEST_FORMAT_VERSION {
        return Err(OpenError::IncompatibleVersion);
    }
    if raw.len() < MANIFEST_HEADER_BYTES {
        return Err(OpenError::CorruptCache("truncated manifest header".into()));
    }
    let flags = word(raw, 12);
    if flags & !MANIFEST_KNOWN_FLAG_MASK != 0
        || (flags & MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR != 0) != relative
        || wide(raw, 112) == 0
    {
        return Err(OpenError::CorruptCache(
            "invalid manifest flags or lineage".into(),
        ));
    }
    if flags & MANIFEST_SCHEMA_FLAG_MASK != schema.flags || wide(raw, 16) != schema.hash {
        return Err(OpenError::SchemaChanged);
    }
    decode_system_time(wide(raw, 24) as i64, word(raw, 32)).map_err(corrupt)
}

fn meta_end(header: &[u8]) -> Option<usize> {
    if wide(header, 56) != MANIFEST_HEADER_BYTES as u64 {
        return None;
    }
    let end = MANIFEST_HEADER_BYTES.checked_add(usize::try_from(wide(header, 64)).ok()?)?;
    (end.checked_next_multiple_of(8)? as u64 == wide(header, 72)).then_some(end)
}

fn parse_manifest(
    expected_version: &str,
    schema: ManifestSchema,
    path: &Path,
    base_norm: &Path,
    relative: bool,
    options: CacheOptions,
) -> Result<ParsedManifest, OpenError> {
    let backing = load_manifest_backing(path, options.use_mmap)?;
    let raw = backing.as_slice();
    let saved_at = validate_manifest_header(schema, raw, relative)?;
    let end = meta_end(raw)
        .filter(|&n| n <= raw.len())
        .ok_or_else(|| OpenError::CorruptCache("invalid meta offsets".into()))?;
    let meta = &raw[MANIFEST_HEADER_BYTES..end];
    if fnv1a_64(meta) != wide(raw, 40) {
        return Err(OpenError::CorruptCache(
            "manifest metadata checksum mismatch".into(),
        ));
    }
    let mut cursor = Cursor::new(meta, 0);
    let next_segment_id = cursor.read_u64().map_err(corrupt)?;
    let segments = read_manifest_segments(&mut cursor, next_segment_id).map_err(corrupt)?;
    let total: u64 = segments.iter().map(|&(_, count)| u64::from(count)).sum();
    if total != u64::from(word(raw, 100)) {
        return Err(OpenError::CorruptCache(
            "manifest row count mismatch".into(),
        ));
    }
    let mut failure_map = HashMap::new();
    let failures = decode_failed_files(
        word(raw, 36) as usize,
        &mut failure_map,
        &mut cursor,
        base_norm,
    )
    .map_err(corrupt)?;
    let seen_paths = super::persist_codec::decode_settings_fields(&mut cursor)
        .map_err(corrupt)?
        .into();
    let seen_relations = super::persist_codec::decode_seen_relations(&mut cursor)
        .map_err(corrupt)?
        .into();
    if cursor.read_str().map_err(corrupt)? != expected_version {
        return Err(OpenError::SchemaChanged);
    }
    if cursor.remaining() != 0 {
        return Err(OpenError::CorruptCache("trailing manifest metadata".into()));
    }
    let collection_uid = wide(raw, 112);
    let revision = wide(raw, 120);
    if options.verify_segment_checksums {
        verify_catalog_checksum(raw, end)?;
    }
    let base = MappedCatalog::new(backing, base_norm.into(), failure_map).map_err(corrupt)?;
    if options.verify_segment_checksums {
        base.validate_strict(total as usize).map_err(corrupt)?;
    }
    Ok(ParsedManifest {
        seen_paths,
        seen_relations,
        saved_at,
        revision,
        next_segment_id,
        collection_uid,
        segments,
        failures,
        files: FileTable::from_mapped(Arc::new(base)),
    })
}

fn verify_catalog_checksum(raw: &[u8], end: usize) -> Result<(), OpenError> {
    let section = raw
        .get(end.next_multiple_of(8)..)
        .ok_or_else(|| OpenError::CorruptCache("truncated catalog".into()))?;
    if fnv1a_64(section) != wide(raw, 48) {
        return Err(OpenError::CorruptCache(
            "manifest catalog checksum mismatch".into(),
        ));
    }
    Ok(())
}

fn read_manifest_segments(cursor: &mut Cursor<'_>, next_id: u64) -> Result<Vec<(u64, u32)>, Error> {
    let count = cursor.read_u32()? as usize;
    if count > cursor.remaining() / 12 {
        return Err(Error::Storage("truncated manifest segment table".into()));
    }
    let mut segments = Vec::with_capacity(count);
    for _ in 0..count {
        let id = cursor.read_u64()?;
        let rows = cursor.read_u32()?;
        if id == 0 || id >= next_id || rows == 0 {
            return Err(Error::Storage("invalid manifest segment".into()));
        }
        segments.push((id, rows));
    }
    Ok(segments)
}

fn read_existing_collection_uid(path: &Path) -> Option<u64> {
    let mut file = File::open(path).ok()?;
    let mut header = [0; MANIFEST_HEADER_BYTES];
    file.read_exact(&mut header).ok()?;
    if &header[..8] != MANIFEST_MAGIC || word(&header, 8) != MANIFEST_FORMAT_VERSION {
        return None;
    }
    let end = meta_end(&header)?;
    if end as u64 > file.metadata().ok()?.len() {
        return None;
    }
    let mut meta = vec![0; end - MANIFEST_HEADER_BYTES];
    file.read_exact(&mut meta).ok()?;
    let uid = wide(&header, 112);
    (fnv1a_64(&meta) == wide(&header, 40) && uid != 0).then_some(uid)
}

/// Scan `cache_dir` for existing `seg_<id>.idx` files and return the highest ID (`0` if none
/// or if `cache_dir` does not exist yet).
fn max_existing_segment_id(cache_dir: &Path) -> Result<u64, Error> {
    let entries = match fs::read_dir(cache_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err.into()),
    };
    let mut max_id = 0u64;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(name) = name.to_str()
            && let Some(rest) = name.strip_prefix("seg_")
            && let Some(stem) = rest.strip_suffix(".idx")
            && let Ok(id) = stem.parse::<u64>()
        {
            max_id = max_id.max(id);
        }
    }
    Ok(max_id)
}

/// Compact metadata retained in RAM after a sealed segment is spilled to disk.
pub(super) struct SpilledSegment {
    pub(super) disk_id: u64,
    pub(super) count: u32,
    /// `fnv1a_64(row.id.as_bytes())` per slot (`0..count`), computed before dropping `rows`.
    pub(super) row_hashes: Vec<u64>,
}

/// Thread-safe worker sink writing sealed segments into a private staging directory.
/// Automatically deletes `stage_dir` on drop unless [`Self::mark_promoted`] was called.
pub(super) struct SegmentSpillSink {
    stage_dir: PathBuf,
    next_disk_id: std::sync::atomic::AtomicU64,
    promoted: std::sync::atomic::AtomicBool,
}

/// Staged collection cache ready for two-phase promotion into `cache_dir`.
/// Automatically cleans up its staging directory on drop unless promoted.
pub(super) struct StagedCollectionCache {
    pub(super) cache_dir: PathBuf,
    pub(super) created_cache_dir: bool,
    writer: Option<File>,
    pub(super) sink: Arc<SegmentSpillSink>,
    pub(super) segment_ids: Vec<u64>,
}

impl SegmentSpillSink {
    /// Discard a provisional segment when its source file fails validation.
    pub(super) fn discard_spilled(&self, disk_id: u64) {
        let _ = fs::remove_file(segment_file_path(&self.stage_dir, disk_id));
    }

    pub(super) fn new(cache_dir: &Path, collection_uid: u64) -> Result<Self, Error> {
        assert_ne!(collection_uid, 0);
        let first = max_existing_segment_id(cache_dir)?
            .checked_add(1)
            .ok_or_else(|| Error::Storage("segment ID overflow".into()))?;
        let stage_dir = cache_dir.join(format!(".build-{collection_uid:016x}"));
        if stage_dir.exists() {
            fs::remove_dir_all(&stage_dir)?;
        }
        fs::create_dir(&stage_dir)?;
        Ok(Self {
            stage_dir,
            next_disk_id: first.into(),
            promoted: false.into(),
        })
    }

    pub(super) fn spill_segment(&self, segment: &Segment) -> Result<SpilledSegment, Error> {
        use std::sync::atomic::Ordering;
        let count = segment.indexes.count;
        assert_eq!(segment.rows.len(), count as usize);
        let disk_id = self
            .next_disk_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| Error::Storage("segment ID overflow".into()))?;
        let row_hashes = (0..count)
            .map(|slot| fnv1a_64(segment.rows.id(slot).as_bytes()))
            .collect();
        write_staged_file(
            &segment_file_path(&self.stage_dir, disk_id),
            &serialize_segment(segment)?,
        )?;
        Ok(SpilledSegment {
            disk_id,
            count,
            row_hashes,
        })
    }

    pub(super) fn next_segment_id(&self) -> u64 {
        self.next_disk_id.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn stage_dir(&self) -> &Path {
        &self.stage_dir
    }

    pub(super) fn mark_promoted(&self) {
        self.promoted
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

impl Drop for SegmentSpillSink {
    fn drop(&mut self) {
        if !self.promoted.load(std::sync::atomic::Ordering::Acquire) {
            let _ = fs::remove_dir_all(&self.stage_dir);
        }
    }
}

impl Drop for StagedCollectionCache {
    fn drop(&mut self) {
        if !self
            .sink
            .promoted
            .load(std::sync::atomic::Ordering::Acquire)
        {
            let _ = fs::remove_dir_all(self.sink.stage_dir());
            self.writer.take();
            if self.created_cache_dir {
                let _ = fs::remove_dir(&self.cache_dir);
            }
        }
    }
}
fn write_staged_file(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    use std::io::Write;
    let mut file = File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn open_segment_rows_only(
    path: &Path,
    expected_count: u32,
) -> Result<super::mapped_catalog::MappedRows, Error> {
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
    super::mapped_catalog::MappedRows::from_bytes(
        FlatBytes::Owned(buf.into()),
        expected_count,
        false,
        usize::MAX,
        None,
    )
}

fn detect_spilled_duplicate_ids(
    id_index: &[(u64, u32)],
    segments: &[(u64, u32)],
    ranges: &[segmentation::SegmentRange],
    stage_dir: &Path,
) -> Result<bool, Error> {
    let mut cache: std::collections::HashMap<usize, super::mapped_catalog::MappedRows> =
        std::collections::HashMap::new();
    for group in id_index.chunk_by(|a, b| a.0 == b.0) {
        if group.len() <= 1 {
            continue;
        }
        let mut seen: HashSet<String> = HashSet::with_capacity(group.len());
        for &(_, physical) in group {
            let phys = physical as usize;
            let seg_idx = ranges.partition_point(|r| r.ordinals().end <= phys);
            let slot = (phys - ranges[seg_idx].ordinals().start) as u32;
            let rows = match cache.entry(seg_idx) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    let (disk_id, count) = segments[seg_idx];
                    let path = segment_file_path(stage_dir, disk_id);
                    e.insert(open_segment_rows_only(&path, count)?)
                }
            };
            if !seen.insert(rows.id(slot).to_owned()) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Build state required to write a staged manifest after the workers have stopped.
struct SpilledManifestInputs<'a> {
    loader_version: &'a str,
    header: ManifestHeaderInputs,
    base_norm: &'a Path,
    state: super::live::State,
    seen: &'a crate::storage::paths::SeenPathTrie,
    routes_paths: Arc<RwLock<Routes>>,
    id_index: Vec<(u64, u32)>,
    has_duplicate_ids: bool,
}

impl StagedCollectionCache {
    fn write_staged_manifest(
        sink: &SegmentSpillSink,
        inputs: SpilledManifestInputs<'_>,
    ) -> Result<(), Error> {
        let SpilledManifestInputs {
            loader_version,
            header,
            base_norm,
            state,
            seen,
            routes_paths,
            id_index,
            has_duplicate_ids,
        } = inputs;
        let segments = &state.spilled_segments;
        let tombstones = serialize_tombstones(&Tombstones::new(segments.len()))?;
        write_staged_file(&sink.stage_dir().join("tombstones.bin"), &tombstones)?;
        let mut meta = Vec::new();
        push_u64(&mut meta, sink.next_segment_id());
        push_u32(&mut meta, narrow(segments.len())?);
        for &(disk_id, count) in segments {
            push_u64(&mut meta, disk_id);
            push_u32(&mut meta, count);
        }
        {
            let routes = routes_paths.read().unwrap();
            encode_failed_files_with_lookup(
                &state.failures,
                base_norm,
                |p| {
                    routes.paths.get(p).copied().or_else(|| {
                        super::relpath::needs_lexical_cleanup(p)
                            .then(|| super::relpath::normalize_lexical(p))
                            .and_then(|path| routes.paths.get(path.as_path()).copied())
                    })
                },
                &mut meta,
            )?;
        }
        drop(routes_paths);
        super::persist_codec::encode_settings_fields(&seen.to_paths(), &mut meta)?;
        super::persist_codec::encode_seen_relations(&seen.to_relations(), &mut meta)?;
        super::persist_codec::encode_str(loader_version, &mut meta)?;
        let mut writer = CatalogWriter {
            files: Vec::with_capacity(state.files.len() * FILE_ENTRY_BYTES),
            path_index: Vec::with_capacity(state.files.len()),
            paths: Vec::with_capacity(state.files.len() * 32),
            flags: if has_duplicate_ids {
                MANIFEST_FLAG_HAS_DUPLICATE_IDS
            } else {
                0
            },
            id_index,
            ..CatalogWriter::default()
        };
        for file in 0..state.files.len() {
            writer.add_file(&state.files, state.revision, false, file, base_norm)?;
        }
        writer.path_index.sort_unstable();
        let order = state
            .final_bases
            .as_deref()
            .expect("completed build has order");
        writer.encode_order_from(&state.files, state.revision, order, writer.id_index.len())?;
        // Release source pages and absolute paths before allocating the final manifest.
        drop(state);
        let bytes = assemble_manifest_bytes(header, meta, writer)?;
        write_staged_file(&sink.stage_dir().join("manifest.bin"), &bytes)?;
        sync_dir(sink.stage_dir())
    }
}

impl StagedCollectionCache {
    pub(super) fn promote_segments(&self) -> Result<(), Error> {
        for &id in &self.segment_ids {
            let from = segment_file_path(self.sink.stage_dir(), id);
            let to = segment_file_path(&self.cache_dir, id);
            fs::rename(from, to)?;
        }
        sync_dir(&self.cache_dir)
    }

    pub(super) fn promote_metadata_and_cleanup(&self) -> Result<(), Error> {
        for name in ["tombstones.bin", "manifest.bin"] {
            fs::rename(self.sink.stage_dir().join(name), self.cache_dir.join(name))?;
        }
        sync_dir(&self.cache_dir)?;
        fs::remove_dir(self.sink.stage_dir())?;
        self.sink.mark_promoted();
        let live_ids = self.segment_ids.iter().copied().collect();
        cleanup_orphaned_segments(&self.cache_dir, &live_ids)
    }
}

fn cleanup_orphaned_segments(cache_dir: &Path, live_ids: &HashSet<u64>) -> Result<(), Error> {
    for entry in fs::read_dir(cache_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(".build-") && entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            let _ = fs::remove_dir_all(entry.path());
            continue;
        }
        if name.ends_with(".tmp") {
            let _ = fs::remove_file(entry.path());
            continue;
        }
        if let Some(rest) = name.strip_prefix("seg_")
            && let Some(stem) = rest.strip_suffix(".idx")
            && let Ok(id) = stem.parse::<u64>()
            && !live_ids.contains(&id)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
    assert!(cache_dir.is_dir());
    Ok(())
}

/// Opened segment chunks, ranges, populated ID/path routes, and precomputed file order.
struct MappedSegments {
    chunks: Vec<Arc<Segment>>,
    ranges: Vec<segmentation::SegmentRange>,
}

fn open_segments_parallel(
    segments: &[(u64, u32)],
    settings: &Settings,
    file_count: usize,
    cache_dir: &Path,
    cache_options: CacheOptions,
) -> Result<Vec<Arc<Segment>>, OpenError> {
    if segments.len() <= 4 {
        return segments
            .iter()
            .map(|&(disk_id, count)| {
                let seg_path = segment_file_path(cache_dir, disk_id);
                open_mapped_segment(
                    &seg_path,
                    disk_id,
                    count,
                    settings,
                    file_count,
                    cache_options,
                )
                .map_err(|e| OpenError::CorruptCache(e.to_string()))
            })
            .collect();
    }
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(segments.len())
        .min(16);
    let chunk_size = segments.len().div_ceil(workers).max(1);
    assert!(chunk_size > 0);
    let parts = std::thread::scope(|scope| {
        let handles: Vec<_> = segments
            .chunks(chunk_size)
            .map(|slice| {
                scope.spawn(move || {
                    slice
                        .iter()
                        .map(|&(disk_id, count)| {
                            let seg_path = segment_file_path(cache_dir, disk_id);
                            open_mapped_segment(
                                &seg_path,
                                disk_id,
                                count,
                                settings,
                                file_count,
                                cache_options,
                            )
                            .map_err(|e| OpenError::CorruptCache(e.to_string()))
                        })
                        .collect::<Result<Vec<_>, _>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("segment open worker panicked"))
            .collect::<Result<Vec<_>, _>>()
    })?;
    let mut out = Vec::with_capacity(segments.len());
    for part in parts {
        out.extend(part);
    }
    assert_eq!(out.len(), segments.len());
    Ok(out)
}

fn map_manifest_segments(
    manifest: &ParsedManifest,
    settings: &Settings,
    cache_dir: &Path,
    cache_options: CacheOptions,
) -> Result<MappedSegments, OpenError> {
    let chunks = open_segments_parallel(
        &manifest.segments,
        settings,
        manifest.files.len(),
        cache_dir,
        cache_options,
    )?;
    let mut ranges = Vec::with_capacity(chunks.len());
    for chunk in &chunks {
        segmentation::append(&mut ranges, chunk.indexes.count).map_err(corrupt)?;
    }
    Ok(MappedSegments { chunks, ranges })
}

fn assemble_opened_collection<L: FileLoader>(
    loader: Arc<L>,
    settings: &Settings,
    options: BuildOptions,
    path_order: bool,
    manifest: ParsedManifest,
    tombstones: Tombstones,
    mapped: MappedSegments,
) -> FileCollection<L> {
    let indexes = SegmentIndexes::assemble(
        settings.clone(),
        mapped.chunks.iter().map(|s| s.indexes.clone()).collect(),
        None,
    );
    let segments = mapped.ranges.clone();
    assert_eq!(segments.len(), tombstones.segment_count());
    assert_ne!(manifest.collection_uid, 0);
    FileCollection {
        name: None,
        path_root: None,
        loader,
        settings: settings.clone(),
        options,
        indexes,
        segments,
        workers: options.workers(usize::MAX).max(1),
        state: BuildState::Complete,
        failures: manifest.failures,
        catalog: Arc::new(FileCatalog {
            seen_paths: manifest.seen_paths,
            seen_relations: manifest.seen_relations,
            has_duplicate_ids: manifest.files.base().unwrap().has_duplicate_ids(),
            sources: Sources::new(manifest.files, mapped.chunks, mapped.ranges, false),
            routes: Arc::new(RwLock::new(Routes::default())),
            revision: manifest.revision,
            source_revision: manifest.revision,
            next_segment_id: manifest.next_segment_id,
            collection_uid: manifest.collection_uid,
            saved_at: Some(manifest.saved_at),
            path_order,
            bases: OnceLock::new(),
            tombstones,
        }),
    }
}

fn open_staged_cache(
    cache_dir: &Path,
    collection_uid: u64,
) -> Result<StagedCollectionCache, Error> {
    let created_cache_dir = !cache_dir.exists();
    fs::create_dir_all(cache_dir)?;
    let cleanup_dir = || {
        if created_cache_dir {
            let _ = fs::remove_dir(cache_dir);
        }
    };
    let writer = super::persist_codec::cache_writer(cache_dir).inspect_err(|_| cleanup_dir())?;
    let sink = match SegmentSpillSink::new(cache_dir, collection_uid) {
        Ok(sink) => Arc::new(sink),
        Err(error) => {
            drop(writer);
            cleanup_dir();
            return Err(error);
        }
    };
    Ok(StagedCollectionCache {
        cache_dir: cache_dir.to_owned(),
        created_cache_dir,
        writer: Some(writer),
        sink,
        segment_ids: Vec::new(),
    })
}

pub(super) async fn stage_collection_to_cache<L: FileLoader>(
    loader: Arc<L>,
    settings: Settings,
    options: BuildOptions,
    cache_dir: &Path,
    base_dir: &Path,
    relative_to_source_dir: bool,
    cancel: &crate::CancelToken,
) -> Result<StagedCollectionCache, Error> {
    cancel.check()?;
    if cache_dir.as_os_str().is_empty() {
        return Err(Error::Storage("empty cache directory".into()));
    }
    crate::collection::validate_settings(&settings)?;
    loader.validate_custom_fts(&settings.fts_indexes)?;
    let limits = (
        options.resolve_segment_records()?,
        options.resolve_segment_bytes()?,
    );
    let base_norm = normalize_absolute(base_dir)?;
    let collection_uid = super::live::next_collection_uid();
    let mut staged = open_staged_cache(cache_dir, collection_uid)?;
    let schema = ManifestSchema::new(
        &*loader,
        &settings,
        loader.path_order(),
        options.index_failed_as_raw_text,
    );
    let publisher = Arc::new(super::live::Publisher::new_spilled(
        settings,
        options,
        loader.path_order(),
        collection_uid,
        staged.sink.clone(),
        cancel.clone(),
    ));
    if let Err(error) = super::build::run(loader, publisher.clone(), limits).await {
        publisher.end(if error == Error::Cancelled {
            BuildState::Cancelled
        } else {
            BuildState::Failed(error.clone())
        });
        return Err(error);
    }
    cancel.check()?;
    publisher.end(BuildState::Complete);
    finish_staged_collection(
        publisher,
        &mut staged,
        schema,
        &base_norm,
        relative_to_source_dir,
        cancel,
    )?;
    Ok(staged)
}

fn finish_staged_collection(
    publisher: Arc<super::live::Publisher>,
    staged: &mut StagedCollectionCache,
    schema: ManifestSchema,
    base_norm: &Path,
    relative_to_source_dir: bool,
    cancel: &crate::CancelToken,
) -> Result<(), Error> {
    let publisher = Arc::try_unwrap(publisher).ok().expect("workers joined");
    let mut state = publisher.state.into_inner().unwrap();
    let seen = publisher.seen.into_inner().unwrap();
    let mut id_index = std::mem::take(&mut state.spilled_id_index);
    id_index.sort_unstable();
    cancel.check()?;
    let has_duplicate_ids = detect_spilled_duplicate_ids(
        &id_index,
        &state.spilled_segments,
        &state.ranges,
        staged.sink.stage_dir(),
    )?;
    staged.segment_ids = state.spilled_segments.iter().map(|&(id, _)| id).collect();
    let header = ManifestHeaderInputs {
        schema,
        saved_at: state.completed_at.unwrap(),
        relative_to_source_dir,
        file_count: state.files.len(),
        collection_uid: state.collection_uid,
        revision: state.revision,
    };
    StagedCollectionCache::write_staged_manifest(
        &staged.sink,
        SpilledManifestInputs {
            loader_version: &publisher.settings.loader_version,
            header,
            base_norm,
            state,
            seen: &seen,
            routes_paths: publisher.routes,
            id_index,
            has_duplicate_ids,
        },
    )?;
    Ok(())
}

impl<L: FileLoader> FileCollection<L> {
    /// Build a collection while streaming each sealed segment directly to `cache_dir`, then
    /// reopen it via zero-copy `mmap` (`CacheOptions`). Preexisting cache files in `cache_dir`
    /// remain untouched on staging failure or cancellation before promotion.
    pub async fn build_to_cache(
        loader: L,
        settings: Settings,
        options: BuildOptions,
        cache_dir: impl AsRef<Path>,
        cache_options: CacheOptions,
        cancel: &crate::CancelToken,
    ) -> Result<Self, Error> {
        let dir = cache_dir.as_ref();
        let loader = Arc::new(loader);
        let staged = stage_collection_to_cache(
            loader.clone(),
            settings.clone(),
            options,
            dir,
            dir,
            false,
            cancel,
        )
        .await?;
        cancel.check()?;
        staged.promote_segments()?;
        staged.promote_metadata_and_cleanup()?;
        let reopened =
            open_collection_with_base(loader, &settings, options, dir, dir, false, cache_options)
                .map_err(|e| Error::Storage(e.to_string()));
        drop(staged);
        reopened
    }
}

pub(super) fn open_collection_with_base<L: FileLoader>(
    loader: Arc<L>,
    settings: &Settings,
    options: BuildOptions,
    cache_dir: &Path,
    base_dir: &Path,
    relative_to_source_dir: bool,
    cache_options: CacheOptions,
) -> Result<FileCollection<L>, OpenError> {
    crate::collection::validate_settings(settings)
        .map_err(|e| OpenError::InvalidSettings(e.to_string()))?;
    loader
        .validate_custom_fts(&settings.fts_indexes)
        .map_err(|_| OpenError::SchemaChanged)?;
    options
        .resolve_segment_records()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    options
        .resolve_segment_bytes()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    let base_norm = normalize_absolute(base_dir).map_err(|e| OpenError::Io(e.to_string()))?;
    let path_order = loader.path_order();
    let manifest = parse_manifest(
        &settings.loader_version,
        ManifestSchema::new(
            loader.as_ref(),
            settings,
            path_order,
            options.index_failed_as_raw_text,
        ),
        &cache_dir.join("manifest.bin"),
        &base_norm,
        relative_to_source_dir,
        cache_options,
    )?;
    let segment_counts: Vec<u32> = manifest.segments.iter().map(|&(_, c)| c).collect();
    let tombstones = load_tombstones(
        &cache_dir.join("tombstones.bin"),
        &segment_counts,
        manifest.files.len(),
    )
    .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    let mapped = map_manifest_segments(&manifest, settings, cache_dir, cache_options)?;
    Ok(assemble_opened_collection(
        loader, settings, options, path_order, manifest, tombstones, mapped,
    ))
}

impl<L: FileLoader> FileCollection<L> {
    pub(super) fn save_with_base(
        &self,
        cache_dir: &Path,
        base_dir: &Path,
        relative_to_source_dir: bool,
    ) -> Result<SystemTime, Error> {
        fs::create_dir_all(cache_dir)?;
        let _writer = super::persist_codec::cache_writer(cache_dir)?;
        let base_norm = normalize_absolute(base_dir)?;
        let existing_uid = read_existing_collection_uid(&cache_dir.join("manifest.bin"));
        let overwrite_segments = existing_uid != Some(self.catalog.collection_uid);
        let saved_at = SystemTime::now();
        let mut live_ids = HashSet::with_capacity(self.catalog.sources.chunks.len());
        let mut wrote_segment = false;
        for segment in &self.catalog.sources.chunks {
            assert!(segment.disk_id > 0);
            live_ids.insert(segment.disk_id);
            let path = segment_file_path(cache_dir, segment.disk_id);
            if overwrite_segments || !path.exists() {
                let bytes = serialize_segment(segment)?;
                write_atomic(&path, &bytes)?;
                wrote_segment = true;
            }
        }
        if wrote_segment {
            sync_dir(cache_dir)?;
        }
        let tomb_bytes = serialize_tombstones(&self.catalog.tombstones)?;
        write_atomic(&cache_dir.join("tombstones.bin"), &tomb_bytes)?;
        let manifest_bytes = serialize_manifest(
            &self.settings.loader_version,
            ManifestSchema::new(
                self.loader(),
                &self.settings,
                self.catalog.path_order,
                self.options.index_failed_as_raw_text,
            ),
            &self.catalog,
            &self.failures,
            saved_at,
            &base_norm,
            relative_to_source_dir,
        )?;
        write_atomic(&cache_dir.join("manifest.bin"), &manifest_bytes)?;
        sync_dir(cache_dir)?;
        cleanup_orphaned_segments(cache_dir, &live_ids)?;
        Ok(saved_at)
    }

    /// Persist any unsaved sealed segments, tombstones, and manifest into `cache_dir` with full
    /// `fsync` durability. Creates `cache_dir` if absent; existing immutable segments for the same
    /// collection lineage are reused without rewriting.
    pub fn save(&self, cache_dir: impl AsRef<Path>) -> Result<(), Error> {
        let dir = cache_dir.as_ref();
        assert!(!dir.as_os_str().is_empty());
        let _saved_at = self.save_with_base(dir, dir, false)?;
        assert!(dir.join("manifest.bin").exists());
        Ok(())
    }

    /// Synchronously open a persisted collection from `cache_dir` via zero-copy `mmap`, resolving
    /// stored relative paths against `cache_dir`. Returns an explicit [`OpenError`] on missing,
    /// incompatible, schema-mismatched, or corrupt caches without rebuilding.
    pub fn open(
        loader: L,
        settings: Settings,
        options: BuildOptions,
        cache_dir: impl AsRef<Path>,
        cache_options: CacheOptions,
    ) -> Result<Self, OpenError> {
        let dir = cache_dir.as_ref();
        if dir.as_os_str().is_empty() {
            return Err(OpenError::MissingCache);
        }
        open_collection_with_base(
            Arc::new(loader),
            &settings,
            options,
            dir,
            dir,
            false,
            cache_options,
        )
    }

    /// Active indexed schema for this collection.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Timestamp recorded when this collection was last saved, built, or refreshed.
    pub fn saved_at(&self) -> Option<SystemTime> {
        self.catalog.saved_at
    }

    /// Loader used to decode this collection and its persisted schema.
    pub fn loader(&self) -> &L {
        &self.loader
    }

    pub(super) fn path_order(&self) -> bool {
        self.catalog.path_order
    }
}
