//! Pure-Rust binary parser for macOS `getattrlistbulk(2)` entry buffers.
//!
//! Compiled on macOS (for live `getattrlistbulk` syscalls) and under `#[cfg(test)]` on all
//! platforms so the exact Apple XNU ABI layout can be unit-tested everywhere without `unsafe`.
use obj_core::Error;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Apple `<sys/attr.h>` bitmasks matching `libc` on macOS.
pub(super) const ATTR_CMN_NAME: u32 = 0x0000_0001;
pub(super) const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
pub(super) const ATTR_CMN_CRTIME: u32 = 0x0000_0200;
pub(super) const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
pub(super) const ATTR_CMN_ERROR: u32 = 0x2000_0000;
pub(super) const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
pub(super) const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;

/// Apple `<sys/vnode.h>` `enum vtype` discriminants for `fsobj_type_t`.
pub(super) const VREG: u32 = 1;
pub(super) const VDIR: u32 = 2;
#[cfg(test)]
pub(super) const VLNK: u32 = 5;

/// macOS `ENOENT` value (`2` on Darwin) used to ignore entries concurrently unlinked.
pub(super) const ENOENT_MACOS: u32 = 2;

const NANOS_PER_SEC: i64 = 1_000_000_000;
const ENTRY_HEADER_BYTES: usize = 4 + 20;

const _: () = {
    assert!(ATTR_CMN_NAME == 0x0000_0001);
    assert!(ATTR_CMN_OBJTYPE == 0x0000_0008);
    assert!(ATTR_CMN_CRTIME == 0x0000_0200);
    assert!(ATTR_CMN_MODTIME == 0x0000_0400);
    assert!(ATTR_CMN_ERROR == 0x2000_0000);
    assert!(ATTR_CMN_RETURNED_ATTRS == 0x8000_0000);
    assert!(ATTR_FILE_DATALENGTH == 0x0000_0200);
    assert!(ENTRY_HEADER_BYTES == 24);
    assert!(VREG == 1 && VDIR == 2);
};

/// Decoded metadata for one directory entry returned by `getattrlistbulk(2)`.
#[derive(Debug, Eq, PartialEq)]
pub(super) struct ParsedEntry<'a> {
    pub entry_error: u32,
    pub name: &'a [u8],
    pub obj_type: u32,
    pub created: Option<SystemTime>,
    pub modified: Option<SystemTime>,
    pub data_len: Option<u64>,
}

/// Convert a POSIX 64-bit `(tv_sec, tv_nsec)` pair into `SystemTime`, handling pre-epoch dates.
pub(super) fn timespec_to_system_time(tv_sec: i64, tv_nsec: i64) -> Option<SystemTime> {
    if !(0..NANOS_PER_SEC).contains(&tv_nsec) {
        return None;
    }
    let nanos = tv_nsec as u32;
    assert!(nanos < NANOS_PER_SEC as u32);
    if tv_sec >= 0 {
        UNIX_EPOCH.checked_add(Duration::new(tv_sec as u64, nanos))
    } else if nanos == 0 {
        UNIX_EPOCH.checked_sub(Duration::new(tv_sec.unsigned_abs(), 0))
    } else {
        let secs = tv_sec.unsigned_abs().checked_sub(1)?;
        UNIX_EPOCH.checked_sub(Duration::new(secs, NANOS_PER_SEC as u32 - nanos))
    }
}

fn read_u32(slice: &[u8], pos: &mut usize) -> Result<u32, Error> {
    let end = pos
        .checked_add(4)
        .filter(|&e| e <= slice.len())
        .ok_or_else(|| Error::Reader("truncated getattrlistbulk u32 field".into()))?;
    let val = u32::from_ne_bytes(slice[*pos..end].try_into().unwrap());
    *pos = end;
    assert!(*pos <= slice.len());
    Ok(val)
}

fn read_i32(slice: &[u8], pos: &mut usize) -> Result<i32, Error> {
    let end = pos
        .checked_add(4)
        .filter(|&e| e <= slice.len())
        .ok_or_else(|| Error::Reader("truncated getattrlistbulk i32 field".into()))?;
    let val = i32::from_ne_bytes(slice[*pos..end].try_into().unwrap());
    *pos = end;
    assert!(*pos <= slice.len());
    Ok(val)
}

fn read_i64(slice: &[u8], pos: &mut usize) -> Result<i64, Error> {
    // Apple `getattrlist(2)` aligns all attributes (including 64-bit `off_t`/`timespec`) to
    // 4-byte boundaries, never 8-byte boundaries; `from_ne_bytes` reads safely at any alignment.
    let end = pos
        .checked_add(8)
        .filter(|&e| e <= slice.len())
        .ok_or_else(|| Error::Reader("truncated getattrlistbulk i64 field".into()))?;
    let val = i64::from_ne_bytes(slice[*pos..end].try_into().unwrap());
    *pos = end;
    assert!(*pos <= slice.len());
    Ok(val)
}

