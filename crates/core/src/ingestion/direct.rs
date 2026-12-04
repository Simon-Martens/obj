//! Borrow a whole slice and, optionally, a loader that interprets each row.
use crate::Error;
use crate::{Record, Visitor};
use std::ops::Range;

type ReadRow<'a, R> = dyn Fn(&R, &mut Visitor<'_>) -> Result<(), Error> + Sync + 'a;

type ReadFts<'a, R> = dyn Fn(&R, &str, &mut crate::FtsSink<'_>) -> Result<(), Error> + Sync + 'a;

fn empty_read_fts<R>(_: &R, _: &str, _: &mut crate::FtsSink<'_>) -> Result<(), Error> {
    Ok(())
}

/// Borrowed slice of records paired with a shared reader and optional custom FTS extractor.
///
/// Any `&[R]`, `&[R; N]`, or `&Vec<R>` where `R: Record` converts into `Records<'a, R>`
/// automatically. For foreign types that cannot implement [`Record`] directly (or when reading
/// through an external buffer or offset table), construct `Records` with
/// [`Records::with_reader`] and optionally attach custom FTS extraction via
/// [`Records::with_fts_reader`].
///
/// Query hits borrow the original `&'a R` elements without storing per-record wrapper objects.
///
/// ```
/// use obj_core::{Collection, Event, FtsSink, Query, Records, Settings};
/// use std::fmt::Write;
///
/// struct Row {
///     id: u32,
///     code: String,
/// }
///
/// let rows = [
///     Row { id: 1, code: "AB-123".into() },
///     Row { id: 2, code: "XY-999".into() },
/// ];
/// let read = |row: &Row, emit: &mut obj_core::Visitor<'_>| {
///     if emit(Event::Object)?.is_continue()
///         && emit(Event::Field("id", &row.id))?.is_continue()
///     {
///         let _ = emit(Event::Field("code", &row.code))?;
///     }
///     Ok(())
/// };
/// let read_fts = |row: &Row, index: &str, sink: &mut FtsSink<'_>| {
///     if index == "compact" {
///         let buf = sink.buffer();
///         for ch in row.code.chars().filter(char::is_ascii_alphanumeric) {
///             let _ = write!(buf, "{}", ch.to_ascii_lowercase());
///         }
///         let _ = sink.emit_buffer()?;
///     }
///     Ok(())
/// };
/// let input = Records::with_reader(&rows, &read).with_fts_reader(&read_fts);
/// let catalog = Collection::build(input, Settings::new().fts_index("compact"))?;
/// let hits = catalog.query(&Query::parse(r#"compact:"ab123""#)?).collect()?.hits;
/// assert_eq!(hits.len(), 1);
/// assert_eq!(hits[0].record.id, 1);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct Records<'a, R> {
    pub(crate) rows: &'a [R],
    read: &'a ReadRow<'a, R>,
    read_fts: &'a ReadFts<'a, R>,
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
            read_fts: &empty_read_fts::<R>,
        }
    }

    /// Attach a custom FTS span extractor callback to a row slice constructed via
    /// [`Self::with_reader`].
    pub fn with_fts_reader(
        mut self,
        read_fts: &'a (impl Fn(&R, &str, &mut crate::FtsSink<'_>) -> Result<(), Error> + Sync),
    ) -> Self {
        self.read_fts = read_fts;
        self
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
    read_fts: &'a ReadFts<'a, R>,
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
            read_fts: &R::read_fts,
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
