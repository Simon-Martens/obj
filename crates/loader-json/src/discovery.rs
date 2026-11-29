//! Filesystem traversal runs on a blocking worker. File versions come from the opened handles.
#[cfg(all(target_os = "macos", feature = "macos-bulk-discovery"))]
mod bulk;

use obj_core::Error;
use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

fn at(path: &Path, error: io::Error) -> Error {
    Error::Reader(format!("{}: {error}", path.display()))
}

pub(super) fn files(
    directory: PathBuf,
    extensions: &[OsString],
    recursive: bool,
) -> Result<Vec<PathBuf>, Error> {
    #[cfg(all(target_os = "macos", feature = "macos-bulk-discovery"))]
    match bulk::walk(&directory, extensions, recursive) {
        // Restart with fresh directory handles and empty results on unsupported volumes.
        Err((_, e)) if e.kind() == io::ErrorKind::Unsupported => {}
        Err((dir, e)) => return Err(at(&dir, e)),
        Ok(paths) => return Ok(paths),
    }
    let mut directories = vec![directory];
    let mut files = Vec::new();
    while let Some(dir) = directories.pop() {
        for entry in fs::read_dir(&dir).map_err(|e| at(&dir, e))? {
            let entry = entry.map_err(|e| at(&dir, e))?;
            let path = entry.path();
            let kind = entry.file_type().map_err(|e| at(&path, e))?;
            if kind.is_dir() && recursive {
                directories.push(path);
            } else if kind.is_file() && matches_extension(&path, extensions) {
                files.push(path);
            }
        }
    }
    sort(&mut files, recursive);
    Ok(files)
}

fn matches_extension(path: &Path, extensions: &[OsString]) -> bool {
    path.extension()
        .is_some_and(|ext| extensions.iter().any(|e| e == ext))
}

fn sort(files: &mut [PathBuf], recursive: bool) {
    if recursive {
        files.sort_unstable();
    } else {
        // Siblings share every component except their filename.
        files.sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    }
}