fn read_name_ref<'a>(entry: &'a [u8], pos: &mut usize) -> Result<&'a [u8], Error> {
    let ref_pos = *pos;
    let offset = read_i32(entry, pos)?;
    let length = read_u32(entry, pos)? as usize;
    let start = isize::try_from(ref_pos)
        .ok()
        .and_then(|base| base.checked_add(offset as isize))
        .and_then(|s| usize::try_from(s).ok())
        .ok_or_else(|| Error::Reader("invalid getattrlistbulk ATTR_CMN_NAME offset".into()))?;
    let end = start
        .checked_add(length)
        .filter(|&e| e <= entry.len())
        .ok_or_else(|| Error::Reader("out-of-bounds getattrlistbulk ATTR_CMN_NAME slice".into()))?;
    let mut name = &entry[start..end];
    while let Some(&0) = name.last() {
        name = &name[..name.len() - 1];
    }
    assert!(end <= entry.len());
    Ok(name)
}

/// Parse one variable-length `getattrlistbulk(2)` entry slice starting at its 4-byte length field.
///
/// Field layout follows Apple's `getattrlist(2)` / `getattrlistbulk(2)` specification:
/// `length (u32)`, `ATTR_CMN_RETURNED_ATTRS (attribute_set_t, 20 B)`, optional `ATTR_CMN_ERROR
/// (u32, immediately after returned attrs)`, then requested attributes in ascending bit order
/// (`ATTR_CMN_NAME`, `ATTR_CMN_OBJTYPE`, `ATTR_CMN_CRTIME`, `ATTR_CMN_MODTIME`,
/// `ATTR_FILE_DATALENGTH`), each 4-byte aligned.
pub(super) fn parse_single_entry(entry: &[u8]) -> Result<ParsedEntry<'_>, Error> {
    if entry.len() < ENTRY_HEADER_BYTES {
        return Err(Error::Reader(
            "truncated getattrlistbulk entry header".into(),
        ));
    }
    let mut pos = 4usize;
    let commonattr = read_u32(entry, &mut pos)?;
    let _volattr = read_u32(entry, &mut pos)?;
    let _dirattr = read_u32(entry, &mut pos)?;
    let fileattr = read_u32(entry, &mut pos)?;
    let _forkattr = read_u32(entry, &mut pos)?;
    assert_eq!(pos, ENTRY_HEADER_BYTES);

    if commonattr & ATTR_CMN_ERROR != 0 {
        let entry_error = read_u32(entry, &mut pos)?;
        if entry_error != 0 {
            return Ok(ParsedEntry {
                entry_error,
                name: &[],
                obj_type: 0,
                created: None,
                modified: None,
                data_len: None,
            });
        }
    }
    let name = if commonattr & ATTR_CMN_NAME != 0 {
        read_name_ref(entry, &mut pos)?
    } else {
        &[]
    };
    let obj_type = if commonattr & ATTR_CMN_OBJTYPE != 0 {
        read_u32(entry, &mut pos)?
    } else {
        0
    };
    let created = if commonattr & ATTR_CMN_CRTIME != 0 {
        let sec = read_i64(entry, &mut pos)?;
        let nsec = read_i64(entry, &mut pos)?;
        timespec_to_system_time(sec, nsec)
    } else {
        None
    };
    let modified = if commonattr & ATTR_CMN_MODTIME != 0 {
        let sec = read_i64(entry, &mut pos)?;
        let nsec = read_i64(entry, &mut pos)?;
        timespec_to_system_time(sec, nsec)
    } else {
        None
    };
    let data_len = if fileattr & ATTR_FILE_DATALENGTH != 0 {
        let raw = read_i64(entry, &mut pos)?;
        u64::try_from(raw).ok()
    } else {
        None
    };
    assert!(pos <= entry.len());
    Ok(ParsedEntry {
        entry_error: 0,
        name,
        obj_type,
        created,
        modified,
        data_len,
    })
}

/// Iterate `entry_count` variable-length entries packed into `buf` by `getattrlistbulk(2)`.
pub(super) fn parse_bulk_buffer<'a>(
    buf: &'a [u8],
    entry_count: usize,
    mut on_entry: impl FnMut(ParsedEntry<'a>) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut cursor = 0usize;
    for _ in 0..entry_count {
        let mut len_pos = cursor;
        let entry_len = read_u32(buf, &mut len_pos)? as usize;
        let entry_end = cursor
            .checked_add(entry_len)
            .filter(|&e| entry_len >= ENTRY_HEADER_BYTES && e <= buf.len())
            .ok_or_else(|| Error::Reader("invalid getattrlistbulk entry length".into()))?;
        let parsed = parse_single_entry(&buf[cursor..entry_end])?;
        on_entry(parsed)?;
        cursor = entry_end;
    }
    assert!(cursor <= buf.len());
    Ok(())
}
