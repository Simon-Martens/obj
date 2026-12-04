//! Pack unpublished worker segments into consecutive row and byte budgets, preserving file order.
use super::{catalog::Segment, mapped_catalog::MappedRows, row_section::RowSectionBuilder, *};
use crate::storage::repack::{IndexSlice, repack};

/// A worker's indexed records plus exact per-row contributions to the field staging budget.
pub(super) struct Piece {
    pub rows: MappedRows,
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
enum Job {
    /// Whole untouched piece — zero copy for both rows and indexes.
    Whole {
        rows: MappedRows,
        index: SegmentIndexes,
    },
    /// Repack one or more slices into a fresh sealed segment.
    Repack {
        rows: RowSectionBuilder,
        slices: Vec<IndexSlice>,
    },
}

impl Job {
    fn new_repack() -> Self {
        Self::Repack {
            rows: RowSectionBuilder::default(),
            slices: Vec::new(),
        }
    }

    fn seal(self, workers: usize) -> Result<Arc<Segment>, Error> {
        match self {
            Self::Whole { rows, index } => {
                assert!(!rows.is_empty());
                assert_eq!(rows.len(), index.count as usize);
                Ok(Arc::new(Segment {
                    disk_id: 0,
                    rows,
                    indexes: index,
                }))
            }
            Self::Repack { mut rows, slices } => {
                assert!(!rows.is_empty());
                assert!(!slices.is_empty());
                let count = u32::try_from(rows.len()).expect("segment count fits in u32");
                let lengths = if slices.iter().any(|s| s.index.tags.is_some()) {
                    slices.iter().map(|s| s.range.len()).collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                let (indexes, remaps) = repack(slices, count, workers)?;
                rows.remap_tags(&lengths, &remaps, indexes.tags.as_deref());
                let rows = rows.seal(indexes.tags.is_some())?;
                Ok(Arc::new(Segment {
                    disk_id: 0,
                    indexes,
                    rows,
                }))
            }
        }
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
    let jobs = plan_jobs(pieces, records, bytes)?;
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

fn plan_jobs(pieces: Vec<Piece>, records: u32, bytes: usize) -> Result<Vec<Job>, Error> {
    assert!(records > 0);
    assert!(bytes > 0);
    let mut jobs = Vec::new();
    let mut open_rows = RowSectionBuilder::default();
    let mut open_slices = Vec::new();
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
            jobs.push(Job::Whole { rows, index });
            continue;
        }
        let mut first = 0;
        for (slot, cost) in field_bytes.into_iter().enumerate() {
            let full = fill.push(cost, records, bytes);
            let end = slot as u32 + 1;
            if full || end == index.count {
                assert!(first < end);
                open_rows.append_from_mapped(&rows, first..end, |id| id)?;
                open_slices.push(IndexSlice {
                    index: index.clone(),
                    range: first..end,
                });
                first = end;
            }
            if full {
                jobs.push(Job::Repack {
                    rows: std::mem::take(&mut open_rows),
                    slices: std::mem::take(&mut open_slices),
                });
            }
        }
    }
    if !open_rows.is_empty() {
        let mut job = Job::new_repack();
        if let Job::Repack { rows, slices } = &mut job {
            *rows = open_rows;
            *slices = open_slices;
        }
        jobs.push(job);
    }
    Ok(jobs)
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
