//! Checked little-endian binary reader/writer, FNV-1a checksums, and atomic file I/O.
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use super::{FailureKind, FileVersion};
use crate::{Error, PathStep, Settings};

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const HASH_LANE_M1: u64 = 0x9e37_79b1_85eb_ca87;
const HASH_LANE_M2: u64 = 0xc2b2_ae3d_27d4_eb4f;
const HASH_LANE_M3: u64 = 0x1656_67b1_9e37_79f9;
const HASH_LANE_M4: u64 = 0x85eb_ca77_c2b2_ae63;
const NANOS_PER_SEC: u32 = 1_000_000_000;

const _: () = {
    assert!(FNV_OFFSET_BASIS != 0);
    assert!(FNV_PRIME != 0);
    assert!(HASH_LANE_M1 & 1 == 1);
    assert!(HASH_LANE_M2 & 1 == 1);
    assert!(NANOS_PER_SEC == 1_000_000_000);
};

/// Compute a deterministic 64-bit FNV-1a checksum over `bytes`.
pub(super) fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    assert!(bytes.is_empty() || hash != FNV_OFFSET_BASIS || bytes.len() > 1);
    hash
}

fn mix64(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(HASH_LANE_M2);
    x ^= x >> 29;
    x = x.wrapping_mul(HASH_LANE_M3);
    x ^ (x >> 32)
}

/// Fast deterministic 64-bit content fingerprint using 4 parallel 64-bit lanes.
/// Used by 2-tier `refresh()` verification to skip re-indexing touched-but-identical files.
pub(super) fn content_hash_64(bytes: &[u8]) -> u64 {
    let mut v1 = FNV_OFFSET_BASIS.wrapping_add(HASH_LANE_M1);
    let mut v2 = FNV_OFFSET_BASIS.wrapping_add(HASH_LANE_M2);
    let mut v3 = FNV_OFFSET_BASIS.wrapping_add(HASH_LANE_M3);
    let mut v4 = FNV_OFFSET_BASIS.wrapping_add(HASH_LANE_M4);
    let (chunks, rem32) = bytes.as_chunks::<32>();
    for chunk in chunks {
        let w0 = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
        let w1 = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
        let w2 = u64::from_le_bytes(chunk[16..24].try_into().unwrap());
        let w3 = u64::from_le_bytes(chunk[24..32].try_into().unwrap());
        v1 = v1
            .wrapping_add(w0.wrapping_mul(HASH_LANE_M2))
            .rotate_left(31)
            .wrapping_mul(HASH_LANE_M1);
        v2 = v2
            .wrapping_add(w1.wrapping_mul(HASH_LANE_M2))
            .rotate_left(31)
            .wrapping_mul(HASH_LANE_M1);
        v3 = v3
            .wrapping_add(w2.wrapping_mul(HASH_LANE_M2))
            .rotate_left(31)
            .wrapping_mul(HASH_LANE_M1);
        v4 = v4
            .wrapping_add(w3.wrapping_mul(HASH_LANE_M2))
            .rotate_left(31)
            .wrapping_mul(HASH_LANE_M1);
    }
    let mut acc = v1
        .rotate_left(1)
        .wrapping_add(v2.rotate_left(7))
        .wrapping_add(v3.rotate_left(12))
        .wrapping_add(v4.rotate_left(18))
        .wrapping_add(bytes.len() as u64);
    let (words, rem8) = rem32.as_chunks::<8>();
    for word in words {
        let w = u64::from_le_bytes(*word);
        acc ^= mix64(w.wrapping_mul(HASH_LANE_M2));
        acc = acc
            .rotate_left(27)
            .wrapping_mul(HASH_LANE_M1)
            .wrapping_add(HASH_LANE_M4);
    }
    for &b in rem8 {
        acc ^= u64::from(b).wrapping_mul(FNV_PRIME);
        acc = acc.rotate_left(11).wrapping_mul(HASH_LANE_M1);
    }
    let out = mix64(acc);
    assert!(rem8.len() < 8);
    assert!(rem32.len() < 32);
    out
}

