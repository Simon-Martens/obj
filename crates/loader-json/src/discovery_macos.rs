//! Fast macOS directory metadata discovery backed by `getattrlistbulk(2)`.
//!
//! Fetches `(name, objtype, crtime, modtime, datalength)` for hundreds of entries per syscall
//! without opening or `stat`ing individual files.
use obj_core::{
    Error,
    ingestion::{DiscoveredFile, FileVersion},
};
use std::{
    ffi::{CString, OsStr, OsString},
    fs, io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::{Path, PathBuf},
};

use super::{
    at,
    discovery_macos_parse::{
        ATTR_CMN_CRTIME, ATTR_CMN_ERROR, ATTR_CMN_MODTIME, ATTR_CMN_NAME, ATTR_CMN_OBJTYPE,
        ATTR_CMN_RETURNED_ATTRS, ATTR_FILE_DATALENGTH, ENOENT_MACOS, ParsedEntry, VDIR, VREG,
        parse_bulk_buffer,
    },
    has_matching_extension,
};

/// 128 KiB reusable buffer stored as `Vec<u64>` for natural 8-byte alignment.
const BULK_BUFFER_BYTES: usize = 128 * 1024;
const BULK_BUFFER_WORDS: usize = BULK_BUFFER_BYTES / std::mem::size_of::<u64>();

const _: () = {
    assert!(BULK_BUFFER_BYTES == 128 * 1024);
    assert!(BULK_BUFFER_BYTES.is_multiple_of(std::mem::size_of::<u64>()));
    assert!(ATTR_CMN_NAME == libc::ATTR_CMN_NAME);
    assert!(ATTR_CMN_OBJTYPE == libc::ATTR_CMN_OBJTYPE);
    assert!(ATTR_CMN_CRTIME == libc::ATTR_CMN_CRTIME);
    assert!(ATTR_CMN_MODTIME == libc::ATTR_CMN_MODTIME);
    assert!(ATTR_CMN_RETURNED_ATTRS == libc::ATTR_CMN_RETURNED_ATTRS);
    assert!(ATTR_FILE_DATALENGTH == libc::ATTR_FILE_DATALENGTH);
    assert!(ENOENT_MACOS == libc::ENOENT as u32);
    assert!(std::mem::size_of::<libc::attribute_set_t>() == 20);
    assert!(std::mem::size_of::<libc::attrreference_t>() == 8);
    assert!(std::mem::size_of::<libc::timespec>() == 16);
    assert!(std::mem::size_of::<libc::off_t>() == 8);
};

fn build_attrlist() -> libc::attrlist {
    let list = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS
            | libc::ATTR_CMN_NAME
            | ATTR_CMN_ERROR
            | libc::ATTR_CMN_OBJTYPE
            | libc::ATTR_CMN_CRTIME
            | libc::ATTR_CMN_MODTIME,
        volattr: 0,
        dirattr: 0,
        fileattr: libc::ATTR_FILE_DATALENGTH,
        forkattr: 0,
    };
    assert_eq!(list.bitmapcount, 5);
    assert_ne!(list.commonattr & libc::ATTR_CMN_RETURNED_ATTRS, 0);
    list
}

fn open_dir_fd(dir: &Path) -> Result<OwnedFd, Error> {
    let raw = dir.as_os_str().as_bytes();
    assert!(!raw.is_empty());
    let c_path = CString::new(raw)
        .map_err(|_| Error::Reader(format!("{}: interior NUL byte in path", dir.display())))?;
    // SAFETY: `c_path` is a valid NUL-terminated path and `O_RDONLY | O_DIRECTORY | O_CLOEXEC`
    // opens an immutable directory descriptor; the returned FD is immediately wrapped in `OwnedFd`.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(at(dir, io::Error::last_os_error()));
    }
    assert!(fd >= 0);
    // SAFETY: `fd` is a valid newly opened file descriptor owned exclusively by this function.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn fallback_file_version(path: &Path) -> Result<Option<FileVersion>, Error> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(at(path, err)),
    };
    let modified = meta.modified().map_err(|e| at(path, e))?;
    assert!(meta.is_file());
    Ok(Some(FileVersion {
        len: meta.len(),
        modified,
        created: meta.created().ok(),
    }))
}

