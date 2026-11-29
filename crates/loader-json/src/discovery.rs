//! Filesystem traversal runs on a blocking worker. Discovery only reads metadata.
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
) -> Result<Vec<(PathBuf, u64)>, Error> {
    let mut directories = vec![directory];
    let mut files = Vec::new();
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
                let len = entry.metadata().map_err(|e| at(&path, e))?.len();
                files.push((path, len));
            }
        }
    }
    files.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    Ok(files)
}