/// Fingerprint the indexed paths, source order, raw fallback policy, and loader schema.
pub(super) fn schema_hash<L: super::FileLoader>(
    loader: &L,
    settings: &Settings,
    path_order: bool,
    index_failed_as_raw_text: bool,
) -> u64 {
    let mut buf = Vec::new();
    buf.push(u8::from(settings.auto_fts));
    buf.push(u8::from(path_order));
    buf.push(u8::from(index_failed_as_raw_text));
    push_u32(&mut buf, settings.fields.len() as u32);
    for path in &settings.fields {
        push_u32(&mut buf, path.0.len() as u32);
        for step in &path.0 {
            match step {
                PathStep::Key(name) => {
                    buf.push(0);
                    push_u32(&mut buf, name.len() as u32);
                    buf.extend_from_slice(name.as_bytes());
                }
                PathStep::Index(index) => {
                    buf.push(1);
                    push_u64(&mut buf, *index as u64);
                }
                PathStep::Each => buf.push(2),
            }
        }
    }
    let fts_len = u32::try_from(settings.fts_indexes.len()).expect("validated fts index count");
    push_u32(&mut buf, fts_len);
    for name in &settings.fts_indexes {
        assert!(crate::is_valid_fts_index_name(name));
        let name_len = u32::try_from(name.len()).expect("validated fts index name length");
        push_u32(&mut buf, name_len);
        buf.extend_from_slice(name.as_bytes());
    }
    let version_len =
        u32::try_from(settings.loader_version.len()).expect("validated loader_version length");
    push_u32(&mut buf, version_len);
    buf.extend_from_slice(settings.loader_version.as_bytes());
    loader.schema_fingerprint(&mut buf);
    assert!(!buf.is_empty());
    fnv1a_64(&buf)
}

pub(super) fn encode_str(text: &str, out: &mut Vec<u8>) -> Result<(), Error> {
    push_u32(
        out,
        u32::try_from(text.len())
            .map_err(|_| Error::Storage("persisted string exceeds u32".into()))?,
    );
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

pub(super) fn encode_fts_indexes(names: &[String], out: &mut Vec<u8>) -> Result<(), Error> {
    assert!(names.len() <= crate::FTS_INDEXES_MAX);
    push_u32(
        out,
        u32::try_from(names.len())
            .map_err(|_| Error::Storage("too many custom FTS indexes".into()))?,
    );
    for name in names {
        assert!(crate::is_valid_fts_index_name(name));
        encode_str(name, out)?;
    }
    Ok(())
}

pub(super) fn decode_fts_indexes(cursor: &mut Cursor<'_>) -> Result<Vec<String>, Error> {
    let count = cursor.read_u32()? as usize;
    if count > crate::FTS_INDEXES_MAX {
        return Err(Error::Storage(
            "persisted custom FTS count exceeds limit".into(),
        ));
    }
    let mut names = Vec::with_capacity(count);
    for _ in 0..count {
        let name = cursor.read_str()?;
        if !crate::is_valid_fts_index_name(&name) {
            return Err(Error::Storage("invalid persisted FTS index name".into()));
        }
        if names.contains(&name) {
            return Err(Error::Storage("duplicate persisted FTS index name".into()));
        }
        names.push(name);
    }
    assert_eq!(names.len(), count);
    Ok(names)
}

/// Cursor over a read-only byte slice returning `Err(Error::Storage)` on any out-of-bounds read.
pub(super) struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    pub(super) fn new(bytes: &'a [u8], pos: usize) -> Self {
        assert!(pos <= bytes.len());
        Self { bytes, pos }
    }

    pub(super) fn position(&self) -> usize {
        assert!(self.pos <= self.bytes.len());
        self.pos
    }

    pub(super) fn remaining(&self) -> usize {
        assert!(self.pos <= self.bytes.len());
        self.bytes.len() - self.pos
    }

    pub(super) fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], Error> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| Error::Storage("persisted slice offset overflow".into()))?;
        if end > self.bytes.len() {
            return Err(Error::Storage("unexpected end of persisted file".into()));
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        assert_eq!(slice.len(), len);
        Ok(slice)
    }

    pub(super) fn read_u8(&mut self) -> Result<u8, Error> {
        Ok(self.read_bytes(1)?[0])
    }

    pub(super) fn read_u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_le_bytes(self.read_bytes(2)?.try_into().unwrap()))
    }

    pub(super) fn read_u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.read_bytes(4)?.try_into().unwrap()))
    }

    pub(super) fn read_u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.read_bytes(8)?.try_into().unwrap()))
    }

    pub(super) fn read_i64(&mut self) -> Result<i64, Error> {
        Ok(i64::from_le_bytes(self.read_bytes(8)?.try_into().unwrap()))
    }

    pub(super) fn read_str(&mut self) -> Result<String, Error> {
        let len = self.read_u32()? as usize;
        let bytes = self.read_bytes(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| Error::Storage("invalid UTF-8 in persisted file".into()))
    }
}

