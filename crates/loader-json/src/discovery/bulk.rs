//! Enumerate Darwin directory entries using the name and vnode type from each packed record.
use super::{matches_extension, sort};
use std::{
    ffi::{CStr, OsStr, OsString},
    fs::OpenOptions,
    io,
    mem::{offset_of, size_of},
    os::{fd::AsRawFd, unix::ffi::OsStrExt, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
};

const ATTRIBUTES: u32 =
    libc::ATTR_CMN_RETURNED_ATTRS | libc::ATTR_CMN_NAME | libc::ATTR_CMN_OBJTYPE;
// Values of enum vtype in Darwin's sys/vnode.h.
const VREG: u32 = 1;
const VDIR: u32 = 2;

/// Packed Darwin record prefix for exactly ATTRIBUTES, in canonical attribute order.
/// All fields contain only integers, and all have alignment of at most four bytes.
#[repr(C)]
struct Entry {
    length: u32,
    returned: libc::attribute_set_t,
    name: libc::attrreference_t,
    kind: u32,
}

type Emit<'a> = dyn FnMut(&OsStr, bool) + 'a;

pub(super) fn walk(
    root: &Path,
    extensions: &[OsString],
    recursive: bool,
) -> Result<Vec<PathBuf>, (PathBuf, io::Error)> {
    let mut buffer = vec![0; 64 * 1024];
    let mut directories = vec![root.to_owned()];
    let mut files = Vec::new();
    while let Some(dir) = directories.pop() {
        visit(&dir, &mut buffer, &mut |name, is_dir| {
            if is_dir {
                if recursive {
                    directories.push(dir.join(name));
                }
            } else if matches_extension(Path::new(name), extensions) {
                files.push(dir.join(name));
            }
        })
        .map_err(|error| (dir, error))?;
    }
    sort(&mut files, recursive);
    Ok(files)
}

fn visit(dir: &Path, buffer: &mut [u8], emit: &mut Emit<'_>) -> io::Result<()> {
    let fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(dir)?;
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTRIBUTES,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    loop {
        // SAFETY: fd is live and both writable regions are valid for the duration of the call.
        let count = unsafe {
            libc::getattrlistbulk(
                fd.as_raw_fd(),
                (&raw mut attrs).cast(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                libc::FSOPT_PACK_INVAL_ATTRS.into(),
            )
        };
        match count {
            0 => return Ok(()),
            -1 => {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOSYS | libc::ENOTSUP | libc::EOPNOTSUPP)
                ) {
                    return Err(io::ErrorKind::Unsupported.into());
                }
                return Err(error);
            }
            n => unpack(buffer, n as usize, emit)?,
        }
    }
}

fn unpack(mut bytes: &[u8], count: usize, emit: &mut Emit<'_>) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid bulk directory record");
    for _ in 0..count {
        if bytes.len() < size_of::<Entry>() {
            return Err(invalid());
        }
        // SAFETY: the fixed prefix fits in bytes, contains only integer fields, and the
        // kernel does not promise Rust alignment for consecutive records.
        let entry = unsafe { bytes.as_ptr().cast::<Entry>().read_unaligned() };
        let (record, rest) = bytes
            .split_at_checked(entry.length as usize)
            .ok_or_else(invalid)?;
        bytes = rest;
        if record.len() < size_of::<Entry>() {
            return Err(invalid());
        }
        if entry.returned.commonattr & ATTRIBUTES != ATTRIBUTES {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let start = offset_of!(Entry, name)
            .checked_add_signed(entry.name.attr_dataoffset as isize)
            .filter(|start| *start >= size_of::<Entry>())
            .ok_or_else(invalid)?;
        let name = record
            .get(start..)
            .and_then(|tail| tail.get(..entry.name.attr_length as usize))
            .and_then(|name| CStr::from_bytes_with_nul(name).ok())
            .ok_or_else(invalid)?
            .to_bytes();
        if name.is_empty() || name.contains(&b'/') || matches!(name, b"." | b"..") {
            return Err(invalid());
        }
        if matches!(entry.kind, VREG | VDIR) {
            emit(OsStr::from_bytes(name), entry.kind == VDIR);
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "bulk.test.rs"]
mod tests;
