//! Collection manifest (`manifest.bin`) catalog writer, serialization, and strict reader.
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use super::super::{
    FailedFile, FileCatalog, FileLoader,
    catalog::FileTable,
    mapped_catalog::*,
    persist_codec::{
        Cursor, bytes_to_path, decode_failure_kind, decode_system_time, decode_version,
        encode_failure_kind, encode_system_time, encode_version, fnv1a_64, path_as_bytes, push_i64,
        push_u16, push_u32, push_u64, schema_hash,
    },
    relpath::{compute_relative_from_normalized, resolve_relative_from_normalized},
};
use super::{
    CacheOptions, FILE_STATUS_FAILED, FILE_STATUS_FAILED_RAW, FILE_STATUS_INDEXED,
    FILE_STATUS_INLINE, FILE_STATUS_UNPLACED, MANIFEST_FLAG_INDEX_FAILED_RAW,
    MANIFEST_FLAG_PATHS_RELATIVE_TO_SOURCE_DIR, MANIFEST_FLAG_SEEN_PATHS_COMPLETE,
    MANIFEST_FORMAT_VERSION, MANIFEST_HEADER_BYTES, MANIFEST_KNOWN_FLAG_MASK, MANIFEST_MAGIC,
    MANIFEST_SCHEMA_FLAG_MASK, OpenError, corrupt, narrow,
};
use crate::{
    Error, Settings,
    storage::{bigram::Gram, flat::FlatBytes},
};

pub(super) struct ParsedManifest {
    pub(super) seen_paths_complete: bool,
    pub(super) seen_paths: Arc<[crate::Path]>,
    pub(super) seen_path_types: Arc<[crate::ObservedTypes]>,
    pub(super) seen_relations: Arc<[(crate::Path, Vec<String>)]>,
    pub(super) manifest_bytes: u64,
    pub(super) saved_at: SystemTime,
    pub(super) revision: u64,
    pub(super) next_segment_id: u64,
    pub(super) collection_uid: u64,
    pub(super) segments: Vec<(u64, u32)>,
    pub(super) files: FileTable,
    pub(super) failures: Vec<FailedFile>,
}

/// Directory entry for one field inside a `seg_<id>.idx` file.

