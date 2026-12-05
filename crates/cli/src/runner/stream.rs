//! Borrowed query delivery and cross-collection page streaming backed by [`obj_core::FileIndex::query_many`].
use super::*;
use obj_core::ingestion::FileHit;
use obj_core::{FileLoader, FileResult, RawFallbackResult};

/// Aggregated summary returned after streaming a query across one or more collections.
#[derive(Clone, Debug)]
pub struct StreamQuerySummary {
    pub total: u64,
    pub emitted: u64,
    pub raw_total: u64,
    pub raw_emitted: u64,
    pub complete: bool,
    pub elapsed_ns: u128,
    pub first_hit_ns: Option<u128>,
    pub io: AggregatedIo,
    pub explanations: Vec<(String, Explanation)>,
}

/// Failure from streaming execution: cancellation, query/engine error, or sink error.
#[derive(Debug)]
pub enum StreamError<E> {
    Cancelled,
    Failed(String),
    Sink(E),
}

impl<E> From<RunError> for StreamError<E> {
    fn from(err: RunError) -> Self {
        match err {
            RunError::Cancelled => Self::Cancelled,
            RunError::Failed(s) => Self::Failed(s),
        }
    }
}

fn engine_error<E>(e: obj_core::Error) -> StreamError<E> {
    if e == obj_core::Error::Cancelled {
        StreamError::Cancelled
    } else {
        StreamError::Failed(e.to_string())
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn stream_on_index_with_options<E>(
    index: &JsonIndex,
    names: &[&str],
    query: &Query<'static>,
    delivery: FileDelivery,
    evidence: SectionEvidence,
    cancel: &obj_core::CancelToken,
    structured: impl FnMut(&str, FileResult<'_, '_>) -> Result<(), E>,
    raw: impl FnMut(&str, RawFallbackResult<'_, '_>) -> Result<(), E>,
) -> Result<StreamQuerySummary, StreamError<E>> {
    stream_with_schemas(
        index, names, query, delivery, evidence, cancel, None, structured, raw,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_with_schemas<E>(
    index: &JsonIndex,
    names: &[&str],
    query: &Query<'static>,
    delivery: FileDelivery,
    evidence: SectionEvidence,
    cancel: &obj_core::CancelToken,
    schemas: Option<&crate::schema::ActiveSchemas>,
    mut structured: impl FnMut(&str, FileResult<'_, '_>) -> Result<(), E>,
    mut raw: impl FnMut(&str, RawFallbackResult<'_, '_>) -> Result<(), E>,
) -> Result<StreamQuerySummary, StreamError<E>> {
    cancel.check().map_err(engine_error)?;
    let mut explanations = Vec::with_capacity(names.len());
    for &name in names {
        let plan = index.explain(name, query).map_err(engine_error)?;
        explanations.push((name.to_owned(), plan));
    }
    let raw_opts = obj_core::RawQueryOptions {
        offset: query.offset,
        limit: query.limit,
        evidence: evidence.raw(),
    };
    let run = index.query_many(names, Arc::new(query.clone()));
    let run = if let Some(active) = schemas {
        run.schemas(active.schemas.clone(), active.options.clone())
    } else {
        run
    };
    let summary = run
        .delivery(delivery)
        .evidence_opt(evidence.structured())
        .raw(raw_opts)
        .cancel(cancel)
        .try_for_each_with_raw(
            |res| structured(res.collection, res.result),
            |res| raw(res.collection, res.result),
        )
        .await
        .map_err(|e| match e {
            obj_core::ExecuteError::Query(err) => engine_error(err),
            obj_core::ExecuteError::Callback(err) => StreamError::Sink(err),
        })?;
    Ok(StreamQuerySummary {
        total: summary.total,
        emitted: summary.emitted,
        raw_total: summary.raw_total,
        raw_emitted: summary.raw_emitted,
        complete: summary.complete,
        elapsed_ns: summary.elapsed_ns,
        first_hit_ns: summary.first_hit_ns,
        io: AggregatedIo::from_multi(&summary),
        explanations,
    })
}

pub(crate) async fn deliver_winner<E>(
    col: &FileCollection<JsonLoader>,
    hit: FileHit<'_>,
    mut evidence: Option<obj_core::MatchEvidence>,
    delivery: FileDelivery,
    mut emit: impl FnMut(FileResult<'_, '_>) -> Result<(), E>,
) -> Result<(u64, bool), StreamError<E>> {
    if delivery == FileDelivery::Locator {
        emit(FileResult {
            validation: None,
            hit,
            evidence,
            payload: None,
            record: None,
        })
        .map_err(StreamError::Sink)?;
        return Ok((0, false));
    }
    let (bytes, opened) = col
        .load_raw_bytes_with_io(hit.handle)
        .await
        .map_err(engine_error)?;
    let payload = matches!(delivery, FileDelivery::Bytes | FileDelivery::BytesAndRecord)
        .then_some(bytes.as_slice());
    if delivery == FileDelivery::Bytes {
        emit(FileResult {
            validation: None,
            hit,
            evidence,
            payload,
            record: None,
        })
        .map_err(StreamError::Sink)?;
    } else {
        let mut sink_err = None;
        let mut emitted = false;
        let decoded = col.loader().decode(
            hit.clone(),
            &bytes,
            &mut Default::default(),
            &mut |record| {
                if emitted {
                    return Err(obj_core::Error::Reader("multiple decoded records".into()));
                }
                emitted = true;
                if let Err(e) = emit(FileResult {
                    validation: None,
                    hit: hit.clone(),
                    evidence: evidence.take(),
                    payload,
                    record: Some(record),
                }) {
                    sink_err = Some(e);
                    return Err(obj_core::Error::Reader("export sink failed".into()));
                }
                Ok(())
            },
        );
        if let Some(e) = sink_err {
            return Err(StreamError::Sink(e));
        }
        decoded.map_err(engine_error)?;
        if !emitted {
            return Err(StreamError::Failed("loader emitted no record".into()));
        }
    }
    Ok((bytes.len() as u64, opened))
}

impl From<&ExecutedQuery> for StreamQuerySummary {
    fn from(q: &ExecutedQuery) -> Self {
        Self {
            total: q.total,
            emitted: q.emitted,
            complete: q.complete,
            elapsed_ns: q.elapsed_ns,
            first_hit_ns: q.first_hit_ns,
            raw_total: q.raw_total,
            raw_emitted: q.raw_emitted,
            io: q.io,
            explanations: q.explanations.clone(),
        }
    }
}

impl OwnedHit {
    pub(crate) fn file_hit(&self) -> FileHit<'_> {
        FileHit {
            tags: obj_core::RecordTags::from_strings(&self.tags),
            is_raw_fallback: false,
            id: &self.id,
            handle: self.handle,
            ordinal: self.ordinal,
            path: std::borrow::Cow::Borrowed(&self.path),
            range: self.range.clone(),
            version: self.version,
        }
    }
}

impl OwnedRawHit {
    pub(crate) fn file_hit(&self) -> FileHit<'_> {
        FileHit {
            tags: obj_core::RecordTags::empty(),
            is_raw_fallback: true,
            id: &self.id,
            handle: self.handle,
            ordinal: self.ordinal,
            path: std::borrow::Cow::Borrowed(&self.path),
            range: self.range.clone(),
            version: self.version,
        }
    }
}
