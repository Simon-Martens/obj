//! Filesystem traversal runs on a blocking worker. Discovery only reads metadata.
use obj_core::Error;
use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    thread,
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
                // Windows returns the length in the directory entry itself.
                let len = if cfg!(windows) {
                    entry.metadata().map_err(|e| at(&path, e))?.len()
                } else {
                    0
                };
                files.push((path, len));
            }
        }
    }
    if recursive {
        files.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    } else {
        // Siblings share every component except their filename.
        files.sort_unstable_by(|(a, _), (b, _)| a.as_os_str().cmp(b.as_os_str()));
    }
    if !cfg!(windows) {
        set_lengths(&mut files)?;
    }
    Ok(files)
}

// Keep small directories on the calling blocking thread. Workers fill disjoint slots,
// so metadata completion order never changes the discovery ordinals.
fn set_lengths(files: &mut [(PathBuf, u64)]) -> Result<(), Error> {
    const MIN_PER_WORKER: usize = 1024;
    let fill = |chunk: &mut [(PathBuf, u64)]| -> Result<(), Error> {
        for (path, len) in chunk {
            *len = fs::symlink_metadata(path.as_path())
                .map_err(|e| at(path, e))?
                .len();
        }
        Ok(())
    };
    if files.len() < 2 * MIN_PER_WORKER {
        return fill(files);
    }
    let workers = thread::available_parallelism()
        .map_or(1, usize::from)
        .min(files.len() / MIN_PER_WORKER);
    let count = files.len().div_ceil(workers);
    thread::scope(|scope| {
        let mut chunks = files.chunks_mut(count);
        let first = chunks.next().unwrap();
        let handles = chunks
            .map(|chunk| thread::Builder::new().spawn_scoped(scope, move || fill(chunk)))
            .collect::<io::Result<Vec<_>>>()?;
        fill(first)?;
        for handle in handles {
            handle
                .join()
                .map_err(|_| Error::Reader("JSON metadata worker panicked".into()))??;
        }
        Ok(())
    })
}
