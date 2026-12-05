//! Structured and raw hit metadata share the same ordered envelope fields.
use super::{
    JsonExportError, JsonOptions,
    json::{write_indent, write_json_string, write_record_at},
};
use crate::{
    FileResult, MatchEvidence, RawFallbackResult, Record,
    ingestion::{FailureKind, FileHit},
};
use std::{io::Write, time::UNIX_EPOCH};

/// Open object streaming one field at a time, independently of record depth.
struct Object<'a, W> {
    writer: &'a mut W,
    opts: &'a JsonOptions,
    level: usize,
    first: bool,
}
impl<W: Write> Object<'_, W> {
    fn line(&mut self, level: usize) -> std::io::Result<()> {
        if let Some(indent) = self.opts.style.indent() {
            self.writer.write_all(b"\n")?;
            write_indent(self.writer, indent, level)?;
        }
        Ok(())
    }
    fn field(&mut self, key: &str, value: &dyn Record) -> Result<(), JsonExportError> {
        if !self.first {
            self.writer.write_all(b",")?;
        }
        self.first = false;
        self.line(self.level + 1)?;
        write_json_string(key, self.writer)?;
        self.writer
            .write_all(if self.opts.style.indent().is_some() {
                b": "
            } else {
                b":"
            })?;
        write_record_at(value, self.writer, self.opts, 0, self.level + 1)
    }
    fn metadata(
        &mut self,
        collection: Option<&str>,
        hit: &FileHit<'_>,
    ) -> Result<(), JsonExportError> {
        self.writer.write_all(b"{")?;
        if let Some(col) = collection {
            self.field("collection", &col)?;
        }
        self.field("id", &hit.id)?;
        if !hit.tags.is_empty() {
            self.field("tags", &crate::query::metadata::TagListRecord(hit.tags))?;
        }
        self.field("ordinal", &hit.ordinal)?;
        self.field("path", &hit.path.to_string_lossy())?;
        self.field("byte_start", &hit.range.start)?;
        self.field("byte_end", &hit.range.end)?;
        self.field("size", &hit.version.len)?;
        self.field(
            "modified_ms",
            &hit.version
                .modified
                .duration_since(UNIX_EPOCH)
                .map_or(0, |t| t.as_millis()),
        )
    }
    fn finish(
        mut self,
        evidence: Option<&MatchEvidence>,
        validation: Option<&crate::ValidationResult>,
    ) -> Result<(), JsonExportError> {
        if let Some(ev) = evidence {
            self.field("matches", &ev.matches)?;
            self.field("matches_truncated", &ev.truncated)?;
        }
        if let Some(v) = validation {
            self.field("validation", v)?;
        }
        self.line(self.level)?;
        self.writer.write_all(b"}")?;
        Ok(())
    }
}
pub(super) fn file_result_at(
    collection: Option<&str>,
    result: &FileResult<'_, '_>,
    writer: &mut impl Write,
    opts: &JsonOptions,
    level: usize,
) -> Result<(), JsonExportError> {
    let mut obj = Object {
        writer,
        opts,
        level,
        first: true,
    };
    obj.metadata(collection, &result.hit)?;
    if let Some(record) = result.record {
        obj.field("data", record)?;
    } else if let Some(bytes) = result.payload {
        obj.field("raw", &String::from_utf8_lossy(bytes))?;
    }
    obj.finish(result.evidence.as_ref(), result.validation.as_ref())
}
pub(super) fn raw_result_at(
    collection: Option<&str>,
    result: &RawFallbackResult<'_, '_>,
    writer: &mut impl Write,
    opts: &JsonOptions,
    level: usize,
) -> Result<(), JsonExportError> {
    let mut obj = Object {
        writer,
        opts,
        level,
        first: true,
    };
    obj.metadata(collection, &result.hit)?;
    if let Some(bytes) = result.payload {
        obj.field("raw", &String::from_utf8_lossy(bytes))?;
    }
    if let Some(err) = result.error {
        obj.field("error", &err)?;
    }
    if let Some(kind) = result.failure_kind {
        obj.field(
            "failure_kind",
            &match kind {
                FailureKind::Open => "open",
                FailureKind::Read => "read",
                FailureKind::Parse => "parse",
                FailureKind::Schema => "schema",
                FailureKind::InvalidRange => "invalid_range",
            },
        )?;
    }
    obj.finish(result.evidence.as_ref(), None)
}
/// Write one structured file hit including its available metadata and evidence.
pub fn write_file_result_json(
    collection: Option<&str>,
    result: &FileResult<'_, '_>,
    writer: &mut impl Write,
    options: &JsonOptions,
) -> Result<(), JsonExportError> {
    super::json::validate_options(options)?;
    file_result_at(collection, result, writer, options, 0)
}
/// Write one raw fallback hit including its diagnostic and available source bytes.
pub fn write_raw_fallback_result_json(
    collection: Option<&str>,
    result: &RawFallbackResult<'_, '_>,
    writer: &mut impl Write,
    options: &JsonOptions,
) -> Result<(), JsonExportError> {
    super::json::validate_options(options)?;
    raw_result_at(collection, result, writer, options, 0)
}