pub(super) fn push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

pub(super) fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

pub(super) fn push_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

pub(super) fn push_i64(out: &mut Vec<u8>, value: i64) {
    out.extend_from_slice(&value.to_le_bytes());
}

pub(super) fn encode_system_time(time: SystemTime) -> (i64, u32) {
    match time.duration_since(UNIX_EPOCH) {
        Ok(dur) => {
            let secs = i64::try_from(dur.as_secs()).unwrap_or(i64::MAX);
            let nanos = dur.subsec_nanos();
            assert!(nanos < NANOS_PER_SEC);
            (secs, nanos)
        }
        Err(err) => {
            let dur = err.duration();
            let raw_secs = i64::try_from(dur.as_secs()).unwrap_or(i64::MAX);
            if dur.subsec_nanos() == 0 {
                (-raw_secs, 0)
            } else {
                let nanos = NANOS_PER_SEC - dur.subsec_nanos();
                assert!(nanos < NANOS_PER_SEC);
                (-raw_secs - 1, nanos)
            }
        }
    }
}

pub(super) fn decode_system_time(secs: i64, nanos: u32) -> Result<SystemTime, Error> {
    if nanos >= NANOS_PER_SEC {
        return Err(Error::Storage(
            "persisted timestamp nanos out of range".into(),
        ));
    }
    let time = if secs >= 0 {
        UNIX_EPOCH
            .checked_add(Duration::new(secs as u64, nanos))
            .ok_or_else(|| Error::Storage("persisted timestamp overflow".into()))?
    } else if nanos == 0 {
        UNIX_EPOCH
            .checked_sub(Duration::new(secs.unsigned_abs(), 0))
            .ok_or_else(|| Error::Storage("persisted timestamp underflow".into()))?
    } else {
        let neg_secs = (secs + 1).unsigned_abs();
        let neg_nanos = NANOS_PER_SEC - nanos;
        UNIX_EPOCH
            .checked_sub(Duration::new(neg_secs, neg_nanos))
            .ok_or_else(|| Error::Storage("persisted timestamp underflow".into()))?
    };
    assert!(nanos < NANOS_PER_SEC);
    Ok(time)
}

pub(super) fn encode_version(version: Option<FileVersion>, out: &mut Vec<u8>) {
    match version {
        None => out.push(0),
        Some(v) => {
            out.push(1);
            push_u64(out, v.len);
            let (ms, mn) = encode_system_time(v.modified);
            push_i64(out, ms);
            push_u32(out, mn);
            match v.created {
                None => out.push(0),
                Some(created) => {
                    out.push(1);
                    let (cs, cn) = encode_system_time(created);
                    push_i64(out, cs);
                    push_u32(out, cn);
                }
            }
        }
    }
}

pub(super) fn decode_version(cursor: &mut Cursor<'_>) -> Result<Option<FileVersion>, Error> {
    match cursor.read_u8()? {
        0 => Ok(None),
        1 => {
            let len = cursor.read_u64()?;
            let ms = cursor.read_i64()?;
            let mn = cursor.read_u32()?;
            let modified = decode_system_time(ms, mn)?;
            let created = match cursor.read_u8()? {
                0 => None,
                1 => {
                    let cs = cursor.read_i64()?;
                    let cn = cursor.read_u32()?;
                    Some(decode_system_time(cs, cn)?)
                }
                _ => {
                    return Err(Error::Storage(
                        "invalid created flag in persisted version".into(),
                    ));
                }
            };
            Ok(Some(FileVersion {
                len,
                modified,
                created,
            }))
        }
        _ => Err(Error::Storage(
            "invalid version flag in persisted file".into(),
        )),
    }
}

pub(super) fn encode_failure_kind(kind: FailureKind) -> u8 {
    match kind {
        FailureKind::Open => 0,
        FailureKind::Read => 1,
        FailureKind::Parse => 2,
        FailureKind::Schema => 3,
        FailureKind::InvalidRange => 4,
    }
}

