//! Filesystem traversal runs on a blocking worker. File versions come from the opened handles.
#[cfg(all(target_os = "macos", feature = "macos-bulk-discovery"))]
mod bulk;

use obj_core::Error;
use std::{
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
};

pub(super) fn files(
    directory: PathBuf,
    extensions: &[OsString],
    recursive: bool,
) -> Result<Vec<PathBuf>, Error> {
    #[cfg(all(target_os = "macos", feature = "macos-bulk-discovery"))]
    {
        let mut buffer = vec![0; 64 * 1024];
        match walk(&directory, extensions, recursive, |dir, emit| {
            bulk::visit(dir, &mut buffer, emit)
        }) {
            // Some volumes cannot supply the requested attributes. Restart with fresh directory
            // handles and empty results, including if earlier directories were already visited.
            Err((_, e)) if e.kind() == io::ErrorKind::Unsupported => {}
            result => return result.map_err(at),
        }
    }
    walk(&directory, extensions, recursive, portable).map_err(at)
}

fn at((dir, error): (PathBuf, io::Error)) -> Error {
    Error::Reader(format!("{}: {error}", dir.display()))
}

// Only regular files and directories reach the collector. Symlinks are skipped.
type Emit<'a> = dyn FnMut(&OsStr, bool) + 'a;

fn portable(dir: &Path, emit: &mut Emit<'_>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_file() || kind.is_dir() {
            emit(&entry.file_name(), kind.is_dir());
        }
    }
    Ok(())
}

fn walk(
    root: &Path,
    extensions: &[OsString],
    recursive: bool,
    mut visit: impl FnMut(&Path, &mut Emit<'_>) -> io::Result<()>,
) -> Result<Vec<PathBuf>, (PathBuf, io::Error)> {
    let mut directories = vec![root.to_owned()];
    let mut files = Vec::new();
    while let Some(dir) = directories.pop() {
        visit(&dir, &mut |name, is_dir| {
            if is_dir {
                if recursive {
                    directories.push(dir.join(name));
                }
            } else if Path::new(name)
                .extension()
                .is_some_and(|ext| extensions.iter().any(|e| e == ext))
            {
                files.push(dir.join(name));
            }
        })
        .map_err(|error| (dir, error))?;
    }
    if recursive {
        files.sort_unstable();
    } else {
        // Siblings share every component except their filename.
        files.sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    }
    Ok(files)
}