fn handle_parsed_entry(
    dir: &Path,
    entry: ParsedEntry<'_>,
    extensions: &[OsString],
    recursive: bool,
    directories: &mut Vec<PathBuf>,
    out: &mut Vec<DiscoveredFile>,
) -> Result<(), Error> {
    if entry.entry_error != 0 {
        if entry.entry_error == ENOENT_MACOS {
            return Ok(());
        }
        return Err(at(
            dir,
            io::Error::from_raw_os_error(entry.entry_error as i32),
        ));
    }
    if entry.name.is_empty() || entry.name == b"." || entry.name == b".." {
        return Ok(());
    }
    let name_os = OsStr::from_bytes(entry.name);
    if entry.obj_type == VDIR {
        if recursive {
            directories.push(dir.join(name_os));
        }
        return Ok(());
    }
    if entry.obj_type != VREG || !has_matching_extension(name_os, extensions) {
        return Ok(());
    }
    let path = dir.join(name_os);
    let version = match (entry.data_len, entry.modified) {
        (Some(len), Some(modified)) => FileVersion {
            len,
            modified,
            created: entry.created,
        },
        _ => match fallback_file_version(&path)? {
            Some(v) => v,
            None => return Ok(()),
        },
    };
    assert!(!path.as_os_str().is_empty());
    out.push(DiscoveredFile { path, version });
    Ok(())
}

fn scan_directory_bulk(
    dir: &Path,
    extensions: &[OsString],
    recursive: bool,
    buf_words: &mut [u64],
    directories: &mut Vec<PathBuf>,
    out: &mut Vec<DiscoveredFile>,
) -> Result<(), Error> {
    let fd = open_dir_fd(dir)?;
    let mut attrlist = build_attrlist();
    let buf_bytes = std::mem::size_of_val(buf_words);
    assert_eq!(buf_bytes, BULK_BUFFER_BYTES);
    loop {
        // SAFETY: `fd` is a valid open directory FD, `attrlist` is an initialized `libc::attrlist`,
        // and `buf_words` points to `buf_bytes` writable bytes owned exclusively by this thread.
        let count = unsafe {
            libc::getattrlistbulk(
                fd.as_raw_fd(),
                (&mut attrlist as *mut libc::attrlist).cast(),
                buf_words.as_mut_ptr().cast(),
                buf_bytes,
                0,
            )
        };
        if count == 0 {
            break;
        }
        if count < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(at(dir, err));
        }
        // SAFETY: `buf_words` is initialized (`0u64`-filled) and lives for the duration of this
        // slice borrow; `getattrlistbulk` wrote valid packed entry bytes into the prefix.
        let raw_slice =
            unsafe { std::slice::from_raw_parts(buf_words.as_ptr().cast::<u8>(), buf_bytes) };
        parse_bulk_buffer(raw_slice, count as usize, |entry| {
            handle_parsed_entry(dir, entry, extensions, recursive, directories, out)
        })?;
    }
    Ok(())
}

/// Walk `directory` using macOS `getattrlistbulk(2)` to collect matching regular file metadata
/// without opening individual files. Skips symlinks to match portable `discovery::walk`.
pub(super) fn walk_metadata(
    directory: PathBuf,
    extensions: &[OsString],
    recursive: bool,
) -> Result<Vec<DiscoveredFile>, Error> {
    assert!(!directory.as_os_str().is_empty());
    let mut directories = vec![directory];
    let mut buf_words = vec![0u64; BULK_BUFFER_WORDS];
    let mut out = Vec::new();
    while let Some(dir) = directories.pop() {
        scan_directory_bulk(
            &dir,
            extensions,
            recursive,
            &mut buf_words,
            &mut directories,
            &mut out,
        )?;
    }
    assert!(directories.is_empty());
    Ok(out)
}