pub(super) fn decode_failure_kind(tag: u8) -> Result<FailureKind, Error> {
    match tag {
        0 => Ok(FailureKind::Open),
        1 => Ok(FailureKind::Read),
        2 => Ok(FailureKind::Parse),
        3 => Ok(FailureKind::Schema),
        4 => Ok(FailureKind::InvalidRange),
        _ => Err(Error::Storage("invalid FailureKind tag".into())),
    }
}

pub(super) fn path_as_bytes(path: &Path) -> Result<&[u8], Error> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(path.as_os_str().as_bytes())
    }
    #[cfg(not(unix))]
    {
        path.to_str()
            .map(str::as_bytes)
            .ok_or_else(|| Error::Storage("non-UTF-8 path cannot be persisted".into()))
    }
}

pub(super) fn encode_settings_fields(
    fields: &[crate::Path],
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let count = u32::try_from(fields.len())
        .map_err(|_| Error::Storage("too many settings fields".into()))?;
    push_u32(out, count);
    for path in fields {
        encode_path(path, out)?;
    }
    assert!(out.len() >= 4);
    Ok(())
}

fn encode_path(path: &crate::Path, out: &mut Vec<u8>) -> Result<(), Error> {
    let steps = u32::try_from(path.0.len())
        .map_err(|_| Error::Storage("too many path steps in field".into()))?;
    push_u32(out, steps);
    for step in &path.0 {
        match step {
            PathStep::Key(name) => {
                out.push(0);
                let len = u32::try_from(name.len())
                    .map_err(|_| Error::Storage("field key exceeds u32".into()))?;
                push_u32(out, len);
                out.extend_from_slice(name.as_bytes());
            }
            PathStep::Index(index) => {
                out.push(1);
                push_u64(out, *index as u64);
            }
            PathStep::Each => out.push(2),
        }
    }
    Ok(())
}

pub(super) fn decode_settings_fields(cursor: &mut Cursor<'_>) -> Result<Vec<crate::Path>, Error> {
    let count = cursor.read_u32()? as usize;
    let mut fields = Vec::with_capacity(count);
    for _ in 0..count {
        fields.push(decode_path(cursor)?);
    }
    assert_eq!(fields.len(), count);
    Ok(fields)
}

fn decode_path(cursor: &mut Cursor<'_>) -> Result<crate::Path, Error> {
    let step_count = cursor.read_u32()? as usize;
    if step_count > cursor.remaining() {
        return Err(Error::Storage("truncated path".into()));
    }
    let mut steps = Vec::with_capacity(step_count);
    for _ in 0..step_count {
        match cursor.read_u8()? {
            0 => steps.push(PathStep::Key(cursor.read_str()?)),
            1 => {
                let raw = cursor.read_u64()?;
                let idx = u32::try_from(raw)
                    .map_err(|_| Error::Storage("field index exceeds u32".into()))?;
                steps.push(PathStep::Index(idx));
            }
            2 => steps.push(PathStep::Each),
            _ => return Err(Error::Storage("invalid PathStep tag".into())),
        }
    }

    Ok(crate::Path(steps))
}

/// Encode one `u32` [`ObservedTypes`](crate::ObservedTypes) bitmask per seen path.
pub(super) fn encode_seen_path_types(
    types: &[crate::ObservedTypes],
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let count = u32::try_from(types.len())
        .map_err(|_| Error::Storage("too many observed path types".into()))?;
    push_u32(out, count);
    for &ty in types {
        push_u32(out, ty.bits());
    }
    assert!(out.len() >= 4);
    Ok(())
}

/// Decode per-path [`ObservedTypes`](crate::ObservedTypes) bitmasks, verifying exact alignment.
pub(super) fn decode_seen_path_types(
    cursor: &mut Cursor<'_>,
    expected_len: usize,
) -> Result<Vec<crate::ObservedTypes>, Error> {
    let count = cursor.read_u32()? as usize;
    if count != expected_len || count.saturating_mul(4) > cursor.remaining() {
        return Err(Error::Storage(
            "seen path types count mismatch or truncated".into(),
        ));
    }
    let mut types = Vec::with_capacity(count);
    for _ in 0..count {
        let raw = cursor.read_u32()?;
        let ty = crate::ObservedTypes::from_bits(raw)
            .ok_or_else(|| Error::Storage("unknown observed type bit in manifest".into()))?;
        types.push(ty);
    }
    assert_eq!(types.len(), expected_len);
    Ok(types)
}

