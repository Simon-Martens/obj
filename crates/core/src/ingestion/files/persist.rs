//! On-disk segment persistence (`seg_<id>.idx`, `tombstones.bin`, `manifest.bin`) and zero-copy `mmap` open.
use std::{
    collections::HashSet,
    fmt,
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, RwLock},
    time::SystemTime,
};

use super::{
    BuildState, FailedFile, FileCatalog, FileCollection, FileLoader,
    catalog::{FileOrder, FileTable, Location, Placement, Routes, Row, Segment, Source, Sources},
    persist_codec::{
        Cursor, bytes_to_arc_path, bytes_to_path, decode_failure_kind, decode_system_time,
        decode_version, encode_failure_kind, encode_system_time, encode_version, fnv1a_64,
        path_as_bytes, push_i64, push_u16, push_u32, push_u64, schema_hash, sync_dir, write_atomic,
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
const SEG_FORMAT_VERSION: u32 = 7;
const SEG_FLAG_HAS_RELATION_TARGETS: u32 = 1 << 2;
const SEG_FLAG_HAS_RAW_FALLBACK: u32 = 1 << 1;
const MANIFEST_FORMAT_VERSION: u32 = 10;
const MANIFEST_FLAG_INDEX_FAILED_RAW: u32 = 1 << 3;
/// Header flag bit indicating paths are relative to the collection's `source_dir` (set by `FileIndex`).
const MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR: u32 = 1 << 2;

const SEG_HEADER_BYTES: usize = 32;
const TOMB_HEADER_BYTES: usize = 24;
const MANIFEST_HEADER_BYTES: usize = 48;

const FILE_STATUS_UNPLACED: u8 = 0;
const FILE_STATUS_INDEXED: u8 = 1;
const FILE_STATUS_FAILED: u8 = 2;
const FILE_STATUS_INLINE: u8 = 3;
const FILE_STATUS_FAILED_RAW: u8 = 4;

const _: () = {
    assert!(SEG_HEADER_BYTES == 32);
    assert!(TOMB_HEADER_BYTES == 24);
    assert!(MANIFEST_HEADER_BYTES == 48);
    assert!(TOMB_FORMAT_VERSION == 1);
    assert!(SEG_FORMAT_VERSION == 7);
    assert!(MANIFEST_FORMAT_VERSION == 10);
    assert!(MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR == 4);
};

/// Why opening a persisted index or collection failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OpenError {
    MissingCache,
    IncompatibleVersion,
    SchemaChanged,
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
    targets: Vec<crate::IndexTarget>,
    seen_paths: Arc<[crate::Path]>,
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
    channels: &crate::storage::bigram::PackedFtsChannels<'_>,
    blob_offset: &mut u64,
    body: &mut Vec<u8>,
) {
    for (keys, width, bytes) in [
        (
            channels.adjacent.len(),
            channels.adjacent.dense_bytes(),
            channels.adjacent.as_raw_bytes(),
        ),
        (
            channels.skip_one.len(),
            channels.skip_one.dense_bytes(),
            channels.skip_one.as_raw_bytes(),
        ),
        (
            channels.codepoints.len(),
            channels.codepoints.dense_bytes(),
            channels.codepoints.as_raw_bytes(),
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

fn encode_segment_flags(segment: &Segment, has_fts: bool, body: &mut Vec<u8>) -> u32 {
    let mut flags = u32::from(has_fts);
    if let Some(raw) = &segment.indexes.raw_fallback {
        assert!(!raw.is_empty());
        write_slot_mask(raw, body);
        flags |= SEG_FLAG_HAS_RAW_FALLBACK;
    }

    flags
}

fn write_segment_flags(segment: &Segment, has_fts: bool, body: &mut Vec<u8>) -> Result<u32, Error> {
    let mut flags = encode_segment_flags(segment, has_fts, body);
    let targets = &segment.indexes.relation_targets;
    if !targets.is_empty() {
        flags |= SEG_FLAG_HAS_RELATION_TARGETS;
        push_u32(
            body,
            u32::try_from(targets.len()).map_err(|_| Error::Storage("too many targets".into()))?,
        );
        for name in targets.names() {
            super::persist_codec::encode_name(name, body)?;
        }
    }

    Ok(flags)
}

fn frame_segment_body(record_count: u32, field_count: u32, flags: u32, body: &[u8]) -> Vec<u8> {
    assert!(record_count > 0);
    let checksum = fnv1a_64(body);
    let mut out = Vec::with_capacity(SEG_HEADER_BYTES + body.len());
    out.extend_from_slice(SEG_MAGIC);
    push_u32(&mut out, SEG_FORMAT_VERSION);
    push_u32(&mut out, record_count);
    push_u32(&mut out, field_count);
    push_u32(&mut out, flags);
    push_u64(&mut out, checksum);
    assert_eq!(out.len(), SEG_HEADER_BYTES);
    out.extend_from_slice(body);
    out
}

fn serialize_segment(segment: &Segment, dynamic_paths: &[crate::Path]) -> Result<Vec<u8>, Error> {
    let record_count = segment.indexes.count;
    assert_eq!(segment.rows.len(), record_count as usize);
    let mut aligned;
    let fields = if dynamic_paths.is_empty() {
        segment.indexes.fields_slice()
    } else {
        aligned = segment.indexes.clone();
        let backend = aligned.inferred_backend();
        aligned.align_dynamic(dynamic_paths, backend);
        aligned.fields_slice()
    };
    let field_count =
        u32::try_from(fields.len()).map_err(|_| Error::Storage("too many fields".into()))?;
    let has_fts = segment.indexes.text_ref().is_some();
    let mut body = Vec::new();
    encode_row_catalog(&segment.rows, &mut body)?;
    let flags = write_segment_flags(segment, has_fts, &mut body)?;
    let flat_fields: Vec<_> = fields
        .iter()
        .map(|f| f.store_ref().as_flat_store())
        .collect();
    let fts_channels = segment
        .indexes
        .text_ref()
        .map(|text| text.as_packed_channels(record_count));
    let presence: Vec<_> = fields.iter().map(encode_presence).collect();
    let field_dir_bytes =
        fields.len() * (2 + 4 * 4 + 8 * 2) + presence.iter().map(Vec::len).sum::<usize>();
    let fts_dir_bytes = if has_fts { 3 * (4 * 2 + 8 * 2) } else { 0 };
    let mut blob_offset = (SEG_HEADER_BYTES + body.len() + field_dir_bytes + fts_dir_bytes) as u64;
    for ((field, store), present) in fields.iter().zip(&flat_fields).zip(presence) {
        let (key_count, key_data_rel, posting_ends_rel, posting_data_rel) = store.layout();
        let blob_len = store.as_raw_bytes().len() as u64;
        body.push(field.flags_byte());
        body.push(field.domain_flags);
        body.extend(present);
        push_u32(&mut body, key_count);
        push_u32(&mut body, key_data_rel as u32);
        push_u32(&mut body, posting_ends_rel as u32);
        push_u32(&mut body, posting_data_rel as u32);
        push_u64(&mut body, blob_offset);
        push_u64(&mut body, blob_len);
        blob_offset += blob_len;
    }
    if let Some(channels) = &fts_channels {
        write_fts_directory(channels, &mut blob_offset, &mut body);
    }
    for store in &flat_fields {
        body.extend_from_slice(store.as_raw_bytes());
    }
    if let Some(channels) = &fts_channels {
        body.extend_from_slice(channels.adjacent.as_raw_bytes());
        body.extend_from_slice(channels.skip_one.as_raw_bytes());
        body.extend_from_slice(channels.codepoints.as_raw_bytes());
    }
    assert_eq!(SEG_HEADER_BYTES as u64 + body.len() as u64, blob_offset);
    Ok(frame_segment_body(record_count, field_count, flags, &body))
}

fn encode_row_catalog(rows: &[Row], out: &mut Vec<u8>) -> Result<(), Error> {
    let mut id_bytes = Vec::new();
    let mut id_ends = Vec::with_capacity(rows.len());
    for row in rows {
        id_bytes.extend_from_slice(row.id.as_bytes());
        let end = u32::try_from(id_bytes.len())
            .map_err(|_| Error::Storage("segment row IDs exceed u32".into()))?;
        id_ends.push(end);
    }
    push_u32(out, id_bytes.len() as u32);
    for end in &id_ends {
        push_u32(out, *end);
    }
    out.extend_from_slice(&id_bytes);
    for row in rows {
        let file_id = u32::try_from(row.loc.file)
            .map_err(|_| Error::Storage("file ID exceeds u32".into()))?;
        push_u32(out, file_id);
        push_u64(out, row.loc.start);
        push_u64(out, row.loc.end);
    }
    assert_eq!(id_ends.len(), rows.len());
    Ok(())
}

fn decode_row_catalog(
    cursor: &mut Cursor<'_>,
    record_count: usize,
    file_count: usize,
) -> Result<Vec<Row>, Error> {
    let id_bytes_len = cursor.read_u32()? as usize;
    let mut id_ends = Vec::with_capacity(record_count);
    for _ in 0..record_count {
        id_ends.push(cursor.read_u32()? as usize);
    }
    let id_bytes = cursor.read_bytes(id_bytes_len)?;
    let mut rows = Vec::with_capacity(record_count);
    let mut prev = 0usize;
    for end in id_ends {
        if end < prev || end > id_bytes_len {
            return Err(Error::Storage("corrupt row ID offsets in segment".into()));
        }
        let id = std::str::from_utf8(&id_bytes[prev..end])
            .map_err(|_| Error::Storage("invalid UTF-8 row ID in segment".into()))?;
        prev = end;
        let file = cursor.read_u32()? as usize;
        let start = cursor.read_u64()?;
        let end_off = cursor.read_u64()?;
        if file >= file_count || start > end_off {
            return Err(Error::Storage("corrupt row location in segment".into()));
        }
        rows.push(Row {
            id: Arc::from(id),
            loc: Location {
                file,
                start,
                end: end_off,
            },
        });
    }
    assert_eq!(rows.len(), record_count);
    Ok(rows)
}

/// Underlying byte source for a segment file being opened (`mmap` or heap-owned `fs::read`).
enum SegmentBacking {
    Mapped(Arc<memmap2::Mmap>),
    Owned(Vec<u8>),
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
            Self::Owned(buf) => Ok(FlatBytes::Owned(Arc::from(&buf[start..end]))),
        }
    }
}

fn read_segment_directories(
    cursor: &mut Cursor<'_>,
    record_count: u32,
    field_count: usize,
    has_fts: bool,
) -> Result<(Vec<FieldDirEntry>, Option<[FtsDirEntry; 3]>), Error> {
    let mut field_dirs = Vec::with_capacity(field_count);
    for _ in 0..field_count {
        let flags = cursor.read_u8()?;
        let domain_flags = cursor.read_u8()?;
        if domain_flags > 63 {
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
            blob_offset: cursor.read_u64()?,
            blob_len: cursor.read_u64()?,
        });
    }
    let fts_dirs = if has_fts {
        let mut channels = Vec::with_capacity(3);
        for _ in 0..3 {
            channels.push(FtsDirEntry {
                key_count: cursor.read_u32()?,
                dense_bytes: cursor.read_u32()?,
                blob_offset: cursor.read_u64()?,
                blob_len: cursor.read_u64()?,
            });
        }
        Some(channels.try_into().ok().unwrap())
    } else {
        None
    };
    assert_eq!(field_dirs.len(), field_count);
    Ok((field_dirs, fts_dirs))
}

fn build_mapped_indexes(
    backing: &SegmentBacking,
    record_count: u32,
    field_dirs: Vec<FieldDirEntry>,
    fts_dirs: Option<[FtsDirEntry; 3]>,
    targets: Arc<crate::storage::relations::RelationTargets>,
    verify_keys: bool,
) -> Result<SegmentIndexes, Error> {
    let mut fields = Vec::with_capacity(field_dirs.len());
    for entry in field_dirs {
        let bytes = backing.slice_range(entry.blob_offset, entry.blob_len)?;
        let store = FlatFieldStore::from_bytes(
            bytes,
            entry.key_count,
            entry.key_data_rel as usize,
            entry.posting_ends_rel as usize,
            entry.posting_data_rel as usize,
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
    let text = match fts_dirs {
        Some([adj, skip, cp]) => {
            let expected_dense = record_count.div_ceil(64) as usize * 8;
            if adj.dense_bytes as usize != expected_dense
                || skip.dense_bytes as usize != expected_dense
                || cp.dense_bytes as usize != expected_dense
            {
                return Err(Error::Storage("persisted FTS dense_bytes mismatch".into()));
            }
            let adjacent = Packed::from_bytes(
                backing.slice_range(adj.blob_offset, adj.blob_len)?,
                adj.key_count,
                adj.dense_bytes as usize,
            )?;
            let skip_one = Packed::from_bytes(
                backing.slice_range(skip.blob_offset, skip.blob_len)?,
                skip.key_count,
                skip.dense_bytes as usize,
            )?;
            let codepoints = Packed::from_bytes(
                backing.slice_range(cp.blob_offset, cp.blob_len)?,
                cp.key_count,
                expected_dense,
            )?;
            Some(Arc::new(BigramIndex::from_packed(
                adjacent, skip_one, codepoints,
            )))
        }
        None => None,
    };
    for field in &mut fields {
        field.relation_targets = targets.clone();
    }
    let mut indexes = SegmentIndexes::from_persisted(record_count, fields, text);
    indexes.relation_targets = targets;
    assert_eq!(indexes.count, record_count);
    Ok(indexes)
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
        Ok(SegmentBacking::Owned(bytes))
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
        || flags & !(1 | SEG_FLAG_HAS_RAW_FALLBACK | SEG_FLAG_HAS_RELATION_TARGETS) != 0
        || field_count as usize > settings.fields.len()
        || has_fts != settings.auto_fts
    {
        return Err(Error::Storage("segment header mismatch".into()));
    }
    if cache_options.verify_segment_checksums
        && fnv1a_64(&raw[SEG_HEADER_BYTES..]) != stored_checksum
    {
        return Err(Error::Storage("segment checksum mismatch".into()));
    }
    let rows = decode_row_catalog(&mut cursor, record_count as usize, file_count)?;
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
    let (field_dirs, fts_dirs) =
        read_segment_directories(&mut cursor, record_count, field_count as usize, has_fts)?;
    let mut indexes = build_mapped_indexes(
        &backing,
        record_count,
        field_dirs,
        fts_dirs,
        Arc::new(targets),
        cache_options.verify_segment_checksums,
    )?;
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

fn encode_manifest_files(
    catalog: &FileCatalog,
    base_norm: &Path,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    assert!(base_norm.is_absolute());
    let table = &catalog.sources.files;
    push_u32(out, table.len() as u32);
    let mut path_bytes = Vec::new();
    let mut path_ends = Vec::with_capacity(table.len());
    for i in 0..table.len() {
        let source = &table[i];
        if source.is_inline() {
            path_bytes.extend_from_slice(path_as_bytes(&source.path)?);
        } else {
            let rel = compute_relative_from_normalized(base_norm, &source.path)?;
            path_bytes.extend_from_slice(path_as_bytes(&rel)?);
        }
        let end = u32::try_from(path_bytes.len())
            .map_err(|_| Error::Storage("manifest path arena exceeds u32".into()))?;
        path_ends.push(end);
    }
    push_u32(out, path_bytes.len() as u32);
    for end in &path_ends {
        push_u32(out, *end);
    }
    out.extend_from_slice(&path_bytes);
    for i in 0..table.len() {
        encode_manifest_source(catalog, i, out)?;
    }
    assert_eq!(path_ends.len(), table.len());
    Ok(())
}

fn encode_manifest_source(
    catalog: &FileCatalog,
    id: usize,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let source = &catalog.sources.files[id];
    let placement = source
        .placed
        .get()
        .filter(|p| p.revision <= catalog.source_revision);
    let failed = source
        .failure
        .get()
        .is_some_and(|f| f.0 <= catalog.source_revision)
        && !catalog.tombstones.is_file_removed(id);
    let status = if source.is_inline() && placement.is_some() {
        FILE_STATUS_INLINE
    } else if failed && placement.is_some() {
        FILE_STATUS_FAILED_RAW
    } else if placement.is_some() {
        FILE_STATUS_INDEXED
    } else if failed {
        FILE_STATUS_FAILED
    } else {
        FILE_STATUS_UNPLACED
    };
    out.push(status);
    encode_version(source.version.get().copied(), out);
    match source.content_hash.get().copied() {
        None => out.push(0),
        Some(hash) => {
            out.push(1);
            push_u64(out, hash);
        }
    }
    if let Some(p) = placement {
        push_u64(out, p.first as u64);
        push_u64(out, p.count as u64);
        push_u64(out, p.revision);
        match &p.range_order {
            None => out.push(0),
            Some(order) => {
                out.push(1);
                assert_eq!(order.len(), p.count);
                for &idx in order {
                    push_u32(out, idx as u32);
                }
            }
        }
    }
    if status == FILE_STATUS_INLINE {
        let bytes = source.inline_bytes.as_ref().expect("inline source bytes");
        push_u32(out, bytes.len() as u32);
        out.extend_from_slice(bytes);
    }
    Ok(())
}

fn encode_failed_files(
    failures: &[FailedFile],
    base_norm: &Path,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    assert!(base_norm.is_absolute());
    push_u32(out, failures.len() as u32);
    for f in failures {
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
    targets: &[crate::IndexTarget],
    schema: ManifestSchema,
    catalog: &FileCatalog,
    failures: &[FailedFile],
    saved_at: SystemTime,
    base_norm: &Path,
    relative_to_source_dir: bool,
) -> Result<Vec<u8>, Error> {
    assert_ne!(catalog.collection_uid, 0);
    let mut body = Vec::new();
    push_u64(&mut body, catalog.revision);
    push_u64(&mut body, catalog.next_segment_id);
    push_u64(&mut body, catalog.collection_uid);
    push_u32(&mut body, catalog.sources.chunks.len() as u32);
    for seg in &catalog.sources.chunks {
        assert!(seg.disk_id > 0);
        push_u64(&mut body, seg.disk_id);
        push_u32(&mut body, seg.indexes.count);
    }
    encode_manifest_files(catalog, base_norm, &mut body)?;
    encode_failed_files(failures, base_norm, &mut body)?;
    super::persist_codec::encode_settings_fields(&catalog.seen_paths, &mut body)?;

    super::persist_codec::encode_index_targets(targets, &mut body)?;
    let mut flags = schema.flags;
    if relative_to_source_dir {
        flags |= MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR;
    }
    let (saved_secs, saved_nanos) = encode_system_time(saved_at);
    let checksum = fnv1a_64(&body);
    let mut out = Vec::with_capacity(MANIFEST_HEADER_BYTES + body.len());
    out.extend_from_slice(MANIFEST_MAGIC);
    push_u32(&mut out, MANIFEST_FORMAT_VERSION);
    push_u32(&mut out, flags);
    push_u64(&mut out, schema.hash);
    push_i64(&mut out, saved_secs);
    push_u32(&mut out, saved_nanos);
    push_u32(&mut out, 0);
    push_u64(&mut out, checksum);
    assert_eq!(out.len(), MANIFEST_HEADER_BYTES);
    out.extend_from_slice(&body);
    Ok(out)
}

fn decode_manifest_files(
    cursor: &mut Cursor<'_>,
    base_norm: &Path,
    revision: u64,
    failed_ids: &mut Vec<usize>,
) -> Result<FileTable, Error> {
    assert!(base_norm.is_absolute());
    let file_count = cursor.read_u32()? as usize;
    let path_bytes_len = cursor.read_u32()? as usize;
    let mut path_ends = Vec::with_capacity(file_count);
    for _ in 0..file_count {
        path_ends.push(cursor.read_u32()? as usize);
    }
    let path_bytes = cursor.read_bytes(path_bytes_len)?;
    let mut raw_paths = Vec::with_capacity(file_count);
    let mut prev = 0usize;
    for end in path_ends {
        if end < prev || end > path_bytes_len {
            return Err(Error::Storage("corrupt path offsets in manifest".into()));
        }
        raw_paths.push(&path_bytes[prev..end]);
        prev = end;
    }
    let mut table = FileTable::default();
    for raw_path in raw_paths {
        let (source, failed) = decode_manifest_source(cursor, raw_path, base_norm, revision)?;
        if failed {
            failed_ids.push(table.len());
        }
        table.push(source);
    }
    assert_eq!(table.len(), file_count);
    Ok(table)
}

fn decode_optional_hash(cursor: &mut Cursor<'_>) -> Result<Option<u64>, Error> {
    let tag = cursor.read_u8()?;
    match tag {
        0 => Ok(None),
        1 => Ok(Some(cursor.read_u64()?)),
        _ => Err(Error::Storage(
            "invalid content_hash flag in manifest".into(),
        )),
    }
}

fn decode_manifest_placement(cursor: &mut Cursor<'_>, revision: u64) -> Result<Placement, Error> {
    let first = cursor.read_u64()? as usize;
    let count = cursor.read_u64()? as usize;
    let placement_rev = cursor.read_u64()?;
    let range_order = match cursor.read_u8()? {
        0 => None,
        1 => {
            let mut order = Vec::with_capacity(count);
            for _ in 0..count {
                order.push(cursor.read_u32()? as usize);
            }
            Some(order.into_boxed_slice())
        }
        _ => {
            return Err(Error::Storage(
                "invalid range_order flag in manifest".into(),
            ));
        }
    };
    assert!(placement_rev.min(revision) <= revision);
    Ok(Placement {
        first,
        count,
        revision: placement_rev.min(revision),
        range_order,
    })
}

fn decode_manifest_source(
    cursor: &mut Cursor<'_>,
    raw_path: &[u8],
    base_norm: &Path,
    revision: u64,
) -> Result<(Source, bool), Error> {
    let status = cursor.read_u8()?;
    let version = decode_version(cursor)?;
    let content_hash = decode_optional_hash(cursor)?;
    let placement = if matches!(
        status,
        FILE_STATUS_INDEXED | FILE_STATUS_INLINE | FILE_STATUS_FAILED_RAW
    ) {
        Some(decode_manifest_placement(cursor, revision)?)
    } else {
        None
    };
    let source = if status == FILE_STATUS_INLINE {
        let path = bytes_to_arc_path(raw_path)?;
        let len = cursor.read_u32()? as usize;
        let bytes = Arc::<[u8]>::from(cursor.read_bytes(len)?);
        Source::new_inline(path, bytes)
    } else if status <= FILE_STATUS_FAILED || status == FILE_STATUS_FAILED_RAW {
        let path = resolve_relative_from_normalized(base_norm, bytes_to_path(raw_path)?);
        Source::new(path)
    } else {
        return Err(Error::Storage("invalid file status tag in manifest".into()));
    };
    if let Some(v) = version {
        assert!(source.version.set(v).is_ok());
    }
    if let Some(h) = content_hash {
        assert!(source.content_hash.set(h).is_ok());
    }
    if let Some(p) = placement {
        assert!(source.opened.set(p.revision).is_ok());
        assert!(source.placed.set(p).is_ok());
    }
    Ok((
        source,
        matches!(status, FILE_STATUS_FAILED | FILE_STATUS_FAILED_RAW),
    ))
}

fn decode_failed_files(
    cursor: &mut Cursor<'_>,
    base_norm: &Path,
) -> Result<Vec<FailedFile>, Error> {
    assert!(base_norm.is_absolute());
    let count = cursor.read_u32()? as usize;
    let mut failures = Vec::with_capacity(count);
    for _ in 0..count {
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
    }
    assert_eq!(failures.len(), count);
    Ok(failures)
}

fn validate_manifest_header(
    schema: ManifestSchema,
    bytes: &[u8],
    relative_to_source_dir: bool,
) -> Result<SystemTime, OpenError> {
    if bytes.len() < MANIFEST_HEADER_BYTES {
        return Err(OpenError::CorruptCache(
            "truncated manifest.bin header".into(),
        ));
    }
    let mut cursor = Cursor::new(bytes, 0);
    if cursor
        .read_bytes(8)
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?
        != MANIFEST_MAGIC
    {
        return Err(OpenError::CorruptCache("invalid manifest.bin magic".into()));
    }
    let version = cursor
        .read_u32()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    if version != MANIFEST_FORMAT_VERSION {
        return Err(OpenError::IncompatibleVersion);
    }
    let flags = cursor
        .read_u32()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    let stored_hash = cursor
        .read_u64()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    let saved_secs = cursor
        .read_i64()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    let saved_nanos = cursor
        .read_u32()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    let reserved = cursor
        .read_u32()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    let stored_checksum = cursor
        .read_u64()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    assert_eq!(cursor.position(), MANIFEST_HEADER_BYTES);
    if reserved != 0 || fnv1a_64(&bytes[MANIFEST_HEADER_BYTES..]) != stored_checksum {
        return Err(OpenError::CorruptCache(
            "manifest.bin checksum mismatch".into(),
        ));
    }
    let stored_rel_flag = (flags & MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR) != 0;
    if stored_rel_flag != relative_to_source_dir {
        return Err(OpenError::CorruptCache(
            "manifest.bin path-base flag does not match opener mode".into(),
        ));
    }
    let stored_schema_flags = flags & !MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR;
    if stored_schema_flags != schema.flags || stored_hash != schema.hash {
        return Err(OpenError::SchemaChanged);
    }
    decode_system_time(saved_secs, saved_nanos).map_err(|e| OpenError::CorruptCache(e.to_string()))
}

fn parse_manifest(
    schema: ManifestSchema,
    path: &Path,
    base_norm: &Path,
    relative_to_source_dir: bool,
) -> Result<ParsedManifest, OpenError> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(err) if err.kind() == ErrorKind::NotFound => return Err(OpenError::MissingCache),
        Err(err) => return Err(OpenError::Io(err.to_string())),
    };
    let saved_at = validate_manifest_header(schema, &bytes, relative_to_source_dir)?;
    let mut cursor = Cursor::new(&bytes, MANIFEST_HEADER_BYTES);
    parse_manifest_body(&mut cursor, saved_at, base_norm)
        .map_err(|e| OpenError::CorruptCache(e.to_string()))
}

fn parse_manifest_body(
    cursor: &mut Cursor<'_>,
    saved_at: SystemTime,
    base_norm: &Path,
) -> Result<ParsedManifest, Error> {
    let revision = cursor.read_u64()?;
    let next_segment_id = cursor.read_u64()?;
    let collection_uid = cursor.read_u64()?;
    if collection_uid == 0 {
        return Err(Error::Storage("zero collection_uid in manifest.bin".into()));
    }
    let seg_count = cursor.read_u32()? as usize;
    let mut segments = Vec::with_capacity(seg_count);
    for _ in 0..seg_count {
        let disk_id = cursor.read_u64()?;
        let count = cursor.read_u32()?;
        if disk_id == 0 || disk_id >= next_segment_id || count == 0 {
            return Err(Error::Storage("corrupt segment entry in manifest".into()));
        }
        segments.push((disk_id, count));
    }
    let files_start = cursor.position();
    let mut failed_ids = Vec::new();
    let files = decode_manifest_files(cursor, base_norm, revision, &mut failed_ids)?;
    let failures = decode_failed_files(cursor, base_norm)?;
    let seen_paths = super::persist_codec::decode_settings_fields(cursor)?.into();
    let targets = super::persist_codec::decode_index_targets(cursor)?;
    if cursor.remaining() != 0 {
        return Err(Error::Storage("trailing bytes in manifest.bin".into()));
    }
    attach_failed_entries(&files, failed_ids, &failures, revision)?;
    assert!(cursor.position() >= files_start);
    Ok(ParsedManifest {
        targets,
        seen_paths,
        saved_at,
        revision,
        next_segment_id,
        collection_uid,
        segments,
        files,
        failures,
    })
}

/// Inspect an existing `manifest.bin` to see if it belongs to the same `collection_uid` lineage.
fn read_existing_collection_uid(path: &Path) -> Option<u64> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() < MANIFEST_HEADER_BYTES + 24 {
        return None;
    }
    let mut cursor = Cursor::new(&bytes, 0);
    if cursor.read_bytes(8).ok()? != MANIFEST_MAGIC {
        return None;
    }
    if cursor.read_u32().ok()? != MANIFEST_FORMAT_VERSION {
        return None;
    }
    let stored_checksum = u64::from_le_bytes(bytes[40..48].try_into().ok()?);
    if fnv1a_64(&bytes[MANIFEST_HEADER_BYTES..]) != stored_checksum {
        return None;
    }
    let mut body = Cursor::new(&bytes, MANIFEST_HEADER_BYTES);
    let _revision = body.read_u64().ok()?;
    let _next_segment_id = body.read_u64().ok()?;
    let uid = body.read_u64().ok()?;
    assert!(bytes.len() >= MANIFEST_HEADER_BYTES + 24);
    (uid != 0).then_some(uid)
}

fn attach_failed_entries(
    files: &FileTable,
    failed_ids: Vec<usize>,
    failures: &[FailedFile],
    revision: u64,
) -> Result<(), Error> {
    if failed_ids.len() != failures.len() {
        return Err(Error::Storage("manifest failure count mismatch".into()));
    }
    let mut diagnostics: std::collections::HashMap<_, _> =
        failures.iter().map(|f| (f.path.as_ref(), f)).collect();
    for id in failed_ids {
        let source = &files[id];
        let failed = diagnostics
            .remove(source.path.as_ref())
            .ok_or_else(|| Error::Storage("missing failure diagnostic in manifest".into()))?;
        source
            .failure
            .set(Box::new((revision, failed.clone())))
            .expect("fresh source");
    }
    Ok(())
}

fn cleanup_orphaned_segments(cache_dir: &Path, live_ids: &HashSet<u64>) -> Result<(), Error> {
    for entry in fs::read_dir(cache_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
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
    routes: Routes,
    order: Arc<FileOrder>,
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
    tombstones: &Tombstones,
    settings: &Settings,
    path_order: bool,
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
    let total_records: usize = manifest.segments.iter().map(|&(_, c)| c as usize).sum();
    let (ranges, routes, order) = std::thread::scope(|scope| -> Result<_, OpenError> {
        let order_handle = scope.spawn(|| manifest.files.order(manifest.revision, path_order));
        let mut ranges = Vec::with_capacity(chunks.len());
        let mut routes = Routes::with_capacity(manifest.files.len(), total_records);
        for i in 0..manifest.files.len() {
            let source = &manifest.files[i];
            if !source.is_inline() && !tombstones.is_file_removed(i) {
                routes.paths.insert(source.path.clone(), i);
            }
        }
        for segment in &chunks {
            let seg_base = ranges
                .last()
                .map_or(0, |r: &segmentation::SegmentRange| r.ordinals().end);
            for (physical, row) in (seg_base..).zip(&segment.rows) {
                routes.index_id(&row.id, physical);
            }
            segmentation::append(&mut ranges, segment.indexes.count)
                .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
        }
        let order = order_handle.join().expect("file order worker panicked");
        Ok((ranges, routes, order))
    })?;
    assert_eq!(chunks.len(), manifest.segments.len());
    Ok(MappedSegments {
        chunks,
        ranges,
        routes,
        order,
    })
}

#[allow(clippy::too_many_arguments)]
fn assemble_opened_collection<L: FileLoader>(
    loader: Arc<L>,
    settings: &Settings,
    options: BuildOptions,
    path_order: bool,
    manifest: ParsedManifest,
    tombstones: Tombstones,
    mut mapped: MappedSegments,
    base: usize,
) -> FileCollection<L> {
    assert!(base <= manifest.targets.len());
    let target_len = manifest.targets.len();
    let mut aligned: Vec<_> = mapped.chunks.iter().map(|s| s.indexes.clone()).collect();
    for seg in &mut aligned {
        if seg.fields_slice().len() < target_len {
            let backend = seg.inferred_backend();
            seg.pad_dynamic_fields(target_len, backend);
        }
    }
    let indexes =
        SegmentIndexes::assemble_targets(settings.clone(), &manifest.targets, aligned, None);
    if base < target_len {
        let paths: Vec<_> = manifest.targets[base..]
            .iter()
            .map(|t| t.field_path().expect("dynamic target path").clone())
            .collect();
        for segment in &mut mapped.chunks {
            Arc::get_mut(segment)
                .expect("newly opened segment")
                .indexes
                .detach_dynamic(base, &paths);
        }
    }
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
            sources: Sources::new(manifest.files, mapped.chunks, mapped.ranges, false),
            routes: Arc::new(RwLock::new(mapped.routes)),
            revision: manifest.revision,
            source_revision: manifest.revision,
            next_segment_id: manifest.next_segment_id,
            collection_uid: manifest.collection_uid,
            saved_at: Some(manifest.saved_at),
            path_order,
            bases: OnceLock::from(mapped.order),
            tombstones,
        }),
    }
}

