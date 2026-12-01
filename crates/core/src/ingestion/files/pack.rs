//! Pack unpublished worker segments into consecutive row and byte budgets, preserving file order.
use super::{
    catalog::{FileExtent, Row, Segment},
    live::Publisher,
    *,
};
use crate::storage::repack::{IndexSlice, repack};

/// A worker's indexed records plus exact per-row contributions to the field staging budget.
pub(super) struct Piece {
    pub rows: Vec<Row>,
    pub index: SegmentIndexes,
    pub field_bytes: Vec<usize>,
}

/// Complete, unpublished file transactions in the physical order of their rows.
#[derive(Default)]
pub(super) struct Output {
    pub pieces: Vec<Piece>,
    pub files: Vec<FileExtent>,
}

/// Occupancy since the last required segment boundary.
#[derive(Default)]
pub(super) struct Fill {
    records: u32,
    bytes: usize,
}

impl Fill {
    pub fn empty(&self) -> bool {
        self.records == 0
    }
    pub fn push(&mut self, bytes: usize, records_max: u32, bytes_max: usize) -> bool {
        self.records += 1;
        self.bytes += bytes;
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
    fn seal(self, options: BuildOptions, workers: usize) -> Result<Arc<Segment>, Error> {
        let count = u32::try_from(self.rows.len()).expect("segment count fits in u32");
        Ok(Arc::new(Segment {
            disk_id: 0,
            indexes: repack(self.slices, count, options, workers)?,
            rows: self.rows,
        }))
    }
}

impl Output {
    pub fn publish(self, p: &Publisher, workers: usize) -> Result<(), Error> {
        if self.files.is_empty() {
            assert!(self.pieces.is_empty());
            return Ok(());
        }
        let segments = segments(self.pieces, p.options, workers)?;
        p.publish(segments, self.files)
    }
}

/// Preserve physical row order and rebuild only dictionaries that cross a new boundary.
pub(super) fn segments(
    pieces: Vec<Piece>,
    options: BuildOptions,
    workers: usize,
) -> Result<Vec<Arc<Segment>>, Error> {
    let records = options.resolve_segment_records()?;
    let bytes = options.resolve_segment_bytes()?;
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
    let per_job = workers.checked_div(jobs.len()).unwrap_or(1).max(1);
    let workers = workers.min(jobs.len());
    let segments = if workers <= 1 {
        jobs.into_iter()
            .map(|job| job.seal(options, per_job))
            .collect::<Result<_, _>>()?
    } else {
        let count = jobs.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            let mut jobs = jobs.into_iter();
            while jobs.len() > 0 {
                let chunk: Vec<_> = jobs.by_ref().take(count).collect();
                handles.push(scope.spawn(move || {
                    chunk
                        .into_iter()
                        .map(|j| j.seal(options, per_job))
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
