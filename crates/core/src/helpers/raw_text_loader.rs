//! Plain-text file discovery, record boundaries, and persisted loader settings.
use super::{RawTextRecord, is_likely_binary};
use crate::{
    Error, FileLoader, IndexLoader, Record,
    ingestion::{Discovery, FileHit, FileInput, ScanQuery, ScanResult, canonical_key},
};
use std::{
    ffi::OsString,
    fmt::Write,
    ops::Range,
    path::{Path, PathBuf},
};

const RAW_TEXT_LOADER_CONFIG_VERSION: u8 = 1;

/// Record boundary policy for [`RawTextLoader`].
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Default, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum RawTextMode {
    /// Emit one record per file whose ID is its path relative to the loader's root directory.
    #[default]
    WholeFile,
    /// Emit one record per newline-delimited line (`<relative_path>:<1-based-line>`), stripping a
    /// trailing `\r` on read while preserving exact source byte ranges.
    Lines,
}

/// Built-in [`FileLoader`] and [`IndexLoader`] for plain-text directories.
///
/// Each record is exposed as a root UTF-8 string (`@root`) via [`RawTextRecord`], making logs,
/// notes, and source trees searchable with full-text queries, regexes, and catalog metadata filters.
/// Discovery skips symlink entries and by default skips binary files detected by
/// [`is_likely_binary`].
///
/// ```no_run
/// use obj_core::{BuildOptions, FileCollection, Query, Settings};
/// use obj_core::helpers::{RawTextLoader, RawTextMode};
///
/// # async fn run() -> Result<(), obj_core::Error> {
/// let loader = RawTextLoader::new("logs")?
///     .recursive(true)
///     .extensions(["log", "txt"])
///     .mode(RawTextMode::Lines);
/// let col = FileCollection::build(loader, Settings::new(), BuildOptions::default()).await?;
/// let page = col.query(Query::parse(r#""ERROR" && @file.size >= 1KB"#)?).collect().await?;
/// println!("matched {} lines", page.summary.total);
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RawTextLoader {
    directory: PathBuf,
    recursive: bool,
    extensions: Vec<OsString>,
    mode: RawTextMode,
    skip_binary: bool,
}

impl RawTextLoader {
    /// Create a loader indexing immediate regular files under `directory` in
    /// [`RawTextMode::WholeFile`] mode while skipping likely binary files.
    pub fn new(directory: impl AsRef<Path>) -> Result<Self, Error> {
        let path = std::path::absolute(directory)?;
        Ok(Self {
            directory: canonical_key(&path).into_owned(),
            recursive: false,
            extensions: Vec::new(),
            mode: RawTextMode::WholeFile,
            skip_binary: true,
        })
    }

    /// Recurse into subdirectories when `true` (default `false`; symlinks are skipped).
    pub fn recursive(mut self, recursive: bool) -> Self {
        self.recursive = recursive;
        self
    }

    /// Filter to exact, case-sensitive file extensions without a leading dot (empty matches all).
    pub fn extensions(mut self, extensions: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        self.extensions = extensions.into_iter().map(Into::into).collect();
        self
    }

    /// Choose whether each file emits a single record or one record per line.
    pub fn mode(mut self, mode: RawTextMode) -> Self {
        self.mode = mode;
        self
    }

    /// Skip files containing a NUL byte in their first 8 KiB when `true` (default `true`).
    pub fn skip_binary(mut self, skip_binary: bool) -> Self {
        self.skip_binary = skip_binary;
        self
    }

    fn discover_paths(&self, sender: &Discovery) -> Result<(), Error> {
        const BATCH: usize = 64;
        let mut files = Vec::with_capacity(BATCH);
        let mut directories = vec![self.directory.clone()];
        while let Some(dir) = directories.pop() {
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() && self.recursive {
                    directories.push(entry.path());
                } else if kind.is_file() {
                    let path = entry.path();
                    if self.extensions.is_empty()
                        || path
                            .extension()
                            .is_some_and(|ext| self.extensions.iter().any(|e| e == ext))
                    {
                        files.push(path);
                        if files.len() == BATCH {
                            sender.blocking_send(std::mem::replace(
                                &mut files,
                                Vec::with_capacity(BATCH),
                            ))?;
                        }
                    }
                }
            }
        }
        if !files.is_empty() {
            sender.blocking_send(files)?;
        }
        Ok(())
    }

    fn text<'a>(&self, bytes: &'a [u8]) -> RawTextRecord<'a> {
        let bytes = match self.mode {
            RawTextMode::Lines => bytes.strip_suffix(b"\r").unwrap_or(bytes),
            RawTextMode::WholeFile => bytes,
        };
        RawTextRecord::new(bytes)
    }

    fn emit_records(
        &self,
        bytes: &[u8],
        id: &str,
        scratch: &mut String,
        mut emit: impl FnMut(Range<u64>, &str, &dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if self.skip_binary && is_likely_binary(bytes) {
            return Ok(());
        }
        if self.mode == RawTextMode::WholeFile {
            return emit(0..bytes.len() as u64, id, &self.text(bytes));
        }

        // Include CR in the stored range so byte delivery reproduces the source exactly.
        scratch.clear();
        scratch.push_str(id);
        scratch.push(':');
        let prefix = scratch.len();
        let mut start = 0;
        let final_end = (!bytes.is_empty() && !bytes.ends_with(b"\n")).then_some(bytes.len());
        for (i, end) in memchr::memchr_iter(b'\n', bytes)
            .chain(final_end)
            .enumerate()
        {
            scratch.truncate(prefix);
            write!(scratch, "{}", i + 1).expect("writing to a String is infallible");
            emit(
                start as u64..end as u64,
                scratch,
                &self.text(&bytes[start..end]),
            )?;
            start = end + 1;
        }
        Ok(())
    }
}

