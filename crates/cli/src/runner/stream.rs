//! Borrowed query delivery and cross-collection page merging.
use super::*;
use obj_core::ingestion::FileHit;
use obj_core::{Event, FileLoader, FileResult, PathStep, RawFallbackResult, Record};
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
impl StreamQuerySummary {
    fn new() -> Self {
        Self {
            total: 0,
            emitted: 0,
            raw_total: 0,
            raw_emitted: 0,
            complete: true,
            elapsed_ns: 0,
            first_hit_ns: None,
            io: Default::default(),
            explanations: vec![],
        }
    }
    fn add(&mut self, s: &FileQuerySummary) {
        self.total += s.total;
        self.raw_total += s.raw_total;
        self.complete &= s.complete;
        self.io.add_summary(s);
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
    mut structured: impl FnMut(&str, FileResult<'_, '_>) -> Result<(), E>,
    mut raw: impl FnMut(&str, RawFallbackResult<'_, '_>) -> Result<(), E>,
) -> Result<StreamQuerySummary, StreamError<E>> {
    let started = Instant::now();
    cancel.check().map_err(engine_error)?;
    let query = freeze_clock(query);
    let mut result = StreamQuerySummary::new();
    for &name in names {
        let plan = index.explain(name, &query).map_err(engine_error)?;
        result.explanations.push((name.to_owned(), plan));
    }
    if names.len() > 1 && !query.sort.is_empty() {
        let (hits, fallbacks) =
            sorted_pages(index, names, &query, evidence, cancel, &mut result).await?;
        for entry in hits {
            cancel.check().map_err(engine_error)?;
            let col = index
                .collection(names[entry.collection])
                .expect("planned collection");
            let (bytes, opened) = deliver_winner(col, entry.hit, entry.evidence, delivery, |r| {
                structured(names[entry.collection], r)
            })
            .await?;
            result.io.payload_bytes_read += bytes;
            result.io.delivery_files_opened += u64::from(opened);
            result.emitted += 1;
            result
                .first_hit_ns
                .get_or_insert_with(|| started.elapsed().as_nanos());
        }
        for entry in fallbacks {
            cancel.check().map_err(engine_error)?;
            let name = names[entry.collection];
            let col = index.collection(name).expect("planned collection");
            let (bytes, opened) =
                deliver_raw_winner(col, entry, delivery, |r| raw(name, r)).await?;
            result.io.payload_bytes_read += bytes;
            result.io.delivery_files_opened += u64::from(opened);
            result.raw_emitted += 1;
            result
                .first_hit_ns
                .get_or_insert_with(|| started.elapsed().as_nanos());
        }
    } else {
        stream_in_order(
            index,
            names,
            query,
            delivery,
            evidence,
            cancel,
            &mut result,
            &mut structured,
            &mut raw,
        )
        .await?;
    }
    result.elapsed_ns = started.elapsed().as_nanos();
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
async fn stream_in_order<E>(
    index: &JsonIndex,
    names: &[&str],
    mut q: Query<'static>,
    delivery: FileDelivery,
    evidence: SectionEvidence,
    cancel: &obj_core::CancelToken,
    out: &mut StreamQuerySummary,
    structured: &mut impl FnMut(&str, FileResult<'_, '_>) -> Result<(), E>,
    raw: &mut impl FnMut(&str, RawFallbackResult<'_, '_>) -> Result<(), E>,
) -> Result<(), StreamError<E>> {
    let mut raw_page = obj_core::RawQueryOptions {
        offset: q.offset,
        limit: q.limit,
        evidence: evidence.raw(),
    };
    let started = Instant::now();
    for &name in names {
        let before = started.elapsed().as_nanos();
        let s = index
            .query(name, Arc::new(q.clone()))
            .delivery(delivery)
            .evidence_opt(evidence.structured())
            .raw(raw_page.clone())
            .cancel(cancel)
            .try_for_each_with_raw(|r| structured(name, r), |r| raw(name, r))
            .await
            .map_err(|e| match e {
                obj_core::ExecuteError::Query(e) => engine_error(e),
                obj_core::ExecuteError::Callback(e) => StreamError::Sink(e),
            })?;
        out.add(&s);
        if let Some(t) = s.first_hit_ns {
            out.first_hit_ns.get_or_insert(before + t);
        }
        out.emitted += s.emitted;
        out.raw_emitted += s.raw_emitted;
        q.offset = q.offset.saturating_sub(s.total);
        q.limit = q.limit.map(|n| n.saturating_sub(s.emitted));
        raw_page.offset = raw_page.offset.saturating_sub(s.raw_total);
        raw_page.limit = raw_page.limit.map(|n| n.saturating_sub(s.raw_emitted));
    }
    Ok(())
}
/// Borrow immutable catalog metadata until the global page is known.
struct LightHit<'a> {
    collection: usize,
    hit: FileHit<'a>,
    evidence: Option<obj_core::MatchEvidence>,
    error: Option<&'a str>,
    kind: Option<obj_core::ingestion::FailureKind>,
}
/// Deferred target traversal for one projected relation in a candidate sort key.
struct PendingHop {
    candidate: usize,
    key: usize,
    relation: Value,
    offset: usize,
}
/// Both paginated result sections have independent ordering and offsets.
#[derive(Default)]
struct LightCandidates<'a> {
    hits: Vec<Ranked<LightHit<'a>>>,
    raw: Vec<Ranked<LightHit<'a>>>,
}
/// Follow just the requested source path until a relation needs async target resolution.
fn find_hop(
    row: &dyn Record,
    steps: &[PathStep],
    depth: usize,
) -> Result<Option<(Value, usize)>, obj_core::Error> {
    use std::ops::ControlFlow::{Break, Continue};
    let Some(step) = steps.get(depth) else {
        return Ok(None);
    };
    let mut result = None;
    let mut index = 0;
    row.read(&mut |event| {
        let child = match (event, step) {
            (Event::Relation { collection, id }, _) => {
                result = Some((
                    Value::Relation {
                        collection: collection.to_owned().into(),
                        id: id.to_owned().into(),
                    },
                    depth,
                ));
                return Ok(Break(()));
            }
            (Event::Field(name, child), PathStep::Key(key)) if name == key => child,
            (Event::Element(child), PathStep::Index(target)) => {
                index += 1;
                if index - 1 != *target {
                    return Ok(Continue(()));
                }
                child
            }
            _ => return Ok(Continue(())),
        };
        result = find_hop(child, steps, depth + 1)?;
        Ok(Break(()))
    })?;
    Ok(result)
}
fn rank_structured<'a>(
    hits: &mut Vec<Ranked<LightHit<'a>>>,
    pending: &mut Vec<PendingHop>,
    col: &FileCollection<JsonLoader>,
    ci: usize,
    sorts: &[Sort],
    related: &[bool],
    r: FileResult<'a, '_>,
) -> Result<(), String> {
    let keys = ranked_sort_keys(col, sorts, &r.hit, r.record)?;
    for (key, sort) in sorts.iter().enumerate() {
        if related[key]
            && let (Some(row), Some(path)) = (r.record, sort.path.data())
            && let Some((relation, offset)) =
                find_hop(row, &path.0, 0).map_err(|e| e.to_string())?
        {
            pending.push(PendingHop {
                candidate: hits.len(),
                key,
                relation,
                offset,
            });
        }
    }
    hits.push((
        keys,
        ci,
        r.hit.ordinal,
        LightHit {
            collection: ci,
            hit: r.hit,
            evidence: r.evidence,
            error: None,
            kind: None,
        },
    ));
    Ok(())
}
impl<'a> LightCandidates<'a> {
    #[allow(clippy::too_many_arguments)]
    async fn collect(
        &mut self,
        index: &'a JsonIndex,
        name: &str,
        ci: usize,
        q: Arc<Query<'static>>,
        evidence: SectionEvidence,
        cancel: &obj_core::CancelToken,
        extractor: &mut obj_core::FieldExtractor<'_, JsonLoader>,
    ) -> Result<FileQuerySummary, RunError> {
        let col = index.collection(name).expect("planned collection");
        let related = relation_sort_fields(index, name, &q.sort)?;
        let delivery = merge_delivery(&q, FileDelivery::Locator);
        let mut pending = Vec::new();
        let raw = obj_core::RawQueryOptions {
            limit: q.limit,
            evidence: evidence.raw(),
            ..Default::default()
        };
        let s = index
            .query(name, q.clone())
            .delivery(delivery)
            .evidence_opt(evidence.structured())
            .raw(raw)
            .cancel(cancel)
            .try_for_each_with_raw(
                |r| rank_structured(&mut self.hits, &mut pending, col, ci, &q.sort, &related, r),
                |r| {
                    let keys = ranked_sort_keys(col, &q.sort, &r.hit, None)?;
                    self.raw.push((
                        keys,
                        ci,
                        r.hit.ordinal,
                        LightHit {
                            collection: ci,
                            hit: r.hit,
                            evidence: r.evidence,
                            error: r.error,
                            kind: r.failure_kind,
                        },
                    ));
                    Ok(())
                },
            )
            .await
            .map_err(|e| collection_error(name, e))?;
        for p in pending {
            let path = q.sort[p.key].path.data().expect("relation data key");
            self.hits[p.candidate].0[p.key] = extractor
                .resolve_projected(&p.relation, &path.0[p.offset..], cancel)
                .await
                .map_err(|e| {
                    if e == obj_core::Error::Cancelled {
                        RunError::Cancelled
                    } else {
                        RunError::Failed(e.to_string())
                    }
                })?;
        }
        Ok(s)
    }
}
async fn sorted_pages<'a>(
    index: &'a JsonIndex,
    names: &[&'a str],
    q: &Query<'static>,
    evidence: SectionEvidence,
    cancel: &obj_core::CancelToken,
    out: &mut StreamQuerySummary,
) -> Result<(Vec<LightHit<'a>>, Vec<LightHit<'a>>), RunError> {
    let mut candidates = LightCandidates::default();
    let mut extractor = index.field_extractor();
    let local = Arc::new(Query {
        offset: 0,
        limit: q.limit.map(|limit| q.offset.saturating_add(limit)),
        ..q.clone()
    });
    for (ci, &name) in names.iter().enumerate() {
        let ev = relation_evidence(&out.explanations[ci].1, evidence);
        let s = candidates
            .collect(index, name, ci, local.clone(), ev, cancel, &mut extractor)
            .await?;
        out.add(&s);
    }
    out.io.scan_files_opened += extractor.files_opened();
    out.io.candidates_scanned += extractor.candidates_scanned();
    let collators = merge_collators(q)?;
    order_candidates(&mut candidates.hits, &q.sort, &collators, cancel)?;
    order_candidates(&mut candidates.raw, &q.sort, &collators, cancel)?;
    validate_tied_keys(&candidates.hits, q, collators[0].as_ref(), cancel)?;
    let mut hits = merged_page(candidates.hits, q);
    let mut raw = merged_page(candidates.raw, q);
    for (ci, name) in names.iter().enumerate() {
        let col = index.collection(name).unwrap();
        for (page, opts) in [
            (&mut hits, evidence.structured()),
            (&mut raw, evidence.raw()),
        ] {
            let Some(opts) = opts else { continue };
            let (handles, mut slots): (Vec<_>, Vec<_>) = page
                .iter_mut()
                .filter(|h| h.collection == ci && h.evidence.is_none())
                .map(|h| (h.hit.handle, &mut h.evidence))
                .unzip();
            if handles.is_empty() {
                continue;
            }
            let mut slots = slots.iter_mut();
            let s = col
                .collect_page_evidence(q, &handles, opts, cancel, |e| {
                    **slots.next().expect("one result per handle") = Some(e);
                    Ok(())
                })
                .await
                .map_err(|e| collection_error(name, e))?;
            out.io.add_summary(&s);
        }
    }
    Ok((hits, raw))
}
async fn deliver_raw_winner<E>(
    col: &FileCollection<JsonLoader>,
    entry: LightHit<'_>,
    delivery: FileDelivery,
    mut emit: impl FnMut(RawFallbackResult<'_, '_>) -> Result<(), E>,
) -> Result<(u64, bool), StreamError<E>> {
    let (bytes, opened) = if delivery == FileDelivery::Locator {
        (None, false)
    } else {
        let (bytes, opened) = col
            .load_raw_bytes_with_io(entry.hit.handle)
            .await
            .map_err(engine_error)?;
        (Some(bytes), opened)
    };
    emit(RawFallbackResult {
        hit: entry.hit,
        payload: bytes.as_deref(),
        error: entry.error,
        failure_kind: entry.kind,
        evidence: entry.evidence,
    })
    .map_err(StreamError::Sink)?;
    Ok((bytes.as_ref().map_or(0, |b| b.len() as u64), opened))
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
