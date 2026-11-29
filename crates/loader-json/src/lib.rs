//! Load one JSON value per file into an obj collection.
//!
//! ```no_run
//! use obj_core::{BuildOptions, Path, PathStep, Settings};
//! use obj_loader_json::JsonLoader;
//! # async fn run() -> Result<(), obj_core::Error> {
//! let schema = Settings {
//!     fields: vec![Path(vec![PathStep::Key("year".into())])],
//!     auto_fts: true,
//! };
//! let collection = JsonLoader::new("records")?.recursive(true)
//!     .extensions(["json", "*.record"])?.load(schema, BuildOptions::default()).await?;
//! # Ok(()) }
//! ```
mod discovery;
mod scan;

use obj_core::{
    BuildOptions, Error, FileCollection, FileLoader, Record, Settings,
    helpers::json_from_slice,
    ingestion::{FileInput, ScanQuery, ScanResult},
};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

/// Collection source. Each matching regular file supplies one record in relative-path order.
/// The ID is its UTF-8 relative path with the final extension removed.
pub struct JsonLoader {
    directory: PathBuf,
    recursive: bool,
    extensions: Vec<OsString>,
}

impl JsonLoader {
    /// Discover immediate children with the case-sensitive extension `.json`.
    pub fn new(directory: impl AsRef<Path>) -> Result<Self, Error> {
        Ok(Self {
            directory: std::path::absolute(directory)?,
            recursive: false,
            extensions: vec!["json".into()],
        })
    }

    /// Include matching files in subdirectories. Discovery skips symlink entries.
    pub fn recursive(mut self, recursive: bool) -> Self {
        self.recursive = recursive;
        self
    }

    /// Replace the extension list. Accepts suffixes written as `json`, `.json`, or `*.json`.
    pub fn extensions(
        mut self,
        extensions: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Result<Self, Error> {
        self.extensions.clear();
        for extension in extensions {
            let extension = extension.as_ref();
            let suffix = extension
                .strip_prefix("*.")
                .or_else(|| extension.strip_prefix('.'))
                .unwrap_or(extension);
            if suffix.is_empty() || suffix.contains(['.', '*', '?', '/', '\\']) {
                return Err(Error::Reader(format!(
                    "invalid file extension {extension:?}"
                )));
            }
            self.extensions.push(suffix.into());
        }
        Ok(self)
    }

    /// Apply the schema's indexed paths and whole-record FTS setting on the current Tokio runtime.
    pub async fn load(
        self,
        schema: Settings,
        options: BuildOptions,
    ) -> Result<FileCollection<Self>, Error> {
        #[cfg(all(feature = "macos-ready-queue", target_os = "macos"))]
        {
            FileCollection::build_single_record_queued(self, schema, options, |loader, src| {
                Ok((loader.id(src.path)?.into(), parse(src.path, src.bytes)?))
            })
            .await
        }
        #[cfg(not(all(feature = "macos-ready-queue", target_os = "macos")))]
        FileCollection::build(self, schema, options).await
    }

    fn id<'a>(&self, path: &'a Path) -> Result<&'a str, Error> {
        let relative = path
            .strip_prefix(&self.directory)
            .ok()
            .and_then(Path::to_str);
        relative
            .and_then(|name| name.rsplit_once('.'))
            .map(|(stem, _)| stem)
            .ok_or_else(|| Error::Reader(format!("invalid JSON record path {}", path.display())))
    }
}

fn parse(path: &Path, bytes: &[u8]) -> Result<serde_json::Value, Error> {
    json_from_slice(bytes).map_err(|e| Error::Reader(format!("{}: {e}", path.display())))
}

impl FileLoader for JsonLoader {
    type Scratch = String;

    async fn files(&self) -> Result<Vec<PathBuf>, Error> {
        let (directory, extensions, recursive) = (
            self.directory.clone(),
            self.extensions.clone(),
            self.recursive,
        );
        tokio::task::spawn_blocking(move || discovery::files(directory, &extensions, recursive))
            .await
            .map_err(|e| Error::Reader(format!("JSON directory worker: {e}")))?
    }
    async fn records(
        &self,
        input: FileInput<'_>,
        _: &mut String,
        mut emit: impl FnMut(std::ops::Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        let row = parse(input.path, input.bytes)?;
        emit(0..input.version.len, self.id(input.path)?, &row)
    }

    async fn scan(
        &self,
        query: ScanQuery<'_>,
        bytes: &[u8],
        scratch: &mut String,
    ) -> Result<ScanResult, Error> {
        let row = parse(query.hit().path, bytes)?;
        query.evaluate_with_text(&row, scratch, |finder, buf| {
            scan::matches(finder, &row, buf)
        })
    }
}

#[cfg(test)]
#[path = "loader.test.rs"]
mod tests;
