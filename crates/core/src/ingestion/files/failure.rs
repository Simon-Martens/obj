//! Failed files are searchable independently of the structured catalog.
use super::{FileVersion, read};
use crate::{
    CaseSensitivity, Error,
    helpers::{TextFinder, scan_bytes},
    query::text::fold_into,
    storage::bigram::{Gram, folded_pairs, query_keys},
};
use std::{fs::File, path::Path, sync::Arc};

/// The reason a source did not contribute normal records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    Open,
    Read,
    Parse,
    Schema,
    InvalidRange,
}

fn serialize_arc_path<S: serde::Serializer>(
    path: &Arc<Path>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serde::Serialize::serialize(path.as_ref(), serializer)
}

fn serialize_arc_str<S: serde::Serializer>(
    text: &Arc<str>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(text.as_ref())
}

/// Plain-text search covers valid spans of the original bytes; corrupt sequences separate spans.
#[derive(Debug, Clone, serde::Serialize)]
pub struct FailedFile {
    #[serde(serialize_with = "serialize_arc_path")]
    pub path: Arc<Path>,
    pub version: Option<FileVersion>,
    pub kind: FailureKind,
    #[serde(serialize_with = "serialize_arc_str")]
    pub message: Arc<str>,
    #[serde(skip)]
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
