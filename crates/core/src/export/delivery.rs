use super::{JsonExportError, JsonOptions, JsonStyle, RelationJsonMode, json::write_record_at};
use std::io::{self, Write};
/// Framing format for multi-record JSON export streams.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum JsonStreamFormat {
    /// Single compact RFC 8259 JSON array (`[r1,r2,...]`, or `[]` when empty).
    #[default]
    JsonArray,
    /// Single two-space pretty-printed RFC 8259 JSON array (`[\n  ...\n]\n`, or `[]\n`).
    JsonArrayPretty,
    /// Newline-delimited compact JSON (one item + `\n` per record; empty stream writes 0 bytes).
    Ndjson,
}

/// Options for high-level query-to-JSON export methods on collections and indexes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct JsonExportOptions {
    /// Multi-record stream framing (`JsonArray`, `JsonArrayPretty`, or `Ndjson`).
    pub format: JsonStreamFormat,
    /// Encoding used for [`Event::Relation`](crate::Event::Relation) values.
    pub relations: RelationJsonMode,
    /// When true, wrap each file hit in a metadata envelope (`collection`, `id`, `ordinal`,
    /// `path`, `byte_start`, `byte_end`, `size`, `modified_ms`, `data`, optional `matches`).
    /// When false, emit each structured record payload directly.
    pub include_metadata: bool,
    /// Optional match evidence options. When `Some`, evidence is computed and included in
    /// hit envelopes (and forces metadata envelope output on file exports).
    pub evidence: Option<crate::EvidenceOptions>,
}
/// Stateful streaming writer emitting a sequence of structured records or file hits as JSON.
///
/// Designed to be driven directly inside [`CollectionQuery`](crate::CollectionQuery),
/// `FileQuery`, or `IndexQuery` callbacks without buffering hits or converting records into
/// [`Value`](crate::Value).
pub struct JsonStreamWriter<W: io::Write> {
    writer: W,
    format: JsonStreamFormat,
    relations: RelationJsonMode,
    count: u64,
    started: bool,
}
impl<'a, R> crate::Collection<'a, R> {
    /// Execute `query` and stream every matching record directly as JSON without
    /// materializing [`Value`](crate::Value).
    pub fn export_json<W: io::Write>(
        &self,
        query: &crate::Query,
        options: &JsonExportOptions,
        writer: &mut W,
    ) -> Result<crate::QuerySummary, crate::ExecuteError<JsonExportError>> {
        self.export_json_cancellable(query, options, &crate::CancelToken::none(), writer)
    }

    /// Execute `query` with cooperative cancellation and stream matching records as JSON.
    pub fn export_json_cancellable<W: io::Write>(
        &self,
        query: &crate::Query,
        options: &JsonExportOptions,
        cancel: &crate::CancelToken,
        writer: &mut W,
    ) -> Result<crate::QuerySummary, crate::ExecuteError<JsonExportError>> {
        let mut stream = JsonStreamWriter::new(writer, options.format, options.relations);
        let summary = self.query(query).cancel(cancel).try_for_each(|hit| {
            let row = self.records.view(hit.ordinal as usize);
            stream.write_record(&row)
        })?;
        stream.finish().map_err(crate::ExecuteError::Callback)?;
        Ok(summary)
    }
}

impl<W: Write> JsonStreamWriter<W> {
    /// Create a new streaming JSON writer wrapping `writer`.
    pub fn new(writer: W, format: JsonStreamFormat, relations: RelationJsonMode) -> Self {
        Self {
            writer,
            format,
            relations,
            started: false,
            count: 0,
        }
    }

    /// Number of records/envelopes written to the stream so far.
    pub fn count(&self) -> u64 {
        self.count
    }

    fn item(
        &mut self,
        write: impl FnOnce(&mut W, &JsonOptions, usize) -> Result<(), JsonExportError>,
    ) -> Result<(), JsonExportError> {
        use JsonStreamFormat::*;
        let prefix: &[u8] = match (self.format, self.started) {
            (JsonArray, false) => b"[",
            (JsonArray, true) => b",",
            (JsonArrayPretty, false) => b"[\n  ",
            (JsonArrayPretty, true) => b",\n  ",
            (Ndjson, _) => b"",
        };
        self.writer.write_all(prefix)?;
        self.started = true;
        let pretty = self.format == JsonArrayPretty;
        let opts = JsonOptions {
            relations: self.relations,
            style: if pretty {
                JsonStyle::pretty()
            } else {
                JsonStyle::Compact
            },
        };
        write(&mut self.writer, &opts, usize::from(pretty))?;
        if self.format == Ndjson {
            self.writer.write_all(b"\n")?;
        }
        self.count += 1;
        Ok(())
    }

    /// Serialize one [`Record`](crate::Record) as the next item in the stream.
    pub fn write_record(&mut self, record: &dyn crate::Record) -> Result<(), JsonExportError> {
        self.item(|w, o, l| write_record_at(record, w, o, 0, l))
    }

    /// Write one [`FileResult`](crate::FileResult) either as a raw record payload
    /// (`include_metadata == false`) or wrapped in a metadata envelope (`include_metadata == true`).
    #[cfg(feature = "file-ingestion")]
    pub fn write_file_result(
        &mut self,
        collection: Option<&str>,
        result: &crate::FileResult<'_, '_>,
        include_metadata: bool,
    ) -> Result<(), JsonExportError> {
        if !include_metadata {
            return self.write_record(result.record.ok_or_else(|| {
                crate::Error::Reader("file result has no decoded record".into())
            })?);
        }
        self.item(|w, o, l| super::envelope::file_result_at(collection, result, w, o, l))
    }

    /// Write one [`RawFallbackResult`](crate::RawFallbackResult) envelope as the next stream item.
    #[cfg(feature = "file-ingestion")]
    pub fn write_raw_fallback_result(
        &mut self,
        collection: Option<&str>,
        result: &crate::RawFallbackResult<'_, '_>,
    ) -> Result<(), JsonExportError> {
        self.item(|w, o, l| super::envelope::raw_result_at(collection, result, w, o, l))
    }

    /// Emit any closing stream delimiter (such as `]` for JSON arrays) and return the inner writer.
    pub fn finish(mut self) -> Result<W, JsonExportError> {
        use JsonStreamFormat::*;
        let end: &[u8] = match (self.format, self.started) {
            (JsonArray, false) => b"[]",
            (JsonArray, true) => b"]",
            (JsonArrayPretty, false) => b"[]\n",
            (JsonArrayPretty, true) => b"\n]\n",
            (Ndjson, _) => b"",
        };
        self.writer.write_all(end)?;
        Ok(self.writer)
    }
}
