//! Filesystem traversal runs on a blocking worker. Only names and directory-entry types are needed here.
use obj_core::Error;
use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

fn at(path: &Path, error: io::Error) -> Error {
    Error::Reader(format!("{}: {error}", path.display()))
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
                    .extension()
                    .is_some_and(|ext| extensions.iter().any(|e| e == ext))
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