fn validate_opened_segments(
    mapped: &MappedSegments,
    base: usize,
    targets: &[crate::IndexTarget],
) -> Result<(), OpenError> {
    assert!(base <= targets.len());
    for segment in &mapped.chunks {
        let indexes = &segment.indexes;
        if indexes.fields_slice().len() < base {
            return Err(OpenError::CorruptCache("missing declared posting".into()));
        }
        for (f, target) in indexes.fields_slice().iter().zip(targets) {
            if f.domain_flags & crate::storage::field::DOMAIN_RELATION != 0 {
                let allowed = target
                    .relation_targets()
                    .ok_or_else(|| OpenError::CorruptCache("unexpected relation posting".into()))?;
                f.validate_relation_names(allowed)
                    .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
            }
        }
    }
    Ok(())
}

fn resolve_opened_schema<L: FileLoader>(
    loader: &L,
    settings: &Settings,
    manifest_targets: &[crate::IndexTarget],
) -> Result<(usize, Settings), OpenError> {
    let base = crate::index::merge_index_targets(&settings.fields, &loader.declared_indexes())
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    if base.len() > manifest_targets.len()
        || base
            .iter()
            .zip(manifest_targets)
            .any(|(a, b)| a.field_path() != b.field_path())
    {
        return Err(OpenError::CorruptCache(
            "manifest paths disagree with loader".into(),
        ));
    }
    let resolved = Settings {
        auto_fts: settings.auto_fts,
        fields: manifest_targets
            .iter()
            .map(|t| t.field_path().expect("manifest field target").clone())
            .collect(),
    };
    assert!(base.len() <= resolved.fields.len());
    Ok((base.len(), resolved))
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
    crate::collection::validate_fields(&settings.fields)
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    options
        .resolve_segment_records()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    options
        .resolve_segment_bytes()
        .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    let base_norm = normalize_absolute(base_dir).map_err(|e| OpenError::Io(e.to_string()))?;
    let path_order = loader.path_order();
    let manifest = parse_manifest(
        ManifestSchema::new(
            loader.as_ref(),
            settings,
            path_order,
            options.index_failed_as_raw_text,
        ),
        &cache_dir.join("manifest.bin"),
        &base_norm,
        relative_to_source_dir,
    )?;
    let segment_counts: Vec<u32> = manifest.segments.iter().map(|&(_, c)| c).collect();
    let tombstones = load_tombstones(
        &cache_dir.join("tombstones.bin"),
        &segment_counts,
        manifest.files.len(),
    )
    .map_err(|e| OpenError::CorruptCache(e.to_string()))?;
    let (base, resolved) = resolve_opened_schema(loader.as_ref(), settings, &manifest.targets)?;
    let mapped = map_manifest_segments(
        &manifest,
        &tombstones,
        &resolved,
        path_order,
        cache_dir,
        cache_options,
    )?;
    validate_opened_segments(&mapped, base, &manifest.targets)?;
    Ok(assemble_opened_collection(
        loader, settings, options, path_order, manifest, tombstones, mapped, base,
    ))
}

