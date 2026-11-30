//! Filesystem traversal runs on a blocking worker. Only names and directory-entry types are needed here.
use obj_core::Error;
#[cfg(any(not(target_os = "macos"), test))]
use obj_core::ingestion::{DiscoveredFile, FileVersion};
use std::{
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
};

#[cfg(target_os = "macos")]
#[path = "discovery_macos.rs"]
pub(super) mod discovery_macos;
#[cfg(any(target_os = "macos", test))]
#[path = "discovery_macos_parse.rs"]
pub(super) mod discovery_macos_parse;

#[cfg(any(not(target_os = "macos"), test))]
const STAT_PARALLEL_THRESHOLD: usize = 256;
#[cfg(any(not(target_os = "macos"), test))]
const STAT_WORKERS_MAX: usize = 16;

#[cfg(any(not(target_os = "macos"), test))]
const _: () = {
    assert!(STAT_PARALLEL_THRESHOLD > 0);
    assert!(STAT_WORKERS_MAX > 0);
};

pub(super) fn at(path: &Path, error: io::Error) -> Error {
    Error::Reader(format!("{}: {error}", path.display()))
}

/// Match a filename's final extension case-sensitively against `extensions`.
pub(super) fn has_matching_extension(name: &OsStr, extensions: &[OsString]) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|ext| extensions.iter().any(|e| e == ext))
}

pub(super) fn walk(
    directory: PathBuf,
    extensions: &[OsString],
    recursive: bool,
    mut emit: impl FnMut(PathBuf) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut directories = vec![directory];

    while let Some(dir) = directories.pop() {
        for entry in fs::read_dir(&dir).map_err(|e| at(&dir, e))? {
            let entry = entry.map_err(|e| at(&dir, e))?;
            let path = entry.path();
            let kind = entry.file_type().map_err(|e| at(&path, e))?;
            if kind.is_dir() && recursive {
                directories.push(path);
            } else if kind.is_file()
                && path
                    .file_name()
                    .is_some_and(|name| has_matching_extension(name, extensions))
            {
                emit(path)?;
            }
        }
    }
    Ok(())
}

pub(super) fn files(
    directory: PathBuf,
    extensions: &[OsString],
    recursive: bool,
) -> Result<Vec<PathBuf>, Error> {
    let mut files = vec![];
    walk(directory, extensions, recursive, |path| {
        files.push(path);
        Ok(())
    })?;
    files.sort_unstable();
    Ok(files)
}

#[cfg(any(not(target_os = "macos"), test))]
fn stat_chunk(paths: &[PathBuf]) -> Result<Vec<DiscoveredFile>, Error> {
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        let meta = match fs::metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(at(path, error)),
        };
        let modified = meta.modified().map_err(|e| at(path, e))?;
        out.push(DiscoveredFile {
            path: path.clone(),
            version: FileVersion {
                len: meta.len(),
                modified,
                created: meta.created().ok(),
            },
        });
    }
    assert!(out.len() <= paths.len());
    Ok(out)
}

/// Portable directory walk + parallel `fs::metadata` collection used on non-macOS platforms
/// and as the parity reference in macOS tests.
#[cfg(any(not(target_os = "macos"), test))]
pub(super) fn walk_metadata(
    directory: PathBuf,
    extensions: &[OsString],
    recursive: bool,
) -> Result<Vec<DiscoveredFile>, Error> {
    let mut paths = Vec::new();
    walk(directory, extensions, recursive, |path| {
        paths.push(path);
        Ok(())
    })?;
    if paths.len() <= STAT_PARALLEL_THRESHOLD {
        return stat_chunk(&paths);
    }
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, STAT_WORKERS_MAX);
    let chunk_size = paths.len().div_ceil(workers).max(1);
    assert!(chunk_size > 0);
    let parts = std::thread::scope(|scope| {
        let handles: Vec<_> = paths
            .chunks(chunk_size)
            .map(|chunk| scope.spawn(move || stat_chunk(chunk)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("metadata stat worker panicked"))
            .collect::<Result<Vec<_>, Error>>()
    })?;
    let mut out = Vec::with_capacity(paths.len());
    for part in parts {
        out.extend(part);
    }
    assert!(out.len() <= paths.len());
    Ok(out)
}

#[cfg(test)]
#[path = "discovery_macos.test.rs"]
mod discovery_macos_tests;
