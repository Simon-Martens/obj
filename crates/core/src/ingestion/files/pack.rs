//! Pack unpublished worker segments into consecutive row and byte budgets, preserving file order.
use super::{
    catalog::{Row, Segment},
    *,
};
use crate::storage::repack::{IndexSlice, repack};

/// A worker's indexed records plus exact per-row contributions to the field staging budget.
pub(super) struct Piece {
    pub rows: Vec<Row>,
    pub index: SegmentIndexes,
    pub field_bytes: Vec<usize>,
}

/// Occupancy since the last required segment boundary.
#[derive(Default)]
pub(super) struct Fill {
    records: u32,
    bytes: usize,
}

impl Fill {
    pub fn empty(&self) -> bool {
        if self.records == 0 {
            assert_eq!(self.bytes, 0);
        }
        self.records == 0
    }

    pub fn push(&mut self, bytes: usize, records_max: u32, bytes_max: usize) -> bool {
        assert!(records_max > 0);
        assert!(bytes_max > 0);
        self.records += 1;
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .expect("segment byte accumulator overflow");
        assert!(self.records <= records_max);
        if self.records == records_max || self.bytes >= bytes_max {
            *self = Self::default();
            true
        } else {
            false
        }
    }
}

/// Ordered input slices and the rows whose handles will use their translated slots.
#[derive(Default)]
struct Job {
    rows: Vec<Row>,
    slices: Vec<IndexSlice>,
}

impl Job {
    fn seal(mut self, workers: usize) -> Result<Arc<Segment>, Error> {
        assert!(!self.rows.is_empty());
        assert!(!self.slices.is_empty());
        let count = u32::try_from(self.rows.len()).expect("segment count fits in u32");
        let lengths = if self.slices.iter().any(|s| s.index.tags.is_some()) {
            self.slices
                .iter()
                .map(|s| s.range.len())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let (indexes, remaps) = repack(self.slices, count, workers)?;
        remap_row_tags(&mut self.rows, &lengths, &remaps, indexes.tags.as_deref());
        Ok(Arc::new(Segment {
            disk_id: 0,
            indexes,
            rows: super::mapped_catalog::SegmentRows::Owned(self.rows),
        }))
    }
}

/// Preserve physical row order and rebuild only dictionaries that cross a new boundary.
pub(super) fn segments(
    pieces: Vec<Piece>,
    options: BuildOptions,
    workers: usize,
) -> Result<Vec<Arc<Segment>>, Error> {
    let total: usize = pieces.iter().map(|piece| piece.rows.len()).sum();
    let records = options.resolve_segment_records()?;
    let bytes = options.resolve_segment_bytes()?;
    let jobs = plan_jobs(pieces, records, bytes);
    let segments = seal_jobs(jobs, workers)?;
    assert_eq!(
        segments
            .iter()
            .map(|segment| segment.rows.len())
            .sum::<usize>(),
        total
    );
    for segment in &segments {
        assert!(!segment.rows.is_empty());
        assert_eq!(segment.rows.len(), segment.indexes.count as usize);
    }
    Ok(segments)
}

fn plan_jobs(pieces: Vec<Piece>, records: u32, bytes: usize) -> Vec<Job> {
    assert!(records > 0);
    assert!(bytes > 0);
    let mut jobs = Vec::new();
    let mut job = Job::default();
    let mut fill = Fill::default();
    for Piece {
        rows,
        index,
        field_bytes,
    } in pieces
    {
        assert_eq!(field_bytes.len(), rows.len());
        assert_eq!(rows.len(), index.count as usize);
        if fill.empty() && index.count == records {
            jobs.push(Job {
                rows,
                slices: vec![IndexSlice {
                    range: 0..index.count,
                    index,
                }],
            });
            continue;
        }
        let mut rows = rows.into_iter();
        let mut first = 0;
        for (slot, cost) in field_bytes.into_iter().enumerate() {
            let full = fill.push(cost, records, bytes);
            let end = slot as u32 + 1;
            if full || end == index.count {
                assert!(first < end);
                job.rows.extend(rows.by_ref().take((end - first) as usize));
                job.slices.push(IndexSlice {
                    index: index.clone(),
                    range: first..end,
                });
                first = end;
            }
            if full {
                jobs.push(std::mem::take(&mut job));
            }
        }
    }
    if !job.rows.is_empty() {
        jobs.push(job);
    }
    jobs
}

fn seal_jobs(jobs: Vec<Job>, workers: usize) -> Result<Vec<Arc<Segment>>, Error> {
    assert!(workers > 0 || jobs.is_empty());
    let per_job = workers.checked_div(jobs.len()).unwrap_or(1).max(1);
    let workers = workers.min(jobs.len());
    let segments = if workers <= 1 {
        jobs.into_iter()
            .map(|job| job.seal(per_job))
            .collect::<Result<_, _>>()?
    } else {
        let count = jobs.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            let mut jobs = jobs.into_iter();
            assert!(count > 0);
            while jobs.len() > 0 {
                let chunk: Vec<_> = jobs.by_ref().take(count).collect();
                handles.push(scope.spawn(move || {
                    chunk
                        .into_iter()
                        .map(|job| job.seal(per_job))
                        .collect::<Result<Vec<_>, _>>()
                }));
            }
            let mut segments = Vec::new();
            for handle in handles {
                segments.extend(handle.join().expect("segment repack worker panicked")?);
            }
            Ok::<_, Error>(segments)
        })?
    };
    Ok(segments)
}

/// Row IDs refer to the source directory until all surviving postings have been rebased.
pub(super) fn remap_row_tags(
    rows: &mut [Row],
    lengths: &[usize],
    remaps: &[Vec<u32>],
    tags: Option<&crate::storage::tags::TagIndex>,
) {
    if tags.is_none() {
        debug_assert!(rows.iter().all(|r| r.tags.is_empty()));
        return;
    }
    assert_eq!(lengths.len(), remaps.len());
    let mut slot = 0;
    for (&len, remap) in lengths.iter().zip(remaps) {
        for row in &mut rows[slot..slot + len] {
            for id in &mut row.tags {
                *id = remap[*id as usize];
                assert_ne!(*id, u32::MAX);
                debug_assert!(tags.unwrap().postings()[*id as usize].contains(slot as u32));
            }
            slot += 1;
        }
    }
    assert_eq!(slot, rows.len());
}
