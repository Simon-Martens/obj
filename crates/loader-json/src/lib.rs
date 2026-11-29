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
    ingestion::{Candidates, Discovery, FileInput, ScanQuery},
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

    async fn discover(&self, out: &mut Discovery) -> Result<(), Error> {
        let (directory, extensions, recursive) = (
            self.directory.clone(),
            self.extensions.clone(),
            self.recursive,
        );
        let files = tokio::task::spawn_blocking(move || {
            discovery::files(directory, &extensions, recursive)
        })
        .await
        .map_err(|e| Error::Reader(format!("JSON discovery worker: {e}")))??;
        out.reserve(files.len(), files.len());
        for (path, len) in files {
            out.push(&path, 0..len)?;
        }
        Ok(())
    }

    async fn open<T: Send>(
        &self,
        input: FileInput<'_>,
        _: &mut String,
        emit: impl FnOnce(&str, &dyn Record) -> Result<T, Error> + Send,
    ) -> Result<T, Error> {
        let row = parse(input.path, input.bytes)?;
        emit(self.id(input.path)?, &row)
    }

    async fn scan(
        &self,
        query: ScanQuery<'_>,
        candidates: Candidates<'_>,
        scratch: &mut String,
        matched: &mut [bool],
    ) -> Result<(), Error> {
        for ((hit, bytes), result) in candidates.iter().zip(matched) {
            let row = parse(hit.path, bytes)?;
            *result = match query.text {
                Some(text) => scan::matches(text, &row, scratch)?,
                None => query.matches_record(&row, scratch)?,
            };
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "loader.test.rs"]
mod tests;
