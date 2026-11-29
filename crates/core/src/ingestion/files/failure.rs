//! Failed files are searchable independently of the structured catalog.
use super::{FileVersion, read};
use crate::{
    CaseSensitivity, Error,
    helpers::{TextFinder, scan_bytes},
    query::text::fold_into,
    storage::bigram::{Gram, query_keys},
};
use std::{fs::File, io::Read, path::Path, sync::Arc};

/// The reason a source did not contribute normal records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    Open,
    Read,
    Parse,
    Schema,
    DuplicateId,
    InvalidRange,
}

/// Plain-text search covers valid spans of the original bytes; corrupt sequences separate spans.
#[derive(Debug, Clone)]
pub struct FailedFile {
    pub path: Arc<Path>,
    pub version: Option<FileVersion>,
    pub kind: FailureKind,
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
            let mut grams = std::collections::BTreeSet::new();
            let mut folded = String::new();
            for chunk in bytes.utf8_chunks() {
                fold_into(chunk.valid(), &mut folded);
                grams.extend(query_keys(&folded));
            }
            Arc::from(grams.into_iter().collect::<Vec<_>>())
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
        self.grams.is_some()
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
        if Some(read::version(&file)?) != self.version {
            return Err(super::catalog::stale(&self.path));
        }
        bytes.clear();
        file.read_to_end(bytes)?;
        for chunk in bytes.utf8_chunks() {
            if scan_bytes(finder, chunk.valid().as_bytes(), scratch)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
/// Query failed files using their raw contents, including keys and invalid JSON syntax.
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
    }
    Ok(hits)
}
