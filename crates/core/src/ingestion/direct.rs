//! Borrow a whole slice and, optionally, a loader that interprets each row.
use crate::Error;
use crate::{Record, Visitor};
use std::ops::Range;

type ReadRow<'a, R> = dyn Fn(&R, &mut Visitor<'_>) -> Result<(), Error> + Sync + 'a;

type ReadFts<R> = fn(&R, &str, &mut crate::FtsSink<'_>) -> Result<(), Error>;

/// An immutable row slice with one shared reader. Hits borrow the original R,
/// including when a loader uses offsets or other external metadata to read it.
pub struct Records<'a, R> {
    pub(crate) rows: &'a [R],
    read: &'a ReadRow<'a, R>,
    read_fts: ReadFts<R>,
}

impl<R> Copy for Records<'_, R> {}
impl<R> Clone for Records<'_, R> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'a, R> Records<'a, R> {
    /// Interpret existing rows with a borrowed loader. Both rows and external
    /// data used by the loader must stay logically unchanged while indexed.
    /// The loader can lend strings directly from its input through the visitor.
    pub fn with_reader(
        rows: &'a [R],
        read: &'a (impl Fn(&R, &mut Visitor<'_>) -> Result<(), Error> + Sync),
    ) -> Self {
        Self {
            rows,
            read,
            read_fts: |_, _, _| Ok(()),
        }
    }
    pub(crate) fn range(self, range: Range<usize>) -> Self {
        Self {
            rows: &self.rows[range],
            read: self.read,
            read_fts: self.read_fts,
        }
    }
    pub(crate) fn view(self, ordinal: usize) -> impl Record + 'a {
        Row {
            row: &self.rows[ordinal],
            read: self.read,
            read_fts: self.read_fts,
        }
    }
}

/// A short-lived view used during a lookup. No per-record wrappers are stored.
struct Row<'a, R> {
    row: &'a R,
    read: &'a ReadRow<'a, R>,
    read_fts: ReadFts<R>,
}
impl<R> Record for Row<'_, R> {
    fn read_fts(&self, index: &str, sink: &mut crate::FtsSink<'_>) -> Result<(), Error> {
        (self.read_fts)(self.row, index, sink)
    }
    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
        (self.read)(self.row, emit)
    }
}
impl<'a, R: Record> From<&'a [R]> for Records<'a, R> {
    fn from(rows: &'a [R]) -> Self {
        Self {
            rows,
            read: &R::read,
            read_fts: R::read_fts,
        }
    }
}
impl<'a, R: Record, const N: usize> From<&'a [R; N]> for Records<'a, R> {
    fn from(rows: &'a [R; N]) -> Self {
        rows.as_slice().into()
    }
}
impl<'a, R: Record> From<&'a Vec<R>> for Records<'a, R> {
    fn from(rows: &'a Vec<R>) -> Self {
        rows.as_slice().into()
    }
}
