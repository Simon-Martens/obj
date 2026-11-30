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
const NANOS_PER_SEC: u32 = 1_000_000_000;

const _: () = {
    assert!(FNV_OFFSET_BASIS != 0);
    assert!(FNV_PRIME != 0);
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

/// Deterministic 64-bit hash over `Settings.fields`, `Settings.auto_fts`, and `path_order`.
pub(super) fn schema_hash(settings: &Settings, path_order: bool) -> u64 {
    let mut buf = Vec::new();
    buf.push(u8::from(settings.auto_fts));
    buf.push(u8::from(path_order));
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
    assert!(!buf.is_empty());
    fnv1a_64(&buf)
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

pub(super) fn bytes_to_arc_path(bytes: &[u8]) -> Result<std::sync::Arc<Path>, Error> {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        Ok(std::sync::Arc::<Path>::from(Path::new(OsStr::from_bytes(
            bytes,
        ))))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes)
            .map(|s| std::sync::Arc::<Path>::from(Path::new(s)))
            .map_err(|_| Error::Storage("invalid UTF-8 path in persisted file".into()))
    }
}

/// Write `bytes` to a sibling `.tmp` file, sync if requested, and atomically rename into `target`.
pub(super) fn write_atomic(target: &Path, bytes: &[u8], sync: bool) -> Result<(), Error> {
    assert!(!target.as_os_str().is_empty());
    let mut tmp = target.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp_path = PathBuf::from(tmp);
    let mut file = File::create(&tmp_path)?;
    file.write_all(bytes)?;
    if sync {
        file.sync_all()?;
    }
    drop(file);
    fs::rename(&tmp_path, target)?;
    assert!(target.exists());
    Ok(())
}
