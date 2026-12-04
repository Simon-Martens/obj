//! Shared request configuration for single- and multi-collection file query builders.
use std::{convert::Infallible, sync::Arc};

use crate::{
    CancelToken, Error, EvidenceOptions, ExecuteError, FileDelivery, FilePage, FileQuerySummary,
    OwnedFileResult, OwnedRawFallbackResult, Query, RawQueryOptions,
};

/// Request-scoped options shared by [`crate::FileQuery`], [`crate::IndexQuery`], and multi-collection
/// query builders.
#[derive(Clone)]
pub(crate) struct FileQueryConfig {
    pub(crate) query: Arc<Query<'static>>,
    pub(crate) delivery: FileDelivery,
    pub(crate) evidence: Option<EvidenceOptions>,
    pub(crate) raw: Option<RawQueryOptions>,
    pub(crate) cancel: CancelToken,
}

impl FileQueryConfig {
    pub(crate) fn new(query: impl Into<Arc<Query<'static>>>) -> Self {
        Self {
            query: query.into(),
            delivery: FileDelivery::Locator,
            evidence: None,
            raw: None,
            cancel: CancelToken::none(),
        }
    }

    pub(crate) fn set_offset(&mut self, offset: u64) {
        Arc::make_mut(&mut self.query).offset = offset;
    }

    pub(crate) fn set_limit(&mut self, limit: Option<u64>) {
        Arc::make_mut(&mut self.query).limit = limit;
    }

    pub(crate) fn set_evidence(&mut self, options: Option<EvidenceOptions>) {
        self.evidence = options;
    }

    pub(crate) fn set_cancel(&mut self, cancel: &CancelToken) {
        self.cancel = cancel.clone();
    }

    pub(crate) fn set_delivery(&mut self, delivery: FileDelivery) {
        self.delivery = delivery;
    }

    pub(crate) fn set_raw(&mut self, options: Option<RawQueryOptions>) {
        self.raw = options;
    }

    /// Rewrite options for a count-only execution (`Locator`, `limit = 0`, no evidence, no raw).
    pub(crate) fn into_count_only(mut self) -> Self {
        self.delivery = FileDelivery::Locator;
        self.set_limit(Some(0));
        self.evidence = None;
        self.raw = None;
        self
    }
}

/// Unwrap an infallible callback result into `Result<T, Error>`.
pub(crate) fn unwrap_infallible<T>(
    result: Result<T, ExecuteError<Infallible>>,
) -> Result<T, Error> {
    match result {
        Ok(value) => Ok(value),
        Err(ExecuteError::Query(error)) => Err(error),
        Err(ExecuteError::Callback(never)) => match never {},
    }
}

/// Flatten `ExecuteError<Error>` into `Error` for `collect()` terminals.
pub(crate) fn flatten_error<T>(result: Result<T, ExecuteError<Error>>) -> Result<T, Error> {
    result.map_err(|err| match err {
        ExecuteError::Query(e) | ExecuteError::Callback(e) => e,
    })
}

/// Build an owned [`FilePage`] once structured and raw hits have been collected.
pub(crate) fn finish_file_page(
    summary: FileQuerySummary,
    hits: Vec<OwnedFileResult>,
    raw: Vec<OwnedRawFallbackResult>,
) -> FilePage {
    assert_eq!(hits.len() as u64, summary.emitted);
    assert_eq!(raw.len() as u64, summary.raw_emitted);
    FilePage { summary, hits, raw }
}