impl FileLoader for RawTextLoader {
    type Scratch = crate::TextScratch;
    fn metadata_root(&self) -> Option<&Path> {
        Some(&self.directory)
    }

    fn path_order(&self) -> bool {
        true
    }

    async fn discover(&self, sender: Discovery) -> Result<(), Error> {
        let loader = self.clone();
        // A full discovery channel can block. Keep Tokio's blocking pool available for readers.
        let (finished, result) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("raw-text-discovery".into())
            .spawn(move || {
                let _ = finished.send(loader.discover_paths(&sender));
            })?;
        result.await.map_err(|e| Error::Storage(e.to_string()))?
    }

    async fn records(
        &self,
        input: FileInput<'_>,
        scratch: &mut Self::Scratch,
        emit: impl FnMut(Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        let path = canonical_key(input.path);
        let id = path.strip_prefix(&self.directory).map_err(|_| {
            Error::Reader(format!(
                "path outside raw text directory: {}",
                path.display()
            ))
        })?;
        self.emit_records(
            input.bytes,
            &id.to_string_lossy(),
            scratch.format_mut(),
            emit,
        )
    }

    async fn inline_records(
        &self,
        id: &str,
        input: FileInput<'_>,
        scratch: &mut Self::Scratch,
        emit: impl FnMut(Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        self.emit_records(input.bytes, id, scratch.format_mut(), emit)
    }

    fn decode(
        &self,
        _: FileHit<'_>,
        bytes: &[u8],
        _: &mut Self::Scratch,
        emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        emit(&self.text(bytes))
    }

    async fn scan(
        &self,
        query: ScanQuery<'_>,
        bytes: &[u8],
        scratch: &mut Self::Scratch,
    ) -> Result<ScanResult, Error> {
        query.evaluate(&self.text(bytes), scratch)
    }
}

impl IndexLoader for RawTextLoader {
    fn source_dir(&self) -> &Path {
        &self.directory
    }

    fn encode_config(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        let push_len = |out: &mut Vec<u8>, n| {
            let len = u32::try_from(n)
                .map_err(|_| Error::Storage("raw extension list too large".into()))?;
            out.extend_from_slice(&len.to_le_bytes());
            Ok::<_, Error>(())
        };
        out.extend_from_slice(&[
            RAW_TEXT_LOADER_CONFIG_VERSION,
            u8::from(self.mode == RawTextMode::Lines),
            self.recursive.into(),
            self.skip_binary.into(),
        ]);
        push_len(out, self.extensions.len())?;
        for ext in &self.extensions {
            let text = ext
                .to_str()
                .ok_or_else(|| Error::Storage("non-UTF-8 raw text extension".into()))?;
            push_len(out, text.len())?;
            out.extend_from_slice(text.as_bytes());
        }
        Ok(())
    }

    fn decode_config(source_dir: PathBuf, config: &[u8]) -> Result<Self, Error> {
        let invalid = || Error::Storage("invalid raw text loader config".into());
        let [
            RAW_TEXT_LOADER_CONFIG_VERSION,
            mode @ 0..=1,
            recursive @ 0..=1,
            skip @ 0..=1,
            tail @ ..,
        ] = config
        else {
            return Err(invalid());
        };
        let mode = if *mode == 0 {
            RawTextMode::WholeFile
        } else {
            RawTextMode::Lines
        };
        let mut loader = Self::new(source_dir)?
            .mode(mode)
            .recursive(*recursive != 0)
            .skip_binary(*skip != 0);
        let mut tail = tail;
        let count = config_len(&mut tail).ok_or_else(invalid)?;
        if count > tail.len() / 4 {
            return Err(invalid());
        }
        for _ in 0..count {
            let len = config_len(&mut tail).ok_or_else(invalid)?;
            let bytes = tail.split_off(..len).ok_or_else(invalid)?;
            loader
                .extensions
                .push(std::str::from_utf8(bytes).map_err(|_| invalid())?.into());
        }
        if !tail.is_empty() {
            return Err(invalid());
        }
        Ok(loader)
    }
}

fn config_len(bytes: &mut &[u8]) -> Option<usize> {
    Some(u32::from_le_bytes(*bytes.split_off(..4)?.as_array()?) as usize)
}