impl<L: FileLoader> FileCollection<L> {
    /// Resolve persisted target order and whether reused on-disk segments must be rewritten.
    fn save_targets(
        &self,
        cache_dir: &Path,
        base_norm: &Path,
        relative_to_source_dir: bool,
        overwrite_segments: bool,
    ) -> Result<(Vec<crate::IndexTarget>, usize, bool), Error> {
        let mut targets: Vec<_> = self
            .indexes()
            .filter(|i| i.target.field_path().is_some())
            .map(|i| i.target.clone())
            .collect();
        let base = crate::index::merge_index_targets(
            &self.settings.fields,
            &self.loader.declared_indexes(),
        )?
        .len();
        assert!(base <= targets.len());
        let has_reused = !overwrite_segments
            && self
                .catalog
                .sources
                .chunks
                .iter()
                .any(|seg| segment_file_path(cache_dir, seg.disk_id).exists());
        if !has_reused {
            return Ok((targets, base, overwrite_segments));
        }
        // Reused segment directories use the previous manifest's dynamic slot order. Preserve that
        // order when every prior dynamic path is still live; otherwise rewrite reused segments so
        // compacted-away dynamic fields are never resurrected.
        let prior = parse_manifest(
            ManifestSchema::new(
                self.loader(),
                &self.settings,
                self.catalog.path_order,
                self.options.index_failed_as_raw_text,
            ),
            &cache_dir.join("manifest.bin"),
            base_norm,
            relative_to_source_dir,
        )
        .map_err(|e| Error::Storage(e.to_string()))?;
        if prior.targets.len() <= base {
            return Ok((targets, base, false));
        }
        let prior_dynamic = &prior.targets[base..];
        let all_prior_live = prior_dynamic.iter().all(|previous| {
            targets[base..]
                .iter()
                .any(|live| live.field_path() == previous.field_path())
        });
        if !all_prior_live {
            return Ok((targets, base, true));
        }
        let mut pending = targets.split_off(base);
        for previous in prior_dynamic {
            let pos = pending
                .iter()
                .position(|t| t.field_path() == previous.field_path())
                .expect("verified all prior dynamic paths are live");
            targets.push(pending.remove(pos));
        }
        targets.extend(pending);
        Ok((targets, base, false))
    }

    pub(super) fn save_with_base(
        &self,
        cache_dir: &Path,
        base_dir: &Path,
        relative_to_source_dir: bool,
    ) -> Result<SystemTime, Error> {
        fs::create_dir_all(cache_dir)?;
        let base_norm = normalize_absolute(base_dir)?;
        let existing_uid = read_existing_collection_uid(&cache_dir.join("manifest.bin"));
        let overwrite_segments = existing_uid != Some(self.catalog.collection_uid);
        let saved_at = SystemTime::now();
        let mut live_ids = HashSet::with_capacity(self.catalog.sources.chunks.len());
        let (targets, base, rewrite_segments) = self.save_targets(
            cache_dir,
            &base_norm,
            relative_to_source_dir,
            overwrite_segments,
        )?;
        let paths = targets[base..]
            .iter()
            .map(|t| t.field_path().unwrap().clone())
            .collect::<Vec<_>>();
        let mut wrote_segment = false;
        for segment in &self.catalog.sources.chunks {
            assert!(segment.disk_id > 0);
            live_ids.insert(segment.disk_id);
            let path = segment_file_path(cache_dir, segment.disk_id);
            if rewrite_segments || !path.exists() {
                let bytes = serialize_segment(segment, &paths)?;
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
            &targets,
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