/// Encode observed `(path, sorted_target_collections)` pairs for manifest persistence.
pub(super) fn encode_seen_relations(
    relations: &[(crate::Path, Vec<String>)],
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let count = u32::try_from(relations.len())
        .map_err(|_| Error::Storage("too many observed relation paths".into()))?;
    push_u32(out, count);
    for (path, targets) in relations {
        encode_path(path, out)?;
        let target_count = u32::try_from(targets.len())
            .map_err(|_| Error::Storage("too many observed relation targets".into()))?;
        push_u32(out, target_count);
        for name in targets {
            assert!(!name.is_empty());
            let len = u32::try_from(name.len())
                .map_err(|_| Error::Storage("relation target name exceeds u32".into()))?;
            push_u32(out, len);
            out.extend_from_slice(name.as_bytes());
        }
    }
    assert!(out.len() >= 4);
    Ok(())
}

/// Decode observed `(path, sorted_target_collections)` pairs from a persisted manifest.
pub(super) fn decode_seen_relations(
    cursor: &mut Cursor<'_>,
) -> Result<Vec<(crate::Path, Vec<String>)>, Error> {
    let count = cursor.read_u32()? as usize;
    if count > cursor.remaining() {
        return Err(Error::Storage("truncated seen relations".into()));
    }
    let mut relations = Vec::with_capacity(count);
    for _ in 0..count {
        let path = decode_path(cursor)?;
        let target_count = cursor.read_u32()? as usize;
        if target_count == 0 || target_count > cursor.remaining() {
            return Err(Error::Storage(
                "invalid observed relation target count".into(),
            ));
        }
        let mut targets = Vec::with_capacity(target_count);
        for _ in 0..target_count {
            let name = cursor.read_str()?;
            if name.is_empty() || targets.last().is_some_and(|last| last >= &name) {
                return Err(Error::Storage(
                    "invalid observed relation target name".into(),
                ));
            }
            targets.push(name);
        }
        relations.push((path, targets));
    }
    assert_eq!(relations.len(), count);
    Ok(relations)
}

pub(super) fn bytes_to_path(bytes: &[u8]) -> Result<&Path, Error> {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        Ok(Path::new(OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes)
            .map(Path::new)
            .map_err(|_| Error::Storage("invalid UTF-8 path in persisted file".into()))
    }
}

/// Write `bytes` to a sibling `.tmp` file, flush with `sync_all`, and atomically rename into `target`.
pub(super) fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), Error> {
    assert!(!target.as_os_str().is_empty());
    let mut tmp = target.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp_path = PathBuf::from(tmp);
    let mut file = File::create(&tmp_path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp_path, target)?;
    assert!(target.exists());
    Ok(())
}

/// Hold exclusive writer access to the cache directory across ID allocation and orphan cleanup.
/// Lock the directory itself because all live metadata files can be atomically replaced.
pub(super) fn cache_writer(dir: &std::path::Path) -> Result<std::fs::File, Error> {
    #[cfg(not(windows))]
    {
        let handle = std::fs::File::open(dir)?;
        handle.try_lock().map_err(|error| {
            Error::Storage(format!("cannot lock cache {}: {error}", dir.display()))
        })?;
        Ok(handle)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_ADD_FILE: u32 = 0x0000_0002;
        const SHARE_READ_DELETE: u32 = 0x0000_0001 | 0x0000_0004;
        const BACKUP_SEMANTICS: u32 = 0x0200_0000;
        // Require write-entry permission on the directory while excluding FILE_SHARE_WRITE so a
        // second writer fails with sharing violation without needing DELETE permission on the dir.
        std::fs::OpenOptions::new()
            .access_mode(FILE_ADD_FILE)
            .share_mode(SHARE_READ_DELETE)
            .custom_flags(BACKUP_SEMANTICS)
            .open(dir)
            .map_err(|error| {
                Error::Storage(format!("cannot lock cache {}: {error}", dir.display()))
            })
    }
}

/// Flush directory rename entries to durable storage on Unix (no-op on platforms without dir sync).
pub(super) fn sync_dir(dir: &Path) -> Result<(), Error> {
    assert!(dir.is_dir());
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}
