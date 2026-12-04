//! Failed files are searchable independently of the structured catalog.
use super::{FileVersion, read};
use crate::{
    CaseSensitivity, Error,
    helpers::{TextFinder, scan_bytes},
    query::text::fold_into,
    storage::bigram::{Gram, folded_pairs, query_keys},
};
use std::{fs::File, path::Path, sync::Arc};

/// Classification of why a source file failed structured ingestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// Opening the file or reading its OS metadata failed.
    Open,
    /// Reading bytes from the opened file handle failed.
    Read,
    /// The loader failed to parse the file's contents.
    Parse,
    /// A parsed record violated schema or model invariants (e.g. invalid number or depth limit).
    Schema,
    /// The loader emitted an out-of-bounds or duplicate record byte range.
    InvalidRange,
}

/// Diagnostic recorded for a source file that failed structured ingestion.
///
/// When the file was readable (`Parse`, `Schema`, or `InvalidRange`), plain-text fallback
/// indexing covers valid UTF-8 spans of the original bytes (invalid byte sequences separate spans).
#[derive(Debug, Clone)]
pub struct FailedFile {
    /// Path of the failed source file.
    pub path: Arc<Path>,
    /// File version captured if the file was successfully opened before failing.
    pub version: Option<FileVersion>,
    /// Stage at which ingestion failed.
    pub kind: FailureKind,
    /// Human-readable error message from the OS or loader.
    pub message: Arc<str>,
    grams: Option<Arc<[Gram]>>,
}

impl FailedFile {
    pub(super) fn new(
        path: Arc<Path>,
        version: Option<FileVersion>,
        kind: FailureKind,
        message: String,
        bytes: Option<&[u8]>,
    ) -> Self {
        let grams = bytes.map(|bytes| {
            // Two channels of u16 keys bound the number left after each compaction.
            const COMPACT_AT: usize = 4 * (1 << u16::BITS);
            let mut grams = Vec::new();
            for chunk in bytes.utf8_chunks() {
                folded_pairs(chunk.valid(), |gram| {
                    grams.push(gram);
                    if grams.len() == COMPACT_AT {
                        grams.sort_unstable();
                        grams.dedup();
                    }
                });
            }
            grams.sort_unstable();
            grams.dedup();
            Arc::from(grams)
        });
        Self {
            path,
            version,
            kind,
            message: message.into(),
            grams,
        }
    }

    /// Return `true` when this file was readable enough to support raw-text fallback search
    /// (`Parse`, `InvalidRange`, or `Schema` failures with a captured [`FileVersion`]).
    pub fn searchable(&self) -> bool {
        self.version.is_some()
            && matches!(
                self.kind,
                FailureKind::Parse | FailureKind::InvalidRange | FailureKind::Schema
            )
    }

    pub(super) fn grams(&self) -> Option<&[Gram]> {
        self.grams.as_deref()
    }

    pub(super) fn from_persisted(
        path: Arc<Path>,
        version: Option<FileVersion>,
        kind: FailureKind,
        message: Arc<str>,
        grams: Option<Arc<[Gram]>>,
    ) -> Self {
        assert!(!path.as_os_str().is_empty());
        Self {
            path,
            version,
            kind,
            message,
            grams,
        }
    }

    pub(super) fn matches(
        &self,
        keys: &[Gram],
        finder: &TextFinder,
        scratch: &mut String,
        bytes: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        let Some(grams) = &self.grams else {
            return Ok(false);
        };
        if keys.iter().any(|key| grams.binary_search(key).is_err()) {
            return Ok(false);
        }
        let mut file = File::open(&self.path)?;
        let length = read::verify_version(&file, &self.path, self.version.as_ref())?;
        let length = usize::try_from(length)
            .map_err(|_| Error::Storage("file exceeds address space".into()))?;
        bytes.clear();
        bytes
            .try_reserve(length)
            .map_err(|error| Error::Storage(error.to_string()))?;
        bytes.resize(length, 0);
        read::read_exact(&mut file, bytes, &self.path, self.version.as_ref())?;
        for chunk in bytes.utf8_chunks() {
            if scan_bytes(finder, chunk.valid().as_bytes(), scratch)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Query failed files using their raw contents, including keys and malformed record syntax.
pub(super) fn search(
    files: &[FailedFile],
    term: &str,
    case: CaseSensitivity,
) -> Result<Vec<FailedFile>, Error> {
    let finder = TextFinder::new(term, case)?;
    let mut scratch = String::new();
    fold_into(term, &mut scratch);
    let keys = query_keys(&scratch);
    let mut hits = Vec::new();
    let mut bytes = Vec::new();
    for file in files {
        if file.matches(&keys, &finder, &mut scratch, &mut bytes)? {
            hits.push(file.clone());
        }
        // A single oversized failure must not retain its peak allocation for later files.
        if bytes.capacity() > read::WINDOW as usize {
            bytes = Vec::new();
        }
        if scratch.capacity() > read::WINDOW as usize {
            scratch = String::new();
        }
    }
    Ok(hits)
}