#[derive(Default)]
pub(super) struct CatalogWriter {
    pub(super) files: Vec<u8>,
    pub(super) paths: Vec<u8>,
    pub(super) aux: Vec<u8>,
    pub(super) path_index: Vec<(u64, u32)>,
    pub(super) id_index: Vec<(u64, u32)>,
    pub(super) order_files: Vec<u8>,
    pub(super) order_bases: Vec<u8>,
    pub(super) relative_parent: Option<(PathBuf, Vec<u8>)>,
    pub(super) flags: u32,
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
        let rel = crate::ingestion::files::relpath::relative_path_cow(base_norm, path)?;
        let bytes = path_as_bytes(&rel)?;
        self.paths.extend_from_slice(bytes);
        // An ancestor of the base can shorten to ".." instead of ending in its filename.
        if let (Some(parent), Some(name)) = (parent, name)
            && parent.is_absolute()
            && (parent == base_norm || !base_norm.starts_with(parent))
            && !crate::ingestion::files::relpath::needs_lexical_cleanup(parent)
            && let Some(prefix) = bytes.strip_suffix(path_as_bytes(name)?)
        {
            self.relative_parent = Some((parent.to_owned(), prefix.to_owned()));
        } else {
            self.relative_parent = None;
        }
        Ok(())
    }

    pub(super) fn add_file(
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

    pub(super) fn encode_order_from(
        &mut self,
        files: &FileTable,
        source_revision: u64,
        order: &crate::ingestion::files::catalog::FileOrder,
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

pub(super) fn encode_entry_version(
    entry: &mut [u8; FILE_ENTRY_BYTES],
    version: Option<crate::ingestion::files::FileVersion>,
) {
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

pub(super) fn encode_failed_files_with_lookup(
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
pub(super) struct ManifestSchema {
    flags: u32,
    hash: u64,
}

impl ManifestSchema {
    pub(super) fn new<L: FileLoader>(
        loader: &L,
        settings: &Settings,
        ordered: bool,
        fallback: bool,
    ) -> Self {
        let flags = u32::from(ordered)
            | (u32::from(settings.auto_fts) << 1)
            | (u32::from(fallback) * MANIFEST_FLAG_INDEX_FAILED_RAW);
        Self {
            flags,
            hash: schema_hash(loader, settings, ordered, fallback),
        }
    }
}

pub(super) fn serialize_manifest(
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
    assert_eq!(catalog.seen_paths.len(), catalog.seen_path_types.len());
    crate::ingestion::files::persist_codec::encode_settings_fields(&catalog.seen_paths, &mut meta)?;
    crate::ingestion::files::persist_codec::encode_seen_path_types(
        &catalog.seen_path_types,
        &mut meta,
    )?;
    crate::ingestion::files::persist_codec::encode_seen_relations(
        &catalog.seen_relations,
        &mut meta,
    )?;
    crate::ingestion::files::persist_codec::encode_str(loader_version, &mut meta)?;
    let writer = CatalogWriter::build(catalog, base_norm)?;
    assemble_manifest_bytes(
        ManifestHeaderInputs {
            schema,
            saved_at,
            relative_to_source_dir,
            seen_paths_complete: catalog.seen_paths_complete,
            file_count: catalog.sources.files.len(),
            collection_uid: catalog.collection_uid,
            revision: catalog.revision,
        },
        meta,
        writer,
    )
}

/// Identity and layout metadata shared by heap and streaming manifest writers.
pub(super) struct ManifestHeaderInputs {
    pub(super) schema: ManifestSchema,
    pub(super) saved_at: SystemTime,
    pub(super) relative_to_source_dir: bool,
    pub(super) seen_paths_complete: bool,
    pub(super) file_count: usize,
    pub(super) collection_uid: u64,
    pub(super) revision: u64,
}

pub(super) fn assemble_manifest_bytes(
    inputs: ManifestHeaderInputs,
    meta: Vec<u8>,
    writer: CatalogWriter,
) -> Result<Vec<u8>, Error> {
    let ManifestHeaderInputs {
        schema,
        saved_at,
        relative_to_source_dir,
        seen_paths_complete,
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
        }
        | if seen_paths_complete {
            MANIFEST_FLAG_SEEN_PATHS_COMPLETE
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

pub(super) fn meta_end(header: &[u8]) -> Option<usize> {
    if wide(header, 56) != MANIFEST_HEADER_BYTES as u64 {
        return None;
    }
    let end = MANIFEST_HEADER_BYTES.checked_add(usize::try_from(wide(header, 64)).ok()?)?;
    (end.checked_next_multiple_of(8)? as u64 == wide(header, 72)).then_some(end)
}

pub(super) fn parse_manifest(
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
    let seen_paths: Arc<[crate::Path]> =
        crate::ingestion::files::persist_codec::decode_settings_fields(&mut cursor)
            .map_err(corrupt)?
            .into();
    let seen_path_types: Arc<[crate::ObservedTypes]> =
        crate::ingestion::files::persist_codec::decode_seen_path_types(
            &mut cursor,
            seen_paths.len(),
        )
        .map_err(corrupt)?
        .into();
    let seen_relations = crate::ingestion::files::persist_codec::decode_seen_relations(&mut cursor)
        .map_err(corrupt)?
        .into();
    if cursor.read_str().map_err(corrupt)? != expected_version {
        return Err(OpenError::SchemaChanged);
    }
    if cursor.remaining() != 0 {
        return Err(OpenError::CorruptCache("trailing manifest metadata".into()));
    }
    let seen_paths_complete = word(raw, 12) & MANIFEST_FLAG_SEEN_PATHS_COMPLETE != 0;
    let collection_uid = wide(raw, 112);
    let revision = wide(raw, 120);
    if options.verify_segment_checksums {
        verify_catalog_checksum(raw, end)?;
    }
    let manifest_bytes = raw.len() as u64;
    let base = MappedCatalog::new(backing, base_norm.into(), failure_map).map_err(corrupt)?;
    if options.verify_segment_checksums {
        base.validate_strict(total as usize).map_err(corrupt)?;
    }
    Ok(ParsedManifest {
        seen_paths_complete,
        seen_paths,
        seen_path_types,
        seen_relations,
        manifest_bytes,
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
